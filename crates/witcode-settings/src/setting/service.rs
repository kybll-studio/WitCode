//! Native port of upstream `settingService.ts` plus the Host-private
//! `ObservableSettingService` update event port.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::Serialize;
use serde_json::{Map, Value};
use tokio::sync::Mutex as AsyncMutex;
use uuid::Uuid;
use witcode_rpc::Error;
use witcode_storage::atomic_file::{
    atomic_write_private_text_file, atomic_write_text, with_file_lock, AtomicWriteOptions,
};
use witcode_storage::error::{
    DATA_BASE_DIR_MIGRATION_SYMLINK_ERROR_CODE, DATA_BASE_DIR_MIGRATION_UNVERIFIED_ERROR_CODE,
};
use witcode_storage::paths::{
    current_platform_node_name, resolve_lexical_path, validate_data_base_dir_target_with,
    WitcodePaths, DATA_ROOT_DIR_NAME,
};

use crate::error::{
    invalid_argument, migration_error, migration_symlink, path_string, storage_error, ServiceResult,
};
use crate::setting::error::AppSettingsSchemaError;
use crate::setting::schema::{
    build_persisted_settings, migrate_legacy_account_connection_settings, normalize_settings_patch,
    parse_settings, should_persist_migrations, validate_expected_account_settings, AppSettings,
};
use crate::wire::json_integer;

pub const USER_INSTRUCTIONS_MAX_BYTES: usize = 102_400;
pub const USER_INSTRUCTIONS_TOO_LARGE_ERROR_CODE: &str = "user_instructions_too_large";
const MAX_RECENT_PROJECTS: usize = 10;
const SETTINGS_PARSE_RETRY_DELAY_MS: u64 = 300;
const SETTINGS_PARSE_RETRY_COUNT: usize = 3;
const TASKS_INDEX_FILE: &str = "tasks-index.sqlite";
const MIGRATION_RECEIPT: &str = ".data-directory-migration.jsonl";
const TASKS_INDEX_SIDECARS: [&str; 3] = ["-wal", "-shm", "-journal"];

const DATA_BASE_DIR_MANAGED_ERROR: &str = "Use the Desktop data directory migration command";

/// Callback type for the Desktop Host private credential key sharing hook.
pub type ShareCredentialKeyFn = Arc<dyn Fn(&Path) -> ServiceResult<()> + Send + Sync>;

/// Callback type overriding data base directory target validation (tests / hosts).
pub type ValidateDataBaseDirFn = Arc<dyn Fn(&Path) -> ServiceResult<()> + Send + Sync>;

/// Result of `getUserInstructions`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UserInstructions {
    pub content: String,
    pub file_path: String,
}

/// Result of `saveUserInstructions`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UserInstructionsPath {
    pub file_path: String,
}

/// Payload of the Host-private `onDidUpdate` setting event.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SettingUpdatedEvent {
    pub keys: Vec<String>,
}

/// Options for [`SettingService`]. `paths` supplies the env/path snapshot used by
/// the upstream service (bootstrap settings file, agent instructions file, data base
/// directory validation).
pub struct SettingServiceOptions {
    pub paths: WitcodePaths,
    /// Defaults to `paths.bootstrap_setting_file()`.
    pub settings_file: PathBuf,
    /// Defaults to `paths.agent_user_instructions_file()`.
    pub user_instructions_file: PathBuf,
    /// Desktop Host injects `true` when it owns the data-directory migration flow.
    pub desktop_data_directory_managed: bool,
    /// Platform override for `validateDataBaseDirTarget` (`win32`, `linux`, ...).
    pub platform: String,
    /// Optional app install directory passed to the win32 validation.
    pub app_install_dir: Option<PathBuf>,
    /// Optional hook called after target copy, before committing the settings pointer.
    pub share_credential_key_with_data_root: Option<ShareCredentialKeyFn>,
    /// Optional override for target directory validation (defaults to witcode-storage).
    pub validate_data_base_dir_target: Option<ValidateDataBaseDirFn>,
    /// Delay between JSON parse retries (upstream 300ms; tests can shorten it).
    pub settings_parse_retry_delay_ms: u64,
}

impl SettingServiceOptions {
    pub fn new(paths: WitcodePaths) -> Self {
        let settings_file = paths.bootstrap_setting_file();
        let user_instructions_file = paths.agent_user_instructions_file();
        Self {
            platform: current_platform_node_name().to_string(),
            paths,
            settings_file,
            user_instructions_file,
            desktop_data_directory_managed: false,
            app_install_dir: None,
            share_credential_key_with_data_root: None,
            validate_data_base_dir_target: None,
            settings_parse_retry_delay_ms: SETTINGS_PARSE_RETRY_DELAY_MS,
        }
    }
}

type UpdateListener = Arc<dyn Fn(SettingUpdatedEvent) + Send + Sync>;

#[derive(Debug, Clone)]
struct SettingsReadResult {
    settings: AppSettings,
    needs_migration_persist: bool,
}

/// Native implementation of upstream `ISettingService`.
pub struct SettingService {
    settings_file: PathBuf,
    user_instructions_file: PathBuf,
    paths: WitcodePaths,
    desktop_data_directory_managed: bool,
    platform: String,
    app_install_dir: Option<PathBuf>,
    share_credential_key_with_data_root: Option<ShareCredentialKeyFn>,
    validate_data_base_dir_target: Option<ValidateDataBaseDirFn>,
    retry_delay_ms: u64,
    update_queue: AsyncMutex<()>,
    user_instructions_queue: AsyncMutex<()>,
    current_base_dir: Mutex<PathBuf>,
    listeners: Mutex<HashMap<u64, UpdateListener>>,
    next_listener_id: AtomicU64,
}

impl SettingService {
    pub fn new(options: SettingServiceOptions) -> Self {
        let current_base_dir = options.paths.data_base_dir().to_path_buf();
        Self {
            settings_file: options.settings_file,
            user_instructions_file: options.user_instructions_file,
            paths: options.paths,
            desktop_data_directory_managed: options.desktop_data_directory_managed,
            platform: options.platform,
            app_install_dir: options.app_install_dir,
            share_credential_key_with_data_root: options.share_credential_key_with_data_root,
            validate_data_base_dir_target: options.validate_data_base_dir_target,
            retry_delay_ms: options.settings_parse_retry_delay_ms,
            update_queue: AsyncMutex::new(()),
            user_instructions_queue: AsyncMutex::new(()),
            current_base_dir: Mutex::new(current_base_dir),
            listeners: Mutex::new(HashMap::new()),
            next_listener_id: AtomicU64::new(1),
        }
    }

    pub fn settings_file(&self) -> &Path {
        &self.settings_file
    }

    pub fn user_instructions_file(&self) -> &Path {
        &self.user_instructions_file
    }

    pub fn current_data_base_dir(&self) -> PathBuf {
        self.current_base_dir
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    // ── Host-private onDidUpdate observable port ──────────────────────────────

    /// Subscribes to successful `update` notifications. Returns a subscription id.
    pub fn subscribe_updates(&self, listener: UpdateListener) -> u64 {
        let id = self.next_listener_id.fetch_add(1, Ordering::SeqCst);
        self.listeners
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(id, listener);
        id
    }

    pub fn unsubscribe_updates(&self, id: u64) {
        self.listeners
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(&id);
    }

    fn emit_updated(&self, event: SettingUpdatedEvent) {
        let listeners: Vec<UpdateListener> = self
            .listeners
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .values()
            .cloned()
            .collect();
        for listener in listeners {
            listener(event.clone());
        }
    }

    // ── Settings read path ────────────────────────────────────────────────────

    fn default_read_result() -> SettingsReadResult {
        SettingsReadResult {
            settings: crate::setting::schema::default_settings(),
            needs_migration_persist: false,
        }
    }

    async fn quarantine_corrupt_settings_file(file: &Path, reason: &str) {
        let timestamp = chrono::Utc::now()
            .to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
            .replace([':', '.'], "-");
        let mut backup_os = file.as_os_str().to_os_string();
        backup_os.push(format!(".corrupt-{timestamp}"));
        let backup_path = PathBuf::from(backup_os);
        match tokio::fs::rename(file, &backup_path).await {
            Ok(()) => tracing::warn!(
                target: "witcode_settings::setting",
                "invalid settings json backed up: {} (error: {})",
                backup_path.display(),
                reason
            ),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => tracing::debug!(
                target: "witcode_settings::setting",
                "invalid settings json already quarantined by another reader, returning defaults"
            ),
            Err(error) => tracing::warn!(
                target: "witcode_settings::setting",
                "invalid settings json backup failed, returning defaults: {error}"
            ),
        }
    }

    async fn read_settings_with_meta(&self) -> SettingsReadResult {
        let file = self.settings_file.as_path();

        enum Attempt {
            Parsed(Value),
            Missing,
            Io(String),
            Parse(String),
        }

        async fn attempt(file: &Path) -> Attempt {
            match tokio::fs::read(file).await {
                Ok(bytes) => {
                    let text = String::from_utf8_lossy(&bytes);
                    match serde_json::from_str::<Value>(&text) {
                        Ok(value) => Attempt::Parsed(value),
                        Err(error) => Attempt::Parse(error.to_string()),
                    }
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => Attempt::Missing,
                Err(error) => Attempt::Io(error.to_string()),
            }
        }

        let mut last_error = String::new();
        let mut raw_value: Option<Value> = match attempt(file).await {
            Attempt::Parsed(value) => Some(value),
            Attempt::Missing => return Self::default_read_result(),
            Attempt::Io(error) => {
                tracing::warn!(
                    target: "witcode_settings::setting",
                    "reading settings failed, returning defaults: {error}"
                );
                return Self::default_read_result();
            }
            Attempt::Parse(error) => {
                last_error = error;
                None
            }
        };

        if raw_value.is_none() {
            for _ in 0..SETTINGS_PARSE_RETRY_COUNT {
                tokio::time::sleep(Duration::from_millis(self.retry_delay_ms)).await;
                match attempt(file).await {
                    Attempt::Parsed(value) => {
                        raw_value = Some(value);
                        break;
                    }
                    Attempt::Parse(error) => last_error = error,
                    Attempt::Missing => last_error = "settings file missing during retry".into(),
                    Attempt::Io(error) => last_error = error,
                }
            }
            if raw_value.is_none() {
                Self::quarantine_corrupt_settings_file(file, &last_error).await;
                return Self::default_read_result();
            }
        }

        let raw_value = raw_value.unwrap_or(Value::Null);
        let migrated = migrate_legacy_account_connection_settings(&raw_value);
        match parse_settings(&migrated) {
            Ok(settings) => SettingsReadResult {
                settings,
                needs_migration_persist: should_persist_migrations(&raw_value),
            },
            Err(error) => {
                tracing::warn!(
                    target: "witcode_settings::setting",
                    "read failed schema validation, returning defaults: {error}"
                );
                Self::default_read_result()
            }
        }
    }

    /// Writes the settings file inside the cross-process file lock.
    ///
    /// Mirrors upstream `writeSettingsAt`: re-reads the raw on-disk object to
    /// carry rollback fields / selection generation, then atomically replaces the
    /// file (lock already held, so `use_file_lock: false`).
    fn write_settings_at(
        &self,
        settings: &AppSettings,
        commit_account_selection: bool,
        migration_selection_id: Option<Option<String>>,
    ) -> ServiceResult<()> {
        let settings_file = self.settings_file.clone();
        if let Some(parent) = settings_file.parent() {
            fs::create_dir_all(parent).map_err(|error| {
                storage_error(witcode_storage::error::StorageError::io(parent, error))
            })?;
        }
        let outer = with_file_lock(&settings_file, || {
            let raw = read_raw_settings_object(&settings_file);
            let persisted = build_persisted_settings(
                &raw,
                settings,
                commit_account_selection,
                migration_selection_id.clone(),
            );
            let content =
                serde_json::to_string_pretty(&Value::Object(persisted)).map_err(|error| {
                    witcode_storage::error::StorageError::json(&settings_file, error.to_string())
                })?;
            atomic_write_text(
                &settings_file,
                &content,
                &AtomicWriteOptions {
                    use_file_lock: false,
                    ..AtomicWriteOptions::default()
                },
            )
        });
        outer.map_err(storage_error)?;
        Ok(())
    }

    // ── ISettingService: get ──────────────────────────────────────────────────

    pub async fn get(&self) -> ServiceResult<AppSettings> {
        let _guard = self.update_queue.lock().await;
        let result = self.read_settings_with_meta().await;
        if !result.needs_migration_persist {
            return Ok(result.settings);
        }

        let latest = self.read_settings_with_meta().await;
        if latest.needs_migration_persist {
            self.write_settings_at(&latest.settings, false, None)?;
        }
        let after = self.read_settings_with_meta().await;
        Ok(after.settings)
    }

    // ── ISettingService: update ───────────────────────────────────────────────

    /// Applies `patch` with optional `expectedAccountSettings` CAS snapshot.
    pub async fn update(
        &self,
        patch: &Value,
        expected_account_settings: Option<&Value>,
    ) -> ServiceResult<()> {
        let patch_keys: Vec<String> = patch
            .as_object()
            .map(|object| object.keys().cloned().collect())
            .unwrap_or_default();
        self.update_ordered(patch, expected_account_settings, patch_keys)
            .await
    }

    /// Same as [`update`](Self::update) but with explicit raw patch key order (used
    /// by the channel layer to preserve wire object key order for `onDidUpdate`).
    pub async fn update_ordered(
        &self,
        patch: &Value,
        expected_account_settings: Option<&Value>,
        patch_keys: Vec<String>,
    ) -> ServiceResult<()> {
        let patch_object = patch.as_object().ok_or_else(|| {
            Error::new("Invalid settings patch: Settings patch must be a JSON object")
        })?;
        if self.desktop_data_directory_managed && patch_object.contains_key("dataBaseDir") {
            return Err(invalid_argument(DATA_BASE_DIR_MANAGED_ERROR));
        }

        let emit_keys = patch_keys;
        let guard = self.update_queue.lock().await;

        let fields = normalize_settings_patch(patch)
            .map_err(|error| Error::new(format!("Invalid settings patch: {error}")))?;
        let current = self.read_settings_with_meta().await.settings;

        let writes_connections = patch_object.contains_key("providerFamilyConnectionSelections");
        if writes_connections
            && !expected_account_settings
                .and_then(Value::as_object)
                .is_some_and(|object| object.contains_key("providerFamilyDomainUpdatedAt"))
        {
            return Err(invalid_argument("Account connection CAS required"));
        }

        if let Some(expected_account_settings) = expected_account_settings {
            let expected =
                validate_expected_account_settings(expected_account_settings).map_err(|error| {
                    Error::new(format!("Invalid expected account settings: {error}"))
                })?;
            let expected_value = |key: &str| -> Option<Value> {
                expected.get(key).and_then(|entry| entry.as_ref()).cloned()
            };
            let current_domain = current.get("providerFamilyDomain").cloned();
            if current_domain != expected_value("providerFamilyDomain") {
                return Err(invalid_argument("Account connection settings changed"));
            }
            if let Some(expected_updated_at) = expected_value("providerFamilyDomainUpdatedAt") {
                let expected_updated_at = json_integer(&expected_updated_at).unwrap_or_default();
                let current_updated_at = current
                    .get("providerFamilyDomainUpdatedAt")
                    .and_then(json_integer)
                    .unwrap_or(0);
                if current_updated_at != expected_updated_at {
                    return Err(invalid_argument("Account connection settings changed"));
                }
            }
            let current_selections = current
                .get("providerFamilyConnectionSelections")
                .cloned()
                .unwrap_or_else(|| Value::Object(Map::new()));
            let expected_selections = expected_value("providerFamilyConnectionSelections")
                .unwrap_or_else(|| Value::Object(Map::new()));
            if current_selections != expected_selections {
                return Err(invalid_argument("Account connection settings changed"));
            }
        }

        let mut merged_map = current.clone();
        for (key, value) in fields {
            match value {
                Some(value) => {
                    merged_map.insert(key, value);
                }
                None => {
                    merged_map.remove(&key);
                }
            }
        }
        let mut merged = parse_settings(&Value::Object(merged_map))
            .map_err(|error| Error::new(format!("Invalid settings: {error}")))?;

        if writes_connections {
            let requested_updated_at = merged
                .get("providerFamilyDomainUpdatedAt")
                .and_then(json_integer);
            let _ = requested_updated_at;
            // `validatedPatch.providerFamilyDomainUpdatedAt ?? Date.now()` uses the patch
            // value (not the merged settings' value), because the patch may omit it while
            // the current settings carry an old timestamp.
            let patch_updated_at = patch_object
                .get("providerFamilyDomainUpdatedAt")
                .and_then(json_integer);
            let candidate = patch_updated_at.unwrap_or_else(now_millis);
            let current_updated_at = current
                .get("providerFamilyDomainUpdatedAt")
                .and_then(json_integer)
                .unwrap_or(0);
            let next_updated_at = candidate.max(current_updated_at.saturating_add(1));
            merged.insert(
                "providerFamilyDomainUpdatedAt".to_string(),
                Value::from(next_updated_at),
            );
        }

        if let Some(Value::Array(recent)) = merged.get("recentProjects").cloned() {
            let mut seen: HashSet<String> = HashSet::new();
            let mut deduped: Vec<Value> = Vec::new();
            for item in recent {
                let key = match &item {
                    Value::String(text) => text.clone(),
                    other => other.to_string(),
                };
                if seen.insert(key) {
                    deduped.push(item);
                }
            }
            deduped.truncate(MAX_RECENT_PROJECTS);
            merged.insert("recentProjects".to_string(), Value::Array(deduped));
        }

        let commit_account_selection = writes_connections;
        self.write_settings_at(&merged, commit_account_selection, None)?;
        drop(guard);

        if !emit_keys.is_empty() {
            self.emit_updated(SettingUpdatedEvent { keys: emit_keys });
        }
        Ok(())
    }

    // ── ISettingService: updateDataBaseDir ────────────────────────────────────

    pub async fn update_data_base_dir(&self, new_dir: Option<&str>) -> ServiceResult<()> {
        if self.desktop_data_directory_managed {
            return Err(invalid_argument(DATA_BASE_DIR_MANAGED_ERROR));
        }
        let data_base_dir = new_dir
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string);
        let default_base = bootstrap_default_base(&self.settings_file);
        let target_base_dir = data_base_dir
            .as_deref()
            .map(PathBuf::from)
            .unwrap_or(default_base);
        self.validate_data_base_dir_target(&target_base_dir)?;
        self.migrate_data_base_dir(data_base_dir.as_deref(), target_base_dir)
            .await
    }

    fn validate_data_base_dir_target(&self, target: &Path) -> ServiceResult<()> {
        if let Some(validate) = &self.validate_data_base_dir_target {
            return validate(target);
        }
        validate_data_base_dir_target_with(
            target,
            &self.platform,
            self.paths.env(),
            self.app_install_dir.as_deref(),
        )
        .map_err(storage_error)
    }

    async fn migrate_data_base_dir(
        &self,
        data_base_dir: Option<&str>,
        target_base_dir: PathBuf,
    ) -> ServiceResult<()> {
        let guard = self.update_queue.lock().await;
        let current_base_dir = self.current_data_base_dir();

        let bootstrap_file = self.settings_file.clone();
        let raw_bootstrap = read_bootstrap_object(&bootstrap_file).map_err(|reason| {
            tracing::warn!(target: "witcode_settings::setting", "bootstrap settings read failed during migration: {reason}");
            unverified_migration_error()
        })?;
        let selection_base = match raw_bootstrap.get("dataBaseDir") {
            None => bootstrap_default_base(&bootstrap_file),
            Some(Value::String(value)) if !value.trim().is_empty() => PathBuf::from(value),
            Some(_) => return Err(unverified_migration_error()),
        };
        let selection_id = raw_bootstrap
            .get("dataDirectorySelectionId")
            .and_then(Value::as_str)
            .filter(|value| Uuid::parse_str(value).is_ok())
            .map(str::to_string);

        let source = canonical_app_config_path(&current_base_dir);
        let target = canonical_app_config_path(&target_base_dir);
        let selection_source = canonical_app_config_path(&selection_base);
        if selection_source != source {
            return Err(unverified_migration_error());
        }

        let same_target = source == target;
        if !same_target && (target.starts_with(&source) || source.starts_with(&target)) {
            return Err(unverified_migration_error());
        }

        // Copy phase (before the commit point in the settings file).
        let copy_result: Result<(), MigrationCopyFailure> = if same_target {
            Ok(())
        } else {
            copy_data_directory(&source, &target)
        };
        if let Err(failure) = copy_result {
            return Err(failure.into_rpc_error());
        }

        if let Some(hook) = &self.share_credential_key_with_data_root {
            if let Err(error) = hook(&target_base_dir) {
                tracing::warn!(
                    target: "witcode_settings::setting",
                    "shareCredentialKeyWithDataRoot failed during migration: {}",
                    error.message()
                );
                // Upstream wraps prepareCommit failures as unverified (not yet committing).
                return Err(unverified_migration_error());
            }
        }

        // Commit phase: single atomic replacement of the bootstrap settings file.
        let current_settings = self.read_settings_with_meta().await.settings;
        let mut merged_map = current_settings;
        match data_base_dir {
            Some(dir) => {
                merged_map.insert("dataBaseDir".to_string(), Value::String(dir.to_string()));
            }
            None => {
                merged_map.remove("dataBaseDir");
            }
        }
        let merged = parse_settings(&Value::Object(merged_map))
            .map_err(|error| Error::new(format!("Invalid settings: {error}")))?;
        let migration_selection_id = if same_target {
            Some(selection_id)
        } else {
            Some(Some(Uuid::new_v4().to_string()))
        };
        self.write_settings_at(&merged, false, migration_selection_id)?;
        {
            let mut base = self
                .current_base_dir
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            *base = target_base_dir;
        }
        drop(guard);
        Ok(())
    }

    // ── ISettingService: user instructions ────────────────────────────────────

    pub async fn get_user_instructions(&self) -> ServiceResult<UserInstructions> {
        let _guard = self.user_instructions_queue.lock().await;
        let file = self.user_instructions_file.clone();
        let file_path = path_string(&file);
        match tokio::fs::read(&file).await {
            Ok(bytes) => Ok(UserInstructions {
                content: String::from_utf8_lossy(&bytes).into_owned(),
                file_path,
            }),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(UserInstructions {
                content: String::new(),
                file_path,
            }),
            Err(error) => Err(Error::new(format!(
                "Unable to read user instructions {}: {error}",
                file.display()
            ))),
        }
    }

    pub async fn save_user_instructions(
        &self,
        content: &str,
    ) -> ServiceResult<UserInstructionsPath> {
        if content.len() > USER_INSTRUCTIONS_MAX_BYTES {
            return Err(Error::new(format!(
                "user instructions exceed {USER_INSTRUCTIONS_MAX_BYTES} bytes"
            ))
            .with_code(USER_INSTRUCTIONS_TOO_LARGE_ERROR_CODE));
        }
        let _guard = self.user_instructions_queue.lock().await;
        let file = self.user_instructions_file.clone();
        if let Some(parent) = file.parent() {
            fs::create_dir_all(parent).map_err(|error| {
                storage_error(witcode_storage::error::StorageError::io(parent, error))
            })?;
        }
        let write_result = with_file_lock(&file, || atomic_write_private_text_file(&file, content));
        write_result.map_err(storage_error)?;
        Ok(UserInstructionsPath {
            file_path: path_string(&file),
        })
    }
}

fn now_millis() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

fn unverified_migration_error() -> Error {
    migration_error(
        DATA_BASE_DIR_MIGRATION_UNVERIFIED_ERROR_CODE,
        "Data directory migration could not be verified",
    )
}

fn bootstrap_default_base(settings_file: &Path) -> PathBuf {
    // dirname(dirname(getSettingsDir)) where getSettingsDir = dirname(settingsFile).
    let mut dir = settings_file.parent().unwrap_or_else(|| Path::new("."));
    for _ in 0..2 {
        dir = dir.parent().unwrap_or(dir);
    }
    resolve_lexical_path(dir)
}

/// Best-effort read of the raw settings object on disk (missing/corrupt -> `{}`).
fn read_raw_settings_object(file: &Path) -> Map<String, Value> {
    match fs::read(file) {
        Ok(bytes) => {
            let text = String::from_utf8_lossy(&bytes);
            match serde_json::from_str::<Value>(&text) {
                Ok(Value::Object(object)) => object,
                _ => Map::new(),
            }
        }
        Err(_) => Map::new(),
    }
}

/// Strict raw object read for the bootstrap settings pointer (missing -> `{}`).
fn read_bootstrap_object(file: &Path) -> Result<Map<String, Value>, String> {
    match fs::read(file) {
        Ok(bytes) => {
            let text = String::from_utf8_lossy(&bytes);
            let value: Value =
                serde_json::from_str(&text).map_err(|error| format!("invalid JSON: {error}"))?;
            match value {
                Value::Object(object) => Ok(object),
                _ => Err("bootstrap settings must be a JSON object".to_string()),
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Map::new()),
        Err(error) => Err(error.to_string()),
    }
}

fn canonical_app_config_path(base: &Path) -> PathBuf {
    canonical_path_allow_missing(&resolve_lexical_path(
        &base.join(DATA_ROOT_DIR_NAME).join("v2"),
    ))
}

fn canonical_path_allow_missing(path: &Path) -> PathBuf {
    match fs::canonicalize(path) {
        Ok(canonical) => canonical,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            if let Some(parent) = path.parent() {
                if parent != path {
                    let canonical_parent = canonical_path_allow_missing(parent);
                    if let Some(name) = path.file_name() {
                        return canonical_parent.join(name);
                    }
                    return canonical_parent;
                }
            }
            path.to_path_buf()
        }
        Err(_) => path.to_path_buf(),
    }
}

fn is_excluded_migration_file(relative: &str, platform_win32: bool) -> bool {
    let name = if platform_win32 {
        relative.to_ascii_lowercase()
    } else {
        relative.to_string()
    };
    let file = name.rsplit('/').next().unwrap_or(&name);
    let provider_write_artifact = if let Some(rest) = name.strip_prefix("runtime/provider/") {
        let _ = rest;
        let builtin = file.starts_with(".witcode-builtin.json.")
            || file.starts_with("witcode-builtin.json.")
            || file.starts_with(".witcode-builtin-refresh.json.")
            || file.starts_with("witcode-builtin-refresh.json.");
        builtin && (file.ends_with(".lock") || (file.ends_with(".tmp") && file.contains(".json.")))
    } else {
        false
    };
    provider_write_artifact
        || file == "setting.json"
        || file.starts_with("setting.json.")
        || name == MIGRATION_RECEIPT
        || name.starts_with(&format!("{MIGRATION_RECEIPT}."))
        || name == TASKS_INDEX_FILE
        || TASKS_INDEX_SIDECARS
            .iter()
            .any(|suffix| name == format!("{TASKS_INDEX_FILE}{suffix}"))
}

enum MigrationCopyFailure {
    Symlink,
    Other(String),
}

impl MigrationCopyFailure {
    fn into_rpc_error(self) -> Error {
        match self {
            MigrationCopyFailure::Symlink => {
                let _ = DATA_BASE_DIR_MIGRATION_SYMLINK_ERROR_CODE;
                migration_symlink("Source data contains a symbolic link")
            }
            MigrationCopyFailure::Other(reason) => {
                tracing::warn!(
                    target: "witcode_settings::setting",
                    "data directory migration copy failed: {reason}"
                );
                unverified_migration_error()
            }
        }
    }
}

/// Copies the business data under `{source}/.witcode/v2` to `{target}/.witcode/v2`,
/// excluding settings files, migration receipts and tasks-index SQLite sidecars.
/// Symlinks in the source abort with `DATA_BASE_DIR_MIGRATION_SYMLINK`.
fn copy_data_directory(source: &Path, target: &Path) -> Result<(), MigrationCopyFailure> {
    match fs::symlink_metadata(source) {
        Ok(metadata) => {
            if metadata.file_type().is_symlink() {
                return Err(MigrationCopyFailure::Symlink);
            }
            if !metadata.is_dir() {
                return Err(MigrationCopyFailure::Other(format!(
                    "source data directory is not a directory: {}",
                    source.display()
                )));
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(MigrationCopyFailure::Other(error.to_string())),
    }
    fs::create_dir_all(target).map_err(|error| MigrationCopyFailure::Other(error.to_string()))?;
    copy_directory_recursive(source, target, "", &mut |relative, entry| {
        let _ = (relative, entry);
    })?;

    let source_db = source.join(TASKS_INDEX_FILE);
    let target_db = target.join(TASKS_INDEX_FILE);
    match fs::symlink_metadata(&source_db) {
        Ok(metadata) if metadata.file_type().is_symlink() => {
            return Err(MigrationCopyFailure::Symlink)
        }
        Ok(metadata) if metadata.is_file() => {
            if target_db.exists() {
                let _ = fs::remove_file(&target_db);
            }
            snapshot_task_database(&source_db, &target_db).map_err(MigrationCopyFailure::Other)?;
        }
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(MigrationCopyFailure::Other(error.to_string())),
    }
    Ok(())
}

fn copy_directory_recursive(
    source_root: &Path,
    target_root: &Path,
    relative: &str,
    _visit: &mut dyn FnMut(&str, &Path),
) -> Result<(), MigrationCopyFailure> {
    let dir = if relative.is_empty() {
        source_root.to_path_buf()
    } else {
        source_root.join(relative)
    };
    let entries =
        fs::read_dir(&dir).map_err(|error| MigrationCopyFailure::Other(error.to_string()))?;
    let mut names: Vec<_> = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|error| MigrationCopyFailure::Other(error.to_string()))?;
        names.push(entry.file_name());
    }
    names.sort();
    for name in names {
        let child_relative = if relative.is_empty() {
            name.to_string_lossy().into_owned()
        } else {
            format!("{relative}/{}", name.to_string_lossy())
        };
        let from = source_root.join(&child_relative);
        let to = target_root.join(&child_relative);
        let metadata = fs::symlink_metadata(&from)
            .map_err(|error| MigrationCopyFailure::Other(error.to_string()))?;
        if metadata.file_type().is_symlink() {
            return Err(MigrationCopyFailure::Symlink);
        }
        if metadata.is_dir() {
            fs::create_dir_all(&to)
                .map_err(|error| MigrationCopyFailure::Other(error.to_string()))?;
            copy_directory_recursive(source_root, target_root, &child_relative, _visit)?;
            continue;
        }
        if is_excluded_migration_file(&child_relative, cfg!(windows)) {
            continue;
        }
        if !metadata.is_file() {
            continue;
        }
        if let Some(parent) = to.parent() {
            fs::create_dir_all(parent)
                .map_err(|error| MigrationCopyFailure::Other(error.to_string()))?;
        }
        fs::copy(&from, &to).map_err(|error| MigrationCopyFailure::Other(error.to_string()))?;
        _visit(&child_relative, &to);
    }
    Ok(())
}

/// Creates a consistent snapshot of the tasks-index SQLite database using
/// `VACUUM INTO` (includes committed WAL frames, writes no sidecars).
fn snapshot_task_database(source_db: &Path, target_db: &Path) -> Result<(), String> {
    let connection = rusqlite::Connection::open(source_db).map_err(|error| error.to_string())?;
    connection
        .busy_timeout(Duration::from_millis(2000))
        .map_err(|error| error.to_string())?;
    let target_text = target_db
        .to_str()
        .ok_or_else(|| "target database path is not valid UTF-8".to_string())?;
    connection
        .execute("VACUUM INTO ?1", rusqlite::params![target_text])
        .map_err(|error| error.to_string())?;
    Ok(())
}

/// Re-exported for API users that need the schema error type in signatures.
pub type SettingsSchemaError = AppSettingsSchemaError;
