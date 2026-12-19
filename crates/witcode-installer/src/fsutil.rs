//! Temporary file naming, recursive cleanup and deferred deletion helpers.

use crate::UNINSTALLER_EXE_NAME;
use std::ffi::OsStr;
use std::fs;
use std::io;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{SystemTime, UNIX_EPOCH};

const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Keeps a version string safe for use inside a file name.
pub fn sanitize_file_component(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.trim().chars() {
        if ch.is_ascii_alphanumeric() || matches!(ch, '.' | '-' | '_') {
            out.push(ch);
        } else {
            out.push('_');
        }
    }
    if out.is_empty() || out.chars().all(|c| c == '.') {
        "unknown".to_string()
    } else {
        out
    }
}

/// `%TEMP%\WitCode-Setup-<version>.log`.
pub fn default_setup_log_path(version: &str) -> PathBuf {
    std::env::temp_dir().join(format!(
        "WitCode-Setup-{}.log",
        sanitize_file_component(version)
    ))
}

/// `%TEMP%\WitCode-Setup-<version>-<pid>.msi`.
pub fn default_setup_msi_temp_path(version: &str) -> PathBuf {
    std::env::temp_dir().join(format!(
        "WitCode-Setup-{}-{}.msi",
        sanitize_file_component(version),
        std::process::id()
    ))
}

/// `%TEMP%\WitCode-Setup-<version>-<pid>-result.txt`.
pub fn default_worker_result_path(version: &str) -> PathBuf {
    std::env::temp_dir().join(format!(
        "WitCode-Setup-{}-{}-result.txt",
        sanitize_file_component(version),
        std::process::id()
    ))
}

/// `%TEMP%\WitCode-Uninstall-<version>.log`.
pub fn default_uninstall_log_path(version: Option<&str>) -> PathBuf {
    let version = version
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .map(sanitize_file_component)
        .unwrap_or_else(|| "unknown".to_string());
    std::env::temp_dir().join(format!("WitCode-Uninstall-{version}.log"))
}

/// A short unique suffix (time nanos + pid) for temp copies.
pub fn unique_suffix() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!("{:x}{:x}", nanos as u64, std::process::id())
}

/// `%TEMP%\WitCode-uninstall-<pid>-<rand>.exe`.
pub fn temp_uninstaller_copy_path() -> PathBuf {
    std::env::temp_dir().join(format!(
        "WitCode-uninstall-{}-{}.exe",
        std::process::id(),
        unique_suffix()
    ))
}

/// Makes a relative path absolute (using `GetFullPathNameW` when available).
pub fn absolutize_path(path: &Path) -> PathBuf {
    if path.is_absolute() {
        return path.to_path_buf();
    }
    let raw = path.to_string_lossy();
    if let Ok(full) = crate::sys::get_full_path_name(&raw) {
        return PathBuf::from(full);
    }
    std::env::current_dir()
        .map(|cwd| cwd.join(path))
        .unwrap_or_else(|_| path.to_path_buf())
}

/// Case-insensitive path equality for cleanup keep-lists.
fn same_path(a: &Path, b: &Path) -> bool {
    let ka = a.to_string_lossy().replace('/', "\\").to_ascii_lowercase();
    let kb = b.to_string_lossy().replace('/', "\\").to_ascii_lowercase();
    ka.trim_end_matches('\\') == kb.trim_end_matches('\\')
}

/// Clears the read-only attribute recursively without following reparse points.
pub fn clear_readonly_recursive(path: &Path) {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return;
    };
    let ft = meta.file_type();
    if ft.is_symlink() {
        return;
    }
    if meta.permissions().readonly() {
        let mut perms = meta.permissions();
        #[allow(clippy::permissions_set_readonly_false)]
        perms.set_readonly(false);
        let _ = fs::set_permissions(path, perms);
    }
    if ft.is_dir() {
        if let Ok(entries) = fs::read_dir(path) {
            for entry in entries.flatten() {
                clear_readonly_recursive(&entry.path());
            }
        }
    }
}

fn remove_entry_force(path: &Path) -> io::Result<()> {
    let meta = match fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    let ft = meta.file_type();
    if ft.is_dir() && !ft.is_symlink() {
        clear_readonly_recursive(path);
        // std::fs::remove_dir_all removes reparse points themselves rather
        // than following them, and retries transient sharing violations.
        match fs::remove_dir_all(path) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e),
        }
    } else {
        if meta.permissions().readonly() {
            let mut perms = meta.permissions();
            #[allow(clippy::permissions_set_readonly_false)]
            perms.set_readonly(false);
            let _ = fs::set_permissions(path, perms);
        }
        let res = if ft.is_dir() {
            fs::remove_dir(path)
        } else {
            fs::remove_file(path)
        };
        match res {
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
            other => other,
        }
    }
}

/// Recursively removes `path`, clearing read-only attributes first and
/// retrying briefly to ride out transient locks after process termination.
pub fn remove_dir_all_force(path: &Path) -> Result<(), String> {
    if !path.exists() {
        return Ok(());
    }
    let meta =
        fs::symlink_metadata(path).map_err(|e| format!("无法读取目录 {}：{e}", path.display()))?;
    if !meta.is_dir() || meta.file_type().is_symlink() {
        return remove_entry_force(path).map_err(|e| format!("无法删除 {}：{e}", path.display()));
    }
    clear_readonly_recursive(path);
    let mut last_err = None;
    for attempt in 0..4 {
        match fs::remove_dir_all(path) {
            Ok(()) => return Ok(()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(e) => {
                last_err = Some(e);
                if attempt < 3 {
                    std::thread::sleep(std::time::Duration::from_millis(150));
                    clear_readonly_recursive(path);
                }
            }
        }
    }
    Err(format!(
        "无法删除目录 {}：{}",
        path.display(),
        last_err.map(|e| e.to_string()).unwrap_or_default()
    ))
}

/// Deletes every entry under `root` except `keep_file` (a direct child),
/// leaving `root` itself in place. Used for silent uninstallation where the
/// launcher is still executing `<root>\uninstall.exe` and waiting for us: the
/// remaining file and directory are removed by a deferred `cmd.exe` command
/// once the launcher exits and releases the image lock.
pub fn remove_dir_contents_except_file(root: &Path, keep_file: &Path) -> Result<(), String> {
    let entries =
        fs::read_dir(root).map_err(|e| format!("无法读取目录 {}：{e}", root.display()))?;
    for entry in entries {
        let entry = entry.map_err(|e| format!("无法读取目录 {}：{e}", root.display()))?;
        let path = entry.path();
        if same_path(&path, keep_file) {
            continue;
        }
        remove_entry_force(&path).map_err(|e| format!("无法删除 {}：{e}", path.display()))?;
    }
    if !keep_file.exists() {
        // Nothing was kept: try to remove the now-empty root as well.
        match fs::remove_dir(root) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(format!("无法删除目录 {}：{e}", root.display())),
        }
    }
    Ok(())
}

fn spawn_hidden_cmd(raw_args: &str) -> io::Result<()> {
    let mut cmd = Command::new("cmd.exe");
    cmd.raw_arg(raw_args)
        .creation_flags(CREATE_NO_WINDOW)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let mut child = cmd.spawn()?;
    // Reap the short-lived helper so it does not linger as a zombie handle in
    // long-lived GUI processes. The child itself is detached and survives us.
    std::thread::spawn(move || {
        let _ = child.wait();
    });
    Ok(())
}

fn quote_cmd_path(path: &Path) -> String {
    path.to_string_lossy().replace('"', "")
}

/// Schedules deletion of a temporary executable after this process exits:
/// `cmd.exe /c ping -n 2 127.0.0.1 >nul & del /f /q "<exe>"`, plus a
/// `MoveFileExW` delay-until-reboot fallback.
pub fn schedule_self_delete(exe: &Path) {
    let raw = format!(
        "/c ping -n 2 127.0.0.1 >nul & del /f /q \"{}\"",
        quote_cmd_path(exe)
    );
    if spawn_hidden_cmd(&raw).is_err() {
        // Fallback below still runs.
    }
    let _ = crate::sys::move_file_delay_delete(exe);
}

/// Schedules deletion of `<root>\uninstall.exe` and then the root directory,
/// after the launcher process that owns the image lock has exited.
pub fn schedule_deferred_dir_cleanup(root: &Path) {
    let exe = root.join(UNINSTALLER_EXE_NAME);
    let raw = format!(
        "/c ping -n 2 127.0.0.1 >nul & del /f /q \"{}\" & rmdir /s /q \"{}\"",
        quote_cmd_path(&exe),
        quote_cmd_path(root)
    );
    let _ = spawn_hidden_cmd(&raw);
}

/// Removes a file if it exists (best effort, clears read-only first).
pub fn remove_file_if_exists(path: &Path) {
    if let Ok(meta) = fs::symlink_metadata(path) {
        if meta.permissions().readonly() {
            let mut perms = meta.permissions();
            #[allow(clippy::permissions_set_readonly_false)]
            perms.set_readonly(false);
            let _ = fs::set_permissions(path, perms);
        }
    }
    let _ = fs::remove_file(path);
}

/// Writes bytes to a file, creating parent directories when needed.
pub fn write_bytes(path: &Path, bytes: &[u8]) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)?;
        }
    }
    fs::write(path, bytes)
}

/// Compares two paths' textual forms case-insensitively (slashes normalized).
pub fn same_path_ci(a: &Path, b: &Path) -> bool {
    same_path(a, b)
}

/// Helper used in tests and logging to render a path without a `\\?\` prefix.
pub fn strip_verbatim_prefix(path: &Path) -> PathBuf {
    let s = path.to_string_lossy();
    if let Some(rest) = s.strip_prefix(r"\\?\UNC\") {
        PathBuf::from(format!(r"\\{rest}"))
    } else if let Some(rest) = s.strip_prefix(r"\\?\") {
        PathBuf::from(rest)
    } else {
        PathBuf::from(s.as_ref())
    }
}

/// Convenience for tests that need an `OsStr` extension comparison.
#[allow(dead_code)]
pub fn has_extension_ci(path: &Path, ext: &str) -> bool {
    path.extension()
        .and_then(OsStr::to_str)
        .map(|e| e.eq_ignore_ascii_case(ext))
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_test_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "witcode-installer-test-{}-{}-{}",
            std::process::id(),
            tag,
            unique_suffix()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn temp_names_are_sanitized() {
        let log = default_setup_log_path("1.0.0");
        assert!(log.ends_with("WitCode-Setup-1.0.0.log"));
        let msi = default_setup_msi_temp_path("1.0.0");
        let msi_name = msi.file_name().unwrap().to_string_lossy();
        assert!(msi_name.starts_with("WitCode-Setup-1.0.0-"));
        assert!(msi_name.ends_with(".msi"));
        let ulog = default_uninstall_log_path(Some("1.0.0-beta/1"));
        assert!(ulog.ends_with("WitCode-Uninstall-1.0.0-beta_1.log"));
        assert!(default_uninstall_log_path(None).ends_with("WitCode-Uninstall-unknown.log"));
        let copy = temp_uninstaller_copy_path();
        let name = copy.file_name().unwrap().to_string_lossy();
        assert!(name.starts_with("WitCode-uninstall-"));
        assert!(name.ends_with(".exe"));
        assert_eq!(sanitize_file_component("..."), "unknown");
    }

    #[test]
    fn force_remove_handles_readonly_files() {
        let dir = temp_test_dir("readonly");
        let nested = dir.join("sub");
        fs::create_dir_all(&nested).unwrap();
        let file = nested.join("locked.txt");
        fs::write(&file, b"data").unwrap();
        let mut perms = fs::metadata(&file).unwrap().permissions();
        perms.set_readonly(true);
        fs::set_permissions(&file, perms).unwrap();

        remove_dir_all_force(&dir).unwrap();
        assert!(!dir.exists());
        // Missing directories are a no-op.
        remove_dir_all_force(&dir).unwrap();
    }

    #[test]
    fn remove_contents_except_keeps_uninstaller_only() {
        let dir = temp_test_dir("keep");
        fs::create_dir_all(dir.join("current")).unwrap();
        fs::write(dir.join("current").join("app.exe"), b"x").unwrap();
        fs::write(dir.join("WitCode.exe"), b"stub").unwrap();
        let keep = dir.join("uninstall.exe");
        fs::write(&keep, b"self").unwrap();

        remove_dir_contents_except_file(&dir, &keep).unwrap();
        assert!(dir.exists());
        assert!(keep.is_file());
        let remaining: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().to_string())
            .collect();
        assert_eq!(remaining, vec!["uninstall.exe".to_string()]);

        remove_dir_all_force(&dir).unwrap();
        assert!(!dir.exists());
    }

    #[test]
    fn remove_contents_except_removes_root_when_keep_missing() {
        let dir = temp_test_dir("nokeep");
        fs::write(dir.join("a.txt"), b"a").unwrap();
        let missing_keep = dir.join("uninstall.exe");
        remove_dir_contents_except_file(&dir, &missing_keep).unwrap();
        assert!(!dir.exists());
    }

    #[test]
    fn verbatim_prefix_is_stripped() {
        assert_eq!(
            strip_verbatim_prefix(Path::new(r"\\?\C:\Program Files\WitCode")),
            PathBuf::from(r"C:\Program Files\WitCode")
        );
        assert_eq!(
            strip_verbatim_prefix(Path::new(r"\\?\UNC\server\share\a")),
            PathBuf::from(r"\\server\share\a")
        );
        assert_eq!(
            strip_verbatim_prefix(Path::new(r"C:\Apps\WitCode")),
            PathBuf::from(r"C:\Apps\WitCode")
        );
    }
}
