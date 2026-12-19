//! Node.js REPL worker infrastructure for the `js` tool (`node_repl`).
//!
//! Each session lazily owns one persistent Node.js child process running the
//! embedded `js/node-repl-worker.mjs` script. The worker keeps a persistent
//! `node:vm` context so top-level bindings survive across calls, supports
//! top-level await, and exposes `require` / `importModule` / `nodeRepl`.
//!
//! Process isolation is the hard safety boundary: a sync infinite loop is
//! interrupted by the worker's `vm` timeout, an async hang by the worker's race
//! timer, and anything that blocks the worker event loop by the Rust watchdog
//! (`timeout_ms + eval_timeout_grace_ms`) which kills the process. Cancellation
//! and dropped futures (executor timeouts) kill the worker synchronously via
//! `start_kill()` in a drop guard. The next call transparently rebuilds a fresh
//! worker/kernel.
//!
//! The worker inherits only the extension-host environment allowlist
//! (`env::build_extension_host_env`), re-labeled `WITCODE_PROCESS_LABEL=node-repl`.
//! This is not a sandbox: like Bash, the `js` tool runs with the user's local
//! privileges and is gated by the `node_repl` approval flow. `node:vm` only
//! isolates REPL bindings; evaluated code can load any Node built-in via
//! `require`/`importModule` and write directly to fd 1 (`fs.writeSync(1, ...)`),
//! which the Rust line protocol treats as a `Protocol` error and kills the
//! worker. A kernel reset rebuilds the vm context and clears tracked timers and
//! console stats, but Node's module cache and main-realm state persist.

use std::collections::hash_map::DefaultHasher;
use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value as Json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStderr, ChildStdin, ChildStdout, Command as TokioCommand};
use tokio::sync::Notify;
use witcode_shared::PreinstalledEnvironment;

use crate::env::{
    build_extension_host_env_with_preinstalled, resolve_node_binary, NetworkSettings,
};
use crate::errors::WireError;
use crate::protocol::{decode_line, encode_request, IncomingMessage};

/// Embedded worker script; written to `runtime_dir` per worker and removed on drop.
pub const WORKER_SCRIPT: &str = include_str!("../js/node-repl-worker.mjs");

pub const DEFAULT_EVAL_TIMEOUT_GRACE_MS: u64 = 1500;
pub const DEFAULT_KILL_WAIT_MS: u64 = 120;
pub const DEFAULT_IDLE_TIMEOUT: Duration = Duration::from_secs(30 * 60);
pub const DEFAULT_LOGS_MAX_BYTES: usize = 64 * 1024;
pub const DEFAULT_RESULT_MAX_BYTES: usize = 64 * 1024;
pub const DEFAULT_IMAGES_MAX_BYTES: usize = 4 * 1024 * 1024;
pub const DEFAULT_MAX_IMAGES: usize = 8;
pub const DEFAULT_RESPONSE_META_MAX_BYTES: usize = 64 * 1024;
pub const DEFAULT_MAX_WORKERS: usize = 32;
/// Default V8 old-space heap cap passed to each worker via `--max-old-space-size`.
pub const DEFAULT_WORKER_MAX_OLD_SPACE_MB: u64 = 512;
/// Maximum accepted `timeout_ms` for a single evaluation (matches `JsHandler`).
pub const MAX_TIMEOUT_MS: u64 = 120_000;
/// Upper bound applied to `eval_timeout_grace_ms` (the watchdog allowance).
pub const MAX_EVAL_TIMEOUT_GRACE_MS: u64 = 60_000;
/// Upper bound for a single newline-delimited protocol frame read from the worker.
pub const MAX_WIRE_LINE_BYTES: usize = 8 * 1024 * 1024;

/// Defensive per-field byte caps mirrored from the worker (`normalizeError`).
pub const MAX_ERROR_NAME_BYTES: usize = 256;
pub const MAX_ERROR_MESSAGE_BYTES: usize = 16 * 1024;
pub const MAX_ERROR_STACK_BYTES: usize = 16 * 1024;
/// Maximum accepted image MIME type length.
pub const MAX_MIME_TYPE_BYTES: usize = 128;

/// Suffix appended to errors after the kernel has been reset.
pub const KERNEL_RESET_NOTE: &str = "kernel reset, all previous bindings were cleared; reinitialize browser/tab bindings before rerunning";

pub const LOGS_TRUNCATION_MARKER: &str = "\n[logs truncated]";
pub const OUTPUT_TRUNCATION_MARKER: &str = "\n[output truncated]";
pub const IMAGES_TRUNCATION_NOTE: &str = "\n[images truncated]";
pub const RESPONSE_META_TRUNCATION_NOTE: &str = "\n[responseMeta truncated]";
pub const ERROR_FIELD_TRUNCATION_MARKER: &str = "\n[truncated]";

const ALLOWED_IMAGE_MIME_TYPES: &[&str] = &[
    "image/png",
    "image/jpeg",
    "image/webp",
    "image/gif",
    "image/bmp",
    "image/avif",
];

const REPL_EVAL_METHOD: &str = "repl/eval";
const REPL_DISPOSE_METHOD: &str = "repl/dispose";
const DISPOSE_GRACE_MS: u64 = 300;
/// How long dispose paths wait for an in-flight evaluation to release its
/// worker lock after the process is killed (covers Eof/exit-description and
/// kill/reap handoff so dispose does not return before the child exits).
const DISPOSE_LOCK_WAIT_MS: u64 = 2_000;
const LOCK_WAIT_EXTRA_MS: u64 = 10_000;
const MAX_LOCK_WAIT_MS: u64 = 130_000;

static WORKER_FILE_COUNTER: AtomicU64 = AtomicU64::new(0);

// ---------------------------------------------------------------------------
// Public configuration / value types
// ---------------------------------------------------------------------------

/// Configuration for [`NodeReplManager`].
#[derive(Debug, Clone)]
pub struct NodeReplConfig {
    /// Explicit Node executable; `None` falls back to `WITCODE_NODE_BINARY` / `PATH`.
    pub node_binary: Option<PathBuf>,
    /// Directory for the materialized worker script; `None` falls back to the system temp dir.
    pub runtime_dir: Option<PathBuf>,
    /// Proxy / CA settings forwarded to worker processes.
    pub network: NetworkSettings,
    /// Explicit preinstalled-tools environment snapshot injected into workers.
    pub preinstalled_environment: Arc<PreinstalledEnvironment>,
    /// Extra time the Rust watchdog allows beyond `timeout_ms` before killing the worker.
    /// Values above [`MAX_EVAL_TIMEOUT_GRACE_MS`] are clamped.
    pub eval_timeout_grace_ms: u64,
    /// How long to wait for a killed worker to exit and be reaped.
    pub kill_wait_ms: u64,
    /// Idle worker reaping; `None` or `Some(Duration::ZERO)` disables idle
    /// cleanup (both the background reaper and manual `reap_idle_sessions`).
    pub idle_timeout: Option<Duration>,
    /// Maximum bytes of `logs` per call.
    pub logs_max_bytes: usize,
    /// Maximum bytes of `result` per call.
    pub result_max_bytes: usize,
    /// Maximum total bytes of `images` per call (base64 data + `mimeType`).
    pub images_max_bytes: usize,
    /// Maximum number of `images` per call.
    pub max_images: usize,
    /// Maximum serialized bytes of `responseMeta` per call.
    pub response_meta_max_bytes: usize,
    /// Maximum concurrently live workers; `0` disables the limit.
    pub max_workers: usize,
    /// V8 old-space heap cap (MiB) passed to each worker as
    /// `--max-old-space-size=<value>`; values below 64 are raised to 64.
    /// Defaults to [`DEFAULT_WORKER_MAX_OLD_SPACE_MB`] (512 MiB).
    pub worker_max_old_space_mb: u64,
}

impl Default for NodeReplConfig {
    fn default() -> Self {
        Self {
            node_binary: None,
            runtime_dir: None,
            network: NetworkSettings::default(),
            preinstalled_environment: Arc::new(PreinstalledEnvironment::default()),
            eval_timeout_grace_ms: DEFAULT_EVAL_TIMEOUT_GRACE_MS,
            kill_wait_ms: DEFAULT_KILL_WAIT_MS,
            idle_timeout: Some(DEFAULT_IDLE_TIMEOUT),
            logs_max_bytes: DEFAULT_LOGS_MAX_BYTES,
            result_max_bytes: DEFAULT_RESULT_MAX_BYTES,
            images_max_bytes: DEFAULT_IMAGES_MAX_BYTES,
            max_images: DEFAULT_MAX_IMAGES,
            response_meta_max_bytes: DEFAULT_RESPONSE_META_MAX_BYTES,
            max_workers: DEFAULT_MAX_WORKERS,
            worker_max_old_space_mb: DEFAULT_WORKER_MAX_OLD_SPACE_MB,
        }
    }
}

/// One `js` evaluation request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReplRequest {
    pub code: String,
    pub timeout_ms: u64,
    /// Display-only metadata; never sent to the worker.
    pub title: Option<String>,
    pub working_directory: PathBuf,
}

impl ReplRequest {
    pub fn new(
        code: impl Into<String>,
        timeout_ms: u64,
        working_directory: impl Into<PathBuf>,
    ) -> Self {
        Self {
            code: code.into(),
            timeout_ms,
            title: None,
            working_directory: working_directory.into(),
        }
    }

    pub fn with_title(mut self, title: impl Into<String>) -> Self {
        self.title = Some(title.into());
        self
    }
}

/// Structured error raised by evaluated JavaScript.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReplErrorInfo {
    pub name: String,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stack: Option<String>,
}

/// Image returned through `nodeRepl.emitImage`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReplImage {
    pub base64: String,
    pub mime_type: String,
}

/// Result of one `repl/eval` call. Serializes to the upstream `JsOutput` shape
/// (`kernelReset` is wire-only and never serialized into the tool output).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReplOutput {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<String>,
    #[serde(default)]
    pub logs: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<ReplErrorInfo>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub images: Vec<ReplImage>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub response_meta: Option<Json>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub browser_screenshot_paths: Vec<String>,
    #[serde(rename = "kernelReset", default, skip_serializing)]
    pub kernel_reset: bool,
}

/// Errors returned by [`NodeReplManager`] operations.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum NodeReplError {
    #[error("Node executable not found: {0}")]
    NodeNotFound(String),
    #[error("failed to start Node REPL worker: {0}")]
    Spawn(String),
    #[error("Node REPL protocol error: {0}")]
    Protocol(String),
    #[error("Node REPL execution timed out (reset={reset})")]
    Timeout { reset: bool },
    #[error("JavaScript execution was cancelled")]
    Cancelled,
    #[error("node_repl session is busy")]
    Busy,
    #[error("node_repl worker limit exceeded")]
    LimitExceeded,
    #[error("invalid node_repl input: {0}")]
    InvalidInput(String),
    #[error("node_repl internal error: {0}")]
    Internal(String),
}

/// Cooperative cancellation handle. Cloned handles share one cancellation flag.
#[derive(Debug, Clone, Default)]
pub struct NodeReplCancel {
    cancelled: Arc<AtomicBool>,
    notify: Arc<Notify>,
}

impl NodeReplCancel {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::SeqCst);
        self.notify.notify_waiters();
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::SeqCst)
    }

    /// Resolves once [`Self::cancel`] has been called (immediately if already cancelled).
    pub async fn cancelled(&self) {
        loop {
            if self.is_cancelled() {
                return;
            }
            let notified = self.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.is_cancelled() {
                return;
            }
            notified.await;
        }
    }
}

fn validate_timeout_ms(timeout_ms: u64) -> Result<(), NodeReplError> {
    if timeout_ms == 0 {
        return Err(NodeReplError::InvalidInput(
            "timeout_ms must be greater than 0".to_owned(),
        ));
    }
    if timeout_ms > MAX_TIMEOUT_MS {
        return Err(NodeReplError::InvalidInput(format!(
            "timeout_ms must not exceed {MAX_TIMEOUT_MS}"
        )));
    }
    Ok(())
}

fn effective_eval_grace_ms(grace_ms: u64) -> u64 {
    grace_ms.min(MAX_EVAL_TIMEOUT_GRACE_MS)
}

/// Computes the Rust watchdog budget (`timeout_ms + clamped grace`) with a
/// checked addition so extreme public-API values cannot overflow `Instant + Duration`.
fn compute_watchdog_ms(timeout_ms: u64, grace_ms: u64) -> Result<u64, NodeReplError> {
    timeout_ms
        .checked_add(effective_eval_grace_ms(grace_ms))
        .ok_or_else(|| NodeReplError::InvalidInput("timeout_ms is too large".to_owned()))
}

// ---------------------------------------------------------------------------
// Manager
// ---------------------------------------------------------------------------

/// Owns the session → worker map and all output/timeout policy.
pub struct NodeReplManager {
    inner: Arc<Inner>,
}

impl NodeReplManager {
    pub fn new(config: NodeReplConfig) -> Arc<Self> {
        let inner = Arc::new(Inner {
            config,
            sessions: Mutex::new(HashMap::new()),
            live_workers: Arc::new(AtomicUsize::new(0)),
            reaper_started: AtomicBool::new(false),
        });
        ensure_reaper(&inner);
        Arc::new(Self { inner })
    }

    pub fn config(&self) -> &NodeReplConfig {
        &self.inner.config
    }

    /// Resolves the Node executable without spawning a worker.
    pub fn node_available(&self) -> bool {
        resolve_node_binary(self.inner.config.node_binary.as_deref()).is_ok()
    }

    /// Number of session entries currently tracked.
    pub fn session_count(&self) -> usize {
        self.inner.sessions.lock().map(|map| map.len()).unwrap_or(0)
    }

    /// Number of live worker processes. Probes tracked processes with
    /// `try_wait` first so workers that exited while idle are not counted.
    pub fn active_worker_count(&self) -> usize {
        probe_dead_workers(&self.inner);
        self.inner.live_workers.load(Ordering::SeqCst)
    }

    /// PID of the live worker for `session_id`, if any.
    pub fn worker_pid(&self, session_id: &str) -> Option<u32> {
        let entry = self.inner.sessions.lock().ok()?.get(session_id).cloned()?;
        let process = entry.current.lock().ok()?.clone()?;
        if process.is_dead() {
            None
        } else {
            Some(process.pid)
        }
    }

    /// Evaluates `request.code` in the session's persistent worker, lazily
    /// spawning a worker (and a fresh kernel) when needed.
    ///
    /// Timeouts/crashes are reported as `Ok(ReplOutput { error, kernel_reset: true, .. })`
    /// so the model receives a consistent "kernel reset" hint; cancellation is
    /// returned as `Err(NodeReplError::Cancelled)`.
    pub async fn execute(
        &self,
        session_id: &str,
        request: ReplRequest,
        cancel: NodeReplCancel,
    ) -> Result<ReplOutput, NodeReplError> {
        if session_id.trim().is_empty() {
            return Err(NodeReplError::InvalidInput(
                "session_id must not be empty".to_owned(),
            ));
        }
        validate_timeout_ms(request.timeout_ms)?;
        if !request.working_directory.is_dir() {
            return Err(NodeReplError::InvalidInput(format!(
                "working directory does not exist: {}",
                request.working_directory.display()
            )));
        }
        if cancel.is_cancelled() {
            return Err(NodeReplError::Cancelled);
        }
        ensure_reaper(&self.inner);
        let config = &self.inner.config;
        let watchdog_ms = compute_watchdog_ms(request.timeout_ms, config.eval_timeout_grace_ms)?;
        let lock_wait_ms = request
            .timeout_ms
            .saturating_add(LOCK_WAIT_EXTRA_MS)
            .clamp(1_000, MAX_LOCK_WAIT_MS);

        // The idle reaper may retire an entry while an execute is waiting for
        // its lock; retry on the fresh replacement entry instead of running on
        // an orphaned SessionEntry.
        let mut entry = session_entry(&self.inner, session_id);
        let mut guard = loop {
            let guard = tokio::select! {
                biased;
                _ = cancel.cancelled() => return Err(NodeReplError::Cancelled),
                locked = tokio::time::timeout(
                    Duration::from_millis(lock_wait_ms),
                    entry.worker.lock(),
                ) => {
                    match locked {
                        Ok(guard) => guard,
                        Err(_) => return Err(NodeReplError::Busy),
                    }
                }
            };
            if entry.closed.load(Ordering::SeqCst) {
                return Err(NodeReplError::Internal(
                    "node_repl session was disposed".to_owned(),
                ));
            }
            if entry.retired.load(Ordering::SeqCst) {
                drop(guard);
                if cancel.is_cancelled() {
                    return Err(NodeReplError::Cancelled);
                }
                entry = session_entry(&self.inner, session_id);
                continue;
            }
            break guard;
        };
        entry.touch();

        let needs_spawn = match guard.as_ref() {
            Some(worker) => worker.process.is_dead(),
            None => true,
        };
        if needs_spawn {
            if let Some(old) = guard.take() {
                clear_current(&entry);
                terminate_worker(old, config.kill_wait_ms).await;
            }
            #[cfg(test)]
            test_support::wait_for_test_spawn_gate(session_id).await;
            if entry.closed.load(Ordering::SeqCst) {
                return Err(NodeReplError::Internal(
                    "node_repl session was disposed".to_owned(),
                ));
            }
            let worker = spawn_worker(&self.inner, session_id, &request.working_directory)?;
            if entry.closed.load(Ordering::SeqCst) {
                terminate_worker(worker, config.kill_wait_ms).await;
                return Err(NodeReplError::Internal(
                    "node_repl session was disposed".to_owned(),
                ));
            }
            set_current(&entry, Some(Arc::clone(&worker.process)));
            *guard = Some(worker);
            if entry.closed.load(Ordering::SeqCst) {
                clear_current(&entry);
                if let Some(worker) = guard.take() {
                    terminate_worker(worker, config.kill_wait_ms).await;
                }
                return Err(NodeReplError::Internal(
                    "node_repl session was disposed".to_owned(),
                ));
            }
        }
        if entry.closed.load(Ordering::SeqCst) {
            clear_current(&entry);
            if let Some(worker) = guard.take() {
                terminate_worker(worker, config.kill_wait_ms).await;
            }
            return Err(NodeReplError::Internal(
                "node_repl session was disposed".to_owned(),
            ));
        }

        let worker = guard
            .as_mut()
            .ok_or_else(|| NodeReplError::Internal("node_repl worker missing".to_owned()))?;
        let process = Arc::clone(&worker.process);
        let mut kill_guard = KillGuard::new(process);
        worker.next_id = worker.next_id.wrapping_add(1);
        if worker.next_id == 0 {
            worker.next_id = 1;
        }
        let request_id = worker.next_id;
        let params = build_eval_params(config, &request);
        let line = encode_request(request_id, REPL_EVAL_METHOD, &params);
        let deadline = tokio::time::Instant::now() + Duration::from_millis(watchdog_ms);

        let outcome = wait_for_response(worker, request_id, &line, deadline, &cancel).await;
        let result = match outcome {
            WaitOutcome::Response(value) => {
                let flags = OutputTruncationFlags::from_wire(&value);
                match serde_json::from_value::<ReplOutput>(value) {
                    Ok(output) => {
                        let output = match flags {
                            Some(flags) => clamp_output_with_flags(output, config, flags),
                            None => clamp_output(output, config),
                        };
                        kill_guard.disarm();
                        entry.touch();
                        Ok(output)
                    }
                    Err(error) => {
                        kill_guard.disarm();
                        retire_worker(&entry, guard.take(), config.kill_wait_ms).await;
                        Err(NodeReplError::Protocol(format!(
                            "invalid worker response: {error}"
                        )))
                    }
                }
            }
            WaitOutcome::RemoteError(error) => {
                kill_guard.disarm();
                if error.code == "timeout" {
                    let message = if error.message.contains("kernel reset") {
                        error.message
                    } else {
                        format!("{}; {KERNEL_RESET_NOTE}", error.message)
                    };
                    entry.touch();
                    Ok(ReplOutput {
                        logs: String::new(),
                        error: Some(ReplErrorInfo {
                            name: "TimeoutError".to_owned(),
                            message,
                            stack: None,
                        }),
                        kernel_reset: true,
                        ..ReplOutput::default()
                    })
                } else {
                    retire_worker(&entry, guard.take(), config.kill_wait_ms).await;
                    Err(NodeReplError::Protocol(format!(
                        "worker error {}: {}",
                        error.code, error.message
                    )))
                }
            }
            WaitOutcome::Timeout => {
                kill_guard.disarm();
                retire_worker(&entry, guard.take(), config.kill_wait_ms).await;
                entry.touch();
                Ok(timeout_output(request.timeout_ms))
            }
            WaitOutcome::Cancelled => {
                kill_guard.disarm();
                retire_worker(&entry, guard.take(), config.kill_wait_ms).await;
                Err(NodeReplError::Cancelled)
            }
            WaitOutcome::Eof => {
                kill_guard.disarm();
                let worker = guard.take();
                clear_current(&entry);
                entry.touch();
                let output = if let Some(worker) = worker {
                    let status = describe_exit(&worker.process, config.kill_wait_ms).await;
                    let stderr_tail = worker
                        .stderr_tail
                        .lock()
                        .map(|guard| guard.clone())
                        .unwrap_or_default();
                    let mut message = format!(
                        "Node.js REPL worker exited unexpectedly ({status}) ; {KERNEL_RESET_NOTE}"
                    );
                    let stderr_trimmed = stderr_tail.trim();
                    if !stderr_trimmed.is_empty() {
                        message.push_str("\nstderr: ");
                        message.push_str(&truncate_for_message(stderr_trimmed, 1024));
                    }
                    drop(worker);
                    ReplOutput {
                        logs: String::new(),
                        error: Some(ReplErrorInfo {
                            name: "Error".to_owned(),
                            message,
                            stack: None,
                        }),
                        kernel_reset: true,
                        ..ReplOutput::default()
                    }
                } else {
                    ReplOutput {
                        logs: String::new(),
                        error: Some(ReplErrorInfo {
                            name: "Error".to_owned(),
                            message: format!(
                                "Node.js REPL worker exited unexpectedly (code=unknown, signal=unknown) ; {KERNEL_RESET_NOTE}"
                            ),
                            stack: None,
                        }),
                        kernel_reset: true,
                        ..ReplOutput::default()
                    }
                };
                Ok(output)
            }
            WaitOutcome::Protocol(message) => {
                kill_guard.disarm();
                retire_worker(&entry, guard.take(), config.kill_wait_ms).await;
                Err(NodeReplError::Protocol(message))
            }
        };
        drop(guard);
        result
    }

    /// Disposes one session's worker and removes the session entry. Idempotent.
    pub async fn dispose_session(&self, session_id: &str) {
        let entry = match self.inner.sessions.lock() {
            Ok(mut map) => map.remove(session_id),
            Err(poisoned) => poisoned.into_inner().remove(session_id),
        };
        let Some(entry) = entry else {
            return;
        };
        entry.closed.store(true, Ordering::SeqCst);
        let kill_wait_ms = self.inner.config.kill_wait_ms;
        let worker = take_worker_for_dispose(&entry).await;
        clear_current(&entry);
        if let Some(worker) = worker {
            shutdown_worker(worker, kill_wait_ms).await;
        }
        entry.retired.store(true, Ordering::SeqCst);
    }

    /// Kills and removes every session worker, waiting for in-flight workers to
    /// exit and be reaped before returning.
    pub async fn dispose_all(&self) {
        let entries: Vec<Arc<SessionEntry>> = match self.inner.sessions.lock() {
            Ok(mut map) => map.drain().map(|(_, entry)| entry).collect(),
            Err(poisoned) => poisoned
                .into_inner()
                .drain()
                .map(|(_, entry)| entry)
                .collect(),
        };
        let kill_wait_ms = self.inner.config.kill_wait_ms;
        let mut set = tokio::task::JoinSet::new();
        for entry in entries {
            entry.closed.store(true, Ordering::SeqCst);
            kill_current(&entry);
            set.spawn(async move {
                let worker = take_worker_for_dispose(&entry).await;
                clear_current(&entry);
                if let Some(worker) = worker {
                    terminate_worker(worker, kill_wait_ms).await;
                }
                entry.retired.store(true, Ordering::SeqCst);
            });
        }
        while set.join_next().await.is_some() {}
    }

    /// Reaps workers that have been idle for at least `idle_timeout`.
    /// Returns the number of workers disposed.
    pub async fn reap_idle_sessions(&self) -> usize {
        reap_idle(&self.inner).await
    }
}

struct Inner {
    config: NodeReplConfig,
    sessions: Mutex<HashMap<String, Arc<SessionEntry>>>,
    live_workers: Arc<AtomicUsize>,
    reaper_started: AtomicBool,
}

impl Drop for Inner {
    fn drop(&mut self) {
        let entries: Vec<Arc<SessionEntry>> = match self.sessions.lock() {
            Ok(map) => map.values().cloned().collect(),
            Err(poisoned) => poisoned.into_inner().values().cloned().collect(),
        };
        for entry in entries {
            kill_current(&entry);
            if let Ok(mut guard) = entry.worker.try_lock() {
                let _ = guard.take();
            }
            clear_current(&entry);
        }
    }
}

struct SessionEntry {
    worker: tokio::sync::Mutex<Option<Worker>>,
    current: Mutex<Option<Arc<WorkerProcess>>>,
    last_activity: Mutex<Instant>,
    closed: AtomicBool,
    retired: AtomicBool,
}

impl SessionEntry {
    fn new() -> Self {
        Self {
            worker: tokio::sync::Mutex::new(None),
            current: Mutex::new(None),
            last_activity: Mutex::new(Instant::now()),
            closed: AtomicBool::new(false),
            retired: AtomicBool::new(false),
        }
    }

    fn touch(&self) {
        let mut guard = self
            .last_activity
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *guard = Instant::now();
    }

    fn is_idle_for(&self, idle: Duration) -> bool {
        let guard = self
            .last_activity
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.elapsed() >= idle
    }
}

fn session_entry(inner: &Inner, session_id: &str) -> Arc<SessionEntry> {
    let mut map = inner
        .sessions
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some(entry) = map.get(session_id) {
        return Arc::clone(entry);
    }
    let entry = Arc::new(SessionEntry::new());
    map.insert(session_id.to_owned(), Arc::clone(&entry));
    entry
}

fn set_current(entry: &SessionEntry, process: Option<Arc<WorkerProcess>>) {
    let mut guard = entry
        .current
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    *guard = process;
}

fn clear_current(entry: &SessionEntry) {
    let mut guard = entry
        .current
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    *guard = None;
}

fn kill_current(entry: &SessionEntry) {
    let guard = entry
        .current
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some(process) = guard.as_ref() {
        process.kill_now();
    }
}

/// Takes the worker from an entry for disposal. If an evaluation currently owns
/// the lock, kills the process synchronously and waits (bounded) for the
/// in-flight execute path to observe EOF/exit, reap the child and release the
/// guard so dispose can return with the worker truly gone.
async fn take_worker_for_dispose(entry: &SessionEntry) -> Option<Worker> {
    if let Ok(mut guard) = entry.worker.try_lock() {
        return guard.take();
    }
    kill_current(entry);
    match tokio::time::timeout(
        Duration::from_millis(DISPOSE_LOCK_WAIT_MS),
        entry.worker.lock(),
    )
    .await
    {
        Ok(mut guard) => guard.take(),
        Err(_) => {
            kill_current(entry);
            None
        }
    }
}

// ---------------------------------------------------------------------------
// Idle reaping
// ---------------------------------------------------------------------------

fn ensure_reaper(inner: &Arc<Inner>) {
    let Some(idle) = inner.config.idle_timeout else {
        return;
    };
    if idle.is_zero() {
        return;
    }
    if inner.reaper_started.load(Ordering::SeqCst) {
        return;
    }
    let Ok(handle) = tokio::runtime::Handle::try_current() else {
        return;
    };
    if inner.reaper_started.swap(true, Ordering::SeqCst) {
        return;
    }
    let weak = Arc::downgrade(inner);
    let interval = (idle / 4).clamp(Duration::from_millis(20), Duration::from_secs(60));
    handle.spawn(async move {
        loop {
            tokio::time::sleep(interval).await;
            let Some(inner) = weak.upgrade() else {
                break;
            };
            reap_idle(&inner).await;
        }
    });
}

async fn reap_idle(inner: &Arc<Inner>) -> usize {
    let Some(idle) = inner.config.idle_timeout else {
        return 0;
    };
    if idle.is_zero() {
        // `Some(Duration::ZERO)` is treated as disabled, matching ensure_reaper.
        return 0;
    }
    let entries: Vec<(String, Arc<SessionEntry>)> = match inner.sessions.lock() {
        Ok(map) => map
            .iter()
            .map(|(id, entry)| (id.clone(), Arc::clone(entry)))
            .collect(),
        Err(poisoned) => poisoned
            .into_inner()
            .iter()
            .map(|(id, entry)| (id.clone(), Arc::clone(entry)))
            .collect(),
    };
    let mut disposed = 0;
    for (session_id, entry) in entries {
        if !entry.is_idle_for(idle) {
            continue;
        }
        let Ok(mut guard) = entry.worker.try_lock() else {
            continue;
        };
        if entry.closed.load(Ordering::SeqCst)
            || entry.retired.load(Ordering::SeqCst)
            || !entry.is_idle_for(idle)
        {
            continue;
        }
        let worker = guard.take();
        if let Some(worker) = worker {
            clear_current(&entry);
            shutdown_worker(worker, inner.config.kill_wait_ms).await;
            disposed += 1;
        }
        // Remove the map entry only if it is still the same Arc. Any execute
        // that cloned the old Arc and is waiting on the worker lock will see
        // `retired` after we release the guard and re-fetch a fresh entry.
        let removed_same = {
            let mut map = inner
                .sessions
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            match map.get(&session_id) {
                Some(current) if Arc::ptr_eq(current, &entry) => {
                    map.remove(&session_id);
                    true
                }
                Some(_) => {
                    // Force the stale guard to drop before the map lock path
                    // returns; a replacement entry belongs to another execute.
                    false
                }
                None => false,
            }
        };
        let _ = removed_same;
        entry.retired.store(true, Ordering::SeqCst);
        drop(guard);
    }
    disposed
}

// ---------------------------------------------------------------------------
// Worker process management
// ---------------------------------------------------------------------------

/// Synchronously killable view of the worker child process. The `Child` lives
/// behind a std mutex so the drop guard can call `start_kill()` from `Drop`.
struct WorkerProcess {
    pid: u32,
    child: Mutex<Option<Child>>,
    dead: AtomicBool,
    live_counter: Arc<AtomicUsize>,
    counted: AtomicBool,
}

impl WorkerProcess {
    fn new(pid: u32, child: Child, live_counter: Arc<AtomicUsize>) -> Self {
        Self {
            pid,
            child: Mutex::new(Some(child)),
            dead: AtomicBool::new(false),
            live_counter,
            counted: AtomicBool::new(true),
        }
    }

    fn release_count(&self) {
        if self.counted.swap(false, Ordering::SeqCst) {
            self.live_counter.fetch_sub(1, Ordering::SeqCst);
        }
    }

    fn mark_dead(&self) {
        self.dead.store(true, Ordering::SeqCst);
        self.release_count();
    }

    fn kill_now(&self) {
        self.dead.store(true, Ordering::SeqCst);
        self.release_count();
        let mut guard = self
            .child
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(child) = guard.as_mut() {
            let _ = child.start_kill();
        }
    }

    fn take_child(&self) -> Option<Child> {
        let mut guard = self
            .child
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.take()
    }

    /// Returns whether the worker process has exited. In addition to the
    /// explicit dead flag (set by kill/shutdown), probes the child with
    /// `try_wait()` so a worker that exited while idle is detected and its
    /// live-worker slot is released before the next call/spawn.
    fn is_dead(&self) -> bool {
        if self.dead.load(Ordering::SeqCst) {
            return true;
        }
        let exited = {
            let mut guard = self
                .child
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            match guard.as_mut() {
                Some(child) => match child.try_wait() {
                    Ok(Some(_)) => true,
                    Ok(None) => false,
                    Err(_) => true,
                },
                None => true,
            }
        };
        if exited {
            self.mark_dead();
        }
        exited
    }
}

/// Probes every session's current worker process with `try_wait()` so workers
/// that died between calls release their live-worker slot and are reported as
/// dead by counters/PID lookups.
fn probe_dead_workers(inner: &Inner) {
    let entries: Vec<Arc<SessionEntry>> = match inner.sessions.lock() {
        Ok(map) => map.values().cloned().collect(),
        Err(poisoned) => poisoned.into_inner().values().cloned().collect(),
    };
    for entry in entries {
        let process = match entry.current.lock() {
            Ok(guard) => guard.clone(),
            Err(poisoned) => poisoned.into_inner().clone(),
        };
        if let Some(process) = process {
            let _ = process.is_dead();
        }
    }
}

impl Drop for WorkerProcess {
    fn drop(&mut self) {
        self.release_count();
    }
}

struct Worker {
    process: Arc<WorkerProcess>,
    stdin: Option<ChildStdin>,
    stdout: BufReader<ChildStdout>,
    stderr_tail: Arc<Mutex<String>>,
    // Kept alive for the lifetime of the worker; removed on drop.
    #[allow(dead_code)]
    script: ReplWorkerFile,
    next_id: u64,
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.process.kill_now();
    }
}

/// Guard that kills the worker synchronously if the execute future is dropped
/// (e.g. executor timeout drops the handler future).
struct KillGuard {
    process: Option<Arc<WorkerProcess>>,
}

impl KillGuard {
    fn new(process: Arc<WorkerProcess>) -> Self {
        Self {
            process: Some(process),
        }
    }

    fn disarm(&mut self) {
        self.process = None;
    }
}

impl Drop for KillGuard {
    fn drop(&mut self) {
        if let Some(process) = self.process.take() {
            process.kill_now();
        }
    }
}

/// Embedded worker script materialized into `runtime_dir`; removed on drop.
#[derive(Debug)]
struct ReplWorkerFile {
    path: PathBuf,
}

impl ReplWorkerFile {
    fn materialize(runtime_dir: &Path) -> std::io::Result<Self> {
        std::fs::create_dir_all(runtime_dir)?;
        let timestamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or(0);
        let counter = WORKER_FILE_COUNTER.fetch_add(1, Ordering::Relaxed);
        let file_name = format!(
            "witcode-node-repl-worker-{}-{timestamp}-{counter}.mjs",
            std::process::id()
        );
        let path = runtime_dir.join(file_name);
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)?;
        std::io::Write::write_all(&mut file, WORKER_SCRIPT.as_bytes())?;
        file.sync_all()?;
        Ok(Self { path })
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for ReplWorkerFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

/// Reserves one slot in `live_workers`; releases on drop unless disarmed.
struct SlotGuard {
    counter: Arc<AtomicUsize>,
    armed: bool,
}

impl Drop for SlotGuard {
    fn drop(&mut self) {
        if self.armed {
            self.counter.fetch_sub(1, Ordering::SeqCst);
        }
    }
}

fn reserve_worker_slot(inner: &Inner) -> Result<SlotGuard, NodeReplError> {
    let max = inner.config.max_workers;
    if max == 0 {
        inner.live_workers.fetch_add(1, Ordering::SeqCst);
        return Ok(SlotGuard {
            counter: Arc::clone(&inner.live_workers),
            armed: true,
        });
    }
    loop {
        let current = inner.live_workers.load(Ordering::SeqCst);
        if current >= max {
            // Workers that exited while idle may still hold slots; reclaim them
            // before reporting LimitExceeded.
            probe_dead_workers(inner);
            let refreshed = inner.live_workers.load(Ordering::SeqCst);
            if refreshed >= max {
                return Err(NodeReplError::LimitExceeded);
            }
            continue;
        }
        match inner.live_workers.compare_exchange_weak(
            current,
            current + 1,
            Ordering::SeqCst,
            Ordering::SeqCst,
        ) {
            Ok(_) => {
                return Ok(SlotGuard {
                    counter: Arc::clone(&inner.live_workers),
                    armed: true,
                });
            }
            Err(_) => continue,
        }
    }
}

fn session_env_label(session_id: &str) -> String {
    let mut hasher = DefaultHasher::new();
    session_id.hash(&mut hasher);
    format!("{:016x}", hasher.finish())
}

fn spawn_worker(
    inner: &Arc<Inner>,
    session_id: &str,
    working_directory: &Path,
) -> Result<Worker, NodeReplError> {
    let mut slot = reserve_worker_slot(inner)?;
    let node_binary = resolve_node_binary(inner.config.node_binary.as_deref())
        .map_err(|error| NodeReplError::NodeNotFound(error.to_string()))?;
    let runtime_dir = inner
        .config
        .runtime_dir
        .clone()
        .unwrap_or_else(std::env::temp_dir);
    let script = ReplWorkerFile::materialize(&runtime_dir).map_err(|error| {
        NodeReplError::Spawn(format!(
            "failed to write node REPL worker script to {}: {error}",
            runtime_dir.display()
        ))
    })?;
    let mut command = TokioCommand::new(&node_binary);
    let heap_mb = inner.config.worker_max_old_space_mb.max(64);
    command
        .arg(format!("--max-old-space-size={heap_mb}"))
        .arg("--no-warnings")
        .arg(script.path());
    command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    command.kill_on_drop(true);
    command.current_dir(working_directory);
    command.env_clear();
    let env = match build_extension_host_env_with_preinstalled(
        &inner.config.network,
        &inner.config.preinstalled_environment,
        std::env::var_os("PATH").as_deref(),
    ) {
        Ok(env) => env,
        Err(error) => return Err(NodeReplError::Spawn(error.to_string())),
    };
    for (key, value) in env {
        command.env(key, value);
    }
    command.env("WITCODE_PROCESS_LABEL", "node-repl");
    command.env("WITCODE_NODE_REPL_SESSION", session_env_label(session_id));
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // CREATE_NO_WINDOW: no console window flashes for each worker process.
        command.as_std_mut().creation_flags(0x0800_0000);
    }
    let mut process = command.spawn().map_err(|error| {
        NodeReplError::Spawn(format!(
            "failed to spawn {}: {error}",
            node_binary.display()
        ))
    })?;
    let pid = process.id().unwrap_or(0);
    let (Some(stdin), Some(stdout), Some(stderr)) = (
        process.stdin.take(),
        process.stdout.take(),
        process.stderr.take(),
    ) else {
        let _ = process.start_kill();
        return Err(NodeReplError::Spawn(
            "failed to capture node REPL worker stdio pipes".to_owned(),
        ));
    };
    let stderr_tail = Arc::new(Mutex::new(String::new()));
    spawn_stderr_reader(stderr, Arc::clone(&stderr_tail));
    let worker_process = Arc::new(WorkerProcess::new(
        pid,
        process,
        Arc::clone(&inner.live_workers),
    ));
    slot.armed = false;
    Ok(Worker {
        process: worker_process,
        stdin: Some(stdin),
        stdout: BufReader::new(stdout),
        stderr_tail,
        script,
        next_id: 0,
    })
}

fn spawn_stderr_reader(stderr: ChildStderr, tail: Arc<Mutex<String>>) {
    tokio::spawn(async move {
        const MAX_LINE: usize = 64 * 1024;
        const MAX_TAIL: usize = 16 * 1024;
        let mut reader = BufReader::new(stderr);
        loop {
            match read_line_limited(&mut reader, MAX_LINE).await {
                Ok(None) => break,
                Err(_) => {
                    // Drain until the next newline or EOF so stderr cannot fill
                    // its pipe and block the worker.
                    loop {
                        match reader.fill_buf().await {
                            Ok([]) => return,
                            Ok(chunk) => {
                                let position = chunk.iter().position(|byte| *byte == b'\n');
                                let end = position.map(|pos| pos + 1).unwrap_or(chunk.len());
                                let reached_newline = position.is_some();
                                reader.consume(end);
                                if reached_newline {
                                    break;
                                }
                            }
                            Err(_) => return,
                        }
                    }
                }
                Ok(Some(line)) => {
                    let text = String::from_utf8_lossy(&line);
                    let trimmed = text.trim_end_matches(['\r', '\n']);
                    if trimmed.is_empty() {
                        continue;
                    }
                    let mut guard = tail.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                    if guard.len() + trimmed.len() + 1 > MAX_TAIL {
                        let overflow = guard.len() + trimmed.len() + 1 - MAX_TAIL;
                        let mut cut = overflow.min(guard.len());
                        while cut < guard.len() && !guard.is_char_boundary(cut) {
                            cut += 1;
                        }
                        guard.drain(..cut);
                    }
                    guard.push_str(trimmed);
                    guard.push('\n');
                }
            }
        }
    });
}

/// Kills the worker immediately and waits up to `kill_wait_ms` for reaping.
async fn terminate_worker(worker: Worker, kill_wait_ms: u64) {
    worker.process.kill_now();
    if let Some(mut child) = worker.process.take_child() {
        let wait = Duration::from_millis(kill_wait_ms.max(1));
        if tokio::time::timeout(wait, child.wait()).await.is_err() {
            let _ = child.start_kill();
            let _ = tokio::time::timeout(wait, child.wait()).await;
        }
    }
}

/// Asks the worker to dispose (300 ms grace) and kills it if it does not exit.
async fn shutdown_worker(mut worker: Worker, kill_wait_ms: u64) {
    worker.process.mark_dead();
    if let Some(mut stdin) = worker.stdin.take() {
        let line = encode_request(0, REPL_DISPOSE_METHOD, &json!({}));
        let _ = tokio::time::timeout(Duration::from_millis(100), async {
            stdin.write_all(line.as_bytes()).await?;
            stdin.write_all(b"\n").await?;
            stdin.flush().await?;
            stdin.shutdown().await
        })
        .await;
    }
    let Some(mut child) = worker.process.take_child() else {
        return;
    };
    if tokio::time::timeout(Duration::from_millis(DISPOSE_GRACE_MS), child.wait())
        .await
        .is_err()
    {
        let _ = child.start_kill();
        let wait = Duration::from_millis(kill_wait_ms.max(1));
        if tokio::time::timeout(wait, child.wait()).await.is_err() {
            let _ = child.start_kill();
            let _ = tokio::time::timeout(Duration::from_millis(500), child.wait()).await;
        }
    }
}

async fn retire_worker(entry: &SessionEntry, worker: Option<Worker>, kill_wait_ms: u64) {
    clear_current(entry);
    if let Some(worker) = worker {
        terminate_worker(worker, kill_wait_ms).await;
    }
}

async fn describe_exit(process: &Arc<WorkerProcess>, kill_wait_ms: u64) -> String {
    process.mark_dead();
    let Some(mut child) = process.take_child() else {
        return "code=unknown, signal=unknown".to_owned();
    };
    let wait = Duration::from_millis(kill_wait_ms.max(500));
    match tokio::time::timeout(wait, child.wait()).await {
        Ok(Ok(status)) => format_exit_status(status),
        Ok(Err(error)) => format!("code=unknown, signal=unknown (wait error: {error})"),
        Err(_) => {
            let _ = child.start_kill();
            let _ = tokio::time::timeout(Duration::from_millis(500), child.wait()).await;
            "code=unknown, signal=unknown".to_owned()
        }
    }
}

fn format_exit_status(status: std::process::ExitStatus) -> String {
    let code = status
        .code()
        .map(|code| code.to_string())
        .unwrap_or_else(|| "none".to_owned());
    #[cfg(unix)]
    let signal = {
        use std::os::unix::process::ExitStatusExt;
        status
            .signal()
            .map(|signal| signal.to_string())
            .unwrap_or_else(|| "none".to_owned())
    };
    #[cfg(not(unix))]
    let signal = "none".to_owned();
    format!("code={code}, signal={signal}")
}

// ---------------------------------------------------------------------------
// Eval wire exchange
// ---------------------------------------------------------------------------

enum WaitOutcome {
    Response(Json),
    RemoteError(WireError),
    Timeout,
    Cancelled,
    Eof,
    Protocol(String),
}

enum LineReadError {
    Io,
    TooLong(usize),
}

async fn read_line_limited<R: tokio::io::AsyncBufRead + Unpin>(
    reader: &mut R,
    limit: usize,
) -> Result<Option<Vec<u8>>, LineReadError> {
    let mut buffer: Vec<u8> = Vec::new();
    loop {
        let available = reader.fill_buf().await.map_err(|_| LineReadError::Io)?;
        if available.is_empty() {
            if buffer.is_empty() {
                return Ok(None);
            }
            return Ok(Some(buffer));
        }
        if let Some(position) = available.iter().position(|byte| *byte == b'\n') {
            if buffer.len() + position + 1 > limit {
                return Err(LineReadError::TooLong(limit));
            }
            buffer.extend_from_slice(&available[..position]);
            reader.consume(position + 1);
            if buffer.last() == Some(&b'\r') {
                buffer.pop();
            }
            return Ok(Some(buffer));
        }
        let length = available.len();
        if buffer.len() + length > limit {
            return Err(LineReadError::TooLong(limit));
        }
        buffer.extend_from_slice(available);
        reader.consume(length);
    }
}

fn build_eval_params(config: &NodeReplConfig, request: &ReplRequest) -> Json {
    json!({
        "code": request.code,
        "timeoutMs": request.timeout_ms,
        "workingDirectory": request.working_directory.to_string_lossy(),
        "logsMaxBytes": config.logs_max_bytes,
        "resultMaxBytes": config.result_max_bytes,
        "imagesMaxBytes": config.images_max_bytes,
        "maxImages": config.max_images,
        "responseMetaMaxBytes": config.response_meta_max_bytes,
    })
}

async fn wait_for_response(
    worker: &mut Worker,
    request_id: u64,
    line: &str,
    deadline: tokio::time::Instant,
    cancel: &NodeReplCancel,
) -> WaitOutcome {
    if cancel.is_cancelled() {
        return WaitOutcome::Cancelled;
    }
    let write_result = {
        let Some(stdin) = worker.stdin.as_mut() else {
            return WaitOutcome::Protocol("worker stdin is closed".to_owned());
        };
        tokio::select! {
            biased;
            _ = cancel.cancelled() => return WaitOutcome::Cancelled,
            result = tokio::time::timeout_at(deadline, async {
                stdin.write_all(line.as_bytes()).await?;
                stdin.write_all(b"\n").await?;
                stdin.flush().await?;
                Ok::<(), std::io::Error>(())
            }) => result,
        }
    };
    match write_result {
        Err(_) => return WaitOutcome::Timeout,
        Ok(Err(_)) => return WaitOutcome::Eof,
        Ok(Ok(())) => {}
    }
    loop {
        tokio::select! {
            biased;
            _ = cancel.cancelled() => return WaitOutcome::Cancelled,
            _ = tokio::time::sleep_until(deadline) => return WaitOutcome::Timeout,
            read = read_line_limited(&mut worker.stdout, MAX_WIRE_LINE_BYTES) => {
                match read {
                    Err(LineReadError::TooLong(limit)) => {
                        return WaitOutcome::Protocol(format!(
                            "worker response exceeded {limit} bytes"
                        ));
                    }
                    Err(LineReadError::Io) | Ok(None) => return WaitOutcome::Eof,
                    Ok(Some(bytes)) => {
                        let text = String::from_utf8_lossy(&bytes);
                        let trimmed = text.trim();
                        if trimmed.is_empty() {
                            continue;
                        }
                        match decode_line(trimmed) {
                            Ok(IncomingMessage::Response { id, result }) => {
                                if id != request_id {
                                    return WaitOutcome::Protocol(format!(
                                        "unexpected response id {id} (expected {request_id})"
                                    ));
                                }
                                return match result {
                                    Ok(value) => WaitOutcome::Response(value),
                                    Err(error) => WaitOutcome::RemoteError(error),
                                };
                            }
                            Ok(IncomingMessage::Notification { .. }) => continue,
                            Ok(IncomingMessage::Request { .. }) => {
                                return WaitOutcome::Protocol(
                                    "unexpected request from worker".to_owned(),
                                );
                            }
                            Err(error) => return WaitOutcome::Protocol(error.to_string()),
                        }
                    }
                }
            }
        }
    }
}

fn timeout_output(timeout_ms: u64) -> ReplOutput {
    ReplOutput {
        logs: String::new(),
        error: Some(ReplErrorInfo {
            name: "TimeoutError".to_owned(),
            message: format!("Execution timed out after {timeout_ms}ms; {KERNEL_RESET_NOTE}"),
            stack: None,
        }),
        kernel_reset: true,
        ..ReplOutput::default()
    }
}

/// Structured truncation flags sent by the worker (new wire shape). `None` in
/// `from_wire` means no flags were present and legacy marker inference applies.
#[derive(Debug, Clone, Copy, Default)]
struct OutputTruncationFlags {
    logs: Option<bool>,
    images: Option<bool>,
    response_meta: Option<bool>,
}

impl OutputTruncationFlags {
    fn from_wire(value: &Json) -> Option<Self> {
        let logs = value.get("logsTruncated").and_then(Json::as_bool);
        let images = value.get("imagesTruncated").and_then(Json::as_bool);
        let response_meta = value.get("responseMetaTruncated").and_then(Json::as_bool);
        if logs.is_none() && images.is_none() && response_meta.is_none() {
            None
        } else {
            Some(Self {
                logs,
                images,
                response_meta,
            })
        }
    }
}

fn normalize_image_mime_type(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > MAX_MIME_TYPE_BYTES {
        return None;
    }
    let lower = trimmed.to_ascii_lowercase();
    if !lower
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'/' | b'+' | b'-' | b'.'))
    {
        return None;
    }
    if !ALLOWED_IMAGE_MIME_TYPES.contains(&lower.as_str()) {
        return None;
    }
    Some(lower)
}

fn is_valid_base64_shape(value: &str) -> bool {
    if value.is_empty() || value.len() % 4 == 1 {
        return false;
    }
    let body = value.trim_end_matches('=');
    let padding = value.len() - body.len();
    if padding > 2 || body.is_empty() {
        return false;
    }
    if padding > 0 && !value.len().is_multiple_of(4) {
        return false;
    }
    body.bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'+' | b'/'))
}

fn truncate_content_to_bytes(mut text: String, max_bytes: usize) -> (String, bool) {
    if text.len() <= max_bytes {
        return (text, false);
    }
    let mut end = max_bytes.min(text.len());
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    text.truncate(end);
    (text, true)
}

/// Defensive Rust-side enforcement of output limits (the worker already applies
/// the same limits; this protects against protocol/config mismatches).
fn clamp_output(output: ReplOutput, config: &NodeReplConfig) -> ReplOutput {
    clamp_output_with_flags(output, config, OutputTruncationFlags::default())
}

fn clamp_output_with_flags(
    mut output: ReplOutput,
    config: &NodeReplConfig,
    flags: OutputTruncationFlags,
) -> ReplOutput {
    let legacy = flags.logs.is_none() && flags.images.is_none() && flags.response_meta.is_none();
    let mut legacy_logs_truncated = false;
    let mut legacy_images_truncated = false;
    let mut legacy_meta_truncated = false;
    let mut logs = std::mem::take(&mut output.logs);
    if legacy {
        // Old workers appended marker notes inside `logs` without structured
        // flags. Peel trailing notes before applying the byte budget so notes
        // never trigger a bogus `[logs truncated]`.
        loop {
            if logs.ends_with(LOGS_TRUNCATION_MARKER) {
                logs.truncate(logs.len() - LOGS_TRUNCATION_MARKER.len());
                legacy_logs_truncated = true;
            } else if logs.ends_with(IMAGES_TRUNCATION_NOTE) {
                logs.truncate(logs.len() - IMAGES_TRUNCATION_NOTE.len());
                legacy_images_truncated = true;
            } else if logs.ends_with(RESPONSE_META_TRUNCATION_NOTE) {
                logs.truncate(logs.len() - RESPONSE_META_TRUNCATION_NOTE.len());
                legacy_meta_truncated = true;
            } else {
                break;
            }
        }
    }
    let (mut content, content_cut) = truncate_content_to_bytes(logs, config.logs_max_bytes);
    let logs_truncated = flags.logs.unwrap_or(legacy_logs_truncated) || content_cut;

    let mut images_truncated = flags.images.unwrap_or(legacy_images_truncated);
    let mut total_image_bytes = 0usize;
    let mut kept = Vec::new();
    for image in output.images.drain(..) {
        let Some(mime_type) = normalize_image_mime_type(&image.mime_type) else {
            images_truncated = true;
            continue;
        };
        if !is_valid_base64_shape(&image.base64) {
            images_truncated = true;
            continue;
        }
        let size = image.base64.len().saturating_add(mime_type.len());
        if kept.len() >= config.max_images
            || total_image_bytes.saturating_add(size) > config.images_max_bytes
        {
            images_truncated = true;
            continue;
        }
        total_image_bytes += size;
        kept.push(ReplImage {
            base64: image.base64,
            mime_type,
        });
    }
    output.images = kept;

    let mut meta_truncated = flags.response_meta.unwrap_or(legacy_meta_truncated);
    if meta_truncated {
        output.response_meta = None;
    } else if let Some(meta) = output.response_meta.take() {
        match serde_json::to_string(&meta) {
            Ok(serialized) if serialized.len() <= config.response_meta_max_bytes => {
                output.response_meta = Some(meta);
            }
            _ => {
                meta_truncated = true;
            }
        }
    }

    if let Some(error) = output.error.as_mut() {
        error.name = truncate_with_marker(
            std::mem::take(&mut error.name),
            MAX_ERROR_NAME_BYTES,
            ERROR_FIELD_TRUNCATION_MARKER,
        );
        error.message = truncate_with_marker(
            std::mem::take(&mut error.message),
            MAX_ERROR_MESSAGE_BYTES,
            ERROR_FIELD_TRUNCATION_MARKER,
        );
        if let Some(stack) = error.stack.take() {
            error.stack = Some(truncate_with_marker(
                stack,
                MAX_ERROR_STACK_BYTES,
                ERROR_FIELD_TRUNCATION_MARKER,
            ));
        }
    }
    if let Some(result) = output.result.take() {
        output.result = Some(truncate_with_marker(
            result,
            config.result_max_bytes,
            OUTPUT_TRUNCATION_MARKER,
        ));
    }

    if logs_truncated {
        content.push_str(LOGS_TRUNCATION_MARKER);
    }
    if images_truncated {
        content.push_str(IMAGES_TRUNCATION_NOTE);
    }
    if meta_truncated {
        content.push_str(RESPONSE_META_TRUNCATION_NOTE);
    }
    output.logs = content;
    output
}

fn truncate_with_marker(text: String, max_bytes: usize, marker: &str) -> String {
    if text.len() <= max_bytes {
        return text;
    }
    if text.ends_with(marker) {
        let content_len = text.len().saturating_sub(marker.len());
        if content_len <= max_bytes {
            return text;
        }
    }
    let mut end = max_bytes.min(text.len());
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    let mut truncated = text;
    truncated.truncate(end);
    truncated.push_str(marker);
    truncated
}

fn truncate_for_message(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_owned();
    }
    let mut end = max_bytes;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}...", &text[..end])
}

#[cfg(test)]
mod test_support {
    use std::sync::{Arc, Mutex};

    use tokio::sync::Semaphore;

    pub(super) struct SpawnGateHandle {
        pub(super) entered: Arc<Semaphore>,
        pub(super) release: Arc<Semaphore>,
    }

    struct TestSpawnGate {
        session_id: String,
        entered: Arc<Semaphore>,
        release: Arc<Semaphore>,
    }

    static TEST_SPAWN_GATE: Mutex<Option<TestSpawnGate>> = Mutex::new(None);

    pub(super) fn install_spawn_gate(session_id: &str) -> SpawnGateHandle {
        let entered = Arc::new(Semaphore::new(0));
        let release = Arc::new(Semaphore::new(0));
        let mut guard = TEST_SPAWN_GATE
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *guard = Some(TestSpawnGate {
            session_id: session_id.to_owned(),
            entered: Arc::clone(&entered),
            release: Arc::clone(&release),
        });
        SpawnGateHandle { entered, release }
    }

    pub(super) fn clear_spawn_gate() {
        let mut guard = TEST_SPAWN_GATE
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *guard = None;
    }

    pub(super) async fn wait_for_test_spawn_gate(session_id: &str) {
        let gate = {
            let mut guard = TEST_SPAWN_GATE
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            match guard.as_ref() {
                Some(gate) if gate.session_id == session_id => guard.take(),
                _ => None,
            }
        };
        if let Some(gate) = gate {
            gate.entered.add_permits(1);
            let _permit = gate.release.acquire().await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_defaults_match_policy() {
        let config = NodeReplConfig::default();
        assert_eq!(config.eval_timeout_grace_ms, 1500);
        assert_eq!(config.kill_wait_ms, 120);
        assert_eq!(config.idle_timeout, Some(Duration::from_secs(30 * 60)));
        assert_eq!(config.logs_max_bytes, 64 * 1024);
        assert_eq!(config.result_max_bytes, 64 * 1024);
        assert_eq!(config.images_max_bytes, 4 * 1024 * 1024);
        assert_eq!(config.max_images, 8);
        assert_eq!(config.response_meta_max_bytes, 64 * 1024);
        assert_eq!(config.max_workers, 32);
        assert_eq!(config.worker_max_old_space_mb, 512);
        assert_eq!(MAX_WIRE_LINE_BYTES, 8 * 1024 * 1024);
        assert_eq!(MAX_TIMEOUT_MS, 120_000);
        assert_eq!(MAX_EVAL_TIMEOUT_GRACE_MS, 60_000);
        assert_eq!(MAX_ERROR_MESSAGE_BYTES, 16 * 1024);
        assert_eq!(MAX_ERROR_STACK_BYTES, 16 * 1024);
        assert_eq!(MAX_MIME_TYPE_BYTES, 128);
    }

    #[test]
    fn truncation_is_utf8_boundary_safe_and_idempotent() {
        let ascii = "x".repeat(100);
        let truncated = truncate_with_marker(ascii, 10, OUTPUT_TRUNCATION_MARKER);
        assert_eq!(truncated, format!("xxxxxxxxxx{OUTPUT_TRUNCATION_MARKER}"));
        // Already-truncated worker output is kept as-is by the Rust clamp.
        let again = truncate_with_marker(truncated.clone(), 10, OUTPUT_TRUNCATION_MARKER);
        assert_eq!(again, truncated);

        let unicode = "你好世界你好世界".to_owned();
        let truncated_unicode = truncate_with_marker(unicode, 7, OUTPUT_TRUNCATION_MARKER);
        let content = truncated_unicode
            .strip_suffix(OUTPUT_TRUNCATION_MARKER)
            .expect("marker");
        assert!(content.len() <= 7);
        assert!(content.is_char_boundary(content.len()));
        assert!(content.starts_with('你'));
    }

    #[test]
    fn clamp_output_truncates_and_limits_images() {
        let config = NodeReplConfig {
            logs_max_bytes: 8,
            result_max_bytes: 8,
            images_max_bytes: 26,
            max_images: 2,
            ..NodeReplConfig::default()
        };
        let output = ReplOutput {
            result: Some("result-too-long".to_owned()),
            logs: "logs-too-long".to_owned(),
            images: vec![
                ReplImage {
                    base64: "AAAA".to_owned(),
                    mime_type: "image/png".to_owned(),
                },
                ReplImage {
                    base64: "BBBB".to_owned(),
                    mime_type: "image/png".to_owned(),
                },
                ReplImage {
                    base64: "CCCC".to_owned(),
                    mime_type: "image/png".to_owned(),
                },
            ],
            ..ReplOutput::default()
        };
        let clamped = clamp_output(output, &config);
        assert!(clamped.logs.ends_with(IMAGES_TRUNCATION_NOTE));
        assert!(clamped.logs.starts_with("logs-too"));
        assert!(clamped.logs.contains(LOGS_TRUNCATION_MARKER));
        assert_eq!(
            clamped.result.as_deref(),
            Some(format!("result-t{OUTPUT_TRUNCATION_MARKER}").as_str())
        );
        assert_eq!(clamped.images.len(), 2);
        assert_eq!(clamped.images[0].mime_type, "image/png");
    }

    #[test]
    fn clamp_output_bounds_error_fields_and_rejects_invalid_images() {
        let config = NodeReplConfig {
            logs_max_bytes: 4096,
            result_max_bytes: 64,
            images_max_bytes: 20,
            max_images: 4,
            ..NodeReplConfig::default()
        };
        let output = ReplOutput {
            error: Some(ReplErrorInfo {
                name: "N".repeat(MAX_ERROR_NAME_BYTES + 100),
                message: "m".repeat(MAX_ERROR_MESSAGE_BYTES + 5000),
                stack: Some("s".repeat(MAX_ERROR_STACK_BYTES + 5000)),
            }),
            result: Some("r".repeat(500)),
            logs: "ok".to_owned(),
            images: vec![
                ReplImage {
                    base64: "AAAA".to_owned(),
                    mime_type: "text/html".to_owned(),
                },
                ReplImage {
                    base64: "AAAA".to_owned(),
                    mime_type: format!("image/png{}", "x".repeat(300)),
                },
                ReplImage {
                    base64: "not base64!!!".to_owned(),
                    mime_type: "image/png".to_owned(),
                },
                ReplImage {
                    base64: "AAAA".to_owned(),
                    mime_type: "IMAGE/PNG".to_owned(),
                },
                ReplImage {
                    base64: "BBBB".to_owned(),
                    mime_type: "image/jpeg".to_owned(),
                },
            ],
            ..ReplOutput::default()
        };
        let clamped = clamp_output(output, &config);
        let error = clamped.error.expect("error kept");
        assert!(error.name.len() <= MAX_ERROR_NAME_BYTES + ERROR_FIELD_TRUNCATION_MARKER.len());
        assert!(error.name.ends_with(ERROR_FIELD_TRUNCATION_MARKER));
        assert!(
            error.message.len() <= MAX_ERROR_MESSAGE_BYTES + ERROR_FIELD_TRUNCATION_MARKER.len()
        );
        assert!(error.message.ends_with(ERROR_FIELD_TRUNCATION_MARKER));
        let stack = error.stack.expect("stack kept");
        assert!(stack.len() <= MAX_ERROR_STACK_BYTES + ERROR_FIELD_TRUNCATION_MARKER.len());
        assert!(stack.ends_with(ERROR_FIELD_TRUNCATION_MARKER));
        assert!(clamped.result.unwrap().ends_with(OUTPUT_TRUNCATION_MARKER));
        // Invalid MIME/base64 images are rejected; the valid image is kept and
        // its mime bytes count toward images_max_bytes.
        assert_eq!(clamped.images.len(), 1);
        assert_eq!(clamped.images[0].mime_type, "image/png");
        assert_eq!(clamped.images[0].base64, "AAAA");
        assert_eq!(clamped.logs, format!("ok{IMAGES_TRUNCATION_NOTE}"));
    }

    #[test]
    fn clamp_output_respects_structured_flags_and_legacy_notes() {
        let config = NodeReplConfig {
            logs_max_bytes: 8,
            images_max_bytes: 100,
            max_images: 2,
            response_meta_max_bytes: 64,
            ..NodeReplConfig::default()
        };
        // logs exactly fill the budget (not truncated), images/meta truncated:
        // only those two notes appear, no false `[logs truncated]`.
        let output = ReplOutput {
            logs: "x".repeat(8),
            ..ReplOutput::default()
        };
        let flags = OutputTruncationFlags {
            logs: Some(false),
            images: Some(true),
            response_meta: Some(true),
        };
        let clamped = clamp_output_with_flags(output, &config, flags);
        assert_eq!(
            clamped.logs,
            format!(
                "{}{IMAGES_TRUNCATION_NOTE}{RESPONSE_META_TRUNCATION_NOTE}",
                "x".repeat(8)
            )
        );
        assert!(!clamped.logs.contains("[logs truncated]"));

        // All three truncated.
        let output = ReplOutput {
            logs: "y".repeat(20),
            ..ReplOutput::default()
        };
        let flags = OutputTruncationFlags {
            logs: Some(true),
            images: Some(true),
            response_meta: Some(true),
        };
        let clamped = clamp_output_with_flags(output, &config, flags);
        assert_eq!(
            clamped.logs,
            format!(
                "{}{LOGS_TRUNCATION_MARKER}{IMAGES_TRUNCATION_NOTE}{RESPONSE_META_TRUNCATION_NOTE}",
                "y".repeat(8)
            )
        );

        // Legacy worker (no structured flags): trailing notes are peeled and
        // re-appended without a bogus logs marker when content fits.
        let output = ReplOutput {
            logs: format!(
                "{}{IMAGES_TRUNCATION_NOTE}{RESPONSE_META_TRUNCATION_NOTE}",
                "z".repeat(8)
            ),
            ..ReplOutput::default()
        };
        let clamped = clamp_output(output, &config);
        assert_eq!(
            clamped.logs,
            format!(
                "{}{IMAGES_TRUNCATION_NOTE}{RESPONSE_META_TRUNCATION_NOTE}",
                "z".repeat(8)
            )
        );
        assert!(!clamped.logs.contains("[logs truncated]"));

        // Legacy truncated logs marker remains idempotent.
        let output = ReplOutput {
            logs: format!("{}{LOGS_TRUNCATION_MARKER}", "w".repeat(8)),
            ..ReplOutput::default()
        };
        let clamped = clamp_output(output, &config);
        assert_eq!(
            clamped.logs,
            format!("{}{LOGS_TRUNCATION_MARKER}", "w".repeat(8))
        );
    }

    #[test]
    fn timeout_bounds_and_watchdog_math() {
        assert!(matches!(
            validate_timeout_ms(0),
            Err(NodeReplError::InvalidInput(_))
        ));
        assert!(validate_timeout_ms(1).is_ok());
        assert!(validate_timeout_ms(MAX_TIMEOUT_MS).is_ok());
        assert!(matches!(
            validate_timeout_ms(MAX_TIMEOUT_MS + 1),
            Err(NodeReplError::InvalidInput(_))
        ));
        assert!(matches!(
            validate_timeout_ms(u64::MAX),
            Err(NodeReplError::InvalidInput(_))
        ));
        assert_eq!(effective_eval_grace_ms(u64::MAX), MAX_EVAL_TIMEOUT_GRACE_MS);
        assert!(matches!(
            compute_watchdog_ms(u64::MAX, 1),
            Err(NodeReplError::InvalidInput(_))
        ));
        assert_eq!(
            compute_watchdog_ms(MAX_TIMEOUT_MS, u64::MAX).expect("clamped grace"),
            MAX_TIMEOUT_MS + MAX_EVAL_TIMEOUT_GRACE_MS
        );
        assert_eq!(
            compute_watchdog_ms(1_000, DEFAULT_EVAL_TIMEOUT_GRACE_MS).expect("default"),
            2_500
        );
    }

    #[test]
    fn base64_and_mime_validation_shapes() {
        assert!(is_valid_base64_shape("AAAA"));
        assert!(is_valid_base64_shape("AA=="));
        assert!(is_valid_base64_shape("AAA="));
        assert!(is_valid_base64_shape("AA"));
        assert!(!is_valid_base64_shape(""));
        assert!(!is_valid_base64_shape("A"));
        assert!(!is_valid_base64_shape("AAAAA"));
        assert!(!is_valid_base64_shape("not base64!!!"));
        assert!(!is_valid_base64_shape("A=AA"));
        assert!(!is_valid_base64_shape("A==="));
        assert_eq!(
            normalize_image_mime_type(" IMAGE/PNG "),
            Some("image/png".to_owned())
        );
        assert_eq!(
            normalize_image_mime_type("image/jpeg"),
            Some("image/jpeg".to_owned())
        );
        assert!(normalize_image_mime_type("text/html").is_none());
        assert!(normalize_image_mime_type("image/svg+xml").is_none());
        assert!(normalize_image_mime_type("").is_none());
        assert!(normalize_image_mime_type(&format!("image/png{}", "x".repeat(200))).is_none());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn dispose_prevents_spawn_after_old_worker_death() {
        let Ok(node) = resolve_node_binary(None) else {
            return;
        };
        let base = std::env::temp_dir().join(format!(
            "witcode-repl-race-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|duration| duration.as_nanos())
                .unwrap_or(0)
        ));
        let runtime_dir = base.join("runtime");
        std::fs::create_dir_all(&base).expect("create test dir");
        let manager = NodeReplManager::new(NodeReplConfig {
            node_binary: Some(node),
            runtime_dir: Some(runtime_dir.clone()),
            idle_timeout: None,
            ..NodeReplConfig::default()
        });
        let dir = base.clone();
        let first = manager
            .execute(
                "race",
                ReplRequest::new("1 + 1", 5_000, &dir),
                NodeReplCancel::new(),
            )
            .await
            .expect("initial execute");
        assert_eq!(first.result.as_deref(), Some("2"));
        let pid_before = manager.worker_pid("race").expect("initial pid");

        // Arrange an old worker that has exited while idle.
        let exited = manager
            .execute(
                "race",
                ReplRequest::new("setTimeout(() => process.exit(0), 10); 1", 5_000, &dir),
                NodeReplCancel::new(),
            )
            .await
            .expect("schedule exit");
        assert_eq!(exited.result.as_deref(), Some("1"));
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if manager.worker_pid("race").is_none() {
                break;
            }
            assert!(Instant::now() < deadline, "old worker did not exit");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_ne!(pid_before, 0);

        let entry = manager
            .inner
            .sessions
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get("race")
            .cloned()
            .expect("session entry");
        let gate = test_support::install_spawn_gate("race");
        let marker = base.join("side-effect.txt");
        let marker_for_code = marker.to_string_lossy().replace('\\', "/");
        let code = format!(
            "require('fs').writeFileSync({:?}, 'ran'); 7",
            marker_for_code
        );
        let manager_exec = Arc::clone(&manager);
        let dir_exec = dir.clone();
        let exec_task = tokio::spawn(async move {
            manager_exec
                .execute(
                    "race",
                    ReplRequest::new(code, 5_000, dir_exec),
                    NodeReplCancel::new(),
                )
                .await
        });
        let _entered = gate
            .entered
            .clone()
            .acquire_owned()
            .await
            .expect("spawn gate entered");
        let manager_dispose = Arc::clone(&manager);
        let dispose_task = tokio::spawn(async move {
            manager_dispose.dispose_session("race").await;
        });
        let close_deadline = Instant::now() + Duration::from_secs(5);
        while !entry.closed.load(Ordering::SeqCst) {
            assert!(Instant::now() < close_deadline, "dispose did not start");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        gate.release.add_permits(1);
        let exec_result = tokio::time::timeout(Duration::from_secs(10), exec_task)
            .await
            .expect("execute task timed out")
            .expect("execute task panicked");
        tokio::time::timeout(Duration::from_secs(10), dispose_task)
            .await
            .expect("dispose task timed out")
            .expect("dispose task panicked");
        test_support::clear_spawn_gate();
        match exec_result {
            Err(NodeReplError::Internal(message)) => {
                assert!(message.contains("disposed"), "message: {message}");
            }
            other => panic!("expected Internal(disposed), got {other:?}"),
        }
        assert!(!marker.exists(), "disposed session executed side effect");
        assert_eq!(manager.session_count(), 0);
        assert_eq!(manager.active_worker_count(), 0);
        assert!(manager.worker_pid("race").is_none());
        if let Ok(entries) = std::fs::read_dir(&runtime_dir) {
            for entry in entries.flatten() {
                assert_ne!(
                    entry.path().extension().and_then(|ext| ext.to_str()),
                    Some("mjs"),
                    "leftover worker script: {entry:?}"
                );
            }
        }
        drop(manager);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn repl_output_serializes_to_upstream_shape() {
        let output = ReplOutput {
            result: Some("3".to_owned()),
            logs: "hi\n".to_owned(),
            kernel_reset: true,
            ..ReplOutput::default()
        };
        let value = serde_json::to_value(&output).expect("serialize");
        assert_eq!(value, json!({ "result": "3", "logs": "hi\n" }));
        assert!(value.get("kernelReset").is_none());
    }
}
