//! Preinstalled tools platform bridge (`getPreinstalledToolsState` /
//! `executePreinstalledToolsCommand` / `onPreinstalledToolsState`).
//!
//! Wires the real `witcode-preinstalled` installer (T2) into the desktop shell:
//!
//! - `PreinstalledToolsRuntime` owns the async installer lifecycle, exposes the UI snapshot
//!   (`{ autoInstallEnabled, tools, runtimeAvailable: true }`) and forwards installer `State`
//!   events to `onPreinstalledToolsState`. Production startup publishes
//!   `<data_root>/preinstalled-tools/<release>/bin` as an explicit, per-spawn environment
//!   snapshot so later agent/Bash children receive the tools without mutating this process's
//!   `PATH`. The `WITCODE_PREINSTALLED_TOOLS_AVAILABLE=1` marker is only injected into child
//!   processes after the installer actually starts. Persisted app proxy settings
//!   (`httpProxy` / `httpProxyNoProxy` / `httpProxyCaCertPath`) are read from
//!   `config_dir/setting.json` and applied to the download transport through the shared proxy
//!   rules; invalid or SOCKS-only proxy configuration fails startup closed (never silently
//!   connecting directly) and errors never echo proxy credentials. When no proxy/CA is
//!   configured the transport keeps reqwest's OS system-proxy and proxy-environment behaviour.
//! - Initialization failure or an uninitialized runtime keeps the honest unavailable snapshot
//!   (`runtimeAvailable: false` + stable `unavailableReason`), never panics and never
//!   fabricates success.
//! - Settings are the app `setting.json` (`preinstalledToolsAutoInstall` /
//!   `preinstalledToolsAgentDisabled`) via `platform::settings` atomic updates; no second
//!   settings source exists.
//! - Catalog injection is deterministic: `WITCODE_PREINSTALLED_TOOLS_CATALOG` file override,
//!   then `<app_data_dir>/preinstalled-tools/catalog.json`, then the Tauri resource
//!   `preinstalled-tools/catalog.json`. Missing/invalid catalog resolves to `None` (manifest
//!   unavailable) so catalog-based cleanup never deletes installed tools; errors never leak
//!   local paths.

use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};

use serde_json::{json, Value};
use tauri::{AppHandle, Manager};
use tokio::sync::Mutex as AsyncMutex;

use witcode_preinstalled::{
    load_proxy_settings_from_files, parse_catalog_json, proxy_configuration_error,
    resolve_preinstalled_tools_catalog, resolve_preinstalled_tools_release, DownloadTransport,
    Installer, InstallerEvent, InstallerOptions, InstallerSettings, ManifestInput,
    ManifestProvider, PreinstalledError, PreinstalledToolArch, PreinstalledToolConfiguration,
    PreinstalledToolPlatform, PreinstalledToolsPaths, PreinstalledToolsRelease,
    PreinstalledToolsState, ReqwestTransport, ReqwestTransportConfig, SettingsStore,
};

pub use witcode_preinstalled::PreinstalledToolsCommand;

/// Bound untrusted values echoed into error strings (logs/diagnostics/UI toasts).
const MAX_ERROR_ECHO_CHARS: usize = 64;
/// Bound for command error strings returned over the platform bridge.
const MAX_COMMAND_ERROR_CHARS: usize = 300;
const CATALOG_ENV: &str = "WITCODE_PREINSTALLED_TOOLS_CATALOG";
const DOWNLOAD_BASE_URLS_ENV: &str = "WITCODE_PREINSTALLED_TOOLS_DOWNLOAD_BASE_URLS";
const RUNTIME_ENV_VAR: &str = "WITCODE_RUNTIME_ENV";

/// Stable short code (no local paths/internal detail) explaining why the installer runtime is
/// unavailable; mirrored by the UI as `data-unavailable-reason`.
pub const RUNTIME_UNAVAILABLE_REASON: &str = "installer-runtime-unavailable";

/// Stable short code reported when the runtime was initialized but failed to start.
pub const RUNTIME_INIT_FAILED_REASON: &str = "installer-init-failed";

/// Explicit user-facing reason embedded in command errors. Neutral because the runtime can be
/// unavailable both before initialization and after an initialization failure.
const RUNTIME_UNAVAILABLE_MESSAGE: &str = "预装工具安装器当前不可用";
fn bounded_echo(raw: &str) -> String {
    let mut echoed: String = raw
        .chars()
        .map(|ch| if ch.is_control() { ' ' } else { ch })
        .take(MAX_ERROR_ECHO_CHARS)
        .collect();
    if raw.chars().count() > MAX_ERROR_ECHO_CHARS {
        echoed.push_str("...");
    }
    echoed
}

fn sanitize_fragment(raw: &str, max_chars: usize) -> String {
    raw.chars()
        .map(|ch| if ch.is_control() { ' ' } else { ch })
        .take(max_chars)
        .collect()
}

/// Honest state snapshot when the installer runtime is not initialized/unavailable.
pub fn unavailable_snapshot(reason: &str) -> Value {
    json!({
        "autoInstallEnabled": false,
        "tools": [],
        "runtimeAvailable": false,
        "unavailableReason": reason
    })
}

/// Honest fallback snapshot when no preinstalled-tools runtime has been started.
pub fn state_snapshot() -> Value {
    unavailable_snapshot(RUNTIME_UNAVAILABLE_REASON)
}

/// Serializes an installer snapshot (`autoInstallEnabled` + `tools`) and adds the additive
/// `runtimeAvailable: true` capability field the UI gates controls on.
///
/// `PreinstalledToolsState` is plain contract data (no non-string map keys or failing custom
/// serializers), so `serde_json::to_value` is not expected to fail; if a future shape change
/// ever does, fall back to the honest unavailable snapshot instead of claiming an empty
/// available runtime.
pub fn available_snapshot_value(state: &PreinstalledToolsState) -> Value {
    match serde_json::to_value(state) {
        Ok(Value::Object(mut object)) => {
            object.insert("runtimeAvailable".to_owned(), Value::Bool(true));
            Value::Object(object)
        }
        _ => unavailable_snapshot(RUNTIME_UNAVAILABLE_REASON),
    }
}

/// Explicit failure for `executePreinstalledToolsCommand` when no installer runtime exists.
pub fn command_unavailable_error(command_type: &str) -> String {
    format!(
        "Preinstalled tools runtime is unavailable ({RUNTIME_UNAVAILABLE_MESSAGE}): cannot execute '{}' without a working preinstalled-tools runtime",
        bounded_echo(command_type)
    )
}

fn command_not_ready_error(command_type: &str) -> String {
    format!(
        "Preinstalled tools runtime is not ready (initializing): cannot execute '{}'",
        bounded_echo(command_type)
    )
}

fn is_safe_error_detail(detail: &str) -> bool {
    let trimmed = detail.trim();
    !trimmed.is_empty()
        && trimmed.chars().count() <= 160
        && !trimmed
            .chars()
            .any(|ch| ch.is_control() || matches!(ch, '/' | '\\' | ':'))
}

/// Maps a core installer error onto a bounded, path-free platform error string.
pub fn command_error_message(error: &PreinstalledError) -> String {
    let mut message = format!(
        "preinstalled tools command failed ({}): {}",
        error.code().as_str(),
        sanitize_fragment(error.message(), 160)
    );
    if let Some(detail) = error.detail().filter(|detail| is_safe_error_detail(detail)) {
        message.push_str(": ");
        message.push_str(detail.trim());
    }
    message.chars().take(MAX_COMMAND_ERROR_CHARS).collect()
}

/// Strict parser for the shared contract `PreinstalledToolsCommand` payload.
pub fn parse_command(value: &Value) -> Result<PreinstalledToolsCommand, String> {
    let Some(object) = value.as_object() else {
        return Err(invalid("command must be an object"));
    };
    let Some(command_type) = object.get("type").and_then(Value::as_str) else {
        return Err(invalid("type must be a string"));
    };
    match command_type {
        "set-auto-install" => {
            let enabled = required_bool(object, "enabled", &["type", "enabled"])?;
            Ok(PreinstalledToolsCommand::SetAutoInstall { enabled })
        }
        "set-agent-enabled" => {
            let enabled = required_bool(object, "enabled", &["type", "toolId", "enabled"])?;
            let tool_id = required_tool_id(object, &["type", "toolId", "enabled"])?;
            Ok(PreinstalledToolsCommand::SetAgentEnabled { tool_id, enabled })
        }
        "sync-entries" => Ok(PreinstalledToolsCommand::SyncEntries {
            tool_id: required_tool_id(object, &["type", "toolId"])?,
        }),
        "prepare" => Ok(PreinstalledToolsCommand::Prepare {
            tool_id: required_tool_id(object, &["type", "toolId"])?,
        }),
        "cancel" => Ok(PreinstalledToolsCommand::Cancel {
            tool_id: required_tool_id(object, &["type", "toolId"])?,
        }),
        "delete" => Ok(PreinstalledToolsCommand::Delete {
            tool_id: required_tool_id(object, &["type", "toolId"])?,
        }),
        other => Err(invalid(&format!(
            "unsupported command type '{}'",
            bounded_echo(other)
        ))),
    }
}

fn is_valid_tool_id(raw: &str) -> bool {
    let mut chars = raw.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if !first.is_ascii_lowercase() {
        return false;
    }
    raw.len() <= 80 && chars.all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '-')
}

fn invalid(detail: &str) -> String {
    format!("invalid arguments for executePreinstalledToolsCommand: {detail}")
}

fn required_bool(
    object: &serde_json::Map<String, Value>,
    field: &str,
    allowed: &[&str],
) -> Result<bool, String> {
    if let Some(unknown) = object.keys().find(|key| !allowed.contains(&key.as_str())) {
        return Err(invalid(&format!(
            "unknown field '{}'",
            bounded_echo(unknown)
        )));
    }
    match object.get(field) {
        Some(Value::Bool(value)) => Ok(*value),
        Some(_) => Err(invalid(&format!("{field} must be a boolean"))),
        None => Err(invalid(&format!("missing {field}"))),
    }
}

fn required_tool_id(
    object: &serde_json::Map<String, Value>,
    allowed: &[&str],
) -> Result<String, String> {
    if let Some(unknown) = object.keys().find(|key| !allowed.contains(&key.as_str())) {
        return Err(invalid(&format!(
            "unknown field '{}'",
            bounded_echo(unknown)
        )));
    }
    match object.get("toolId") {
        Some(Value::String(tool_id)) if is_valid_tool_id(tool_id) => Ok(tool_id.clone()),
        Some(Value::String(_)) => Err(invalid("toolId is not a valid tool id")),
        Some(_) => Err(invalid("toolId must be a string")),
        None => Err(invalid("missing toolId")),
    }
}

// ---------------------------------------------------------------------------
// App settings adapter (`setting.json`)
// ---------------------------------------------------------------------------

/// `SettingsStore` backed by the app `setting.json` through `platform::settings`.
///
/// Only the two preinstalled-tools keys are read/written; every other field is preserved by
/// `update_setting_object`. Missing file yields defaults. Corrupt JSON, a non-object root or
/// invalid field types make `load` return an error: startup fails closed to defaults without
/// overwriting the file. `save` relies on `update_setting_object`, so a syntactically valid
/// JSON object with typed-invalid preinstalled-tools fields is repaired (both keys normalized
/// because core passes both on every save) while unrelated keys survive; corrupt/non-object JSON
/// still fails the save and leaves the file untouched.
struct AppSettingsStore {
    config_dir: PathBuf,
}

impl AppSettingsStore {
    fn new(config_dir: PathBuf) -> Self {
        Self { config_dir }
    }
}

impl SettingsStore for AppSettingsStore {
    fn load(&self) -> Result<InstallerSettings, PreinstalledError> {
        let map = match crate::platform::settings::read_setting_object(&self.config_dir) {
            Ok(map) => map,
            Err(_) => {
                eprintln!(
                    "witcode: preinstalled tools settings unreadable (setting.json); using defaults without overwriting"
                );
                return Err(PreinstalledError::storage("setting.json unreadable"));
            }
        };
        let preinstalled_tools_auto_install = match map.get("preinstalledToolsAutoInstall") {
            None => None,
            Some(Value::Bool(enabled)) => Some(*enabled),
            Some(_) => {
                eprintln!(
                    "witcode: preinstalled tools setting preinstalledToolsAutoInstall has invalid type"
                );
                return Err(PreinstalledError::storage(
                    "preinstalledToolsAutoInstall invalid",
                ));
            }
        };
        let preinstalled_tools_agent_disabled = match map.get("preinstalledToolsAgentDisabled") {
            None => None,
            Some(Value::Array(items)) => {
                let mut disabled = Vec::with_capacity(items.len());
                for item in items {
                    let Some(tool_id) = item.as_str() else {
                        eprintln!(
                            "witcode: preinstalled tools setting preinstalledToolsAgentDisabled has a non-string entry"
                        );
                        return Err(PreinstalledError::storage(
                            "preinstalledToolsAgentDisabled invalid",
                        ));
                    };
                    disabled.push(tool_id.to_owned());
                }
                Some(disabled)
            }
            Some(_) => {
                eprintln!(
                    "witcode: preinstalled tools setting preinstalledToolsAgentDisabled has invalid type"
                );
                return Err(PreinstalledError::storage(
                    "preinstalledToolsAgentDisabled invalid",
                ));
            }
        };
        Ok(InstallerSettings {
            preinstalled_tools_auto_install,
            preinstalled_tools_agent_disabled,
        }
        .normalized())
    }

    fn save(&self, settings: &InstallerSettings) -> Result<(), PreinstalledError> {
        let normalized = settings.clone().normalized();
        // An explicit command repairs typed-invalid keys rather than rejecting the write:
        // `update_setting_object` only refuses corrupt/non-object JSON, and core passes both
        // keys (`Some(...)`) so both are normalized in the same save.
        crate::platform::settings::update_setting_object(&self.config_dir, |map| {
            if let Some(enabled) = normalized.preinstalled_tools_auto_install {
                map.insert(
                    "preinstalledToolsAutoInstall".to_owned(),
                    Value::Bool(enabled),
                );
            }
            if let Some(disabled) = &normalized.preinstalled_tools_agent_disabled {
                map.insert("preinstalledToolsAgentDisabled".to_owned(), json!(disabled));
            }
            Ok(())
        })
        .map_err(|_| {
            eprintln!(
                "witcode: preinstalled tools settings save failed; keeping existing setting.json"
            );
            PreinstalledError::storage("setting.json write failed")
        })
    }
}

// ---------------------------------------------------------------------------
// Catalog injection
// ---------------------------------------------------------------------------

/// Provider backed by an injected catalog file (array or host envelope).
struct LocalCatalogManifestProvider {
    platform: PreinstalledToolPlatform,
    arch: PreinstalledToolArch,
    env_path: Option<PathBuf>,
    app_path: PathBuf,
    resource_path: Option<PathBuf>,
    download_base_urls_env: Option<String>,
}

impl LocalCatalogManifestProvider {
    /// Order: explicit env file override (authoritative even if missing/corrupt), then
    /// `<app_data_dir>/preinstalled-tools/catalog.json`, then the resource copy.
    fn select_path(&self) -> Option<PathBuf> {
        if let Some(path) = &self.env_path {
            return Some(path.clone());
        }
        if self.app_path.exists() {
            return Some(self.app_path.clone());
        }
        if let Some(path) = &self.resource_path {
            if path.exists() {
                return Some(path.clone());
            }
        }
        None
    }
}

impl ManifestProvider for LocalCatalogManifestProvider {
    fn load(&self) -> Result<Option<Vec<PreinstalledToolConfiguration>>, PreinstalledError> {
        let Some(path) = self.select_path() else {
            eprintln!("witcode: preinstalled tools catalog missing; manifest unavailable");
            return Ok(None);
        };
        let raw = match std::fs::read_to_string(&path) {
            Ok(raw) => raw,
            Err(error) => {
                eprintln!(
                    "witcode: preinstalled tools catalog unreadable (kind={:?}); manifest unavailable",
                    error.kind()
                );
                return Ok(None);
            }
        };
        match parse_catalog_document(
            &raw,
            self.platform,
            self.arch,
            self.download_base_urls_env.as_deref(),
        ) {
            Ok(tools) => Ok(Some(tools)),
            Err(reason) => {
                eprintln!(
                    "witcode: preinstalled tools catalog invalid ({reason}); manifest unavailable"
                );
                Ok(None)
            }
        }
    }
}

fn parse_download_base_urls(raw: &str) -> Vec<String> {
    raw.split(|ch: char| ch == ',' || ch.is_whitespace())
        .map(str::trim)
        .filter(|part| !part.is_empty())
        .map(str::to_owned)
        .collect()
}

fn parse_catalog_document(
    raw: &str,
    platform: PreinstalledToolPlatform,
    arch: PreinstalledToolArch,
    download_base_urls_env: Option<&str>,
) -> Result<Vec<PreinstalledToolConfiguration>, &'static str> {
    let value: Value = serde_json::from_str(raw).map_err(|_| "json")?;
    let (catalog_value, envelope_base_urls) = match value {
        Value::Array(_) => (value, None),
        Value::Object(mut object) => {
            let catalog = object.remove("catalog").ok_or("envelope-missing-catalog")?;
            if !object.keys().all(|key| key == "downloadBaseUrls") {
                return Err("envelope-unknown-field");
            }
            let base_urls = match object.remove("downloadBaseUrls") {
                None => None,
                Some(Value::Array(items)) => {
                    let mut urls = Vec::with_capacity(items.len());
                    for item in items {
                        let Some(url) = item.as_str() else {
                            return Err("envelope-invalid-base-urls");
                        };
                        urls.push(url.to_owned());
                    }
                    Some(urls)
                }
                Some(_) => return Err("envelope-invalid-base-urls"),
            };
            (catalog, base_urls)
        }
        _ => return Err("catalog-root-shape"),
    };
    if !catalog_value.is_array() {
        return Err("catalog-not-array");
    }
    let env_base_urls = download_base_urls_env
        .map(parse_download_base_urls)
        .filter(|urls| !urls.is_empty());
    let download_base_urls = env_base_urls.or(envelope_base_urls).unwrap_or_default();
    let catalog = parse_catalog_json(&catalog_value).map_err(|_| "catalog-schema")?;
    let resolved =
        resolve_preinstalled_tools_catalog(&catalog, platform, arch, &download_base_urls)
            .map_err(|_| "catalog-validation")?;
    if resolved.download_base_urls_error.is_some() {
        eprintln!(
            "witcode: preinstalled tools download base urls invalid; tools remain without targets"
        );
    }
    Ok(resolved.tools)
}

// ---------------------------------------------------------------------------
// Runtime
// ---------------------------------------------------------------------------

fn env_trimmed(key: &str) -> Option<String> {
    std::env::var(key)
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
}

/// Mirrors shared `resolvePreinstalledToolsRelease`: debug builds use `development`,
/// release builds use `production`, and `WITCODE_RUNTIME_ENV=development` overrides both.
fn resolve_release_for(runtime_env: &str, debug_build: bool) -> PreinstalledToolsRelease {
    let product_flavor = if debug_build {
        PreinstalledToolsRelease::Development
    } else {
        PreinstalledToolsRelease::Production
    };
    resolve_preinstalled_tools_release(runtime_env.trim(), product_flavor)
}

fn resolve_release_from_env() -> PreinstalledToolsRelease {
    let runtime_env = std::env::var(RUNTIME_ENV_VAR).unwrap_or_default();
    resolve_release_for(&runtime_env, cfg!(debug_assertions))
}

/// Resolves the release `bin` directory `<data_root>/preinstalled-tools/<release>/bin` using
/// the same release rule as installation (build profile + `WITCODE_RUNTIME_ENV` override).
pub fn bin_dir_for_data_root(data_root: &Path) -> Result<PathBuf, PreinstalledError> {
    Ok(PreinstalledToolsPaths::resolve(data_root, resolve_release_from_env())?.bin_dir)
}

/// Production preinstalled tools `bin` directory under the Tauri app data dir (the same data
/// root `PreinstalledToolsRuntimeConfig::production` uses).
pub fn production_bin_dir(app: &AppHandle) -> Option<PathBuf> {
    let data_root = app.path().app_data_dir().ok()?;
    if !data_root.is_absolute() {
        return None;
    }
    bin_dir_for_data_root(&data_root).ok()
}

/// Finds the Node executable in a preinstalled tools `bin` directory, honoring Windows
/// executable extensions (mirrors `witcode-extension-supervisor` Node resolution).
pub fn resolve_preinstalled_node_binary(bin_dir: &Path) -> Option<PathBuf> {
    let extensions: &[&str] = if cfg!(windows) {
        &["", ".exe", ".cmd", ".bat", ".com"]
    } else {
        &[""]
    };
    for extension in extensions {
        let candidate = bin_dir.join(format!("node{extension}"));
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

/// Explicit runtime configuration (production resolves app dirs/env; tests inject temp dirs).
#[derive(Clone)]
pub struct PreinstalledToolsRuntimeConfig {
    pub data_root: PathBuf,
    pub config_dir: PathBuf,
    pub release: PreinstalledToolsRelease,
    pub catalog_env_path: Option<PathBuf>,
    pub catalog_app_path: PathBuf,
    pub catalog_resource_path: Option<PathBuf>,
    pub download_base_urls_env: Option<String>,
    pub transport: Option<Arc<dyn DownloadTransport>>,
    /// Honor a persisted `preinstalledToolsAutoInstall: true` by enqueueing prepares after
    /// startup (the installer process startup flag stays fail-closed off).
    pub auto_prepare: bool,
    /// When true, a successful start publishes a shared `PreinstalledEnvironment` snapshot for
    /// explicit per-spawn injection. Production enables this; `new` keeps it off so tests never
    /// publish a process-wide environment change.
    pub publish_environment: bool,
}

impl PreinstalledToolsRuntimeConfig {
    pub fn new(data_root: PathBuf, config_dir: PathBuf) -> Self {
        let catalog_app_path = data_root.join("preinstalled-tools").join("catalog.json");
        Self {
            data_root,
            config_dir,
            release: resolve_release_from_env(),
            catalog_env_path: None,
            catalog_app_path,
            catalog_resource_path: None,
            download_base_urls_env: None,
            transport: None,
            auto_prepare: true,
            publish_environment: false,
        }
    }

    /// Resolves production paths: `app_data_dir` for installed tools + catalog, the app
    /// `setting.json` config dir for settings, plus env overrides and the Tauri resource catalog.
    pub fn production(app: &AppHandle) -> Result<Self, &'static str> {
        let data_root = app
            .path()
            .app_data_dir()
            .map_err(|_| "app-data-dir-unavailable")?;
        if !data_root.is_absolute() {
            return Err("app-data-dir-not-absolute");
        }
        let config_dir =
            crate::platform::system::resolve_config_dir(app).ok_or("config-dir-unavailable")?;
        let catalog_app_path = data_root.join("preinstalled-tools").join("catalog.json");
        let catalog_resource_path = app
            .path()
            .resource_dir()
            .ok()
            .map(|dir| dir.join("preinstalled-tools").join("catalog.json"));
        Ok(Self {
            data_root,
            config_dir,
            release: resolve_release_from_env(),
            catalog_env_path: env_trimmed(CATALOG_ENV).map(PathBuf::from),
            catalog_app_path,
            catalog_resource_path,
            download_base_urls_env: std::env::var(DOWNLOAD_BASE_URLS_ENV).ok(),
            transport: None,
            auto_prepare: true,
            publish_environment: true,
        })
    }
}

enum RuntimeSlot {
    Initializing,
    Available { installer: Arc<Installer> },
    Unavailable { reason: &'static str },
}

/// Managed preinstalled-tools runtime holder shared by the platform bridge and exit cleanup.
pub struct PreinstalledToolsRuntime {
    slot: RwLock<RuntimeSlot>,
    disposed: AtomicBool,
    /// Serializes `start` state publication against `dispose_runtime` so a shutdown racing an
    /// in-flight `Installer::start` waits for the installer to be published or disposed.
    start_gate: AsyncMutex<()>,
    /// Serializes concurrent `dispose_runtime` calls (including waiting for the first disposer)
    /// and makes repeated disposal a no-op.
    dispose_gate: AsyncMutex<()>,
}

impl Default for PreinstalledToolsRuntime {
    fn default() -> Self {
        Self::new()
    }
}

impl PreinstalledToolsRuntime {
    pub fn new() -> Self {
        Self {
            slot: RwLock::new(RuntimeSlot::Initializing),
            disposed: AtomicBool::new(false),
            start_gate: AsyncMutex::new(()),
            dispose_gate: AsyncMutex::new(()),
        }
    }

    fn is_disposed(&self) -> bool {
        self.disposed.load(Ordering::SeqCst)
    }

    /// Current UI snapshot: available snapshots report `runtimeAvailable: true`; every
    /// unavailable/initializing state fails closed with a stable reason.
    pub fn snapshot(&self) -> Value {
        let installer = {
            let slot = self
                .slot
                .read()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            match &*slot {
                RuntimeSlot::Initializing => {
                    return unavailable_snapshot(RUNTIME_UNAVAILABLE_REASON);
                }
                RuntimeSlot::Unavailable { reason } => return unavailable_snapshot(reason),
                RuntimeSlot::Available { installer } => Arc::clone(installer),
            }
        };
        available_snapshot_value(&installer.state())
    }

    pub fn installer(&self) -> Option<Arc<Installer>> {
        let slot = self
            .slot
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        match &*slot {
            RuntimeSlot::Available { installer } => Some(Arc::clone(installer)),
            RuntimeSlot::Initializing | RuntimeSlot::Unavailable { .. } => None,
        }
    }

    pub fn is_available(&self) -> bool {
        matches!(
            &*self
                .slot
                .read()
                .unwrap_or_else(|poisoned| poisoned.into_inner()),
            RuntimeSlot::Available { .. }
        )
    }

    fn mark_available(&self, installer: Arc<Installer>) {
        let mut slot = self
            .slot
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *slot = RuntimeSlot::Available { installer };
    }

    pub(crate) fn mark_unavailable(&self, reason: &'static str) {
        let mut slot = self
            .slot
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *slot = RuntimeSlot::Unavailable { reason };
    }

    /// Starts the installer runtime with explicit configuration. On failure the runtime fails
    /// closed with `installer-init-failed` (never panics, never reports available).
    ///
    /// A `dispose_runtime` racing this call wins: an in-flight `Installer::start` result is
    /// disposed and the runtime is marked unavailable instead of publishing an installer nobody
    /// will dispose.
    pub async fn start(
        &self,
        config: PreinstalledToolsRuntimeConfig,
    ) -> Result<Arc<Installer>, PreinstalledError> {
        let installer = self
            .start_with(
                || start_installer(&config),
                |_installer| {
                    if config.publish_environment {
                        // `on_available` runs only after a real installer start. If paths are
                        // unusable, leave the shared handle unavailable (no marker).
                        if let Ok(paths) =
                            PreinstalledToolsPaths::resolve(&config.data_root, config.release)
                        {
                            crate::platform::publish_preinstalled_environment(paths.bin_dir);
                        }
                    }
                },
            )
            .await?;
        if config.auto_prepare {
            auto_prepare_saved_tools(&installer).await;
        }
        Ok(installer)
    }

    /// Shared start state machine (generic so tests can pause the installer future and verify
    /// disposal races). Holds `start_gate` while the installer future runs; when disposal won
    /// the race it disposes the new installer itself and marks the slot unavailable without
    /// calling `on_available`.
    async fn start_with<F, Fut, A>(
        &self,
        start: F,
        on_available: A,
    ) -> Result<Arc<Installer>, PreinstalledError>
    where
        F: FnOnce() -> Fut,
        Fut: std::future::Future<Output = Result<Arc<Installer>, PreinstalledError>>,
        A: FnOnce(&Arc<Installer>),
    {
        let _gate = self.start_gate.lock().await;
        if self.is_disposed() {
            self.mark_unavailable(RUNTIME_UNAVAILABLE_REASON);
            return Err(installer_disposed_error());
        }
        match start().await {
            Ok(installer) => {
                if self.is_disposed() {
                    if let Err(error) = installer.dispose().await {
                        log_dispose_error(&error);
                    }
                    self.mark_unavailable(RUNTIME_UNAVAILABLE_REASON);
                    return Err(installer_disposed_error());
                }
                self.mark_available(Arc::clone(&installer));
                on_available(&installer);
                Ok(installer)
            }
            Err(error) => {
                self.mark_unavailable(if self.is_disposed() {
                    RUNTIME_UNAVAILABLE_REASON
                } else {
                    RUNTIME_INIT_FAILED_REASON
                });
                Err(error)
            }
        }
    }
}

fn installer_disposed_error() -> PreinstalledError {
    PreinstalledError::invalid_input("installer disposed")
}

fn log_dispose_error(error: &PreinstalledError) {
    eprintln!(
        "witcode: preinstalled tools dispose failed: kind={} code={}",
        error.kind().debug_name(),
        error.code().as_str()
    );
}

/// Prepends `entry` to a `PATH`-style value, preserving existing entries in order and moving
/// any duplicate of `entry` to the front so repeated calls are idempotent.
///
/// Delegates separator/quoting rules to `std::env::split_paths` / `std::env::join_paths`
/// (for example Windows `join_paths` quotes entries containing `;` and rejects `"`).
pub fn prepend_path_entry(
    current: Option<&OsStr>,
    entry: &Path,
) -> Result<OsString, std::env::JoinPathsError> {
    let mut entries: Vec<PathBuf> = Vec::with_capacity(1);
    entries.push(entry.to_path_buf());
    if let Some(current) = current {
        if !current.is_empty() {
            for existing in std::env::split_paths(current) {
                if existing != entry {
                    entries.push(existing);
                }
            }
        }
    }
    std::env::join_paths(entries)
}

/// Builds the production download transport, applying persisted app proxy settings from
/// `config_dir/setting.json` (see the shared `witcode-settings` proxy rules).
///
/// Missing settings files mean "no proxy configured" and keep reqwest's system-proxy
/// behaviour. Invalid proxy/CA fields, unreadable settings JSON and SOCKS proxies fail
/// transport construction with a fixed, credential-free detail instead of falling back to a
/// direct connection.
fn build_download_transport(config_dir: &Path) -> Result<ReqwestTransport, PreinstalledError> {
    let setting_file = config_dir.join("setting.json");
    let proxy = load_proxy_settings_from_files(&setting_file, &setting_file)
        .map_err(|error| proxy_configuration_error(&error))?;
    ReqwestTransport::new(ReqwestTransportConfig {
        proxy,
        ..ReqwestTransportConfig::default()
    })
}

async fn start_installer(
    config: &PreinstalledToolsRuntimeConfig,
) -> Result<Arc<Installer>, PreinstalledError> {
    let platform = PreinstalledToolPlatform::current()?;
    let arch = PreinstalledToolArch::current()?;
    let transport: Arc<dyn DownloadTransport> = match &config.transport {
        Some(transport) => Arc::clone(transport),
        None => Arc::new(build_download_transport(&config.config_dir)?),
    };
    let provider = LocalCatalogManifestProvider {
        platform,
        arch,
        env_path: config.catalog_env_path.clone(),
        app_path: config.catalog_app_path.clone(),
        resource_path: config.catalog_resource_path.clone(),
        download_base_urls_env: config.download_base_urls_env.clone(),
    };
    let options = InstallerOptions::new(
        config.data_root.clone(),
        config.release,
        ManifestInput::Provider(Arc::new(provider)),
        transport,
    )
    .with_auto_prepare(false)
    .with_platform(platform, arch)
    .with_settings_store(Arc::new(AppSettingsStore::new(config.config_dir.clone())));
    Installer::start(options).await
}

async fn auto_prepare_saved_tools(installer: &Arc<Installer>) {
    let state = installer.state();
    if !state.auto_install_enabled {
        return;
    }
    for tool in state.tools {
        if tool.target.is_none() {
            continue;
        }
        if let Err(error) = installer
            .execute_command(PreinstalledToolsCommand::Prepare {
                tool_id: tool.tool_id.clone(),
            })
            .await
        {
            eprintln!(
                "witcode: preinstalled tools auto prepare skipped: tool={} kind={}",
                tool.tool_id,
                error.kind().debug_name()
            );
        }
    }
}

enum RuntimeCommandTarget {
    Ready(Arc<Installer>),
    Initializing,
    Unavailable,
}

impl PreinstalledToolsRuntime {
    fn command_target(&self) -> RuntimeCommandTarget {
        let slot = self
            .slot
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        match &*slot {
            RuntimeSlot::Available { installer } => {
                RuntimeCommandTarget::Ready(Arc::clone(installer))
            }
            RuntimeSlot::Initializing => RuntimeCommandTarget::Initializing,
            RuntimeSlot::Unavailable { .. } => RuntimeCommandTarget::Unavailable,
        }
    }
}

/// Executes a validated command against the live installer and returns the latest snapshot.
///
/// Called from async platform command workers (never the UI thread); the installer future is
/// awaited there and may enqueue its own background prepare task.
pub async fn execute_command(
    runtime: &Arc<PreinstalledToolsRuntime>,
    command: PreinstalledToolsCommand,
) -> Result<Value, String> {
    let installer = match runtime.command_target() {
        RuntimeCommandTarget::Ready(installer) => installer,
        RuntimeCommandTarget::Initializing => {
            return Err(command_not_ready_error(command.command_type()));
        }
        RuntimeCommandTarget::Unavailable => {
            return Err(command_unavailable_error(command.command_type()));
        }
    };
    match installer.execute_command(command).await {
        Ok(state) => Ok(available_snapshot_value(&state)),
        Err(error) => Err(command_error_message(&error)),
    }
}

/// Bounded exit cleanup. Marks the runtime disposed, waits for an in-flight `start()` under
/// `start_gate`, and disposes the published installer (cancels/waits tasks) if one exists.
///
/// Idempotent: `dispose_gate` serializes repeated calls, and a runtime/installer that is
/// already disposed is skipped. `start_gate` is released before awaiting
/// `installer.dispose()` so shutdown waits cannot deadlock against a starting task.
pub async fn dispose_runtime(runtime: Arc<PreinstalledToolsRuntime>) {
    runtime.disposed.store(true, Ordering::SeqCst);
    let _dispose = runtime.dispose_gate.lock().await;
    let installer = {
        let _start = runtime.start_gate.lock().await;
        runtime.installer()
    };
    let Some(installer) = installer else {
        return;
    };
    if installer.is_disposed() {
        return;
    }
    if let Err(error) = installer.dispose().await {
        log_dispose_error(&error);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ForwarderAction {
    Publish,
    Ignore,
    Exit,
}

/// Pure state machine for the `onPreinstalledToolsState` forwarding loop.
///
/// Disposal always exits, even though the installer's `broadcast::Sender` lives inside the
/// `Arc<Installer>` held by both the runtime slot and this task (so the channel itself never
/// closes). Core `Installer::dispose()` emits a final `Log` event which wakes a loop blocked in
/// `recv()`, and the loop also checks disposal before awaiting the next event.
fn forwarder_action(
    runtime_disposed: bool,
    installer_disposed: bool,
    event: &Result<InstallerEvent, tokio::sync::broadcast::error::RecvError>,
) -> ForwarderAction {
    if runtime_disposed || installer_disposed {
        return ForwarderAction::Exit;
    }
    match event {
        Ok(InstallerEvent::State(_)) | Ok(InstallerEvent::Progress(_)) => ForwarderAction::Publish,
        Ok(InstallerEvent::Initialized) | Ok(InstallerEvent::Log { .. }) => ForwarderAction::Ignore,
        Err(tokio::sync::broadcast::error::RecvError::Closed) => ForwarderAction::Exit,
        Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => ForwarderAction::Publish,
    }
}

fn publish_snapshot_if_changed(
    app: &AppHandle,
    runtime: &PreinstalledToolsRuntime,
    last_emitted: &mut Option<Value>,
) {
    let _order = crate::platform::lock_platform_event_order();
    let snapshot = runtime.snapshot();
    if last_emitted.as_ref() == Some(&snapshot) {
        return;
    }
    let manager = app.state::<crate::platform::PlatformManager>();
    crate::platform::emit_platform_event_locked(
        app,
        &manager,
        "onPreinstalledToolsState",
        snapshot.clone(),
    );
    *last_emitted = Some(snapshot);
}

async fn start_and_forward(
    app: &AppHandle,
    runtime: &Arc<PreinstalledToolsRuntime>,
    config: PreinstalledToolsRuntimeConfig,
) -> Result<(), PreinstalledError> {
    let installer = runtime.start(config).await?;
    if runtime.is_disposed() {
        return Ok(());
    }
    let mut events = installer.subscribe();
    let mut last_emitted = None;
    publish_snapshot_if_changed(app, runtime, &mut last_emitted);
    if runtime.is_disposed() {
        return Ok(());
    }
    let forward_app = app.clone();
    let forward_runtime = Arc::clone(runtime);
    let forward_installer = Arc::clone(&installer);
    tauri::async_runtime::spawn(async move {
        let mut last = last_emitted;
        loop {
            if forward_runtime.is_disposed() || forward_installer.is_disposed() {
                break;
            }
            let event = events.recv().await;
            match forwarder_action(
                forward_runtime.is_disposed(),
                forward_installer.is_disposed(),
                &event,
            ) {
                ForwarderAction::Publish => {
                    // Re-read the authoritative snapshot under the ordering lock so a new
                    // subscriber's replay can never be followed by a stale queued snapshot.
                    publish_snapshot_if_changed(&forward_app, &forward_runtime, &mut last);
                }
                ForwarderAction::Ignore => {}
                ForwarderAction::Exit => break,
            }
        }
    });
    Ok(())
}

/// Initializes the production runtime off the setup thread and wires installer events to
/// `onPreinstalledToolsState`. Failures keep the honest unavailable snapshot and log a
/// path-free reason.
pub fn initialize_in_background(app: &AppHandle, runtime: Arc<PreinstalledToolsRuntime>) {
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        if runtime.is_disposed() {
            return;
        }
        let config = match PreinstalledToolsRuntimeConfig::production(&app) {
            Ok(config) => config,
            Err(reason) => {
                if runtime.is_disposed() {
                    return;
                }
                eprintln!("witcode: preinstalled tools runtime unavailable: {reason}");
                runtime.mark_unavailable(RUNTIME_INIT_FAILED_REASON);
                publish_snapshot_if_changed(&app, &runtime, &mut None);
                return;
            }
        };
        if let Err(error) = start_and_forward(&app, &runtime, config).await {
            if runtime.is_disposed() {
                return;
            }
            eprintln!(
                "witcode: preinstalled tools runtime init failed: kind={} code={}",
                error.kind().debug_name(),
                error.code().as_str()
            );
            publish_snapshot_if_changed(&app, &runtime, &mut None);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    use witcode_preinstalled::{
        CancellationToken, DownloadFuture, DownloadOptions, InstallProgress, LogLevel,
    };

    static NEXT_UNIT_TEMP_ID: AtomicUsize = AtomicUsize::new(1);

    struct UnitTempDir {
        path: PathBuf,
    }

    impl UnitTempDir {
        fn new(label: &str) -> Self {
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|duration| duration.as_nanos())
                .unwrap_or_default();
            let id = NEXT_UNIT_TEMP_ID.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "witcode-preinstalled-unit-{label}-{}-{id}-{nanos}",
                std::process::id()
            ));
            std::fs::create_dir_all(&path).expect("create unit temp dir");
            Self { path }
        }

        fn path(&self) -> &Path {
            &self.path
        }
    }

    impl Drop for UnitTempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }

    struct UnitNoopTransport;

    impl DownloadTransport for UnitNoopTransport {
        fn download<'a>(
            &'a self,
            _url: &'a str,
            _destination: &'a Path,
            _options: &'a DownloadOptions,
            _cancel: &'a CancellationToken,
            _progress: &'a (dyn Fn(u64) + Send + Sync),
        ) -> DownloadFuture<'a> {
            Box::pin(async { Err(PreinstalledError::network("test transport disabled")) })
        }
    }

    fn unit_test_config(root: &Path) -> PreinstalledToolsRuntimeConfig {
        let mut config =
            PreinstalledToolsRuntimeConfig::new(root.join("data"), root.join("config"));
        config.release = PreinstalledToolsRelease::Production;
        config.transport = Some(Arc::new(UnitNoopTransport));
        config.auto_prepare = false;
        config.publish_environment = false;
        config
    }

    fn platform_token() -> &'static str {
        match PreinstalledToolPlatform::current().expect("platform") {
            PreinstalledToolPlatform::Win32 => "win32",
            PreinstalledToolPlatform::Darwin => "darwin",
            PreinstalledToolPlatform::Linux => "linux",
        }
    }

    fn arch_token() -> &'static str {
        match PreinstalledToolArch::current().expect("arch") {
            PreinstalledToolArch::X64 => "x64",
            PreinstalledToolArch::Arm64 => "arm64",
        }
    }

    fn catalog_json(tool_id: &str) -> String {
        json!([{
            "toolId": tool_id,
            "displayName": "Tool A",
            "resources": [{
                "toolId": tool_id,
                "resourceId": format!("{tool_id}-1.0.0"),
                "version": "1.0.0",
                "platforms": [{ "platform": platform_token(), "arch": arch_token() }],
                "binaryArch": arch_token(),
                "installedSizeBytes": 1024,
                "requiredFiles": ["bin/tool"],
                "entries": [{ "name": "tool", "target": "bin/tool", "args": [], "env": [] }],
                "runtimeChecks": [{
                    "entry": "tool",
                    "args": [],
                    "expectedOutput": "ok",
                    "timeoutMs": 1000
                }],
                "archive": {
                    "format": "tar.gz",
                    "sizeBytes": 256,
                    "sha256": "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
                    "path": format!("archives/{tool_id}.tar.gz")
                }
            }]
        }])
        .to_string()
    }

    #[test]
    fn preinstalled_release_for_matches_build_and_runtime_override_rules() {
        assert_eq!(
            resolve_release_for("", true),
            PreinstalledToolsRelease::Development
        );
        assert_eq!(
            resolve_release_for("", false),
            PreinstalledToolsRelease::Production
        );
        assert_eq!(
            resolve_release_for("development", false),
            PreinstalledToolsRelease::Development
        );
        assert_eq!(
            resolve_release_for("  development  ", false),
            PreinstalledToolsRelease::Development
        );
        assert_eq!(
            resolve_release_for("production", true),
            PreinstalledToolsRelease::Development
        );
        assert_eq!(
            resolve_release_for("preview", false),
            PreinstalledToolsRelease::Production
        );
    }

    #[test]
    fn preinstalled_node_binary_resolution_honors_platform_extensions() {
        let root = UnitTempDir::new("preinstalled-node");
        assert!(resolve_preinstalled_node_binary(root.path()).is_none());
        let (name, expected) = if cfg!(windows) {
            ("node.exe", "node.exe")
        } else {
            ("node", "node")
        };
        std::fs::write(root.path().join(name), b"").expect("write node stub");
        assert_eq!(
            resolve_preinstalled_node_binary(root.path()).as_deref(),
            Some(root.path().join(expected).as_path())
        );
    }

    #[test]
    fn state_snapshot_reports_installer_runtime_unavailable() {
        let snapshot = state_snapshot();
        assert_eq!(
            snapshot,
            json!({
                "autoInstallEnabled": false,
                "tools": [],
                "runtimeAvailable": false,
                "unavailableReason": RUNTIME_UNAVAILABLE_REASON,
            })
        );
        assert_eq!(RUNTIME_UNAVAILABLE_REASON, "installer-runtime-unavailable");
        assert_eq!(RUNTIME_INIT_FAILED_REASON, "installer-init-failed");
        assert!(snapshot["tools"].as_array().is_some_and(Vec::is_empty));
        assert_eq!(snapshot["autoInstallEnabled"], json!(false));
        let text = snapshot.to_string();
        assert!(
            !text.contains('\\') && !text.contains('/'),
            "snapshot leaked a path-like value: {text}"
        );
    }

    #[test]
    fn commands_parse_strictly() {
        assert_eq!(
            parse_command(&json!({ "type": "set-auto-install", "enabled": true })).unwrap(),
            PreinstalledToolsCommand::SetAutoInstall { enabled: true }
        );
        assert_eq!(
            parse_command(
                &json!({ "type": "set-agent-enabled", "toolId": "ripgrep", "enabled": false })
            )
            .unwrap(),
            PreinstalledToolsCommand::SetAgentEnabled {
                tool_id: "ripgrep".to_owned(),
                enabled: false,
            }
        );
        for command_type in ["sync-entries", "prepare", "cancel", "delete"] {
            let parsed = parse_command(&json!({ "type": command_type, "toolId": "node-20" }))
                .unwrap_or_else(|error| panic!("{command_type}: {error}"));
            assert_eq!(parsed.command_type(), command_type);
        }

        for bad in [
            json!(null),
            json!("prepare"),
            json!({}),
            json!({ "type": "unknown" }),
            json!({ "type": "set-auto-install" }),
            json!({ "type": "set-auto-install", "enabled": "yes" }),
            json!({ "type": "set-auto-install", "enabled": true, "extra": 1 }),
            json!({ "type": "prepare" }),
            json!({ "type": "prepare", "toolId": "Bad_ID" }),
            json!({ "type": "prepare", "toolId": "-bad" }),
            json!({ "type": "prepare", "toolId": "a".repeat(81) }),
            json!({ "type": "prepare", "toolId": "ok", "extra": true }),
            json!({ "type": "set-agent-enabled", "toolId": "ok" }),
            json!({ "type": "set-agent-enabled", "toolId": "ok", "enabled": 1 }),
        ] {
            assert!(parse_command(&bad).is_err(), "expected rejection for {bad}");
        }
    }

    #[test]
    fn every_command_fails_explicitly() {
        for raw in [
            json!({ "type": "set-auto-install", "enabled": true }),
            json!({ "type": "set-agent-enabled", "toolId": "ripgrep", "enabled": false }),
            json!({ "type": "sync-entries", "toolId": "ripgrep" }),
            json!({ "type": "prepare", "toolId": "ripgrep" }),
            json!({ "type": "cancel", "toolId": "ripgrep" }),
            json!({ "type": "delete", "toolId": "ripgrep" }),
        ] {
            let command = parse_command(&raw).unwrap_or_else(|error| panic!("{raw}: {error}"));
            let error = command_unavailable_error(command.command_type());
            assert!(error.contains("unavailable"), "{error}");
            assert!(error.contains(RUNTIME_UNAVAILABLE_MESSAGE), "{error}");
            assert!(error.contains(command.command_type()), "{error}");
            assert!(!error.chars().any(char::is_control), "{error}");
            assert!(error.len() < 300, "error was not bounded: {}", error.len());
            assert!(
                !error.contains('\\') && !error.contains('/'),
                "error leaked a path-like value: {error}"
            );
        }
    }

    #[test]
    fn invalid_command_errors_are_bounded_and_sanitized() {
        let long = format!("bad\n\t{}", "x".repeat(500));
        let error = parse_command(&json!({ "type": long.clone() })).unwrap_err();
        assert!(error.contains("unsupported command type 'bad  "));
        assert!(error.len() < 300, "error was not bounded: {}", error.len());
        assert!(!error.chars().any(char::is_control));

        let mut object = serde_json::Map::new();
        object.insert("type".to_owned(), json!("prepare"));
        object.insert("toolId".to_owned(), json!("ripgrep"));
        object.insert(format!("extra-{}", "y".repeat(500)), json!(true));
        let error = parse_command(&Value::Object(object)).unwrap_err();
        assert!(error.contains("unknown field 'extra-"));
        assert!(error.len() < 300, "error was not bounded: {}", error.len());
        assert!(!error.chars().any(char::is_control));

        // `set-agent-enabled` goes through `required_bool` first; cover its unknown-field path.
        let mut object = serde_json::Map::new();
        object.insert("type".to_owned(), json!("set-agent-enabled"));
        object.insert("enabled".to_owned(), json!(true));
        object.insert(format!("weird\n{}", "w".repeat(500)), json!(true));
        let error = parse_command(&Value::Object(object)).unwrap_err();
        assert!(error.contains("unknown field 'weird "));
        assert!(error.len() < 300, "error was not bounded: {}", error.len());
        assert!(!error.chars().any(char::is_control));

        let error = command_unavailable_error(&long);
        assert!(error.contains(RUNTIME_UNAVAILABLE_MESSAGE));
        assert!(error.contains("bad"));
        assert!(error.len() < 300, "error was not bounded: {}", error.len());
        assert!(!error.chars().any(char::is_control));
    }

    #[test]
    fn command_errors_are_bounded_and_path_free() {
        let error = command_error_message(&PreinstalledError::invalid_input("unknown tool id"));
        assert!(error.contains("(runtime)"));
        assert!(error.contains("unknown tool id"));
        assert!(!error.contains('/') && !error.contains('\\'));
        assert!(!error.chars().any(char::is_control));
        assert!(error.len() < 400);

        let unsafe_detail = PreinstalledError::storage("C:\\Users\\secret\\setting.json");
        let error = command_error_message(&unsafe_detail);
        assert!(!error.contains("secret"));
        assert!(!error.contains("Users"));
        assert!(!error.contains('\\'));
        // The only colon is the fixed `failed (<code>):` separator; the rejected detail must
        // never be appended (the previous assertion was tautological).
        assert_eq!(error.matches(':').count(), 1, "{error}");
        assert!(error.ends_with("预装工具状态保存失败。"), "{error}");
        assert!(error.len() < 400);

        // A safe detail (no path separators/colons/controls) is still appended.
        let safe_detail = PreinstalledError::storage("setting.json");
        let error = command_error_message(&safe_detail);
        assert_eq!(error.matches(':').count(), 2, "{error}");
        assert!(error.ends_with(": setting.json"), "{error}");

        // Explicit boundary checks: colon, slash, backslash, control, blank, overlong.
        assert!(!is_safe_error_detail("stage=storage:secret"));
        assert!(!is_safe_error_detail("C:/Users/secret/setting.json"));
        assert!(!is_safe_error_detail("C:\\Users\\secret\\setting.json"));
        assert!(!is_safe_error_detail("bad\ndetail"));
        assert!(!is_safe_error_detail("   "));
        let overlong = "x".repeat(161);
        assert!(!is_safe_error_detail(&overlong));
        assert!(is_safe_error_detail("stage=storage io=PermissionDenied"));
    }

    #[test]
    fn catalog_document_accepts_arrays_and_envelopes() {
        let platform = PreinstalledToolPlatform::current().unwrap();
        let arch = PreinstalledToolArch::current().unwrap();
        let array: Value = serde_json::from_str(&catalog_json("tool-a")).unwrap();
        let tools = parse_catalog_document(
            &array.to_string(),
            platform,
            arch,
            Some("https://env.example.test/base"),
        )
        .unwrap();
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0].tool_id, "tool-a");
        let manifest = tools[0].manifest.as_ref().expect("manifest resolved");
        assert_eq!(
            manifest.download_urls,
            vec!["https://env.example.test/base/archives/tool-a.tar.gz".to_owned()]
        );

        let envelope = json!({
            "downloadBaseUrls": ["https://cdn.example.test/root/"],
            "catalog": array.clone(),
        });
        let tools = parse_catalog_document(&envelope.to_string(), platform, arch, None).unwrap();
        let manifest = tools[0].manifest.as_ref().expect("manifest resolved");
        assert_eq!(
            manifest.download_urls,
            vec!["https://cdn.example.test/root/archives/tool-a.tar.gz".to_owned()]
        );

        // Environment list overrides envelope bases (comma/whitespace separated).
        let tools = parse_catalog_document(
            &envelope.to_string(),
            platform,
            arch,
            Some(" https://one.example.test , https://two.example.test/x "),
        )
        .unwrap();
        let manifest = tools[0].manifest.as_ref().expect("manifest resolved");
        assert_eq!(
            manifest.download_urls,
            vec![
                "https://one.example.test/archives/tool-a.tar.gz".to_owned(),
                "https://two.example.test/x/archives/tool-a.tar.gz".to_owned(),
            ]
        );

        // Invalid base URLs keep the catalog tools but drop targets (never delete installed).
        let invalid = json!({ "downloadBaseUrls": ["ftp://bad"], "catalog": array.clone() });
        let tools = parse_catalog_document(&invalid.to_string(), platform, arch, None).unwrap();
        assert_eq!(tools.len(), 1);
        assert!(tools[0].manifest.is_none());

        // Empty catalog is valid and resolves to Some(empty).
        let tools = parse_catalog_document("[]", platform, arch, None).unwrap();
        assert!(tools.is_empty());

        assert_eq!(
            parse_catalog_document("not json", platform, arch, None).unwrap_err(),
            "json"
        );
        assert_eq!(
            parse_catalog_document("{}", platform, arch, None).unwrap_err(),
            "envelope-missing-catalog"
        );
        assert_eq!(
            parse_catalog_document(
                &json!({ "catalog": array, "extra": true }).to_string(),
                platform,
                arch,
                None
            )
            .unwrap_err(),
            "envelope-unknown-field"
        );
        assert_eq!(
            parse_catalog_document(
                &json!({ "catalog": array, "downloadBaseUrls": [1] }).to_string(),
                platform,
                arch,
                None
            )
            .unwrap_err(),
            "envelope-invalid-base-urls"
        );
        assert_eq!(
            parse_catalog_document(&json!({ "catalog": 1 }).to_string(), platform, arch, None)
                .unwrap_err(),
            "catalog-not-array"
        );
        assert_eq!(
            parse_catalog_document("[{}]", platform, arch, None).unwrap_err(),
            "catalog-schema"
        );
    }

    #[test]
    fn available_snapshot_value_marks_runtime_available_and_falls_back_closed() {
        let snapshot = available_snapshot_value(&PreinstalledToolsState::empty(true));
        assert_eq!(snapshot["runtimeAvailable"], json!(true));
        assert_eq!(snapshot["autoInstallEnabled"], json!(true));
        assert_eq!(snapshot["tools"], json!([]));
        assert!(snapshot.get("unavailableReason").is_none());

        // The serialization-failure fallback is the honest unavailable snapshot (never
        // `runtimeAvailable: true` with an empty tool list).
        let fallback = unavailable_snapshot(RUNTIME_UNAVAILABLE_REASON);
        assert_eq!(fallback["runtimeAvailable"], json!(false));
        assert_eq!(fallback["autoInstallEnabled"], json!(false));
        assert_eq!(fallback["tools"], json!([]));
        assert_eq!(
            fallback["unavailableReason"],
            json!(RUNTIME_UNAVAILABLE_REASON)
        );
    }

    #[test]
    fn prepend_path_entry_handles_missing_empty_and_existing_entries() {
        let entry = PathBuf::from("preinstalled-tools")
            .join("production")
            .join("bin");
        assert_eq!(
            std::env::split_paths(&prepend_path_entry(None, &entry).unwrap()).collect::<Vec<_>>(),
            vec![entry.clone()]
        );
        assert_eq!(
            std::env::split_paths(&prepend_path_entry(Some(OsStr::new("")), &entry).unwrap())
                .collect::<Vec<_>>(),
            vec![entry.clone()]
        );

        let first = PathBuf::from("existing tools").join("bin");
        let second = PathBuf::from("other").join("bin");
        let current = std::env::join_paths([first.as_os_str(), second.as_os_str()]).unwrap();
        let updated = prepend_path_entry(Some(current.as_os_str()), &entry).unwrap();
        assert_eq!(
            std::env::split_paths(&updated).collect::<Vec<_>>(),
            vec![entry, first, second]
        );
    }

    #[test]
    fn prepend_path_entry_is_idempotent_when_first_or_already_present() {
        let entry = PathBuf::from("witcode tools").join("bin");
        let first = PathBuf::from("system").join("bin");
        let second = PathBuf::from("user").join("bin");

        let already_first = std::env::join_paths([entry.as_os_str(), first.as_os_str()]).unwrap();
        let once = prepend_path_entry(Some(already_first.as_os_str()), &entry).unwrap();
        assert_eq!(
            std::env::split_paths(&once).collect::<Vec<_>>(),
            vec![entry.clone(), first.clone()]
        );
        let twice = prepend_path_entry(Some(once.as_os_str()), &entry).unwrap();
        assert_eq!(twice, once, "second prepend must be a no-op");

        let present_later =
            std::env::join_paths([first.as_os_str(), entry.as_os_str(), second.as_os_str()])
                .unwrap();
        let moved = prepend_path_entry(Some(present_later.as_os_str()), &entry).unwrap();
        assert_eq!(
            std::env::split_paths(&moved).collect::<Vec<_>>(),
            vec![entry.clone(), first, second]
        );
        assert_eq!(
            prepend_path_entry(Some(moved.as_os_str()), &entry).unwrap(),
            moved
        );
    }

    #[test]
    fn prepend_path_entry_follows_platform_join_paths_semantics() {
        let spaced = PathBuf::from("WitCode Tools").join("bin");
        let joined = prepend_path_entry(None, &spaced).unwrap();
        assert_eq!(
            std::env::split_paths(&joined).collect::<Vec<_>>(),
            vec![spaced]
        );

        // Windows `join_paths` quotes a `;` entry so `split_paths` round-trips it as one
        // entry; Unix treats `;` as an ordinary character. Either way the round-trip is exact.
        let semicolon = PathBuf::from("tools;shadow").join("bin");
        let joined = prepend_path_entry(None, &semicolon).unwrap();
        #[cfg(windows)]
        assert!(
            joined.to_string_lossy().contains('"'),
            "Windows join_paths must quote semicolon entries: {joined:?}"
        );
        assert_eq!(
            std::env::split_paths(&joined).collect::<Vec<_>>(),
            vec![semicolon]
        );

        #[cfg(windows)]
        {
            let quoted = PathBuf::from("bad\"quote").join("bin");
            assert!(
                prepend_path_entry(None, &quoted).is_err(),
                "Windows join_paths rejects quote characters"
            );
        }
    }

    #[test]
    fn forwarder_action_exits_when_disposed_and_classifies_events() {
        use tokio::sync::broadcast::error::RecvError;

        let state = Ok(InstallerEvent::State(PreinstalledToolsState::empty(true)));
        let progress = Ok(InstallerEvent::Progress(InstallProgress::Completed {
            tool_id: "tool-a".to_owned(),
            resource_id: "tool-a-1.0.0".to_owned(),
            version: "1.0.0".to_owned(),
        }));
        let initialized = Ok(InstallerEvent::Initialized);
        let log = Ok(InstallerEvent::Log {
            level: LogLevel::Info,
            message: "preinstalled tools runtime disposed".to_owned(),
        });
        let closed: Result<InstallerEvent, RecvError> = Err(RecvError::Closed);
        let lagged: Result<InstallerEvent, RecvError> = Err(RecvError::Lagged(2));

        assert_eq!(
            forwarder_action(false, false, &state),
            ForwarderAction::Publish
        );
        assert_eq!(
            forwarder_action(false, false, &progress),
            ForwarderAction::Publish
        );
        assert_eq!(
            forwarder_action(false, false, &initialized),
            ForwarderAction::Ignore
        );
        assert_eq!(
            forwarder_action(false, false, &log),
            ForwarderAction::Ignore
        );
        assert_eq!(
            forwarder_action(false, false, &closed),
            ForwarderAction::Exit
        );
        assert_eq!(
            forwarder_action(false, false, &lagged),
            ForwarderAction::Publish
        );

        for event in [&state, &progress, &initialized, &log, &closed, &lagged] {
            assert_eq!(
                forwarder_action(true, false, event),
                ForwarderAction::Exit,
                "runtime disposal must stop forwarding"
            );
            assert_eq!(
                forwarder_action(false, true, event),
                ForwarderAction::Exit,
                "installer disposal must stop forwarding"
            );
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn dispose_waits_for_inflight_start_and_disposes_unpublished_installer() {
        let root = UnitTempDir::new("dispose-start");
        let config = unit_test_config(root.path());
        let runtime = Arc::new(PreinstalledToolsRuntime::new());
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        let captured = Arc::new(std::sync::Mutex::new(None::<Arc<Installer>>));

        let start_runtime = Arc::clone(&runtime);
        let start_captured = Arc::clone(&captured);
        let start_task = tokio::spawn(async move {
            start_runtime
                .start_with(
                    move || async move {
                        let _ = entered_tx.send(());
                        let _ = release_rx.await;
                        let installer = start_installer(&config).await?;
                        *start_captured
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner()) =
                            Some(Arc::clone(&installer));
                        Ok(installer)
                    },
                    |_| {},
                )
                .await
        });
        entered_rx.await.expect("start future entered");

        let dispose_input = Arc::clone(&runtime);
        let dispose_task = tokio::spawn(async move { dispose_runtime(dispose_input).await });
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while !runtime.is_disposed() {
            assert!(
                tokio::time::Instant::now() < deadline,
                "dispose did not mark the runtime disposed"
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        tokio::task::yield_now().await;
        assert!(
            !dispose_task.is_finished(),
            "dispose must wait for the in-flight start to leave start_gate"
        );

        let _ = release_tx.send(());
        let start_result = start_task.await.expect("join start task");
        assert!(
            start_result.is_err(),
            "a start that raced dispose must not publish available"
        );
        dispose_task.await.expect("join dispose task");

        let installer = captured
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
            .expect("in-flight start created an installer");
        assert!(
            installer.is_disposed(),
            "the unpublished installer must be disposed by start"
        );
        assert!(runtime.installer().is_none());
        let snapshot = runtime.snapshot();
        assert_eq!(snapshot["runtimeAvailable"], json!(false));
        assert_eq!(snapshot["tools"], json!([]));
        assert_eq!(
            snapshot["unavailableReason"],
            json!(RUNTIME_UNAVAILABLE_REASON)
        );

        // A later dispose is a no-op and keeps the runtime unavailable.
        dispose_runtime(Arc::clone(&runtime)).await;
        assert!(installer.is_disposed());
        assert!(runtime.installer().is_none());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn start_after_dispose_fails_closed_without_running_start_work() {
        let root = UnitTempDir::new("disposed-start");
        let runtime = Arc::new(PreinstalledToolsRuntime::new());
        dispose_runtime(Arc::clone(&runtime)).await;

        let called = Arc::new(AtomicBool::new(false));
        let called_inner = Arc::clone(&called);
        let error = match runtime
            .start_with(
                move || async move {
                    called_inner.store(true, Ordering::SeqCst);
                    Err(PreinstalledError::invalid_input("start work must not run"))
                },
                |_| {},
            )
            .await
        {
            Ok(_) => panic!("start after dispose must fail"),
            Err(error) => error,
        };
        assert!(!called.load(Ordering::SeqCst));
        assert_eq!(error.kind().debug_name(), "invalid-input");
        assert_eq!(error.detail(), Some("installer disposed"));

        // The public path refuses identically and never publishes an available snapshot.
        let error = match runtime.start(unit_test_config(root.path())).await {
            Ok(_) => panic!("public start after dispose must fail"),
            Err(error) => error,
        };
        assert_eq!(error.detail(), Some("installer disposed"));
        assert!(runtime.installer().is_none());
        let snapshot = runtime.snapshot();
        assert_eq!(snapshot["runtimeAvailable"], json!(false));
        assert_eq!(
            snapshot["unavailableReason"],
            json!(RUNTIME_UNAVAILABLE_REASON)
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn dispose_runtime_disposes_published_installer_once() {
        let root = UnitTempDir::new("dispose-once");
        let runtime = Arc::new(PreinstalledToolsRuntime::new());
        let installer = runtime
            .start(unit_test_config(root.path()))
            .await
            .expect("start runtime");
        assert!(runtime.is_available());
        let mut events = installer.subscribe();

        dispose_runtime(Arc::clone(&runtime)).await;
        dispose_runtime(Arc::clone(&runtime)).await;

        assert!(installer.is_disposed());
        let mut log_events = 0;
        while let Ok(event) = events.try_recv() {
            if matches!(event, InstallerEvent::Log { .. }) {
                log_events += 1;
            }
        }
        assert_eq!(log_events, 1, "core dispose must run only once");
    }
}
