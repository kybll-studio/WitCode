//! Renderer settings sync, reply language persistence, telemetry/trace reporting and trace config.
//!
//! Telemetry payloads are validated and appended to a bounded local JSONL spool under the host's
//! config directory; no network telemetry endpoint is configured in this build, so nothing is
//! transmitted. Trace configuration is served from the in-memory runtime state.

use std::path::PathBuf;

use serde_json::{Map, Value};
use tauri::{AppHandle, Manager};

use crate::platform::{emit_platform_event, settings, system, window, PlatformManager};

fn config_dir(app: &AppHandle) -> Result<PathBuf, String> {
    system::resolve_config_dir(app)
        .ok_or_else(|| "failed to resolve WitCode config directory".to_owned())
}

/// Applies a validated `syncAppSettings` patch. `receivePreviewUpdates` and
/// `keepAwakeWhileRunning` are mirrored into `setting.json` so host/startup
/// readers observe the same value, and keep-awake is applied to the OS now.
pub fn sync_app_settings(app: &AppHandle, patch: &Map<String, Value>) -> Result<Value, String> {
    let config_dir = config_dir(app)?;
    let outcome = settings::sync_app_settings_in_dir(&config_dir, patch)?;
    if outcome.receive_preview_updates_changed {
        if let Some(enabled) = outcome.receive_preview_updates {
            settings::update_setting_object(&config_dir, |map| {
                map.insert("receivePreviewUpdates".to_owned(), Value::Bool(enabled));
                Ok(())
            })?;
        }
    }
    if let Some(enabled) = outcome.keep_awake_while_running {
        settings::update_setting_object(&config_dir, |map| {
            map.insert("keepAwakeWhileRunning".to_owned(), Value::Bool(enabled));
            Ok(())
        })?;
        window::set_keep_awake_while_running(enabled);
    }
    Ok(Value::Null)
}

/// Persists `syncTelemetryContext` into `telemetry-state.json` (merged with existing fields).
pub fn sync_telemetry_context(app: &AppHandle, context: &Value) -> Result<Value, String> {
    let config_dir = config_dir(app)?;
    settings::sync_telemetry_context_in_dir(&config_dir, context)?;
    Ok(Value::Null)
}

/// Persists `replyLanguage` (empty clears it) and notifies renderers via `onSettingsChanged`.
pub fn set_reply_language(app: &AppHandle, language: &str) -> Result<Value, String> {
    let config_dir = config_dir(app)?;
    settings::set_reply_language_in_dir(&config_dir, language)?;
    let manager = app.state::<PlatformManager>();
    emit_platform_event(app, &manager, "onSettingsChanged", Value::Null);
    Ok(Value::Null)
}

fn append_spool_record(
    app: &AppHandle,
    spool: &str,
    kind: &str,
    payload: &Value,
    max_bytes: usize,
) -> Result<Value, String> {
    let config_dir = config_dir(app)?;
    settings::append_spool_record_in_dir(&config_dir, spool, kind, payload, max_bytes as u64)?;
    Ok(Value::Null)
}

pub fn report_telemetry_event(app: &AppHandle, payload: &Value) -> Result<Value, String> {
    settings::validate_telemetry_event_payload(payload)?;
    append_spool_record(
        app,
        "telemetry-events",
        "renderer_telemetry_event",
        payload,
        settings::MAX_SPOOL_RECORD_BYTES,
    )
}

pub fn report_arms_custom_event(app: &AppHandle, payload: &Value) -> Result<Value, String> {
    settings::validate_arms_custom_event_payload(payload)?;
    append_spool_record(
        app,
        "telemetry-events",
        "arms_custom_event",
        payload,
        settings::MAX_SPOOL_RECORD_BYTES,
    )
}

pub fn report_renderer_action_trace_batch(app: &AppHandle, batch: &Value) -> Result<Value, String> {
    settings::validate_renderer_action_trace_batch(batch)?;
    append_spool_record(
        app,
        "action-trace",
        "action_trace_batch",
        batch,
        settings::MAX_SPOOL_RECORD_BYTES,
    )
}

pub fn report_local_ttft_batch(app: &AppHandle, batch: &Value) -> Result<Value, String> {
    settings::validate_local_ttft_batch(batch)?;
    append_spool_record(
        app,
        "local-ttft",
        "local_ttft_batch",
        batch,
        settings::MAX_SPOOL_RECORD_BYTES,
    )
}

pub fn report_renderer_heap_sample(app: &AppHandle, sample: &Value) -> Result<Value, String> {
    settings::validate_renderer_heap_sample(sample)?;
    append_spool_record(
        app,
        "renderer-heap",
        "heap_sample",
        sample,
        settings::MAX_SPOOL_RECORD_BYTES,
    )
}

pub fn get_renderer_action_trace_config(app: &AppHandle) -> Result<Value, String> {
    let manager = app.state::<PlatformManager>();
    let trace_config = manager.lock().trace_config.clone();
    Ok(trace_config)
}

/// Validates, stores and broadcasts a new renderer action trace config to subscribers of
/// `onRendererActionTraceConfigChanged`. Returns the subscriber count.
#[allow(dead_code)]
pub fn publish_renderer_action_trace_config(
    app: &AppHandle,
    config: Value,
) -> Result<usize, String> {
    let validated = settings::validate_renderer_action_trace_config(&config)?;
    let manager = app.state::<PlatformManager>();
    manager.lock().trace_config = validated.clone();
    Ok(emit_platform_event(
        app,
        &manager,
        "onRendererActionTraceConfigChanged",
        validated,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn spool_validation_rejects_invalid_payloads_before_writing() {
        assert!(settings::validate_telemetry_event_payload(&json!({})).is_err());
        assert!(settings::validate_arms_custom_event_payload(&json!({"name": "x"})).is_err());
        assert!(settings::validate_renderer_action_trace_batch(&json!({"version": 2})).is_err());
        assert!(settings::validate_local_ttft_batch(&json!([])).is_err());
        assert!(settings::validate_renderer_heap_sample(&json!("x")).is_err());
    }
}
