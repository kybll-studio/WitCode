//! Host system information: locale, device id and window chrome platform facts.

use std::fs;
use std::path::{Path, PathBuf};

use serde::Serialize;
use serde_json::{json, Map, Value};
use tauri::{AppHandle, Manager};
use uuid::Uuid;

use crate::platform::PlatformManager;

/// Supported UI locales, matching `SUPPORTED_LOCALES` in `@witcode/shared`.
pub const SUPPORTED_LOCALES: [&str; 10] = [
    "zh-CN", "en-US", "ja-JP", "ko-KR", "es-ES", "pt-BR", "ru-RU", "id-ID", "hi-IN", "tr-TR",
];

pub fn is_supported_locale(locale: &str) -> bool {
    SUPPORTED_LOCALES.contains(&locale)
}

/// Only zh-CN uses the Chinese channel/copy; every other locale falls back to English.
pub fn to_zh_or_en_locale(locale: &str) -> &'static str {
    if locale == "zh-CN" {
        "zh-CN"
    } else {
        "en-US"
    }
}

/// Mirrors `resolveLocaleFromLanguageTag` from `@witcode/shared` (`packages/shared/src/locale.ts`).
pub fn resolve_locale_from_language_tag(tag: Option<&str>) -> &'static str {
    let normalized = tag.unwrap_or("").trim().to_lowercase().replace('_', "-");
    let subtags: Vec<&str> = normalized
        .split('-')
        .filter(|part| !part.is_empty())
        .collect();
    let primary = subtags.first().copied().unwrap_or("");
    match primary {
        "zh" => "zh-CN",
        "ja" => "ja-JP",
        "ko" => "ko-KR",
        "es" => "es-ES",
        "pt" => {
            // Region subtags are two ASCII letters; skip script subtags such as "latn".
            let region = subtags
                .iter()
                .skip(1)
                .copied()
                .find(|part| part.len() == 2 && part.bytes().all(|b| b.is_ascii_lowercase()));
            if region.is_none() || region == Some("br") {
                "pt-BR"
            } else {
                "en-US"
            }
        }
        "ru" => "ru-RU",
        "id" | "in" => "id-ID",
        "hi" => "hi-IN",
        "tr" => "tr-TR",
        _ => "en-US",
    }
}

/// Reads the OS preferred language tag (BCP-47), or `None` when unavailable.
pub fn detect_system_language_tag() -> Option<String> {
    sys_locale::get_locale()
        .map(|tag| tag.trim().to_owned())
        .filter(|tag| !tag.is_empty())
}

pub fn get_system_language_tag() -> Value {
    json!(detect_system_language_tag())
}

pub fn get_system_locale() -> Value {
    json!(resolve_locale_from_language_tag(
        detect_system_language_tag().as_deref()
    ))
}

/// Resolves the initial application locale from `setting.json` and the OS preferred language.
pub fn resolve_initial_locale(setting: Option<&Value>, system_tag: Option<&str>) -> String {
    if let Some(object) = setting.and_then(Value::as_object) {
        if let Some(locale) = object.get("uiLocale").and_then(Value::as_str) {
            let trimmed = locale.trim();
            if is_supported_locale(trimmed) {
                return trimmed.to_owned();
            }
        }
        if let Some(locale) = object.get("locale").and_then(Value::as_str) {
            let trimmed = locale.trim();
            if is_supported_locale(trimmed) {
                return trimmed.to_owned();
            }
        }
    }
    resolve_locale_from_language_tag(system_tag).to_owned()
}

/// Home directory priority matches upstream: `WITCODE_DESKTOP_HOME_DIR`, `HOME`, `USERPROFILE`,
/// then the platform home directory reported by Tauri.
pub fn resolve_home_dir(app: &AppHandle) -> Option<PathBuf> {
    for key in ["WITCODE_DESKTOP_HOME_DIR", "HOME", "USERPROFILE"] {
        if let Ok(value) = std::env::var(key) {
            let trimmed = value.trim();
            if !trimmed.is_empty() {
                return Some(PathBuf::from(trimmed));
            }
        }
    }
    app.path()
        .home_dir()
        .ok()
        .filter(|path| !path.as_os_str().is_empty())
}

pub fn resolve_config_dir(app: &AppHandle) -> Option<PathBuf> {
    if let Ok(base) = std::env::var("WITCODE_DATA_BASE_DIR") {
        let trimmed = base.trim();
        if !trimmed.is_empty() {
            return Some(PathBuf::from(trimmed).join(".witcode").join("v2"));
        }
    }
    resolve_home_dir(app).map(|home| home.join(".witcode").join("v2"))
}

/// `{dataBaseDir}/.witcode`, matching `getWitCodeDataRootDir()` in upstream services.
pub fn resolve_data_root_dir(app: &AppHandle) -> Option<PathBuf> {
    resolve_config_dir(app).and_then(|config_dir| config_dir.parent().map(Path::to_path_buf))
}

pub fn load_initial_locale(app: &AppHandle) -> String {
    let setting = resolve_config_dir(app)
        .and_then(|dir| fs::read_to_string(dir.join("setting.json")).ok())
        .and_then(|raw| serde_json::from_str::<Value>(&raw).ok());
    resolve_initial_locale(setting.as_ref(), detect_system_language_tag().as_deref())
}

fn read_telemetry_state(path: &Path) -> Map<String, Value> {
    match fs::read_to_string(path)
        .ok()
        .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
    {
        Some(Value::Object(map)) => map,
        _ => Map::new(),
    }
}

fn write_telemetry_state(
    config_dir: &Path,
    state_file: &Path,
    state: &Map<String, Value>,
) -> std::io::Result<()> {
    fs::create_dir_all(config_dir)?;
    let serialized = serde_json::to_string_pretty(state).map_err(std::io::Error::other)?;
    let mut temp_name = state_file
        .file_name()
        .map(std::ffi::OsString::from)
        .unwrap_or_else(|| std::ffi::OsString::from("telemetry-state.json"));
    temp_name.push(format!(".{}.tmp", std::process::id()));
    let temp_path = state_file.with_file_name(temp_name);
    fs::write(&temp_path, format!("{serialized}\n"))?;
    if let Err(error) = fs::rename(&temp_path, state_file) {
        let _ = fs::remove_file(&temp_path);
        return Err(error);
    }
    Ok(())
}

/// Ensures `telemetry-state.json` under `config_dir` contains a persisted `deviceMid`,
/// preserving any other existing fields. Any filesystem failure falls back to an in-memory id.
pub fn ensure_device_mid_in_dir(config_dir: &Path, create_id: impl FnOnce() -> String) -> String {
    let state_file = config_dir.join("telemetry-state.json");
    let mut state = read_telemetry_state(&state_file);
    if let Some(existing) = state.get("deviceMid").and_then(Value::as_str) {
        if !existing.is_empty() {
            return existing.to_owned();
        }
    }
    let device_mid = create_id();
    state.insert("deviceMid".to_owned(), Value::String(device_mid.clone()));
    let _ = write_telemetry_state(config_dir, &state_file, &state);
    device_mid
}

/// Stable device identifier shared with the telemetry state file (same location as upstream).
pub fn get_device_id(app: &AppHandle, manager: &PlatformManager) -> Result<String, String> {
    let mut inner = manager.lock();
    if let Some(cached) = &inner.device_id {
        return Ok(cached.clone());
    }
    let device_id = match resolve_config_dir(app) {
        Some(config_dir) => ensure_device_mid_in_dir(&config_dir, || Uuid::new_v4().to_string()),
        None => Uuid::new_v4().to_string(),
    };
    inner.device_id = Some(device_id.clone());
    Ok(device_id)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DesktopWindowChromeState {
    pub is_maximized: bool,
    pub is_transforming: bool,
    #[serde(rename = "macOSMajorVersion")]
    pub macos_major_version: Option<u32>,
    pub supports_native_rounded_corners: bool,
}

/// Parses a macOS product version (`sw_vers -productVersion`, e.g. `26.0`) into its major.
#[allow(dead_code)]
pub fn resolve_macos_major_version(product_version: &str) -> Option<u32> {
    let major = product_version.trim().split('.').next()?.trim();
    let parsed = major.parse::<u32>().ok()?;
    (parsed > 0).then_some(parsed)
}

pub fn supports_native_windows_rounded_corners(build: u32) -> bool {
    build >= 22_000
}

#[cfg(target_os = "macos")]
fn detect_macos_major_version() -> Option<u32> {
    static CACHE: std::sync::OnceLock<Option<u32>> = std::sync::OnceLock::new();
    *CACHE.get_or_init(|| {
        let output = std::process::Command::new("sw_vers")
            .arg("-productVersion")
            .output()
            .ok()?;
        if !output.status.success() {
            return None;
        }
        let text = String::from_utf8(output.stdout).ok()?;
        resolve_macos_major_version(&text)
    })
}

#[cfg(not(target_os = "macos"))]
fn detect_macos_major_version() -> Option<u32> {
    None
}

#[cfg(target_os = "windows")]
fn detect_windows_build() -> Option<u32> {
    Some(windows_version::OsVersion::current().build)
}

#[cfg(not(target_os = "windows"))]
fn detect_windows_build() -> Option<u32> {
    None
}

pub fn desktop_window_chrome_state(
    is_maximized: bool,
    is_transforming: bool,
) -> DesktopWindowChromeState {
    DesktopWindowChromeState {
        is_maximized,
        is_transforming,
        macos_major_version: detect_macos_major_version(),
        supports_native_rounded_corners: detect_windows_build()
            .is_some_and(supports_native_windows_rounded_corners),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn temp_dir(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("witcode-platform-{label}-{}", Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn locale_resolution_matches_shared_contract() {
        assert_eq!(resolve_locale_from_language_tag(Some("zh-CN")), "zh-CN");
        assert_eq!(
            resolve_locale_from_language_tag(Some("zh-Hans-CN")),
            "zh-CN"
        );
        assert_eq!(resolve_locale_from_language_tag(Some("zh_TW")), "zh-CN");
        assert_eq!(resolve_locale_from_language_tag(Some("ja-JP")), "ja-JP");
        assert_eq!(resolve_locale_from_language_tag(Some("ko")), "ko-KR");
        assert_eq!(resolve_locale_from_language_tag(Some("es-419")), "es-ES");
        assert_eq!(resolve_locale_from_language_tag(Some("pt-BR")), "pt-BR");
        assert_eq!(
            resolve_locale_from_language_tag(Some("pt-Latn-BR")),
            "pt-BR"
        );
        assert_eq!(resolve_locale_from_language_tag(Some("pt")), "pt-BR");
        assert_eq!(resolve_locale_from_language_tag(Some("pt-PT")), "en-US");
        assert_eq!(resolve_locale_from_language_tag(Some("ru-RU")), "ru-RU");
        assert_eq!(resolve_locale_from_language_tag(Some("in-ID")), "id-ID");
        assert_eq!(resolve_locale_from_language_tag(Some("id")), "id-ID");
        assert_eq!(resolve_locale_from_language_tag(Some("hi-IN")), "hi-IN");
        assert_eq!(resolve_locale_from_language_tag(Some("tr")), "tr-TR");
        assert_eq!(resolve_locale_from_language_tag(Some("fr-FR")), "en-US");
        assert_eq!(resolve_locale_from_language_tag(None), "en-US");
        assert_eq!(resolve_locale_from_language_tag(Some("")), "en-US");
    }

    #[test]
    fn initial_locale_prefers_persisted_setting_then_system() {
        assert_eq!(
            resolve_initial_locale(
                Some(&json!({ "uiLocale": "ja-JP", "locale": "zh-CN" })),
                Some("en-US")
            ),
            "ja-JP"
        );
        assert_eq!(
            resolve_initial_locale(
                Some(&json!({ "uiLocale": "bogus", "locale": "en-US" })),
                Some("zh-CN")
            ),
            "en-US"
        );
        assert_eq!(
            resolve_initial_locale(Some(&json!({ "locale": "zh-CN" })), Some("en-US")),
            "zh-CN"
        );
        assert_eq!(resolve_initial_locale(None, Some("zh-Hans-CN")), "zh-CN");
        assert_eq!(resolve_initial_locale(Some(&json!({})), None), "en-US");
    }

    #[test]
    fn locale_helpers_validate_supported_list() {
        for locale in SUPPORTED_LOCALES {
            assert!(is_supported_locale(locale));
            assert_eq!(to_zh_or_en_locale(locale) == "zh-CN", locale == "zh-CN");
        }
        assert!(!is_supported_locale("fr-FR"));
        assert!(!is_supported_locale("zh-cn"));
    }

    #[test]
    fn device_mid_is_persisted_and_preserves_existing_state() {
        let dir = temp_dir("device-mid");
        let state_file = dir.join("telemetry-state.json");
        fs::write(&state_file, r#"{"lastDailyActiveDate":"2026-12-16"}"#).unwrap();

        let generated = ensure_device_mid_in_dir(&dir, || "device-1".to_owned());
        assert_eq!(generated, "device-1");
        let stored: Value =
            serde_json::from_str(&fs::read_to_string(&state_file).unwrap()).unwrap();
        assert_eq!(stored["deviceMid"], "device-1");
        assert_eq!(stored["lastDailyActiveDate"], "2026-12-16");

        // Existing valid deviceMid must be reused without rewriting.
        let before = fs::read_to_string(&state_file).unwrap();
        let reused = ensure_device_mid_in_dir(&dir, || panic!("must not generate a new id"));
        assert_eq!(reused, "device-1");
        assert_eq!(fs::read_to_string(&state_file).unwrap(), before);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn device_mid_handles_missing_and_corrupt_state_files() {
        let dir = temp_dir("device-mid-missing");
        let generated = ensure_device_mid_in_dir(&dir, || "fresh-id".to_owned());
        assert_eq!(generated, "fresh-id");
        let stored: Value =
            serde_json::from_str(&fs::read_to_string(dir.join("telemetry-state.json")).unwrap())
                .unwrap();
        assert_eq!(stored["deviceMid"], "fresh-id");

        let corrupt_dir = temp_dir("device-mid-corrupt");
        fs::write(corrupt_dir.join("telemetry-state.json"), "not json").unwrap();
        let recovered = ensure_device_mid_in_dir(&corrupt_dir, || "recovered-id".to_owned());
        assert_eq!(recovered, "recovered-id");

        let _ = fs::remove_dir_all(&dir);
        let _ = fs::remove_dir_all(&corrupt_dir);
    }

    #[test]
    fn chrome_state_serializes_with_upstream_field_names() {
        let state = DesktopWindowChromeState {
            is_maximized: true,
            is_transforming: false,
            macos_major_version: Some(26),
            supports_native_rounded_corners: true,
        };
        let value = serde_json::to_value(state).unwrap();
        assert_eq!(
            value,
            json!({
                "isMaximized": true,
                "isTransforming": false,
                "macOSMajorVersion": 26,
                "supportsNativeRoundedCorners": true,
            })
        );

        let null_version = DesktopWindowChromeState {
            is_maximized: false,
            is_transforming: false,
            macos_major_version: None,
            supports_native_rounded_corners: false,
        };
        let value = serde_json::to_value(null_version).unwrap();
        assert_eq!(value["macOSMajorVersion"], Value::Null);
    }

    #[test]
    fn platform_version_helpers_resolve_expected_boundaries() {
        assert_eq!(resolve_macos_major_version("26.0"), Some(26));
        assert_eq!(resolve_macos_major_version("15.1.2\n"), Some(15));
        assert_eq!(resolve_macos_major_version(""), None);
        assert_eq!(resolve_macos_major_version("abc"), None);
        assert!(!supports_native_windows_rounded_corners(21_999));
        assert!(supports_native_windows_rounded_corners(22_000));
        assert!(supports_native_windows_rounded_corners(26_300));
    }
}
