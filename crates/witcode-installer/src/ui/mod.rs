//! Shared Win32 UI plumbing for the setup wizard and uninstaller windows.
//!
//! Everything is plain Win32 (no WebView2, no HTML, no external fonts): standard
//! STATIC / EDIT / BUTTON controls, `msctls_progress32` with marquee mode, and
//! a classic `GetMessageW` loop that routes keyboard navigation through
//! `IsDialogMessageW` (Tab, Enter -> IDOK, Esc -> IDCANCEL).

#![allow(clippy::upper_case_acronyms)]
#![allow(clippy::not_unsafe_ptr_arg_deref)]
#![allow(clippy::missing_safety_doc)]

pub mod setup;
pub mod uninstall;

use crate::sys::{from_wide, to_wide};
use std::ffi::c_void;
use std::mem::size_of;
use std::ptr;

use windows_sys::Win32::Foundation::{GetLastError, HWND, LPARAM, LRESULT, WPARAM};
use windows_sys::Win32::Graphics::Gdi::{
    CreateFontW, DeleteObject, GetSysColorBrush, SetBkMode, SetTextColor, UpdateWindow,
    COLOR_WINDOW, FW_BOLD, FW_NORMAL, FW_SEMIBOLD, HFONT,
};
use windows_sys::Win32::System::Com::{CoInitializeEx, CoTaskMemFree, COINIT_APARTMENTTHREADED};
use windows_sys::Win32::UI::Controls::{
    InitCommonControlsEx, ICC_PROGRESS_CLASS, ICC_STANDARD_CLASSES, INITCOMMONCONTROLSEX,
};
use windows_sys::Win32::UI::HiDpi::{
    GetDpiForSystem, GetDpiForWindow, SetProcessDpiAwarenessContext,
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::SetFocus;
use windows_sys::Win32::UI::Shell::{
    SHBrowseForFolderW, SHGetPathFromIDListW, BIF_EDITBOX, BIF_NEWDIALOGSTYLE,
    BIF_RETURNONLYFSDIRS, BROWSEINFOW,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    AdjustWindowRectEx, CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW,
    GetDesktopWindow, GetMessageW, GetSystemMetrics, GetWindowLongPtrW, GetWindowTextLengthW,
    GetWindowTextW, GetWindowThreadProcessId, IsDialogMessageW, LoadCursorW, LoadIconW,
    PostMessageW, PostQuitMessage, RegisterClassExW, SendMessageW, SetWindowLongPtrW, SetWindowPos,
    SetWindowTextW, ShowWindow, TranslateMessage, CREATESTRUCTW, CS_HREDRAW, CS_VREDRAW,
    GWLP_USERDATA, MSG, SM_CXSCREEN, SM_CYSCREEN, SWP_NOACTIVATE, SWP_NOZORDER, SW_HIDE, SW_SHOW,
    WM_APP, WM_CLOSE, WM_COMMAND, WM_CREATE, WM_CTLCOLORSTATIC, WM_DESTROY, WM_DPICHANGED,
    WM_NCCREATE, WM_SETFONT, WNDCLASSEXW, WS_CAPTION, WS_CLIPCHILDREN, WS_EX_APPWINDOW,
    WS_EX_CONTROLPARENT, WS_OVERLAPPED, WS_SYSMENU,
};

// Custom cross-thread messages: wParam = stage index, lParam = boxed result.
pub const WM_APP_STAGE: u32 = WM_APP + 1;
pub const WM_APP_DONE: u32 = WM_APP + 2;

// Message / control constants not all exported by windows-sys with our features.
pub const BM_GETCHECK: u32 = 0x00F0;
pub const BM_SETCHECK: u32 = 0x00F1;
pub const BST_CHECKED: usize = 1;
pub const BST_UNCHECKED: usize = 0;
pub const EM_SETSEL: u32 = 0x00B1;
pub const TBM_SETPOS: u32 = 0x0400;
pub const COLOR_ERROR_TEXT: u32 = 0x0000_00C0; // RGB(192, 0, 0)

const IDI_APPLICATION_RES: usize = 32512;
const IDC_ARROW_RES: usize = 32512;
const ICON_RESOURCE_ID: usize = 1;

/// Prepares DPI awareness, COM (for the shell folder picker) and common
/// controls. Call once before creating a GUI window.
pub fn prepare_process() {
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        let _ = CoInitializeEx(ptr::null(), COINIT_APARTMENTTHREADED as u32);
        let icc = INITCOMMONCONTROLSEX {
            dwSize: size_of::<INITCOMMONCONTROLSEX>() as u32,
            dwICC: ICC_PROGRESS_CLASS | ICC_STANDARD_CLASSES,
        };
        let _ = InitCommonControlsEx(&icc);
    }
}

/// Scale factor helper: logical 96-DPI pixels -> physical pixels.
pub fn scale(dpi: u32, logical: i32) -> i32 {
    ((logical as f32) * (dpi.max(48) as f32) / 96.0).round() as i32
}

/// Font set used by both wizards.
#[derive(Clone, Copy)]
pub struct UiFonts {
    pub normal: HFONT,
    pub bold: HFONT,
    pub heading: HFONT,
    pub subheading: HFONT,
}

impl UiFonts {
    pub fn none() -> Self {
        Self {
            normal: ptr::null_mut(),
            bold: ptr::null_mut(),
            heading: ptr::null_mut(),
            subheading: ptr::null_mut(),
        }
    }

    pub fn create(dpi: u32) -> Self {
        Self {
            normal: create_font(dpi, 13.0, FW_NORMAL as i32),
            bold: create_font(dpi, 13.0, FW_BOLD as i32),
            heading: create_font(dpi, 24.0, FW_SEMIBOLD as i32),
            subheading: create_font(dpi, 18.0, FW_SEMIBOLD as i32),
        }
    }

    pub fn destroy(&self) {
        unsafe {
            for font in [self.normal, self.bold, self.heading, self.subheading] {
                if !font.is_null() {
                    DeleteObject(font as _);
                }
            }
        }
    }
}

fn create_font(dpi: u32, logical_px: f32, weight: i32) -> HFONT {
    let px = (logical_px * dpi.max(48) as f32 / 96.0).round().max(1.0) as i32;
    let face = to_wide("Microsoft YaHei UI");
    unsafe {
        CreateFontW(
            -px,
            0,
            0,
            0,
            weight,
            0,
            0,
            0,
            1, // DEFAULT_CHARSET
            0, // OUT_DEFAULT_PRECIS
            0, // CLIP_DEFAULT_PRECIS
            5, // CLEARTYPE_QUALITY
            0, // DEFAULT_PITCH | FF_DONTCARE
            face.as_ptr(),
        )
    }
}

/// Sends WM_SETFONT to a control.
pub fn set_font(control: HWND, font: HFONT) {
    if control.is_null() || font.is_null() {
        return;
    }
    unsafe {
        SendMessageW(control, WM_SETFONT, font as usize, 1);
    }
}

/// Registers a window class with the embedded WitCode icon (resource id 1),
/// falling back to the system application icon when no resource exists.
pub fn register_window_class(
    name: &str,
    wndproc: unsafe extern "system" fn(HWND, u32, WPARAM, LPARAM) -> LRESULT,
) -> Result<(), String> {
    unsafe {
        let hinst = windows_sys::Win32::System::LibraryLoader::GetModuleHandleW(ptr::null());
        let mut icon = LoadIconW(hinst, ICON_RESOURCE_ID as *const u16);
        if icon.is_null() {
            icon = LoadIconW(ptr::null_mut(), IDI_APPLICATION_RES as *const u16);
        }
        let cursor = LoadCursorW(ptr::null_mut(), IDC_ARROW_RES as *const u16);
        let name_w = to_wide(name);
        let mut wc: WNDCLASSEXW = std::mem::zeroed();
        wc.cbSize = size_of::<WNDCLASSEXW>() as u32;
        wc.style = CS_HREDRAW | CS_VREDRAW;
        wc.lpfnWndProc = Some(wndproc);
        wc.hInstance = hinst;
        wc.hIcon = icon;
        wc.hIconSm = icon;
        wc.hCursor = cursor;
        wc.hbrBackground = GetSysColorBrush(COLOR_WINDOW);
        wc.lpszClassName = name_w.as_ptr();
        if RegisterClassExW(&wc) == 0 {
            let err = GetLastError();
            // ERROR_CLASS_ALREADY_EXISTS (1410) is fine.
            if err != 1410 {
                return Err(format!("RegisterClassExW 失败（错误代码 {err}）"));
            }
        }
        Ok(())
    }
}

/// Creates the top-level fixed-size wizard window (client size in logical
/// pixels, centered on the primary screen).
pub fn create_main_window(
    class_name: &str,
    title: &str,
    client_w_logical: i32,
    client_h_logical: i32,
    state: *mut c_void,
) -> Result<HWND, String> {
    unsafe {
        let hinst = windows_sys::Win32::System::LibraryLoader::GetModuleHandleW(ptr::null());
        let style = WS_OVERLAPPED | WS_CAPTION | WS_SYSMENU | WS_CLIPCHILDREN;
        let ex_style = WS_EX_APPWINDOW | WS_EX_CONTROLPARENT;
        // GetDpiForSystem reports the logon/system DPI (often 96) even when the
        // monitor runs at 125%/150%; use the desktop window's effective DPI for
        // the initial size. The exact size is re-applied after creation below.
        let dpi = {
            let d = GetDpiForWindow(GetDesktopWindow());
            if d == 0 {
                let s = GetDpiForSystem();
                if s == 0 {
                    96
                } else {
                    s
                }
            } else {
                d
            }
        };
        let mut rect = windows_sys::Win32::Foundation::RECT {
            left: 0,
            top: 0,
            right: scale(dpi, client_w_logical),
            bottom: scale(dpi, client_h_logical),
        };
        AdjustWindowRectEx(&mut rect, style, 0, ex_style);
        let w = rect.right - rect.left;
        let h = rect.bottom - rect.top;
        let screen_w = GetSystemMetrics(SM_CXSCREEN);
        let screen_h = GetSystemMetrics(SM_CYSCREEN);
        let x = ((screen_w - w) / 2).max(0);
        let y = ((screen_h - h) / 2).max(0);
        let class_w = to_wide(class_name);
        let title_w = to_wide(title);
        let hwnd = CreateWindowExW(
            ex_style,
            class_w.as_ptr(),
            title_w.as_ptr(),
            style,
            x,
            y,
            w,
            h,
            ptr::null_mut(),
            ptr::null_mut(),
            hinst,
            state as *const c_void,
        );
        if hwnd.is_null() {
            return Err(format!("创建窗口失败（错误代码 {}）", GetLastError()));
        }
        // WM_CREATE has now built the controls using GetDpiForWindow(hwnd).
        // Re-fit the outer rectangle to the requested logical client size at
        // that actual monitor DPI and center it.
        let actual_dpi = dpi_of(hwnd);
        let mut client_rect = windows_sys::Win32::Foundation::RECT {
            left: 0,
            top: 0,
            right: scale(actual_dpi, client_w_logical),
            bottom: scale(actual_dpi, client_h_logical),
        };
        AdjustWindowRectEx(&mut client_rect, style, 0, ex_style);
        let fit_w = client_rect.right - client_rect.left;
        let fit_h = client_rect.bottom - client_rect.top;
        let screen_w = GetSystemMetrics(SM_CXSCREEN);
        let screen_h = GetSystemMetrics(SM_CYSCREEN);
        let fit_x = ((screen_w - fit_w) / 2).max(0);
        let fit_y = ((screen_h - fit_h) / 2).max(0);
        SetWindowPos(
            hwnd,
            ptr::null_mut(),
            fit_x,
            fit_y,
            fit_w,
            fit_h,
            SWP_NOZORDER | SWP_NOACTIVATE,
        );
        Ok(hwnd)
    }
}

/// Standard message loop. Returns the exit code passed to `PostQuitMessage`.
pub fn run_message_loop(hwnd: HWND) -> i32 {
    unsafe {
        let mut msg: MSG = std::mem::zeroed();
        loop {
            let ret = GetMessageW(&mut msg, ptr::null_mut(), 0, 0);
            if ret == 0 {
                return msg.wParam as i32;
            }
            if ret == -1 {
                return 1;
            }
            if IsDialogMessageW(hwnd, &msg) == 0 {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
    }
}

/// Shows and paints the window after WM_CREATE has built the controls.
pub fn show_main_window(hwnd: HWND) {
    unsafe {
        ShowWindow(hwnd, SW_SHOW);
        UpdateWindow(hwnd);
    }
}

/// Common WM_NCCREATE handling: stores lpCreateParams in GWLP_USERDATA.
pub unsafe fn save_state_on_nc_create(hwnd: HWND, msg: u32, lparam: LPARAM) {
    if msg == WM_NCCREATE {
        let cs = &*(lparam as *const CREATESTRUCTW);
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, cs.lpCreateParams as isize);
    }
}

/// Loads the state pointer stored in GWLP_USERDATA.
pub unsafe fn load_state<T>(hwnd: HWND) -> *mut T {
    GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut T
}

/// Default handler helper for unmatched messages.
pub unsafe fn default_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    DefWindowProcW(hwnd, msg, wparam, lparam)
}

/// Current window DPI (falls back to 96).
pub fn dpi_of(hwnd: HWND) -> u32 {
    let dpi = unsafe { GetDpiForWindow(hwnd) };
    if dpi == 0 {
        96
    } else {
        dpi
    }
}

/// Handles WM_DPICHANGED: resizes to the suggested rectangle and returns the
/// new DPI for re-layout.
pub fn handle_dpi_changed(hwnd: HWND, wparam: WPARAM, lparam: LPARAM) -> u32 {
    unsafe {
        let new_dpi = ((wparam >> 16) & 0xFFFF) as u32;
        let rect_ptr = lparam as *const windows_sys::Win32::Foundation::RECT;
        if !rect_ptr.is_null() {
            let r = *rect_ptr;
            SetWindowPos(
                hwnd,
                ptr::null_mut(),
                r.left,
                r.top,
                r.right - r.left,
                r.bottom - r.top,
                SWP_NOZORDER | SWP_NOACTIVATE,
            );
        }
        if new_dpi == 0 {
            96
        } else {
            new_dpi
        }
    }
}

/// Creates a child control (STATIC / EDIT / BUTTON / msctls_progress32).
pub fn create_control(
    parent: HWND,
    class: &str,
    text: &str,
    style: u32,
    ex_style: u32,
    id: usize,
) -> HWND {
    unsafe {
        let hinst = windows_sys::Win32::System::LibraryLoader::GetModuleHandleW(ptr::null());
        let class_w = to_wide(class);
        let text_w = to_wide(text);
        CreateWindowExW(
            ex_style,
            class_w.as_ptr(),
            text_w.as_ptr(),
            style,
            0,
            0,
            0,
            0,
            parent,
            id as *mut c_void,
            hinst,
            ptr::null(),
        )
    }
}

/// Positions a child control using logical wizard coordinates.
pub fn place(control: HWND, dpi: u32, x: i32, y: i32, w: i32, h: i32) {
    if control.is_null() {
        return;
    }
    unsafe {
        SetWindowPos(
            control,
            ptr::null_mut(),
            scale(dpi, x),
            scale(dpi, y),
            scale(dpi, w),
            scale(dpi, h),
            SWP_NOZORDER | SWP_NOACTIVATE,
        );
    }
}

pub fn show_control(control: HWND, visible: bool) {
    if control.is_null() {
        return;
    }
    unsafe {
        ShowWindow(control, if visible { SW_SHOW } else { SW_HIDE });
    }
}

pub fn set_control_text(control: HWND, text: &str) {
    if control.is_null() {
        return;
    }
    let w = to_wide(text);
    unsafe {
        SetWindowTextW(control, w.as_ptr());
    }
}

pub fn get_control_text(control: HWND) -> String {
    if control.is_null() {
        return String::new();
    }
    unsafe {
        let len = GetWindowTextLengthW(control);
        let mut buf = vec![0u16; len.max(0) as usize + 1];
        let n = GetWindowTextW(control, buf.as_mut_ptr(), buf.len() as i32);
        from_wide(&buf[..n.max(0) as usize])
    }
}

pub fn set_checked(control: HWND, checked: bool) {
    if control.is_null() {
        return;
    }
    unsafe {
        SendMessageW(
            control,
            BM_SETCHECK,
            if checked { BST_CHECKED } else { BST_UNCHECKED },
            0,
        );
    }
}

pub fn is_checked(control: HWND) -> bool {
    if control.is_null() {
        return false;
    }
    unsafe { SendMessageW(control, BM_GETCHECK, 0, 0) != 0 }
}

pub fn focus_control(control: HWND) {
    if !control.is_null() {
        unsafe {
            SetFocus(control);
        }
    }
}

pub fn select_all_in_edit(edit: HWND) {
    if !edit.is_null() {
        unsafe {
            SendMessageW(edit, EM_SETSEL, 0, -1);
        }
    }
}

/// WM_CTLCOLORSTATIC handler: transparent text on the window background, with
/// optional red text for the error/message control.
pub fn ctlcolor_static(
    wparam: WPARAM,
    lparam: LPARAM,
    error_control: HWND,
    error_active: bool,
) -> LRESULT {
    unsafe {
        let hdc = wparam as *mut c_void;
        SetBkMode(hdc, 1); // TRANSPARENT
        if error_active && !error_control.is_null() && lparam as HWND == error_control {
            SetTextColor(hdc, COLOR_ERROR_TEXT);
        } else {
            SetTextColor(hdc, 0x0000_0000);
        }
        GetSysColorBrush(COLOR_WINDOW) as LRESULT
    }
}

/// Opens the standard shell folder picker. Returns `None` when cancelled.
pub fn browse_for_folder(owner: HWND, title: &str) -> Option<String> {
    let title_w = to_wide(title);
    let mut display = [0u16; 260];
    let mut bi: BROWSEINFOW = unsafe { std::mem::zeroed() };
    bi.hwndOwner = owner;
    bi.pidlRoot = ptr::null_mut();
    bi.pszDisplayName = display.as_mut_ptr();
    bi.lpszTitle = title_w.as_ptr();
    // BIF_USENEWUI == BIF_NEWDIALOGSTYLE | BIF_EDITBOX.
    bi.ulFlags = BIF_RETURNONLYFSDIRS | BIF_NEWDIALOGSTYLE | BIF_EDITBOX;
    unsafe {
        let pidl = SHBrowseForFolderW(&bi);
        if pidl.is_null() {
            return None;
        }
        let mut path = vec![0u16; 32768];
        let ok = SHGetPathFromIDListW(pidl, path.as_mut_ptr());
        CoTaskMemFree(pidl as *const c_void);
        if ok == 0 {
            None
        } else {
            let result = from_wide(&path);
            if result.trim().is_empty() {
                None
            } else {
                Some(result)
            }
        }
    }
}

/// Posts a progress stage index to the UI thread.
pub fn post_stage(hwnd_isize: isize, stage_index: usize) {
    unsafe {
        let _ = PostMessageW(hwnd_isize as HWND, WM_APP_STAGE, stage_index, 0);
    }
}

/// Posts a boxed result to the UI thread. Frees it if posting fails.
pub fn post_done<T: Send + 'static>(hwnd_isize: isize, value: T) {
    let ptr = Box::into_raw(Box::new(value));
    let ok = unsafe { PostMessageW(hwnd_isize as HWND, WM_APP_DONE, 0, ptr as isize) };
    if ok == 0 {
        unsafe {
            drop(Box::from_raw(ptr));
        }
    }
}

/// Extracts the boxed result from a WM_APP_DONE lParam.
pub unsafe fn take_done<T>(lparam: LPARAM) -> Box<T> {
    Box::from_raw(lparam as *mut T)
}

/// Destroys a window (WM_DESTROY handler is expected to call PostQuitMessage).
pub fn close_window(hwnd: HWND) {
    unsafe {
        DestroyWindow(hwnd);
    }
}

/// Posts WM_QUIT via PostQuitMessage.
pub fn quit_with(code: i32) {
    unsafe {
        PostQuitMessage(code);
    }
}

/// Extracts the control id and notification code from WM_COMMAND.
pub fn command_parts(wparam: WPARAM) -> (usize, u32) {
    let id = wparam & 0xFFFF;
    let code = ((wparam >> 16) & 0xFFFF) as u32;
    (id, code)
}

/// Standard window-message constants re-exported for UI modules.
pub const MSG_CLOSE: u32 = WM_CLOSE;
pub const MSG_COMMAND: u32 = WM_COMMAND;
pub const MSG_CREATE: u32 = WM_CREATE;
pub const MSG_CTLCOLORSTATIC: u32 = WM_CTLCOLORSTATIC;
pub const MSG_DESTROY: u32 = WM_DESTROY;
pub const MSG_DPICHANGED: u32 = WM_DPICHANGED;
pub const MSG_NCCREATE: u32 = WM_NCCREATE;

// Keep unused helpers referenced for future extension without warnings.
#[allow(dead_code)]
fn _keep_thread_helper(hwnd: HWND) {
    unsafe {
        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, &mut pid);
    }
    let _ = TBM_SETPOS;
}
