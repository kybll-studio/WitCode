//! Win32 clipboard writer used by the S5 `openBrowserExtensionsPage` method.
//!
//! Windows cannot open `chrome://` / `edge://` URLs through the shell; matching the upstream
//! desktop app this bridge copies the extensions page URL to the clipboard and reports `copied`.

/// Writes `text` to the system clipboard as `CF_UNICODETEXT`.
pub(super) fn set_clipboard_text(text: &str) -> Result<(), String> {
    #[cfg(windows)]
    {
        windows_impl::set_clipboard_text(text)
    }
    #[cfg(not(windows))]
    {
        let _ = text;
        Err("clipboard is only supported on Windows".to_owned())
    }
}

#[cfg(windows)]
mod windows_impl {
    use std::sync::Mutex;

    use windows::Win32::Foundation::{GlobalFree, HANDLE};
    use windows::Win32::System::DataExchange::{
        CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData,
    };
    use windows::Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE};

    /// `CF_UNICODETEXT` (winuser.h); kept as a plain integer so the clipboard module does not need
    /// the Win32 OLE feature.
    const CF_UNICODETEXT_U32: u32 = 13;

    /// The Win32 clipboard is process-global; serialize our own writers.
    static CLIPBOARD_LOCK: Mutex<()> = Mutex::new(());

    struct ClipboardCloseGuard;

    impl Drop for ClipboardCloseGuard {
        fn drop(&mut self) {
            unsafe {
                let _ = CloseClipboard();
            }
        }
    }

    pub(super) fn set_clipboard_text(text: &str) -> Result<(), String> {
        // Reject embedded NULs: the clipboard format is NUL-terminated UTF-16.
        if text.contains('\0') {
            return Err("clipboard text contains NUL byte".to_owned());
        }
        let wide: Vec<u16> = text.encode_utf16().chain(std::iter::once(0)).collect();
        let byte_len = wide
            .len()
            .checked_mul(std::mem::size_of::<u16>())
            .ok_or_else(|| "clipboard text is too large".to_owned())?;
        let _guard = CLIPBOARD_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        unsafe {
            OpenClipboard(None).map_err(|error| format!("OpenClipboard failed: {error}"))?;
            let _close_guard = ClipboardCloseGuard;
            EmptyClipboard().map_err(|error| format!("EmptyClipboard failed: {error}"))?;
            let hmem = GlobalAlloc(GMEM_MOVEABLE, byte_len)
                .map_err(|error| format!("GlobalAlloc failed: {error}"))?;
            let ptr = GlobalLock(hmem);
            if ptr.is_null() {
                let _ = GlobalFree(Some(hmem));
                return Err("GlobalLock failed".to_owned());
            }
            std::ptr::copy_nonoverlapping(wide.as_ptr().cast::<std::ffi::c_void>(), ptr, byte_len);
            if let Err(error) = GlobalUnlock(hmem) {
                let _ = GlobalFree(Some(hmem));
                return Err(format!("GlobalUnlock failed: {error}"));
            }
            // On success the clipboard owns the HGLOBAL; do not free it.
            if let Err(error) = SetClipboardData(CF_UNICODETEXT_U32, Some(HANDLE(hmem.0))) {
                let _ = GlobalFree(Some(hmem));
                return Err(format!("SetClipboardData failed: {error}"));
            }
        }
        Ok(())
    }
}
