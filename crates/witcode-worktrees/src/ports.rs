//! Injectable runtime and agent ports (`packages/services/src/managed-worktree-tasks/ports.ts`).
//!
//! The git backend lives in [`crate::git_backend`] and the task repository in
//! [`crate::project_repo`]. Default implementations here are deliberately
//! fail-closed: the bundled agent port reports no worktree-cwd support and
//! rejects session commands instead of pretending success. A Host that has the
//! agent / CLI runtime wired must inject real adapters through
//! [`ManagedWorktreeOptions`](crate::service::ManagedWorktreeOptions).

use std::path::{Path, PathBuf};
use std::sync::Arc;

use witcode_rpc::{BoxFuture, Error};
use witcode_v4::command::{CommandAck, CommandQueryResultValue};

use crate::layout::system_time_millis;
use crate::types::{
    CommandQueryTarget, ManagedWorktreeCommand, ManagedWorktreeUsage, ManagedWorktreeWorkspace,
};

/// Result of asking the CLI to unload resident sessions under a directory.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SessionRelease {
    pub released: Vec<String>,
    pub busy: Vec<String>,
}

/// Agent session port (CLI command channel + worktree-cwd capability).
pub trait WorktreeAgentPort: Send + Sync {
    fn supports_worktree_cwd<'a>(
        &'a self,
        target: &'a ManagedWorktreeWorkspace,
    ) -> BoxFuture<'a, Result<bool, Error>>;

    /// Sends a Host-trusted V4 session command (may carry cwd / worktreeCreation / targetCwd).
    fn send_command<'a>(
        &'a self,
        command: &'a ManagedWorktreeCommand,
    ) -> BoxFuture<'a, Result<CommandAck, Error>>;

    /// Queries the CLI verdict for a command (`commands/query`); `Unknown` when not recorded.
    fn query_command_result<'a>(
        &'a self,
        target: &'a CommandQueryTarget,
    ) -> BoxFuture<'a, Result<CommandQueryResultValue, Error>>;
}

/// Fail-closed default agent port used when no Host agent adapter is injected.
///
/// `supportsWorktreeCwd` is `false` (so `startNewTask` / `forkToWorktree`
/// return `unsupported-agent`), `sendCommand` and `queryCommandResult` throw
/// instead of fabricating acknowledgements.
#[derive(Debug, Clone, Copy, Default)]
pub struct UnsupportedWorktreeAgentPort;

impl UnsupportedWorktreeAgentPort {
    pub fn new() -> Self {
        Self
    }
}

const AGENT_PORT_NOT_CONFIGURED: &str = "worktree.agent-port-not-configured";

impl WorktreeAgentPort for UnsupportedWorktreeAgentPort {
    fn supports_worktree_cwd<'a>(
        &'a self,
        _target: &'a ManagedWorktreeWorkspace,
    ) -> BoxFuture<'a, Result<bool, Error>> {
        Box::pin(async { Ok(false) })
    }

    fn send_command<'a>(
        &'a self,
        _command: &'a ManagedWorktreeCommand,
    ) -> BoxFuture<'a, Result<CommandAck, Error>> {
        Box::pin(async { Err(Error::new(AGENT_PORT_NOT_CONFIGURED)) })
    }

    fn query_command_result<'a>(
        &'a self,
        _target: &'a CommandQueryTarget,
    ) -> BoxFuture<'a, Result<CommandQueryResultValue, Error>> {
        Box::pin(async { Err(Error::new(AGENT_PORT_NOT_CONFIGURED)) })
    }
}

/// Runtime port: terminal probe, CLI session unload and directory measurement.
pub trait WorktreeRuntimePort: Send + Sync {
    fn has_terminals_under<'a>(&'a self, path: &'a str) -> BoxFuture<'a, Result<bool, Error>>;
    fn release_sessions_under<'a>(
        &'a self,
        directory: &'a str,
    ) -> BoxFuture<'a, Result<SessionRelease, Error>>;
    fn measure_directory<'a>(
        &'a self,
        path: &'a str,
    ) -> BoxFuture<'a, Result<ManagedWorktreeUsage, Error>>;
}

type TerminalProbe = Arc<dyn Fn(&str) -> bool + Send + Sync>;
type SessionReleaser = Arc<dyn Fn(&str) -> Result<SessionRelease, String> + Send + Sync>;

/// Native runtime adapter.
///
/// - `measureDirectory` walks the directory on the blocking pool and sums the
///   sizes of regular files (symlinks are not followed), tracking the maximum
///   file mtime; a missing root yields `{ bytes: 0, lastModifiedAt: null }`.
/// - `hasTerminalsUnder` / `releaseSessionsUnder` default to "no terminals" /
///   "nothing released" because the terminal registry and CLI processes live
///   outside this crate; inject probes with [`Self::with_terminal_probe`] and
///   [`Self::with_session_releaser`] (or a custom [`WorktreeRuntimePort`]) when
///   hosting real terminals / CLI sessions.
#[derive(Clone, Default)]
pub struct NativeWorktreeRuntimePort {
    terminal_probe: Option<TerminalProbe>,
    session_releaser: Option<SessionReleaser>,
}

impl NativeWorktreeRuntimePort {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_terminal_probe(
        mut self,
        probe: impl Fn(&str) -> bool + Send + Sync + 'static,
    ) -> Self {
        self.terminal_probe = Some(Arc::new(probe));
        self
    }

    pub fn with_session_releaser(
        mut self,
        releaser: impl Fn(&str) -> Result<SessionRelease, String> + Send + Sync + 'static,
    ) -> Self {
        self.session_releaser = Some(Arc::new(releaser));
        self
    }
}

fn measure_directory_sync(root: &Path) -> ManagedWorktreeUsage {
    let mut bytes: u64 = 0;
    let mut last_modified_at: Option<i64> = None;
    let root_metadata = match std::fs::symlink_metadata(root) {
        Ok(metadata) => metadata,
        Err(_) => {
            return ManagedWorktreeUsage {
                bytes: 0,
                last_modified_at: None,
            };
        }
    };
    if root_metadata.file_type().is_symlink() || !root_metadata.is_dir() {
        return ManagedWorktreeUsage {
            bytes: 0,
            last_modified_at: None,
        };
    }
    let mut stack: Vec<PathBuf> = vec![root.to_path_buf()];
    while let Some(directory) = stack.pop() {
        let entries = match std::fs::read_dir(&directory) {
            Ok(entries) => entries,
            Err(_) => continue,
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let metadata = match std::fs::symlink_metadata(&path) {
                Ok(metadata) => metadata,
                Err(_) => continue,
            };
            let file_type = metadata.file_type();
            if file_type.is_symlink() {
                continue;
            }
            if file_type.is_dir() {
                stack.push(path);
                continue;
            }
            if !file_type.is_file() {
                continue;
            }
            bytes = bytes.saturating_add(metadata.len());
            if let Some(mtime) = system_time_millis(metadata.modified()) {
                if last_modified_at.is_none_or(|current| mtime > current) {
                    last_modified_at = Some(mtime);
                }
            }
        }
    }
    ManagedWorktreeUsage {
        bytes,
        last_modified_at,
    }
}

impl WorktreeRuntimePort for NativeWorktreeRuntimePort {
    fn has_terminals_under<'a>(&'a self, path: &'a str) -> BoxFuture<'a, Result<bool, Error>> {
        Box::pin(async move {
            let has = match &self.terminal_probe {
                Some(probe) => probe(path),
                None => false,
            };
            Ok(has)
        })
    }

    fn release_sessions_under<'a>(
        &'a self,
        directory: &'a str,
    ) -> BoxFuture<'a, Result<SessionRelease, Error>> {
        Box::pin(async move {
            match &self.session_releaser {
                Some(releaser) => releaser(directory).map_err(Error::new),
                None => Ok(SessionRelease::default()),
            }
        })
    }

    fn measure_directory<'a>(
        &'a self,
        path: &'a str,
    ) -> BoxFuture<'a, Result<ManagedWorktreeUsage, Error>> {
        Box::pin(async move {
            let owned = PathBuf::from(path);
            tokio::task::spawn_blocking(move || measure_directory_sync(&owned))
                .await
                .map_err(|error| Error::new(format!("Unable to measure worktree: {error}")))
        })
    }
}

/// Test-friendly runtime port that scripts terminal/session behavior.
#[derive(Default)]
pub struct ScriptedWorktreeRuntimePort {
    state: std::sync::Mutex<ScriptedRuntimeState>,
}

#[derive(Default)]
struct ScriptedRuntimeState {
    terminals: Vec<String>,
    release_error: Option<String>,
    busy: Vec<String>,
    released: Vec<String>,
    calls: Vec<String>,
}

impl ScriptedWorktreeRuntimePort {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_terminals(mut self, terminals: Vec<String>) -> Self {
        self.state
            .get_mut()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .terminals = terminals;
        self
    }

    pub fn with_released(mut self, released: Vec<String>) -> Self {
        self.state
            .get_mut()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .released = released;
        self
    }

    pub fn with_busy(mut self, busy: Vec<String>) -> Self {
        self.state
            .get_mut()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .busy = busy;
        self
    }

    pub fn with_release_error(mut self, error: impl Into<String>) -> Self {
        self.state
            .get_mut()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .release_error = Some(error.into());
        self
    }

    pub fn release_calls(&self) -> Vec<String> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .calls
            .clone()
    }
}

impl WorktreeRuntimePort for ScriptedWorktreeRuntimePort {
    fn has_terminals_under<'a>(&'a self, path: &'a str) -> BoxFuture<'a, Result<bool, Error>> {
        Box::pin(async move {
            let state = self
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let prefix_path = Path::new(path);
            let has = state.terminals.iter().any(|terminal| {
                let terminal_path = Path::new(terminal);
                terminal_path == prefix_path || terminal_path.starts_with(prefix_path)
            });
            Ok(has)
        })
    }

    fn release_sessions_under<'a>(
        &'a self,
        directory: &'a str,
    ) -> BoxFuture<'a, Result<SessionRelease, Error>> {
        Box::pin(async move {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            state.calls.push(directory.to_owned());
            if let Some(error) = &state.release_error {
                return Err(Error::new(error.clone()));
            }
            Ok(SessionRelease {
                released: state.released.clone(),
                busy: state.busy.clone(),
            })
        })
    }

    fn measure_directory<'a>(
        &'a self,
        path: &'a str,
    ) -> BoxFuture<'a, Result<ManagedWorktreeUsage, Error>> {
        Box::pin(async move {
            let owned = PathBuf::from(path);
            tokio::task::spawn_blocking(move || measure_directory_sync(&owned))
                .await
                .map_err(|error| Error::new(format!("Unable to measure worktree: {error}")))
        })
    }
}

/// Test-friendly agent port recording sent commands and returning scripted ACKs.
pub struct ScriptedWorktreeAgentPort {
    state: std::sync::Mutex<ScriptedAgentState>,
}

#[derive(Default)]
struct ScriptedAgentState {
    supports: bool,
    sent: Vec<ManagedWorktreeCommand>,
    query_results: Vec<Result<CommandQueryResultValue, String>>,
    send_error: Option<String>,
    /// When set, every sendCommand returns this ack status; otherwise a synthesized
    /// accepted ack is produced from the envelope payload's `sessionId`.
    scripted_send: Vec<Result<CommandAck, String>>,
}

impl ScriptedWorktreeAgentPort {
    pub fn new(supports: bool) -> Self {
        Self {
            state: std::sync::Mutex::new(ScriptedAgentState {
                supports,
                ..ScriptedAgentState::default()
            }),
        }
    }

    pub fn unsupported() -> Self {
        Self::new(false)
    }

    pub fn supported() -> Self {
        Self::new(true)
    }

    pub fn with_query_results(
        mut self,
        results: Vec<Result<CommandQueryResultValue, String>>,
    ) -> Self {
        self.state
            .get_mut()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .query_results = results;
        self
    }

    pub fn with_send_error(mut self, error: impl Into<String>) -> Self {
        self.state
            .get_mut()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .send_error = Some(error.into());
        self
    }

    pub fn with_send_results(mut self, results: Vec<Result<CommandAck, String>>) -> Self {
        self.state
            .get_mut()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .scripted_send = results;
        self
    }

    pub fn sent_commands(&self) -> Vec<ManagedWorktreeCommand> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .sent
            .clone()
    }

    pub fn send_count(&self) -> usize {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .sent
            .len()
    }
}

fn accepted_ack_for_command(command: &ManagedWorktreeCommand) -> CommandAck {
    let command_id = command
        .envelope
        .get("commandId")
        .and_then(|value| value.as_str())
        .unwrap_or_default()
        .to_owned();
    let payload = command.envelope.get("payload").cloned();
    let expected_session = payload
        .as_ref()
        .and_then(|payload| payload.get("targetCwd"))
        .and_then(|target| target.get("childSessionId"))
        .and_then(|value| value.as_str())
        .or_else(|| {
            payload
                .as_ref()
                .and_then(|payload| payload.get("sessionId"))
                .and_then(|value| value.as_str())
        })
        .unwrap_or_default()
        .to_owned();
    let result = match command
        .envelope
        .get("type")
        .and_then(|value| value.as_str())
    {
        Some("forkAssistant") => Some(witcode_v4::command::CommandResult::ForkAssistant {
            session_id: expected_session,
            input: None,
        }),
        Some("createSession") => Some(witcode_v4::command::CommandResult::CreateSession {
            session_id: expected_session,
            input: None,
        }),
        _ => None,
    };
    let mut ack = CommandAck::accepted(command_id, 0);
    ack.result = result;
    ack
}

impl WorktreeAgentPort for ScriptedWorktreeAgentPort {
    fn supports_worktree_cwd<'a>(
        &'a self,
        _target: &'a ManagedWorktreeWorkspace,
    ) -> BoxFuture<'a, Result<bool, Error>> {
        Box::pin(async move {
            let state = self
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            Ok(state.supports)
        })
    }

    fn send_command<'a>(
        &'a self,
        command: &'a ManagedWorktreeCommand,
    ) -> BoxFuture<'a, Result<CommandAck, Error>> {
        Box::pin(async move {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            state.sent.push(command.clone());
            if let Some(error) = &state.send_error {
                return Err(Error::new(error.clone()));
            }
            if !state.scripted_send.is_empty() {
                let next = state.scripted_send.remove(0);
                return next.map_err(Error::new);
            }
            Ok(accepted_ack_for_command(command))
        })
    }

    fn query_command_result<'a>(
        &'a self,
        _target: &'a CommandQueryTarget,
    ) -> BoxFuture<'a, Result<CommandQueryResultValue, Error>> {
        Box::pin(async move {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if state.query_results.is_empty() {
                return Ok(CommandQueryResultValue::Unknown);
            }
            let next = state.query_results.remove(0);
            next.map_err(Error::new)
        })
    }
}
