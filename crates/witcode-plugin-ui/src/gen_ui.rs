//! `gen-ui` service (mirrors upstream
//! `packages/services/src/gen-ui/adapters/service.ts`, `files.ts` and
//! `stateStorage.ts`).
//!
//! - Persisted widget state lives under `{appConfigDir}/gen-ui-state`, keyed by
//!   a SHA-256 of `buildGenUiScopeKey(scope)` and a SHA-256 of the document
//!   path, using atomic file replacement and the cross-process file lock.
//! - `readDocument` enforces bounded, nonsymlink reads under the fixed output
//!   root `{appConfigDir}/visualizations`.
//! - `prepareSandbox` validates the HTML fragment, embeds the initial state and
//!   registers the sandbox through an injectable [`SandboxRegistrar`].
//! - `setState` broadcasts `GenUiStateChange` to `onStateChanged` listeners when
//!   the durable snapshot changes (deduplicated against the last published
//!   snapshot).

use std::collections::HashMap;
use std::fs;
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::Value as Json;
use uuid::Uuid;
use witcode_rpc::{Error, EventListener, Subscription};
use witcode_storage::atomic_file::{
    acquire_file_lock, atomic_write_text, AtomicWriteOptions, FileLockOptions,
};
use witcode_storage::paths::WitcodePaths;

use crate::error::{io_plain_error, plain};
use crate::model::*;
use crate::util::{is_lower_hex_64, sha256_hex};

const MAX_RECORD_BYTES: u64 = 96 * 1024;
const LOCK_RETRY_DELAYS_MS: [u64; 5] = [25, 50, 100, 200, 400];
const LOCK_MAX_WAIT_MS: u64 = 8_000;
const LOCK_OWNERLESS_GRACE_MS: u64 = 100;

/// Listener notified when a widget's durable state changes.
pub type GenUiStateListener = Arc<dyn Fn(GenUiStateChange) + Send + Sync + 'static>;

/// Options for [`GenUiService`].
#[derive(Clone, Default)]
pub struct GenUiOptions {
    /// Injectable data paths (`WitcodePaths`); defaults to `WitcodePaths::from_env()`.
    pub paths: Option<WitcodePaths>,
    /// Overrides `{appConfigDir}/gen-ui-state`.
    pub state_root: Option<PathBuf>,
    /// Overrides `{appConfigDir}/visualizations`.
    pub output_root: Option<PathBuf>,
    /// Desktop main-process sandbox registration callback.
    pub registrar: Option<Arc<dyn SandboxRegistrar>>,
}

impl std::fmt::Debug for GenUiOptions {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("GenUiOptions")
            .field("paths", &self.paths.is_some())
            .field("state_root", &self.state_root)
            .field("output_root", &self.output_root)
            .field("registrar", &self.registrar.as_ref().map(|_| "<registrar>"))
            .finish()
    }
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct StateRecord {
    target: GenUiStateTarget,
    state: GenUiWidgetState,
    #[serde(serialize_with = "serialize_js_number")]
    updated_at: f64,
}

fn serialize_js_number<S>(value: &f64, serializer: S) -> Result<S::Ok, S::Error>
where
    S: serde::Serializer,
{
    if value.is_finite()
        && value.fract() == 0.0
        && *value >= i64::MIN as f64
        && *value <= i64::MAX as f64
    {
        serializer.serialize_i64(*value as i64)
    } else {
        serializer.serialize_f64(*value)
    }
}

struct RecordEntry {
    file: PathBuf,
    target: GenUiStateTarget,
    state: GenUiWidgetState,
    updated_at: f64,
}

struct EventHub {
    listeners: Mutex<HashMap<u64, GenUiStateListener>>,
    next_id: AtomicU64,
}

impl EventHub {
    fn new() -> Self {
        Self {
            listeners: Mutex::new(HashMap::new()),
            next_id: AtomicU64::new(0),
        }
    }

    fn subscribe(self: &Arc<Self>, listener: GenUiStateListener) -> Subscription {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed) + 1;
        self.listeners
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(id, listener);
        let hub = Arc::clone(self);
        Subscription::new(move || {
            hub.listeners
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .remove(&id);
        })
    }

    fn emit(&self, change: GenUiStateChange) {
        let listeners: Vec<GenUiStateListener> = self
            .listeners
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .values()
            .cloned()
            .collect();
        for listener in listeners {
            listener(change.clone());
        }
    }

    fn clear(&self) {
        self.listeners
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clear();
    }
}

struct StorageState {
    last_published: HashMap<String, String>,
    targets: HashMap<String, GenUiStateTarget>,
    disposed: bool,
}

struct GenUiStorage {
    root: PathBuf,
    state: Mutex<StorageState>,
}

fn now_millis() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as f64)
        .unwrap_or(0.0)
}

fn is_valid_record_filename(name: &str) -> bool {
    match name.strip_suffix(".json") {
        Some(stem) => is_lower_hex_64(stem),
        None => false,
    }
}

fn read_record(file: &Path) -> Result<Option<(GenUiStateTarget, GenUiWidgetState, f64)>, Error> {
    match fs::metadata(file) {
        Ok(metadata) => {
            if metadata.len() > MAX_RECORD_BYTES {
                return Err(plain("Invalid Gen UI state record size"));
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(io_plain_error(&error)),
    }
    let text = match fs::read_to_string(file) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(io_plain_error(&error)),
    };
    let value: Json = serde_json::from_str(&text)
        .map_err(|error| plain(format!("Invalid Gen UI state record: {error}")))?;
    validate_gen_ui_state_record(&value)
        .map(Some)
        .map_err(plain)
}

impl GenUiStorage {
    fn new(root: PathBuf) -> Self {
        Self {
            root,
            state: Mutex::new(StorageState {
                last_published: HashMap::new(),
                targets: HashMap::new(),
                disposed: false,
            }),
        }
    }

    fn directory(&self, scope: &GenUiScope) -> PathBuf {
        self.root.join(sha256_hex(&scope.scope_key()))
    }

    fn file_for(&self, target: &GenUiStateTarget) -> PathBuf {
        self.directory(&target.scope())
            .join(format!("{}.json", sha256_hex(&target.path)))
    }

    fn read_scope_records(&self, scope: &GenUiScope) -> Result<Vec<RecordEntry>, Error> {
        let directory = self.directory(scope);
        let entries = match fs::read_dir(&directory) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(io_plain_error(&error)),
        };
        let scope_key = scope.scope_key();
        let mut records = Vec::new();
        for entry in entries {
            let entry = entry.map_err(|error| io_plain_error(&error))?;
            let name = entry.file_name();
            let Some(name) = name.to_str() else {
                continue;
            };
            if !is_valid_record_filename(name) {
                continue;
            }
            let file = directory.join(name);
            let Some((target, state, updated_at)) = read_record(&file)? else {
                continue;
            };
            if target.scope_key() == scope_key {
                records.push(RecordEntry {
                    file,
                    target,
                    state,
                    updated_at,
                });
            }
        }
        records.sort_by(|left, right| right.updated_at.total_cmp(&left.updated_at));
        Ok(records)
    }

    fn observe(&self, lock: &mut StorageState, target: &GenUiStateTarget) -> Result<(), Error> {
        if lock.disposed {
            return Err(plain("Gen UI state storage is closed"));
        }
        let directory = self.directory(&target.scope());
        fs::create_dir_all(&directory).map_err(|error| io_plain_error(&error))?;
        if lock.disposed {
            return Err(plain("Gen UI state storage is closed"));
        }
        lock.targets.insert(
            self.file_for(target).to_string_lossy().to_string(),
            target.clone(),
        );
        Ok(())
    }

    fn get(&self, target: &GenUiStateTarget) -> Result<Option<GenUiWidgetState>, Error> {
        let file = self.file_for(target);
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        self.observe(&mut state, target)?;
        let record = read_record(&file)?;
        let value = record.map(|(_, widget_state, _)| widget_state);
        let key = file.to_string_lossy().to_string();
        state.last_published.entry(key).or_insert_with(|| {
            value
                .as_ref()
                .map(GenUiWidgetState::serialized)
                .unwrap_or_else(|| "null".to_owned())
        });
        Ok(value)
    }

    fn set(
        &self,
        target: &GenUiStateTarget,
        widget_state: &GenUiWidgetState,
        events: &Arc<EventHub>,
    ) -> Result<(), Error> {
        let serialized_state = widget_state.serialized();
        if serialized_state.len() > GEN_UI_STATE_MAX_BYTES {
            return Err(plain("Widget state exceeds 16 KiB"));
        }
        let file = self.file_for(target);
        let directory = self.directory(&target.scope());
        let change = {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            self.observe(&mut state, target)?;
            fs::create_dir_all(&directory).map_err(|error| io_plain_error(&error))?;
            let lock = acquire_file_lock(
                &directory.join("state"),
                &FileLockOptions {
                    retry_delays_ms: LOCK_RETRY_DELAYS_MS.to_vec(),
                    ownerless_grace_ms: LOCK_OWNERLESS_GRACE_MS,
                    max_wait_ms: LOCK_MAX_WAIT_MS,
                },
            )
            .map_err(|error| plain(error.to_string()))?;
            let mut existing = self.read_scope_records(&target.scope())?;
            let latest = existing
                .first()
                .map(|record| record.updated_at)
                .unwrap_or(0.0);
            let updated_at = now_millis().max(latest + 1.0);
            let record = StateRecord {
                target: target.clone(),
                state: widget_state.clone(),
                updated_at,
            };
            let content = serde_json::to_string(&record)
                .map_err(|error| plain(format!("Unable to serialize Gen UI state: {error}")))?;
            atomic_write_text(
                &file,
                &content,
                &AtomicWriteOptions {
                    use_file_lock: false,
                    ..AtomicWriteOptions::default()
                },
            )
            .map_err(|error| plain(error.to_string()))?;
            existing.retain(|record| record.file != file);
            existing.sort_by(|left, right| right.updated_at.total_cmp(&left.updated_at));
            for evicted in existing.into_iter().skip(GEN_UI_STATE_MAX_ENTRIES - 1) {
                match fs::remove_file(&evicted.file) {
                    Ok(()) => {}
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(error) => return Err(io_plain_error(&error)),
                }
            }
            drop(lock);

            let key = file.to_string_lossy().to_string();
            let current_state = read_record(&file)?
                .map(|(_, state, _)| state)
                .unwrap_or_else(|| widget_state.clone());
            let serialized = current_state.serialized();
            if state.disposed || state.last_published.get(&key) == Some(&serialized) {
                None
            } else {
                state.last_published.insert(key, serialized);
                Some(GenUiStateChange {
                    target: target.clone(),
                    state: Some(current_state),
                })
            }
        };
        if let Some(change) = change {
            events.emit(change);
        }
        Ok(())
    }

    fn list(&self, scope: &GenUiScope) -> Result<Vec<GenUiStateEntry>, Error> {
        let records = self.read_scope_records(scope)?;
        Ok(records
            .into_iter()
            .take(GEN_UI_STATE_MAX_ENTRIES)
            .map(|record| GenUiStateEntry {
                path: record.target.path,
                state: record.state,
            })
            .collect())
    }

    fn dispose(&self) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state.disposed = true;
        state.last_published.clear();
        state.targets.clear();
    }
}

/// `gen-ui` Host service.
pub struct GenUiService {
    state_storage: Arc<GenUiStorage>,
    output_root: PathBuf,
    runtime_id: String,
    registrar: Option<Arc<dyn SandboxRegistrar>>,
    events: Arc<EventHub>,
}

impl std::fmt::Debug for GenUiService {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("GenUiService")
            .field("output_root", &self.output_root)
            .field("runtime_id", &self.runtime_id)
            .field("has_registrar", &self.registrar.is_some())
            .finish()
    }
}

impl Default for GenUiService {
    fn default() -> Self {
        Self::new()
    }
}

impl GenUiService {
    /// Default construction using `WitcodePaths::from_env()`.
    pub fn new() -> Self {
        Self::with_options(GenUiOptions::default())
    }

    /// Construction with explicit data paths.
    pub fn with_paths(paths: WitcodePaths) -> Self {
        Self::with_options(GenUiOptions {
            paths: Some(paths),
            ..GenUiOptions::default()
        })
    }

    /// Construction with explicit paths and a sandbox registrar.
    pub fn with_registrar(paths: WitcodePaths, registrar: Arc<dyn SandboxRegistrar>) -> Self {
        Self::with_options(GenUiOptions {
            paths: Some(paths),
            registrar: Some(registrar),
            ..GenUiOptions::default()
        })
    }

    /// Construction with full options (injectable paths, roots and registrar).
    pub fn with_options(options: GenUiOptions) -> Self {
        let paths = options.paths.unwrap_or_else(|| {
            WitcodePaths::from_env()
                .unwrap_or_else(|_| WitcodePaths::with_base_dir(std::env::temp_dir()))
        });
        let state_root = options
            .state_root
            .unwrap_or_else(|| paths.app_config_dir().join("gen-ui-state"));
        let output_root = options
            .output_root
            .unwrap_or_else(|| paths.app_config_dir().join(GEN_UI_OUTPUT_DIRECTORY));
        Self {
            state_storage: Arc::new(GenUiStorage::new(state_root)),
            output_root,
            runtime_id: format!("gen-ui:{}", Uuid::new_v4()),
            registrar: options.registrar,
            events: Arc::new(EventHub::new()),
        }
    }

    pub fn state_root(&self) -> &Path {
        &self.state_storage.root
    }

    pub fn output_root(&self) -> &Path {
        &self.output_root
    }

    pub fn runtime_id(&self) -> &str {
        &self.runtime_id
    }

    /// Subscribes to durable state changes (`onStateChanged`).
    pub fn subscribe_state_changed(&self, listener: GenUiStateListener) -> Subscription {
        self.events.subscribe(listener)
    }

    /// Subscribes a channel-style `EventListener` receiving `GenUiStateChange`
    /// wire values.
    pub fn subscribe_state_changed_listener(
        &self,
        listener: EventListener,
    ) -> Result<Subscription, Error> {
        Ok(self.subscribe_state_changed(Arc::new(move |change| {
            if let Ok(value) = serde_json::to_value(&change) {
                listener(witcode_rpc::Value::from(value));
            }
        })))
    }

    /// Stops broadcasting events and rejects further observations.
    pub fn dispose(&self) {
        self.state_storage.dispose();
        self.events.clear();
    }

    pub fn get_state(&self, target: &GenUiStateTarget) -> Result<Option<GenUiWidgetState>, Error> {
        target.validate()?;
        self.state_storage.get(target)
    }

    pub fn set_state(
        &self,
        target: &GenUiStateTarget,
        state: &GenUiWidgetState,
    ) -> Result<(), Error> {
        target.validate()?;
        self.state_storage.set(target, state, &self.events)
    }

    pub fn list_state(&self, scope: &GenUiScope) -> Result<Vec<GenUiStateEntry>, Error> {
        scope.validate()?;
        self.state_storage.list(scope)
    }

    /// Bounded, nonsymlink fragment read under the fixed output root.
    pub fn read_document(&self, target: &GenUiStateTarget) -> Result<GenUiDocument, Error> {
        target.validate()?;
        read_gen_ui_document(target, &self.output_root)
    }

    /// Validates the fragment, embeds persisted initial state and registers a
    /// `gen-ui` sandbox through the injected registrar.
    pub async fn prepare_sandbox(
        &self,
        params: GenUiPrepareParams,
    ) -> Result<PluginSandboxHandle, Error> {
        params.validate()?;
        let registrar = self
            .registrar
            .clone()
            .ok_or_else(|| plain("Gen UI requires a desktop sandbox"))?;
        assert_gen_ui_fragment(&params.html)?;
        let target = params.target();
        let app_identity = gen_ui_app_identity(&target);
        let state = self.state_storage.get(&target)?;
        let initial = match state {
            Some(state) => state.serialized().replace('<', "\\u003c"),
            None => "null".to_owned(),
        };
        let html = format!(
            "<!doctype html><html><head><meta charset=\"utf-8\"><meta name=\"viewport\" content=\"width=device-width,initial-scale=1\"><!--__WITCODE_GEN_UI_STYLES__--><script type=\"application/json\" id=\"witcode-gen-ui-initial-state\">{initial}</script><script src=\"__WITCODE_GEN_UI_RUNTIME__\"></script></head><body>{}<!--__WITCODE_GEN_UI_INNER_KIT__--></body></html>",
            params.html
        );
        let csp = McpToolUiCsp {
            connect_domains: Some(Vec::new()),
            resource_domains: Some(
                GEN_UI_STATIC_DOMAINS
                    .iter()
                    .map(|host| format!("https://{host}"))
                    .collect(),
            ),
            frame_domains: Some(Vec::new()),
            base_uri_domains: Some(Vec::new()),
        };
        let input = PluginSandboxRegisterInput {
            instance: McpAppInstance {
                runtime_id: self.runtime_id.clone(),
                generation: 1,
                app_identity,
                token: Uuid::new_v4().to_string(),
            },
            owner_web_contents_id: params.owner_web_contents_id,
            scope_id: params.instance_key.clone(),
            html,
            content_kind: Some("gen-ui".to_owned()),
            workspace_path: Some(params.workspace_path.clone()),
            workspace_identity: params.workspace_identity.clone(),
            session_id: Some(params.session_id.clone()),
            plugin_id: None,
            server_name: None,
            csp: Some(csp),
            csp_relaxations: None,
            permissions: None,
            prefers_border: None,
            height_hint: None,
            min_frame_height: None,
            show_inline: None,
            background_retention: None,
        };
        registrar.register_sandbox(input).await
    }
}

// ── Fragment / document reads ────────────────────────────────────────────────

/// Rejects documents over 5 MB and markup that is not an HTML fragment.
pub fn assert_gen_ui_fragment(html: &str) -> Result<(), Error> {
    if html.len() > GEN_UI_HTML_MAX_BYTES {
        return Err(plain("Gen UI file exceeds 5 MB"));
    }
    if contains_document_markup(html) {
        return Err(plain("Gen UI requires an HTML fragment"));
    }
    Ok(())
}

fn contains_document_markup(html: &str) -> bool {
    let lower = html.to_ascii_lowercase();
    let bytes = lower.as_bytes();
    let mut index = 0usize;
    while index < bytes.len() {
        if bytes[index] != b'<' {
            index += 1;
            continue;
        }
        let mut cursor = index + 1;
        // !doctype\b
        if bytes[cursor..].starts_with(b"!doctype") {
            let after = cursor + "!doctype".len();
            let boundary = after >= bytes.len()
                || !(bytes[after].is_ascii_alphanumeric() || bytes[after] == b'_');
            if boundary {
                return true;
            }
        }
        if cursor < bytes.len() && bytes[cursor] == b'/' {
            cursor += 1;
        }
        for tag in ["html", "head", "body"] {
            let tag_bytes = tag.as_bytes();
            if bytes[cursor..].starts_with(tag_bytes) {
                let after = cursor + tag_bytes.len();
                if after < bytes.len()
                    && (bytes[after].is_ascii_whitespace() || bytes[after] == b'>')
                {
                    return true;
                }
            }
        }
        index += 1;
    }
    false
}

fn is_absolute_js(path: &Path) -> bool {
    if path.is_absolute() {
        return true;
    }
    #[cfg(windows)]
    {
        let text = path.to_string_lossy();
        if text.starts_with('/') || text.starts_with('\\') {
            return true;
        }
    }
    false
}

fn normalize_lexical(path: &Path) -> PathBuf {
    let mut stack: Vec<Component<'_>> = Vec::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                let can_pop = matches!(stack.last(), Some(Component::Normal(_)));
                if can_pop {
                    stack.pop();
                } else if !matches!(
                    stack.last(),
                    Some(Component::RootDir) | Some(Component::Prefix(_))
                ) {
                    stack.push(component);
                }
            }
            other => stack.push(other),
        }
    }
    let mut result = PathBuf::new();
    for component in stack {
        result.push(component.as_os_str());
    }
    if result.as_os_str().is_empty() {
        result.push(".");
    }
    result
}

fn component_eq(left: &Component<'_>, right: &Component<'_>) -> bool {
    let (left_text, right_text) = (
        left.as_os_str().to_string_lossy(),
        right.as_os_str().to_string_lossy(),
    );
    #[cfg(windows)]
    {
        left_text.eq_ignore_ascii_case(&right_text)
    }
    #[cfg(not(windows))]
    {
        left_text == right_text
    }
}

/// Returns the relative suffix when `file` is strictly inside `root`.
fn strict_relative(root: &Path, file: &Path) -> Option<PathBuf> {
    let root_components: Vec<Component<'_>> = root.components().collect();
    let file_components: Vec<Component<'_>> = file.components().collect();
    if file_components.len() <= root_components.len() {
        return None;
    }
    for (root_part, file_part) in root_components.iter().zip(file_components.iter()) {
        if !component_eq(root_part, file_part) {
            return None;
        }
    }
    let mut relative = PathBuf::new();
    for component in &file_components[root_components.len()..] {
        if matches!(
            component,
            Component::ParentDir | Component::RootDir | Component::Prefix(_)
        ) {
            return None;
        }
        relative.push(component.as_os_str());
    }
    if relative.as_os_str().is_empty() {
        None
    } else {
        Some(relative)
    }
}

#[cfg(unix)]
fn same_file_identity(opened: &fs::Metadata, before: &fs::Metadata) -> bool {
    use std::os::unix::fs::MetadataExt;
    opened.dev() == before.dev() && opened.ino() == before.ino()
}

#[cfg(not(unix))]
fn same_file_identity(opened: &fs::Metadata, before: &fs::Metadata) -> bool {
    opened.is_file()
        && before.is_file()
        && opened.len() == before.len()
        && opened.modified().ok() == before.modified().ok()
}

/// Reads a Gen UI HTML fragment from a regular, non-symlink file under the
/// fixed output root (mirrors upstream `readGenUiDocument`).
pub fn read_gen_ui_document(
    target: &GenUiStateTarget,
    output_root: &Path,
) -> Result<GenUiDocument, Error> {
    target.validate()?;
    let input_path = PathBuf::from(&target.path);
    let workspace_path = PathBuf::from(&target.workspace_path);
    if !is_absolute_js(output_root)
        || !is_absolute_js(&input_path)
        || !is_absolute_js(&workspace_path)
    {
        return Err(plain("Invalid executor path"));
    }
    let root = normalize_lexical(output_root);
    let file = normalize_lexical(&input_path);
    let Some(child) = strict_relative(&root, &file) else {
        return Err(plain("Gen UI file is outside the host output directory"));
    };

    let canonical_root = fs::canonicalize(&root).map_err(|error| io_plain_error(&error))?;
    let mut current = canonical_root.clone();
    for component in child.components() {
        current.push(component.as_os_str());
        let metadata = fs::symlink_metadata(&current).map_err(|error| io_plain_error(&error))?;
        if metadata.file_type().is_symlink() {
            return Err(plain("Gen UI does not read symbolic links"));
        }
    }
    let before = fs::symlink_metadata(&current).map_err(|error| io_plain_error(&error))?;
    let canonical_file = fs::canonicalize(&current).map_err(|error| io_plain_error(&error))?;
    if strict_relative(&canonical_root, &canonical_file).is_none() {
        return Err(plain("Gen UI file escaped the output directory"));
    }
    if !before.is_file() || before.len() > GEN_UI_HTML_MAX_BYTES as u64 {
        return Err(plain("Gen UI requires a regular file under 5 MB"));
    }

    let handle = fs::File::open(&current).map_err(|error| io_plain_error(&error))?;
    let opened = handle.metadata().map_err(|error| io_plain_error(&error))?;
    if !opened.is_file() || !same_file_identity(&opened, &before) {
        return Err(plain("Gen UI file changed while opening"));
    }
    let mut bytes: Vec<u8> = Vec::new();
    handle
        .take(GEN_UI_HTML_MAX_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| io_plain_error(&error))?;
    if bytes.len() > GEN_UI_HTML_MAX_BYTES {
        return Err(plain("Gen UI file exceeds 5 MB"));
    }
    let html = String::from_utf8(bytes).map_err(|_| plain("Gen UI file is not valid UTF-8"))?;
    assert_gen_ui_fragment(&html)?;
    Ok(GenUiDocument {
        path: file.to_string_lossy().to_string(),
        html,
    })
}
