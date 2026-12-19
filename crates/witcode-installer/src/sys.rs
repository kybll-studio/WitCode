//! Thin wrappers around the Win32 APIs used by the installer/uninstaller.

use crate::Scope;
use std::ffi::c_void;
use std::mem::size_of;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::ptr;

use windows_sys::Win32::Foundation::{CloseHandle, GetLastError, HANDLE, HWND};
use windows_sys::Win32::Security::{
    GetTokenInformation, TokenElevation, TOKEN_ELEVATION, TOKEN_QUERY,
};
use windows_sys::Win32::Storage::FileSystem::{
    GetDiskFreeSpaceExW, MoveFileExW, MOVEFILE_DELAY_UNTIL_REBOOT,
};
use windows_sys::Win32::System::Environment::ExpandEnvironmentStringsW;
use windows_sys::Win32::System::Threading::{
    GetCurrentProcess, GetExitCodeProcess, OpenProcessToken, WaitForSingleObject, INFINITE,
};
use windows_sys::Win32::UI::Shell::{ShellExecuteExW, ShellExecuteW, SHELLEXECUTEINFOW};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    MessageBoxW, MB_ICONERROR, MB_ICONINFORMATION, MB_ICONWARNING, MB_OK, SW_SHOWNORMAL,
};

const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const ERROR_CANCELLED: u32 = 1223;
const SEE_MASK_NOCLOSEPROCESS: u32 = 0x0000_0040;
const SEE_MASK_FLAG_NO_UI: u32 = 0x0000_0400;

/// Converts a Rust string to a NUL-terminated UTF-16 vector.
pub fn to_wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Converts a NUL-terminated UTF-16 slice to a lossy Rust string.
pub fn from_wide(s: &[u16]) -> String {
    let end = s.iter().position(|&c| c == 0).unwrap_or(s.len());
    String::from_utf16_lossy(&s[..end])
}

/// Reads an environment variable as a non-empty string.
pub fn env_var_os(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.trim().is_empty())
}

/// `%SystemRoot%` (falling back to `%windir%`).
pub fn system_root_dir() -> Option<String> {
    env_var_os("SystemRoot").or_else(|| env_var_os("windir"))
}

/// Default installation directory for the given scope, using real environment
/// variables with conservative fallbacks.
pub fn default_install_dir(scope: Scope) -> String {
    let system_root = system_root_dir().unwrap_or_else(|| r"C:\Windows".to_string());
    let system_drive = system_root
        .get(..2)
        .filter(|d| d.as_bytes().get(1) == Some(&b':'))
        .map(str::to_string)
        .unwrap_or_else(|| r"C:".to_string());
    let program_files =
        env_var_os("ProgramFiles").unwrap_or_else(|| format!(r"{system_drive}\Program Files"));
    let local_app_data = env_var_os("LOCALAPPDATA")
        .or_else(|| {
            env_var_os("USERPROFILE")
                .map(|p| format!(r"{}\AppData\Local", p.trim_end_matches('\\')))
        })
        .unwrap_or_else(|| format!(r"{system_drive}\Users\Default\AppData\Local"));
    scope.default_dir(&program_files, &local_app_data)
}

/// Velopack's `%LocalAppData%\WitCode` fallback/staging directory, when the
/// environment variable is available.
pub fn velopack_fallback_dir() -> Option<PathBuf> {
    env_var_os("LOCALAPPDATA")
        .map(|base| Path::new(base.trim_end_matches(['\\', '/'])).join(crate::PRODUCT_NAME))
}

/// Expands `%VAR%` with `ExpandEnvironmentStringsW`; on API failure returns the
/// input unchanged.
pub fn expand_environment_strings(input: &str) -> String {
    let wide = to_wide(input);
    unsafe {
        let needed = ExpandEnvironmentStringsW(wide.as_ptr(), ptr::null_mut(), 0);
        if needed == 0 {
            return input.to_string();
        }
        let mut buf = vec![0u16; needed as usize + 1];
        let written = ExpandEnvironmentStringsW(wide.as_ptr(), buf.as_mut_ptr(), buf.len() as u32);
        if written == 0 || written as usize > buf.len() {
            return input.to_string();
        }
        from_wide(&buf[..written as usize])
    }
}

/// Calls `GetFullPathNameW` and returns the normalized path.
pub fn get_full_path_name(input: &str) -> Result<String, String> {
    let wide = to_wide(input);
    unsafe {
        let needed = windows_sys::Win32::Storage::FileSystem::GetFullPathNameW(
            wide.as_ptr(),
            0,
            ptr::null_mut(),
            ptr::null_mut(),
        );
        if needed == 0 {
            return Err(format!(
                "GetFullPathNameW 失败（错误代码 {}）",
                GetLastError()
            ));
        }
        let mut buf = vec![0u16; needed as usize + 1];
        let written = windows_sys::Win32::Storage::FileSystem::GetFullPathNameW(
            wide.as_ptr(),
            buf.len() as u32,
            buf.as_mut_ptr(),
            ptr::null_mut(),
        );
        if written == 0 || written as usize >= buf.len() {
            return Err(format!(
                "GetFullPathNameW 失败（错误代码 {}）",
                GetLastError()
            ));
        }
        Ok(from_wide(&buf[..written as usize]))
    }
}

/// Free bytes available to the caller on the volume containing the nearest
/// existing ancestor directory of `path`.
pub fn free_space_for_nearest_existing(path: &str) -> Option<u64> {
    let mut current = Some(Path::new(path));
    while let Some(p) = current {
        if p.exists() {
            // GetDiskFreeSpaceExW requires a directory; if the target exists as
            // a file, fall through to its parent.
            if p.is_dir() {
                let wide = to_wide(&p.to_string_lossy());
                let mut available = 0u64;
                let ok = unsafe {
                    GetDiskFreeSpaceExW(
                        wide.as_ptr(),
                        &mut available,
                        ptr::null_mut(),
                        ptr::null_mut(),
                    )
                };
                return if ok != 0 { Some(available) } else { None };
            }
        }
        current = p.parent();
    }
    None
}

/// Best-effort `MoveFileExW(..., MOVEFILE_DELAY_UNTIL_REBOOT)` deletion used as
/// a fallback when the detached `cmd.exe` self-delete cannot be spawned.
pub fn move_file_delay_delete(path: &Path) -> bool {
    let wide = to_wide(&path.to_string_lossy());
    unsafe { MoveFileExW(wide.as_ptr(), ptr::null(), MOVEFILE_DELAY_UNTIL_REBOOT) != 0 }
}

/// True when the current process token is elevated.
pub fn is_elevated() -> bool {
    unsafe {
        let mut token: HANDLE = ptr::null_mut();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 {
            return false;
        }
        let mut elevation: TOKEN_ELEVATION = std::mem::zeroed();
        let mut returned = 0u32;
        let ok = GetTokenInformation(
            token,
            TokenElevation,
            &mut elevation as *mut _ as *mut c_void,
            size_of::<TOKEN_ELEVATION>() as u32,
            &mut returned,
        );
        CloseHandle(token);
        ok != 0 && elevation.TokenIsElevated != 0
    }
}

/// Failure modes of a UAC elevation request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ElevateError {
    /// The user dismissed the UAC prompt (ERROR_CANCELLED / 1223).
    Cancelled,
    /// ShellExecuteExW failed for another reason.
    LaunchFailed(u32),
    /// The elevated process handle was unavailable or wait failed.
    WaitFailed(u32),
}

impl ElevateError {
    /// Friendly Chinese message for UI/result files.
    pub fn user_message(self) -> String {
        match self {
            Self::Cancelled => {
                "已取消管理员授权（UAC）。可改用“仅为我安装”，或重试并允许管理员权限。".to_string()
            }
            Self::LaunchFailed(code) => format!("无法启动管理员进程（错误代码 {code}）。"),
            Self::WaitFailed(code) => format!("等待管理员进程结束失败（错误代码 {code}）。"),
        }
    }
}

/// Starts an executable with the `runas` verb (UAC). When `wait` is true the
/// call blocks until the elevated process exits and returns its exit code;
/// otherwise it returns 0 right after launch.
pub fn shell_execute_runas(
    program: &Path,
    parameters: &str,
    show: i32,
    wait: bool,
) -> Result<u32, ElevateError> {
    let verb = to_wide("runas");
    let file = to_wide(&program.to_string_lossy());
    let params = if parameters.is_empty() {
        None
    } else {
        Some(to_wide(parameters))
    };
    unsafe {
        let mut info: SHELLEXECUTEINFOW = std::mem::zeroed();
        info.cbSize = size_of::<SHELLEXECUTEINFOW>() as u32;
        info.fMask = SEE_MASK_NOCLOSEPROCESS | SEE_MASK_FLAG_NO_UI;
        info.hwnd = ptr::null_mut();
        info.lpVerb = verb.as_ptr();
        info.lpFile = file.as_ptr();
        info.lpParameters = params.as_ref().map_or(ptr::null(), |p| p.as_ptr());
        info.lpDirectory = ptr::null();
        info.nShow = show;
        let ok = ShellExecuteExW(&mut info);
        if ok == 0 {
            let err = GetLastError();
            return Err(if err == ERROR_CANCELLED {
                ElevateError::Cancelled
            } else {
                ElevateError::LaunchFailed(err)
            });
        }
        let process = info.hProcess;
        if process.is_null() {
            if wait {
                return Err(ElevateError::WaitFailed(0));
            }
            return Ok(0);
        }
        if wait {
            let wait_res = WaitForSingleObject(process, INFINITE);
            if wait_res != 0 {
                let err = GetLastError();
                CloseHandle(process);
                return Err(ElevateError::WaitFailed(err));
            }
            let mut exit_code = 0u32;
            let got = GetExitCodeProcess(process, &mut exit_code);
            CloseHandle(process);
            if got == 0 {
                return Err(ElevateError::WaitFailed(GetLastError()));
            }
            Ok(exit_code)
        } else {
            CloseHandle(process);
            Ok(0)
        }
    }
}

/// Launches the installed `WitCode.exe` from the non-elevated outer UI process.
pub fn launch_application(exe: &Path, workdir: &Path) -> Result<(), String> {
    let file = to_wide(&exe.to_string_lossy());
    let dir = to_wide(&workdir.to_string_lossy());
    let result = unsafe {
        ShellExecuteW(
            ptr::null_mut(),
            ptr::null(),
            file.as_ptr(),
            ptr::null(),
            dir.as_ptr(),
            SW_SHOWNORMAL,
        )
    };
    if (result as isize) > 32 {
        Ok(())
    } else {
        Err(format!(
            "ShellExecuteW 失败（错误代码 {}）",
            result as isize
        ))
    }
}

/// Resolves the absolute msiexec path when possible.
pub fn msiexec_program() -> PathBuf {
    let root = system_root_dir().unwrap_or_else(|| r"C:\Windows".to_string());
    let candidate = Path::new(&root).join("System32").join("msiexec.exe");
    if candidate.is_file() {
        candidate
    } else {
        PathBuf::from("msiexec.exe")
    }
}

/// Runs msiexec with a raw MSI-formatted argument string (see
/// `msiexec::install_args_line` / `uninstall_args_line`), waiting for
/// completion. `raw_arg` passes the string to msiexec verbatim instead of
/// letting Rust quote whole tokens like `VELOPACK_INSTALLDIR=<value>` (which
/// msiexec rejects when the value contains spaces). No window is created and
/// stdin/stdout/stderr are not inherited.
pub fn run_msiexec(args_line: &str) -> Result<u32, String> {
    let mut cmd = Command::new(msiexec_program());
    cmd.raw_arg(args_line)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW);
    let status = cmd
        .status()
        .map_err(|e| format!("无法启动 Windows 安装程序（msiexec）：{e}"))?;
    Ok(status.code().unwrap_or(-1) as u32)
}

/// Standard message box with a Chinese text/caption.
#[allow(clippy::not_unsafe_ptr_arg_deref)]
pub fn message_box(owner: HWND, text: &str, caption: &str, flags: u32) -> i32 {
    let text_w = to_wide(text);
    let caption_w = to_wide(caption);
    unsafe { MessageBoxW(owner, text_w.as_ptr(), caption_w.as_ptr(), flags) }
}

/// Error message box.
pub fn show_error_box(owner: HWND, text: &str, caption: &str) {
    message_box(owner, text, caption, MB_OK | MB_ICONERROR);
}

/// Information message box helper (kept for completeness).
#[allow(dead_code)]
pub fn show_info_box(owner: HWND, text: &str, caption: &str) {
    message_box(owner, text, caption, MB_OK | MB_ICONINFORMATION);
}

/// Warning message box helper (kept for completeness).
#[allow(dead_code)]
pub fn show_warning_box(owner: HWND, text: &str, caption: &str) {
    message_box(owner, text, caption, MB_OK | MB_ICONWARNING);
}

/// Copies a self executable into `%TEMP%` with a unique name.
pub fn copy_self_to_temp(self_exe: &Path) -> Result<PathBuf, String> {
    let temp_dir = std::env::temp_dir();
    let _ = std::fs::create_dir_all(&temp_dir);
    let mut last_err = String::new();
    for _ in 0..5 {
        let dest = crate::fsutil::temp_uninstaller_copy_path();
        if dest.exists() {
            continue;
        }
        match std::fs::copy(self_exe, &dest) {
            Ok(_) => return Ok(dest),
            Err(e) => last_err = e.to_string(),
        }
    }
    Err(format!("无法将卸载程序复制到临时目录：{last_err}"))
}

/// Current executable path with `\\?\` prefix stripped when present.
pub fn current_exe_normalized() -> Result<PathBuf, String> {
    let exe = std::env::current_exe().map_err(|e| format!("无法获取当前程序路径：{e}"))?;
    Ok(crate::fsutil::strip_verbatim_prefix(&exe))
}
