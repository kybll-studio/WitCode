//! Auto-update platform state machine.
//!
//! This build ships without a configured update feed/signature, so the native download/install
//! steps fail explicitly instead of fabricating success. The state machine, persistence of update
//! preferences/skipped versions/release notes and the event plumbing are real so a future native
//! updater (or a `tauri-plugin-updater` backed implementation) can drive them through
//! [`publish_update_state`], [`publish_update_check_result`] and
//! [`publish_post_update_release_notes`].

use serde_json::{json, Map, Value};
use tauri::{AppHandle, Manager, WebviewUrl, WebviewWindow, WebviewWindowBuilder};

use crate::platform::settings;
use crate::platform::{emit_platform_event, system, PlatformManager};

pub const UPDATE_UNAVAILABLE_REASON: &str =
    "update service is unavailable: no update feed is configured for this build";
pub const UPDATE_DOWNLOAD_UNAVAILABLE: &str =
    "update download is unavailable: native updater is not configured for this build";
pub const UPDATE_INSTALL_UNAVAILABLE: &str =
    "update installation is unavailable: native updater is not configured for this build";

/// `openUpdateStatusWindow` creates (or focuses) this standalone Webview window. The fixed
/// label is also used by `ui/shell` to close itself and by `capabilities/update-status.json`.
pub const UPDATE_STATUS_WINDOW_LABEL: &str = "update-status";
/// Fixed app route for the standalone update window; the renderer entry
/// (`ui/shell/main.tsx`) branches on the `window=update-status` query. Callers can never inject
/// this URL.
pub const UPDATE_STATUS_WINDOW_URL_PATH: &str = "index.html?window=update-status";
pub const UPDATE_STATUS_WINDOW_TITLE: &str = "WitCode";
pub const UPDATE_STATUS_WINDOW_WIDTH: f64 = 520.0;
pub const UPDATE_STATUS_WINDOW_HEIGHT: f64 = 680.0;
pub const UPDATE_STATUS_WINDOW_MIN_WIDTH: f64 = 420.0;
pub const UPDATE_STATUS_WINDOW_MIN_HEIGHT: f64 = 540.0;
const MAX_WINDOW_ERROR_LENGTH: usize = 240;
/// Bound untrusted values echoed into validation error strings (logs/diagnostics/UI toasts).
const MAX_ERROR_ECHO_CHARS: usize = 64;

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

/// Normalizes an OS/windowing error into a bounded, control-character-free message. Native
/// window errors can contain newlines/control bytes; the renderer only needs a short reason.
pub fn format_update_status_window_error(context: &str, raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .map(|ch| if ch.is_control() { ' ' } else { ch })
        .take(MAX_WINDOW_ERROR_LENGTH)
        .collect();
    let normalized = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    if normalized.is_empty() {
        format!("{context}: unknown windowing error")
    } else {
        format!("{context}: {normalized}")
    }
}

fn log_update_status_window_error(context: &str, error: &tauri::Error) {
    eprintln!(
        "witcode: {}",
        format_update_status_window_error(context, &error.to_string())
    );
}

fn focus_update_status_window(window: &WebviewWindow) -> Result<(), String> {
    // A minimized window must be restored before show/focus can bring it forward.
    let _ = window.unminimize();
    window.show().map_err(|error| {
        format_update_status_window_error("failed to show update status window", &error.to_string())
    })?;
    if let Err(error) = window.set_focus() {
        // The window is already visible at this point; surface the focus issue but do not turn
        // a real open into an error that would make the caller fall back to a second surface.
        log_update_status_window_error("failed to focus update status window", &error);
    }
    Ok(())
}

/// Opens (or re-focuses) the standalone update-status window.
pub fn open_update_status_window(app: &AppHandle) -> Result<Value, String> {
    if let Some(window) = app.get_webview_window(UPDATE_STATUS_WINDOW_LABEL) {
        focus_update_status_window(&window)?;
        return Ok(Value::Null);
    }

    let builder = WebviewWindowBuilder::new(
        app,
        UPDATE_STATUS_WINDOW_LABEL,
        WebviewUrl::App(UPDATE_STATUS_WINDOW_URL_PATH.into()),
    )
    .title(UPDATE_STATUS_WINDOW_TITLE)
    .inner_size(UPDATE_STATUS_WINDOW_WIDTH, UPDATE_STATUS_WINDOW_HEIGHT)
    .min_inner_size(
        UPDATE_STATUS_WINDOW_MIN_WIDTH,
        UPDATE_STATUS_WINDOW_MIN_HEIGHT,
    )
    .resizable(true)
    .center();

    let window = match builder.build() {
        Ok(window) => window,
        Err(error) => {
            // A concurrent caller may have created the fixed-label window between the lookup
            // above and `build`; reuse it instead of reporting a spurious failure.
            if let Some(existing) = app.get_webview_window(UPDATE_STATUS_WINDOW_LABEL) {
                focus_update_status_window(&existing)?;
                return Ok(Value::Null);
            }
            return Err(format_update_status_window_error(
                "failed to open update status window",
                &error.to_string(),
            ));
        }
    };
    if let Err(error) = window.set_focus() {
        log_update_status_window_error("failed to focus update status window", &error);
    }
    Ok(Value::Null)
}

pub fn default_update_state() -> Value {
    json!({ "kind": "idle", "enabled": false })
}

fn required_version(map: &Map<String, Value>, context: &str) -> Result<String, String> {
    match map.get("version").and_then(Value::as_str) {
        Some(version) if !version.trim().is_empty() && version.len() <= 128 => {
            Ok(version.trim().to_owned())
        }
        _ => Err(format!("{context}: version must be a non-empty string")),
    }
}

fn validate_optional_release_notes(map: &Map<String, Value>, context: &str) -> Result<(), String> {
    match map.get("releaseNotes") {
        None | Some(Value::Null) => Ok(()),
        Some(notes) => settings::validate_update_release_notes(notes)
            .map(|_| ())
            .map_err(|error| format!("{context}: {error}")),
    }
}

/// Validates an `UpdateStatePayload` before storing or emitting it.
pub fn validate_update_state_payload(value: &Value) -> Result<Value, String> {
    let Value::Object(map) = value else {
        return Err("update state payload must be an object".to_owned());
    };
    let Some(kind) = map.get("kind").and_then(Value::as_str) else {
        return Err("update state payload is missing kind".to_owned());
    };
    if !matches!(
        kind,
        "idle" | "checking" | "update-available" | "download-progress" | "update-downloaded"
    ) {
        return Err(format!(
            "unsupported update state kind: {}",
            bounded_echo(kind)
        ));
    }
    if map.get("enabled").and_then(Value::as_bool).is_none() {
        return Err("update state payload is missing enabled".to_owned());
    }
    match kind {
        "update-available" | "update-downloaded" => {
            required_version(map, "update state payload")?;
        }
        "download-progress" => {
            if map.get("progress").and_then(Value::as_str).is_none() {
                return Err("update state payload is missing progress".to_owned());
            }
            if let Some(version) = map.get("version") {
                if !version.is_null() {
                    required_version(map, "update state payload")?;
                }
            }
        }
        _ => {}
    }
    validate_optional_release_notes(map, "update state payload")?;
    Ok(value.clone())
}

/// Validates an `UpdateCheckResultPayload` emitted by manual update checks.
pub fn validate_update_check_result_payload(value: &Value) -> Result<Value, String> {
    let Value::Object(map) = value else {
        return Err("update check result payload must be an object".to_owned());
    };
    let Some(kind) = map.get("kind").and_then(Value::as_str) else {
        return Err("update check result is missing kind".to_owned());
    };
    match kind {
        "up-to-date" => match map.get("currentVersion").and_then(Value::as_str) {
            Some(version) if !version.trim().is_empty() => {}
            _ => return Err("update check result is missing currentVersion".to_owned()),
        },
        "available" | "downloading" | "ready" => {
            required_version(map, "update check result")?;
        }
        "already-downloading" => {
            required_version(map, "update check result")?;
            if map.get("progress").and_then(Value::as_str).is_none() {
                return Err("update check result is missing progress".to_owned());
            }
        }
        "dev-skipped" => {}
        "error" => match map.get("message").and_then(Value::as_str) {
            Some(message) if !message.is_empty() => {}
            _ => return Err("update check result is missing message".to_owned()),
        },
        other => {
            return Err(format!(
                "unsupported update check result kind: {}",
                bounded_echo(other)
            ))
        }
    }
    validate_optional_release_notes(map, "update check result")?;
    Ok(value.clone())
}

#[derive(Debug, Clone)]
pub struct UpdateRuntime {
    state: Value,
    latest_ready_version: Option<String>,
    pending_release_notes: Option<Value>,
    available_before_download: Option<Value>,
}

impl Default for UpdateRuntime {
    fn default() -> Self {
        Self {
            state: default_update_state(),
            latest_ready_version: None,
            pending_release_notes: None,
            available_before_download: None,
        }
    }
}

impl UpdateRuntime {
    pub fn state_payload(&self) -> Value {
        self.state.clone()
    }

    pub fn state_kind(&self) -> &str {
        self.state
            .get("kind")
            .and_then(Value::as_str)
            .unwrap_or("idle")
    }

    pub fn latest_ready_version(&self) -> Option<String> {
        self.latest_ready_version.clone()
    }

    pub fn pending_release_notes(&self) -> Option<Value> {
        self.pending_release_notes.clone()
    }

    pub fn set_pending_release_notes(&mut self, notes: Option<Value>) {
        self.pending_release_notes = notes;
    }

    /// Stores a validated state payload and updates derived ready/release-note facts.
    pub fn apply_state(&mut self, payload: Value) -> Result<(), String> {
        let validated = validate_update_state_payload(&payload)?;
        let kind = validated
            .get("kind")
            .and_then(Value::as_str)
            .unwrap_or("idle")
            .to_owned();
        if kind == "download-progress" {
            if self.state_kind() == "update-available" {
                self.available_before_download = Some(self.state.clone());
            }
        } else {
            self.available_before_download = None;
        }
        if kind == "update-downloaded" {
            if let Some(version) = validated.get("version").and_then(Value::as_str) {
                self.latest_ready_version = Some(version.to_owned());
            }
            if let Some(notes) = validated.get("releaseNotes") {
                if !notes.is_null() {
                    self.pending_release_notes = Some(notes.clone());
                }
            }
        } else {
            // Only `update-downloaded` means a downloaded update is ready to install. Leaving it
            // (idle/checking/update-available/download-progress) must drop the stale ready version
            // so `onUpdateReady` replay agrees with `onUpdateStateChanged` / `getUpdateState`.
            self.latest_ready_version = None;
        }
        self.state = validated;
        Ok(())
    }

    /// Cancels an in-progress download by restoring the state captured before it started.
    pub fn cancel_download(&mut self) -> Option<Value> {
        if self.state_kind() != "download-progress" {
            return None;
        }
        let enabled = self
            .state
            .get("enabled")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let restored = self.available_before_download.take().unwrap_or_else(|| {
            // No captured `update-available` snapshot (e.g. state restored directly into
            // `download-progress`): still preserve the current `enabled` preference instead of
            // forcing the updater toggle off.
            json!({ "kind": "idle", "enabled": enabled })
        });
        self.state = restored.clone();
        Some(restored)
    }

    pub fn acknowledge_release_notes(&mut self, version: &str) -> bool {
        let matches = self
            .pending_release_notes
            .as_ref()
            .and_then(|notes| notes.get("version"))
            .and_then(Value::as_str)
            == Some(version);
        if matches {
            self.pending_release_notes = None;
        }
        matches
    }
}

pub fn unavailable_check_result() -> Value {
    json!({ "kind": "error", "message": UPDATE_UNAVAILABLE_REASON })
}

pub fn download_update_error() -> String {
    UPDATE_DOWNLOAD_UNAVAILABLE.to_owned()
}

pub fn quit_and_install_error(runtime: &UpdateRuntime) -> String {
    if runtime.state_kind() == "update-downloaded" {
        UPDATE_INSTALL_UNAVAILABLE.to_owned()
    } else {
        "no downloaded update is ready to install".to_owned()
    }
}

/// Validates, stores and emits `onUpdateStateChanged` (plus `onUpdateReady` for downloaded
/// updates). Returns the highest subscriber count reached.
#[allow(dead_code)]
pub fn publish_update_state(app: &AppHandle, payload: Value) -> Result<usize, String> {
    let manager = app.state::<PlatformManager>();
    let (state, ready_version) = {
        let mut inner = manager.lock();
        inner.update.apply_state(payload)?;
        let state = inner.update.state_payload();
        let ready = inner.update.latest_ready_version();
        (state, ready)
    };
    let mut count = emit_platform_event(app, &manager, "onUpdateStateChanged", state.clone());
    let downloaded = state.get("kind").and_then(Value::as_str) == Some("update-downloaded");
    if downloaded {
        if let Some(version) = ready_version {
            count = count.max(emit_platform_event(
                app,
                &manager,
                "onUpdateReady",
                Value::String(version),
            ));
        }
    }
    Ok(count)
}

#[allow(dead_code)]
pub fn publish_update_check_result(app: &AppHandle, payload: Value) -> Result<usize, String> {
    let validated = validate_update_check_result_payload(&payload)?;
    let manager = app.state::<PlatformManager>();
    Ok(emit_platform_event(
        app,
        &manager,
        "onUpdateCheckResult",
        validated,
    ))
}

/// Persists pending release notes and emits `onPostUpdateReleaseNotes`.
#[allow(dead_code)]
pub fn publish_post_update_release_notes(app: &AppHandle, payload: Value) -> Result<usize, String> {
    let validated = settings::validate_update_release_notes(&payload)?;
    if let Some(config_dir) = system::resolve_config_dir(app) {
        settings::persist_pending_release_notes_in_dir(&config_dir, &validated)?;
    }
    let manager = app.state::<PlatformManager>();
    manager
        .lock()
        .update
        .set_pending_release_notes(Some(validated.clone()));
    Ok(emit_platform_event(
        app,
        &manager,
        "onPostUpdateReleaseNotes",
        validated,
    ))
}

pub fn acknowledge_release_notes(app: &AppHandle, version: &str) -> Result<Value, String> {
    let trimmed = version.trim();
    if trimmed.is_empty() {
        return Err(
            "invalid arguments for acknowledgePostUpdateReleaseNotes: version must not be empty"
                .to_owned(),
        );
    }
    if let Some(config_dir) = system::resolve_config_dir(app) {
        settings::acknowledge_release_notes_in_dir(&config_dir, trimmed)?;
    }
    let manager = app.state::<PlatformManager>();
    manager.lock().update.acknowledge_release_notes(trimmed);
    Ok(Value::Null)
}

pub fn cancel_update_download(app: &AppHandle) -> Result<Value, String> {
    let manager = app.state::<PlatformManager>();
    let restored = manager.lock().update.cancel_download();
    if let Some(state) = restored {
        emit_platform_event(app, &manager, "onUpdateStateChanged", state);
    }
    Ok(Value::Null)
}

pub fn quit_and_install(app: &AppHandle) -> Result<Value, String> {
    let manager = app.state::<PlatformManager>();
    let error = {
        let inner = manager.lock();
        quit_and_install_error(&inner.update)
    };
    Err(error)
}

/// Manual "check for updates" menu command. Without a configured update feed this emits an
/// explicit error check result rather than pretending the app is up to date.
pub fn check_for_updates(app: &AppHandle) -> Result<Value, String> {
    let manager = app.state::<PlatformManager>();
    emit_platform_event(
        app,
        &manager,
        "onUpdateCheckResult",
        unavailable_check_result(),
    );
    Ok(Value::Null)
}

pub fn get_auto_update_preferences(app: &AppHandle) -> Value {
    let enabled = system::resolve_config_dir(app)
        .map(|dir| settings::get_auto_update_preferences_in_dir(&dir))
        .unwrap_or(false);
    json!({ "autoDownloadAndInstallUpdates": enabled })
}

pub fn set_auto_download_and_install_updates(
    app: &AppHandle,
    enabled: bool,
) -> Result<Value, String> {
    let config_dir = system::resolve_config_dir(app)
        .ok_or_else(|| "failed to resolve WitCode config directory".to_owned())?;
    settings::set_auto_download_and_install_updates_in_dir(&config_dir, enabled)?;
    let manager = app.state::<PlatformManager>();
    emit_platform_event(app, &manager, "onSettingsChanged", Value::Null);
    Ok(Value::Null)
}

pub fn skip_update_version(app: &AppHandle, version: &str) -> Result<Value, String> {
    let config_dir = system::resolve_config_dir(app)
        .ok_or_else(|| "failed to resolve WitCode config directory".to_owned())?;
    settings::skip_update_version_in_dir(&config_dir, version)?;
    Ok(Value::Null)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_state_reports_updater_disabled() {
        let runtime = UpdateRuntime::default();
        assert_eq!(
            runtime.state_payload(),
            json!({"kind": "idle", "enabled": false})
        );
        assert_eq!(runtime.latest_ready_version(), None);
        assert_eq!(runtime.pending_release_notes(), None);
    }

    #[test]
    fn state_payload_validation_rejects_malformed_shapes() {
        assert!(validate_update_state_payload(&json!({"kind": "idle", "enabled": false})).is_ok());
        assert!(
            validate_update_state_payload(&json!({"kind": "checking", "enabled": true})).is_ok()
        );
        assert!(validate_update_state_payload(&json!({
            "kind": "update-available", "enabled": true, "version": "4.3.0"
        }))
        .is_ok());
        assert!(validate_update_state_payload(&json!({
            "kind": "download-progress", "enabled": true, "progress": "42%"
        }))
        .is_ok());
        assert!(validate_update_state_payload(&json!({
            "kind": "update-downloaded", "enabled": true, "version": "4.3.0",
            "releaseNotes": {"version": "4.3.0", "title": "t", "markdown": "m"}
        }))
        .is_ok());

        for bad in [
            json!("idle"),
            json!({"kind": "bogus", "enabled": true}),
            json!({"kind": "idle"}),
            json!({"kind": "update-available", "enabled": true}),
            json!({"kind": "update-available", "enabled": true, "version": " "}),
            json!({"kind": "download-progress", "enabled": true}),
            json!({"kind": "update-downloaded", "enabled": true, "version": "1",
                "releaseNotes": {"version": "1"}}),
        ] {
            assert!(
                validate_update_state_payload(&bad).is_err(),
                "expected invalid payload: {bad}"
            );
        }
    }

    #[test]
    fn check_result_validation_covers_all_upstream_kinds() {
        for ok in [
            json!({"kind": "up-to-date", "currentVersion": "4.2.0"}),
            json!({"kind": "available", "version": "4.3.0"}),
            json!({"kind": "downloading", "version": "4.3.0"}),
            json!({"kind": "already-downloading", "version": "4.3.0", "progress": "10%"}),
            json!({"kind": "ready", "version": "4.3.0"}),
            json!({"kind": "dev-skipped"}),
            json!({"kind": "error", "message": "boom"}),
        ] {
            assert!(
                validate_update_check_result_payload(&ok).is_ok(),
                "expected valid: {ok}"
            );
        }
        for bad in [
            json!({"kind": "up-to-date"}),
            json!({"kind": "downloading"}),
            json!({"kind": "already-downloading", "version": "4.3.0"}),
            json!({"kind": "error"}),
            json!({"kind": "nope"}),
            json!([]),
        ] {
            assert!(
                validate_update_check_result_payload(&bad).is_err(),
                "expected invalid: {bad}"
            );
        }
    }

    #[test]
    fn runtime_tracks_ready_version_download_cancel_and_release_notes() {
        let mut runtime = UpdateRuntime::default();
        runtime
            .apply_state(json!({
                "kind": "update-available", "enabled": true, "version": "4.3.0"
            }))
            .unwrap();
        assert_eq!(runtime.state_kind(), "update-available");

        runtime
            .apply_state(json!({
                "kind": "download-progress", "enabled": true, "progress": "30%", "version": "4.3.0"
            }))
            .unwrap();
        let restored = runtime.cancel_download().unwrap();
        assert_eq!(restored["kind"], json!("update-available"));
        assert_eq!(runtime.state_kind(), "update-available");
        assert_eq!(runtime.cancel_download(), None);

        let notes = json!({"version": "4.3.0", "title": "New", "markdown": "- x"});
        runtime
            .apply_state(json!({
                "kind": "update-downloaded", "enabled": true, "version": "4.3.0",
                "releaseNotes": notes
            }))
            .unwrap();
        assert_eq!(runtime.latest_ready_version().as_deref(), Some("4.3.0"));
        assert_eq!(runtime.pending_release_notes(), Some(notes));
        assert!(!runtime.acknowledge_release_notes("4.2.0"));
        assert!(runtime.acknowledge_release_notes("4.3.0"));
        assert_eq!(runtime.pending_release_notes(), None);
        assert!(!runtime.acknowledge_release_notes("4.3.0"));
    }

    #[test]
    fn leaving_downloaded_clears_ready_version() {
        let mut runtime = UpdateRuntime::default();
        runtime
            .apply_state(json!({
                "kind": "update-downloaded", "enabled": true, "version": "4.3.0"
            }))
            .unwrap();
        assert_eq!(runtime.latest_ready_version().as_deref(), Some("4.3.0"));

        // Checking/idle/update-available/download-progress all mean no ready download.
        for next in [
            json!({ "kind": "checking", "enabled": true }),
            json!({ "kind": "idle", "enabled": true }),
            json!({ "kind": "update-available", "enabled": true, "version": "4.4.0" }),
            json!({
                "kind": "download-progress", "enabled": true, "progress": "10%", "version": "4.4.0"
            }),
        ] {
            runtime
                .apply_state(json!({
                    "kind": "update-downloaded", "enabled": true, "version": "4.3.0"
                }))
                .unwrap();
            assert_eq!(runtime.latest_ready_version().as_deref(), Some("4.3.0"));

            runtime.apply_state(next.clone()).unwrap();
            assert_eq!(
                runtime.latest_ready_version(),
                None,
                "stale ready version survived transition to {next}"
            );
            assert_eq!(runtime.state_payload(), next);

            // Re-downloading a later version populates the ready version again.
            runtime
                .apply_state(json!({
                    "kind": "update-downloaded", "enabled": true, "version": "4.5.0"
                }))
                .unwrap();
            assert_eq!(runtime.latest_ready_version().as_deref(), Some("4.5.0"));
        }
    }

    #[test]
    fn cancel_without_snapshot_preserves_enabled_preference() {
        let mut runtime = UpdateRuntime::default();
        // Restored directly into download-progress without an `update-available` snapshot.
        runtime
            .apply_state(json!({
                "kind": "download-progress", "enabled": true, "progress": "10%", "version": "4.3.0"
            }))
            .unwrap();
        assert_eq!(
            runtime.cancel_download().unwrap(),
            json!({ "kind": "idle", "enabled": true })
        );
        assert_eq!(
            runtime.state_payload(),
            json!({ "kind": "idle", "enabled": true })
        );
        assert_eq!(runtime.cancel_download(), None);

        runtime
            .apply_state(json!({
                "kind": "download-progress", "enabled": false, "progress": "5%"
            }))
            .unwrap();
        assert_eq!(
            runtime.cancel_download().unwrap(),
            json!({ "kind": "idle", "enabled": false })
        );
        assert_eq!(runtime.cancel_download(), None);

        // A captured update-available snapshot still restores that state unchanged.
        runtime
            .apply_state(json!({
                "kind": "update-available", "enabled": true, "version": "4.3.0"
            }))
            .unwrap();
        runtime
            .apply_state(json!({
                "kind": "download-progress", "enabled": true, "progress": "80%", "version": "4.3.0"
            }))
            .unwrap();
        assert_eq!(
            runtime.cancel_download().unwrap(),
            json!({ "kind": "update-available", "enabled": true, "version": "4.3.0" })
        );
    }

    #[test]
    fn unknown_kind_errors_are_bounded_and_sanitized() {
        let long_kind = format!("bogus\n\t{}", "k".repeat(500));
        let state_error = validate_update_state_payload(&json!({
            "kind": long_kind.clone(),
            "enabled": true
        }))
        .unwrap_err();
        assert!(state_error.starts_with("unsupported update state kind: bogus  "));
        assert!(
            state_error.len() < 300,
            "error was not bounded: {}",
            state_error.len()
        );
        assert!(!state_error.chars().any(char::is_control));

        let check_error =
            validate_update_check_result_payload(&json!({ "kind": long_kind })).unwrap_err();
        assert!(check_error.starts_with("unsupported update check result kind: bogus  "));
        assert!(
            check_error.len() < 300,
            "error was not bounded: {}",
            check_error.len()
        );
        assert!(!check_error.chars().any(char::is_control));
    }

    #[test]
    fn unavailable_actions_return_explicit_errors() {
        assert_eq!(download_update_error(), UPDATE_DOWNLOAD_UNAVAILABLE);
        let mut runtime = UpdateRuntime::default();
        assert_eq!(
            quit_and_install_error(&runtime),
            "no downloaded update is ready to install"
        );
        runtime
            .apply_state(json!({
                "kind": "update-downloaded", "enabled": true, "version": "4.3.0"
            }))
            .unwrap();
        assert_eq!(quit_and_install_error(&runtime), UPDATE_INSTALL_UNAVAILABLE);
        assert_eq!(
            unavailable_check_result(),
            json!({"kind": "error", "message": UPDATE_UNAVAILABLE_REASON})
        );
    }

    #[test]
    fn update_status_window_route_and_size_are_fixed() {
        assert_eq!(UPDATE_STATUS_WINDOW_LABEL, "update-status");
        assert_eq!(
            UPDATE_STATUS_WINDOW_URL_PATH,
            "index.html?window=update-status"
        );
        assert_eq!(UPDATE_STATUS_WINDOW_TITLE, "WitCode");
        assert_eq!(UPDATE_STATUS_WINDOW_WIDTH, 520.0);
        assert_eq!(UPDATE_STATUS_WINDOW_HEIGHT, 680.0);
        // Both sides are constants, so assert at compile time rather than at runtime.
        const {
            assert!(UPDATE_STATUS_WINDOW_MIN_WIDTH <= UPDATE_STATUS_WINDOW_WIDTH);
            assert!(UPDATE_STATUS_WINDOW_MIN_HEIGHT <= UPDATE_STATUS_WINDOW_HEIGHT);
        };
    }

    #[test]
    fn update_status_window_errors_are_bounded_and_strip_control_characters() {
        let error = format_update_status_window_error(
            "failed to open update status window",
            "denied\n\r\t\u{0}by OS: failed to create webview",
        );
        assert_eq!(
            error,
            "failed to open update status window: denied by OS: failed to create webview"
        );

        let blank = format_update_status_window_error("failed to open", " \n\t ");
        assert_eq!(blank, "failed to open: unknown windowing error");

        let long = "x".repeat(MAX_WINDOW_ERROR_LENGTH * 4);
        let truncated = format_update_status_window_error("failed to show", &long);
        assert_eq!(
            truncated,
            format!("failed to show: {}", "x".repeat(MAX_WINDOW_ERROR_LENGTH))
        );
        assert!(truncated.chars().all(|ch| !ch.is_control()));
    }
}
