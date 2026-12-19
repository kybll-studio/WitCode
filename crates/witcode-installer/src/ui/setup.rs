//! Win32 install wizard for `witcode-setup.exe`.

use super::*;
use crate::fsutil;
use crate::install::{self, InstallPayload, InstallStage};
use crate::pathcheck;
use crate::registry::{self, ArpEntry};
use crate::sys;
use crate::Scope;
use std::ffi::c_void;
use std::path::Path;
use std::ptr;

use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows_sys::Win32::Graphics::Gdi::InvalidateRect;
use windows_sys::Win32::UI::WindowsAndMessaging::SendMessageW;

const CLASS_NAME: &str = "WitCodeSetupWizard";
const WINDOW_TITLE: &str = "WitCode 安装程序";
const CLIENT_W: i32 = 560;
const CLIENT_H: i32 = 420;

// Control IDs.
const ID_HEADER: usize = 1001;
const ID_VERSION: usize = 1002;
const ID_INSTALLED_INFO: usize = 1003;
const ID_GROUP_SCOPE: usize = 1004;
const ID_RADIO_ALL: usize = 1005;
const ID_RADIO_CURRENT: usize = 1006;
const ID_GROUP_DIR: usize = 1007;
const ID_EDIT_DIR: usize = 1008;
const ID_BROWSE: usize = 1009;
const ID_MESSAGE: usize = 1010;
const ID_PROGRESS_TITLE: usize = 1011;
const ID_PROGRESS: usize = 1012;
const ID_PROGRESS_DETAIL: usize = 1013;
const ID_SUCCESS_TITLE: usize = 1014;
const ID_SUCCESS_DIR: usize = 1015;
const ID_CHECK_RUN: usize = 1016;
const ID_OK: usize = 1;
const ID_CANCEL: usize = 2;

// Window styles / notifications (stable Win32 values).
const WS_CHILD: u32 = 0x4000_0000;
const WS_VISIBLE: u32 = 0x1000_0000;
const WS_TABSTOP: u32 = 0x0001_0000;
const WS_GROUP: u32 = 0x0002_0000;
const WS_BORDER: u32 = 0x0080_0000;
const BS_PUSHBUTTON: u32 = 0;
const BS_DEFPUSHBUTTON: u32 = 1;
const BS_AUTOCHECKBOX: u32 = 3;
const BS_GROUPBOX: u32 = 7;
const BS_AUTORADIOBUTTON: u32 = 9;
const ES_AUTOHSCROLL: u32 = 0x0080;
const SS_NOPREFIX: u32 = 0x0080;
const SS_RIGHT: u32 = 0x0002;
const PBS_MARQUEE: u32 = 0x0008;
const PBM_SETMARQUEE: u32 = 1034;
const BN_CLICKED: u32 = 0;
const EN_CHANGE: u32 = 0x0300;

const STYLE_STATIC_LEFT: u32 = WS_CHILD | WS_VISIBLE | SS_NOPREFIX;
const STYLE_STATIC_RIGHT: u32 = WS_CHILD | WS_VISIBLE | SS_RIGHT | SS_NOPREFIX;

const HINT_TEXT: &str = "可直接编辑安装路径，或点击“浏览...”选择文件夹。";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Page {
    Options,
    Progress,
    Success,
}

/// Control ID of the radio button that owns focus when the options page is
/// shown. Focusing an unchecked BS_AUTORADIOBUTTON can make Windows emit a
/// spurious BN_CLICKED for it, so focus must follow the currently selected
/// scope rather than always targeting the all-users radio.
fn options_focus_control_id(selected_scope: Scope) -> usize {
    match selected_scope {
        Scope::All => ID_RADIO_ALL,
        Scope::Current => ID_RADIO_CURRENT,
    }
}

/// Maps a radio BN_CLICKED notification to a scope only when the clicked
/// control agrees with the radio button that is actually checked. Stale or
/// programmatic focus notifications for the other radio are ignored.
fn radio_click_scope(control_id: usize, selected_scope: Scope) -> Option<Scope> {
    let clicked_scope = match control_id {
        ID_RADIO_ALL => Scope::All,
        ID_RADIO_CURRENT => Scope::Current,
        _ => return None,
    };
    (clicked_scope == selected_scope).then_some(clicked_scope)
}

struct Controls {
    header: HWND,
    version: HWND,
    installed_info: HWND,
    group_scope: HWND,
    radio_all: HWND,
    radio_current: HWND,
    group_dir: HWND,
    edit_dir: HWND,
    browse: HWND,
    message: HWND,
    ok: HWND,
    cancel: HWND,
    progress_title: HWND,
    progress: HWND,
    progress_detail: HWND,
    success_title: HWND,
    success_dir: HWND,
    check_run: HWND,
}

impl Controls {
    fn empty() -> Self {
        Self {
            header: ptr::null_mut(),
            version: ptr::null_mut(),
            installed_info: ptr::null_mut(),
            group_scope: ptr::null_mut(),
            radio_all: ptr::null_mut(),
            radio_current: ptr::null_mut(),
            group_dir: ptr::null_mut(),
            edit_dir: ptr::null_mut(),
            browse: ptr::null_mut(),
            message: ptr::null_mut(),
            ok: ptr::null_mut(),
            cancel: ptr::null_mut(),
            progress_title: ptr::null_mut(),
            progress: ptr::null_mut(),
            progress_detail: ptr::null_mut(),
            success_title: ptr::null_mut(),
            success_dir: ptr::null_mut(),
            check_run: ptr::null_mut(),
        }
    }
}

struct SetupApp {
    hwnd: HWND,
    dpi: u32,
    fonts: UiFonts,
    c: Controls,
    page: Page,
    version: String,
    payload: InstallPayload,
    initial_scope: Scope,
    initial_dir: String,
    installed_info_text: String,
    path_user_modified: bool,
    suppress_path_change: bool,
    /// The last path value the wizard wrote into the edit control itself.
    /// Late EN_CHANGE notifications echoing this value must not count as user
    /// edits (they arrive after WM_SETTEXT even though the text is unchanged).
    last_programmatic_path: String,
    busy: bool,
    error_active: bool,
    target_dir: String,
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

/// Pure initial wizard state resolver: `(initial_scope, initial_dir,
/// installed_info_text)`.
fn build_welcome_state(
    installed: Option<&ArpEntry>,
    default_all: &str,
    default_current: &str,
) -> (Scope, String, String) {
    match installed {
        Some(entry) => {
            let scope = entry.hive;
            let scope_default = match scope {
                Scope::All => default_all,
                Scope::Current => default_current,
            };
            let version = entry
                .display_version
                .clone()
                .unwrap_or_else(|| "未知版本".to_string());
            let location = entry
                .install_location
                .as_deref()
                .map(trim_display_dir)
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "未知位置".to_string());
            let dir = entry
                .install_location
                .as_deref()
                .map(trim_display_dir)
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| scope_default.to_string());
            let text = format!(
                "检测到已安装 WitCode {version}（{location}）。继续安装将更新或覆盖现有版本，安装前会自动关闭正在运行的 WitCode。"
            );
            (scope, dir, text)
        }
        None => (
            Scope::All,
            default_all.to_string(),
            "请选择安装范围和安装位置，然后单击“安装”。".to_string(),
        ),
    }
}

fn build_welcome_text(installed: Option<&ArpEntry>) -> (Scope, String, String) {
    build_welcome_state(
        installed,
        &sys::default_install_dir(Scope::All),
        &sys::default_install_dir(Scope::Current),
    )
}

/// Runs the setup wizard in the current process and returns its exit code.
pub fn run_setup_gui(payload: &InstallPayload) -> i32 {
    prepare_process();
    if let Err(e) = register_window_class(CLASS_NAME, wndproc) {
        sys::message_box(
            ptr::null_mut(),
            &e,
            WINDOW_TITLE,
            0x10, // MB_ICONERROR
        );
        return 1;
    }

    let installed = registry::read_installed_info();
    let (initial_scope, initial_dir, installed_info_text) = build_welcome_text(installed.as_ref());

    let mut app = Box::new(SetupApp {
        hwnd: ptr::null_mut(),
        dpi: 96,
        fonts: UiFonts::none(),
        c: Controls::empty(),
        page: Page::Options,
        version: payload.version.to_string(),
        payload: *payload,
        initial_scope,
        last_programmatic_path: initial_dir.clone(),
        initial_dir,
        installed_info_text,
        path_user_modified: false,
        suppress_path_change: true,
        busy: false,
        error_active: false,
        target_dir: String::new(),
        exit_code: 0,
    });
    let state_ptr = (&mut *app) as *mut SetupApp as *mut c_void;
    match create_main_window(CLASS_NAME, WINDOW_TITLE, CLIENT_W, CLIENT_H, state_ptr) {
        Ok(hwnd) => {
            show_main_window(hwnd);
            run_message_loop(hwnd)
        }
        Err(e) => {
            sys::show_error_box(ptr::null_mut(), &e, WINDOW_TITLE);
            1
        }
    }
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    save_state_on_nc_create(hwnd, msg, lparam);
    let ptr = load_state::<SetupApp>(hwnd);
    if ptr.is_null() {
        return default_proc(hwnd, msg, wparam, lparam);
    }
    (*ptr).handle(hwnd, msg, wparam, lparam)
}

fn stage_from_index(index: usize) -> Option<InstallStage> {
    match index {
        0 => Some(InstallStage::Preparing),
        1 => Some(InstallStage::ClosingProcesses),
        2 => Some(InstallStage::UninstallingOld),
        3 => Some(InstallStage::WritingFiles),
        4 => Some(InstallStage::Installing),
        5 => Some(InstallStage::Finalizing),
        6 => Some(InstallStage::RequestingElevation),
        _ => None,
    }
}

impl SetupApp {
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
                ctlcolor_static(wparam, lparam, self.c.message, self.error_active)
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
                    Ok(()) => self.on_install_success(),
                    Err(message) => self.on_install_failure(&message),
                }
                0
            }
            MSG_CLOSE => {
                if self.busy {
                    return 0;
                }
                self.exit_code = 0;
                close_window(hwnd);
                0
            }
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
        self.suppress_path_change = true;

        let c = &mut self.c;
        c.header = create_control(
            hwnd,
            "STATIC",
            "安装 WitCode",
            STYLE_STATIC_LEFT,
            0,
            ID_HEADER,
        );
        c.version = create_control(
            hwnd,
            "STATIC",
            &format!("版本 {}", self.version),
            STYLE_STATIC_RIGHT,
            0,
            ID_VERSION,
        );
        c.installed_info = create_control(
            hwnd,
            "STATIC",
            &self.installed_info_text,
            STYLE_STATIC_LEFT,
            0,
            ID_INSTALLED_INFO,
        );
        c.group_scope = create_control(
            hwnd,
            "BUTTON",
            "安装范围",
            WS_CHILD | WS_VISIBLE | BS_GROUPBOX,
            0,
            ID_GROUP_SCOPE,
        );
        c.radio_all = create_control(
            hwnd,
            "BUTTON",
            "为所有用户安装（需要管理员权限）",
            WS_CHILD | WS_VISIBLE | WS_TABSTOP | WS_GROUP | BS_AUTORADIOBUTTON,
            0,
            ID_RADIO_ALL,
        );
        c.radio_current = create_control(
            hwnd,
            "BUTTON",
            "仅为我安装",
            WS_CHILD | WS_VISIBLE | WS_TABSTOP | BS_AUTORADIOBUTTON,
            0,
            ID_RADIO_CURRENT,
        );
        c.group_dir = create_control(
            hwnd,
            "BUTTON",
            "安装位置",
            WS_CHILD | WS_VISIBLE | BS_GROUPBOX,
            0,
            ID_GROUP_DIR,
        );
        c.edit_dir = create_control(
            hwnd,
            "EDIT",
            &self.initial_dir,
            WS_CHILD | WS_VISIBLE | WS_TABSTOP | WS_GROUP | WS_BORDER | ES_AUTOHSCROLL,
            0,
            ID_EDIT_DIR,
        );
        c.browse = create_control(
            hwnd,
            "BUTTON",
            "浏览...",
            WS_CHILD | WS_VISIBLE | WS_TABSTOP | BS_PUSHBUTTON,
            0,
            ID_BROWSE,
        );
        c.message = create_control(hwnd, "STATIC", HINT_TEXT, STYLE_STATIC_LEFT, 0, ID_MESSAGE);
        c.ok = create_control(
            hwnd,
            "BUTTON",
            "安装",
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

        c.progress_title = create_control(
            hwnd,
            "STATIC",
            "正在安装 WitCode，请稍候...",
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
            InstallStage::Preparing.label(),
            STYLE_STATIC_LEFT,
            0,
            ID_PROGRESS_DETAIL,
        );
        c.success_title = create_control(
            hwnd,
            "STATIC",
            &format!("WitCode {} 已安装完成", self.version),
            STYLE_STATIC_LEFT,
            0,
            ID_SUCCESS_TITLE,
        );
        c.success_dir = create_control(hwnd, "STATIC", "", STYLE_STATIC_LEFT, 0, ID_SUCCESS_DIR);
        c.check_run = create_control(
            hwnd,
            "BUTTON",
            "立即运行 WitCode",
            WS_CHILD | WS_VISIBLE | WS_TABSTOP | WS_GROUP | BS_AUTOCHECKBOX,
            0,
            ID_CHECK_RUN,
        );

        // Initial selection state.
        set_checked(c.radio_all, self.initial_scope == Scope::All);
        set_checked(c.radio_current, self.initial_scope == Scope::Current);
        set_checked(c.check_run, true);

        self.suppress_path_change = false;
        self.error_active = false;
        self.apply_fonts();
        self.layout();
        self.show_page(Page::Options);
    }

    fn apply_fonts(&self) {
        let f = self.fonts;
        let c = &self.c;
        set_font(c.header, f.heading);
        set_font(c.version, f.normal);
        set_font(c.installed_info, f.normal);
        set_font(c.group_scope, f.normal);
        set_font(c.radio_all, f.normal);
        set_font(c.radio_current, f.normal);
        set_font(c.group_dir, f.normal);
        set_font(c.edit_dir, f.normal);
        set_font(c.browse, f.normal);
        set_font(c.message, f.normal);
        set_font(c.ok, f.normal);
        set_font(c.cancel, f.normal);
        set_font(c.progress_title, f.subheading);
        set_font(c.progress_detail, f.normal);
        set_font(c.success_title, f.subheading);
        set_font(c.success_dir, f.normal);
        set_font(c.check_run, f.normal);
    }

    fn layout(&self) {
        let d = self.dpi;
        let c = &self.c;
        place(c.header, d, 24, 14, 360, 34);
        place(c.version, d, 380, 24, 156, 22);
        place(c.installed_info, d, 24, 50, 512, 52);
        place(c.group_scope, d, 24, 104, 512, 72);
        place(c.radio_all, d, 40, 123, 488, 22);
        place(c.radio_current, d, 40, 145, 488, 22);
        place(c.group_dir, d, 24, 180, 512, 102);
        place(c.edit_dir, d, 40, 206, 392, 26);
        place(c.browse, d, 440, 204, 80, 30);
        place(c.message, d, 24, 290, 512, 66);
        place(c.ok, d, 440, 374, 96, 32);
        place(c.cancel, d, 344, 374, 88, 32);

        place(c.progress_title, d, 24, 140, 512, 34);
        place(c.progress, d, 24, 188, 512, 18);
        place(c.progress_detail, d, 24, 218, 512, 24);

        place(c.success_title, d, 24, 104, 512, 36);
        place(c.success_dir, d, 24, 150, 512, 64);
        place(c.check_run, d, 24, 232, 300, 24);
    }

    fn show_page(&mut self, page: Page) {
        self.page = page;
        let c = &self.c;
        let options = page == Page::Options;
        let progress = page == Page::Progress;
        let success = page == Page::Success;

        for ctrl in [
            c.installed_info,
            c.group_scope,
            c.radio_all,
            c.radio_current,
            c.group_dir,
            c.edit_dir,
            c.browse,
            c.message,
            c.cancel,
        ] {
            show_control(ctrl, options);
        }
        show_control(c.ok, options || success);
        set_control_text(c.ok, if success { "完成" } else { "安装" });

        for ctrl in [c.progress_title, c.progress, c.progress_detail] {
            show_control(ctrl, progress);
        }
        for ctrl in [c.success_title, c.success_dir, c.check_run] {
            show_control(ctrl, success);
        }

        unsafe {
            if progress {
                SendMessageW(c.progress, PBM_SETMARQUEE, 1, 30);
                focus_control(c.progress);
            } else {
                SendMessageW(c.progress, PBM_SETMARQUEE, 0, 0);
            }
            if options {
                let target_id = options_focus_control_id(self.selected_scope());
                let target = if target_id == ID_RADIO_ALL {
                    c.radio_all
                } else {
                    c.radio_current
                };
                focus_control(target);
            } else if success {
                focus_control(c.ok);
            }
            InvalidateRect(self.hwnd, ptr::null(), 1);
        }
    }

    fn selected_scope(&self) -> Scope {
        if is_checked(self.c.radio_current) {
            Scope::Current
        } else {
            Scope::All
        }
    }

    fn set_message(&mut self, text: &str, is_error: bool) {
        self.error_active = is_error;
        set_control_text(self.c.message, text);
        unsafe {
            InvalidateRect(self.c.message, ptr::null(), 1);
        }
    }

    fn reset_to_hint(&mut self) {
        if self.error_active {
            self.set_message(HINT_TEXT, false);
        }
    }

    fn set_path_programmatically(&mut self, text: &str) {
        self.suppress_path_change = true;
        self.last_programmatic_path = text.to_string();
        set_control_text(self.c.edit_dir, text);
        self.suppress_path_change = false;
    }

    fn on_command(&mut self, id: usize, code: u32) {
        match id {
            ID_RADIO_ALL | ID_RADIO_CURRENT if code == BN_CLICKED => {
                if self.busy {
                    return;
                }
                let Some(scope) = radio_click_scope(id, self.selected_scope()) else {
                    return;
                };
                self.reset_to_hint();
                if !self.path_user_modified {
                    let dir = sys::default_install_dir(scope);
                    self.set_path_programmatically(&dir);
                    self.path_user_modified = false;
                }
            }
            ID_EDIT_DIR if code == EN_CHANGE => {
                if self.c.edit_dir.is_null() || self.suppress_path_change || self.busy {
                    return;
                }
                let current = get_control_text(self.c.edit_dir);
                if current == self.last_programmatic_path {
                    // Stale EN_CHANGE echoing a value we set ourselves.
                    return;
                }
                self.path_user_modified = true;
                self.reset_to_hint();
            }
            ID_BROWSE if code == BN_CLICKED => {
                if self.busy {
                    return;
                }
                let picked = browse_for_folder(self.hwnd, "选择 WitCode 的安装位置");
                if let Some(path) = picked {
                    self.set_path_programmatically(&path);
                    self.path_user_modified = true;
                    self.reset_to_hint();
                }
            }
            ID_OK if code == BN_CLICKED => match self.page {
                Page::Options => self.start_install_from_form(),
                Page::Success => self.finish_success(),
                Page::Progress => {}
            },
            ID_CANCEL if code == BN_CLICKED => {
                if self.busy || self.page == Page::Progress {
                    return;
                }
                self.exit_code = 0;
                close_window(self.hwnd);
            }
            _ => {}
        }
    }

    fn start_install_from_form(&mut self) {
        if self.busy {
            return;
        }
        let raw = get_control_text(self.c.edit_dir);
        let scope = self.selected_scope();
        match pathcheck::validate_target_for_install(&raw, scope) {
            Ok(canonical) => {
                self.set_path_programmatically(&canonical);
                self.target_dir = canonical.clone();
                self.begin_install(scope, canonical);
            }
            Err(message) => {
                self.show_path_error(&message);
            }
        }
    }

    fn show_path_error(&mut self, message: &str) {
        self.set_message(message, true);
        focus_control(self.c.edit_dir);
        select_all_in_edit(self.c.edit_dir);
    }

    fn begin_install(&mut self, scope: Scope, canonical_dir: String) {
        self.busy = true;
        self.error_active = false;
        self.page = Page::Progress;
        // Switch pages manually before spawning to avoid resetting focus by show_page.
        self.show_page(Page::Progress);
        set_control_text(self.c.progress_title, "正在安装 WitCode，请稍候...");
        set_control_text(self.c.progress_detail, InstallStage::Preparing.label());

        let hwnd_isize = self.hwnd as isize;
        let log_path = fsutil::absolutize_path(&fsutil::default_setup_log_path(&self.version));
        let payload = self.payload;
        std::thread::spawn(move || {
            let progress = |stage: InstallStage| {
                post_stage(hwnd_isize, stage as usize);
            };
            let result =
                install::install_target(scope, &canonical_dir, &log_path, &payload, &progress);
            post_done(hwnd_isize, result);
        });
    }

    fn on_install_success(&mut self) {
        self.busy = false;
        set_control_text(
            self.c.success_title,
            &format!("WitCode {} 已安装完成", self.version),
        );
        set_control_text(
            self.c.success_dir,
            &format!("安装位置：{}", self.target_dir),
        );
        set_checked(self.c.check_run, true);
        self.show_page(Page::Success);
    }

    fn on_install_failure(&mut self, message: &str) {
        self.busy = false;
        self.show_page(Page::Options);
        self.set_message(message, true);
        focus_control(self.c.edit_dir);
        select_all_in_edit(self.c.edit_dir);
    }

    fn finish_success(&mut self) {
        if is_checked(self.c.check_run) && !self.target_dir.is_empty() {
            let dir = Path::new(&self.target_dir);
            let exe = dir.join(crate::APP_STUB_EXE_NAME);
            if let Err(e) = sys::launch_application(&exe, dir) {
                sys::show_error_box(
                    self.hwnd,
                    &format!("WitCode 已安装，但无法自动启动：{e}\n请从开始菜单启动 WitCode。"),
                    WINDOW_TITLE,
                );
            }
        }
        self.exit_code = 0;
        close_window(self.hwnd);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const DEFAULT_ALL: &str = r"C:\Program Files\WitCode";
    const DEFAULT_CURRENT: &str = r"C:\Users\Admin\AppData\Local\WitCode";

    fn arp(hive: Scope, location: Option<&str>) -> ArpEntry {
        ArpEntry {
            hive,
            display_name: Some("WitCode".into()),
            display_version: Some("1.0.0".into()),
            display_icon: None,
            publisher: None,
            uninstall_string: None,
            quiet_uninstall_string: None,
            install_location: location.map(str::to_string),
            msi_product_code: None,
            no_modify: None,
            no_repair: None,
        }
    }

    #[test]
    fn existing_per_user_install_selects_current_scope_and_existing_directory() {
        let entry = arp(
            Scope::Current,
            Some(r"D:\dev\WitCode\tmp\qa-batch1\install-final\per3\"),
        );
        let (scope, dir, text) = build_welcome_state(Some(&entry), DEFAULT_ALL, DEFAULT_CURRENT);
        assert_eq!(scope, Scope::Current);
        assert_eq!(dir, r"D:\dev\WitCode\tmp\qa-batch1\install-final\per3");
        assert_ne!(dir, DEFAULT_ALL);
        assert!(text.contains("检测到已安装 WitCode 1.0.0"));
        assert!(text.contains(r"D:\dev\WitCode\tmp\qa-batch1\install-final\per3"));
    }

    #[test]
    fn existing_all_users_install_selects_all_scope_and_existing_directory() {
        let entry = arp(Scope::All, Some(r"D:\Apps\allx\"));
        let (scope, dir, text) = build_welcome_state(Some(&entry), DEFAULT_ALL, DEFAULT_CURRENT);
        assert_eq!(scope, Scope::All);
        assert_eq!(dir, r"D:\Apps\allx");
        assert!(text.contains(r"D:\Apps\allx"));
    }

    #[test]
    fn no_install_defaults_to_all_users_and_program_files() {
        let (scope, dir, text) = build_welcome_state(None, DEFAULT_ALL, DEFAULT_CURRENT);
        assert_eq!(scope, Scope::All);
        assert_eq!(dir, DEFAULT_ALL);
        assert!(text.contains("请选择安装范围"));

        // Existing entry without a location falls back to its own scope default.
        let entry = arp(Scope::Current, None);
        let (scope, dir, _) = build_welcome_state(Some(&entry), DEFAULT_ALL, DEFAULT_CURRENT);
        assert_eq!(scope, Scope::Current);
        assert_eq!(dir, DEFAULT_CURRENT);
    }

    #[test]
    fn options_focus_targets_the_selected_radio() {
        assert_eq!(options_focus_control_id(Scope::All), ID_RADIO_ALL);
        assert_eq!(options_focus_control_id(Scope::Current), ID_RADIO_CURRENT);
    }

    #[test]
    fn stale_radio_click_cannot_override_the_checked_scope() {
        // Focusing an unchecked BS_AUTORADIOBUTTON can emit BN_CLICKED for it
        // (Windows sent ID_RADIO_ALL when the current-user radio was checked).
        assert_eq!(radio_click_scope(ID_RADIO_ALL, Scope::Current), None);
        assert_eq!(radio_click_scope(ID_RADIO_CURRENT, Scope::All), None);
        assert_eq!(radio_click_scope(ID_EDIT_DIR, Scope::Current), None);

        // Real clicks arrive after the radio state has switched.
        assert_eq!(
            radio_click_scope(ID_RADIO_CURRENT, Scope::Current),
            Some(Scope::Current)
        );
        assert_eq!(
            radio_click_scope(ID_RADIO_ALL, Scope::All),
            Some(Scope::All)
        );
    }
}
