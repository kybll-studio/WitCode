//! stdio transport for local MCP servers.
//!
//! Lifecycle:
//! 1. Spawn child with a filtered environment (`env.rs`), piped stdio, `kill_on_drop(true)`.
//! 2. On Windows attach the child to a Job Object (`KILL_ON_JOB_CLOSE`); on Unix start it in
//!    its own process group.
//! 3. Background tasks pump stdout (auto-detected newline / Content-Length framing), stderr
//!    (bounded, sanitized tail), and wait for child exit.
//! 4. `close()` closes stdin, terminates the process tree, waits briefly for exit and aborts
//!    monitor tasks as a final fallback.

use crate::config::StdioServerConfig;
use crate::env::{
    build_stdio_env, current_host_env, InheritedEnvPolicy, NetworkEnvPolicy, StdioEnvOptions,
};
use crate::error::McpError;
use crate::framing::{encode_message, StdioDecoder, StdioFraming, DEFAULT_MAX_FRAME_BYTES};
use crate::naming::normalize_stdio_command;
use crate::process_tree::ProcessTreeGuard;
use crate::redaction::sanitize_mcp_stdio_stderr;
use crate::transport::{BoxFuture, Transport, TransportEvent, TransportKind};
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::{Child, ChildStdin, Command};
use tokio::sync::{mpsc, watch, Mutex as AsyncMutex};
use tokio::task::JoinHandle;
use tracing::debug;
use witcode_shared::PreinstalledEnvironment;

const STDERR_LOG_MAX_CHARS: usize = 4_000;
const CLOSE_EXIT_WAIT: Duration = Duration::from_millis(500);
const STDOUT_EOF_EXIT_WAIT: Duration = Duration::from_millis(200);
const EVENT_CHANNEL_CAPACITY: usize = 256;

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

#[derive(Debug, Clone)]
pub struct StdioTransportOptions {
    pub framing: StdioFraming,
    pub env_policy: InheritedEnvPolicy,
    pub extra_env_allowlist: Vec<String>,
    pub network_env: Option<NetworkEnvPolicy>,
    pub max_frame_bytes: usize,
    pub stderr_buffer_bytes: usize,
    /// Explicit preinstalled-tools overrides applied immediately before spawn.
    pub preinstalled_env: Arc<PreinstalledEnvironment>,
}

impl Default for StdioTransportOptions {
    fn default() -> Self {
        Self {
            framing: StdioFraming::Newline,
            env_policy: InheritedEnvPolicy::Allowlist,
            extra_env_allowlist: Vec::new(),
            network_env: None,
            max_frame_bytes: DEFAULT_MAX_FRAME_BYTES,
            stderr_buffer_bytes: STDERR_LOG_MAX_CHARS,
            preinstalled_env: Arc::new(PreinstalledEnvironment::default()),
        }
    }
}

#[derive(Debug, Clone)]
pub struct StdioTransportConfig {
    pub command: String,
    pub args: Vec<String>,
    pub cwd: Option<PathBuf>,
    pub env: BTreeMap<String, String>,
    /// Explicit preinstalled-tools overrides applied immediately before spawn.
    pub preinstalled_env: Arc<PreinstalledEnvironment>,
    pub framing: StdioFraming,
    pub max_frame_bytes: usize,
    pub stderr_buffer_bytes: usize,
}

impl StdioTransportConfig {
    /// Build a spawn config from the shared server config, applying the env policy.
    pub fn from_server_config(
        server: &StdioServerConfig,
        working_directory: Option<&Path>,
        options: &StdioTransportOptions,
    ) -> Self {
        let host_env = current_host_env();
        let env_options = StdioEnvOptions {
            inherited_env_policy: options.env_policy,
            extra_env_allowlist: options.extra_env_allowlist.clone(),
            network: options.network_env.clone(),
        };
        let env = build_stdio_env(&host_env, &server.env, &env_options);
        let cwd = server.cwd.as_ref().map(|cwd| {
            let path = PathBuf::from(cwd);
            if path.is_relative() {
                match working_directory {
                    Some(base) => base.join(path),
                    None => path,
                }
            } else {
                path
            }
        });
        let (command, args) = normalize_stdio_command(&server.command, &server.args, cfg!(windows));
        Self {
            command,
            args,
            cwd,
            env,
            preinstalled_env: Arc::clone(&options.preinstalled_env),
            framing: options.framing,
            max_frame_bytes: options.max_frame_bytes,
            stderr_buffer_bytes: options.stderr_buffer_bytes,
        }
    }
}

#[derive(Debug, Clone, Copy, Default)]
struct ExitState {
    exited: bool,
    code: Option<i32>,
}

struct BoundedTextBuffer {
    max_chars: usize,
    text: String,
    truncated: bool,
}

impl BoundedTextBuffer {
    fn new(max_chars: usize) -> Self {
        Self {
            max_chars: max_chars.max(1),
            text: String::new(),
            truncated: false,
        }
    }

    fn append(&mut self, text: &str) {
        if text.is_empty() {
            return;
        }
        self.text.push_str(text);
        let len = self.text.chars().count();
        if len > self.max_chars {
            let keep_from = len - self.max_chars;
            let cut_byte = self
                .text
                .char_indices()
                .nth(keep_from)
                .map(|(index, _)| index)
                .unwrap_or(0);
            self.text = self.text[cut_byte..].to_string();
            self.truncated = true;
        }
    }

    /// Mirrors upstream `createBoundedTextBuffer().read()`: when truncated, drop the first
    /// possibly-cut line so partial credentials cannot leak.
    fn read(&self) -> Option<String> {
        if self.text.is_empty() {
            return None;
        }
        if !self.truncated {
            return Some(self.text.clone());
        }
        let index = self.text.find(['\r', '\n'])?;
        let rest = &self.text[index + 1..];
        if rest.is_empty() {
            None
        } else {
            Some(rest.to_string())
        }
    }
}

pub struct StdioTransport {
    config: StdioTransportConfig,
    events_tx: mpsc::Sender<TransportEvent>,
    events_rx: Mutex<Option<mpsc::Receiver<TransportEvent>>>,
    started: AtomicBool,
    closed: AtomicBool,
    stdin: AsyncMutex<Option<ChildStdin>>,
    stderr: Arc<Mutex<BoundedTextBuffer>>,
    exit_tx: watch::Sender<ExitState>,
    exit_rx: watch::Receiver<ExitState>,
    pid: Mutex<Option<u32>>,
    tree: Mutex<Option<Arc<ProcessTreeGuard>>>,
    tasks: Mutex<Vec<JoinHandle<()>>>,
    monitor: Mutex<Option<JoinHandle<()>>>,
}

impl StdioTransport {
    pub fn from_server_config(
        server: &StdioServerConfig,
        working_directory: Option<&Path>,
        options: &StdioTransportOptions,
    ) -> Self {
        let config = StdioTransportConfig::from_server_config(server, working_directory, options);
        Self::from_config(config)
    }

    pub fn from_config(config: StdioTransportConfig) -> Self {
        let (events_tx, events_rx) = mpsc::channel(EVENT_CHANNEL_CAPACITY);
        let (exit_tx, exit_rx) = watch::channel(ExitState::default());
        let stderr_capacity = config.stderr_buffer_bytes;
        Self {
            config,
            events_tx,
            events_rx: Mutex::new(Some(events_rx)),
            started: AtomicBool::new(false),
            closed: AtomicBool::new(false),
            stdin: AsyncMutex::new(None),
            stderr: Arc::new(Mutex::new(BoundedTextBuffer::new(stderr_capacity))),
            exit_tx,
            exit_rx,
            pid: Mutex::new(None),
            tree: Mutex::new(None),
            tasks: Mutex::new(Vec::new()),
            monitor: Mutex::new(None),
        }
    }

    pub fn config(&self) -> &StdioTransportConfig {
        &self.config
    }

    pub fn exit_code(&self) -> Option<i32> {
        self.exit_rx.borrow().code
    }

    async fn start_inner(&self) -> Result<(), McpError> {
        if self.started.swap(true, Ordering::SeqCst) {
            return Ok(());
        }
        if self.closed.load(Ordering::SeqCst) {
            return Err(McpError::ConnectionClosed(
                "stdio transport is closed".to_string(),
            ));
        }

        let mut command = Command::new(&self.config.command);
        command
            .args(&self.config.args)
            .env_clear()
            .envs(&self.config.env)
            .envs(
                self.config
                    .preinstalled_env
                    .child_env_overrides_with_configured_path(
                        self.config.env.get("PATH").map(String::as_str),
                    )
                    .map_err(|error| McpError::Transport(error.to_string()))?,
            )
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        if let Some(cwd) = &self.config.cwd {
            command.current_dir(cwd);
        }
        #[cfg(windows)]
        {
            command.creation_flags(CREATE_NO_WINDOW);
        }
        #[cfg(unix)]
        {
            command.process_group(0);
        }

        let mut child: Child = command.spawn().map_err(|error| {
            self.started.store(false, Ordering::SeqCst);
            McpError::Transport(format!(
                "failed to start MCP stdio server `{}`: {error}",
                self.config.command
            ))
        })?;

        let stdout = child.stdout.take();
        let stderr = child.stderr.take();
        let stdin = child.stdin.take();
        let pid = child.id();
        *self
            .pid
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = pid;
        if let Some(pid) = pid {
            *self
                .tree
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()) =
                Some(Arc::new(ProcessTreeGuard::attach(pid)));
        }
        *self.stdin.lock().await = stdin;

        if let Some(stdout) = stdout {
            let events_tx = self.events_tx.clone();
            let max_frame_bytes = self.config.max_frame_bytes;
            let mut exit_rx = self.exit_rx.clone();
            let handle = tokio::spawn(async move {
                let mut decoder = StdioDecoder::new(max_frame_bytes);
                let mut buffer = [0u8; 8192];
                let mut stdout = stdout;
                loop {
                    match stdout.read(&mut buffer).await {
                        Ok(0) => break,
                        Ok(read) => {
                            decoder.push(&buffer[..read]);
                            loop {
                                match decoder.next_frame() {
                                    Ok(Some(frame)) => {
                                        match serde_json::from_slice::<Value>(&frame) {
                                            Ok(value) => {
                                                if events_tx
                                                    .send(TransportEvent::Message(value))
                                                    .await
                                                    .is_err()
                                                {
                                                    return;
                                                }
                                            }
                                            Err(error) => {
                                                let _ = events_tx
                                                .send(TransportEvent::Closed {
                                                    reason: format!(
                                                        "invalid JSON frame from MCP stdio server: {error}"
                                                    ),
                                                    exit_code: None,
                                                })
                                                .await;
                                                return;
                                            }
                                        }
                                    }
                                    Ok(None) => break,
                                    Err(error) => {
                                        let _ = events_tx
                                            .send(TransportEvent::Closed {
                                                reason: format!("MCP stdio framing error: {error}"),
                                                exit_code: None,
                                            })
                                            .await;
                                        return;
                                    }
                                }
                            }
                        }
                        Err(error) => {
                            let _ = events_tx
                                .send(TransportEvent::Closed {
                                    reason: format!("MCP stdio stdout read failed: {error}"),
                                    exit_code: None,
                                })
                                .await;
                            return;
                        }
                    }
                }

                // stdout closed: give the process-exit monitor a brief moment to record code.
                if !exit_rx.borrow().exited {
                    let _ = tokio::time::timeout(
                        STDOUT_EOF_EXIT_WAIT,
                        exit_rx.wait_for(|state| state.exited),
                    )
                    .await;
                }
                let exit_state = *exit_rx.borrow();
                let _ = events_tx
                    .send(TransportEvent::Closed {
                        reason: "MCP stdio server closed stdout".to_string(),
                        exit_code: exit_state.code,
                    })
                    .await;
            });
            self.push_task(handle);
        }

        if let Some(stderr) = stderr {
            let stderr_buffer = self.stderr.clone();
            let handle = tokio::spawn(async move {
                let mut stderr = stderr;
                let mut buffer = [0u8; 4096];
                loop {
                    match stderr.read(&mut buffer).await {
                        Ok(0) => break,
                        Ok(read) => {
                            let text = String::from_utf8_lossy(&buffer[..read]).into_owned();
                            {
                                let mut guard = stderr_buffer
                                    .lock()
                                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                                guard.append(&text);
                            }
                            let sanitized = sanitize_mcp_stdio_stderr(&text);
                            debug!(
                                target: "witcode_mcp::stdio",
                                stderr = %sanitized.chars().take(STDERR_LOG_MAX_CHARS).collect::<String>(),
                                "MCP stdio stderr"
                            );
                        }
                        Err(error) => {
                            debug!(target: "witcode_mcp::stdio", %error, "MCP stdio stderr read ended");
                            break;
                        }
                    }
                }
            });
            self.push_task(handle);
        }

        let exit_tx = self.exit_tx.clone();
        let events_tx = self.events_tx.clone();
        let monitor = tokio::spawn(async move {
            let status = child.wait().await;
            let code = status.as_ref().ok().and_then(|status| status.code());
            let _ = exit_tx.send(ExitState { exited: true, code });
            let reason = match code {
                Some(code) => format!("MCP stdio server exited with code {code}"),
                None => match status {
                    Ok(_) => "MCP stdio server terminated".to_string(),
                    Err(error) => format!("MCP stdio server wait failed: {error}"),
                },
            };
            let _ = events_tx
                .send(TransportEvent::Closed {
                    reason,
                    exit_code: code,
                })
                .await;
        });
        *self
            .monitor
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(monitor);
        Ok(())
    }

    fn push_task(&self, handle: JoinHandle<()>) {
        self.tasks
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push(handle);
    }

    async fn close_inner(&self) -> Result<(), McpError> {
        if self.closed.swap(true, Ordering::SeqCst) {
            return Ok(());
        }
        // 1. Close stdin (EOF signal).
        {
            let mut stdin_guard = self.stdin.lock().await;
            if let Some(mut stdin) = stdin_guard.take() {
                let _ = stdin.shutdown().await;
            }
        }

        // 2. Terminate the process tree.
        let tree = self
            .tree
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        if let Some(tree) = tree {
            tree.terminate_tree().await;
        }

        // 3. Wait for the child to exit, then abort fallback tasks (kill_on_drop).
        if !self.exit_rx.borrow().exited {
            let mut exit_rx = self.exit_rx.clone();
            let _ =
                tokio::time::timeout(CLOSE_EXIT_WAIT, exit_rx.wait_for(|state| state.exited)).await;
        }
        if !self.exit_rx.borrow().exited {
            if let Some(monitor) = self
                .monitor
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .take()
            {
                monitor.abort();
            }
        }
        let tasks: Vec<JoinHandle<()>> = {
            let mut guard = self
                .tasks
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            std::mem::take(&mut *guard)
        };
        for task in tasks {
            task.abort();
        }
        Ok(())
    }

    fn stderr_tail_inner(&self) -> Option<String> {
        let raw = self
            .stderr
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .read()?;
        let sanitized = sanitize_mcp_stdio_stderr(&raw);
        let trimmed = sanitized.trim();
        if trimmed.is_empty() {
            None
        } else {
            Some(trimmed.chars().take(STDERR_LOG_MAX_CHARS).collect())
        }
    }
}

impl Transport for StdioTransport {
    fn transport_type(&self) -> TransportKind {
        TransportKind::Stdio
    }

    fn start(&self) -> BoxFuture<'_, Result<(), McpError>> {
        Box::pin(self.start_inner())
    }

    fn send(&self, message: Value) -> BoxFuture<'_, Result<(), McpError>> {
        Box::pin(async move {
            if self.closed.load(Ordering::SeqCst) {
                return Err(McpError::ConnectionClosed(
                    "stdio transport is closed".to_string(),
                ));
            }
            let encoded = encode_message(&message, self.config.framing)
                .map_err(|error| McpError::Protocol(format!("encode stdio frame: {error}")))?;
            let mut guard = self.stdin.lock().await;
            let Some(stdin) = guard.as_mut() else {
                return Err(McpError::ConnectionClosed(
                    "stdio stdin is closed".to_string(),
                ));
            };
            if let Err(error) = stdin.write_all(&encoded).await {
                return Err(if error.kind() == std::io::ErrorKind::BrokenPipe {
                    McpError::ConnectionClosed("stdio server closed stdin".to_string())
                } else {
                    McpError::Io(format!("write to stdio server: {error}"))
                });
            }
            if let Err(error) = stdin.flush().await {
                return Err(McpError::Io(format!("flush stdio server stdin: {error}")));
            }
            Ok(())
        })
    }

    fn close(&self) -> BoxFuture<'_, Result<(), McpError>> {
        Box::pin(self.close_inner())
    }

    fn take_events(&self) -> Option<mpsc::Receiver<TransportEvent>> {
        self.events_rx
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take()
    }

    fn pid(&self) -> Option<u32> {
        *self
            .pid
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn stderr_tail(&self) -> Option<String> {
        self.stderr_tail_inner()
    }

    fn is_closed(&self) -> bool {
        self.closed.load(Ordering::SeqCst)
    }
}

impl Drop for StdioTransport {
    fn drop(&mut self) {
        self.closed.store(true, Ordering::SeqCst);
        if let Ok(guard) = self.tree.lock() {
            if let Some(tree) = guard.as_ref() {
                tree.terminate_immediate();
            }
        }
        if let Ok(mut monitor) = self.monitor.lock() {
            if let Some(handle) = monitor.take() {
                handle.abort();
            }
        }
        if let Ok(mut tasks) = self.tasks.lock() {
            for task in tasks.drain(..) {
                task.abort();
            }
        }
        debug!(target: "witcode_mcp::stdio", command = %self.config.command, "stdio transport dropped");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stdio_config_carries_explicit_preinstalled_environment() {
        let environment = Arc::new(PreinstalledEnvironment::new(
            Some(PathBuf::from("candidate-bin")),
            true,
        ));
        let options = StdioTransportOptions {
            preinstalled_env: Arc::clone(&environment),
            ..StdioTransportOptions::default()
        };
        let config = StdioTransportConfig::from_server_config(
            &StdioServerConfig {
                command: "node".to_owned(),
                args: Vec::new(),
                cwd: None,
                env: BTreeMap::new(),
                common: crate::config::CommonServerConfig::default(),
            },
            None,
            &options,
        );
        assert!(Arc::ptr_eq(&config.preinstalled_env, &environment));
        let overrides = config
            .preinstalled_env
            .child_env_overrides_with_configured_path(Some("original"))
            .expect("overrides");
        assert!(overrides
            .iter()
            .any(|(key, value)| key == "WITCODE_PREINSTALLED_TOOLS_AVAILABLE" && value == "1"));
        let path = overrides
            .iter()
            .find(|(key, _)| key == "PATH")
            .map(|(_, value)| value)
            .expect("PATH override");
        let entries: Vec<_> = std::env::split_paths(path).collect();
        assert_eq!(
            entries.first().map(|entry| entry.as_path()),
            Some(Path::new("candidate-bin"))
        );
        assert!(
            entries.iter().any(|entry| entry == Path::new("original")),
            "configured PATH must be preserved after the preinstalled bin directory"
        );

        let overrides = config
            .preinstalled_env
            .child_env_overrides_with_configured_path(None)
            .expect("overrides");
        assert!(
            overrides.iter().all(|(key, _)| key != "PATH"),
            "MCP must not inherit the host PATH through the preinstalled override"
        );
    }
}
