//! Task notifications and window unread badge rendering.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use tauri::{AppHandle, Manager};
use tauri_plugin_notification::{ActionPerformed, NotificationExt};

use crate::platform::PlatformManager;

const TASK_NOTIFICATION_DEDUPE_WINDOW: Duration = Duration::from_secs(3);
const TASK_NOTIFICATION_STATUSES: [&str; 5] = [
    "completed",
    "failed",
    "permission_request",
    "elicitation_request",
    "feedback_update",
];
const UNREAD_BADGE_SIZE: u32 = 16;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskNotificationPayload {
    pub task_id: String,
    pub status: String,
    pub request_id: Option<String>,
    pub title: String,
    pub body: String,
}

pub fn parse_task_notification(args: &[Value]) -> Result<TaskNotificationPayload, String> {
    const METHOD: &str = "showTaskNotification";
    let Some(value) = args.first() else {
        return Err(format!("invalid arguments for {METHOD}: missing payload"));
    };
    let Value::Object(map) = value else {
        return Err(format!(
            "invalid arguments for {METHOD}: payload must be an object"
        ));
    };
    let required_string = |key: &str| -> Result<String, String> {
        match map.get(key) {
            Some(Value::String(text)) => Ok(text.clone()),
            Some(_) => Err(format!(
                "invalid arguments for {METHOD}: {key} must be a string"
            )),
            None => Err(format!("invalid arguments for {METHOD}: missing {key}")),
        }
    };
    let task_id = required_string("taskId")?;
    let status = required_string("status")?;
    if !TASK_NOTIFICATION_STATUSES.contains(&status.as_str()) {
        return Err(format!(
            "invalid arguments for {METHOD}: unsupported status: {status}"
        ));
    }
    let title = required_string("title")?;
    let body = required_string("body")?;
    let request_id = match map.get("requestId") {
        None | Some(Value::Null) => None,
        Some(Value::String(value)) => Some(value.clone()),
        Some(_) => {
            return Err(format!(
                "invalid arguments for {METHOD}: requestId must be a string"
            ));
        }
    };
    Ok(TaskNotificationPayload {
        task_id,
        status,
        request_id,
        title,
        body,
    })
}

pub fn dedupe_key(status: &str, task_id: &str, request_id: Option<&str>) -> String {
    let target = if status == "permission_request" || status == "elicitation_request" {
        request_id
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .unwrap_or(task_id)
    } else {
        task_id
    };
    format!("{status}:{target}")
}

/// Returns `true` when the same notification was shown within the dedupe window;
/// expired entries are pruned and the accepted timestamp is recorded.
pub fn should_suppress_task_notification(
    timestamps: &mut HashMap<String, Instant>,
    key: &str,
    now: Instant,
) -> bool {
    timestamps.retain(|_, timestamp| {
        now.saturating_duration_since(*timestamp) <= TASK_NOTIFICATION_DEDUPE_WINDOW
    });
    if timestamps.get(key).is_some_and(|timestamp| {
        now.saturating_duration_since(*timestamp) < TASK_NOTIFICATION_DEDUPE_WINDOW
    }) {
        return true;
    }
    timestamps.insert(key.to_owned(), now);
    false
}

fn any_app_window_focused(app: &AppHandle) -> bool {
    app.webview_windows()
        .values()
        .any(|window| window.is_focused().unwrap_or(false))
}

fn focus_main_window(app: &AppHandle) -> bool {
    let Some(window) = app.get_webview_window("main") else {
        return false;
    };
    let _ = window.unminimize();
    let _ = window.show();
    let _ = window.set_focus();
    true
}

fn handle_notification_action(app: &AppHandle, performed: &ActionPerformed) {
    if performed.action_id() != "tap" {
        return;
    }
    let extra = performed
        .notification()
        .map(|notification| notification.extra().clone())
        .unwrap_or_default();
    if let Some(task_id) = extra.get("taskId").and_then(Value::as_str) {
        if !focus_main_window(app) {
            eprintln!("witcode: notification click ignored: main window is gone");
            return;
        }
        let state = app.state::<PlatformManager>();
        crate::platform::emit_platform_event(
            app,
            &state,
            "onTaskNotificationClick",
            Value::String(task_id.to_owned()),
        );
        return;
    }
    let Some(plugin_id) = extra.get("pluginId").and_then(Value::as_str) else {
        eprintln!("witcode: notification click ignored: missing taskId/pluginId");
        return;
    };
    if !focus_main_window(app) {
        eprintln!("witcode: extension notification click ignored: main window is gone");
        return;
    }
    let mut click = json!({ "pluginId": plugin_id });
    if let Some(view_id) = extra.get("viewId").and_then(Value::as_str) {
        if !view_id.is_empty() {
            if let Value::Object(map) = &mut click {
                map.insert("viewId".to_owned(), Value::String(view_id.to_owned()));
            }
        }
    }
    let state = app.state::<PlatformManager>();
    crate::platform::emit_platform_event(app, &state, "onExtensionNotificationClick", click);
}

/// Shows a native task notification when no app window is focused (matching upstream), with a
/// 3 second dedupe window. Clicking the notification focuses the window and emits
/// `onTaskNotificationClick` with the `taskId`.
pub fn show_task_notification(
    app: &AppHandle,
    payload: TaskNotificationPayload,
) -> Result<Value, String> {
    if any_app_window_focused(app) {
        return Ok(Value::Null);
    }
    let title = payload.title.trim();
    let body = payload.body.trim();
    if title.is_empty() || body.is_empty() {
        return Err(
            "invalid arguments for showTaskNotification: title and body must not be empty"
                .to_owned(),
        );
    }
    let key = dedupe_key(
        &payload.status,
        &payload.task_id,
        payload.request_id.as_deref(),
    );
    {
        let state = app.state::<PlatformManager>();
        let mut inner = state.lock();
        if should_suppress_task_notification(&mut inner.notification_times, &key, Instant::now()) {
            return Ok(Value::Null);
        }
        if !inner.notification_action_registered {
            let click_app = app.clone();
            app.notification()
                .on_action(move |performed| handle_notification_action(&click_app, performed))
                .map_err(|error| {
                    format!("failed to register notification click handler: {error}")
                })?;
            inner.notification_action_registered = true;
        }
    }
    app.notification()
        .builder()
        .title(title)
        .body(body)
        .extra("taskId", payload.task_id)
        .silent()
        .show()
        .map_err(|error| format!("failed to show task notification: {error}"))?;
    Ok(Value::Null)
}

/// Extension system notification payload (`showExtensionNotification`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExtensionNotificationPayload {
    pub plugin_id: String,
    pub title: String,
    pub body: String,
    pub view_id: Option<String>,
}

const EXTENSION_TITLE_MAX_LENGTH: usize = 200;
const EXTENSION_BODY_MAX_LENGTH: usize = 240;

pub fn parse_extension_notification(
    args: &[Value],
) -> Result<ExtensionNotificationPayload, String> {
    const METHOD: &str = "showExtensionNotification";
    let Some(Value::Object(map)) = args.first() else {
        return Err(format!(
            "invalid arguments for {METHOD}: payload must be an object"
        ));
    };
    let required = |key: &str| -> Result<String, String> {
        match map.get(key) {
            Some(Value::String(text)) => Ok(text.clone()),
            Some(_) => Err(format!(
                "invalid arguments for {METHOD}: {key} must be a string"
            )),
            None => Err(format!("invalid arguments for {METHOD}: missing {key}")),
        }
    };
    let plugin_id = required("pluginId")?;
    if plugin_id.trim().is_empty() {
        return Err(format!(
            "invalid arguments for {METHOD}: pluginId must not be empty"
        ));
    }
    let title = required("title")?;
    if title.is_empty() || title.chars().count() > EXTENSION_TITLE_MAX_LENGTH {
        return Err(format!(
            "invalid arguments for {METHOD}: title must be 1..={EXTENSION_TITLE_MAX_LENGTH} characters"
        ));
    }
    let body = required("body")?;
    if body.is_empty() || body.chars().count() > EXTENSION_BODY_MAX_LENGTH {
        return Err(format!(
            "invalid arguments for {METHOD}: body must be 1..={EXTENSION_BODY_MAX_LENGTH} characters"
        ));
    }
    let view_id = match map.get("viewId") {
        None | Some(Value::Null) => None,
        Some(Value::String(view_id)) if !view_id.is_empty() => Some(view_id.clone()),
        Some(_) => {
            return Err(format!(
                "invalid arguments for {METHOD}: viewId must be a non-empty string"
            ));
        }
    };
    Ok(ExtensionNotificationPayload {
        plugin_id,
        title,
        body,
        view_id,
    })
}

fn ensure_notification_action_registered(
    app: &AppHandle,
    manager: &PlatformManager,
) -> Result<(), String> {
    if manager.lock().notification_action_registered {
        return Ok(());
    }
    let click_app = app.clone();
    app.notification()
        .on_action(move |performed| handle_notification_action(&click_app, performed))
        .map_err(|error| format!("failed to register notification click handler: {error}"))?;
    manager.lock().notification_action_registered = true;
    Ok(())
}

/// Shows a silent native notification for an extension. Mirrors upstream: skipped with
/// `reason: "focused"` when any app window is focused; failures to display report
/// `reason: "unsupported"` instead of fabricating success. Clicking the notification focuses the
/// main window and emits `onExtensionNotificationClick` with `{ pluginId, viewId? }`.
pub fn show_extension_notification(
    app: &AppHandle,
    payload: ExtensionNotificationPayload,
) -> Result<Value, String> {
    if any_app_window_focused(app) {
        return Ok(json!({ "shown": false, "reason": "focused" }));
    }
    {
        let state = app.state::<PlatformManager>();
        ensure_notification_action_registered(app, &state)?;
    }
    let mut builder = app
        .notification()
        .builder()
        .title(payload.title.trim())
        .body(payload.body.trim())
        .extra("pluginId", payload.plugin_id.clone());
    if let Some(view_id) = payload.view_id.clone() {
        builder = builder.extra("viewId", view_id);
    }
    match builder.silent().show() {
        Ok(()) => Ok(json!({ "shown": true })),
        Err(error) => {
            // Never log the notification title/body; only the plugin id and outcome.
            eprintln!(
                "witcode: extension notification not shown for plugin {}: {error}",
                payload.plugin_id
            );
            Ok(json!({ "shown": false, "reason": "unsupported" }))
        }
    }
}

/// Renders the 16x16 anti-aliased red taskbar status dot as straight RGBA pixels.
pub fn render_unread_badge_rgba() -> Vec<u8> {
    const SUPERSAMPLE: u32 = 4;
    const RADIUS: f64 = 3.5;
    let size = UNREAD_BADGE_SIZE;
    let center = f64::from(size) / 2.0;
    let samples_per_pixel = f64::from(SUPERSAMPLE * SUPERSAMPLE);
    let mut pixels = vec![0_u8; (size * size * 4) as usize];
    for y in 0..size {
        for x in 0..size {
            let mut covered = 0_u32;
            for sy in 0..SUPERSAMPLE {
                for sx in 0..SUPERSAMPLE {
                    let sample_x = f64::from(x) + (f64::from(sx) + 0.5) / f64::from(SUPERSAMPLE);
                    let sample_y = f64::from(y) + (f64::from(sy) + 0.5) / f64::from(SUPERSAMPLE);
                    let dx = sample_x - center;
                    let dy = sample_y - center;
                    if dx * dx + dy * dy <= RADIUS * RADIUS {
                        covered += 1;
                    }
                }
            }
            if covered == 0 {
                continue;
            }
            let coverage = f64::from(covered) / samples_per_pixel;
            let offset = ((y * size + x) * 4) as usize;
            pixels[offset] = 229;
            pixels[offset + 1] = 57;
            pixels[offset + 2] = 53;
            pixels[offset + 3] = (coverage * 255.0).round() as u8;
        }
    }
    pixels
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn task_notification_payload_parses_and_rejects_bad_shapes() {
        let payload = parse_task_notification(&[json!({
            "taskId": "task-1",
            "status": "permission_request",
            "requestId": "req-9",
            "title": "Action required",
            "body": "Approve tool call"
        })])
        .unwrap();
        assert_eq!(
            payload,
            TaskNotificationPayload {
                task_id: "task-1".to_owned(),
                status: "permission_request".to_owned(),
                request_id: Some("req-9".to_owned()),
                title: "Action required".to_owned(),
                body: "Approve tool call".to_owned(),
            }
        );

        let no_request = parse_task_notification(&[json!({
            "taskId": "task-2",
            "status": "completed",
            "requestId": null,
            "title": "Done",
            "body": "Finished"
        })])
        .unwrap();
        assert_eq!(no_request.request_id, None);

        assert_eq!(
            parse_task_notification(&[]).unwrap_err(),
            "invalid arguments for showTaskNotification: missing payload"
        );
        assert_eq!(
            parse_task_notification(&[json!("bad")]).unwrap_err(),
            "invalid arguments for showTaskNotification: payload must be an object"
        );
        assert_eq!(
            parse_task_notification(&[json!({ "status": "completed", "title": "a", "body": "b" })])
                .unwrap_err(),
            "invalid arguments for showTaskNotification: missing taskId"
        );
        assert_eq!(
            parse_task_notification(&[json!({
                "taskId": "t", "status": "completed", "title": 1, "body": "b"
            })])
            .unwrap_err(),
            "invalid arguments for showTaskNotification: title must be a string"
        );
        assert_eq!(
            parse_task_notification(&[json!({
                "taskId": "t", "status": "nope", "title": "a", "body": "b"
            })])
            .unwrap_err(),
            "invalid arguments for showTaskNotification: unsupported status: nope"
        );
        assert_eq!(
            parse_task_notification(&[json!({
                "taskId": "t", "status": "completed", "requestId": 5, "title": "a", "body": "b"
            })])
            .unwrap_err(),
            "invalid arguments for showTaskNotification: requestId must be a string"
        );
    }

    #[test]
    fn dedupe_keys_follow_status_specific_targets() {
        assert_eq!(dedupe_key("completed", "task-1", None), "completed:task-1");
        assert_eq!(
            dedupe_key("completed", "task-1", Some("req-1")),
            "completed:task-1"
        );
        assert_eq!(
            dedupe_key("permission_request", "task-1", Some(" req-1 ")),
            "permission_request:req-1"
        );
        assert_eq!(
            dedupe_key("elicitation_request", "task-1", Some("  ")),
            "elicitation_request:task-1"
        );
        assert_eq!(
            dedupe_key("permission_request", "task-1", None),
            "permission_request:task-1"
        );
    }

    #[test]
    fn notification_dedupe_suppresses_within_three_seconds() {
        let mut timestamps = HashMap::new();
        let start = Instant::now();
        assert!(!should_suppress_task_notification(
            &mut timestamps,
            "completed:task-1",
            start
        ));
        assert!(should_suppress_task_notification(
            &mut timestamps,
            "completed:task-1",
            start + Duration::from_secs(2)
        ));
        // A different requestId for the same blocked task is not suppressed.
        assert!(!should_suppress_task_notification(
            &mut timestamps,
            "permission_request:req-1",
            start + Duration::from_millis(100)
        ));
        assert!(!should_suppress_task_notification(
            &mut timestamps,
            "permission_request:req-2",
            start + Duration::from_millis(200)
        ));
        // After the window expires the notification is accepted again.
        assert!(!should_suppress_task_notification(
            &mut timestamps,
            "completed:task-1",
            start + Duration::from_secs(4)
        ));
    }

    #[test]
    fn extension_notification_payload_parses_and_enforces_bounds() {
        let payload = parse_extension_notification(&[json!({
            "pluginId": "com.example.plugin",
            "title": "Plugin: build done",
            "body": "The build finished successfully",
            "viewId": "com.example.plugin/logs"
        })])
        .unwrap();
        assert_eq!(
            payload,
            ExtensionNotificationPayload {
                plugin_id: "com.example.plugin".to_owned(),
                title: "Plugin: build done".to_owned(),
                body: "The build finished successfully".to_owned(),
                view_id: Some("com.example.plugin/logs".to_owned()),
            }
        );
        let minimal = parse_extension_notification(&[json!({
            "pluginId": "p", "title": "t", "body": "b", "viewId": null
        })])
        .unwrap();
        assert_eq!(minimal.view_id, None);

        let too_long_title = "x".repeat(EXTENSION_TITLE_MAX_LENGTH + 1);
        let too_long_body = "y".repeat(EXTENSION_BODY_MAX_LENGTH + 1);
        for bad in [
            json!([]),
            json!({"title": "t", "body": "b"}),
            json!({"pluginId": "  ", "title": "t", "body": "b"}),
            json!({"pluginId": "p", "title": "", "body": "b"}),
            json!({"pluginId": "p", "title": too_long_title, "body": "b"}),
            json!({"pluginId": "p", "title": "t", "body": ""}),
            json!({"pluginId": "p", "title": "t", "body": too_long_body}),
            json!({"pluginId": "p", "title": "t", "body": "b", "viewId": 5}),
            json!({"pluginId": "p", "title": "t", "body": "b", "viewId": ""}),
            json!({"pluginId": 1, "title": "t", "body": "b"}),
        ] {
            assert!(
                parse_extension_notification(std::slice::from_ref(&bad)).is_err(),
                "expected invalid payload: {bad}"
            );
        }
        let boundary = parse_extension_notification(&[json!({
            "pluginId": "p",
            "title": "x".repeat(EXTENSION_TITLE_MAX_LENGTH),
            "body": "y".repeat(EXTENSION_BODY_MAX_LENGTH)
        })])
        .unwrap();
        assert_eq!(boundary.title.chars().count(), EXTENSION_TITLE_MAX_LENGTH);
    }

    #[test]
    fn unread_badge_renderer_produces_a_transparent_red_dot() {
        let pixels = render_unread_badge_rgba();
        assert_eq!(
            pixels.len(),
            (UNREAD_BADGE_SIZE * UNREAD_BADGE_SIZE * 4) as usize
        );

        let alpha_at = |x: u32, y: u32| pixels[((y * UNREAD_BADGE_SIZE + x) * 4 + 3) as usize];
        let center = ((8 * UNREAD_BADGE_SIZE + 8) * 4) as usize;
        assert_eq!(alpha_at(0, 0), 0);
        assert_eq!(alpha_at(15, 15), 0);
        assert_eq!(alpha_at(8, 8), 255);
        assert_eq!(&pixels[center..center + 3], &[229, 57, 53]);
        assert!(pixels.chunks(4).any(|px| px[3] > 0 && px[3] < 255));
    }
}
