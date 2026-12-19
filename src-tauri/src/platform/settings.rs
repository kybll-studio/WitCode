//! Local settings / state persistence for the platform bridge.
//!
//! `setting.json` helpers merge single keys atomically and preserve every
//! unknown field so the Rust host services and the platform bridge can share
//! the same file. All functions take an explicit config dir so they stay unit
//! testable without a Tauri runtime.

use std::collections::{BTreeSet, HashSet};
use std::fs;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{json, Map, Value};
use tauri::{AppHandle, Manager};

pub const REPLY_LANGUAGE_MAX_LENGTH: usize = 256;
pub const MAX_APP_SETTINGS_PATCH_BYTES: usize = 64 * 1024;
pub const MAX_TELEMETRY_PAYLOAD_BYTES: usize = 64 * 1024;
pub const MAX_SPOOL_RECORD_BYTES: usize = 256 * 1024;

/// Reads `setting.json` as a JSON object. A missing file yields an empty object; a corrupt or
/// non-object file is an error so mutating callers never clobber user settings.
pub fn read_setting_object(config_dir: &Path) -> Result<Map<String, Value>, String> {
    let path = config_dir.join("setting.json");
    let raw = match fs::read_to_string(&path) {
        Ok(raw) => raw,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Map::new()),
        Err(error) => return Err(format!("failed to read setting.json: {error}")),
    };
    let value: Value = serde_json::from_str(&raw)
        .map_err(|error| format!("setting.json is not valid JSON: {error}"))?;
    match value {
        Value::Object(map) => Ok(map),
        _ => Err("setting.json is not a valid JSON object".to_owned()),
    }
}

/// Lenient read used by read-only getters: missing, corrupt or non-object files fall back to an
/// empty object, matching the host setting service defaults.
pub fn read_setting_object_lenient(config_dir: &Path) -> Map<String, Value> {
    read_setting_object(config_dir).unwrap_or_default()
}

pub fn write_json_atomic(path: &Path, value: &Value) -> Result<(), String> {
    let Some(parent) = path.parent() else {
        return Err("target file has no parent directory".to_owned());
    };
    fs::create_dir_all(parent).map_err(|error| format!("failed to create directory: {error}"))?;
    let serialized =
        serde_json::to_string_pretty(value).map_err(|error| format!("serialize error: {error}"))?;
    let file_name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "state.json".to_owned());
    let temp_path = parent.join(format!(
        ".{file_name}.{}.{}.tmp",
        std::process::id(),
        uuid::Uuid::new_v4().simple()
    ));
    fs::write(&temp_path, format!("{serialized}\n"))
        .map_err(|error| format!("failed to write temporary file: {error}"))?;
    if let Err(error) = fs::rename(&temp_path, path) {
        let _ = fs::remove_file(&temp_path);
        return Err(format!("failed to replace file: {error}"));
    }
    Ok(())
}

pub fn update_setting_object<F>(config_dir: &Path, mutate: F) -> Result<(), String>
where
    F: FnOnce(&mut Map<String, Value>) -> Result<(), String>,
{
    let mut map = read_setting_object(config_dir)?;
    mutate(&mut map)?;
    write_json_atomic(&config_dir.join("setting.json"), &Value::Object(map))
}

/// Validates and normalizes a reply language value. An empty string clears the setting.
pub fn normalize_reply_language(raw: &str) -> Result<Option<String>, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    if trimmed.chars().count() > REPLY_LANGUAGE_MAX_LENGTH {
        return Err(format!(
            "invalid arguments for setReplyLanguage: reply language must be at most {REPLY_LANGUAGE_MAX_LENGTH} characters"
        ));
    }
    if trimmed.chars().any(char::is_control) {
        return Err(
            "invalid arguments for setReplyLanguage: reply language must not contain control characters"
                .to_owned(),
        );
    }
    Ok(Some(trimmed.to_owned()))
}

pub fn set_reply_language_in_dir(config_dir: &Path, raw: &str) -> Result<Option<String>, String> {
    let normalized = normalize_reply_language(raw)?;
    update_setting_object(config_dir, |map| {
        match &normalized {
            Some(language) => {
                map.insert("replyLanguage".to_owned(), Value::String(language.clone()));
            }
            None => {
                map.remove("replyLanguage");
            }
        }
        Ok(())
    })?;
    Ok(normalized)
}

/// Migrates the host data directory through the host setting service (copy + verified pointer
/// commit) and notifies renderers via `onSettingsChanged`. `None` resets to the default location.
///
/// The UI prefers `platform.updateDataBaseDir` whenever the bridge exposes it, so routing this to
/// the real service is what keeps the settings page's storage migration working.
pub async fn update_data_base_dir(
    app: &AppHandle,
    data_base_dir: Option<&str>,
) -> Result<Value, String> {
    let services = {
        let host_state = app.try_state::<crate::host::HostState>().ok_or_else(|| {
            "updateDataBaseDir failed: host services are not initialized".to_owned()
        })?;
        host_state
            .services()
            .map_err(|error| format!("updateDataBaseDir failed: {error}"))?
    };
    services
        .setting_service
        .update_data_base_dir(data_base_dir)
        .await
        .map_err(|error| format!("updateDataBaseDir failed: {error}"))?;
    let manager = app.state::<crate::platform::PlatformManager>();
    crate::platform::emit_platform_event(app, &manager, "onSettingsChanged", Value::Null);
    Ok(Value::Null)
}

pub fn get_auto_update_preferences_in_dir(config_dir: &Path) -> bool {
    read_setting_object_lenient(config_dir)
        .get("autoDownloadAndInstallUpdates")
        .and_then(Value::as_bool)
        .unwrap_or(false)
}

pub fn set_auto_download_and_install_updates_in_dir(
    config_dir: &Path,
    enabled: bool,
) -> Result<(), String> {
    update_setting_object(config_dir, |map| {
        map.insert(
            "autoDownloadAndInstallUpdates".to_owned(),
            Value::Bool(enabled),
        );
        Ok(())
    })
}

#[allow(dead_code)]
pub fn update_channel_in_dir(config_dir: &Path) -> &'static str {
    let preview = read_setting_object_lenient(config_dir)
        .get("receivePreviewUpdates")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if preview {
        "preview"
    } else {
        "stable"
    }
}

/// Persists the skipped update version for the active release channel, preserving the other
/// channel's skipped version and all unrelated settings.
pub fn skip_update_version_in_dir(
    config_dir: &Path,
    raw_version: &str,
) -> Result<(String, String), String> {
    let version = raw_version.trim();
    if version.is_empty() {
        return Err(
            "invalid arguments for skipUpdateVersion: version must not be empty".to_owned(),
        );
    }
    if version.chars().count() > 128 || version.chars().any(char::is_control) {
        return Err("invalid arguments for skipUpdateVersion: invalid version".to_owned());
    }
    let mut channel = "stable".to_owned();
    update_setting_object(config_dir, |map| {
        let preview = map
            .get("receivePreviewUpdates")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        channel = if preview { "preview" } else { "stable" }.to_owned();
        let mut skipped = map
            .get("skippedElectronUpdateVersions")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        skipped.insert(channel.clone(), Value::String(version.to_owned()));
        map.insert(
            "skippedElectronUpdateVersions".to_owned(),
            Value::Object(skipped),
        );
        Ok(())
    })?;
    Ok((channel, version.to_owned()))
}

/// Reads the pending post-update release notes persisted in `setting.json`.
pub fn load_pending_release_notes_in_dir(config_dir: &Path) -> Option<Value> {
    let value = read_setting_object_lenient(config_dir)
        .get("pendingPostUpdateReleaseNotes")
        .cloned()?;
    validate_update_release_notes(&value).ok()
}

pub fn validate_update_release_notes(value: &Value) -> Result<Value, String> {
    let Value::Object(map) = value else {
        return Err("release notes payload must be an object".to_owned());
    };
    for key in ["version", "title", "markdown"] {
        let Some(Value::String(text)) = map.get(key) else {
            return Err(format!("release notes payload is missing {key}"));
        };
        if key == "version" && text.trim().is_empty() {
            return Err("release notes payload version must not be empty".to_owned());
        }
    }
    serde_json::to_string(value)
        .map_err(|error| format!("release notes serialize error: {error}"))?;
    Ok(value.clone())
}

/// Removes the persisted pending release notes if their version matches; returns `true` when a
/// matching payload was cleared (upstream ignores mismatched or missing acknowledgements).
pub fn acknowledge_release_notes_in_dir(
    config_dir: &Path,
    raw_version: &str,
) -> Result<bool, String> {
    let version = raw_version.trim();
    if version.is_empty() {
        return Err(
            "invalid arguments for acknowledgePostUpdateReleaseNotes: version must not be empty"
                .to_owned(),
        );
    }
    let pending = load_pending_release_notes_in_dir(config_dir);
    let matches = pending
        .as_ref()
        .and_then(|notes| notes.get("version"))
        .and_then(Value::as_str)
        == Some(version);
    if !matches {
        return Ok(false);
    }
    update_setting_object(config_dir, |map| {
        map.remove("pendingPostUpdateReleaseNotes");
        Ok(())
    })?;
    Ok(true)
}

pub fn persist_pending_release_notes_in_dir(
    config_dir: &Path,
    notes: &Value,
) -> Result<(), String> {
    let validated = validate_update_release_notes(notes)?;
    update_setting_object(config_dir, |map| {
        map.insert("pendingPostUpdateReleaseNotes".to_owned(), validated);
        Ok(())
    })
}

pub fn load_desktop_zoom_level_in_dir(config_dir: &Path) -> Option<i32> {
    let raw = read_setting_object_lenient(config_dir)
        .get("desktopZoomLevel")
        .cloned()?;
    match raw {
        Value::Number(number) => number
            .as_i64()
            .and_then(|value| i32::try_from(value).ok())
            .or_else(|| {
                number.as_f64().and_then(|value| {
                    (value.is_finite() && value.fract() == 0.0).then_some(value.round() as i32)
                })
            }),
        _ => None,
    }
}

pub fn persist_desktop_zoom_level_in_dir(config_dir: &Path, zoom_level: i32) -> Result<(), String> {
    update_setting_object(config_dir, |map| {
        map.insert("desktopZoomLevel".to_owned(), json!(zoom_level));
        Ok(())
    })
}

pub fn set_witcode_endpoint_origin_in_dir(
    config_dir: &Path,
    endpoint: Option<&str>,
) -> Result<Option<String>, String> {
    let normalized = match endpoint {
        None => None,
        Some(raw) => {
            let trimmed = raw.trim();
            let url = tauri::Url::parse(trimmed)
                .map_err(|error| format!("invalid WitCode endpoint: {error}"))?;
            match url.scheme() {
                "http" | "https" => {}
                scheme => return Err(format!("unsupported WitCode endpoint scheme: {scheme}")),
            }
            if url.host_str().is_none_or(str::is_empty) {
                return Err("invalid WitCode endpoint: missing host".to_owned());
            }
            if url.username() != "" || url.password().is_some() {
                return Err("invalid WitCode endpoint: credentials are not allowed".to_owned());
            }
            if url.query().is_some() || url.fragment().is_some() {
                return Err(
                    "invalid WitCode endpoint: query and fragment are not allowed".to_owned(),
                );
            }
            if url.path() != "/" && !url.path().is_empty() {
                return Err("invalid WitCode endpoint: must be an origin".to_owned());
            }
            Some(url.origin().ascii_serialization())
        }
    };
    update_setting_object(config_dir, |map| {
        match &normalized {
            Some(origin) => {
                map.insert(
                    "witcodeEndpointOrigin".to_owned(),
                    Value::String(origin.clone()),
                );
            }
            None => {
                map.remove("witcodeEndpointOrigin");
            }
        }
        Ok(())
    })?;
    Ok(normalized)
}

// ---------------------------------------------------------------------------
// Desktop bridge state (`desktop-bridge-state.json`)
// ---------------------------------------------------------------------------

pub fn read_bridge_state(config_dir: &Path) -> Map<String, Value> {
    let path = config_dir.join("desktop-bridge-state.json");
    fs::read_to_string(path)
        .ok()
        .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
        .and_then(|value| match value {
            Value::Object(map) => Some(map),
            _ => None,
        })
        .unwrap_or_default()
}

pub fn update_bridge_state<F>(config_dir: &Path, mutate: F) -> Result<(), String>
where
    F: FnOnce(&mut Map<String, Value>) -> Result<(), String>,
{
    let mut state = read_bridge_state(config_dir);
    mutate(&mut state)?;
    write_json_atomic(
        &config_dir.join("desktop-bridge-state.json"),
        &Value::Object(state),
    )
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct AppSettingsSyncOutcome {
    pub shortcut_bindings_changed: bool,
    pub receive_preview_updates_changed: bool,
    pub close_to_tray_on_windows: Option<bool>,
    pub keep_awake_while_running: Option<bool>,
    pub receive_preview_updates: Option<bool>,
}

/// Validates the renderer's `syncAppSettings` patch (a subset of AppSettings) and persists the
/// desktop-relevant fields into `desktop-bridge-state.json`.
pub fn sync_app_settings_in_dir(
    config_dir: &Path,
    patch: &Map<String, Value>,
) -> Result<AppSettingsSyncOutcome, String> {
    let serialized = serde_json::to_string(&Value::Object(patch.clone()))
        .map_err(|error| format!("invalid arguments for syncAppSettings: {error}"))?;
    if serialized.len() > MAX_APP_SETTINGS_PATCH_BYTES {
        return Err("invalid arguments for syncAppSettings: payload is too large".to_owned());
    }
    let bool_field = |key: &str| -> Result<Option<bool>, String> {
        match patch.get(key) {
            None | Some(Value::Null) => Ok(None),
            Some(Value::Bool(value)) => Ok(Some(*value)),
            Some(_) => Err(format!(
                "invalid arguments for syncAppSettings: {key} must be a boolean"
            )),
        }
    };
    let close_to_tray = bool_field("closeToTrayOnWindows")?;
    let keep_awake = bool_field("keepAwakeWhileRunning")?;
    let receive_preview = bool_field("receivePreviewUpdates")?;
    let shortcut_bindings = match patch.get("shortcutBindings") {
        None | Some(Value::Null) => None,
        Some(Value::Object(_)) | Some(Value::Array(_)) => patch.get("shortcutBindings").cloned(),
        Some(_) => {
            return Err(
                "invalid arguments for syncAppSettings: shortcutBindings must be an object or array"
                    .to_owned(),
            );
        }
    };
    let shortcut_bindings_changed = shortcut_bindings.is_some();
    let receive_preview_changed = receive_preview.is_some();

    update_bridge_state(config_dir, |state| {
        if let Some(value) = close_to_tray {
            state.insert("closeToTrayOnWindows".to_owned(), Value::Bool(value));
        }
        if let Some(value) = keep_awake {
            state.insert("keepAwakeWhileRunning".to_owned(), Value::Bool(value));
        }
        if let Some(value) = receive_preview {
            state.insert("receivePreviewUpdates".to_owned(), Value::Bool(value));
        }
        if let Some(bindings) = shortcut_bindings {
            state.insert("shortcutBindings".to_owned(), bindings);
        }
        Ok(())
    })?;
    Ok(AppSettingsSyncOutcome {
        shortcut_bindings_changed,
        receive_preview_updates_changed: receive_preview_changed,
        close_to_tray_on_windows: close_to_tray,
        keep_awake_while_running: keep_awake,
        receive_preview_updates: receive_preview,
    })
}

// ---------------------------------------------------------------------------
// Telemetry context & trace config
// ---------------------------------------------------------------------------

pub fn validate_telemetry_context(value: &Value) -> Result<Value, String> {
    let Value::Object(map) = value else {
        return Err(
            "invalid arguments for syncTelemetryContext: context must be an object".to_owned(),
        );
    };
    let string_field =
        |key: &str, max_len: usize, required: bool| -> Result<Option<String>, String> {
            match map.get(key) {
                Some(Value::String(text)) => {
                    let trimmed = text.trim();
                    if trimmed.len() > max_len {
                        return Err(format!(
                            "invalid arguments for syncTelemetryContext: {key} is too long"
                        ));
                    }
                    Ok(Some(trimmed.to_owned()))
                }
                None | Some(Value::Null) if !required => Ok(None),
                _ => Err(format!(
                    "invalid arguments for syncTelemetryContext: {key} must be a string"
                )),
            }
        };
    let client_timezone = string_field("clientTimezone", 128, true)?
        .filter(|text| !text.is_empty())
        .ok_or_else(|| {
            "invalid arguments for syncTelemetryContext: missing clientTimezone".to_owned()
        })?;
    let client_language = string_field("clientLanguage", 64, true)?
        .filter(|text| !text.is_empty())
        .ok_or_else(|| {
            "invalid arguments for syncTelemetryContext: missing clientLanguage".to_owned()
        })?;
    let screen_resolution = string_field("screenResolution", 64, true)?
        .filter(|text| !text.is_empty())
        .ok_or_else(|| {
            "invalid arguments for syncTelemetryContext: missing screenResolution".to_owned()
        })?;
    let ui_mode = string_field("uiMode", 64, false)?;
    let mut normalized = Map::new();
    normalized.insert("clientTimezone".to_owned(), Value::String(client_timezone));
    normalized.insert("clientLanguage".to_owned(), Value::String(client_language));
    normalized.insert(
        "screenResolution".to_owned(),
        Value::String(screen_resolution),
    );
    if let Some(mode) = ui_mode {
        normalized.insert("uiMode".to_owned(), Value::String(mode));
    }
    Ok(Value::Object(normalized))
}

pub fn sync_telemetry_context_in_dir(config_dir: &Path, context: &Value) -> Result<Value, String> {
    let normalized = validate_telemetry_context(context)?;
    let state_path = config_dir.join("telemetry-state.json");
    let mut state = fs::read_to_string(&state_path)
        .ok()
        .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
        .and_then(|value| match value {
            Value::Object(map) => Some(map),
            _ => None,
        })
        .unwrap_or_default();
    state.insert("rendererContext".to_owned(), normalized.clone());
    write_json_atomic(&state_path, &Value::Object(state))?;
    Ok(normalized)
}

pub fn default_renderer_action_trace_config() -> Value {
    json!({
        "enabled": false,
        "sampleRatio": 0,
        "enabledGroups": [],
        "configVersion": "disabled",
    })
}

pub fn validate_renderer_action_trace_config(value: &Value) -> Result<Value, String> {
    const GROUPS: [&str; 6] = [
        "core",
        "settings",
        "workbench",
        "extensions",
        "automation",
        "account",
    ];
    let Value::Object(map) = value else {
        return Err("renderer action trace config must be an object".to_owned());
    };
    let Some(enabled) = map.get("enabled").and_then(Value::as_bool) else {
        return Err("renderer action trace config is missing enabled".to_owned());
    };
    let Some(sample_ratio) = map.get("sampleRatio").and_then(Value::as_f64) else {
        return Err("renderer action trace config is missing sampleRatio".to_owned());
    };
    if !sample_ratio.is_finite() || !(0.0..=0.2).contains(&sample_ratio) {
        return Err("renderer action trace config sampleRatio must be within [0, 0.2]".to_owned());
    }
    let Some(groups) = map.get("enabledGroups").and_then(Value::as_array) else {
        return Err("renderer action trace config is missing enabledGroups".to_owned());
    };
    if groups.len() > GROUPS.len() {
        return Err("renderer action trace config has too many enabledGroups".to_owned());
    }
    for group in groups {
        let Some(name) = group.as_str() else {
            return Err("renderer action trace config groups must be strings".to_owned());
        };
        if !GROUPS.contains(&name) {
            return Err(format!(
                "renderer action trace config has unknown group: {name}"
            ));
        }
    }
    let Some(version) = map
        .get("configVersion")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty() && text.len() <= 128)
    else {
        return Err("renderer action trace config has invalid configVersion".to_owned());
    };
    let mut normalized = Map::new();
    normalized.insert("enabled".to_owned(), Value::Bool(enabled));
    let sample_ratio_value = if sample_ratio == 0.0 {
        json!(0)
    } else {
        json!(sample_ratio)
    };
    normalized.insert("sampleRatio".to_owned(), sample_ratio_value);
    normalized.insert("enabledGroups".to_owned(), Value::Array(groups.clone()));
    normalized.insert(
        "configVersion".to_owned(),
        Value::String(version.to_owned()),
    );
    if let Some(local_ttft) = map.get("localTtftEnabled") {
        let Some(local_ttft) = local_ttft.as_bool() else {
            return Err(
                "renderer action trace config localTtftEnabled must be a boolean".to_owned(),
            );
        };
        normalized.insert("localTtftEnabled".to_owned(), Value::Bool(local_ttft));
    }
    Ok(Value::Object(normalized))
}

// ---------------------------------------------------------------------------
// Payload validation for telemetry / trace spooling
// ---------------------------------------------------------------------------

fn ensure_bounded_object(value: &Value, method: &str, max_bytes: usize) -> Result<(), String> {
    if !value.is_object() {
        return Err(format!(
            "invalid arguments for {method}: payload must be an object"
        ));
    }
    let serialized = serde_json::to_string(value)
        .map_err(|error| format!("invalid arguments for {method}: {error}"))?;
    if serialized.len() > max_bytes {
        return Err(format!(
            "invalid arguments for {method}: payload is too large"
        ));
    }
    Ok(())
}

pub fn validate_telemetry_event_payload(value: &Value) -> Result<(), String> {
    ensure_bounded_object(value, "reportTelemetryEvent", MAX_TELEMETRY_PAYLOAD_BYTES)?;
    let map = value.as_object().expect("checked object");
    for key in ["elementName", "eventRegion", "eventType"] {
        match map.get(key).and_then(Value::as_str) {
            Some(text) if !text.trim().is_empty() && text.len() <= 256 => {}
            _ => {
                return Err(format!(
                    "invalid arguments for reportTelemetryEvent: {key} must be a non-empty string"
                ));
            }
        }
    }
    let context = map
        .get("context")
        .and_then(Value::as_object)
        .ok_or_else(|| {
            "invalid arguments for reportTelemetryEvent: context must be an object".to_owned()
        })?;
    for key in ["clientTimezone", "clientLanguage", "screenResolution"] {
        match context.get(key).and_then(Value::as_str) {
            Some(text) if !text.is_empty() && text.len() <= 256 => {}
            _ => {
                return Err(format!(
                    "invalid arguments for reportTelemetryEvent: context.{key} must be a string"
                ));
            }
        }
    }
    Ok(())
}

pub fn validate_arms_custom_event_payload(value: &Value) -> Result<(), String> {
    ensure_bounded_object(value, "reportArmsCustomEvent", MAX_TELEMETRY_PAYLOAD_BYTES)?;
    let map = value.as_object().expect("checked object");
    for key in ["name", "group"] {
        match map.get(key).and_then(Value::as_str) {
            Some(text) if !text.trim().is_empty() && text.len() <= 256 => {}
            _ => {
                return Err(format!(
                    "invalid arguments for reportArmsCustomEvent: {key} must be a non-empty string"
                ));
            }
        }
    }
    if let Some(Value::Array(items)) = map.get("properties") {
        if items.len() > 64 {
            return Err(
                "invalid arguments for reportArmsCustomEvent: too many properties".to_owned(),
            );
        }
    }
    Ok(())
}

pub fn validate_renderer_action_trace_batch(value: &Value) -> Result<(), String> {
    ensure_bounded_object(value, "reportRendererActionTraceBatch", 256 * 1024)?;
    let map = value.as_object().expect("checked object");
    if map.get("version").and_then(Value::as_u64) != Some(1) {
        return Err(
            "invalid arguments for reportRendererActionTraceBatch: version must be 1".to_owned(),
        );
    }
    match map.get("rendererInstanceId").and_then(Value::as_str) {
        Some(text) if !text.trim().is_empty() && text.len() <= 128 => {}
        _ => {
            return Err(
                "invalid arguments for reportRendererActionTraceBatch: rendererInstanceId must be a string"
                    .to_owned(),
            );
        }
    }
    let Some(spans) = map.get("spans").and_then(Value::as_array) else {
        return Err(
            "invalid arguments for reportRendererActionTraceBatch: spans must be an array"
                .to_owned(),
        );
    };
    if spans.len() > 32 {
        return Err(
            "invalid arguments for reportRendererActionTraceBatch: too many spans".to_owned(),
        );
    }
    Ok(())
}

pub fn validate_local_ttft_batch(value: &Value) -> Result<(), String> {
    ensure_bounded_object(value, "reportLocalTtftBatch", MAX_SPOOL_RECORD_BYTES)
}

pub fn validate_renderer_heap_sample(value: &Value) -> Result<(), String> {
    ensure_bounded_object(
        value,
        "reportRendererHeapSample",
        MAX_TELEMETRY_PAYLOAD_BYTES,
    )
}

// ---------------------------------------------------------------------------
// Bounded JSONL spool (local persistence for telemetry/trace/diagnostics)
// ---------------------------------------------------------------------------

fn now_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0)
}

/// Appends one JSONL record under `<config_dir>/telemetry-spool/<spool>.jsonl`.
/// When the file would exceed `max_bytes`, the current file is rotated to `<spool>.jsonl.1` first.
pub fn append_spool_record_in_dir(
    config_dir: &Path,
    spool: &str,
    kind: &str,
    payload: &Value,
    max_bytes: u64,
) -> Result<(), String> {
    if spool.is_empty()
        || !spool
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '-' || ch == '_')
    {
        return Err("invalid telemetry spool name".to_owned());
    }
    if kind.is_empty()
        || kind.len() > 64
        || !kind
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '-' || ch == '_')
    {
        return Err("invalid telemetry spool record kind".to_owned());
    }
    let record = json!({
        "timestamp": now_millis(),
        "kind": kind,
        "payload": payload,
    });
    let mut line = serde_json::to_string(&record)
        .map_err(|error| format!("serialize spool record: {error}"))?;
    if line.len() as u64 > max_bytes {
        return Err("telemetry record exceeds spool size limit".to_owned());
    }
    line.push('\n');
    let dir = config_dir.join("telemetry-spool");
    fs::create_dir_all(&dir)
        .map_err(|error| format!("failed to create spool directory: {error}"))?;
    let path = dir.join(format!("{spool}.jsonl"));
    let current_len = fs::metadata(&path).map(|meta| meta.len()).unwrap_or(0);
    if current_len > 0 && current_len.saturating_add(line.len() as u64) > max_bytes {
        let rotated = dir.join(format!("{spool}.jsonl.1"));
        if rotated.exists() {
            let _ = fs::remove_file(&rotated);
        }
        fs::rename(&path, &rotated)
            .map_err(|error| format!("failed to rotate spool file: {error}"))?;
    }
    use std::io::Write as _;
    let mut file = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .map_err(|error| format!("failed to open spool file: {error}"))?;
    file.write_all(line.as_bytes())
        .map_err(|error| format!("failed to append spool record: {error}"))?;
    Ok(())
}

/// Tracks running agent turns from `WorkspaceAgentRuntime` session events so
/// `getDesktopSessionActivity` reports a real count.
#[derive(Debug, Default)]
pub struct RunningSessions {
    active: BTreeSet<String>,
}

impl RunningSessions {
    pub const fn new() -> Self {
        Self {
            active: BTreeSet::new(),
        }
    }

    pub fn observe_event(&mut self, event_type: &str, session_id: Option<&str>) {
        let Some(session_id) = session_id.map(str::trim).filter(|value| !value.is_empty()) else {
            return;
        };
        match event_type {
            "turn_started" => {
                self.active.insert(session_id.to_owned());
            }
            "turn_complete" | "turn_error" | "cancel" | "interrupt" | "session_ended" => {
                self.active.remove(session_id);
            }
            _ => {}
        }
    }

    pub fn observe_event_json(&mut self, event: &Value) {
        let event_type = event.get("type").and_then(Value::as_str).unwrap_or("");
        let session_id = event.get("sessionId").and_then(Value::as_str);
        self.observe_event(event_type, session_id);
    }

    pub fn count(&self) -> usize {
        self.active.len()
    }

    #[allow(dead_code)]
    pub fn active_sessions(&self) -> Vec<String> {
        self.active.iter().cloned().collect()
    }

    #[allow(dead_code)]
    pub fn clear(&mut self) {
        self.active.clear();
    }
}

/// Removes duplicate paths while preserving their original order.
pub fn dedupe_preserving_order(items: Vec<String>) -> Vec<String> {
    let mut seen = HashSet::new();
    items
        .into_iter()
        .filter(|item| seen.insert(item.clone()))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(label: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "witcode-platform-settings-{label}-{}",
            uuid::Uuid::new_v4()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn setting_updates_preserve_unknown_fields_and_reject_corrupt_json() {
        let dir = temp_dir("preserve");
        fs::write(
            dir.join("setting.json"),
            r#"{"theme":"dark","providers":{"a":1}}"#,
        )
        .unwrap();
        set_reply_language_in_dir(&dir, "  zh-CN  ").unwrap();
        let stored = read_setting_object(&dir).unwrap();
        assert_eq!(stored.get("theme"), Some(&json!("dark")));
        assert_eq!(stored.get("providers"), Some(&json!({"a": 1})));
        assert_eq!(stored.get("replyLanguage"), Some(&json!("zh-CN")));

        set_reply_language_in_dir(&dir, "   ").unwrap();
        let stored = read_setting_object(&dir).unwrap();
        assert_eq!(stored.get("replyLanguage"), None);
        assert_eq!(stored.get("theme"), Some(&json!("dark")));

        let corrupt = temp_dir("corrupt");
        fs::write(corrupt.join("setting.json"), "not json").unwrap();
        assert!(set_reply_language_in_dir(&corrupt, "en").is_err());
        assert_eq!(
            fs::read_to_string(corrupt.join("setting.json")).unwrap(),
            "not json"
        );
        let _ = fs::remove_dir_all(&dir);
        let _ = fs::remove_dir_all(&corrupt);
    }

    #[test]
    fn reply_language_validation_enforces_length_and_control_chars() {
        assert_eq!(normalize_reply_language("").unwrap(), None);
        assert_eq!(
            normalize_reply_language(" English ").unwrap(),
            Some("English".to_owned())
        );
        let long = "a".repeat(REPLY_LANGUAGE_MAX_LENGTH + 1);
        assert!(normalize_reply_language(&long).is_err());
        assert!(normalize_reply_language("bad\nvalue").is_err());
    }

    #[test]
    fn auto_update_preferences_and_skip_versions_round_trip() {
        let dir = temp_dir("update-prefs");
        assert!(!get_auto_update_preferences_in_dir(&dir));
        set_auto_download_and_install_updates_in_dir(&dir, true).unwrap();
        assert!(get_auto_update_preferences_in_dir(&dir));

        let (channel, version) = skip_update_version_in_dir(&dir, " 4.3.0 ").unwrap();
        assert_eq!(channel, "stable");
        assert_eq!(version, "4.3.0");

        update_setting_object(&dir, |map| {
            map.insert("receivePreviewUpdates".to_owned(), json!(true));
            Ok(())
        })
        .unwrap();
        let (channel, _) = skip_update_version_in_dir(&dir, "4.4.0-preview.1").unwrap();
        assert_eq!(channel, "preview");
        let stored = read_setting_object(&dir).unwrap();
        assert_eq!(
            stored["skippedElectronUpdateVersions"],
            json!({"stable": "4.3.0", "preview": "4.4.0-preview.1"})
        );
        assert_eq!(stored["autoDownloadAndInstallUpdates"], json!(true));

        assert!(skip_update_version_in_dir(&dir, "  ").is_err());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn release_notes_ack_only_clears_matching_version() {
        let dir = temp_dir("release-notes");
        let notes = json!({
            "version": "4.3.0",
            "title": "What's new",
            "markdown": "- faster",
            "releaseDate": "2026-12-01"
        });
        persist_pending_release_notes_in_dir(&dir, &notes).unwrap();
        assert_eq!(load_pending_release_notes_in_dir(&dir), Some(notes.clone()));
        assert!(!acknowledge_release_notes_in_dir(&dir, "4.2.1").unwrap());
        assert_eq!(load_pending_release_notes_in_dir(&dir), Some(notes));
        assert!(acknowledge_release_notes_in_dir(&dir, "4.3.0").unwrap());
        assert_eq!(load_pending_release_notes_in_dir(&dir), None);
        assert!(acknowledge_release_notes_in_dir(&dir, "").is_err());
        assert!(persist_pending_release_notes_in_dir(&dir, &json!({"version": "4"})).is_err());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn desktop_zoom_and_endpoint_origin_persist_in_setting_json() {
        let dir = temp_dir("zoom-endpoint");
        assert_eq!(load_desktop_zoom_level_in_dir(&dir), None);
        persist_desktop_zoom_level_in_dir(&dir, 3).unwrap();
        assert_eq!(load_desktop_zoom_level_in_dir(&dir), Some(3));

        let origin =
            set_witcode_endpoint_origin_in_dir(&dir, Some("https://witcode.example.com/")).unwrap();
        assert_eq!(origin.as_deref(), Some("https://witcode.example.com"));
        assert_eq!(
            read_setting_object(&dir)
                .unwrap()
                .get("witcodeEndpointOrigin"),
            Some(&json!("https://witcode.example.com"))
        );
        assert!(set_witcode_endpoint_origin_in_dir(&dir, Some("file:///etc/passwd")).is_err());
        assert!(
            set_witcode_endpoint_origin_in_dir(&dir, Some("https://example.com/path")).is_err()
        );
        assert!(
            set_witcode_endpoint_origin_in_dir(&dir, Some("https://user:pass@example.com"))
                .is_err()
        );
        set_witcode_endpoint_origin_in_dir(&dir, None).unwrap();
        assert_eq!(
            read_setting_object(&dir)
                .unwrap()
                .get("witcodeEndpointOrigin"),
            None
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn app_settings_sync_validates_and_persists_known_fields() {
        let dir = temp_dir("app-settings");
        let patch = json!({
            "closeToTrayOnWindows": true,
            "keepAwakeWhileRunning": false,
            "receivePreviewUpdates": true,
            "shortcutBindings": {"newTask": "Ctrl+N"}
        });
        let outcome = sync_app_settings_in_dir(&dir, patch.as_object().unwrap()).unwrap();
        assert!(outcome.shortcut_bindings_changed);
        assert!(outcome.receive_preview_updates_changed);
        assert_eq!(outcome.close_to_tray_on_windows, Some(true));
        let state = read_bridge_state(&dir);
        assert_eq!(state["closeToTrayOnWindows"], json!(true));
        assert_eq!(state["receivePreviewUpdates"], json!(true));
        assert_eq!(state["shortcutBindings"], json!({"newTask": "Ctrl+N"}));

        let invalid = json!({"closeToTrayOnWindows": "yes"});
        assert!(sync_app_settings_in_dir(&dir, invalid.as_object().unwrap()).is_err());
        let invalid = json!({"shortcutBindings": "bad"});
        assert!(sync_app_settings_in_dir(&dir, invalid.as_object().unwrap()).is_err());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn telemetry_context_validates_and_merges_into_telemetry_state() {
        let dir = temp_dir("telemetry-context");
        fs::write(dir.join("telemetry-state.json"), r#"{"deviceMid":"d-1"}"#).unwrap();
        let normalized = sync_telemetry_context_in_dir(
            &dir,
            &json!({
                "clientTimezone": "Asia/Shanghai",
                "clientLanguage": "zh-CN",
                "screenResolution": "2560x1440",
                "extra": "dropped"
            }),
        )
        .unwrap();
        assert_eq!(
            normalized,
            json!({
                "clientTimezone": "Asia/Shanghai",
                "clientLanguage": "zh-CN",
                "screenResolution": "2560x1440"
            })
        );
        let stored: Value =
            serde_json::from_str(&fs::read_to_string(dir.join("telemetry-state.json")).unwrap())
                .unwrap();
        assert_eq!(stored["deviceMid"], json!("d-1"));
        assert_eq!(
            stored["rendererContext"]["clientTimezone"],
            json!("Asia/Shanghai")
        );
        assert!(validate_telemetry_context(&json!({"clientTimezone": "UTC"})).is_err());
        assert!(validate_telemetry_context(&json!({
            "clientTimezone": "UTC", "clientLanguage": "en-US", "screenResolution": "1x1", "uiMode": 5
        }))
        .is_err());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn trace_config_and_payload_validators_enforce_contract_bounds() {
        let default_config = default_renderer_action_trace_config();
        assert_eq!(
            validate_renderer_action_trace_config(&default_config).unwrap(),
            default_config
        );
        assert!(validate_renderer_action_trace_config(&json!({
            "enabled": true, "sampleRatio": 0.5, "enabledGroups": [], "configVersion": "v1"
        }))
        .is_err());
        assert!(validate_renderer_action_trace_config(&json!({
            "enabled": true, "sampleRatio": 0.2, "enabledGroups": ["bogus"], "configVersion": "v1"
        }))
        .is_err());
        assert!(validate_renderer_action_trace_config(&json!({
            "enabled": true, "sampleRatio": 0.2, "enabledGroups": ["core"], "configVersion": "v1"
        }))
        .is_ok());

        assert!(validate_telemetry_event_payload(&json!({
            "elementName": "send",
            "eventRegion": "composer",
            "eventType": "click",
            "context": {
                "clientTimezone": "UTC",
                "clientLanguage": "en-US",
                "screenResolution": "800x600"
            }
        }))
        .is_ok());
        assert!(validate_telemetry_event_payload(&json!({"elementName": "send"})).is_err());
        assert!(validate_arms_custom_event_payload(&json!({"name": "evt", "group": "ui"})).is_ok());
        assert!(validate_arms_custom_event_payload(&json!({"name": "", "group": "ui"})).is_err());
        assert!(validate_renderer_action_trace_batch(&json!({
            "version": 1, "rendererInstanceId": "r-1", "spans": []
        }))
        .is_ok());
        assert!(validate_renderer_action_trace_batch(&json!({
            "version": 2, "rendererInstanceId": "r-1", "spans": []
        }))
        .is_err());
        assert!(validate_renderer_action_trace_batch(&json!({
            "version": 1, "rendererInstanceId": "r-1",
            "spans": vec![json!({}); 33]
        }))
        .is_err());
        assert!(validate_local_ttft_batch(&json!({"spans": []})).is_ok());
        assert!(validate_renderer_heap_sample(&json!({"used": 1})).is_ok());
        assert!(validate_renderer_heap_sample(&json!([1])).is_err());
    }

    #[test]
    fn spool_appends_rotates_and_rejects_oversized_records() {
        let dir = temp_dir("spool");
        append_spool_record_in_dir(&dir, "telemetry", "event", &json!({"a": 1}), 1024).unwrap();
        append_spool_record_in_dir(&dir, "telemetry", "arms", &json!({"b": 2}), 1024).unwrap();
        let path = dir.join("telemetry-spool").join("telemetry.jsonl");
        let content = fs::read_to_string(&path).unwrap();
        assert_eq!(content.lines().count(), 2);
        let first: Value = serde_json::from_str(content.lines().next().unwrap()).unwrap();
        assert_eq!(first["kind"], json!("event"));
        assert_eq!(first["payload"], json!({"a": 1}));
        assert!(first["timestamp"].as_u64().is_some());

        // Exceeding the cap rotates the previous content to `.1`.
        append_spool_record_in_dir(&dir, "telemetry", "event", &json!({"c": 3}), 80).unwrap();
        let rotated = dir.join("telemetry-spool").join("telemetry.jsonl.1");
        assert!(rotated.exists());
        assert_eq!(fs::read_to_string(&path).unwrap().lines().count(), 1);

        assert!(append_spool_record_in_dir(&dir, "../bad", "event", &json!({}), 1024).is_err());
        assert!(
            append_spool_record_in_dir(&dir, "telemetry", "bad kind", &json!({}), 1024).is_err()
        );
        assert!(append_spool_record_in_dir(
            &dir,
            "telemetry",
            "event",
            &json!({"big": "x".repeat(200)}),
            64
        )
        .is_err());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn running_sessions_track_turn_lifecycle() {
        let mut sessions = RunningSessions::new();
        sessions.observe_event_json(&json!({"type": "session_created", "sessionId": "s1"}));
        assert_eq!(sessions.count(), 0);
        sessions.observe_event_json(&json!({"type": "turn_started", "sessionId": "s1"}));
        sessions.observe_event_json(&json!({"type": "turn_started", "sessionId": "s2"}));
        sessions.observe_event_json(&json!({"type": "turn_started", "sessionId": "s1"}));
        assert_eq!(sessions.count(), 2);
        assert_eq!(
            sessions.active_sessions(),
            vec!["s1".to_owned(), "s2".to_owned()]
        );
        sessions.observe_event_json(&json!({"type": "turn_complete", "sessionId": "s1"}));
        assert_eq!(sessions.count(), 1);
        sessions.observe_event_json(&json!({"type": "turn_error", "sessionId": "s2"}));
        assert_eq!(sessions.count(), 0);
        sessions.observe_event_json(&json!({"type": "turn_started"}));
        assert_eq!(sessions.count(), 0);
        assert_eq!(
            dedupe_preserving_order(vec!["a".to_owned(), "b".to_owned(), "a".to_owned()]),
            vec!["a".to_owned(), "b".to_owned()]
        );
    }
}
