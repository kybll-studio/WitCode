//! Main-window integration: chrome state, fullscreen/maximize events, zoom level, desktop
//! commands, title bar theme and unread badge.

use std::time::Duration;

use serde_json::{json, Map, Value};
use tauri::{AppHandle, LogicalSize, Manager, Theme, WebviewWindow, WindowEvent};

use crate::platform::action::{DesktopCommand, TitleBarTheme};
use crate::platform::dialogs::show_about_dialog;
use crate::platform::notify::render_unread_badge_rgba;
use crate::platform::open::{open_community, open_external, open_feedback};
use crate::platform::system::desktop_window_chrome_state;
use crate::platform::{
    deeplink, emit_platform_event, export, remote_env, resource_manager, settings, system, update,
    PlatformManager,
};

pub const DEFAULT_WITCODE_ENDPOINT_ORIGIN: &str = "https://zcode.z.ai";
pub const TEST_WITCODE_ENDPOINT_ORIGIN: &str = "https://zcode.z.ai";

pub const MIN_DESKTOP_ZOOM_LEVEL: i32 = -3;
pub const MAX_DESKTOP_ZOOM_LEVEL: i32 = 5;
const DESKTOP_ZOOM_FACTOR_STEP: f64 = 1.1;
pub const DEFAULT_DESKTOP_WINDOW_WIDTH: f64 = 1200.0;
pub const DEFAULT_DESKTOP_WINDOW_HEIGHT: f64 = 800.0;
#[cfg(any(target_os = "linux", test))]
pub const WINDOW_TRANSFORM_SETTLE_MS: u64 = 400;
const WINDOW_STATE_SYNC_DELAY_MS: u64 = 60;
const MAIN_WINDOW_LABEL: &str = "main";
const UNREAD_BADGE_SIZE: u32 = 16;

pub fn clamp_desktop_zoom_level(level: i32) -> i32 {
    level.clamp(MIN_DESKTOP_ZOOM_LEVEL, MAX_DESKTOP_ZOOM_LEVEL)
}

pub fn resolve_desktop_zoom_factor_for_level(level: i32) -> f64 {
    DESKTOP_ZOOM_FACTOR_STEP.powi(clamp_desktop_zoom_level(level))
}

pub fn next_desktop_zoom_level(current: i32, delta: i32) -> i32 {
    clamp_desktop_zoom_level(current.saturating_add(delta))
}

/// Maps the renderer's title bar theme to Tauri's window theme (`None` follows the OS).
pub fn resolve_window_theme(theme: TitleBarTheme) -> Option<Theme> {
    match theme {
        TitleBarTheme::Light => Some(Theme::Light),
        TitleBarTheme::Dark => Some(Theme::Dark),
        TitleBarTheme::System => None,
    }
}

fn main_window(app: &AppHandle) -> Result<WebviewWindow, String> {
    app.get_webview_window(MAIN_WINDOW_LABEL)
        .ok_or_else(|| "main window not found".to_owned())
}

/// Returns the current desktop-window chrome state and refreshes the cached baseline.
pub fn get_desktop_window_chrome_state(app: &AppHandle) -> Result<Value, String> {
    let manager = app.state::<PlatformManager>();
    let transforming = manager.lock().window.is_transforming;
    let window = main_window(app)?;
    let is_maximized = window
        .is_maximized()
        .map_err(|error| format!("failed to read window maximized state: {error}"))?;
    let state = desktop_window_chrome_state(is_maximized, transforming);
    {
        let mut inner = manager.lock();
        inner.window.last_chrome_state = Some(state.clone());
        inner.window.has_chrome_baseline = true;
    }
    serde_json::to_value(state)
        .map_err(|error| format!("failed to serialize chrome state: {error}"))
}

pub fn get_desktop_zoom_level(app: &AppHandle) -> Value {
    let zoom_level = app.state::<PlatformManager>().lock().window.zoom_level();
    json!({ "zoomLevel": zoom_level })
}

/// Reports close-to-tray support from the live shell state: only a Windows build with a tray
/// icon that was actually created (and is still kept alive) supports it. Linux keeps the honest
/// unavailable report.
pub fn get_close_to_tray_capability(app: &AppHandle) -> Value {
    let tray_available = app.state::<PlatformManager>().lock().tray_available();
    close_to_tray_capability_for(cfg!(target_os = "windows"), tray_available)
}

/// Pure capability shape used by [`get_close_to_tray_capability`] and tests.
pub fn close_to_tray_capability_for(platform_is_windows: bool, tray_available: bool) -> Value {
    json!({
        "supported": platform_is_windows && tray_available,
        "gnomeLikeWithoutTray": false,
    })
}

/// Whether a main-window `CloseRequested` must be converted into "hide to tray".
///
/// Requires a Windows build, a live tray icon (otherwise the user could not get the window
/// back) and the setting enabled. A missing setting defaults to the upstream Windows default
/// (`true`); non-Windows platforms never intercept close.
pub fn should_hide_to_tray_on_close(
    platform_is_windows: bool,
    tray_available: bool,
    close_to_tray_setting: Option<bool>,
) -> bool {
    platform_is_windows && tray_available && close_to_tray_setting.unwrap_or(platform_is_windows)
}

/// Reads `closeToTrayOnWindows` from the persisted desktop bridge state. Missing or non-boolean
/// values yield `None` so callers apply the Windows default.
pub fn persisted_close_to_tray_on_windows(state: &Map<String, Value>) -> Option<bool> {
    state.get("closeToTrayOnWindows").and_then(Value::as_bool)
}

fn close_to_tray_setting(app: &AppHandle) -> Option<bool> {
    system::resolve_config_dir(app).and_then(|config_dir| {
        persisted_close_to_tray_on_windows(&settings::read_bridge_state(&config_dir))
    })
}

/// Shows, unminimizes and focuses the main window. Used by the tray icon (left click / menu).
pub fn show_main_window<R: tauri::Runtime>(app: &AppHandle<R>) {
    let Some(window) = app.get_webview_window(MAIN_WINDOW_LABEL) else {
        return;
    };
    let _ = window.unminimize();
    if let Err(error) = window.show() {
        eprintln!("witcode: failed to show main window from tray: {error}");
        return;
    }
    if let Err(error) = window.set_focus() {
        eprintln!("witcode: failed to focus main window from tray: {error}");
    }
}

/// Removes the live tray icon on the exit path.
///
/// `App::run` finishes with `std::process::exit`, so managed state is never dropped and the
/// tray icon's `Drop` (`NIM_DELETE`) would not run, leaving a ghost icon in the notification
/// area. Taking the handle out of managed state and hiding it first makes the removal explicit
/// while the process still lives. This runs only during exit cleanup; the normal
/// close-to-tray path keeps the icon alive.
pub fn cleanup_tray_icon_on_exit(app: &AppHandle) {
    #[cfg(target_os = "windows")]
    {
        let icon = {
            let manager = app.state::<PlatformManager>();
            let mut inner = manager.lock();
            inner.tray_registered = false;
            inner.tray_icon.take()
        };
        let Some(icon) = icon else {
            return;
        };
        if let Err(error) = icon.set_visible(false) {
            eprintln!("witcode: failed to hide tray icon during exit: {error}");
        }
        drop(icon);
        eprintln!("witcode: system tray icon removed for exit");
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = app;
    }
}

pub fn set_title_bar_theme(app: &AppHandle, theme: TitleBarTheme) -> Result<Value, String> {
    let window = main_window(app)?;
    window
        .set_theme(resolve_window_theme(theme))
        .map_err(|error| format!("failed to set title bar theme: {error}"))?;
    Ok(Value::Null)
}

fn apply_zoom_level(app: &AppHandle, level: i32) -> Result<(), String> {
    let window = main_window(app)?;
    let clamped = clamp_desktop_zoom_level(level);
    let factor = resolve_desktop_zoom_factor_for_level(clamped);
    window
        .set_zoom(factor)
        .map_err(|error| format!("failed to set window zoom: {error}"))?;
    let manager = app.state::<PlatformManager>();
    manager.lock().window.zoom_level = clamped;
    if let Some(config_dir) = system::resolve_config_dir(app) {
        if settings::persist_desktop_zoom_level_in_dir(&config_dir, clamped).is_err() {
            eprintln!("witcode: failed to persist desktop zoom level");
        }
    }
    emit_platform_event(
        app,
        &manager,
        "onDesktopZoomLevelChanged",
        json!({ "zoomLevel": clamped }),
    );
    Ok(())
}

fn apply_zoom_delta(app: &AppHandle, delta: i32) -> Result<(), String> {
    let current = app.state::<PlatformManager>().lock().window.zoom_level();
    let next = next_desktop_zoom_level(current, delta);
    apply_zoom_level(app, next)
}

#[cfg(target_os = "windows")]
fn apply_unread_badge(window: &WebviewWindow, count: i64) -> tauri::Result<()> {
    use tauri::image::Image;
    if count > 0 {
        let image = Image::new_owned(
            render_unread_badge_rgba(),
            UNREAD_BADGE_SIZE,
            UNREAD_BADGE_SIZE,
        );
        window.set_overlay_icon(Some(image))
    } else {
        window.set_overlay_icon(None)
    }
}

#[cfg(not(target_os = "windows"))]
fn apply_unread_badge(window: &WebviewWindow, count: i64) -> tauri::Result<()> {
    if count > 0 {
        window.set_badge_count(Some(count))
    } else {
        window.set_badge_count(None)
    }
}

pub fn sync_window_unread_count(app: &AppHandle, count: i64) -> Result<Value, String> {
    let window = main_window(app)?;
    apply_unread_badge(&window, count)
        .map_err(|error| format!("failed to update unread badge: {error}"))?;
    Ok(Value::Null)
}

/// Queries the live maximize/fullscreen state and emits change events when it differs from the
/// last known baseline. The first call only records the baseline (initial state is pulled by the
/// renderer via `getDesktopWindowChromeState`).
pub fn sync_window_state(app: &AppHandle) {
    let Some(window) = app.get_webview_window(MAIN_WINDOW_LABEL) else {
        return;
    };
    let Ok(is_maximized) = window.is_maximized() else {
        return;
    };
    let Ok(is_fullscreen) = window.is_fullscreen() else {
        return;
    };
    let manager = app.state::<PlatformManager>();
    let transition = {
        let mut inner = manager.lock();
        let transforming = inner.window.is_transforming;
        let new_chrome = desktop_window_chrome_state(is_maximized, transforming);
        if !inner.window.has_chrome_baseline {
            inner.window.last_chrome_state = Some(new_chrome);
            inner.window.last_fullscreen = is_fullscreen;
            inner.window.has_chrome_baseline = true;
            None
        } else {
            let chrome_changed = inner.window.last_chrome_state.as_ref() != Some(&new_chrome);
            let fullscreen_changed = inner.window.last_fullscreen != is_fullscreen;
            if chrome_changed {
                inner.window.last_chrome_state = Some(new_chrome.clone());
            }
            if fullscreen_changed {
                inner.window.last_fullscreen = is_fullscreen;
            }
            (chrome_changed || fullscreen_changed).then_some((
                chrome_changed,
                new_chrome,
                fullscreen_changed,
            ))
        }
    };
    if let Some((chrome_changed, new_chrome, fullscreen_changed)) = transition {
        if chrome_changed {
            if let Ok(payload) = serde_json::to_value(&new_chrome) {
                emit_platform_event(app, &manager, "onDesktopWindowChromeStateChanged", payload);
            }
        }
        if fullscreen_changed {
            emit_platform_event(
                app,
                &manager,
                "onWindowFullscreenChanged",
                Value::Bool(is_fullscreen),
            );
        }
    }
}

#[cfg(target_os = "windows")]
mod keep_awake {
    use std::sync::{Arc, Condvar, Mutex, OnceLock};

    const ES_CONTINUOUS: u32 = 0x8000_0000;
    const ES_SYSTEM_REQUIRED: u32 = 0x0000_0001;

    #[link(name = "kernel32")]
    extern "system" {
        #[link_name = "SetThreadExecutionState"]
        fn set_thread_execution_state(es_flags: u32) -> u32;
    }

    struct Worker {
        enabled: Mutex<bool>,
        idle: Condvar,
    }

    static WORKER: OnceLock<Arc<Worker>> = OnceLock::new();

    fn worker() -> &'static Arc<Worker> {
        WORKER.get_or_init(|| {
            let worker = Arc::new(Worker {
                enabled: Mutex::new(false),
                idle: Condvar::new(),
            });
            let thread_worker = Arc::clone(&worker);
            if let Err(error) = std::thread::Builder::new()
                .name("witcode-keep-awake".to_owned())
                .spawn(move || keep_awake_loop(thread_worker))
            {
                eprintln!("witcode: failed to spawn keep-awake worker: {error}");
            }
            worker
        })
    }

    fn keep_awake_loop(worker: Arc<Worker>) {
        let mut active = false;
        loop {
            let mut enabled = worker
                .enabled
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            while !*enabled {
                enabled = worker
                    .idle
                    .wait(enabled)
                    .unwrap_or_else(|poison| poison.into_inner());
            }
            if !active {
                // SAFETY: SetThreadExecutionState accepts a plain bitmask and no pointers.
                // The call is made on this long-lived worker thread so the state persists
                // until we clear it (execution state is per-thread on Windows).
                unsafe {
                    set_thread_execution_state(ES_CONTINUOUS | ES_SYSTEM_REQUIRED);
                }
                active = true;
            }
            while *enabled {
                enabled = worker
                    .idle
                    .wait(enabled)
                    .unwrap_or_else(|poison| poison.into_inner());
            }
            if active {
                // SAFETY: Clearing ES_SYSTEM_REQUIRED with ES_CONTINUOUS restores the
                // default idle behavior for this worker thread.
                unsafe {
                    set_thread_execution_state(ES_CONTINUOUS);
                }
                active = false;
            }
        }
    }

    pub fn set_enabled(enabled: bool) {
        let worker = worker();
        let mut current = worker
            .enabled
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        if *current != enabled {
            *current = enabled;
            worker.idle.notify_all();
        }
    }
}

/// Applies `keepAwakeWhileRunning` to the OS while the desktop app runs.
///
/// On Windows this keeps the system from sleeping on idle via
/// `SetThreadExecutionState(ES_CONTINUOUS | ES_SYSTEM_REQUIRED)`. Other desktop
/// platforms are not supported by this build (the settings UI says so explicitly).
pub fn set_keep_awake_while_running(enabled: bool) {
    #[cfg(target_os = "windows")]
    keep_awake::set_enabled(enabled);
    #[cfg(not(target_os = "windows"))]
    {
        let _ = enabled;
    }
}

/// Whether this shell implements `keepAwakeWhileRunning` on the current OS.
pub fn keep_awake_while_running_supported() -> bool {
    cfg!(target_os = "windows")
}

/// Reads the persisted `keepAwakeWhileRunning` flag from a raw settings object.
pub fn persisted_keep_awake_while_running(setting: &serde_json::Map<String, Value>) -> bool {
    setting
        .get("keepAwakeWhileRunning")
        .and_then(Value::as_bool)
        .unwrap_or(false)
}

/// Logs a shell WebView2 setup failure and records it for the caller's aggregate error.
#[cfg(target_os = "windows")]
fn record_webview_failure(failures: &std::sync::Mutex<Vec<String>>, message: String) {
    eprintln!("witcode: {message}");
    failures
        .lock()
        .unwrap_or_else(|poison| poison.into_inner())
        .push(message);
}

/// What the shell does with a WebView2 `ContextMenuRequested` event.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ContextMenuDisposition {
    /// Editable field / text selection: show the WebView2 default menu with browser-level entries
    /// removed, so standard editing actions (cut/copy/paste/select all/undo/redo) keep working.
    KeepEditingMenu,
    /// Page background, links, media, etc.: suppress the WebView2 default menu entirely.
    Suppress,
}

/// Target facts read from `ICoreWebView2ContextMenuTarget`, reduced to plain booleans so the
/// decision can be unit-tested without a WebView2 runtime.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ContextMenuTargetSummary {
    pub is_editable: bool,
    pub has_selection: bool,
    pub is_selected_text_kind: bool,
}

/// Decides whether a WebView2 context menu request may show the default menu.
///
/// Only editing contexts keep it: an editable component (`IsEditable`), a request on a selection
/// (`HasSelection`), or a target reported as `COREWEBVIEW2_CONTEXT_MENU_TARGET_KIND_SELECTED_TEXT`.
/// Everything else (page background, links, images, audio/video) is suppressed so browser page
/// items never appear in the desktop shell. `IsEditable` and `HasSelection` are independent: an
/// empty text field still needs the paste/select-all menu, and selected read-only text still
/// needs copy.
pub fn context_menu_disposition(target: ContextMenuTargetSummary) -> ContextMenuDisposition {
    if target.is_editable || target.has_selection || target.is_selected_text_kind {
        ContextMenuDisposition::KeepEditingMenu
    } else {
        ContextMenuDisposition::Suppress
    }
}

/// Platform-independent view of one item in WebView2's default context menu.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContextMenuItemDescriptor {
    /// Unlocalized lowerCamelCase name (`ICoreWebView2ContextMenuItem::Name`, e.g. `"saveAs"`).
    /// WebView2 documents this as the English label in lower camel case, so matching it is
    /// independent of the UI language. `None` for separators.
    pub name: Option<String>,
    pub is_separator: bool,
}

fn normalize_context_menu_item_name(name: &str) -> String {
    name.chars()
        .filter(|character| character.is_ascii_alphanumeric())
        .map(|character| character.to_ascii_lowercase())
        .collect()
}

/// Whether a WebView2 default context menu item is browser-level chrome the desktop shell must
/// not show (Back / Refresh / Save as / Print / More tools / Share, link/image/media actions,
/// search/translate/Copilot/web-capture helpers, ...).
///
/// Matching uses `ICoreWebView2ContextMenuItem::Name` (documented as the unlocalized English
/// lower-camel-case label, e.g. `"saveAs"`, `"copyImage"`, `"openLinkInNewWindow"`), not the
/// localized `Label`, so it works across UI languages. Prefixes cover dynamic labels such as
/// "Search the web for …" or "Translate to …".
pub fn is_browser_context_menu_item_name(name: &str) -> bool {
    let normalized = normalize_context_menu_item_name(name);
    if normalized.is_empty() {
        return false;
    }
    const EXACT: &[&str] = &[
        "back",
        "forward",
        "reload",
        "refresh",
        "stop",
        "saveas",
        "savepageas",
        "print",
        "moretools",
        "share",
        "viewpagesource",
        "viewsource",
        "inspect",
        "inspectelement",
        "devtools",
        "translate",
        "readaloud",
        "webcapture",
        "webselect",
        "sendtodevice",
        "cast",
        "castmedia",
        "immersivereader",
        "openinimmersivereader",
        "addtocollections",
        "screenshot",
        "capturescreenshot",
        "copytextfragment",
        "download",
        "openwith",
        "visualsearch",
    ];
    const PREFIXES: &[&str] = &[
        "openlink",
        "copylink",
        "savelink",
        "downloadlink",
        "openin",
        "savepage",
        "printpreview",
        "saveimage",
        "copyimage",
        "openimage",
        "savevideo",
        "copyvideo",
        "openvideo",
        "saveaudio",
        "copyaudio",
        "openaudio",
        "searchtheweb",
        "searchwith",
        "searchimagewith",
        "createqrcode",
        "scanwith",
        "translate",
        "readaloud",
    ];
    EXACT.contains(&normalized.as_str())
        || PREFIXES.iter().any(|prefix| normalized.starts_with(prefix))
        || normalized.contains("copilot")
}

/// Returns the indices, in the original slice, of default context menu items the shell should
/// remove: browser-level entries plus any separators left leading, trailing, duplicated or
/// dangling after those removals. If no browser-level item is present the menu is left exactly
/// as WebView2 built it (empty result).
pub fn browser_menu_item_indices_to_remove(items: &[ContextMenuItemDescriptor]) -> Vec<usize> {
    let mut keep: Vec<bool> = items
        .iter()
        .map(|item| {
            item.is_separator
                || !item
                    .name
                    .as_deref()
                    .is_some_and(is_browser_context_menu_item_name)
        })
        .collect();
    if keep.iter().all(|kept| *kept) {
        return Vec::new();
    }

    // A separator may survive only between two kept non-separator items and at most once.
    let mut seen_kept_item = false;
    let mut pending_separator: Option<usize> = None;
    for (index, item) in items.iter().enumerate() {
        if !keep[index] {
            continue;
        }
        if item.is_separator {
            if !seen_kept_item || pending_separator.is_some() {
                keep[index] = false;
            } else {
                pending_separator = Some(index);
            }
            continue;
        }
        pending_separator = None;
        seen_kept_item = true;
    }
    if let Some(trailing) = pending_separator {
        keep[trailing] = false;
    }
    keep.iter()
        .enumerate()
        .filter_map(|(index, kept)| (!kept).then_some(index))
        .collect()
}

/// COM glue for the shell's WebView2 default context menu policy. Kept in a Windows-only module
/// so the decision and item-filtering logic above stays platform-independent and unit-testable.
#[cfg(target_os = "windows")]
mod webview2_context_menu {
    use super::{
        browser_menu_item_indices_to_remove, context_menu_disposition, record_webview_failure,
        ContextMenuDisposition, ContextMenuItemDescriptor, ContextMenuTargetSummary,
    };
    use std::sync::{Arc, Mutex};
    use webview2_com::ContextMenuRequestedEventHandler;
    use webview2_com::Microsoft::Web::WebView2::Win32::{
        ICoreWebView2, ICoreWebView2ContextMenuItem, ICoreWebView2ContextMenuRequestedEventArgs,
        ICoreWebView2_11, COREWEBVIEW2_CONTEXT_MENU_ITEM_KIND,
        COREWEBVIEW2_CONTEXT_MENU_ITEM_KIND_SEPARATOR, COREWEBVIEW2_CONTEXT_MENU_TARGET_KIND,
        COREWEBVIEW2_CONTEXT_MENU_TARGET_KIND_SELECTED_TEXT,
    };
    use windows::Win32::System::Com::CoTaskMemFree;
    use windows_core::{Interface as _, BOOL, PWSTR};

    /// Subscribes to `ContextMenuRequested` and installs the editing-only menu policy.
    ///
    /// Requires `ICoreWebView2_11` (WebView2 runtime >= 1.0.1185.39). The caller is expected to
    /// fall back to disabling default context menus when this returns an error.
    pub(super) fn install(
        core: &ICoreWebView2,
        failures: Arc<Mutex<Vec<String>>>,
    ) -> Result<(), String> {
        let handler = ContextMenuRequestedEventHandler::create(Box::new(move |_sender, args| {
            let Some(args) = args else {
                return Ok(());
            };
            if let Err(error) = apply_policy(&args) {
                // Fail closed: if the policy cannot be applied, suppress the menu rather than
                // expose browser chrome (or mix unknown items) in the desktop shell.
                let mut message = format!("failed to apply WebView2 context menu policy: {error}");
                if let Err(suppress_error) = suppress_default_menu(&args) {
                    message.push_str(&format!("; {suppress_error}"));
                }
                record_webview_failure(&failures, message);
            }
            Ok(())
        }));
        let core11 = core.cast::<ICoreWebView2_11>().map_err(|error| {
            format!("WebView2 ICoreWebView2_11 unavailable; skipping context menu policy: {error}")
        })?;
        let mut token = 0i64;
        unsafe { core11.add_ContextMenuRequested(&handler, &mut token) }.map_err(|error| {
            format!("failed to subscribe to WebView2 ContextMenuRequested: {error}")
        })
    }

    fn apply_policy(args: &ICoreWebView2ContextMenuRequestedEventArgs) -> Result<(), String> {
        let target = target_summary(args)?;
        match context_menu_disposition(target) {
            ContextMenuDisposition::Suppress => suppress_default_menu(args),
            ContextMenuDisposition::KeepEditingMenu => filter_default_menu_items(args),
        }
    }

    fn target_summary(
        args: &ICoreWebView2ContextMenuRequestedEventArgs,
    ) -> Result<ContextMenuTargetSummary, String> {
        let target = unsafe { args.ContextMenuTarget() }
            .map_err(|error| format!("failed to read context menu target: {error}"))?;
        let mut is_editable = BOOL::default();
        let mut has_selection = BOOL::default();
        let mut kind = COREWEBVIEW2_CONTEXT_MENU_TARGET_KIND::default();
        unsafe {
            target
                .IsEditable(&mut is_editable)
                .map_err(|error| format!("failed to read context menu IsEditable: {error}"))?;
            target
                .HasSelection(&mut has_selection)
                .map_err(|error| format!("failed to read context menu HasSelection: {error}"))?;
            target
                .Kind(&mut kind)
                .map_err(|error| format!("failed to read context menu target kind: {error}"))?;
        }
        Ok(ContextMenuTargetSummary {
            is_editable: is_editable.as_bool(),
            has_selection: has_selection.as_bool(),
            is_selected_text_kind: kind == COREWEBVIEW2_CONTEXT_MENU_TARGET_KIND_SELECTED_TEXT,
        })
    }

    fn suppress_default_menu(
        args: &ICoreWebView2ContextMenuRequestedEventArgs,
    ) -> Result<(), String> {
        unsafe { args.SetHandled(true) }
            .map_err(|error| format!("failed to suppress default context menu: {error}"))
    }

    fn filter_default_menu_items(
        args: &ICoreWebView2ContextMenuRequestedEventArgs,
    ) -> Result<(), String> {
        let items = unsafe { args.MenuItems() }
            .map_err(|error| format!("failed to read default context menu items: {error}"))?;
        let mut count = 0u32;
        unsafe { items.Count(&mut count) }
            .map_err(|error| format!("failed to count default context menu items: {error}"))?;
        let mut descriptors = Vec::with_capacity(count as usize);
        for index in 0..count {
            let item = unsafe { items.GetValueAtIndex(index) }.map_err(|error| {
                format!("failed to read default context menu item {index}: {error}")
            })?;
            let mut kind = COREWEBVIEW2_CONTEXT_MENU_ITEM_KIND::default();
            unsafe { item.Kind(&mut kind) }.map_err(|error| {
                format!("failed to read kind of default context menu item {index}: {error}")
            })?;
            let is_separator = kind == COREWEBVIEW2_CONTEXT_MENU_ITEM_KIND_SEPARATOR;
            let name = if is_separator {
                None
            } else {
                Some(read_item_name(&item)?)
            };
            descriptors.push(ContextMenuItemDescriptor { name, is_separator });
        }

        let removals = browser_menu_item_indices_to_remove(&descriptors);
        // Remove in reverse order so the remaining indexes stay valid.
        for index in removals.iter().rev() {
            unsafe { items.RemoveValueAtIndex(*index as u32) }.map_err(|error| {
                format!("failed to remove default context menu item {index}: {error}")
            })?;
        }
        if count > 0 && removals.len() == count as usize {
            // Everything in the menu was browser chrome; do not present an empty popup.
            suppress_default_menu(args)?;
        }
        Ok(())
    }

    fn read_item_name(item: &ICoreWebView2ContextMenuItem) -> Result<String, String> {
        let mut raw = PWSTR::null();
        let result = unsafe { item.Name(&mut raw) };
        let text = if raw.is_null() {
            String::new()
        } else {
            let value = unsafe { raw.to_string() }.unwrap_or_default();
            unsafe { CoTaskMemFree(Some(raw.0 as _)) };
            value
        };
        result
            .map(|()| text)
            .map_err(|error| format!("failed to read context menu item name: {error}"))
    }
}

/// Applies the shell's WebView2 hardening settings to the main window.
///
/// The desktop shell behaves like a native app, not a browser. Default WebView2 context menus
/// stay enabled so editable fields and text selections keep the standard editing menu
/// (cut/copy/paste/select all/undo/redo: a `ContextMenuRequested` handler suppresses the menu on
/// page background, links and media, and removes browser-level items such as Back / Refresh /
/// Save as / Print / More tools / Share from editing menus). Browser accelerator keys, script
/// dialogs, the status bar, the built-in zoom control, host objects and the password/address
/// autofill services are disabled; DevTools stay available in debug builds only. The shell's own
/// zoom commands are unaffected: they drive `SetZoomFactor` via `set_zoom`, which is independent
/// of `IsZoomControlEnabled`.
///
/// Every setting is applied independently on the same `ICoreWebView2Settings` instance, so one
/// failing call never prevents the rest. Failures are logged to stderr and returned together.
/// `ICoreWebView2Settings3` / `ICoreWebView2Settings4` only exist on newer WebView2 runtimes: if
/// the cast fails, the settings on those interfaces are skipped and logged while the basic
/// settings above still apply. If `ContextMenuRequested` (`ICoreWebView2_11`) cannot be
/// subscribed, default context menus are turned back off so the browser menu never leaks. The
/// call runs once during setup; it never panics and never blocks or fails startup.
#[cfg(target_os = "windows")]
pub fn apply_shell_webview_settings(app: &AppHandle) -> Result<(), String> {
    use webview2_com::Microsoft::Web::WebView2::Win32::{
        ICoreWebView2Settings3, ICoreWebView2Settings4,
    };
    use windows_core::Interface as _;

    let window = main_window(app)?;
    // `with_webview` runs the closure on the webview thread; carry every inner failure back so
    // they can be returned as well as logged.
    let failures = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let failures_inner = std::sync::Arc::clone(&failures);
    window
        .with_webview(move |platform_webview| {
            let record = |message: String| record_webview_failure(&failures_inner, message);
            let controller = platform_webview.controller();
            let core = match unsafe { controller.CoreWebView2() } {
                Ok(core) => core,
                Err(error) => {
                    record(format!(
                        "failed to read the WebView2 core for shell settings: {error}"
                    ));
                    return;
                }
            };
            let settings = match unsafe { core.Settings() } {
                Ok(settings) => settings,
                Err(error) => {
                    record(format!(
                        "failed to read WebView2 settings for shell settings: {error}"
                    ));
                    return;
                }
            };

            // Each call still runs when an earlier one fails; the macro only records the error.
            macro_rules! apply {
                ($name:literal, $call:expr) => {
                    if let Err(error) = $call {
                        record(format!("failed to set WebView2 {}: {error}", $name));
                    }
                };
            }

            // Keep WebView2's default context menu source enabled; `install` below filters it to
            // editing/selection contexts only. Without that filter the browser menu would leak.
            apply!(
                "AreDefaultContextMenusEnabled",
                unsafe { settings.SetAreDefaultContextMenusEnabled(true) }
            );
            apply!(
                "AreDevToolsEnabled",
                unsafe { settings.SetAreDevToolsEnabled(cfg!(debug_assertions)) }
            );
            apply!(
                "AreDefaultScriptDialogsEnabled",
                unsafe { settings.SetAreDefaultScriptDialogsEnabled(false) }
            );
            apply!(
                "IsStatusBarEnabled",
                unsafe { settings.SetIsStatusBarEnabled(false) }
            );
            apply!(
                "IsZoomControlEnabled",
                unsafe { settings.SetIsZoomControlEnabled(false) }
            );
            apply!(
                "AreHostObjectsAllowed",
                unsafe { settings.SetAreHostObjectsAllowed(false) }
            );

            match settings.cast::<ICoreWebView2Settings3>() {
                Ok(settings3) => apply!(
                    "AreBrowserAcceleratorKeysEnabled",
                    unsafe { settings3.SetAreBrowserAcceleratorKeysEnabled(false) }
                ),
                Err(error) => record(format!(
                    "WebView2 ICoreWebView2Settings3 unavailable; skipping browser accelerator keys: {error}"
                )),
            }
            match settings.cast::<ICoreWebView2Settings4>() {
                Ok(settings4) => {
                    apply!(
                        "IsPasswordAutosaveEnabled",
                        unsafe { settings4.SetIsPasswordAutosaveEnabled(false) }
                    );
                    apply!(
                        "IsGeneralAutofillEnabled",
                        unsafe { settings4.SetIsGeneralAutofillEnabled(false) }
                    );
                }
                Err(error) => record(format!(
                    "WebView2 ICoreWebView2Settings4 unavailable; skipping password/autofill: {error}"
                )),
            }

            if let Err(error) =
                webview2_context_menu::install(&core, std::sync::Arc::clone(&failures_inner))
            {
                record(format!(
                    "{error}; disabling default WebView2 context menus instead"
                ));
                apply!(
                    "AreDefaultContextMenusEnabled (fallback)",
                    unsafe { settings.SetAreDefaultContextMenusEnabled(false) }
                );
            }
        })
        .map_err(|error| format!("failed to access the main webview: {error}"))?;
    let failures = failures.lock().unwrap_or_else(|poison| poison.into_inner());
    if failures.is_empty() {
        Ok(())
    } else {
        Err(failures.join("; "))
    }
}

/// Non-Windows stub: other platforms use their engine's native menu handling and this shell
/// does not configure a WebView2 controller there.
#[cfg(not(target_os = "windows"))]
pub fn apply_shell_webview_settings(app: &AppHandle) -> Result<(), String> {
    let _ = app;
    Ok(())
}

pub fn initialize_window_state(app: &AppHandle) {
    sync_window_state(app);
    // Restore the persisted zoom level before the renderer queries it.
    if let Some(config_dir) = system::resolve_config_dir(app) {
        if let Some(level) = settings::load_desktop_zoom_level_in_dir(&config_dir) {
            let clamped = clamp_desktop_zoom_level(level);
            app.state::<PlatformManager>().lock().window.zoom_level = clamped;
            if let Ok(window) = main_window(app) {
                let _ = window.set_zoom(resolve_desktop_zoom_factor_for_level(clamped));
            }
        }
        // Apply the persisted keep-awake preference as soon as the shell starts.
        let persisted = settings::read_setting_object_lenient(&config_dir);
        set_keep_awake_while_running(persisted_keep_awake_while_running(&persisted));
    }
}

fn schedule_window_state_sync(app: &AppHandle) {
    let app = app.clone();
    let _ = std::thread::Builder::new()
        .name("witcode-window-state-sync".to_owned())
        .spawn(move || {
            std::thread::sleep(Duration::from_millis(WINDOW_STATE_SYNC_DELAY_MS));
            sync_window_state(&app);
        });
}

#[cfg(target_os = "linux")]
fn bump_linux_window_transform(app: &AppHandle) {
    let manager = app.state::<PlatformManager>();
    let start_generation = {
        let mut inner = manager.lock();
        let was_active = inner.window.is_transforming;
        inner.window.is_transforming = true;
        inner.window.transform_generation = inner.window.transform_generation.wrapping_add(1);
        let generation = inner.window.transform_generation;
        (!was_active).then_some(generation)
    };
    if let Some(generation) = start_generation {
        let watcher_app = app.clone();
        if std::thread::Builder::new()
            .name("witcode-linux-window-transform".to_owned())
            .spawn(move || linux_transform_watcher(watcher_app, generation))
            .is_err()
        {
            manager.lock().window.is_transforming = false;
        }
    }
}

#[cfg(target_os = "linux")]
fn linux_transform_watcher(app: AppHandle, initial_generation: u64) {
    let mut seen = initial_generation;
    loop {
        std::thread::sleep(Duration::from_millis(WINDOW_TRANSFORM_SETTLE_MS));
        let manager = app.state::<PlatformManager>();
        let mut inner = manager.lock();
        if inner.window.transform_generation == seen {
            inner.window.is_transforming = false;
            break;
        }
        seen = inner.window.transform_generation;
    }
    sync_window_state(&app);
}

/// Handles window events from the main window. Tauri does not expose dedicated
/// maximize/unmaximize/fullscreen events, so state changes are detected by comparing the live
/// window state against the cached baseline on resize/move/focus.
pub fn handle_window_event(window: &tauri::Window, event: &WindowEvent) {
    if window.label() != MAIN_WINDOW_LABEL {
        return;
    }
    let app = window.app_handle().clone();
    match event {
        WindowEvent::Resized(_) | WindowEvent::Moved(_) => {
            #[cfg(target_os = "linux")]
            bump_linux_window_transform(&app);
            sync_window_state(&app);
        }
        WindowEvent::Focused(_) => sync_window_state(&app),
        WindowEvent::CloseRequested { api, .. } => {
            let tray_available = app.state::<PlatformManager>().lock().tray_available();
            if should_hide_to_tray_on_close(
                cfg!(target_os = "windows"),
                tray_available,
                close_to_tray_setting(&app),
            ) {
                // Keep the process alive: the tray icon is the only way back to the window.
                api.prevent_close();
                if let Err(error) = window.hide() {
                    eprintln!("witcode: failed to hide main window to tray: {error}");
                }
            }
            // Otherwise fall through: the window closes and the app exits as before.
        }
        _ => {}
    }
}

fn is_valid_endpoint_origin(raw: &str) -> bool {
    match tauri::Url::parse(raw.trim()) {
        Ok(url) => {
            matches!(url.scheme(), "http" | "https")
                && url.host_str().is_some_and(|host| !host.is_empty())
        }
        Err(_) => false,
    }
}

fn current_witcode_endpoint_origin(app: &AppHandle) -> String {
    system::resolve_config_dir(app)
        .and_then(|config_dir| {
            settings::read_setting_object_lenient(&config_dir)
                .get("witcodeEndpointOrigin")
                .and_then(Value::as_str)
                .map(str::to_owned)
        })
        .filter(|origin| is_valid_endpoint_origin(origin))
        .unwrap_or_else(|| DEFAULT_WITCODE_ENDPOINT_ORIGIN.to_owned())
}

pub fn build_changelog_url(locale: &str, endpoint_origin: &str) -> String {
    let origin = endpoint_origin.trim().trim_end_matches('/');
    let origin = if origin.is_empty() {
        DEFAULT_WITCODE_ENDPOINT_ORIGIN
    } else {
        origin
    };
    if locale == "zh-CN" {
        format!("{origin}/cn/changelog")
    } else {
        format!("{origin}/en/changelog")
    }
}

fn set_witcode_endpoint(app: &AppHandle, endpoint: Option<&str>) -> Result<Value, String> {
    let config_dir = system::resolve_config_dir(app)
        .ok_or_else(|| "failed to resolve WitCode config directory".to_owned())?;
    settings::set_witcode_endpoint_origin_in_dir(&config_dir, endpoint)?;
    let manager = app.state::<PlatformManager>();
    emit_platform_event(app, &manager, "onSettingsChanged", Value::Null);
    Ok(Value::Null)
}

fn toggle_devtools(app: &AppHandle) -> Result<Value, String> {
    #[cfg(debug_assertions)]
    {
        let window = main_window(app)?;
        if window.is_devtools_open() {
            window.close_devtools();
        } else {
            window.open_devtools();
        }
        Ok(Value::Null)
    }
    #[cfg(not(debug_assertions))]
    {
        let _ = app;
        Err("devtools are unavailable in this build".to_owned())
    }
}

pub fn resolve_cua_os_support_for(platform: &str, darwin_release: &str) -> Value {
    if platform != "darwin" {
        return json!({ "kind": "not-applicable" });
    }
    let major = darwin_release
        .split('.')
        .next()
        .and_then(|part| part.trim().parse::<i32>().ok());
    match major {
        Some(major) if major < 21 => json!({
            "kind": "macos-below-minimum",
            "minimumMacOs": "12.0",
            "currentMacOs": (major - 9).to_string(),
        }),
        _ => json!({ "kind": "supported" }),
    }
}

fn resolve_cua_os_support() -> Value {
    let platform = crate::platform::open::current_platform_name();
    if platform != "darwin" {
        return resolve_cua_os_support_for(platform, "");
    }
    let release = std::process::Command::new("uname")
        .arg("-r")
        .output()
        .ok()
        .map(|output| String::from_utf8_lossy(&output.stdout).trim().to_owned())
        .unwrap_or_default();
    resolve_cua_os_support_for(platform, &release)
}

pub async fn execute_desktop_command(
    app: &AppHandle,
    command: DesktopCommand,
    payload: Option<&str>,
) -> Result<Value, String> {
    match command {
        DesktopCommand::NewTask => {
            deeplink::trigger_new_task(app);
            Ok(Value::Null)
        }
        DesktopCommand::OpenWorkspace => {
            deeplink::trigger_open_workspace(app);
            Ok(Value::Null)
        }
        DesktopCommand::CloseActiveContext => {
            deeplink::trigger_close_active_context_request(app);
            Ok(Value::Null)
        }
        DesktopCommand::CloseWindow => {
            let window = main_window(app)?;
            window
                .close()
                .map_err(|error| format!("failed to close window: {error}"))?;
            Ok(Value::Null)
        }
        DesktopCommand::MinimizeWindow => {
            let window = main_window(app)?;
            window
                .minimize()
                .map_err(|error| format!("failed to minimize window: {error}"))?;
            Ok(Value::Null)
        }
        DesktopCommand::ToggleMaximizeWindow => {
            let window = main_window(app)?;
            let maximized = window
                .is_maximized()
                .map_err(|error| format!("failed to read window maximized state: {error}"))?;
            if maximized {
                window
                    .unmaximize()
                    .map_err(|error| format!("failed to unmaximize window: {error}"))?;
            } else {
                window
                    .maximize()
                    .map_err(|error| format!("failed to maximize window: {error}"))?;
            }
            sync_window_state(app);
            schedule_window_state_sync(app);
            Ok(Value::Null)
        }
        DesktopCommand::ToggleFullScreen => {
            let window = main_window(app)?;
            let fullscreen = window
                .is_fullscreen()
                .map_err(|error| format!("failed to read window fullscreen state: {error}"))?;
            window
                .set_fullscreen(!fullscreen)
                .map_err(|error| format!("failed to toggle fullscreen: {error}"))?;
            sync_window_state(app);
            schedule_window_state_sync(app);
            Ok(Value::Null)
        }
        DesktopCommand::ResetWindowSize => {
            let window = main_window(app)?;
            if window
                .is_fullscreen()
                .map_err(|error| format!("failed to read window fullscreen state: {error}"))?
            {
                window
                    .set_fullscreen(false)
                    .map_err(|error| format!("failed to exit fullscreen: {error}"))?;
            }
            if window
                .is_maximized()
                .map_err(|error| format!("failed to read window maximized state: {error}"))?
            {
                window
                    .unmaximize()
                    .map_err(|error| format!("failed to unmaximize window: {error}"))?;
            }
            window
                .set_size(LogicalSize::new(
                    DEFAULT_DESKTOP_WINDOW_WIDTH,
                    DEFAULT_DESKTOP_WINDOW_HEIGHT,
                ))
                .map_err(|error| format!("failed to reset window size: {error}"))?;
            sync_window_state(app);
            schedule_window_state_sync(app);
            Ok(Value::Null)
        }
        DesktopCommand::ResetZoom => {
            apply_zoom_level(app, 0)?;
            Ok(Value::Null)
        }
        DesktopCommand::ZoomIn => {
            apply_zoom_delta(app, 1)?;
            Ok(Value::Null)
        }
        DesktopCommand::ZoomOut => {
            apply_zoom_delta(app, -1)?;
            Ok(Value::Null)
        }
        DesktopCommand::OpenFeedback => {
            open_feedback(app)?;
            Ok(Value::Null)
        }
        DesktopCommand::OpenCommunity => {
            let locale = app.state::<PlatformManager>().current_locale();
            open_community(&locale)?;
            Ok(Value::Null)
        }
        DesktopCommand::ShowAbout => {
            let locale = app.state::<PlatformManager>().current_locale();
            let version = app.package_info().version.to_string();
            show_about_dialog(app, &version, &locale).await?;
            Ok(Value::Null)
        }
        DesktopCommand::OpenChangelog => {
            let locale = app.state::<PlatformManager>().current_locale();
            let origin = current_witcode_endpoint_origin(app);
            let url = build_changelog_url(&locale, &origin);
            open_external(&url)?;
            Ok(Value::Null)
        }
        DesktopCommand::CheckForUpdates => update::check_for_updates(app),
        DesktopCommand::ExportLogs => {
            let result = export::export_logs(app)?;
            if result.get("success").and_then(Value::as_bool) == Some(true) {
                Ok(Value::Null)
            } else {
                Err(result
                    .get("error")
                    .and_then(Value::as_str)
                    .unwrap_or("failed to export logs")
                    .to_owned())
            }
        }
        DesktopCommand::ToggleDevTools => toggle_devtools(app),
        DesktopCommand::ToggleWitCodeStdioTapDevProxy => {
            remote_env::toggle_witcode_stdio_tap_dev_proxy(app)?;
            Ok(Value::Null)
        }
        DesktopCommand::SetWitCodeEndpointProduction => {
            set_witcode_endpoint(app, Some(DEFAULT_WITCODE_ENDPOINT_ORIGIN))
        }
        DesktopCommand::SetWitCodeEndpointTest => {
            set_witcode_endpoint(app, Some(TEST_WITCODE_ENDPOINT_ORIGIN))
        }
        DesktopCommand::SetWitCodeEndpointCustom => {
            let origin = payload.ok_or_else(|| {
                "executeDesktopCommand:setWitCodeEndpointCustom requires a payload".to_owned()
            })?;
            set_witcode_endpoint(app, Some(origin))
        }
        DesktopCommand::ResetWitCodeEndpoint => set_witcode_endpoint(app, None),
        DesktopCommand::ClearAllData => crate::platform::reset::clear_all_data(app).await,
        DesktopCommand::RelaunchApp => app.restart(),
        DesktopCommand::GetCuaOsSupport => Ok(resolve_cua_os_support()),
        DesktopCommand::ClearCodingPlanWebviewStorage => Ok(clear_coding_plan_webview_storage()),
        DesktopCommand::OpenResourceManager => resource_manager::open_resource_manager_window(app),
    }
}

/// Implements `clearCodingPlanWebviewStorage`.
///
/// This Tauri shell does not create an Electron-style persistent partition
/// (`persist:witcode-coding-plan`); the coding-plan page is a `<witcode-webview>` that shares the
/// main webview's storage origin, and the renderer already clears its page-local credentials via
/// `executeJavaScript` when the webview is alive. This command therefore acts as a deterministic,
/// idempotent cleanup point at the account boundary: it succeeds even when there is nothing to
/// clear so that sign-out and Coding Plan unbinding always proceed (including `relaunchApp`).
///
/// Deliberately does not call `clear_all_browsing_data` or remove any directory: wiping the
/// shared origin would also destroy the main window's localStorage/browsing data.
fn clear_coding_plan_webview_storage() -> Value {
    Value::Null
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zoom_levels_clamp_and_map_to_expected_factors() {
        assert_eq!(clamp_desktop_zoom_level(-10), MIN_DESKTOP_ZOOM_LEVEL);
        assert_eq!(clamp_desktop_zoom_level(0), 0);
        assert_eq!(clamp_desktop_zoom_level(9), MAX_DESKTOP_ZOOM_LEVEL);
        assert_eq!(next_desktop_zoom_level(0, 1), 1);
        assert_eq!(next_desktop_zoom_level(0, -1), -1);
        assert_eq!(
            next_desktop_zoom_level(MAX_DESKTOP_ZOOM_LEVEL, 1),
            MAX_DESKTOP_ZOOM_LEVEL
        );
        assert_eq!(
            next_desktop_zoom_level(MIN_DESKTOP_ZOOM_LEVEL, -1),
            MIN_DESKTOP_ZOOM_LEVEL
        );

        let factor_at = |level| resolve_desktop_zoom_factor_for_level(level);
        assert!((factor_at(0) - 1.0).abs() < 1e-12);
        assert!((factor_at(1) - 1.1).abs() < 1e-12);
        assert!((factor_at(-1) - 1.0 / 1.1).abs() < 1e-12);
        assert!((factor_at(5) - 1.1_f64.powi(5)).abs() < 1e-12);
        assert!((factor_at(50) - factor_at(MAX_DESKTOP_ZOOM_LEVEL)).abs() < 1e-12);
        assert!((factor_at(-50) - factor_at(MIN_DESKTOP_ZOOM_LEVEL)).abs() < 1e-12);
    }

    #[test]
    fn default_window_size_and_transform_timing_match_upstream() {
        assert_eq!(DEFAULT_DESKTOP_WINDOW_WIDTH, 1200.0);
        assert_eq!(DEFAULT_DESKTOP_WINDOW_HEIGHT, 800.0);
        assert_eq!(WINDOW_TRANSFORM_SETTLE_MS, 400);
    }

    #[test]
    fn title_bar_theme_maps_light_dark_and_system() {
        assert_eq!(
            resolve_window_theme(TitleBarTheme::Light),
            Some(Theme::Light)
        );
        assert_eq!(resolve_window_theme(TitleBarTheme::Dark), Some(Theme::Dark));
        assert_eq!(resolve_window_theme(TitleBarTheme::System), None);
    }

    #[test]
    fn close_to_tray_capability_requires_windows_and_a_live_tray() {
        // Windows + a tray icon that was actually created is the only supported combination.
        assert_eq!(
            close_to_tray_capability_for(true, true),
            json!({ "supported": true, "gnomeLikeWithoutTray": false })
        );
        // Windows without a tray icon must stay honest (close-to-exit keeps working).
        assert_eq!(
            close_to_tray_capability_for(true, false),
            json!({ "supported": false, "gnomeLikeWithoutTray": false })
        );
        // Linux keeps the previous unavailable semantics regardless of the flag.
        assert_eq!(
            close_to_tray_capability_for(false, true),
            json!({ "supported": false, "gnomeLikeWithoutTray": false })
        );
        assert_eq!(
            close_to_tray_capability_for(false, false),
            json!({ "supported": false, "gnomeLikeWithoutTray": false })
        );
    }

    #[test]
    fn close_to_tray_hides_only_on_windows_with_tray_and_enabled_setting() {
        assert!(should_hide_to_tray_on_close(true, true, Some(true)));
        assert!(!should_hide_to_tray_on_close(true, true, Some(false)));
        // Missing setting defaults to the Windows default (`true`).
        assert!(should_hide_to_tray_on_close(true, true, None));
        // No tray icon: hiding would strand the app, so close must keep exiting.
        assert!(!should_hide_to_tray_on_close(true, false, Some(true)));
        assert!(!should_hide_to_tray_on_close(true, false, None));
        // Non-Windows platforms never intercept close.
        assert!(!should_hide_to_tray_on_close(false, true, Some(true)));
        assert!(!should_hide_to_tray_on_close(false, false, None));
    }

    #[test]
    fn unconfirmed_tray_registration_closes_to_exit_instead_of_hiding() {
        // `TrayIcon::new` can succeed while the OS never registered the icon; the delayed
        // `rect()` probe keeps `tray_available` false until registration is confirmed. Close
        // must then exit rather than hide a window with no notification-area entry.
        assert!(!crate::platform::tray_available_from_registration(
            true, false
        ));
        assert!(!should_hide_to_tray_on_close(true, false, Some(true)));
        assert!(!should_hide_to_tray_on_close(true, false, None));
    }

    #[test]
    fn persisted_close_to_tray_reads_only_boolean_setting() {
        let mut state = Map::new();
        assert_eq!(persisted_close_to_tray_on_windows(&state), None);
        state.insert("closeToTrayOnWindows".to_owned(), json!(true));
        assert_eq!(persisted_close_to_tray_on_windows(&state), Some(true));
        state.insert("closeToTrayOnWindows".to_owned(), json!(false));
        assert_eq!(persisted_close_to_tray_on_windows(&state), Some(false));
        state.insert("closeToTrayOnWindows".to_owned(), json!("true"));
        assert_eq!(persisted_close_to_tray_on_windows(&state), None);
    }

    #[test]
    fn persist_keep_awake_only_reads_boolean_setting() {
        let mut setting = serde_json::Map::new();
        assert!(!persisted_keep_awake_while_running(&setting));
        setting.insert("keepAwakeWhileRunning".to_owned(), json!(true));
        assert!(persisted_keep_awake_while_running(&setting));
        setting.insert("keepAwakeWhileRunning".to_owned(), json!("true"));
        assert!(!persisted_keep_awake_while_running(&setting));
        assert_eq!(
            keep_awake_while_running_supported(),
            cfg!(target_os = "windows")
        );
    }

    #[test]
    fn changelog_urls_and_endpoint_validation_follow_locale() {
        assert_eq!(
            build_changelog_url("zh-CN", "https://zcode.z.ai"),
            "https://zcode.z.ai/cn/changelog"
        );
        assert_eq!(
            build_changelog_url("en-US", "https://example.com/"),
            "https://example.com/en/changelog"
        );
        assert_eq!(
            build_changelog_url("ja-JP", ""),
            "https://zcode.z.ai/en/changelog"
        );
        assert!(is_valid_endpoint_origin("https://zcode.z.ai"));
        assert!(is_valid_endpoint_origin("http://localhost:3000"));
        assert!(!is_valid_endpoint_origin("file:///tmp/x"));
        assert!(!is_valid_endpoint_origin("not a url"));
        assert!(!is_valid_endpoint_origin(""));
    }

    #[test]
    fn cua_os_support_mirrors_darwin_version_gate() {
        assert_eq!(
            resolve_cua_os_support_for("win32", "23.5.0"),
            json!({ "kind": "not-applicable" })
        );
        assert_eq!(
            resolve_cua_os_support_for("linux", ""),
            json!({ "kind": "not-applicable" })
        );
        assert_eq!(
            resolve_cua_os_support_for("darwin", "20.6.0"),
            json!({
                "kind": "macos-below-minimum",
                "minimumMacOs": "12.0",
                "currentMacOs": "11"
            })
        );
        assert_eq!(
            resolve_cua_os_support_for("darwin", "21.6.0"),
            json!({ "kind": "supported" })
        );
        assert_eq!(
            resolve_cua_os_support_for("darwin", "unknown"),
            json!({ "kind": "supported" })
        );
    }

    fn named_menu_item(name: &str) -> ContextMenuItemDescriptor {
        ContextMenuItemDescriptor {
            name: Some(name.to_owned()),
            is_separator: false,
        }
    }

    fn menu_separator() -> ContextMenuItemDescriptor {
        ContextMenuItemDescriptor {
            name: None,
            is_separator: true,
        }
    }

    #[test]
    fn context_menu_disposition_keeps_only_editing_and_selection_contexts() {
        use ContextMenuDisposition::{KeepEditingMenu, Suppress};
        let disposition = |is_editable, has_selection, is_selected_text_kind| {
            context_menu_disposition(ContextMenuTargetSummary {
                is_editable,
                has_selection,
                is_selected_text_kind,
            })
        };

        // Full 2x2x2 matrix: any editing/selection signal keeps the default editing menu.
        for bits in 0..8u8 {
            let is_editable = bits & 0b001 != 0;
            let has_selection = bits & 0b010 != 0;
            let is_selected_text_kind = bits & 0b100 != 0;
            let expected = if is_editable || has_selection || is_selected_text_kind {
                KeepEditingMenu
            } else {
                Suppress
            };
            assert_eq!(
                disposition(is_editable, has_selection, is_selected_text_kind),
                expected,
                "bits={bits:03b}"
            );
        }
        // Page background / links / media: neither editable nor a selection.
        assert_eq!(disposition(false, false, false), Suppress);
        // Empty editable field still needs Paste / Select all.
        assert_eq!(disposition(true, false, false), KeepEditingMenu);
        // Selected read-only text still needs Copy.
        assert_eq!(disposition(false, true, false), KeepEditingMenu);
        // Runtime reports the selected-text target kind without the HasSelection flag.
        assert_eq!(disposition(false, false, true), KeepEditingMenu);
    }

    #[test]
    fn browser_context_menu_names_use_unlocalized_webview2_ids() {
        for name in [
            "back",
            "forward",
            "reload",
            "refresh",
            "saveAs",
            "print",
            "moreTools",
            "share",
            "viewPageSource",
            "inspect",
            "translate",
            "readAloud",
            "Search the web for WitCode",
            "Translate to English",
            "writeWithCopilot",
            "openLinkInNewWindow",
            "copyLink",
            "saveImageAs",
            "createQRCodeForPage",
            "Scan with Web Capture",
        ] {
            assert!(is_browser_context_menu_item_name(name), "{name}");
        }
        for name in [
            "undo",
            "redo",
            "cut",
            "copy",
            "paste",
            "pasteAsPlainText",
            "selectAll",
            "delete",
            "spellCheck",
            "emoji",
            "",
        ] {
            assert!(!is_browser_context_menu_item_name(name), "{name}");
        }
    }

    #[test]
    fn editing_menu_without_browser_items_is_left_untouched() {
        let items = vec![
            named_menu_item("undo"),
            menu_separator(),
            named_menu_item("cut"),
            named_menu_item("copy"),
            named_menu_item("paste"),
            menu_separator(),
            named_menu_item("selectAll"),
        ];
        assert!(browser_menu_item_indices_to_remove(&items).is_empty());
        assert!(browser_menu_item_indices_to_remove(&[]).is_empty());
    }

    #[test]
    fn browser_items_are_removed_from_editing_menu_with_dangling_separators() {
        let items = vec![
            menu_separator(),             // 0 leading separator
            named_menu_item("undo"),      // 1
            menu_separator(),             // 2 kept
            named_menu_item("redo"),      // 3
            menu_separator(),             // 4 kept
            named_menu_item("cut"),       // 5
            named_menu_item("copy"),      // 6
            named_menu_item("paste"),     // 7
            menu_separator(),             // 8 kept
            named_menu_item("selectAll"), // 9
            menu_separator(),             // 10 followed only by removed items
            named_menu_item("print"),     // 11
            named_menu_item("share"),     // 12
            menu_separator(),             // 13 trailing separator
        ];
        assert_eq!(
            browser_menu_item_indices_to_remove(&items),
            vec![0, 10, 11, 12, 13]
        );
    }

    #[test]
    fn duplicate_separators_collapse_after_browser_item_removal() {
        let items = vec![
            named_menu_item("cut"),       // 0
            menu_separator(),             // 1 kept
            named_menu_item("saveAs"),    // 2 removed
            menu_separator(),             // 3 duplicate after removal
            named_menu_item("copy"),      // 4
            menu_separator(),             // 5 trailing before removed item
            named_menu_item("moreTools"), // 6 removed
        ];
        assert_eq!(
            browser_menu_item_indices_to_remove(&items),
            vec![2, 3, 5, 6]
        );
    }

    #[test]
    fn browser_only_menu_is_removed_entirely() {
        let items = vec![
            named_menu_item("back"),
            named_menu_item("forward"),
            named_menu_item("refresh"),
            menu_separator(),
            named_menu_item("saveAs"),
            named_menu_item("print"),
            named_menu_item("moreTools"),
            named_menu_item("share"),
        ];
        let expected: Vec<usize> = (0..items.len()).collect();
        assert_eq!(browser_menu_item_indices_to_remove(&items), expected);
    }
}
