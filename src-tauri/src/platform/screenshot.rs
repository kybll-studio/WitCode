//! `captureWindowScreenshot`: native capture of the main window as a PNG.
//!
//! Windows renders the window through `PrintWindow` (falling back to a window-DC `BitBlt`) into
//! a 32bpp DIB and encodes the pixels with the local PNG encoder. Other platforms have no native
//! capture backend in this shell and return `null`, the contract's documented "no screenshot"
//! result, instead of fabricating image bytes.

use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::Value;

use crate::platform::png;

pub const WINDOW_SCREENSHOT_CONTENT_TYPE: &str = "image/png";

/// Upper bound on captured pixels; matches the PNG encoder budget.
pub const MAX_SCREENSHOT_PIXELS: u64 = 40_000_000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CapturedImage {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

pub fn screenshot_filename(unix_millis: u128) -> String {
    format!("witcode-screenshot-{unix_millis}.png")
}

fn current_unix_millis() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis())
        .unwrap_or(0)
}

/// Captures the main window. Returns `WindowScreenshotResult` on Windows and `null` elsewhere.
pub fn capture_window_screenshot(app: &tauri::AppHandle) -> Result<Value, String> {
    #[cfg(target_os = "windows")]
    {
        use base64::engine::general_purpose::STANDARD;
        use base64::Engine as _;
        use serde_json::json;
        use tauri::Manager;

        let window = app
            .get_webview_window("main")
            .ok_or_else(|| "failed to capture window: main window not found".to_owned())?;
        let hwnd = window
            .hwnd()
            .map_err(|error| format!("failed to resolve the main window handle: {error}"))?;
        let image = win_capture::capture_window(hwnd.0 as isize)?;
        let bytes = png::encode_png_rgba(image.width, image.height, &image.rgba)?;
        Ok(json!({
            "dataBase64": STANDARD.encode(&bytes),
            "filename": screenshot_filename(current_unix_millis()),
            "contentType": WINDOW_SCREENSHOT_CONTENT_TYPE,
            "size": bytes.len(),
        }))
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = app;
        Ok(Value::Null)
    }
}

#[cfg(target_os = "windows")]
mod win_capture {
    use super::{CapturedImage, MAX_SCREENSHOT_PIXELS};
    use crate::platform::win_gdi::{self, Hdc, RgbaDib, ScreenDc};

    type Bool = i32;
    type Hwnd = isize;

    const SRCCOPY: u32 = 0x00cc_0020;
    const CAPTUREBLT: u32 = 0x4000_0000;
    const PW_RENDERFULLCONTENT: u32 = 0x0000_0002;

    #[repr(C)]
    #[derive(Debug, Clone, Copy, Default)]
    struct Rect {
        left: i32,
        top: i32,
        right: i32,
        bottom: i32,
    }

    #[link(name = "user32")]
    extern "system" {
        fn GetWindowRect(hwnd: Hwnd, rect: *mut Rect) -> Bool;
        fn PrintWindow(hwnd: Hwnd, hdc: Hdc, flags: u32) -> Bool;
        fn GetDC(hwnd: Hwnd) -> Hdc;
        fn ReleaseDC(hwnd: Hwnd, hdc: Hdc) -> i32;
    }

    #[link(name = "gdi32")]
    extern "system" {
        fn BitBlt(
            dst: Hdc,
            x: i32,
            y: i32,
            width: i32,
            height: i32,
            src: Hdc,
            src_x: i32,
            src_y: i32,
            rop: u32,
        ) -> Bool;
    }

    /// Validates captured window dimensions against the pixel budget.
    pub(crate) fn normalize_capture_size(width: i32, height: i32) -> Result<(u32, u32), String> {
        if width <= 0 || height <= 0 {
            return Err(format!(
                "failed to capture window: invalid window size {width}x{height}"
            ));
        }
        let pixels = u64::from(width as u32) * u64::from(height as u32);
        if pixels > MAX_SCREENSHOT_PIXELS {
            return Err(format!(
                "failed to capture window: window is too large ({width}x{height})"
            ));
        }
        Ok((width as u32, height as u32))
    }

    fn window_size(hwnd: Hwnd) -> Result<(u32, u32), String> {
        let mut rect = Rect::default();
        // SAFETY: GetWindowRect writes the bounds of the live window into `rect`.
        if unsafe { GetWindowRect(hwnd, &mut rect) } == 0 {
            return Err("failed to capture window: unable to read window bounds".to_owned());
        }
        normalize_capture_size(rect.right - rect.left, rect.bottom - rect.top)
    }

    pub(super) fn capture_window(hwnd: Hwnd) -> Result<CapturedImage, String> {
        if hwnd == 0 {
            return Err("failed to capture window: invalid window handle".to_owned());
        }
        let (width, height) = window_size(hwnd)?;
        let screen = ScreenDc::new()?;
        let dib = RgbaDib::new(screen.handle(), width, height)?;

        // WebView2 content is only included when PrintWindow is asked to render the full
        // content; retry with flags=0 for sources that reject the newer flag.
        // SAFETY: both handles are valid and the DIB is large enough for the window size.
        let mut captured = unsafe { PrintWindow(hwnd, dib.dc(), PW_RENDERFULLCONTENT) };
        if captured == 0 {
            captured = unsafe { PrintWindow(hwnd, dib.dc(), 0) };
        }
        if captured == 0 {
            // SAFETY: GetDC returns a temporary window DC released below.
            let window_dc = unsafe { GetDC(hwnd) };
            if window_dc == 0 {
                return Err("failed to capture window: no window device context".to_owned());
            }
            // SAFETY: BitBlt copies the visible window pixels into the memory DIB.
            let copied = unsafe {
                BitBlt(
                    dib.dc(),
                    0,
                    0,
                    width as i32,
                    height as i32,
                    window_dc,
                    0,
                    0,
                    SRCCOPY | CAPTUREBLT,
                )
            };
            // SAFETY: the DC was acquired from GetDC above.
            unsafe {
                ReleaseDC(hwnd, window_dc);
            }
            if copied == 0 {
                return Err("failed to capture window pixels".to_owned());
            }
        }

        let rgba = win_gdi::force_opaque(dib.to_rgba());
        Ok(CapturedImage {
            width,
            height,
            rgba,
        })
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn capture_size_validation_rejects_invalid_and_huge_windows() {
            assert_eq!(normalize_capture_size(800, 600).unwrap(), (800, 600));
            assert!(normalize_capture_size(0, 10).is_err());
            assert!(normalize_capture_size(10, 0).is_err());
            assert!(normalize_capture_size(-4, 10).is_err());
            assert!(normalize_capture_size(100_000, 100_000).is_err());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn screenshot_filenames_are_stable_png_names() {
        assert_eq!(
            screenshot_filename(1_700_000_000_123),
            "witcode-screenshot-1700000000123.png"
        );
        assert!(current_unix_millis() > 0);
    }
}
