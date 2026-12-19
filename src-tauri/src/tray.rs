//! Windows system-tray integration for close-to-tray.
//!
//! The tray icon is created during Tauri `setup`; the live [`TrayIcon`] handle is stored in
//! [`PlatformInner`] because `TrayIcon` is reference-counted and removes the notification-area
//! icon when the last handle drops. That `Drop` does **not** run on the normal shutdown path:
//! `App::run` ends with `std::process::exit`, which skips drops of managed state. The exit
//! cleanup therefore removes the icon explicitly (`platform::window::cleanup_tray_icon_on_exit`).
//!
//! Creation alone is not proof of registration: `TrayIcon::new` (tray-icon 0.27, used by Tauri
//! 2.13) returns `Ok` even when `Shell_NotifyIcon` fails because Explorer is not ready. A
//! delayed probe using `TrayIcon::rect()` (`Shell_NotifyIconGetRect`) confirms the icon really
//! lives in the notification area before `closeToTray` is reported as supported. When the
//! confirmation never arrives the app keeps the normal close-to-exit behavior; relaunching
//! WitCode focuses the running instance through the single-instance plugin, so the window is
//! never unreachable.

use std::time::Duration;

use serde_json::{Map, Value};
use tauri::menu::{Menu, MenuEvent, MenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent};
use tauri::{AppHandle, Manager};

use crate::platform::{settings, system, window, PlatformManager};

pub const TRAY_TOOLTIP: &str = "WitCode";
pub const TRAY_MENU_SHOW_ID: &str = "witcode-tray-show";
pub const TRAY_MENU_QUIT_ID: &str = "witcode-tray-quit";

/// Delay before the first registration probe. Windows registers the icon asynchronously, so an
/// immediate `rect()` check would be a false negative even on a healthy notification area.
const TRAY_REGISTRATION_PROBE_DELAY_MS: u64 = 1_200;
/// Gap between probe retries (Explorer can still be starting up on a cold boot).
const TRAY_REGISTRATION_PROBE_INTERVAL_MS: u64 = 250;
/// Number of `rect()` probes after the initial delay (last one at ~2.0s).
const TRAY_REGISTRATION_PROBE_ATTEMPTS: u32 = 4;

/// Localized tray menu labels. `zh*` gets Chinese, everything else (including unsupported
/// locales) falls back to English, matching `system::to_zh_or_en_locale`.
pub fn tray_labels_for(language: &str) -> (&'static str, &'static str) {
    let primary = language
        .trim()
        .split(['-', '_'])
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    if primary == "zh" {
        ("显示 WitCode", "退出 WitCode")
    } else {
        ("Show WitCode", "Quit WitCode")
    }
}

/// Resolves the tray language from the persisted `setting.json` object.
///
/// `witcode-settings` stores the UI preference under `localePreference` (default `"system"`);
/// `uiLocale` / `locale` are the legacy keys the schema migrates from. An explicit supported
/// locale wins, `"system"` (or no usable value) follows the OS language. A read failure is
/// passed as `None` and falls back to `zh-CN`.
pub fn resolve_tray_language_from_setting(
    setting: Option<&Map<String, Value>>,
    system_tag: Option<&str>,
) -> String {
    let Some(setting) = setting else {
        return "zh-CN".to_owned();
    };
    if let Some(raw) = setting.get("localePreference").and_then(Value::as_str) {
        let trimmed = raw.trim();
        if trimmed == "system" {
            return system::resolve_locale_from_language_tag(system_tag).to_owned();
        }
        if system::is_supported_locale(trimmed) {
            return trimmed.to_owned();
        }
    }
    for key in ["uiLocale", "locale"] {
        if let Some(raw) = setting.get(key).and_then(Value::as_str) {
            let trimmed = raw.trim();
            if system::is_supported_locale(trimmed) {
                return trimmed.to_owned();
            }
        }
    }
    system::resolve_locale_from_language_tag(system_tag).to_owned()
}

fn current_tray_language(app: &AppHandle) -> String {
    let setting = system::resolve_config_dir(app)
        .and_then(|config_dir| settings::read_setting_object(&config_dir).ok());
    resolve_tray_language_from_setting(
        setting.as_ref(),
        system::detect_system_language_tag().as_deref(),
    )
}

/// Creates the tray icon and keeps it alive in the managed platform state.
///
/// Must run on the main thread (Tauri `setup` does). Never panics: failures are logged and leave
/// the tray unavailable, so close-to-tray stays disabled instead of fabricating support.
pub fn initialize_tray(app: &AppHandle) {
    let icon = match build_tray(app) {
        Ok(icon) => icon,
        Err(error) => {
            eprintln!("witcode: failed to create system tray icon: {error}");
            return;
        }
    };
    {
        let manager = app.state::<PlatformManager>();
        let mut inner = manager.lock();
        inner.tray_icon = Some(icon);
        // Not registered until the OS confirms it; `tray_available()` stays false until then,
        // so closing during startup exits instead of hiding the window without an icon.
        inner.tray_registered = false;
    }
    eprintln!("witcode: system tray icon created; waiting for registration confirmation");
    schedule_tray_registration_probe(app);
}

/// Confirms that the notification-area registration really succeeded.
///
/// `TrayIcon::rect()` maps to `Shell_NotifyIconGetRect`, which returns `S_OK` only when the
/// icon is registered; tray-icon 0.27 keeps the handle alive when registration failed, so this
/// is the reliable signal that a handle alone cannot provide.
fn schedule_tray_registration_probe(app: &AppHandle) {
    let app = app.clone();
    if let Err(error) = std::thread::Builder::new()
        .name("witcode-tray-registration".to_owned())
        .spawn(move || {
            std::thread::sleep(Duration::from_millis(TRAY_REGISTRATION_PROBE_DELAY_MS));
            for attempt in 1..=TRAY_REGISTRATION_PROBE_ATTEMPTS {
                match probe_tray_registration(&app) {
                    Some(true) => {
                        app.state::<PlatformManager>().lock().tray_registered = true;
                        eprintln!("witcode: system tray icon registration confirmed");
                        return;
                    }
                    // Retry: Explorer may still be registering the icon.
                    Some(false) => {}
                    // The handle was already taken by exit cleanup; nothing left to confirm.
                    None => return,
                }
                if attempt < TRAY_REGISTRATION_PROBE_ATTEMPTS {
                    std::thread::sleep(Duration::from_millis(TRAY_REGISTRATION_PROBE_INTERVAL_MS));
                }
            }
            eprintln!(
                "witcode: system tray icon is not registered in the notification area; \
                 close-to-tray stays disabled (relaunching WitCode focuses the running instance)"
            );
        })
    {
        eprintln!("witcode: failed to spawn tray registration probe: {error}");
    }
}

/// Returns `None` when the tray handle no longer exists (exit cleanup ran), `Some(false)` when
/// the icon exists but the notification area does not know it.
fn probe_tray_registration(app: &AppHandle) -> Option<bool> {
    // Clone before calling `rect()`: the Tauri wrapper dispatches to the main thread, so holding
    // the manager lock across the call could deadlock against a main-thread state access.
    let icon = app.state::<PlatformManager>().lock().tray_icon.clone()?;
    match icon.rect() {
        Ok(Some(_)) => Some(true),
        Ok(None) => Some(false),
        Err(error) => {
            eprintln!("witcode: system tray registration probe failed: {error}");
            Some(false)
        }
    }
}

fn build_tray(app: &AppHandle) -> tauri::Result<TrayIcon> {
    let language = current_tray_language(app);
    let (show_label, quit_label) = tray_labels_for(&language);
    let show = MenuItem::with_id(app, TRAY_MENU_SHOW_ID, show_label, true, None::<&str>)?;
    let quit = MenuItem::with_id(app, TRAY_MENU_QUIT_ID, quit_label, true, None::<&str>)?;
    let menu = Menu::with_items(app, &[&show, &quit])?;

    let mut builder = TrayIconBuilder::with_id("witcode-tray")
        .tooltip(TRAY_TOOLTIP)
        .menu(&menu)
        // Left click shows/focuses the window; the menu stays on right click.
        .show_menu_on_left_click(false)
        .on_menu_event(handle_menu_event)
        .on_tray_icon_event(handle_tray_icon_event);
    if let Some(icon) = app.default_window_icon() {
        builder = builder.icon(icon.clone());
    }
    builder.build(app)
}

fn handle_menu_event<R: tauri::Runtime>(app: &AppHandle<R>, event: MenuEvent) {
    match event.id().as_ref() {
        TRAY_MENU_SHOW_ID => window::show_main_window(app),
        // `exit` bypasses `WindowEvent::CloseRequested`, so close-to-tray can never trap the
        // user in the tray.
        TRAY_MENU_QUIT_ID => app.exit(0),
        _ => {}
    }
}

fn handle_tray_icon_event<R: tauri::Runtime>(tray: &TrayIcon<R>, event: TrayIconEvent) {
    if let TrayIconEvent::Click {
        button: MouseButton::Left,
        button_state: MouseButtonState::Up,
        ..
    } = event
    {
        window::show_main_window(tray.app_handle());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn tray_labels_use_chinese_for_zh_and_english_otherwise() {
        assert_eq!(tray_labels_for("zh-CN"), ("显示 WitCode", "退出 WitCode"));
        assert_eq!(
            tray_labels_for(" zh-Hant "),
            ("显示 WitCode", "退出 WitCode")
        );
        assert_eq!(tray_labels_for("zh"), ("显示 WitCode", "退出 WitCode"));
        assert_eq!(tray_labels_for("en-US"), ("Show WitCode", "Quit WitCode"));
        assert_eq!(tray_labels_for("ja-JP"), ("Show WitCode", "Quit WitCode"));
        assert_eq!(tray_labels_for("fr-FR"), ("Show WitCode", "Quit WitCode"));
        assert_eq!(tray_labels_for(""), ("Show WitCode", "Quit WitCode"));
    }

    #[test]
    fn tray_language_prefers_explicit_preference_then_legacy_then_system() {
        // A failed settings read is the documented zh-CN fallback.
        assert_eq!(
            resolve_tray_language_from_setting(None, Some("ja-JP")),
            "zh-CN"
        );

        let mut setting = Map::new();
        // The witcode-settings default: follow the OS language.
        setting.insert("localePreference".to_owned(), json!("system"));
        assert_eq!(
            resolve_tray_language_from_setting(Some(&setting), Some("ja-JP")),
            "ja-JP"
        );
        // No setting at all behaves like `system`.
        setting.clear();
        assert_eq!(
            resolve_tray_language_from_setting(Some(&setting), Some("ko-KR")),
            "ko-KR"
        );

        // Explicit supported preferences win over the OS.
        setting.insert("localePreference".to_owned(), json!("en-US"));
        assert_eq!(
            resolve_tray_language_from_setting(Some(&setting), Some("ja-JP")),
            "en-US"
        );
        // Unsupported/legacy values fall through to the OS language.
        setting.insert("localePreference".to_owned(), json!("fr-FR"));
        assert_eq!(
            resolve_tray_language_from_setting(Some(&setting), Some("ja-JP")),
            "ja-JP"
        );
        setting.insert("uiLocale".to_owned(), json!("zh-CN"));
        assert_eq!(
            resolve_tray_language_from_setting(Some(&setting), Some("ja-JP")),
            "zh-CN"
        );
        setting.clear();
        setting.insert("locale".to_owned(), json!("en-US"));
        assert_eq!(
            resolve_tray_language_from_setting(Some(&setting), Some("zh-CN")),
            "en-US"
        );
    }
}
