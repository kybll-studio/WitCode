//! Process-tree lifecycle helpers for stdio MCP servers.
//!
//! Mirrors WitCode v4.2.0 `adapters/src/mcp/process-tree.ts` and `windows-job-object.ts`:
//! - Windows: attach the child to a Job Object with `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`,
//!   terminate the job and fall back to `taskkill /PID <pid> /T /F` (best effort) so
//!   launcher/watchdog descendants are reaped too.
//! - Unix: spawn the child in its own process group and escalate SIGINT → SIGTERM → SIGKILL
//!   across the process group and enumerated descendants.

use std::time::Duration;

const WINDOWS_TASKKILL_TIMEOUT: Duration = Duration::from_secs(2);
#[cfg(unix)]
const POSIX_INT_GRACE: Duration = Duration::from_millis(250);
#[cfg(unix)]
const POSIX_TERM_GRACE: Duration = Duration::from_millis(750);
#[cfg(unix)]
const POSIX_VERIFY_GRACE: Duration = Duration::from_millis(250);
#[cfg(unix)]
const POSIX_POLL_INTERVAL: Duration = Duration::from_millis(25);

#[cfg(windows)]
mod windows {
    use super::WINDOWS_TASKKILL_TIMEOUT;
    use std::ffi::c_void;
    use std::mem::size_of;
    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation,
        SetInformationJobObject, TerminateJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
        JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    };
    use windows_sys::Win32::System::Threading::{
        OpenProcess, PROCESS_SET_QUOTA, PROCESS_TERMINATE,
    };

    pub const CREATE_NO_WINDOW: u32 = 0x0800_0000;

    struct WindowsJobHandle {
        handle: HANDLE,
    }

    // Kernel job handles are process-wide and safe to use from any thread.
    unsafe impl Send for WindowsJobHandle {}
    unsafe impl Sync for WindowsJobHandle {}

    impl WindowsJobHandle {
        fn create_for_pid(pid: u32) -> Option<Self> {
            if pid == 0 {
                return None;
            }
            unsafe {
                let job = CreateJobObjectW(std::ptr::null(), std::ptr::null());
                if job.is_null() {
                    return None;
                }
                let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
                info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
                let configured = SetInformationJobObject(
                    job,
                    JobObjectExtendedLimitInformation,
                    &info as *const _ as *const c_void,
                    size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
                );
                if configured == 0 {
                    CloseHandle(job);
                    return None;
                }
                let process = OpenProcess(PROCESS_SET_QUOTA | PROCESS_TERMINATE, 0, pid);
                if process.is_null() {
                    CloseHandle(job);
                    return None;
                }
                let assigned = AssignProcessToJobObject(job, process);
                CloseHandle(process);
                if assigned == 0 {
                    CloseHandle(job);
                    return None;
                }
                Some(Self { handle: job })
            }
        }

        fn terminate(&self) {
            unsafe {
                TerminateJobObject(self.handle, 1);
            }
        }
    }

    impl Drop for WindowsJobHandle {
        fn drop(&mut self) {
            if !self.handle.is_null() {
                unsafe {
                    CloseHandle(self.handle);
                }
            }
        }
    }

    pub struct PlatformProcessTreeGuard {
        pid: u32,
        job: Option<WindowsJobHandle>,
    }

    impl PlatformProcessTreeGuard {
        pub fn attach(pid: u32) -> Self {
            Self {
                pid,
                job: WindowsJobHandle::create_for_pid(pid),
            }
        }

        pub fn pid(&self) -> u32 {
            self.pid
        }

        /// Synchronous best-effort termination used from `Drop`.
        pub fn terminate_immediate(&self) {
            if let Some(job) = &self.job {
                job.terminate();
            }
        }

        /// Job Object termination plus `taskkill /PID <pid> /T /F` fallback.
        pub async fn terminate_tree(&self) {
            if let Some(job) = &self.job {
                job.terminate();
            }
            if !is_process_alive(self.pid) {
                return;
            }
            let mut command = tokio::process::Command::new("taskkill");
            command
                .args(["/PID", &self.pid.to_string(), "/T", "/F"])
                .creation_flags(CREATE_NO_WINDOW)
                .kill_on_drop(true);
            let _ = tokio::time::timeout(WINDOWS_TASKKILL_TIMEOUT, command.status()).await;
        }
    }

    pub fn is_process_alive(pid: u32) -> bool {
        use windows_sys::Win32::System::Threading::{
            GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
        };
        if pid == 0 {
            return false;
        }
        unsafe {
            let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
            if handle.is_null() {
                let error = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
                // ERROR_INVALID_PARAMETER (87) means no such process; access denied means alive.
                return error != 87;
            }
            let mut exit_code: u32 = 0;
            let ok = GetExitCodeProcess(handle, &mut exit_code);
            CloseHandle(handle);
            if ok == 0 {
                return true;
            }
            // STILL_ACTIVE = 259
            exit_code == 259
        }
    }
}

#[cfg(unix)]
mod unix {
    use super::*;

    pub struct PlatformProcessTreeGuard {
        pid: u32,
    }

    impl PlatformProcessTreeGuard {
        pub fn attach(pid: u32) -> Self {
            Self { pid }
        }

        pub fn pid(&self) -> u32 {
            self.pid
        }

        pub fn terminate_immediate(&self) {
            let pid = self.pid as i32;
            if pid <= 0 {
                return;
            }
            unsafe {
                libc::kill(-pid, libc::SIGKILL);
                libc::kill(pid, libc::SIGKILL);
            }
        }

        pub async fn terminate_tree(&self) {
            terminate_posix_tree(self.pid).await;
        }
    }

    pub fn is_process_alive(pid: u32) -> bool {
        if pid == 0 || pid > i32::MAX as u32 {
            return false;
        }
        let result = unsafe { libc::kill(pid as i32, 0) };
        result == 0 || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
    }

    fn signal_pid(pid: i32, signal: i32) {
        if pid > 0 {
            unsafe {
                libc::kill(pid, signal);
            }
        }
    }

    fn signal_group(pid: i32, signal: i32) {
        if pid > 0 {
            unsafe {
                libc::kill(-pid, signal);
            }
        }
    }

    async fn collect_descendants(pid: u32) -> Vec<u32> {
        let output = tokio::time::timeout(
            Duration::from_secs(1),
            tokio::process::Command::new("ps")
                .args(["-eo", "pid=,ppid="])
                .kill_on_drop(true)
                .output(),
        )
        .await;
        let Ok(Ok(output)) = output else {
            return Vec::new();
        };
        let text = String::from_utf8_lossy(&output.stdout);
        let mut children: std::collections::HashMap<u32, Vec<u32>> =
            std::collections::HashMap::new();
        for line in text.lines() {
            let mut parts = line.split_whitespace();
            let (Some(pid_text), Some(ppid_text)) = (parts.next(), parts.next()) else {
                continue;
            };
            let (Ok(child_pid), Ok(parent_pid)) =
                (pid_text.parse::<u32>(), ppid_text.parse::<u32>())
            else {
                continue;
            };
            children.entry(parent_pid).or_default().push(child_pid);
        }
        let mut descendants = Vec::new();
        let mut stack = vec![pid];
        let mut seen = std::collections::HashSet::new();
        seen.insert(pid);
        while let Some(parent) = stack.pop() {
            if let Some(kids) = children.get(&parent) {
                for kid in kids {
                    if seen.insert(*kid) {
                        descendants.push(*kid);
                        stack.push(*kid);
                    }
                }
            }
        }
        descendants.reverse();
        descendants
    }

    async fn wait_until_exited(pids: &[u32], timeout: Duration) {
        let started = std::time::Instant::now();
        while started.elapsed() < timeout {
            if !pids.iter().any(|pid| is_process_alive(*pid)) {
                return;
            }
            tokio::time::sleep(POSIX_POLL_INTERVAL).await;
        }
    }

    async fn terminate_posix_tree(pid: u32) {
        if !is_process_alive(pid) {
            return;
        }
        let pid_i = pid as i32;
        let descendants = collect_descendants(pid).await;
        let mut tree_pids: Vec<u32> = descendants.clone();
        tree_pids.push(pid);

        signal_group(pid_i, libc::SIGINT);
        for item in &tree_pids {
            signal_pid(*item as i32, libc::SIGINT);
        }
        wait_until_exited(&tree_pids, POSIX_INT_GRACE).await;
        if !tree_pids.iter().any(|item| is_process_alive(*item)) {
            return;
        }

        signal_group(pid_i, libc::SIGTERM);
        for item in &tree_pids {
            signal_pid(*item as i32, libc::SIGTERM);
        }
        wait_until_exited(&tree_pids, POSIX_TERM_GRACE).await;
        if !tree_pids.iter().any(|item| is_process_alive(*item)) {
            return;
        }

        let mut final_pids = collect_descendants(pid).await;
        final_pids.extend(tree_pids.iter().copied());
        final_pids.sort_unstable();
        final_pids.dedup();
        for item in &final_pids {
            if is_process_alive(*item) {
                signal_pid(*item as i32, libc::SIGKILL);
            }
        }
        signal_group(pid_i, libc::SIGKILL);
        wait_until_exited(&final_pids, POSIX_VERIFY_GRACE).await;
    }
}

#[cfg(unix)]
use unix::{is_process_alive as platform_is_alive, PlatformProcessTreeGuard};
#[cfg(windows)]
use windows::{is_process_alive as platform_is_alive, PlatformProcessTreeGuard};

/// Guard attached to a spawned stdio child for process-tree cleanup.
pub struct ProcessTreeGuard {
    inner: PlatformProcessTreeGuard,
}

impl ProcessTreeGuard {
    pub fn attach(pid: u32) -> Self {
        Self {
            inner: PlatformProcessTreeGuard::attach(pid),
        }
    }

    pub fn pid(&self) -> u32 {
        self.inner.pid()
    }

    /// Immediate synchronous kill (Drop fallback).
    pub fn terminate_immediate(&self) {
        self.inner.terminate_immediate();
    }

    /// Platform process-tree termination (`TerminateJobObject` + `taskkill` on Windows;
    /// SIGINT→SIGTERM→SIGKILL escalation on Unix).
    pub async fn terminate_tree(&self) {
        self.inner.terminate_tree().await;
    }
}

impl Drop for ProcessTreeGuard {
    fn drop(&mut self) {
        // Closing the Job Object handle (KILL_ON_JOB_CLOSE) is done by its own Drop. For Unix
        // and for Windows fallback cases, make sure remaining processes do not outlive us.
        if !platform_is_alive(self.inner.pid()) {
            return;
        }
        self.inner.terminate_immediate();
    }
}

/// Cross-platform process liveness probe used by diagnostics and tests.
pub fn is_process_alive(pid: u32) -> bool {
    platform_is_alive(pid)
}

/// Best-effort process-tree termination for an externally owned PID.
pub async fn terminate_process_tree(pid: u32) {
    let guard = ProcessTreeGuard::attach(pid);
    guard.terminate_tree().await;
}
