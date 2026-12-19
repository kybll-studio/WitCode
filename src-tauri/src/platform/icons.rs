//! `getApplicationIcon`: resolves real OS application icons from
//! `ApplicationIconLocator`s.
//!
//! Windows resolves `windows-executable-path` locators through the shell icon cache
//! (`SHGetFileInfoW`) drawn into a 32bpp DIB and encoded as PNG. Other locator kinds and
//! platforms have no native resolver in this shell and return `null` (the contract's
//! documented "no icon" result) instead of fabricating an icon.

use serde_json::Value;

/// Upper bound on locators considered for one request.
pub const MAX_ICON_LOCATORS: usize = 8;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApplicationIconLocator {
    DarwinBundleId(String),
    WindowsExecutablePath(String),
    WindowsAumid(String),
}

/// Parses the contract's `string | ApplicationIconRequest` argument.
///
/// A bare string is the legacy bundle-id form; Windows absolute `.exe` strings are treated as
/// executable-path locators so Windows callers of that form still resolve a real icon.
pub fn parse_application_icon_request(
    value: &Value,
) -> Result<Vec<ApplicationIconLocator>, String> {
    match value {
        Value::String(raw) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                return Err(
                    "invalid arguments for getApplicationIcon: locator must not be empty"
                        .to_owned(),
                );
            }
            if looks_like_windows_executable_path(trimmed) {
                Ok(vec![ApplicationIconLocator::WindowsExecutablePath(
                    trimmed.to_owned(),
                )])
            } else {
                Ok(vec![ApplicationIconLocator::DarwinBundleId(
                    trimmed.to_owned(),
                )])
            }
        }
        Value::Object(map) => {
            let Some(Value::Array(items)) = map.get("locators") else {
                return Err(
                    "invalid arguments for getApplicationIcon: locators must be an array"
                        .to_owned(),
                );
            };
            if items.len() > MAX_ICON_LOCATORS {
                return Err(format!(
                    "invalid arguments for getApplicationIcon: at most {MAX_ICON_LOCATORS} locators are accepted"
                ));
            }
            let mut locators = Vec::with_capacity(items.len());
            for item in items {
                let Value::Object(entry) = item else {
                    return Err(
                        "invalid arguments for getApplicationIcon: locator must be an object"
                            .to_owned(),
                    );
                };
                let kind = entry
                    .get("kind")
                    .and_then(Value::as_str)
                    .ok_or_else(|| {
                        "invalid arguments for getApplicationIcon: locator kind must be a string"
                            .to_owned()
                    })?;
                let locator_value = entry
                    .get("value")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|text| !text.is_empty())
                    .ok_or_else(|| {
                        "invalid arguments for getApplicationIcon: locator value must be a non-empty string"
                            .to_owned()
                    })?;
                let locator = match kind {
                    "darwin-bundle-id" => {
                        ApplicationIconLocator::DarwinBundleId(locator_value.to_owned())
                    }
                    "windows-executable-path" => {
                        ApplicationIconLocator::WindowsExecutablePath(locator_value.to_owned())
                    }
                    "windows-aumid" => {
                        ApplicationIconLocator::WindowsAumid(locator_value.to_owned())
                    }
                    other => {
                        return Err(format!(
                            "invalid arguments for getApplicationIcon: unsupported locator kind: {other}"
                        ));
                    }
                };
                locators.push(locator);
            }
            Ok(locators)
        }
        _ => Err(
            "invalid arguments for getApplicationIcon: expected a bundle id string or a { locators } request"
                .to_owned(),
        ),
    }
}

/// `C:\dir\app.exe`-style local absolute paths (drive letter, no UNC/network paths).
pub(crate) fn looks_like_windows_executable_path(raw: &str) -> bool {
    let bytes = raw.as_bytes();
    bytes.len() > 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && (bytes[2] == b'\\' || bytes[2] == b'/')
        && !raw.chars().any(char::is_control)
        && raw.to_ascii_lowercase().ends_with(".exe")
}

/// Resolves an icon for the first locator that yields one. Returns `null` when no locator can
/// be resolved (unsupported kind, missing file, extraction failure).
pub fn get_application_icon(locators: &[ApplicationIconLocator]) -> Result<Value, String> {
    #[cfg(target_os = "windows")]
    {
        use serde_json::json;

        if let Some(icon_data_url) = win_icons::resolve_icon(locators) {
            return Ok(json!({ "iconDataUrl": icon_data_url }));
        }
        Ok(Value::Null)
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = locators;
        Ok(Value::Null)
    }
}

#[cfg(target_os = "windows")]
mod win_icons {
    use std::ffi::c_void;
    use std::path::PathBuf;

    use base64::engine::general_purpose::STANDARD;
    use base64::Engine as _;

    use crate::platform::open::strip_windows_verbatim_prefix;
    use crate::platform::png;
    use crate::platform::screenshot::CapturedImage;
    use crate::platform::win_gdi::{ensure_icon_alpha, Hbitmap, RgbaDib, ScreenDc};

    use super::{looks_like_windows_executable_path, ApplicationIconLocator};

    type Hicon = isize;

    const SHGFI_ICON: u32 = 0x0000_0100;
    const SHGFI_LARGEICON: u32 = 0x0000_0000;
    const DI_NORMAL: u32 = 0x0000_0003;
    const ICON_SIZE_FALLBACK: u32 = 32;
    const ICON_SIZE_LIMIT: i32 = 512;

    #[repr(C)]
    struct ShFileInfo {
        h_icon: Hicon,
        i_icon: i32,
        attributes: u32,
        display_name: [u16; 260],
        type_name: [u16; 80],
    }

    #[repr(C)]
    #[derive(Default)]
    struct IconInfo {
        f_icon: i32,
        x_hotspot: u32,
        y_hotspot: u32,
        hbm_mask: Hbitmap,
        hbm_color: Hbitmap,
    }

    #[repr(C)]
    #[derive(Default)]
    struct Bitmap {
        bm_type: i32,
        bm_width: i32,
        bm_height: i32,
        bm_width_bytes: i32,
        bm_planes: u16,
        bm_bits_pixel: u16,
        bm_bits: *mut c_void,
    }

    #[link(name = "shell32")]
    extern "system" {
        fn SHGetFileInfoW(
            path: *const u16,
            file_attributes: u32,
            file_info: *mut ShFileInfo,
            file_info_size: u32,
            flags: u32,
        ) -> usize;
    }

    #[link(name = "user32")]
    extern "system" {
        fn GetIconInfo(icon: Hicon, info: *mut IconInfo) -> i32;
        fn DrawIconEx(
            hdc: isize,
            x: i32,
            y: i32,
            icon: Hicon,
            width: i32,
            height: i32,
            step_if_ani_cur: u32,
            flicker_free_brush: isize,
            flags: u32,
        ) -> i32;
        fn DestroyIcon(icon: Hicon) -> i32;
    }

    #[link(name = "gdi32")]
    extern "system" {
        fn GetObjectW(object: isize, size: i32, target: *mut c_void) -> i32;
        fn DeleteObject(object: isize) -> i32;
    }

    fn wide(text: &str) -> Vec<u16> {
        text.encode_utf16().chain(std::iter::once(0)).collect()
    }

    pub(super) fn resolve_icon(locators: &[ApplicationIconLocator]) -> Option<String> {
        for locator in locators {
            if let ApplicationIconLocator::WindowsExecutablePath(path) = locator {
                if let Some(icon) = icon_for_path(path) {
                    return Some(icon);
                }
            }
        }
        None
    }

    fn icon_for_path(raw: &str) -> Option<String> {
        if !looks_like_windows_executable_path(raw) {
            return None;
        }
        let path = strip_windows_verbatim_prefix(PathBuf::from(raw));
        if !path.is_file() {
            return None;
        }
        let wide_path = wide(&path.to_string_lossy());
        // SAFETY: SHGetFileInfoW reads the file's icon; `info` is a correctly sized SHFILEINFOW.
        let mut info: ShFileInfo = unsafe { std::mem::zeroed() };
        let ok = unsafe {
            SHGetFileInfoW(
                wide_path.as_ptr(),
                0,
                &mut info,
                std::mem::size_of::<ShFileInfo>() as u32,
                SHGFI_ICON | SHGFI_LARGEICON,
            )
        };
        if ok == 0 || info.h_icon == 0 {
            return None;
        }
        let image = draw_icon(info.h_icon);
        // SAFETY: the handle was returned by SHGetFileInfoW and is released exactly once.
        unsafe {
            DestroyIcon(info.h_icon);
        }
        let image = image?;
        let bytes = png::encode_png_rgba(image.width, image.height, &image.rgba).ok()?;
        Some(format!("data:image/png;base64,{}", STANDARD.encode(bytes)))
    }

    fn icon_dimensions(icon: Hicon) -> (u32, u32) {
        let fallback = (ICON_SIZE_FALLBACK, ICON_SIZE_FALLBACK);
        // SAFETY: GetIconInfo fills the supplied ICONINFO for a valid icon handle.
        let mut info = IconInfo::default();
        let ok = unsafe { GetIconInfo(icon, &mut info) };
        if ok == 0 {
            return fallback;
        }
        let handle = if info.hbm_color != 0 {
            info.hbm_color
        } else {
            info.hbm_mask
        };
        let mut dimensions = fallback;
        if handle != 0 {
            // SAFETY: GetObjectW writes a BITMAP for a bitmap handle into the sized struct.
            let mut bitmap = Bitmap::default();
            let got = unsafe {
                GetObjectW(
                    handle,
                    std::mem::size_of::<Bitmap>() as i32,
                    (&mut bitmap as *mut Bitmap).cast(),
                )
            };
            if got != 0 && bitmap.bm_width > 0 && bitmap.bm_height > 0 {
                dimensions = (bitmap.bm_width as u32, bitmap.bm_height as u32);
            }
        }
        // SAFETY: both bitmap handles are owned copies returned by GetIconInfo.
        unsafe {
            if info.hbm_mask != 0 {
                DeleteObject(info.hbm_mask);
            }
            if info.hbm_color != 0 {
                DeleteObject(info.hbm_color);
            }
        }
        let clamp = |value: u32| value.clamp(1, ICON_SIZE_LIMIT as u32);
        (clamp(dimensions.0), clamp(dimensions.1))
    }

    fn draw_icon(icon: Hicon) -> Option<CapturedImage> {
        let (width, height) = icon_dimensions(icon);
        let screen = ScreenDc::new().ok()?;
        let dib = RgbaDib::new(screen.handle(), width, height).ok()?;
        // SAFETY: drawing a valid icon into a memory DC sized for the icon does not execute
        // anything; DrawIconEx only reads the icon image.
        let drawn = unsafe {
            DrawIconEx(
                dib.dc(),
                0,
                0,
                icon,
                width as i32,
                height as i32,
                0,
                0,
                DI_NORMAL,
            )
        };
        if drawn == 0 {
            return None;
        }
        Some(CapturedImage {
            width,
            height,
            rgba: ensure_icon_alpha(dib.to_rgba()),
        })
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn icon_requests_accept_strings_and_locator_objects() {
        assert_eq!(
            parse_application_icon_request(&json!("com.apple.Safari")).unwrap(),
            vec![ApplicationIconLocator::DarwinBundleId(
                "com.apple.Safari".to_owned()
            )]
        );
        assert_eq!(
            parse_application_icon_request(&json!("C:\\Apps\\Code.exe")).unwrap(),
            vec![ApplicationIconLocator::WindowsExecutablePath(
                "C:\\Apps\\Code.exe".to_owned()
            )]
        );
        assert_eq!(
            parse_application_icon_request(&json!({
                "locators": [
                    { "kind": "darwin-bundle-id", "value": "com.apple.Safari" },
                    { "kind": "windows-aumid", "value": "Microsoft.WindowsCalculator" },
                    { "kind": "windows-executable-path", "value": "C:\\Tools\\a.exe" }
                ]
            }))
            .unwrap(),
            vec![
                ApplicationIconLocator::DarwinBundleId("com.apple.Safari".to_owned()),
                ApplicationIconLocator::WindowsAumid("Microsoft.WindowsCalculator".to_owned()),
                ApplicationIconLocator::WindowsExecutablePath("C:\\Tools\\a.exe".to_owned()),
            ]
        );
    }

    #[test]
    fn icon_request_validation_rejects_bad_shapes() {
        assert!(parse_application_icon_request(&json!("  ")).is_err());
        assert!(parse_application_icon_request(&json!(42)).is_err());
        assert!(parse_application_icon_request(&json!({})).is_err());
        assert!(parse_application_icon_request(&json!({ "locators": "bad" })).is_err());
        assert!(parse_application_icon_request(&json!({ "locators": [42] })).is_err());
        assert!(parse_application_icon_request(
            &json!({ "locators": [{ "kind": "bogus", "value": "x" }] })
        )
        .is_err());
        assert!(parse_application_icon_request(
            &json!({ "locators": [{ "kind": "darwin-bundle-id" }] })
        )
        .is_err());
        assert!(parse_application_icon_request(
            &json!({ "locators": [{ "kind": "darwin-bundle-id", "value": " " }] })
        )
        .is_err());
        let too_many = json!({
            "locators": (0..9)
                .map(|index| json!({ "kind": "darwin-bundle-id", "value": format!("id-{index}") }))
                .collect::<Vec<_>>()
        });
        assert!(parse_application_icon_request(&too_many).is_err());
        assert!(parse_application_icon_request(&json!({ "locators": [] })).is_ok());
    }

    #[test]
    fn windows_path_detection_is_strict() {
        assert!(looks_like_windows_executable_path("C:\\Apps\\a.exe"));
        assert!(looks_like_windows_executable_path("d:/tools/A.EXE"));
        assert!(!looks_like_windows_executable_path("C:\\Apps\\a.dll"));
        assert!(!looks_like_windows_executable_path(
            "\\\\server\\share\\a.exe"
        ));
        assert!(!looks_like_windows_executable_path("C:a.exe"));
        assert!(!looks_like_windows_executable_path("com.apple.Safari"));
        assert!(!looks_like_windows_executable_path("C:\\bad\npath.exe"));
    }

    #[test]
    fn unresolvable_icon_locators_return_null() {
        // Bundle ids and AUMIDs have no native resolver in this shell; returning `null` keeps
        // the caller's fallback icon instead of inventing one.
        assert_eq!(
            get_application_icon(&[ApplicationIconLocator::DarwinBundleId(
                "com.example.app".to_owned()
            )])
            .unwrap(),
            Value::Null
        );
        assert_eq!(
            get_application_icon(&[ApplicationIconLocator::WindowsAumid(
                "Microsoft.WindowsCalculator".to_owned()
            )])
            .unwrap(),
            Value::Null
        );
        assert_eq!(
            get_application_icon(&[ApplicationIconLocator::WindowsExecutablePath(
                "relative\\app.exe".to_owned()
            )])
            .unwrap(),
            Value::Null
        );
        assert_eq!(get_application_icon(&[]).unwrap(), Value::Null);
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn shell_icon_extraction_encodes_a_png_data_url() {
        let system_root = std::env::var("SystemRoot").unwrap_or_else(|_| "C:\\Windows".to_owned());
        let executable = std::path::Path::new(&system_root)
            .join("System32")
            .join("cmd.exe");
        let icon = get_application_icon(&[ApplicationIconLocator::WindowsExecutablePath(
            executable.to_string_lossy().into_owned(),
        )])
        .unwrap();
        let data_url = icon
            .get("iconDataUrl")
            .and_then(Value::as_str)
            .expect("cmd.exe should yield an extracted icon");
        assert!(data_url.starts_with("data:image/png;base64,"));
        assert!(data_url.len() > 100);
    }
}
