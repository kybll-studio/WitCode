//! Real background process task registry (tokio process) backing the Bash
//! background lifecycle, `TaskOutput` and `TaskStop` / `KillShell`.
//!
//! The registry is opt-in through [`crate::tool::context::ToolContext::ports`]
//! so the default fail-closed Bash behaviour (rejecting `run_in_background`)
//! stays unchanged when no registry is injected.

use std::collections::{HashMap, HashSet};
use std::ffi::OsStr;
use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use tokio::io::AsyncReadExt;

use crate::error::CoreError;
use crate::tool::cancel::CancelToken;

/// Upper bound for a single background stream buffer and for the combined
/// on-disk output log file. Contexts that read stdout and stderr share the
/// same total log quota (including inserted stream separators).
pub const MAX_BACKGROUND_OUTPUT_BYTES: usize = 1_000_000;

/// Finished background output logs stay available for this long so
/// post-completion readers (`backgroundBashOutputV4`, log inspection) can
/// still read them. Running tasks are always protected from cleanup.
pub const BACKGROUND_LOG_TTL: Duration = Duration::from_secs(24 * 60 * 60);

/// Bound on directory entries inspected by one cleanup pass, keeping each
/// GC pass cheap even if the temp directory is huge or hostile.
pub const BACKGROUND_LOG_CLEANUP_MAX_ENTRIES: usize = 256;

const LOG_STREAM_STDOUT: u8 = 0;
const LOG_STREAM_STDERR: u8 = 1;
const BACKGROUND_LOG_DIR_NAME: &str = "witcode-background";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BackgroundTaskSnapshot {
    pub task_id: String,
    pub task_type: String,
    pub status: String,
    pub description: String,
    pub command: Option<String>,
    pub stdout: String,
    pub stderr: String,
    pub output: String,
    pub exit_code: Option<i32>,
    pub error: Option<String>,
    pub pid: Option<u32>,
    pub finished: bool,
    pub created_at_ms: u64,
    pub updated_at_ms: u64,
    /// Session that spawned the task (when known). Lets callers scope detail
    /// reads to the owning session instead of exposing another session's task.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    /// Real filesystem path of the captured combined output log.
    #[serde(default)]
    pub output_path: String,
}

pub struct BackgroundCommandSpec {
    pub program: String,
    pub args: Vec<String>,
    pub working_directory: PathBuf,
    pub env: Vec<(String, String)>,
    pub command: String,
    pub description: Option<String>,
    pub task_type: String,
    pub session_id: Option<String>,
}

struct TaskState {
    snapshot: BackgroundTaskSnapshot,
    stdout_bytes: Vec<u8>,
    stderr_bytes: Vec<u8>,
    stop_requested: bool,
    /// Append-only handle to the captured output log. Opened with
    /// `OpenOptions::append` so each accepted chunk is written once (O(n) total
    /// instead of rewriting the whole file on every chunk).
    log_file: Option<std::fs::File>,
    log_write_failed: bool,
    /// Total bytes already appended to the log file (shared by stdout+stderr).
    log_bytes_written: usize,
    /// Stream that wrote the most recent bytes into the log file.
    log_last_stream: Option<u8>,
    /// Whether the last byte written to the log file is `\n`.
    log_ends_with_newline: bool,
    /// Once the shared log quota is exhausted no further bytes (not even a
    /// stream separator newline) may be written.
    log_truncated: bool,
    /// Up to a few bytes of an incomplete trailing UTF-8 sequence per stream;
    /// held briefly so chunk/stream boundaries never split a multi-byte char.
    log_utf8_pending: [Vec<u8>; 2],
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0)
}

fn append_capped(buffer: &mut Vec<u8>, chunk: &[u8]) -> usize {
    let remaining = MAX_BACKGROUND_OUTPUT_BYTES.saturating_sub(buffer.len());
    if remaining == 0 {
        return 0;
    }
    let take = remaining.min(chunk.len());
    buffer.extend_from_slice(&chunk[..take]);
    take
}

/// Byte prefix length of `bytes` that fits within `limit` without cutting a
/// multi-byte UTF-8 sequence. Mirrors the read-side truncation semantics in
/// `background_bash_output_v4` (back off while the first excluded byte is a
/// continuation byte).
fn utf8_truncate_len(bytes: &[u8], limit: usize) -> usize {
    if limit >= bytes.len() {
        return bytes.len();
    }
    let mut end = limit;
    while end > 0 && (bytes[end] & 0b1100_0000) == 0b1000_0000 {
        end -= 1;
    }
    end
}

/// Split `bytes` into a complete UTF-8 prefix and an incomplete trailing
/// sequence (up to 3 bytes) that may be completed by the next chunk. Bytes
/// that are not valid UTF-8 at all are treated as complete raw data so binary
/// output is never delayed or dropped.
fn split_incomplete_utf8_tail(bytes: &[u8]) -> (usize, usize) {
    match std::str::from_utf8(bytes) {
        Ok(_) => (bytes.len(), bytes.len()),
        Err(error) if error.error_len().is_none() => {
            let valid = error.valid_up_to();
            (valid, valid)
        }
        Err(_) => (bytes.len(), bytes.len()),
    }
}

fn write_log_raw(state: &mut TaskState, bytes: &[u8]) -> bool {
    if state.log_write_failed {
        return false;
    }
    let Some(file) = state.log_file.as_mut() else {
        return false;
    };
    if let Err(error) = file.write_all(bytes) {
        if !state.log_write_failed {
            state.log_write_failed = true;
            eprintln!("witcode: failed to append background output log: {error}");
        }
        return false;
    }
    true
}

/// Append complete bytes for `stream` to the shared log under the single total
/// byte budget. When the writer switches between stdout and stderr, a newline
/// separator is inserted if the previous data did not end with one.
fn write_log_bytes(state: &mut TaskState, stream: u8, data: &[u8]) {
    if data.is_empty() || state.log_truncated || state.log_write_failed {
        return;
    }
    if state.log_file.is_none() {
        return;
    }
    if let Some(previous) = state.log_last_stream {
        if previous != stream && state.log_bytes_written > 0 && !state.log_ends_with_newline {
            if state.log_bytes_written >= MAX_BACKGROUND_OUTPUT_BYTES {
                state.log_truncated = true;
                return;
            }
            if !write_log_raw(state, b"\n") {
                state.log_truncated = true;
                return;
            }
            state.log_bytes_written += 1;
            state.log_ends_with_newline = true;
        }
    }
    let remaining = MAX_BACKGROUND_OUTPUT_BYTES.saturating_sub(state.log_bytes_written);
    if remaining == 0 {
        state.log_truncated = true;
        return;
    }
    let truncated = data.len() > remaining;
    let slice = if truncated {
        &data[..utf8_truncate_len(data, remaining)]
    } else {
        data
    };
    if !slice.is_empty() {
        if !write_log_raw(state, slice) {
            state.log_truncated = true;
            return;
        }
        state.log_bytes_written += slice.len();
        state.log_ends_with_newline = *slice.last().expect("slice is non-empty") == b'\n';
        state.log_last_stream = Some(stream);
    }
    if truncated || state.log_bytes_written >= MAX_BACKGROUND_OUTPUT_BYTES {
        state.log_truncated = true;
    }
    if state.log_truncated {
        state.log_utf8_pending[0].clear();
        state.log_utf8_pending[1].clear();
    }
}

fn append_output_log(state: &mut TaskState, stream: u8, bytes: &[u8]) {
    if bytes.is_empty() || state.log_file.is_none() || state.log_truncated || state.log_write_failed
    {
        return;
    }
    let slot = stream as usize;
    let mut combined = std::mem::take(&mut state.log_utf8_pending[slot]);
    combined.extend_from_slice(bytes);
    let (complete_len, tail_start) = split_incomplete_utf8_tail(&combined);
    write_log_bytes(state, stream, &combined[..complete_len]);
    if !state.log_truncated && !state.log_write_failed && tail_start < combined.len() {
        state.log_utf8_pending[slot] = combined[tail_start..].to_vec();
    }
}

/// Flush any buffered UTF-8 tails, flush the file, and close the handle so the
/// finished log can be read and (eventually) removed on Windows as well.
fn finish_output_log(state: &mut TaskState) {
    if state.log_file.is_some() && !state.log_truncated && !state.log_write_failed {
        for (slot, stream) in [(0usize, LOG_STREAM_STDOUT), (1, LOG_STREAM_STDERR)] {
            let pending = std::mem::take(&mut state.log_utf8_pending[slot]);
            if pending.is_empty() {
                continue;
            }
            write_log_bytes(state, stream, &pending);
            if state.log_truncated || state.log_write_failed {
                break;
            }
        }
    }
    state.log_utf8_pending[0].clear();
    state.log_utf8_pending[1].clear();
    let flush_result = state.log_file.as_mut().map(|file| file.flush());
    if let Some(Err(error)) = flush_result {
        if !state.log_write_failed {
            state.log_write_failed = true;
            eprintln!("witcode: failed to flush background output log: {error}");
        }
    }
    state.log_file = None;
}

fn metadata_is_symlink_or_reparse(metadata: &std::fs::Metadata) -> bool {
    if metadata.file_type().is_symlink() {
        return true;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
        if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return true;
        }
    }
    false
}

/// Extract the managed task id from an expected `bash_<32 lowercase hex>.log`
/// log file name. Any other name is ignored by cleanup.
fn task_id_from_log_file_name(name: &OsStr) -> Option<String> {
    let name = name.to_str()?;
    let stem = name.strip_prefix("bash_")?.strip_suffix(".log")?;
    if stem.len() == 32
        && stem
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
    {
        Some(format!("bash_{stem}"))
    } else {
        None
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct BackgroundLogCleanupReport {
    /// Managed log file names examined.
    pub scanned: usize,
    /// Expired log files removed.
    pub removed: usize,
    /// Expired log files kept because their task is still active/protected.
    pub skipped_active: usize,
    /// Individual entries/removals that failed (logged, never fatal).
    pub failures: usize,
}

/// Remove expired managed background log files from `dir`.
///
/// Safety rules:
/// - `dir` must be a real directory, never a symlink/reparse point;
/// - only direct children whose name is `bash_<32 lowercase hex>.log` are
///   considered, and `symlink_metadata` is used so symlinks/reparse points are
///   never followed or removed through;
/// - files whose last modified time is not older than `max_age` (relative to
///   `now`) are kept, as are files whose task id is listed in
///   `active_task_ids`;
/// - at most [`BACKGROUND_LOG_CLEANUP_MAX_ENTRIES`] directory entries are
///   inspected per call; failures are reported in the returned report and
///   logged, never panicking.
pub fn cleanup_stale_background_logs(
    dir: &Path,
    max_age: Duration,
    now: SystemTime,
    active_task_ids: &HashSet<String>,
) -> BackgroundLogCleanupReport {
    let mut report = BackgroundLogCleanupReport::default();
    let root_metadata = match std::fs::symlink_metadata(dir) {
        Ok(metadata) => metadata,
        Err(error) => {
            if error.kind() != std::io::ErrorKind::NotFound {
                report.failures += 1;
                eprintln!(
                    "witcode: failed to inspect background output directory {}: {error}",
                    dir.display()
                );
            }
            return report;
        }
    };
    if metadata_is_symlink_or_reparse(&root_metadata) || !root_metadata.file_type().is_dir() {
        return report;
    }
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) => {
            report.failures += 1;
            eprintln!(
                "witcode: failed to scan background output directory {}: {error}",
                dir.display()
            );
            return report;
        }
    };
    for entry_result in entries.take(BACKGROUND_LOG_CLEANUP_MAX_ENTRIES) {
        let entry = match entry_result {
            Ok(entry) => entry,
            Err(error) => {
                report.failures += 1;
                eprintln!("witcode: failed to read background output directory entry: {error}");
                continue;
            }
        };
        let Some(task_id) = task_id_from_log_file_name(&entry.file_name()) else {
            continue;
        };
        report.scanned += 1;
        if active_task_ids.contains(&task_id) {
            report.skipped_active += 1;
            continue;
        }
        let path = entry.path();
        let metadata = match std::fs::symlink_metadata(&path) {
            Ok(metadata) => metadata,
            Err(error) => {
                if error.kind() != std::io::ErrorKind::NotFound {
                    report.failures += 1;
                    eprintln!(
                        "witcode: failed to inspect background output log {}: {error}",
                        path.display()
                    );
                }
                continue;
            }
        };
        if metadata_is_symlink_or_reparse(&metadata) || !metadata.file_type().is_file() {
            continue;
        }
        let modified = match metadata.modified() {
            Ok(modified) => modified,
            Err(error) => {
                report.failures += 1;
                eprintln!(
                    "witcode: failed to read background output log mtime {}: {error}",
                    path.display()
                );
                continue;
            }
        };
        let expired = now
            .duration_since(modified)
            .map(|age| age > max_age)
            .unwrap_or(false);
        if !expired {
            continue;
        }
        match std::fs::remove_file(&path) {
            Ok(()) => report.removed += 1,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                report.failures += 1;
                eprintln!(
                    "witcode: failed to remove stale background output log {}: {error}",
                    path.display()
                );
            }
        }
    }
    report
}

fn refresh_text_fields(state: &mut TaskState) {
    state.snapshot.stdout = String::from_utf8_lossy(&state.stdout_bytes).to_string();
    state.snapshot.stderr = String::from_utf8_lossy(&state.stderr_bytes).to_string();
    let mut output = state.snapshot.stdout.clone();
    if !state.snapshot.stderr.is_empty() {
        if !output.is_empty() && !output.ends_with('\n') {
            output.push('\n');
        }
        output.push_str(&state.snapshot.stderr);
    }
    state.snapshot.output = output;
}

pub(crate) fn kill_process_tree(pid: u32) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let taskkill = std::env::var_os("SystemRoot")
            .map(|root| PathBuf::from(root).join("System32").join("taskkill.exe"))
            .filter(|path| path.exists())
            .unwrap_or_else(|| PathBuf::from("taskkill.exe"));
        let _ = std::process::Command::new(taskkill)
            .args(["/PID", &pid.to_string(), "/T", "/F"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW)
            .status();
    }
    #[cfg(not(windows))]
    {
        let _ = std::process::Command::new("kill")
            .args(["-KILL", &pid.to_string()])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
}

/// Windows `CREATE_NO_WINDOW` process creation flag.
#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Returns the process creation flags for background shell children.
///
/// Background shells are console-subsystem programs spawned by the GUI desktop
/// host; without `CREATE_NO_WINDOW` each background task would open a visible
/// console window.
fn background_shell_creation_flags() -> u32 {
    #[cfg(windows)]
    {
        CREATE_NO_WINDOW
    }
    #[cfg(not(windows))]
    {
        0
    }
}

/// Applies the background shell creation flags to a pending spawn command.
fn apply_background_shell_creation_flags(command: &mut tokio::process::Command) {
    let flags = background_shell_creation_flags();
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // CREATE_NO_WINDOW: hide the background shell console window.
        command.as_std_mut().creation_flags(flags);
    }
    #[cfg(not(windows))]
    {
        let _ = (command, flags);
    }
}

#[derive(Clone)]
pub struct BackgroundTaskManager {
    tasks: Arc<Mutex<HashMap<String, Arc<Mutex<TaskState>>>>>,
    output_dir: PathBuf,
}

impl Default for BackgroundTaskManager {
    fn default() -> Self {
        Self {
            tasks: Arc::new(Mutex::new(HashMap::new())),
            output_dir: std::env::temp_dir().join(BACKGROUND_LOG_DIR_NAME),
        }
    }
}

impl BackgroundTaskManager {
    pub fn new() -> Self {
        Self::default()
    }

    /// Create a manager whose background logs live in `output_dir`. Primarily
    /// useful for isolated tests and custom temp layouts.
    pub fn with_output_dir(output_dir: PathBuf) -> Self {
        Self {
            tasks: Arc::new(Mutex::new(HashMap::new())),
            output_dir,
        }
    }

    pub fn output_dir(&self) -> &Path {
        &self.output_dir
    }

    pub fn spawn_command(
        self: &Arc<Self>,
        spec: BackgroundCommandSpec,
    ) -> Result<BackgroundTaskSnapshot, CoreError> {
        let task_id = format!("bash_{}", uuid::Uuid::new_v4().simple());
        if let Err(error) = std::fs::create_dir_all(&self.output_dir) {
            return Err(CoreError::tool_execution(format!(
                "Failed to create background output directory: {error}"
            ))
            .code("bash_background_output_failed"));
        }
        let output_path = self.output_dir.join(format!("{task_id}.log"));
        let log_file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&output_path)
            .map_err(|error| {
                CoreError::tool_execution(format!(
                    "Failed to create background output log: {error}"
                ))
                .code("bash_background_output_failed")
            })?;
        let mut command = tokio::process::Command::new(&spec.program);
        command
            .args(&spec.args)
            .current_dir(&spec.working_directory)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(false);
        for (key, value) in &spec.env {
            command.env(key, value);
        }
        apply_background_shell_creation_flags(&mut command);
        let mut child = match command.spawn() {
            Ok(child) => child,
            Err(error) => {
                drop(log_file);
                let _ = std::fs::remove_file(&output_path);
                return Err(CoreError::tool_execution(format!(
                    "Failed to start background shell `{}`: {error}",
                    spec.program
                ))
                .code("bash_background_spawn_failed"));
            }
        };
        let pid = child.id();
        let timestamp = now_ms();
        let snapshot = BackgroundTaskSnapshot {
            task_id: task_id.clone(),
            task_type: spec.task_type,
            status: "running".to_string(),
            description: spec
                .description
                .filter(|value| !value.trim().is_empty())
                .unwrap_or_else(|| spec.command.clone()),
            command: Some(spec.command.clone()),
            stdout: String::new(),
            stderr: String::new(),
            output: String::new(),
            exit_code: None,
            error: None,
            pid,
            finished: false,
            created_at_ms: timestamp,
            updated_at_ms: timestamp,
            session_id: spec.session_id.clone(),
            output_path: output_path.to_string_lossy().to_string(),
        };
        let state = Arc::new(Mutex::new(TaskState {
            snapshot,
            stdout_bytes: Vec::new(),
            stderr_bytes: Vec::new(),
            stop_requested: false,
            log_file: Some(log_file),
            log_write_failed: false,
            log_bytes_written: 0,
            log_last_stream: None,
            log_ends_with_newline: false,
            log_truncated: false,
            log_utf8_pending: [Vec::new(), Vec::new()],
        }));
        self.tasks
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(task_id.clone(), state.clone());
        self.schedule_stale_log_cleanup();

        let stdout_pipe = child.stdout.take();
        let stderr_pipe = child.stderr.take();

        let stdout_state = state.clone();
        let stdout_task = tokio::spawn(async move {
            let Some(mut pipe) = stdout_pipe else {
                return;
            };
            let mut chunk = [0u8; 8192];
            loop {
                match pipe.read(&mut chunk).await {
                    Ok(0) | Err(_) => break,
                    Ok(read) => {
                        let mut guard = stdout_state
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner());
                        let taken = append_capped(&mut guard.stdout_bytes, &chunk[..read]);
                        if taken > 0 {
                            append_output_log(&mut guard, LOG_STREAM_STDOUT, &chunk[..taken]);
                        }
                        refresh_text_fields(&mut guard);
                        guard.snapshot.updated_at_ms = now_ms();
                    }
                }
            }
        });
        let stderr_state = state.clone();
        let stderr_task = tokio::spawn(async move {
            let Some(mut pipe) = stderr_pipe else {
                return;
            };
            let mut chunk = [0u8; 8192];
            loop {
                match pipe.read(&mut chunk).await {
                    Ok(0) | Err(_) => break,
                    Ok(read) => {
                        let mut guard = stderr_state
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner());
                        let taken = append_capped(&mut guard.stderr_bytes, &chunk[..read]);
                        if taken > 0 {
                            append_output_log(&mut guard, LOG_STREAM_STDERR, &chunk[..taken]);
                        }
                        refresh_text_fields(&mut guard);
                        guard.snapshot.updated_at_ms = now_ms();
                    }
                }
            }
        });

        let coordinator_state = state.clone();
        tokio::spawn(async move {
            let mut exit_code = None;
            let mut wait_error = None;
            loop {
                let (stop_requested, task_pid) = {
                    let guard = coordinator_state
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    (guard.stop_requested, guard.snapshot.pid)
                };
                if stop_requested {
                    if let Some(task_pid) = task_pid {
                        kill_process_tree(task_pid);
                    }
                    let _ = child.start_kill();
                }
                match child.try_wait() {
                    Ok(Some(status)) => {
                        exit_code = status.code();
                        break;
                    }
                    Ok(None) => {}
                    Err(error) => {
                        wait_error = Some(error.to_string());
                        if let Some(task_pid) = task_pid {
                            kill_process_tree(task_pid);
                        }
                        let _ = child.start_kill();
                        break;
                    }
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            let _ = tokio::time::timeout(Duration::from_millis(1000), stdout_task).await;
            let _ = tokio::time::timeout(Duration::from_millis(1000), stderr_task).await;
            let mut guard = coordinator_state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            refresh_text_fields(&mut guard);
            guard.snapshot.exit_code = exit_code;
            guard.snapshot.finished = true;
            guard.snapshot.updated_at_ms = now_ms();
            if let Some(error) = wait_error {
                guard.snapshot.error = Some(error);
                guard.snapshot.status = "failed".to_string();
            } else if guard.stop_requested {
                guard.snapshot.status = "stopped".to_string();
            } else if exit_code == Some(0) {
                guard.snapshot.status = "completed".to_string();
            } else {
                guard.snapshot.status = "failed".to_string();
            }
            // The log was appended chunk-by-chunk while running under one
            // shared total byte budget; flush any held UTF-8 tail, flush the
            // handle and close it so finished logs can be read/removed.
            finish_output_log(&mut guard);
        });

        self.snapshot(&task_id).ok_or_else(|| {
            CoreError::tool_execution("Background task disappeared right after spawn")
        })
    }

    /// Task ids whose logs must survive even if their file mtime looks old:
    /// running tasks (including tasks whose log handle is still open) and
    /// tasks that finished within `max_age` relative to `now`.
    fn protected_log_task_ids(&self, max_age: Duration, now: SystemTime) -> HashSet<String> {
        let until_ms = now
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_millis().min(u64::MAX as u128) as u64)
            .unwrap_or(0);
        let max_age_ms = max_age.as_millis().min(u64::MAX as u128) as u64;
        let tasks = self
            .tasks
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut protected = HashSet::new();
        for (task_id, state) in tasks.iter() {
            let guard = state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let keep = !guard.snapshot.finished
                || guard.log_file.is_some()
                || until_ms.saturating_sub(guard.snapshot.updated_at_ms) <= max_age_ms;
            if keep {
                protected.insert(task_id.clone());
            }
        }
        protected
    }

    /// Bounded, best-effort cleanup of expired managed log files in this
    /// manager's output directory. Logs of active tasks are preserved.
    pub fn cleanup_stale_logs(
        &self,
        max_age: Duration,
        now: SystemTime,
    ) -> BackgroundLogCleanupReport {
        let protected = self.protected_log_task_ids(max_age, now);
        cleanup_stale_background_logs(&self.output_dir, max_age, now, &protected)
    }

    /// Run stale-log GC off the async worker after a spawn. Failures are only
    /// logged; they never affect the spawned task.
    fn schedule_stale_log_cleanup(self: &Arc<Self>) {
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let manager = Arc::clone(self);
        handle.spawn_blocking(move || {
            let report = manager.cleanup_stale_logs(BACKGROUND_LOG_TTL, SystemTime::now());
            if report.failures > 0 {
                eprintln!(
                    "witcode: background output log cleanup removed {} file(s) with {} failure(s)",
                    report.removed, report.failures
                );
            }
        });
    }

    pub fn snapshot(&self, task_id: &str) -> Option<BackgroundTaskSnapshot> {
        let state = self
            .tasks
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(task_id)?
            .clone();
        let guard = state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        Some(guard.snapshot.clone())
    }

    pub fn list(&self) -> Vec<BackgroundTaskSnapshot> {
        let states: Vec<_> = self
            .tasks
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .values()
            .cloned()
            .collect();
        let mut snapshots: Vec<_> = states
            .into_iter()
            .map(|state| {
                state
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .snapshot
                    .clone()
            })
            .collect();
        snapshots.sort_by_key(|snapshot| snapshot.created_at_ms);
        snapshots
    }

    /// Ask a running background task to stop. Returns `Err(reason)` with
    /// `reason = "not_found"` or `reason = "not_running"` (with the snapshot).
    pub fn stop_task(&self, task_id: &str) -> Result<BackgroundTaskSnapshot, StopTaskError> {
        let state = self
            .tasks
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(task_id)
            .cloned()
            .ok_or(StopTaskError::NotFound)?;
        let mut guard = state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if guard.snapshot.finished {
            return Err(StopTaskError::NotRunning(guard.snapshot.status.clone()));
        }
        guard.stop_requested = true;
        if let Some(pid) = guard.snapshot.pid {
            kill_process_tree(pid);
        }
        guard.snapshot.updated_at_ms = now_ms();
        Ok(guard.snapshot.clone())
    }

    /// Wait until the task finishes or the timeout/cancel fires. Returns the
    /// latest snapshot (`None` when the task id is unknown).
    pub async fn wait_for_task(
        &self,
        task_id: &str,
        timeout_ms: u64,
        cancel: &CancelToken,
    ) -> Option<BackgroundTaskSnapshot> {
        let deadline = tokio::time::Instant::now() + Duration::from_millis(timeout_ms);
        loop {
            let snapshot = self.snapshot(task_id)?;
            if snapshot.finished {
                return Some(snapshot);
            }
            if tokio::time::Instant::now() >= deadline || cancel.is_cancelled() {
                return Some(snapshot);
            }
            tokio::select! {
                _ = cancel.cancelled() => return self.snapshot(task_id),
                _ = tokio::time::sleep(Duration::from_millis(20)) => {}
            }
        }
    }
}

#[derive(Debug, Clone)]
pub enum StopTaskError {
    NotFound,
    NotRunning(String),
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_log_state(dir: &Path, suffix: &str) -> (TaskState, PathBuf) {
        let task_id = format!("bash_{suffix:0>32}");
        let path = dir.join(format!("{task_id}.log"));
        let file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .expect("create test log");
        let snapshot = BackgroundTaskSnapshot {
            task_id,
            task_type: "bash".to_string(),
            status: "running".to_string(),
            description: String::new(),
            command: None,
            stdout: String::new(),
            stderr: String::new(),
            output: String::new(),
            exit_code: None,
            error: None,
            pid: None,
            finished: false,
            created_at_ms: 0,
            updated_at_ms: 0,
            session_id: None,
            output_path: path.to_string_lossy().to_string(),
        };
        let state = TaskState {
            snapshot,
            stdout_bytes: Vec::new(),
            stderr_bytes: Vec::new(),
            stop_requested: false,
            log_file: Some(file),
            log_write_failed: false,
            log_bytes_written: 0,
            log_last_stream: None,
            log_ends_with_newline: false,
            log_truncated: false,
            log_utf8_pending: [Vec::new(), Vec::new()],
        };
        (state, path)
    }

    #[test]
    fn stream_switches_insert_newline_separator_and_single_stream_bytes_are_unchanged() {
        let dir = tempfile::tempdir().unwrap();
        let (mut state, path) = test_log_state(dir.path(), "1");
        append_output_log(&mut state, LOG_STREAM_STDOUT, b"hello");
        append_output_log(&mut state, LOG_STREAM_STDOUT, b" world");
        finish_output_log(&mut state);
        assert_eq!(std::fs::read(&path).unwrap(), b"hello world");

        let (mut state, path) = test_log_state(dir.path(), "2");
        append_output_log(&mut state, LOG_STREAM_STDOUT, b"out");
        append_output_log(&mut state, LOG_STREAM_STDERR, b"err");
        finish_output_log(&mut state);
        assert_eq!(std::fs::read(&path).unwrap(), b"out\nerr");

        let (mut state, path) = test_log_state(dir.path(), "3");
        append_output_log(&mut state, LOG_STREAM_STDOUT, b"out\n");
        append_output_log(&mut state, LOG_STREAM_STDERR, b"err\n");
        finish_output_log(&mut state);
        assert_eq!(std::fs::read(&path).unwrap(), b"out\nerr\n");

        let (mut state, path) = test_log_state(dir.path(), "4");
        append_output_log(&mut state, LOG_STREAM_STDERR, b"e1");
        append_output_log(&mut state, LOG_STREAM_STDOUT, b"o1");
        finish_output_log(&mut state);
        assert_eq!(std::fs::read(&path).unwrap(), b"e1\no1");
    }

    #[test]
    fn shared_log_budget_bounds_stdout_plus_stderr_totally() {
        let dir = tempfile::tempdir().unwrap();
        let (mut state, path) = test_log_state(dir.path(), "a");
        let stdout = vec![b'a'; 600_000];
        let stderr = vec![b'b'; 600_000];
        append_output_log(&mut state, LOG_STREAM_STDOUT, &stdout);
        append_output_log(&mut state, LOG_STREAM_STDERR, &stderr);
        append_output_log(&mut state, LOG_STREAM_STDOUT, b"tail-after-cap");
        finish_output_log(&mut state);
        let bytes = std::fs::read(&path).unwrap();
        assert_eq!(bytes.len(), MAX_BACKGROUND_OUTPUT_BYTES);
        assert!(bytes[..600_000].iter().all(|byte| *byte == b'a'));
        assert_eq!(bytes[600_000], b'\n');
        assert!(bytes[600_001..].iter().all(|byte| *byte == b'b'));
        assert_eq!(*bytes.last().unwrap(), b'b');
    }

    #[test]
    fn log_truncation_respects_utf8_boundaries_and_stops_further_writes() {
        let dir = tempfile::tempdir().unwrap();

        // Remaining budget exactly fits the first multi-byte char.
        let (mut state, path) = test_log_state(dir.path(), "b");
        let prefix = vec![b'a'; MAX_BACKGROUND_OUTPUT_BYTES - 3];
        append_output_log(&mut state, LOG_STREAM_STDOUT, &prefix);
        append_output_log(&mut state, LOG_STREAM_STDOUT, "中中".as_bytes());
        append_output_log(&mut state, LOG_STREAM_STDERR, b"ignored");
        finish_output_log(&mut state);
        let bytes = std::fs::read(&path).unwrap();
        assert_eq!(bytes.len(), MAX_BACKGROUND_OUTPUT_BYTES);
        let text = std::str::from_utf8(&bytes).expect("truncated log must stay valid UTF-8");
        assert!(text.ends_with('中'));

        // Remaining budget lands mid-character: back off instead of splitting,
        // and never append separators after truncation.
        let (mut state, path) = test_log_state(dir.path(), "c");
        let prefix = vec![b'a'; MAX_BACKGROUND_OUTPUT_BYTES - 4];
        append_output_log(&mut state, LOG_STREAM_STDOUT, &prefix);
        append_output_log(&mut state, LOG_STREAM_STDOUT, "中中".as_bytes());
        append_output_log(&mut state, LOG_STREAM_STDERR, b"x");
        finish_output_log(&mut state);
        let bytes = std::fs::read(&path).unwrap();
        assert_eq!(bytes.len(), MAX_BACKGROUND_OUTPUT_BYTES - 1);
        let text = std::str::from_utf8(&bytes).expect("boundary-backed-off log must be UTF-8");
        assert!(text.ends_with('中'));
    }

    #[test]
    fn split_utf8_chunks_are_reassembled_per_stream() {
        let dir = tempfile::tempdir().unwrap();
        let (mut state, path) = test_log_state(dir.path(), "e");
        append_output_log(&mut state, LOG_STREAM_STDOUT, &[0xE4]);
        assert_eq!(std::fs::read(&path).unwrap(), b"");
        append_output_log(&mut state, LOG_STREAM_STDERR, "错".as_bytes());
        append_output_log(&mut state, LOG_STREAM_STDOUT, &[0xB8, 0xAD]);
        append_output_log(&mut state, LOG_STREAM_STDOUT, b"-ok");
        finish_output_log(&mut state);
        let bytes = std::fs::read(&path).unwrap();
        let text = std::str::from_utf8(&bytes).expect("log is valid UTF-8");
        assert!(text.contains("中"), "unexpected log: {text:?}");
        assert!(text.contains("错"), "unexpected log: {text:?}");
        assert!(text.contains("-ok"), "unexpected log: {text:?}");
        assert!(
            bytes.contains(&b'\n'),
            "stream switch should insert a newline separator: {text:?}"
        );
    }

    #[test]
    fn high_volume_dual_stream_output_is_bounded_and_valid_utf8() {
        let dir = tempfile::tempdir().unwrap();
        let (mut state, path) = test_log_state(dir.path(), "f");
        let stdout_chunk = "标准输出行-αβγ-".repeat(80);
        let stderr_chunk = "标准错误行-δϵζ-".repeat(80);
        let mut fed = 0usize;
        let mut index = 0usize;
        while fed <= MAX_BACKGROUND_OUTPUT_BYTES * 2 {
            let (stream, chunk) = if index.is_multiple_of(2) {
                (LOG_STREAM_STDOUT, stdout_chunk.as_bytes())
            } else {
                (LOG_STREAM_STDERR, stderr_chunk.as_bytes())
            };
            append_output_log(&mut state, stream, chunk);
            fed += chunk.len();
            index += 1;
        }
        finish_output_log(&mut state);
        let bytes = std::fs::read(&path).unwrap();
        assert!(
            bytes.len() <= MAX_BACKGROUND_OUTPUT_BYTES,
            "combined log exceeded budget: {} > {}",
            bytes.len(),
            MAX_BACKGROUND_OUTPUT_BYTES
        );
        assert!(
            bytes.len() >= MAX_BACKGROUND_OUTPUT_BYTES - 16,
            "combined log unexpectedly small: {}",
            bytes.len()
        );
        let text = std::str::from_utf8(&bytes).expect("high-volume log must be valid UTF-8");
        assert!(text.contains("标准输出行-αβγ-"));
        assert!(text.contains("标准错误行-δϵζ-"));
        assert!(text.contains('\n'));
    }

    #[test]
    fn utf8_truncate_len_never_splits_multibyte_sequences() {
        let sample = "aé中😀b";
        let bytes = sample.as_bytes();
        for limit in 0..=bytes.len() {
            let end = utf8_truncate_len(bytes, limit);
            assert!(end <= limit);
            assert!(
                std::str::from_utf8(&bytes[..end]).is_ok(),
                "limit {limit} produced invalid prefix"
            );
        }
    }

    #[test]
    fn cleanup_removes_expired_managed_logs_and_keeps_active_and_foreign_entries() {
        let dir = tempfile::tempdir().unwrap();
        let active_id = "bash_0123456789abcdef0123456789abcdef";
        let stale_id = "bash_fedcba9876543210fedcba9876543210";
        let fresh_id = "bash_aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        for id in [active_id, stale_id, fresh_id] {
            std::fs::write(dir.path().join(format!("{id}.log")), format!("log-{id}")).unwrap();
        }
        std::fs::write(dir.path().join("notes.txt"), b"keep").unwrap();
        std::fs::write(dir.path().join("bash_short.log"), b"keep").unwrap();
        let managed_dir = dir.path().join("bash_bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb.log");
        std::fs::create_dir_all(&managed_dir).unwrap();

        // Nothing is stale relative to the current time.
        let report = cleanup_stale_background_logs(
            dir.path(),
            Duration::from_secs(3600),
            SystemTime::now(),
            &HashSet::new(),
        );
        assert_eq!(report.removed, 0);
        assert!(dir.path().join(format!("{stale_id}.log")).is_file());

        let active: HashSet<String> = [active_id.to_string()].into_iter().collect();
        let future = SystemTime::now() + Duration::from_secs(48 * 60 * 60);
        let report =
            cleanup_stale_background_logs(dir.path(), Duration::from_secs(3600), future, &active);
        assert_eq!(report.removed, 2, "report: {report:?}");
        assert_eq!(report.skipped_active, 1, "report: {report:?}");
        assert!(dir.path().join(format!("{active_id}.log")).is_file());
        assert!(!dir.path().join(format!("{stale_id}.log")).exists());
        assert!(!dir.path().join(format!("{fresh_id}.log")).exists());
        assert!(dir.path().join("notes.txt").is_file());
        assert!(dir.path().join("bash_short.log").is_file());
        assert!(managed_dir.is_dir());
    }

    #[test]
    fn cleanup_missing_or_non_directory_root_is_a_safe_noop() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("missing");
        let report = cleanup_stale_background_logs(
            &missing,
            Duration::ZERO,
            SystemTime::now(),
            &HashSet::new(),
        );
        assert_eq!(report.removed, 0);
        assert_eq!(report.failures, 0);

        let not_a_dir = dir.path().join("plain-file");
        std::fs::write(&not_a_dir, b"x").unwrap();
        let report = cleanup_stale_background_logs(
            &not_a_dir,
            Duration::ZERO,
            SystemTime::now(),
            &HashSet::new(),
        );
        assert_eq!(report.removed, 0);
        assert!(not_a_dir.is_file());
    }

    #[cfg(unix)]
    #[test]
    fn cleanup_refuses_symlinked_root_and_symlink_entries() {
        use std::os::unix::fs::symlink;

        let real_dir = tempfile::tempdir().unwrap();
        let target_id = "bash_cccccccccccccccccccccccccccccccc";
        let target = real_dir.path().join(format!("{target_id}.log"));
        std::fs::write(&target, b"target").unwrap();

        let link_parent = tempfile::tempdir().unwrap();
        let dir_link = link_parent.path().join("logs-link");
        symlink(real_dir.path(), &dir_link).unwrap();
        let future = SystemTime::now() + Duration::from_secs(48 * 60 * 60);
        let report =
            cleanup_stale_background_logs(&dir_link, Duration::ZERO, future, &HashSet::new());
        assert_eq!(report.removed, 0);
        assert!(target.is_file(), "symlink root must not be traversed");

        let managed_symlink = real_dir
            .path()
            .join("bash_dddddddddddddddddddddddddddddddd.log");
        symlink(&target, &managed_symlink).unwrap();
        let report =
            cleanup_stale_background_logs(real_dir.path(), Duration::ZERO, future, &HashSet::new());
        assert_eq!(report.removed, 1, "only the real managed file is removed");
        assert!(target.is_file());
        assert!(std::fs::symlink_metadata(&managed_symlink).is_ok());
    }

    #[cfg(windows)]
    #[test]
    fn cleanup_refuses_directory_junction_roots_and_entries() {
        use std::os::windows::process::CommandExt;

        let create_junction = |link: &Path, target: &Path| {
            let status = std::process::Command::new("cmd")
                .arg("/C")
                .raw_arg(format!(
                    "mklink /J \"{}\" \"{}\"",
                    link.display(),
                    target.display()
                ))
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .expect("spawn mklink");
            assert!(status.success(), "mklink /J should create a junction");
        };

        let target_dir = tempfile::tempdir().unwrap();
        let target_file = target_dir
            .path()
            .join("bash_eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee.log");
        std::fs::write(&target_file, b"target").unwrap();
        let link_parent = tempfile::tempdir().unwrap();
        let junction = link_parent.path().join("junction");
        create_junction(&junction, target_dir.path());
        let future = SystemTime::now() + Duration::from_secs(48 * 60 * 60);
        let report =
            cleanup_stale_background_logs(&junction, Duration::ZERO, future, &HashSet::new());
        assert_eq!(report.removed, 0);
        assert!(target_file.is_file(), "junction root must not be traversed");

        let managed_root = tempfile::tempdir().unwrap();
        let entry_target = tempfile::tempdir().unwrap();
        let entry_target_file = entry_target.path().join("keep.log");
        std::fs::write(&entry_target_file, b"keep").unwrap();
        let junction_entry = managed_root
            .path()
            .join("bash_ffffffffffffffffffffffffffffffff.log");
        create_junction(&junction_entry, entry_target.path());
        let report = cleanup_stale_background_logs(
            managed_root.path(),
            Duration::ZERO,
            future,
            &HashSet::new(),
        );
        assert_eq!(report.removed, 0);
        assert!(entry_target_file.is_file());
        assert!(std::fs::symlink_metadata(&junction_entry).is_ok());
    }

    #[tokio::test]
    async fn manager_cleanup_protects_running_logs_then_removes_finished_expired_logs() {
        let dir = tempfile::tempdir().unwrap();
        let manager = Arc::new(BackgroundTaskManager::with_output_dir(
            dir.path().join("logs"),
        ));
        let cancel = CancelToken::new();
        #[cfg(windows)]
        let spec = BackgroundCommandSpec {
            program: "ping".to_string(),
            args: vec!["-n".to_string(), "20".to_string(), "127.0.0.1".to_string()],
            working_directory: dir.path().to_path_buf(),
            env: Vec::new(),
            command: "ping -n 20 127.0.0.1".to_string(),
            description: None,
            task_type: "bash".to_string(),
            session_id: None,
        };
        #[cfg(not(windows))]
        let spec = BackgroundCommandSpec {
            program: "sleep".to_string(),
            args: vec!["20".to_string()],
            working_directory: dir.path().to_path_buf(),
            env: Vec::new(),
            command: "sleep 20".to_string(),
            description: None,
            task_type: "bash".to_string(),
            session_id: None,
        };
        let spawned = manager.spawn_command(spec).unwrap();
        let log_path = PathBuf::from(&spawned.output_path);
        assert!(log_path.is_file());

        let orphan_path = manager
            .output_dir()
            .join("bash_11111111111111111111111111111111.log");
        std::fs::write(&orphan_path, b"orphan").unwrap();

        let future = SystemTime::now() + Duration::from_secs(48 * 60 * 60);
        let report = manager.cleanup_stale_logs(Duration::ZERO, future);
        assert_eq!(report.removed, 1, "orphan log removed: {report:?}");
        assert!(!orphan_path.exists());
        assert!(
            log_path.is_file(),
            "running task log must survive cleanup: {report:?}"
        );

        let _ = manager.stop_task(&spawned.task_id);
        let snapshot = manager
            .wait_for_task(&spawned.task_id, 5000, &cancel)
            .await
            .expect("finished snapshot");
        assert!(snapshot.finished);

        let report = manager.cleanup_stale_logs(Duration::ZERO, future);
        assert_eq!(
            report.removed, 1,
            "expired finished log removed: {report:?}"
        );
        assert!(!log_path.exists());
    }

    #[test]
    fn background_shell_creation_flags_hide_console_window_on_windows() {
        #[cfg(windows)]
        assert_eq!(background_shell_creation_flags(), 0x0800_0000);
        #[cfg(not(windows))]
        assert_eq!(background_shell_creation_flags(), 0);
    }
}
