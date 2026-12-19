//! Standalone resource manager window (CPU / memory / network / storage tabs).
//!
//! `openResourceManager` creates (or re-focuses) this fixed-label Webview window. Network
//! capture starts with the window and stops when it is closed; resource-usage sampling is
//! switched off on teardown as well so a closed window can never keep serving stale samples
//! through `getResourceUsageSnapshot`.
//!
//! The label is also used by `ui/shell` to close itself and by
//! `capabilities/resource-manager.json`.

use serde_json::Value;
use tauri::{AppHandle, Manager, WebviewUrl, WebviewWindow, WebviewWindowBuilder, WindowEvent};

use crate::platform::{network_capture, resource_usage};

pub const RESOURCE_MANAGER_WINDOW_LABEL: &str = "resource-manager";
/// Fixed app route for the standalone resource manager window; the renderer entry
/// (`ui/shell/main.tsx`) branches on the `window=resource-manager` query. Callers can never
/// inject this URL.
pub const RESOURCE_MANAGER_WINDOW_URL_PATH: &str = "index.html?window=resource-manager";
pub const RESOURCE_MANAGER_WINDOW_TITLE: &str = "WitCode 资源管理器";
pub const RESOURCE_MANAGER_WINDOW_WIDTH: f64 = 1100.0;
pub const RESOURCE_MANAGER_WINDOW_HEIGHT: f64 = 720.0;
pub const RESOURCE_MANAGER_WINDOW_MIN_WIDTH: f64 = 760.0;
pub const RESOURCE_MANAGER_WINDOW_MIN_HEIGHT: f64 = 520.0;
const MAX_WINDOW_ERROR_LENGTH: usize = 240;

/// Normalizes an OS/windowing error into a bounded, control-character-free message. Native
/// window errors can contain newlines/control bytes; the renderer only needs a short reason.
pub fn format_resource_manager_window_error(context: &str, raw: &str) -> String {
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

fn log_resource_manager_window_error(context: &str, error: &tauri::Error) {
    eprintln!(
        "witcode: {}",
        format_resource_manager_window_error(context, &error.to_string())
    );
}

fn focus_resource_manager_window(window: &WebviewWindow) -> Result<(), String> {
    // A minimized window must be restored before show/focus can bring it forward.
    let _ = window.unminimize();
    window.show().map_err(|error| {
        format_resource_manager_window_error(
            "failed to show resource manager window",
            &error.to_string(),
        )
    })?;
    if let Err(error) = window.set_focus() {
        // The window is already visible at this point; surface the focus issue but do not turn
        // a real open into an error that would make the caller fall back to a second surface.
        log_resource_manager_window_error("failed to focus resource manager window", &error);
    }
    Ok(())
}

/// Stops the sampling producers owned by the resource manager window.
///
/// Both calls are idempotent; registering teardown on `CloseRequested` and `Destroyed` keeps
/// this cheap while guaranteeing cleanup even if one event is skipped.
fn stop_resource_manager_sampling() {
    network_capture::stop_capture();
    let _ = resource_usage::set_resource_usage_sampling_active(false);
}

/// Registers the window lifecycle teardown on the freshly built window.
fn attach_resource_manager_lifecycle(window: &WebviewWindow) {
    window.on_window_event(|event| {
        if matches!(
            event,
            WindowEvent::CloseRequested { .. } | WindowEvent::Destroyed
        ) {
            stop_resource_manager_sampling();
        }
    });
}

/// Opens (or re-focuses) the standalone resource manager window.
pub fn open_resource_manager_window(app: &AppHandle) -> Result<Value, String> {
    if let Some(window) = app.get_webview_window(RESOURCE_MANAGER_WINDOW_LABEL) {
        focus_resource_manager_window(&window)?;
        // Idempotent while a capture is active; recovers the producer if a close request was
        // prevented after teardown ran.
        network_capture::start_capture();
        return Ok(Value::Null);
    }

    let builder = WebviewWindowBuilder::new(
        app,
        RESOURCE_MANAGER_WINDOW_LABEL,
        WebviewUrl::App(RESOURCE_MANAGER_WINDOW_URL_PATH.into()),
    )
    .title(RESOURCE_MANAGER_WINDOW_TITLE)
    .inner_size(
        RESOURCE_MANAGER_WINDOW_WIDTH,
        RESOURCE_MANAGER_WINDOW_HEIGHT,
    )
    .min_inner_size(
        RESOURCE_MANAGER_WINDOW_MIN_WIDTH,
        RESOURCE_MANAGER_WINDOW_MIN_HEIGHT,
    )
    .resizable(true)
    .center();

    let window = match builder.build() {
        Ok(window) => window,
        Err(error) => {
            // A concurrent caller may have created the fixed-label window between the lookup
            // above and `build`; reuse it instead of reporting a spurious failure.
            if let Some(existing) = app.get_webview_window(RESOURCE_MANAGER_WINDOW_LABEL) {
                focus_resource_manager_window(&existing)?;
                network_capture::start_capture();
                return Ok(Value::Null);
            }
            return Err(format_resource_manager_window_error(
                "failed to open resource manager window",
                &error.to_string(),
            ));
        }
    };
    attach_resource_manager_lifecycle(&window);
    // The network tab's capture lifetime is tied to this window. Without a producer in this
    // port the snapshot stays honest and empty.
    network_capture::start_capture();
    if let Err(error) = window.set_focus() {
        log_resource_manager_window_error("failed to focus resource manager window", &error);
    }
    Ok(Value::Null)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resource_manager_window_route_and_size_are_fixed() {
        assert_eq!(RESOURCE_MANAGER_WINDOW_LABEL, "resource-manager");
        assert_eq!(
            RESOURCE_MANAGER_WINDOW_URL_PATH,
            "index.html?window=resource-manager"
        );
        assert_eq!(RESOURCE_MANAGER_WINDOW_TITLE, "WitCode 资源管理器");
        assert_eq!(RESOURCE_MANAGER_WINDOW_WIDTH, 1100.0);
        assert_eq!(RESOURCE_MANAGER_WINDOW_HEIGHT, 720.0);
        assert_eq!(RESOURCE_MANAGER_WINDOW_MIN_WIDTH, 760.0);
        assert_eq!(RESOURCE_MANAGER_WINDOW_MIN_HEIGHT, 520.0);
        // Both sides are constants, so assert at compile time rather than at runtime.
        const {
            assert!(RESOURCE_MANAGER_WINDOW_MIN_WIDTH <= RESOURCE_MANAGER_WINDOW_WIDTH);
            assert!(RESOURCE_MANAGER_WINDOW_MIN_HEIGHT <= RESOURCE_MANAGER_WINDOW_HEIGHT);
        };
    }

    #[test]
    fn resource_manager_window_errors_are_bounded_and_strip_control_characters() {
        let error = format_resource_manager_window_error(
            "failed to open resource manager window",
            "denied\n\r\t\u{0}by OS: failed to create webview",
        );
        assert_eq!(
            error,
            "failed to open resource manager window: denied by OS: failed to create webview"
        );

        let blank = format_resource_manager_window_error("failed to open", " \n\t ");
        assert_eq!(blank, "failed to open: unknown windowing error");

        let long = "x".repeat(MAX_WINDOW_ERROR_LENGTH * 4);
        let truncated = format_resource_manager_window_error("failed to show", &long);
        assert_eq!(
            truncated,
            format!("failed to show: {}", "x".repeat(MAX_WINDOW_ERROR_LENGTH))
        );
        assert!(truncated.chars().all(|ch| !ch.is_control()));
    }
}
