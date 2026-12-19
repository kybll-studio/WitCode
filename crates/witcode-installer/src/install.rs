//! Install execution: upgrade planning, pre-uninstall, MSI invocation,
//! uninstaller deployment, ARP rewrite, elevation worker hand-off and silent
//! mode orchestration.

use crate::args::{read_result_file, ElevatedInstallArgs, SilentInstallArgs, WorkerResult};
use crate::fsutil;
use crate::msiexec;
use crate::pathcheck;
use crate::plan::{self, InstallDecision};
use crate::process;
use crate::registry;
use crate::sys;
use crate::{Scope, UNINSTALLER_EXE_NAME};
use std::fs;
use std::path::{Path, PathBuf};

/// Embedded payload handed to the install flow by `witcode-setup.exe`.
#[derive(Debug, Clone, Copy)]
pub struct InstallPayload {
    pub version: &'static str,
    pub msi_bytes: &'static [u8],
    pub uninstaller_bytes: &'static [u8],
    pub has_payload: bool,
}

impl InstallPayload {
    /// Returns an error when the binary was built without embedded payloads.
    pub fn ensure_available(&self) -> Result<(), String> {
        if !self.has_payload || self.msi_bytes.is_empty() || self.uninstaller_bytes.is_empty() {
            Err(
                "此安装程序未内嵌安装文件，无法安装。请使用正式发布的 WitCode 安装程序。"
                    .to_string(),
            )
        } else {
            Ok(())
        }
    }
}

/// Progress stages posted to the UI / displayed as labels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InstallStage {
    Preparing,
    ClosingProcesses,
    UninstallingOld,
    WritingFiles,
    Installing,
    Finalizing,
    RequestingElevation,
}

impl InstallStage {
    /// Chinese status line shown on the progress page.
    pub fn label(self) -> &'static str {
        match self {
            Self::Preparing => "正在准备安装...",
            Self::ClosingProcesses => "正在关闭正在运行的 WitCode...",
            Self::UninstallingOld => "正在卸载现有版本，请稍候...",
            Self::WritingFiles => "正在准备安装文件...",
            Self::Installing => "正在安装 WitCode，请稍候...",
            Self::Finalizing => "正在完成安装配置...",
            Self::RequestingElevation => "正在请求管理员权限并安装 WitCode，请稍候...",
        }
    }
}

/// Resolved options for one install attempt.
#[derive(Debug, Clone)]
pub struct InstallOptions {
    pub scope: Scope,
    /// Raw or canonical target directory (validated again by `perform_install`).
    pub dir: String,
    /// Absolute path of the msiexec log. Deleted on success, kept on failure.
    pub log_path: PathBuf,
}

/// Default log path for an install, using the embedded version.
pub fn default_log_path(payload: &InstallPayload) -> PathBuf {
    fsutil::default_setup_log_path(payload.version)
}

/// Normalizes a caller-supplied log path to an absolute path.
pub fn resolve_log_path(opt: Option<&Path>, payload: &InstallPayload) -> PathBuf {
    match opt {
        Some(p) if !p.as_os_str().is_empty() => fsutil::absolutize_path(p),
        _ => default_log_path(payload),
    }
}

/// Validates and canonicalizes the requested target directory.
pub fn validate_requested_target(dir: Option<&str>, scope: Scope) -> Result<String, String> {
    let raw = match dir {
        Some(d) => d.to_string(),
        None => sys::default_install_dir(scope),
    };
    pathcheck::validate_target_for_install(&raw, scope)
}

/// Performs the install inside the current (possibly elevated) process.
///
/// `progress` is invoked from the calling thread; GUI callers run this on a
/// background thread and forward stages to the UI with `PostMessageW`.
pub fn perform_install(
    opts: &InstallOptions,
    payload: &InstallPayload,
    progress: &dyn Fn(InstallStage),
) -> Result<(), String> {
    progress(InstallStage::Preparing);
    payload.ensure_available()?;

    // Re-validate the path in the process that actually writes to disk. For
    // elevated workers this repeats the UI validation with the admin token.
    let canonical = pathcheck::validate_target_for_install(&opts.dir, opts.scope)?;
    let log_path = &opts.log_path;

    let installed_entry = registry::read_installed_info();
    let snapshot = installed_entry.as_ref().map(|e| e.snapshot());
    let decision = plan::decide_install(payload.version, opts.scope, &canonical, snapshot.as_ref());

    match decision {
        InstallDecision::RejectDowngrade { installed_version } => {
            return Err(plan::downgrade_message(&installed_version));
        }
        InstallDecision::FreshInstall | InstallDecision::UpgradeInPlace => {
            progress(InstallStage::ClosingProcesses);
            let _ = process::terminate_witcode_processes(Path::new(&canonical), &[], &[]);
        }
        InstallDecision::PreUninstall {
            product_code,
            old_install_dir,
            old_scope,
            ..
        } => {
            let product_code = product_code.ok_or_else(|| {
                "检测到已安装的 WitCode，但无法从现有卸载信息确定 MSI 产品代码，无法自动卸载旧版本。请先手动卸载现有版本后重试。"
                    .to_string()
            })?;
            pre_uninstall_existing(
                &product_code,
                old_scope,
                old_install_dir.as_deref(),
                &canonical,
                log_path,
                progress,
            )?;
        }
    }

    // --- Install the new MSI -------------------------------------------------
    progress(InstallStage::WritingFiles);
    let msi_path = fsutil::default_setup_msi_temp_path(payload.version);
    fsutil::remove_file_if_exists(&msi_path);
    if let Err(e) = fsutil::write_bytes(&msi_path, payload.msi_bytes) {
        fsutil::remove_file_if_exists(&msi_path);
        return Err(format!("无法写入临时安装文件 {}：{e}", msi_path.display()));
    }
    if let Some(parent) = log_path.parent() {
        if !parent.as_os_str().is_empty() {
            let _ = fs::create_dir_all(parent);
        }
    }
    fsutil::remove_file_if_exists(log_path);

    let msi_path_str = msi_path.to_string_lossy();
    let log_path_str = log_path.to_string_lossy();
    let args_line =
        msiexec::install_args_line(&msi_path_str, opts.scope, &canonical, &log_path_str);
    progress(InstallStage::Installing);
    let exit_result = sys::run_msiexec(&args_line);
    // The temporary MSI is always removed, on success and on failure.
    fsutil::remove_file_if_exists(&msi_path);
    let exit_code = match exit_result {
        Ok(code) => code,
        Err(e) => return Err(format!("{e}\n日志：{}", log_path.display())),
    };
    if !msiexec::is_install_success(exit_code) {
        return Err(msiexec::describe_install_failure(exit_code, log_path));
    }

    // --- Post-install: uninstaller copy + ARP rewrite ------------------------
    progress(InstallStage::Finalizing);
    let install_dir = Path::new(&canonical);
    let uninstaller_path = install_dir.join(UNINSTALLER_EXE_NAME);
    if let Err(e) = fsutil::write_bytes(&uninstaller_path, payload.uninstaller_bytes) {
        return Err(format!(
            "安装已完成，但无法写入卸载程序 {}：{e}\n日志：{}",
            uninstaller_path.display(),
            log_path.display()
        ));
    }
    if let Err(e) = registry::finalize_arp(opts.scope, install_dir, payload.version) {
        return Err(format!("{e}\n日志：{}", log_path.display()));
    }

    // Success: remove the msiexec log (failure logs are retained).
    fsutil::remove_file_if_exists(log_path);
    Ok(())
}

/// Pre-uninstalls an existing product with `msiexec /x`, then cleans stale ARP
/// keys and leftover directories before the new MSI is installed.
fn pre_uninstall_existing(
    product_code: &str,
    old_scope: Option<Scope>,
    old_install_dir: Option<&str>,
    new_target: &str,
    log_path: &Path,
    progress: &dyn Fn(InstallStage),
) -> Result<(), String> {
    let old_dir_canonical = old_install_dir.and_then(pathcheck::normalize_registered_path);

    // 1. Stop processes under the old directory (and the new target/fallback).
    progress(InstallStage::ClosingProcesses);
    let mut extras: Vec<PathBuf> = Vec::new();
    if let Some(d) = &old_dir_canonical {
        extras.push(PathBuf::from(d));
    }
    let _ = process::terminate_witcode_processes(Path::new(new_target), &extras, &[]);

    // 2. Run msiexec /x on the previously installed ProductCode. The same log
    //    path is used as for the new install so failure messages always point
    //    at the documented %TEMP%\WitCode-Setup-<version>.log file.
    progress(InstallStage::UninstallingOld);
    fsutil::remove_file_if_exists(log_path);
    let args_line = msiexec::uninstall_args_line(product_code, &log_path.to_string_lossy());
    let exit_code = sys::run_msiexec(&args_line)
        .map_err(|e| format!("无法卸载现有版本：{e}\n日志：{}", log_path.display()))?;
    if !msiexec::is_uninstall_success(exit_code) {
        return Err(format!(
            "无法卸载现有版本：{}",
            msiexec::describe_uninstall_failure(exit_code, log_path)
        ));
    }

    // 3. Clean stale ARP key in the old hive (in-app updates can leave a key).
    let preferred_machine = old_scope != Some(Scope::Current);
    if let Err(e) = registry::cleanup_arp_keys(preferred_machine) {
        return Err(format!("已卸载现有版本，但清理旧注册表项失败：{e}"));
    }

    // 4. Remove leftover files of the old installation directory.
    if let Some(old_dir) = old_install_dir {
        let safe_old = pathcheck::validate_uninstall_root_runtime(old_dir)?;
        if Path::new(&safe_old).exists() {
            fsutil::remove_dir_all_force(Path::new(&safe_old))
                .map_err(|e| format!("已卸载现有版本，但无法清理旧安装目录：{e}"))?;
        }
    }

    // 5. Remove Velopack's LocalAppData fallback/staging directory if left over.
    if let Some(fallback) = sys::velopack_fallback_dir() {
        let fallback_str = fallback.to_string_lossy();
        // Only ever touch the well-known `<LocalAppData>\WitCode` directory.
        let expected = sys::env_var_os("LOCALAPPDATA")
            .map(|base| format!(r"{}\WitCode", base.trim_end_matches(['\\', '/'])));
        if expected
            .as_deref()
            .map(|e| pathcheck::dirs_equal(e, &fallback_str))
            .unwrap_or(false)
            && fallback.exists()
        {
            fsutil::remove_dir_all_force(&fallback)
                .map_err(|e| format!("已卸载现有版本，但无法清理旧的回退目录：{e}"))?;
        }
    }
    Ok(())
}

/// Installs using the current process, or hands off to the elevated worker
/// (`--elevated-install`) when installing for all users without elevation.
pub fn install_target(
    scope: Scope,
    canonical_dir: &str,
    log_path: &Path,
    payload: &InstallPayload,
    progress: &dyn Fn(InstallStage),
) -> Result<(), String> {
    if scope == Scope::All && !sys::is_elevated() {
        progress(InstallStage::RequestingElevation);
        install_via_elevated_worker(canonical_dir, log_path, payload.version)
    } else {
        let opts = InstallOptions {
            scope,
            dir: canonical_dir.to_string(),
            log_path: log_path.to_path_buf(),
        };
        perform_install(&opts, payload, progress)
    }
}

/// Launches `witcode-setup.exe --elevated-install ...` with UAC, waits for it
/// and reads the result file.
pub fn install_via_elevated_worker(
    canonical_dir: &str,
    log_path: &Path,
    version: &str,
) -> Result<(), String> {
    let exe = sys::current_exe_normalized()?;
    let result_path = fsutil::default_worker_result_path(version);
    fsutil::remove_file_if_exists(&result_path);
    let args = crate::args::elevated_worker_args(
        Scope::All,
        canonical_dir,
        &result_path.to_string_lossy(),
        &log_path.to_string_lossy(),
    );
    let params = msiexec::render_parameters(&args);
    let wait_result = sys::shell_execute_runas(
        &exe,
        &params,
        windows_sys::Win32::UI::WindowsAndMessaging::SW_HIDE,
        true,
    );
    let outcome = match wait_result {
        Ok(exit_code) => match read_result_file(&result_path) {
            Ok(WorkerResult::Ok) => Ok(()),
            Ok(WorkerResult::Err(reason)) => Err(reason),
            Err(_) => Err(format!(
                "管理员安装进程未返回有效结果（退出代码 {exit_code}）。\n日志：{}",
                log_path.display()
            )),
        },
        Err(e) => Err(e.user_message()),
    };
    fsutil::remove_file_if_exists(&result_path);
    outcome
}

/// Top-level silent install flow (no UI). Elevation is requested via the
/// worker when needed; the final outcome is returned for the result file.
pub fn run_silent_flow(
    args: &SilentInstallArgs,
    payload: &InstallPayload,
) -> (WorkerResult, PathBuf) {
    let log_path = resolve_log_path(args.log.as_deref(), payload);
    let result = validate_requested_target(args.dir.as_deref(), args.scope).and_then(|canonical| {
        payload.ensure_available()?;
        let ignore = |_: InstallStage| {};
        install_target(args.scope, &canonical, &log_path, payload, &ignore)
    });
    let outcome = match result {
        Ok(()) => WorkerResult::Ok,
        Err(reason) => WorkerResult::Err(reason),
    };
    (outcome, log_path)
}

/// Body of the internal `--elevated-install` worker process.
pub fn execute_elevated_worker(
    args: &ElevatedInstallArgs,
    payload: &InstallPayload,
) -> WorkerResult {
    if !sys::is_elevated() {
        return WorkerResult::Err("提权安装进程缺少管理员权限，无法继续安装。".to_string());
    }
    let result =
        pathcheck::validate_target_for_install(&args.dir, args.scope).and_then(|canonical| {
            payload.ensure_available()?;
            let opts = InstallOptions {
                scope: args.scope,
                dir: canonical,
                log_path: args.log.clone(),
            };
            let ignore = |_: InstallStage| {};
            perform_install(&opts, payload, &ignore)
        });
    match result {
        Ok(()) => WorkerResult::Ok,
        Err(reason) => WorkerResult::Err(reason),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stage_labels_are_non_empty_chinese() {
        for stage in [
            InstallStage::Preparing,
            InstallStage::ClosingProcesses,
            InstallStage::UninstallingOld,
            InstallStage::WritingFiles,
            InstallStage::Installing,
            InstallStage::Finalizing,
            InstallStage::RequestingElevation,
        ] {
            assert!(!stage.label().is_empty());
        }
        assert!(InstallStage::Installing.label().contains("安装"));
    }

    #[test]
    fn payload_availability_check() {
        let empty = InstallPayload {
            version: "1.0.0",
            msi_bytes: &[],
            uninstaller_bytes: &[],
            has_payload: false,
        };
        assert!(empty.ensure_available().is_err());
        let full = InstallPayload {
            version: "1.0.0",
            msi_bytes: b"msi",
            uninstaller_bytes: b"exe",
            has_payload: true,
        };
        assert!(full.ensure_available().is_ok());
        let half = InstallPayload {
            msi_bytes: b"msi",
            uninstaller_bytes: &[],
            has_payload: true,
            ..full
        };
        assert!(half.ensure_available().is_err());
    }

    #[test]
    fn log_path_resolution_uses_default_when_missing() {
        let payload = InstallPayload {
            version: "9.9.9-test",
            msi_bytes: &[],
            uninstaller_bytes: &[],
            has_payload: false,
        };
        let default = resolve_log_path(None, &payload);
        assert!(default.ends_with("WitCode-Setup-9.9.9-test.log"));
        let explicit = resolve_log_path(Some(Path::new(r"C:\Temp\custom.log")), &payload);
        assert_eq!(explicit, PathBuf::from(r"C:\Temp\custom.log"));
    }
}
