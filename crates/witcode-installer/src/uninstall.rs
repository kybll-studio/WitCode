//! Uninstaller launcher and `%TEMP%` worker core.
//!
//! Launcher (`uninstall.exe` in the install directory):
//! 1. reads HKLM/HKCU `MSI:WitCode` (HKLM => machine scope, HKCU => current user)
//! 2. resolves the MSI ProductCode
//! 3. copies itself to `%TEMP%\WitCode-uninstall-<pid>-<rand>.exe`
//! 4. starts the copy via UAC (`runas`) for machine scope without elevation, or
//!    via CreateProcess otherwise
//! 5. exits; in `--silent` mode it waits for the copy and returns its exit code
//!
//! Temp copy:
//! - optional confirmation window (GUI only), marquee progress, completion/error
//! - terminates processes under the install root (and LocalAppData fallback)
//! - runs `msiexec /x <GUID> /qn /norestart /l*v <log>` (0/3010/1605 = success)
//! - removes ARP keys in both hives, removes root + fallback leftovers
//! - deletes the log on success and self-deletes via a detached cmd command

use crate::args::TempUninstallArgs;
use crate::fsutil;
use crate::guid::normalize_product_code;
use crate::msiexec;
use crate::pathcheck;
use crate::process;
use crate::registry;
use crate::sys;
use crate::{Scope, UNINSTALLER_EXE_NAME};
use std::fs;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Uninstall progress stages.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UninstallStage {
    Preparing,
    ClosingProcesses,
    Uninstalling,
    CleaningRegistry,
    CleaningFiles,
    Finishing,
}

impl UninstallStage {
    pub fn label(self) -> &'static str {
        match self {
            Self::Preparing => "正在准备卸载...",
            Self::ClosingProcesses => "正在关闭正在运行的 WitCode...",
            Self::Uninstalling => "正在卸载 WitCode...",
            Self::CleaningRegistry => "正在清理注册表项...",
            Self::CleaningFiles => "正在清理残留文件...",
            Self::Finishing => "正在完成卸载...",
        }
    }
}

/// Options for the temp-copy uninstall core.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UninstallOptions {
    pub root: String,
    pub product_code: String,
    pub machine: bool,
    pub log_path: PathBuf,
    /// In silent mode the original launcher may still be running as
    /// `<root>\uninstall.exe` while waiting for our exit code. In that case the
    /// locked `uninstall.exe` is left in place and removed by a deferred cmd
    /// command right after the launcher exits.
    pub allow_deferred_launcher_cleanup: bool,
}

impl UninstallOptions {
    /// Builds core options from parsed `--from-temp` arguments.
    pub fn from_temp_args(args: &TempUninstallArgs) -> Self {
        Self {
            root: args.root.to_string_lossy().into_owned(),
            product_code: args.product_code.clone(),
            machine: args.machine,
            log_path: fsutil::absolutize_path(&args.log),
            allow_deferred_launcher_cleanup: args.silent,
        }
    }
}

/// Default uninstall log path shown in errors and deleted on success.
pub fn default_log_path(version: Option<&str>) -> PathBuf {
    fsutil::absolutize_path(&fsutil::default_uninstall_log_path(version))
}

/// Pure predicate used in tests: how a non-zero msiexec code is handled.
pub fn is_success_code(code: u32) -> bool {
    msiexec::is_uninstall_success(code)
}

/// Runs the uninstall core. Returns `Ok(())` when the product, ARP keys and
/// files have been removed (deferred launcher cleanup is scheduled as needed).
pub fn perform_uninstall(
    opts: &UninstallOptions,
    progress: &dyn Fn(UninstallStage),
) -> Result<(), String> {
    progress(UninstallStage::Preparing);
    let canonical_root = pathcheck::validate_uninstall_root_runtime(&opts.root)?;
    let product_code = normalize_product_code(&opts.product_code)
        .ok_or_else(|| format!("无效的产品代码：{}", opts.product_code))?;
    let log_path = fsutil::absolutize_path(&opts.log_path);
    let log_str = log_path.to_string_lossy().to_string();

    // 1. Stop WitCode processes under the install root. We intentionally do not
    //    terminate `uninstall.exe` so a silent launcher waiting for our exit
    //    code survives; its locked image is handled during cleanup.
    progress(UninstallStage::ClosingProcesses);
    let _ = process::terminate_witcode_processes(
        Path::new(&canonical_root),
        &[],
        &[UNINSTALLER_EXE_NAME],
    );

    // 2. msiexec /x on the resolved ProductCode.
    progress(UninstallStage::Uninstalling);
    if let Some(parent) = log_path.parent() {
        if !parent.as_os_str().is_empty() {
            let _ = fs::create_dir_all(parent);
        }
    }
    fsutil::remove_file_if_exists(&log_path);
    let args_line = msiexec::uninstall_args_line(&product_code, &log_str);
    let exit_code =
        sys::run_msiexec(&args_line).map_err(|e| format!("{e}\n日志：{}", log_path.display()))?;
    if !msiexec::is_uninstall_success(exit_code) {
        return Err(msiexec::describe_uninstall_failure(exit_code, &log_path));
    }

    // 3. Remove ARP keys from both hives (scope hive first), including partial
    //    keys left behind by in-app Velopack updates.
    progress(UninstallStage::CleaningRegistry);
    registry::cleanup_arp_keys(opts.machine)
        .map_err(|e| format!("{e}\n日志：{}", log_path.display()))?;

    // 4. Recursively remove leftovers under <root>.
    progress(UninstallStage::CleaningFiles);
    let root = Path::new(&canonical_root);
    let mut deferred_root = false;
    if root.exists() {
        let keep = root.join(UNINSTALLER_EXE_NAME);
        if opts.allow_deferred_launcher_cleanup && keep.exists() {
            fsutil::remove_dir_contents_except_file(root, &keep).map_err(|e| {
                format!(
                    "卸载已完成，但无法清理安装目录：{e}\n日志：{}",
                    log_path.display()
                )
            })?;
            fsutil::schedule_deferred_dir_cleanup(root);
            deferred_root = true;
        } else {
            fsutil::remove_dir_all_force(root).map_err(|e| {
                format!(
                    "卸载已完成，但无法删除残留文件：{e}\n日志：{}",
                    log_path.display()
                )
            })?;
        }
    }

    // 5. Clean Velopack's %LocalAppData%\WitCode fallback/staging directory if
    //    it differs from <root> and still exists.
    if let Some(fallback) = sys::velopack_fallback_dir() {
        let fallback_str = fallback.to_string_lossy().to_string();
        let same_as_root = pathcheck::dirs_equal(&fallback_str, &canonical_root);
        if !same_as_root && fallback.exists() {
            if deferred_root && pathcheck::is_same_or_within(&canonical_root, &fallback_str) {
                // Root (still holding the locked launcher) is inside fallback;
                // the deferred root cleanup handles it.
            } else {
                fsutil::remove_dir_all_force(&fallback).map_err(|e| {
                    format!(
                        "卸载已完成，但无法清理回退目录：{e}\n日志：{}",
                        log_path.display()
                    )
                })?;
            }
        }
    }

    // 6. Success: delete the msiexec log (failure logs are retained).
    progress(UninstallStage::Finishing);
    fsutil::remove_file_if_exists(&log_path);
    Ok(())
}

/// Schedules deletion of the temp copy itself. Must be called immediately
/// before the temp-copy process exits.
pub fn schedule_temp_self_delete(temp_exe: &Path) {
    fsutil::schedule_self_delete(temp_exe);
}

/// Silent execution inside the temp copy. Returns the process exit code (0/1).
pub fn run_silent_temp(args: &TempUninstallArgs) -> i32 {
    let opts = UninstallOptions::from_temp_args(args);
    let ignore = |_: UninstallStage| {};
    let result = perform_uninstall(&opts, &ignore);
    if let Err(e) = &result {
        eprintln!("{e}");
    }
    if let Ok(exe) = sys::current_exe_normalized() {
        schedule_temp_self_delete(&exe);
    }
    if result.is_ok() {
        0
    } else {
        1
    }
}

/// Launcher entry point used by `uninstall.exe` (no args) and `--silent`.
///
/// `report_error` displays a user-facing error (MessageBox for GUI, no-op for
/// silent). Returns the exit code for the launcher process.
pub fn run_launcher(silent: bool, report_error: &dyn Fn(&str)) -> i32 {
    match launcher_inner(silent) {
        Ok(code) => code,
        Err(message) => {
            if !silent {
                report_error(&message);
            }
            eprintln!("{message}");
            1
        }
    }
}

fn launcher_inner(silent: bool) -> Result<i32, String> {
    let exe = sys::current_exe_normalized()?;
    let root = exe
        .parent()
        .ok_or_else(|| "无法确定 WitCode 的安装目录。".to_string())?
        .to_path_buf();

    let entry = registry::read_installed_info()
        .ok_or_else(|| "找不到 WitCode 的卸载信息，可能已经卸载。".to_string())?;
    let product_code = entry
        .product_code()
        .ok_or_else(|| "无法确定 WitCode 的卸载产品代码，卸载无法继续。".to_string())?;
    let machine = entry.hive == Scope::All;
    let log_path = default_log_path(entry.display_version.as_deref());

    let temp_exe = sys::copy_self_to_temp(&exe)?;
    let root_str = root.to_string_lossy().to_string();
    let log_str = log_path.to_string_lossy().to_string();
    let argv =
        crate::args::temp_uninstall_args(&root_str, &product_code, machine, &log_str, silent);
    let params = msiexec::render_parameters(&argv);

    let launched = if machine && !sys::is_elevated() {
        sys::shell_execute_runas(
            &temp_exe,
            &params,
            if silent {
                windows_sys::Win32::UI::WindowsAndMessaging::SW_HIDE
            } else {
                windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL
            },
            silent,
        )
        .map_err(|e| match e {
            sys::ElevateError::Cancelled => "已取消管理员授权（UAC），卸载未完成。".to_string(),
            other => format!("无法以管理员权限启动卸载程序：{}", other.user_message()),
        })
    } else {
        spawn_temp_copy(&temp_exe, &argv, silent)
    };

    match launched {
        Ok(code) => {
            if silent {
                // Best-effort cleanup in case the temp copy could not remove itself.
                let _ = fs::remove_file(&temp_exe);
            }
            Ok(code as i32)
        }
        Err(e) => {
            fsutil::remove_file_if_exists(&temp_exe);
            Err(e)
        }
    }
}

/// Starts the `%TEMP%` copy with CreateProcess (via std::process::Command).
/// In silent mode the launcher waits and propagates the exit code. In GUI mode
/// it returns immediately; the copy shows its own UI.
fn spawn_temp_copy(temp_exe: &Path, argv: &[String], silent: bool) -> Result<u32, String> {
    let mut cmd = Command::new(temp_exe);
    cmd.args(argv)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW);
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("无法启动卸载程序副本：{e}"))?;
    if silent {
        let status = child
            .wait()
            .map_err(|e| format!("等待卸载程序结束失败：{e}"))?;
        Ok(status.code().unwrap_or(1) as u32)
    } else {
        // Dropping Child does not terminate it; the copy lives on in its own UI.
        drop(child);
        Ok(0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stage_labels_cover_all_stages() {
        for stage in [
            UninstallStage::Preparing,
            UninstallStage::ClosingProcesses,
            UninstallStage::Uninstalling,
            UninstallStage::CleaningRegistry,
            UninstallStage::CleaningFiles,
            UninstallStage::Finishing,
        ] {
            assert!(!stage.label().is_empty());
        }
    }

    #[test]
    fn options_from_temp_args_preserve_flags() {
        let args = TempUninstallArgs {
            root: PathBuf::from(r"C:\Program Files\WitCode"),
            product_code: "{176DA09D-79F0-4241-BD7A-DDEEC69E59E9}".into(),
            machine: true,
            log: PathBuf::from(r"C:\Temp\u.log"),
            silent: true,
        };
        let opts = UninstallOptions::from_temp_args(&args);
        assert_eq!(opts.root, r"C:\Program Files\WitCode");
        assert_eq!(opts.product_code, args.product_code);
        assert!(opts.machine);
        assert_eq!(opts.log_path, PathBuf::from(r"C:\Temp\u.log"));
        assert!(opts.allow_deferred_launcher_cleanup);

        let gui = UninstallOptions::from_temp_args(&TempUninstallArgs {
            silent: false,
            ..args
        });
        assert!(!gui.allow_deferred_launcher_cleanup);
    }

    #[test]
    fn success_codes_match_policy() {
        assert!(is_success_code(0));
        assert!(is_success_code(3010));
        assert!(is_success_code(1605));
        assert!(!is_success_code(1603));
        assert!(!is_success_code(1602));
    }

    #[test]
    fn default_log_path_uses_version_or_unknown() {
        let p = default_log_path(Some("1.2.3"));
        assert!(p.is_absolute());
        assert!(p.ends_with("WitCode-Uninstall-1.2.3.log"));
        let p2 = default_log_path(None);
        assert!(p2.ends_with("WitCode-Uninstall-unknown.log"));
    }
}
