//! Win32 uninstaller UI:
//! - launcher process: error MessageBox only (the temp copy owns the windows)
//! - `%TEMP%` copy: confirm -> marquee progress -> completion/error (retry/close)

use super::*;
use crate::args::TempUninstallArgs;
use crate::registry;
use crate::sys;
use crate::uninstall::{self, UninstallOptions, UninstallStage};
use crate::Scope;
use std::ffi::c_void;
use std::path::PathBuf;
use std::ptr;

use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows_sys::Win32::Graphics::Gdi::InvalidateRect;
use windows_sys::Win32::UI::WindowsAndMessaging::SendMessageW;

const CLASS_NAME: &str = "WitCodeUninstallWizard";
const WINDOW_TITLE: &str = "卸载 WitCode";
const CLIENT_W: i32 = 460;
const CLIENT_H: i32 = 230;

const ID_HEADER: usize = 2001;
const ID_CONFIRM_TEXT: usize = 2002;
const ID_CONFIRM_DIR: usize = 2003;
const ID_PROGRESS_TITLE: usize = 2004;
const ID_PROGRESS: usize = 2005;
const ID_PROGRESS_DETAIL: usize = 2006;
const ID_DONE_TITLE: usize = 2007;
const ID_DONE_DETAIL: usize = 2008;
const ID_OK: usize = 1;
const ID_CANCEL: usize = 2;

const WS_CHILD: u32 = 0x4000_0000;
const WS_VISIBLE: u32 = 0x1000_0000;
const WS_TABSTOP: u32 = 0x0001_0000;
const WS_GROUP: u32 = 0x0002_0000;
const BS_PUSHBUTTON: u32 = 0;
const BS_DEFPUSHBUTTON: u32 = 1;
const SS_NOPREFIX: u32 = 0x0080;
const PBS_MARQUEE: u32 = 0x0008;
const PBM_SETMARQUEE: u32 = 1034;
const BN_CLICKED: u32 = 0;
const STYLE_STATIC_LEFT: u32 = WS_CHILD | WS_VISIBLE | SS_NOPREFIX;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Page {
    Confirm,
    Progress,
    DoneSuccess,
    DoneError,
}

struct Controls {
    header: HWND,
    confirm_text: HWND,
    confirm_dir: HWND,
    progress_title: HWND,
    progress: HWND,
    progress_detail: HWND,
    done_title: HWND,
    done_detail: HWND,
    ok: HWND,
    cancel: HWND,
}

impl Controls {
    fn empty() -> Self {
        Self {
            header: ptr::null_mut(),
            confirm_text: ptr::null_mut(),
            confirm_dir: ptr::null_mut(),
            progress_title: ptr::null_mut(),
            progress: ptr::null_mut(),
            progress_detail: ptr::null_mut(),
            done_title: ptr::null_mut(),
            done_detail: ptr::null_mut(),
            ok: ptr::null_mut(),
            cancel: ptr::null_mut(),
        }
    }
}

struct UninstallApp {
    hwnd: HWND,
    dpi: u32,
    fonts: UiFonts,
    c: Controls,
    page: Page,
    opts: UninstallOptions,
    root_display: String,
    confirm_text: String,
    temp_exe: PathBuf,
    busy: bool,
    delete_scheduled: bool,
    exit_code: i32,
}

fn trim_display_dir(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.len() > 3 {
        trimmed.trim_end_matches(['\\', '/']).to_string()
    } else {
        trimmed.to_string()
    }
}

fn ensure_log_mentioned(message: &str, log_path: &std::path::Path) -> String {
    let log_str = log_path.to_string_lossy();
    if message.contains("日志：") || message.contains(log_str.as_ref()) {
        message.to_string()
    } else {
        format!("{message}\n日志：{log_str}")
    }
}

/// Launcher GUI entry (`uninstall.exe` with no arguments): delegates to the
/// shared launcher and reports failures in a message box.
pub fn run_launcher_gui() -> i32 {
    prepare_process();
    uninstall::run_launcher(false, &|message| {
        sys::message_box(
            ptr::null_mut(),
            message,
            WINDOW_TITLE,
            windows_sys::Win32::UI::WindowsAndMessaging::MB_OK
                | windows_sys::Win32::UI::WindowsAndMessaging::MB_ICONERROR,
        );
    })
}

/// GUI of the `%TEMP%` copy: confirmation -> progress -> completion/error.
pub fn run_temp_gui(args: &TempUninstallArgs) -> i32 {
    prepare_process();
    let opts = UninstallOptions::from_temp_args(args);
    let temp_exe = sys::current_exe_normalized()
        .unwrap_or_else(|_| std::env::current_exe().unwrap_or_else(|_| PathBuf::new()));
    if let Err(e) = register_window_class(CLASS_NAME, wndproc) {
        sys::show_error_box(ptr::null_mut(), &e, WINDOW_TITLE);
        uninstall::schedule_temp_self_delete(&temp_exe);
        return 1;
    }

    let version = registry::read_arp(if args.machine {
        Scope::All
    } else {
        Scope::Current
    })
    .or_else(registry::read_installed_info)
    .and_then(|e| e.display_version)
    .map(|v| v.trim().to_string())
    .filter(|v| !v.is_empty());
    let root_display = trim_display_dir(&args.root.to_string_lossy());
    let confirm_text = match &version {
        Some(v) => format!("确定要卸载 WitCode {v} 吗？"),
        None => "确定要卸载 WitCode 吗？".to_string(),
    };

    let mut app = Box::new(UninstallApp {
        hwnd: ptr::null_mut(),
        dpi: 96,
        fonts: UiFonts::none(),
        c: Controls::empty(),
        page: Page::Confirm,
        opts,
        root_display: root_display.clone(),
        confirm_text,
        temp_exe,
        busy: false,
        delete_scheduled: false,
        exit_code: 0,
    });
    let state_ptr = (&mut *app) as *mut UninstallApp as *mut c_void;
    match create_main_window(CLASS_NAME, WINDOW_TITLE, CLIENT_W, CLIENT_H, state_ptr) {
        Ok(hwnd) => {
            show_main_window(hwnd);
            let code = run_message_loop(hwnd);
            if !app.delete_scheduled {
                app.request_close(code);
            }
            code
        }
        Err(e) => {
            let tmp = sys::current_exe_normalized().unwrap_or_default();
            uninstall::schedule_temp_self_delete(&tmp);
            sys::show_error_box(ptr::null_mut(), &e, WINDOW_TITLE);
            1
        }
    }
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    save_state_on_nc_create(hwnd, msg, lparam);
    let ptr = load_state::<UninstallApp>(hwnd);
    if ptr.is_null() {
        return default_proc(hwnd, msg, wparam, lparam);
    }
    (*ptr).handle(hwnd, msg, wparam, lparam)
}

fn stage_from_index(index: usize) -> Option<UninstallStage> {
    match index {
        0 => Some(UninstallStage::Preparing),
        1 => Some(UninstallStage::ClosingProcesses),
        2 => Some(UninstallStage::Uninstalling),
        3 => Some(UninstallStage::CleaningRegistry),
        4 => Some(UninstallStage::CleaningFiles),
        5 => Some(UninstallStage::Finishing),
        _ => None,
    }
}

impl UninstallApp {
    unsafe fn handle(&mut self, hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
        match msg {
            MSG_CREATE => {
                self.on_create(hwnd);
                0
            }
            MSG_COMMAND => {
                let (id, code) = command_parts(wparam);
                self.on_command(id, code);
                0
            }
            MSG_CTLCOLORSTATIC => {
                let error_active = self.page == Page::DoneError;
                ctlcolor_static(wparam, lparam, self.c.done_title, error_active)
            }
            WM_APP_STAGE => {
                if let Some(stage) = stage_from_index(wparam) {
                    if self.page == Page::Progress {
                        set_control_text(self.c.progress_detail, stage.label());
                    }
                }
                0
            }
            WM_APP_DONE => {
                let result: Box<Result<(), String>> = take_done(lparam);
                self.busy = false;
                match *result {
                    Ok(()) => self.on_uninstall_success(),
                    Err(message) => self.on_uninstall_failure(&message),
                }
                0
            }
            MSG_CLOSE => match self.page {
                Page::Progress => 0,
                Page::DoneError => {
                    self.request_close(1);
                    0
                }
                _ => {
                    self.request_close(0);
                    0
                }
            },
            MSG_DESTROY => {
                self.fonts.destroy();
                quit_with(self.exit_code);
                0
            }
            MSG_DPICHANGED => {
                let new_dpi = handle_dpi_changed(hwnd, wparam, lparam);
                let old = self.fonts;
                self.dpi = new_dpi;
                self.fonts = UiFonts::create(new_dpi);
                self.apply_fonts();
                self.layout();
                old.destroy();
                0
            }
            _ => default_proc(hwnd, msg, wparam, lparam),
        }
    }

    unsafe fn on_create(&mut self, hwnd: HWND) {
        self.hwnd = hwnd;
        self.dpi = dpi_of(hwnd);
        self.fonts = UiFonts::create(self.dpi);

        let c = &mut self.c;
        c.header = create_control(
            hwnd,
            "STATIC",
            "卸载 WitCode",
            STYLE_STATIC_LEFT,
            0,
            ID_HEADER,
        );
        c.confirm_text = create_control(
            hwnd,
            "STATIC",
            &self.confirm_text,
            STYLE_STATIC_LEFT,
            0,
            ID_CONFIRM_TEXT,
        );
        c.confirm_dir = create_control(
            hwnd,
            "STATIC",
            &format!("安装位置：{}", self.root_display),
            STYLE_STATIC_LEFT,
            0,
            ID_CONFIRM_DIR,
        );
        c.progress_title = create_control(
            hwnd,
            "STATIC",
            "正在卸载 WitCode，请稍候...",
            STYLE_STATIC_LEFT,
            0,
            ID_PROGRESS_TITLE,
        );
        c.progress = create_control(
            hwnd,
            "msctls_progress32",
            "",
            WS_CHILD | PBS_MARQUEE,
            0,
            ID_PROGRESS,
        );
        c.progress_detail = create_control(
            hwnd,
            "STATIC",
            UninstallStage::Preparing.label(),
            STYLE_STATIC_LEFT,
            0,
            ID_PROGRESS_DETAIL,
        );
        c.done_title = create_control(hwnd, "STATIC", "", STYLE_STATIC_LEFT, 0, ID_DONE_TITLE);
        c.done_detail = create_control(hwnd, "STATIC", "", STYLE_STATIC_LEFT, 0, ID_DONE_DETAIL);
        c.ok = create_control(
            hwnd,
            "BUTTON",
            "卸载",
            WS_CHILD | WS_VISIBLE | WS_TABSTOP | WS_GROUP | BS_DEFPUSHBUTTON,
            0,
            ID_OK,
        );
        c.cancel = create_control(
            hwnd,
            "BUTTON",
            "取消",
            WS_CHILD | WS_VISIBLE | WS_TABSTOP | BS_PUSHBUTTON,
            0,
            ID_CANCEL,
        );
        self.apply_fonts();
        self.layout();
        self.show_page(Page::Confirm);
    }

    fn apply_fonts(&self) {
        let f = self.fonts;
        let c = &self.c;
        set_font(c.header, f.heading);
        set_font(c.confirm_text, f.normal);
        set_font(c.confirm_dir, f.normal);
        set_font(c.progress_title, f.subheading);
        set_font(c.progress_detail, f.normal);
        set_font(c.done_title, f.subheading);
        set_font(c.done_detail, f.normal);
        set_font(c.ok, f.normal);
        set_font(c.cancel, f.normal);
    }

    fn layout(&self) {
        let d = self.dpi;
        let c = &self.c;
        place(c.header, d, 22, 12, 416, 36);
        place(c.confirm_text, d, 22, 58, 416, 26);
        place(c.confirm_dir, d, 22, 88, 416, 46);
        place(c.progress_title, d, 22, 66, 416, 32);
        place(c.progress, d, 22, 112, 416, 18);
        place(c.progress_detail, d, 22, 142, 416, 24);
        place(c.done_title, d, 22, 58, 416, 34);
        place(c.done_detail, d, 22, 98, 416, 68);
        place(c.ok, d, 352, 182, 88, 32);
        place(c.cancel, d, 264, 182, 80, 32);
    }

    fn show_page(&mut self, page: Page) {
        self.page = page;
        let c = &self.c;
        let confirm = page == Page::Confirm;
        let progress = page == Page::Progress;
        let done = matches!(page, Page::DoneSuccess | Page::DoneError);

        show_control(c.confirm_text, confirm);
        show_control(c.confirm_dir, confirm);
        for ctrl in [c.progress_title, c.progress, c.progress_detail] {
            show_control(ctrl, progress);
        }
        show_control(c.done_title, done);
        show_control(c.done_detail, done);

        show_control(c.ok, confirm || done);
        show_control(c.cancel, confirm || page == Page::DoneError);

        match page {
            Page::Confirm => {
                set_control_text(c.ok, "卸载");
                set_control_text(c.cancel, "取消");
            }
            Page::Progress => {}
            Page::DoneSuccess => {
                set_control_text(c.ok, "关闭");
            }
            Page::DoneError => {
                set_control_text(c.ok, "重试");
                set_control_text(c.cancel, "关闭");
            }
        }

        unsafe {
            if progress {
                SendMessageW(c.progress, PBM_SETMARQUEE, 1, 30);
                focus_control(self.hwnd);
            } else {
                SendMessageW(c.progress, PBM_SETMARQUEE, 0, 0);
                if confirm || done {
                    focus_control(c.ok);
                }
            }
            InvalidateRect(self.hwnd, ptr::null(), 1);
        }
    }

    fn on_command(&mut self, id: usize, code: u32) {
        if code != BN_CLICKED {
            return;
        }
        match id {
            ID_OK => match self.page {
                Page::Confirm => self.start_uninstall(),
                Page::DoneSuccess => self.request_close(0),
                Page::DoneError => self.start_uninstall(),
                Page::Progress => {}
            },
            ID_CANCEL => match self.page {
                Page::Confirm | Page::DoneSuccess => self.request_close(0),
                Page::DoneError => self.request_close(1),
                Page::Progress => {}
            },
            _ => {}
        }
    }

    fn start_uninstall(&mut self) {
        if self.busy {
            return;
        }
        self.busy = true;
        self.show_page(Page::Progress);
        set_control_text(self.c.progress_title, "正在卸载 WitCode，请稍候...");
        set_control_text(self.c.progress_detail, UninstallStage::Preparing.label());

        let hwnd_isize = self.hwnd as isize;
        let opts = self.opts.clone();
        std::thread::spawn(move || {
            let progress = |stage: UninstallStage| {
                post_stage(hwnd_isize, stage as usize);
            };
            let result = uninstall::perform_uninstall(&opts, &progress);
            post_done(hwnd_isize, result);
        });
    }

    fn on_uninstall_success(&mut self) {
        self.busy = false;
        set_control_text(self.c.done_title, "WitCode 已卸载完成。");
        set_control_text(self.c.done_detail, "WitCode 已从你的计算机中移除。");
        self.show_page(Page::DoneSuccess);
    }

    fn on_uninstall_failure(&mut self, message: &str) {
        self.busy = false;
        set_control_text(self.c.done_title, "卸载未完成");
        set_control_text(
            self.c.done_detail,
            &ensure_log_mentioned(message, &self.opts.log_path),
        );
        self.show_page(Page::DoneError);
    }

    fn schedule_self_delete_once(&mut self) {
        if self.delete_scheduled {
            return;
        }
        self.delete_scheduled = true;
        if !self.temp_exe.as_os_str().is_empty() {
            uninstall::schedule_temp_self_delete(&self.temp_exe);
        }
    }

    fn request_close(&mut self, code: i32) {
        self.schedule_self_delete_once();
        self.exit_code = code;
        close_window(self.hwnd);
    }
}
