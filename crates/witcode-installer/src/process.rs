//! Running-process detection and termination for files located under the
//! WitCode installation directories.

use crate::pathcheck::path_key;
use std::mem::size_of;
use std::path::{Path, PathBuf};

use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, INVALID_HANDLE_VALUE};
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS,
};
use windows_sys::Win32::System::Threading::{
    GetCurrentProcessId, OpenProcess, QueryFullProcessImageNameW, TerminateProcess,
    WaitForSingleObject, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_TERMINATE,
};

const WAIT_TIMEOUT_MS: u32 = 3000;

/// A process that was terminated (or attempted).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TerminatedProcess {
    pub pid: u32,
    pub path: String,
}

/// Pure predicate: true when `exe_path` is located strictly below one of
/// `roots` (case-insensitive, slash direction and trailing separator tolerant).
pub fn is_path_under_roots(exe_path: &str, roots: &[String]) -> bool {
    let candidate = path_key(exe_path);
    if candidate.is_empty() {
        return false;
    }
    roots.iter().any(|root| {
        let rk = path_key(root);
        if rk.is_empty() {
            return false;
        }
        let prefix = if rk.ends_with('\\') {
            rk
        } else {
            format!("{rk}\\")
        };
        candidate.starts_with(&prefix)
    })
}

/// Pure predicate for skipping processes by image file name (e.g. the
/// uninstaller launcher that is waiting for its `%TEMP%` copy).
pub fn should_skip_process(exe_path: &str, skip_names: &[&str]) -> bool {
    let name = exe_path
        .rsplit(['\\', '/'])
        .next()
        .unwrap_or(exe_path)
        .trim();
    skip_names.iter().any(|s| name.eq_ignore_ascii_case(s))
}

/// Builds the process search roots for an installation directory: the primary
/// directory plus Velopack's `%LocalAppData%\WitCode` fallback directory.
pub fn default_process_roots(primary: &Path, extra: &[PathBuf]) -> Vec<PathBuf> {
    let mut roots: Vec<PathBuf> = Vec::new();
    let mut push_unique = |p: PathBuf| {
        let key = path_key(&p.to_string_lossy());
        if roots
            .iter()
            .all(|existing| path_key(&existing.to_string_lossy()) != key)
        {
            roots.push(p);
        }
    };
    push_unique(primary.to_path_buf());
    for e in extra {
        push_unique(e.clone());
    }
    if let Some(fallback) = crate::sys::velopack_fallback_dir() {
        push_unique(fallback);
    }
    roots
}

fn query_process_image(process: HANDLE) -> Option<String> {
    let mut buf = vec![0u16; 32768];
    let mut len = buf.len() as u32;
    let ok = unsafe {
        QueryFullProcessImageNameW(
            process,
            windows_sys::Win32::System::Threading::PROCESS_NAME_WIN32,
            buf.as_mut_ptr(),
            &mut len,
        )
    };
    if ok == 0 || len == 0 {
        return None;
    }
    Some(String::from_utf16_lossy(&buf[..len as usize]))
}

/// Enumerates processes and terminates every process (except the current one)
/// whose executable image lives under one of `roots`. Options:
/// - `skip_names`: image file names to leave running (the uninstaller passes
///   `uninstall.exe` so a silent launcher waiting for its temp copy survives).
///
/// Failures to open or terminate individual processes (for example protected
/// system processes) are ignored; only matching user processes are touched.
pub fn terminate_processes_under_roots(
    roots: &[PathBuf],
    skip_names: &[&str],
) -> Vec<TerminatedProcess> {
    let root_strings: Vec<String> = roots
        .iter()
        .map(|p| p.to_string_lossy().to_string())
        .collect();
    if root_strings.is_empty() || root_strings.iter().all(|r| r.trim().is_empty()) {
        return Vec::new();
    }

    let mut terminated = Vec::new();
    let self_pid = unsafe { GetCurrentProcessId() };

    unsafe {
        let snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if snapshot == INVALID_HANDLE_VALUE || snapshot.is_null() {
            return terminated;
        }
        let mut entry: PROCESSENTRY32W = std::mem::zeroed();
        entry.dwSize = size_of::<PROCESSENTRY32W>() as u32;
        if Process32FirstW(snapshot, &mut entry) != 0 {
            loop {
                let pid = entry.th32ProcessID;
                if pid != 0 && pid != self_pid {
                    let access = PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_TERMINATE;
                    let handle = OpenProcess(access, 0, pid);
                    if !handle.is_null() {
                        if let Some(killed) =
                            terminate_handle_if_matching(handle, pid, &root_strings, skip_names)
                        {
                            terminated.push(killed);
                        }
                        CloseHandle(handle);
                    }
                }
                if Process32NextW(snapshot, &mut entry) == 0 {
                    break;
                }
            }
        }
        CloseHandle(snapshot);
    }
    terminated
}

/// Checks one opened process handle and terminates it when its image lives
/// under a root and its file name is not in `skip_names`.
unsafe fn terminate_handle_if_matching(
    handle: HANDLE,
    pid: u32,
    roots: &[String],
    skip_names: &[&str],
) -> Option<TerminatedProcess> {
    let image = query_process_image(handle)?;
    if !is_path_under_roots(&image, roots) || should_skip_process(&image, skip_names) {
        return None;
    }
    if TerminateProcess(handle, 1) == 0 {
        return None;
    }
    let _ = WaitForSingleObject(handle, WAIT_TIMEOUT_MS);
    Some(TerminatedProcess { pid, path: image })
}

/// Convenience wrapper for the standard install/uninstall process roots.
pub fn terminate_witcode_processes(
    primary: &Path,
    extra: &[PathBuf],
    skip_names: &[&str],
) -> Vec<TerminatedProcess> {
    let roots = default_process_roots(primary, extra);
    terminate_processes_under_roots(&roots, skip_names)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn path_under_roots_is_component_aware_and_case_insensitive() {
        let roots = vec![
            r"C:\Program Files\WitCode".to_string(),
            r"C:\Users\Alice\AppData\Local\WitCode".to_string(),
        ];
        assert!(is_path_under_roots(
            r"C:\Program Files\WitCode\current\witcode-desktop.exe",
            &roots
        ));
        assert!(is_path_under_roots(
            r"c:\program files\witcode\WitCode.exe",
            &roots
        ));
        assert!(is_path_under_roots(
            r"C:\Program Files\WitCode\Update.exe",
            &roots
        ));
        assert!(is_path_under_roots(
            r"C:\Users\Alice\AppData\Local\WitCode\Update.exe",
            &roots
        ));
        // Prefix trap: a sibling directory with a similar name must not match.
        assert!(!is_path_under_roots(
            r"C:\Program Files\WitCode Beta\WitCode.exe",
            &roots
        ));
        assert!(!is_path_under_roots(
            r"C:\Program Files\Other\WitCode.exe",
            &roots
        ));
        assert!(!is_path_under_roots(r"C:\Program Files\WitCode", &roots));
        assert!(!is_path_under_roots("", &roots));
        assert!(!is_path_under_roots(
            r"C:\Program Files\WitCode\WitCode.exe",
            &[]
        ));
    }

    #[test]
    fn trailing_slash_in_root_is_tolerated() {
        let roots = vec![r"C:\Apps\WitCode\".to_string()];
        assert!(is_path_under_roots(
            r"C:\Apps\WitCode\current\app.exe",
            &roots
        ));
        assert!(!is_path_under_roots(r"C:\Apps\WitCode2\app.exe", &roots));
    }

    #[test]
    fn skip_names_match_file_name_only() {
        assert!(should_skip_process(
            r"C:\Program Files\WitCode\uninstall.exe",
            &["uninstall.exe"]
        ));
        assert!(should_skip_process(
            r"C:\Program Files\WitCode\UNINSTALL.EXE",
            &["uninstall.exe"]
        ));
        assert!(!should_skip_process(
            r"C:\Program Files\WitCode\WitCode.exe",
            &["uninstall.exe"]
        ));
        assert!(!should_skip_process(
            r"C:\Temp\WitCode-uninstall-1-abc.exe",
            &["uninstall.exe"]
        ));
    }
}
