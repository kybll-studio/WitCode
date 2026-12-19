//! External URL/file opening and the native help/community entry points.

use std::path::{Path, PathBuf};

use serde_json::{json, Value};
use tauri::{AppHandle, Manager};

use crate::platform::dialogs::confirm_executable_open;
use crate::platform::system::{is_supported_locale, to_zh_or_en_locale};
use crate::platform::PlatformManager;

pub const DEFAULT_FEEDBACK_URL: &str =
    "https://zhipu-ai.feishu.cn/share/base/form/shrcnrXlh93cJIUFYBFndnnL7pe";
pub const DEFAULT_FEEDBACK_USE_EXTERNAL_FORM: bool = false;
pub const DEFAULT_COMMUNITY_URL_ZH: &str = "https://applink.feishu.cn/client/chat/chatter/add_by_link?link_token=47ag983c-8fcb-4d6d-814b-5395193a712c&qr_code=true";
pub const DEFAULT_COMMUNITY_URL_EN: &str = "https://discord.gg/z9aBcQXZQ3";

/// Validates an external URL against a strict `http`/`https` whitelist.
/// Rejects `file:`, `javascript:`, `data:`, `vbscript:` and any other scheme.
pub fn validate_external_url(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("invalid external URL: empty URL".to_owned());
    }
    if trimmed.chars().any(char::is_control) {
        return Err("invalid external URL: control characters are not allowed".to_owned());
    }
    let url =
        tauri::Url::parse(trimmed).map_err(|error| format!("invalid external URL: {error}"))?;
    match url.scheme() {
        "http" | "https" => {}
        scheme => return Err(format!("unsupported external URL scheme: {scheme}")),
    }
    if url.host_str().is_none_or(str::is_empty) {
        return Err("invalid external URL: missing host".to_owned());
    }
    Ok(trimmed.to_owned())
}

pub fn open_external(url: &str) -> Result<(), String> {
    let validated = validate_external_url(url)?;
    opener::open_browser(&validated)
        .map_err(|error| format!("failed to open external URL: {error}"))
}

pub(crate) fn strip_windows_verbatim_prefix(path: PathBuf) -> PathBuf {
    #[cfg(windows)]
    {
        if let Some(text) = path.to_str() {
            if let Some(rest) = text.strip_prefix(r"\\?\UNC\") {
                return PathBuf::from(format!(r"\\{rest}"));
            }
            if let Some(rest) = text.strip_prefix(r"\\?\") {
                return PathBuf::from(rest);
            }
        }
    }
    path
}

pub(crate) fn resolve_target_path(path: &Path) -> PathBuf {
    std::fs::canonicalize(path)
        .map(strip_windows_verbatim_prefix)
        .unwrap_or_else(|_| path.to_path_buf())
}

pub fn open_in_file_manager(raw_path: &str) -> Value {
    let trimmed = raw_path.trim();
    if trimmed.is_empty() {
        return json!({ "success": false, "error": "empty path" });
    }
    if trimmed.contains('\0') {
        return json!({ "success": false, "error": "path contains NUL byte" });
    }
    let target = resolve_target_path(Path::new(trimmed));
    match opener::open(target.as_os_str()) {
        Ok(()) => json!({ "success": true }),
        Err(error) => json!({ "success": false, "error": error.to_string() }),
    }
}

pub fn file_basename_any(path: &str) -> &str {
    path.rsplit(['/', '\\'])
        .find(|segment| !segment.is_empty())
        .unwrap_or("")
}

const WINDOWS_EXECUTABLE_EXTENSIONS: &[&str] = &[
    "exe",
    "com",
    "bat",
    "cmd",
    "ps1",
    "psm1",
    "vbs",
    "vbe",
    "js",
    "jse",
    "wsf",
    "wsh",
    "hta",
    "lnk",
    "url",
    "scr",
    "pif",
    "msi",
    "msp",
    "reg",
    "cpl",
    "inf",
    "appref-ms",
    "settingcontent-ms",
    "jar",
];

const MACOS_EXECUTABLE_EXTENSIONS: &[&str] = &[
    "app",
    "command",
    "tool",
    "terminal",
    "scpt",
    "scptd",
    "applescript",
    "workflow",
    "action",
    "pkg",
    "mpkg",
    "fileloc",
    "inetloc",
    "webloc",
    "mobileconfig",
    "jar",
    "osax",
    "prefpane",
];

const LINUX_EXECUTABLE_EXTENSIONS: &[&str] = &["desktop", "sh", "run", "appimage", "jar"];

pub fn current_platform_name() -> &'static str {
    if cfg!(target_os = "macos") {
        "darwin"
    } else if cfg!(target_os = "windows") {
        "win32"
    } else {
        "linux"
    }
}

fn executable_extensions(platform: &str) -> Option<&'static [&'static str]> {
    match platform {
        "win32" => Some(WINDOWS_EXECUTABLE_EXTENSIONS),
        "darwin" => Some(MACOS_EXECUTABLE_EXTENSIONS),
        "linux" => Some(LINUX_EXECUTABLE_EXTENSIONS),
        _ => None,
    }
}

fn normalize_extension_candidate(base: &str) -> String {
    // Fold fullwidth ASCII variants (matching upstream's NFKC normalization for extensions)
    // before trimming and lowercasing.
    let folded: String = base
        .chars()
        .map(|ch| match ch {
            '\u{3000}' => ' ',
            '\u{FF01}'..='\u{FF5E}' => char::from_u32(ch as u32 - 0xFEE0).unwrap_or(ch),
            _ => ch,
        })
        .collect();
    folded
        .trim()
        .to_lowercase()
        .trim_end_matches([' ', '.'])
        .to_owned()
}

/// Checks a file name/path against the platform's executable-like extension list.
/// Trailing dots and spaces are ignored so names such as `payload.exe.` cannot bypass the guard.
pub fn is_executable_extension(name: &str, platform: &str) -> bool {
    let Some(extensions) = executable_extensions(platform) else {
        return false;
    };
    let base = file_basename_any(name);
    let normalized = normalize_extension_candidate(base);
    let Some(dot) = normalized.rfind('.') else {
        return false;
    };
    if dot == 0 {
        return false;
    }
    let extension = &normalized[dot + 1..];
    !extension.is_empty() && extensions.contains(&extension)
}

pub fn is_executable_file_path(path: &Path) -> bool {
    let platform = current_platform_name();
    if is_executable_extension(&path.to_string_lossy(), platform) {
        return true;
    }
    match std::fs::canonicalize(path) {
        Ok(target) => is_executable_extension(&target.to_string_lossy(), platform),
        Err(_) => false,
    }
}

pub struct ExecutableConfirmCopy {
    pub message: &'static str,
    pub detail: String,
    // Windows uses the native MessageBoxW buttons (system-localized OK/Cancel) so Cancel stays
    // the default button; the custom labels are consumed by the non-Windows dialog backend.
    #[cfg_attr(target_os = "windows", allow(dead_code))]
    pub open_label: &'static str,
    #[cfg_attr(target_os = "windows", allow(dead_code))]
    pub cancel_label: &'static str,
}

pub fn executable_confirm_copy(locale: &str, file_name: &str) -> ExecutableConfirmCopy {
    let name = file_basename_any(file_name);
    match locale {
        "zh-CN" => ExecutableConfirmCopy {
            message: "此文件打开后可能执行命令",
            detail: format!("「{name}」会被系统当作程序或脚本运行。只在你信任它的来源时继续。"),
            open_label: "仍然打开",
            cancel_label: "取消",
        },
        "ja-JP" => ExecutableConfirmCopy {
            message: "このファイルを開くとコマンドが実行される可能性があります",
            detail: format!("「{name}」はプログラムまたはスクリプトとして実行されます。入手元を信頼できる場合のみ続行してください。"),
            open_label: "開く",
            cancel_label: "キャンセル",
        },
        "ru-RU" => ExecutableConfirmCopy {
            message: "Открытие этого файла может выполнить команды",
            detail: format!("Система запустит «{name}» как программу или скрипт. Продолжайте, только если доверяете источнику."),
            open_label: "Всё равно открыть",
            cancel_label: "Отмена",
        },
        "ko-KR" => ExecutableConfirmCopy {
            message: "이 파일을 열면 명령이 실행될 수 있습니다",
            detail: format!("\"{name}\"은(는) 시스템에 의해 프로그램 또는 스크립트로 실행됩니다. 출처를 신뢰하는 경우에만 계속하세요."),
            open_label: "그래도 열기",
            cancel_label: "취소",
        },
        "es-ES" => ExecutableConfirmCopy {
            message: "Abrir este archivo puede ejecutar comandos",
            detail: format!("El sistema ejecutará \"{name}\" como un programa o script. Continúa solo si confías en su origen."),
            open_label: "Abrir de todos modos",
            cancel_label: "Cancelar",
        },
        "pt-BR" => ExecutableConfirmCopy {
            message: "Abrir este arquivo pode executar comandos",
            detail: format!("O sistema vai executar \"{name}\" como um programa ou script. Continue somente se você confiar na origem."),
            open_label: "Abrir mesmo assim",
            cancel_label: "Cancelar",
        },
        "id-ID" => ExecutableConfirmCopy {
            message: "Membuka file ini dapat menjalankan perintah",
            detail: format!("Sistem akan menjalankan \"{name}\" sebagai program atau skrip. Lanjutkan hanya jika Anda memercayai sumbernya."),
            open_label: "Tetap buka",
            cancel_label: "Batal",
        },
        "hi-IN" => ExecutableConfirmCopy {
            message: "इस फ़ाइल को खोलने से कमांड चल सकते हैं",
            detail: format!("सिस्टम \"{name}\" को प्रोग्राम या स्क्रिप्ट के रूप में चलाएगा। केवल तभी जारी रखें जब आपको इसके स्रोत पर भरोसा हो।"),
            open_label: "फिर भी खोलें",
            cancel_label: "रद्द करें",
        },
        "tr-TR" => ExecutableConfirmCopy {
            message: "Bu dosyayı açmak komut çalıştırabilir",
            detail: format!("Sistem \"{name}\" dosyasını bir program veya betik olarak çalıştıracak. Yalnızca kaynağına güveniyorsanız devam edin."),
            open_label: "Yine de aç",
            cancel_label: "İptal",
        },
        _ => ExecutableConfirmCopy {
            message: "Opening this file may run commands",
            detail: format!("The system will run \"{name}\" as a program or script. Continue only if you trust where it came from."),
            open_label: "Open anyway",
            cancel_label: "Cancel",
        },
    }
}

/// Opens a local file with the system default application. Executable-like files require an
/// explicit native confirmation; cancelling that prompt is reported as `cancelled: true`.
pub async fn open_external_file(app: &AppHandle, raw_path: &str) -> Result<Value, String> {
    let trimmed = raw_path.trim();
    if trimmed.is_empty() {
        return Ok(json!({ "success": false, "error": "empty path" }));
    }
    if trimmed.contains('\0') {
        return Ok(json!({ "success": false, "error": "path contains NUL byte" }));
    }
    let input = PathBuf::from(trimmed);
    if !input.exists() {
        return Ok(json!({ "success": false, "error": "path does not exist" }));
    }
    let target = resolve_target_path(&input);
    // Check directories too: macOS `.app` bundles and similar application bundles are
    // directories whose extension still triggers execution by the system opener.
    if is_executable_file_path(&input) || is_executable_file_path(&target) {
        let file_name = target
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| file_basename_any(trimmed).to_owned());
        let locale = app.state::<PlatformManager>().current_locale();
        let copy = executable_confirm_copy(&locale, &file_name);
        if !confirm_executable_open(app, &copy).await? {
            return Ok(json!({ "success": true, "cancelled": true }));
        }
    }
    match opener::open(target.as_os_str()) {
        Ok(()) => Ok(json!({ "success": true })),
        Err(error) => Ok(json!({ "success": false, "error": error.to_string() })),
    }
}

pub fn community_url(locale: &str) -> Option<&'static str> {
    if !is_supported_locale(locale) {
        return None;
    }
    match to_zh_or_en_locale(locale) {
        "zh-CN" => Some(DEFAULT_COMMUNITY_URL_ZH),
        _ => Some(DEFAULT_COMMUNITY_URL_EN),
    }
}

pub fn can_open_community(locale: &str) -> bool {
    community_url(locale).is_some_and(|url| validate_external_url(url).is_ok())
}

pub fn open_community(locale: &str) -> Result<(), String> {
    let url =
        community_url(locale).ok_or_else(|| format!("unsupported community locale: {locale}"))?;
    let validated = validate_external_url(url)?;
    open_external(&validated)
}

pub fn open_feedback(app: &AppHandle) -> Result<Value, String> {
    if DEFAULT_FEEDBACK_USE_EXTERNAL_FORM {
        let validated = validate_external_url(DEFAULT_FEEDBACK_URL)?;
        open_external(&validated)?;
        return Ok(Value::Null);
    }
    let state = app.state::<PlatformManager>();
    let listeners =
        crate::platform::emit_platform_event(app, &state, "onOpenFeedbackDialog", Value::Null);
    if listeners == 0 {
        return Err(
            "openFeedback failed: no onOpenFeedbackDialog listener is registered".to_owned(),
        );
    }
    Ok(Value::Null)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn external_url_whitelist_accepts_only_http_and_https() {
        assert_eq!(
            validate_external_url(" https://example.com/x?y=1#z ").unwrap(),
            "https://example.com/x?y=1#z"
        );
        assert_eq!(
            validate_external_url("HTTP://LOCALHOST:3000/").unwrap(),
            "HTTP://LOCALHOST:3000/"
        );
        assert_eq!(
            validate_external_url("https://例子.测试/path").unwrap(),
            "https://例子.测试/path"
        );

        for blocked in [
            "file:///C:/Windows/System32/calc.exe",
            "FILE:///etc/passwd",
            "javascript:alert(1)",
            "JavaScript:alert(1)",
            "data:text/html,<h1>x</h1>",
            "vbscript:msgbox(1)",
            "mailto:user@example.com",
            "ftp://example.com/a",
            "witcode://share/import",
            "https://example.com/a\nb",
            "https://example.com/\u{0000}",
            "https://",
            "//example.com/no-scheme",
            "example.com",
            "",
            "   ",
        ] {
            assert!(
                validate_external_url(blocked).is_err(),
                "expected {blocked:?} to be rejected"
            );
        }
        assert_eq!(
            validate_external_url("file:///tmp/a").unwrap_err(),
            "unsupported external URL scheme: file"
        );
        assert_eq!(
            validate_external_url("javascript:alert(1)").unwrap_err(),
            "unsupported external URL scheme: javascript"
        );
    }

    #[test]
    fn executable_extensions_match_upstream_platform_lists() {
        for name in [
            "C:\\Users\\a\\setup.exe",
            "C:\\Users\\a\\run.BAT",
            "/tmp/script.cmd",
            "link.lnk",
            "payload.ps1",
            "macro.vbs",
            "install.msi",
            "payload.exe.",
            "payload.exe   ",
            "payload.\u{FF45}\u{FF58}\u{FF45}",
            "payload\u{FF0E}EXE",
            r"\\server\share\tool.com",
        ] {
            assert!(
                is_executable_extension(name, "win32"),
                "expected {name} blocked"
            );
        }
        for name in [
            "a.txt",
            "a.rs",
            "C:\\Users\\a\\report.pdf",
            "exe",
            ".exe",
            "notes.js.txt",
        ] {
            assert!(
                !is_executable_extension(name, "win32"),
                "expected {name} allowed"
            );
        }

        for name in [
            "/Applications/Term.app",
            "/tmp/run.command",
            "/tmp/tool.terminal",
            "x.pkg",
            "workflow.workflow",
        ] {
            assert!(
                is_executable_extension(name, "darwin"),
                "expected {name} blocked"
            );
        }
        assert!(!is_executable_extension("/tmp/a.txt", "darwin"));

        for name in [
            "/tmp/a.desktop",
            "/tmp/script.sh",
            "/tmp/App.AppImage",
            "tool.run",
        ] {
            assert!(
                is_executable_extension(name, "linux"),
                "expected {name} blocked"
            );
        }
        assert!(!is_executable_extension("/tmp/script.py", "linux"));
        assert!(!is_executable_extension("x.exe", "linux"));
        assert!(!is_executable_extension("x.exe", "unknown-platform"));
    }

    #[test]
    fn executable_file_path_check_covers_existing_files() {
        let dir = std::env::temp_dir().join(format!("witcode-open-guard-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let text = dir.join("notes.txt");
        let executable = dir.join("tool.exe");
        std::fs::write(&text, "plain").unwrap();
        std::fs::write(&executable, "binary").unwrap();

        assert!(!is_executable_file_path(&text));
        assert!(is_executable_file_path(&executable));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn basename_and_confirm_copy_are_locale_aware() {
        assert_eq!(file_basename_any(r"C:\dir\file.exe"), "file.exe");
        assert_eq!(file_basename_any("/dir/sub/file.txt"), "file.txt");
        assert_eq!(file_basename_any("plain.bin"), "plain.bin");

        let zh = executable_confirm_copy("zh-CN", r"C:\tmp\evil.exe");
        assert_eq!(zh.message, "此文件打开后可能执行命令");
        assert!(zh.detail.contains("evil.exe"));
        assert_eq!(zh.open_label, "仍然打开");
        assert_eq!(zh.cancel_label, "取消");

        let en = executable_confirm_copy("en-US", "evil.exe");
        assert_eq!(en.message, "Opening this file may run commands");
        assert!(en.detail.contains("evil.exe"));
        assert_eq!(en.open_label, "Open anyway");
        assert_eq!(en.cancel_label, "Cancel");

        let fallback = executable_confirm_copy("fr-FR", "evil.exe");
        assert_eq!(fallback.message, "Opening this file may run commands");
    }

    #[test]
    fn embedded_help_urls_are_valid_https_and_follow_locale_mapping() {
        assert!(validate_external_url(DEFAULT_FEEDBACK_URL).is_ok());
        assert!(validate_external_url(DEFAULT_COMMUNITY_URL_ZH).is_ok());
        assert!(validate_external_url(DEFAULT_COMMUNITY_URL_EN).is_ok());
        const {
            assert!(!DEFAULT_FEEDBACK_USE_EXTERNAL_FORM);
        }

        assert_eq!(community_url("zh-CN"), Some(DEFAULT_COMMUNITY_URL_ZH));
        assert_eq!(community_url("ja-JP"), Some(DEFAULT_COMMUNITY_URL_EN));
        assert_eq!(community_url("en-US"), Some(DEFAULT_COMMUNITY_URL_EN));
        assert_eq!(community_url("fr-FR"), None);
        assert!(can_open_community("zh-CN"));
        assert!(can_open_community("en-US"));
        assert!(can_open_community("ja-JP"));
        assert!(!can_open_community("fr-FR"));

        let error = open_community("fr-FR").unwrap_err();
        assert!(error.contains("unsupported community locale"));
    }
}
