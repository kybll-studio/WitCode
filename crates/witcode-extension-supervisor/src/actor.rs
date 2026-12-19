//! Supervisor actor: owns the Node child process and all lifecycle state.

use std::collections::HashMap;
use std::process::Stdio;
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde::Deserialize;
use serde_json::{json, Value as Json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command as TokioCommand;
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;

use crate::bootstrap::BootstrapFile;
use crate::capability::CapabilityHost;
use crate::env::{build_extension_host_env_with_preinstalled, resolve_node_binary};
use crate::errors::{ExtensionError, SupervisorError, WireError};
use crate::grants::{authorize_capability, CapabilityKind};
use crate::logs::ExtensionLogLevel;
use crate::manifest::Declarations;
use crate::protocol::{
    decode_line, encode_error, encode_notification, encode_request, encode_result, methods,
    parse_capability_request_input, CapabilitySubscriptionMessage, IncomingMessage,
};
use crate::state::{validate_view_notification, ExtensionHostState, Shared};
use crate::supervisor::{Command, SupervisorConfig};

pub(crate) enum ActorEvent {
    StdoutLine {
        generation: u64,
        line: String,
    },
    StderrLine {
        generation: u64,
        line: String,
    },
    ChildIoError {
        generation: u64,
        stream: &'static str,
        message: String,
    },
    ChildExited {
        generation: u64,
        code: Option<i32>,
    },
    ProbeTick {
        generation: u64,
    },
    RequestTimeout {
        id: u64,
    },
    RestartDue {
        token: u64,
    },
    ForceKill {
        generation: u64,
    },
    HostCallFinished {
        generation: u64,
        request_id: u64,
        result: Result<Json, ExtensionError>,
    },
    HostSubscribeFinished {
        generation: u64,
        request_id: u64,
        subscription_id: String,
        result: Result<(), ExtensionError>,
    },
    HostUnsubscribeFinished {
        subscription_id: String,
        result: Result<(), ExtensionError>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ExitIntent {
    Crash,
    Planned,
    Dispose,
    Unresponsive,
    Shutdown,
    InitializationFailed,
}

#[derive(Debug, Default)]
struct ProbeState {
    seq: u64,
    awaiting: bool,
    misses: u32,
}

struct ActiveChild {
    generation: u64,
    pid: Option<u32>,
    out_tx: mpsc::UnboundedSender<String>,
    kill_tx: Option<oneshot::Sender<()>>,
    probe_task: Option<JoinHandle<()>>,
    _bootstrap: BootstrapFile,
    initialized: bool,
    intent: ExitIntent,
    probe: ProbeState,
    force_kill_scheduled: bool,
}

enum PendingCall {
    HostRequest {
        generation: u64,
        method: String,
        timeout_ms: u64,
        reply: oneshot::Sender<Result<Json, SupervisorError>>,
    },
    Init {
        generation: u64,
    },
    Probe {
        generation: u64,
        seq: u64,
    },
}

impl PendingCall {
    fn generation(&self) -> u64 {
        match self {
            Self::HostRequest { generation, .. }
            | Self::Init { generation }
            | Self::Probe { generation, .. } => *generation,
        }
    }
}

struct ActiveSubscription {
    generation: u64,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct LogNotificationParams {
    level: ExtensionLogLevel,
    message: String,
    #[serde(default)]
    plugin_id: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RequestRestartParams {
    reason: String,
}

pub(crate) struct SupervisorActor {
    config: SupervisorConfig,
    capability_host: Arc<dyn CapabilityHost>,
    shared: Arc<Shared>,
    event_tx: mpsc::UnboundedSender<ActorEvent>,
    declarations: Declarations,
    declarations_configured: bool,
    child: Option<ActiveChild>,
    pending: HashMap<u64, PendingCall>,
    active_subscriptions: HashMap<String, ActiveSubscription>,
    next_request_id: u64,
    next_subscription_id: u64,
    generation: u64,
    crash_times: Vec<Instant>,
    restart_token: u64,
    ready_waiters: Vec<oneshot::Sender<Result<(), SupervisorError>>>,
    dispose_waiters: Vec<oneshot::Sender<Result<(), SupervisorError>>>,
    disposed: bool,
    shutdown_after_exit: bool,
}

impl SupervisorActor {
    pub(crate) fn new(
        config: SupervisorConfig,
        capability_host: Arc<dyn CapabilityHost>,
        shared: Arc<Shared>,
        event_tx: mpsc::UnboundedSender<ActorEvent>,
    ) -> Self {
        Self {
            config,
            capability_host,
            shared,
            event_tx,
            declarations: Declarations::default(),
            declarations_configured: false,
            child: None,
            pending: HashMap::new(),
            active_subscriptions: HashMap::new(),
            next_request_id: 1,
            next_subscription_id: 1,
            generation: 0,
            crash_times: Vec::new(),
            restart_token: 0,
            ready_waiters: Vec::new(),
            dispose_waiters: Vec::new(),
            disposed: false,
            shutdown_after_exit: false,
        }
    }

    pub(crate) async fn run(
        mut self,
        mut command_rx: mpsc::UnboundedReceiver<Command>,
        mut event_rx: mpsc::UnboundedReceiver<ActorEvent>,
    ) {
        loop {
            tokio::select! {
                biased;
                command = command_rx.recv() => {
                    match command {
                        Some(command) => {
                            if self.handle_command(command) {
                                break;
                            }
                        }
                        None => break,
                    }
                }
                event = event_rx.recv() => {
                    match event {
                        Some(event) => {
                            if self.handle_event(event) {
                                break;
                            }
                        }
                        None => break,
                    }
                }
            }
        }
        self.cleanup_on_exit();
    }

    fn log(&self, level: ExtensionLogLevel, plugin_id: Option<&str>, message: impl Into<String>) {
        self.shared
            .push_log(level, self.generation, plugin_id, &message.into());
    }

    fn set_status(&self, state: ExtensionHostState, gen: u64, reason: Option<String>) {
        self.shared
            .set_status(crate::state::ExtensionHostStatus { state, gen, reason });
    }

    fn is_usable_child(&self) -> bool {
        self.child
            .as_ref()
            .is_some_and(|child| child.initialized && child.intent == ExitIntent::Crash)
    }

    fn cleanup_on_exit(&mut self) {
        if let Some(mut child) = self.child.take() {
            if let Some(kill) = child.kill_tx.take() {
                let _ = kill.send(());
            }
            if let Some(task) = child.probe_task.take() {
                task.abort();
            }
        }
        let subscriptions: Vec<String> = self
            .active_subscriptions
            .drain()
            .map(|(id, _)| id)
            .collect();
        for id in subscriptions {
            self.spawn_host_unsubscribe(id);
        }
        let pending = std::mem::take(&mut self.pending);
        for (_, call) in pending {
            if let PendingCall::HostRequest { reply, .. } = call {
                let _ = reply.send(Err(SupervisorError::Unavailable(
                    "supervisor stopped".into(),
                )));
            }
        }
        let stopped = "supervisor stopped";
        for waiter in self.ready_waiters.drain(..) {
            let _ = waiter.send(Err(SupervisorError::Unavailable(stopped.into())));
        }
        for waiter in self.dispose_waiters.drain(..) {
            let _ = waiter.send(Ok(()));
        }
    }

    // -----------------------------------------------------------------------
    // Commands
    // -----------------------------------------------------------------------

    fn handle_command(&mut self, command: Command) -> bool {
        match command {
            Command::Start { reply } => {
                if self.disposed {
                    let _ = reply.send(Err(SupervisorError::Unavailable(
                        "supervisor is disposed".into(),
                    )));
                    return false;
                }
                match self.child.as_ref() {
                    Some(child) if child.initialized && child.intent == ExitIntent::Crash => {
                        let _ = reply.send(Ok(()));
                    }
                    Some(child)
                        if matches!(
                            child.intent,
                            ExitIntent::Dispose
                                | ExitIntent::Shutdown
                                | ExitIntent::InitializationFailed
                        ) =>
                    {
                        let _ = reply.send(Err(SupervisorError::Unavailable(
                            "extension host is stopping".into(),
                        )));
                    }
                    Some(_) => self.ready_waiters.push(reply),
                    None => {
                        self.ready_waiters.push(reply);
                        self.restart_token += 1;
                        self.spawn_child();
                    }
                }
                false
            }
            Command::SetDeclarations {
                declarations,
                reply,
            } => {
                if self.disposed {
                    let _ = reply.send(Err(SupervisorError::Unavailable(
                        "supervisor is disposed".into(),
                    )));
                    return false;
                }
                if let Err(message) = declarations.validate() {
                    let _ = reply.send(Err(SupervisorError::invalid_input(message)));
                    return false;
                }
                self.declarations = declarations;
                self.declarations_configured = true;
                if !self.is_usable_child() {
                    let _ = reply.send(Ok(()));
                    return false;
                }
                let params = self.declarations.to_wire_json();
                let timeout = self.config.request_timeout;
                let (result_tx, result_rx) = oneshot::channel();
                self.start_request(methods::SET_DECLARATIONS, params, timeout, result_tx);
                tokio::spawn(async move {
                    let result = match result_rx.await {
                        Ok(Ok(_)) => Ok(()),
                        Ok(Err(error)) => Err(error),
                        Err(_) => Err(SupervisorError::Unavailable(
                            "supervisor actor stopped before replying".into(),
                        )),
                    };
                    let _ = reply.send(result);
                });
                false
            }
            Command::Execute { input, reply } => {
                self.proxy_request(methods::EXECUTE_COMMAND, input, reply);
                false
            }
            Command::OpenView { input, reply } => {
                self.proxy_request(methods::OPEN_VIEW, input, reply);
                false
            }
            Command::ViewRequest { input, reply } => {
                self.proxy_request(methods::VIEW_REQUEST, input, reply);
                false
            }
            Command::CloseView { input, reply } => {
                self.proxy_request(methods::CLOSE_VIEW, input, reply);
                false
            }
            Command::Reload { reply } => {
                if self.disposed {
                    let _ = reply.send(Err(SupervisorError::Unavailable(
                        "supervisor is disposed".into(),
                    )));
                    return false;
                }
                self.ready_waiters.push(reply);
                self.crash_times.clear();
                self.restart_token += 1;
                self.log(
                    ExtensionLogLevel::Info,
                    None,
                    "reload requested; crash budget reset",
                );
                if self.child.is_some() {
                    self.begin_planned_stop();
                } else {
                    self.spawn_child();
                }
                false
            }
            Command::Dispose { reply } => {
                self.dispose_waiters.push(reply);
                if self.disposed {
                    if self.child.is_none() {
                        for waiter in self.dispose_waiters.drain(..) {
                            let _ = waiter.send(Ok(()));
                        }
                    }
                    return false;
                }
                self.disposed = true;
                self.restart_token += 1;
                self.log(ExtensionLogLevel::Info, None, "disposing extension host");
                let Some(generation) = self.child.as_ref().map(|child| child.generation) else {
                    self.set_status(ExtensionHostState::Stopped, self.generation, None);
                    for waiter in self.dispose_waiters.drain(..) {
                        let _ = waiter.send(Ok(()));
                    }
                    return false;
                };
                let should_request = match self.child.as_mut() {
                    Some(child) => {
                        let was_crash = child.intent == ExitIntent::Crash;
                        child.intent = ExitIntent::Dispose;
                        was_crash
                    }
                    None => false,
                };
                if should_request {
                    self.request_dispose_for_child(generation);
                }
                false
            }
            Command::PushSubscriptionMessage {
                subscription_id,
                message,
                reply,
            } => {
                let result = self.deliver_subscription_message(&subscription_id, &message);
                let _ = reply.send(result);
                false
            }
            Command::Shutdown => {
                if self.child.is_none() {
                    self.disposed = true;
                    self.restart_token += 1;
                    self.ready_waiters.clear();
                    self.dispose_waiters.clear();
                    return true;
                }
                self.disposed = true;
                self.restart_token += 1;
                self.log(ExtensionLogLevel::Info, None, "supervisor shutting down");
                self.ready_waiters.clear();
                self.dispose_waiters.clear();
                self.shutdown_after_exit = true;
                let generation = self
                    .child
                    .as_ref()
                    .map(|child| child.generation)
                    .unwrap_or(0);
                let should_request = match self.child.as_mut() {
                    Some(child) => {
                        let was_crash = child.intent == ExitIntent::Crash;
                        child.intent = ExitIntent::Shutdown;
                        was_crash
                    }
                    None => false,
                };
                if should_request {
                    self.request_dispose_for_child(generation);
                }
                false
            }
        }
    }

    fn proxy_request(
        &mut self,
        method: &'static str,
        params: Json,
        reply: oneshot::Sender<Result<Json, SupervisorError>>,
    ) {
        if self.disposed {
            let _ = reply.send(Err(SupervisorError::Unavailable(
                "supervisor is disposed".into(),
            )));
            return;
        }
        if !self.is_usable_child() {
            let status = self.shared.current_status();
            let _ = reply.send(Err(SupervisorError::Unavailable(format!(
                "extension host is not running (state={}, gen={})",
                status.state.as_str(),
                status.gen
            ))));
            return;
        }
        let timeout = self.config.request_timeout;
        self.start_request(method, params, timeout, reply);
    }

    fn deliver_subscription_message(
        &self,
        subscription_id: &str,
        message: &CapabilitySubscriptionMessage,
    ) -> Result<(), SupervisorError> {
        if self.disposed {
            return Err(SupervisorError::Unavailable(
                "supervisor is disposed".into(),
            ));
        }
        let Some(child) = self
            .child
            .as_ref()
            .filter(|child| child.initialized && child.intent == ExitIntent::Crash)
        else {
            return Err(SupervisorError::Unavailable(
                "extension host is not running".into(),
            ));
        };
        let generation = child.generation;
        let Some(subscription) = self.active_subscriptions.get(subscription_id) else {
            return Err(SupervisorError::Unavailable(format!(
                "unknown subscription: {subscription_id}"
            )));
        };
        if subscription.generation != generation {
            return Err(SupervisorError::Unavailable(format!(
                "subscription belongs to an older generation: {subscription_id}"
            )));
        }
        let line = encode_notification(
            methods::SUBSCRIPTION_MESSAGE,
            &message.to_params(subscription_id),
        );
        child.out_tx.send(line).map_err(|error| {
            SupervisorError::Unavailable(format!("failed to write to extension host: {error}"))
        })
    }

    // -----------------------------------------------------------------------
    // Child process lifecycle
    // -----------------------------------------------------------------------

    fn spawn_child(&mut self) {
        if self.disposed || self.shutdown_after_exit {
            return;
        }
        let generation = self.generation + 1;
        self.generation = generation;
        self.set_status(ExtensionHostState::Starting, generation, None);

        let node_binary = match resolve_node_binary(self.config.node_binary.as_deref()) {
            Ok(path) => path,
            Err(error) => {
                self.handle_spawn_failure(error);
                return;
            }
        };
        let runtime_dir = self
            .config
            .runtime_dir
            .clone()
            .unwrap_or_else(std::env::temp_dir);
        let bootstrap = match BootstrapFile::materialize(&runtime_dir) {
            Ok(file) => file,
            Err(error) => {
                self.handle_spawn_failure(SupervisorError::Spawn(format!(
                    "failed to write extension host bootstrap to {}: {error}",
                    runtime_dir.display()
                )));
                return;
            }
        };
        let mut command = TokioCommand::new(&node_binary);
        command.arg("--no-warnings").arg(bootstrap.path());
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        command.kill_on_drop(true);
        command.env_clear();
        let env = match build_extension_host_env_with_preinstalled(
            &self.config.network,
            &self.config.preinstalled_environment,
            std::env::var_os("PATH").as_deref(),
        ) {
            Ok(env) => env,
            Err(error) => {
                self.handle_spawn_failure(error);
                return;
            }
        };
        for (key, value) in env {
            command.env(key, value);
        }
        apply_extension_host_creation_flags(&mut command);
        let mut process = match command.spawn() {
            Ok(process) => process,
            Err(error) => {
                self.handle_spawn_failure(SupervisorError::Spawn(format!(
                    "failed to spawn {}: {error}",
                    node_binary.display()
                )));
                return;
            }
        };
        let pid = process.id();
        let (Some(stdin), Some(stdout), Some(stderr)) = (
            process.stdin.take(),
            process.stdout.take(),
            process.stderr.take(),
        ) else {
            let _ = process.start_kill();
            self.handle_spawn_failure(SupervisorError::Spawn(
                "failed to capture extension host stdio pipes".into(),
            ));
            return;
        };

        let (out_tx, mut out_rx) = mpsc::unbounded_channel::<String>();
        {
            let event_tx = self.event_tx.clone();
            tokio::spawn(async move {
                let mut stdin = stdin;
                while let Some(line) = out_rx.recv().await {
                    let write: std::io::Result<()> = async {
                        stdin.write_all(line.as_bytes()).await?;
                        stdin.write_all(b"\n").await?;
                        stdin.flush().await
                    }
                    .await;
                    if let Err(error) = write {
                        let _ = event_tx.send(ActorEvent::ChildIoError {
                            generation,
                            stream: "stdin",
                            message: error.to_string(),
                        });
                        break;
                    }
                }
            });
        }
        {
            let event_tx = self.event_tx.clone();
            tokio::spawn(async move {
                let mut reader = BufReader::new(stdout);
                let mut buffer = Vec::new();
                loop {
                    buffer.clear();
                    match reader.read_until(b'\n', &mut buffer).await {
                        Ok(0) => break,
                        Ok(_) => {
                            let text = String::from_utf8_lossy(&buffer);
                            let line = text.trim_end_matches(&['\r', '\n'][..]).to_owned();
                            if line.trim().is_empty() {
                                continue;
                            }
                            if event_tx
                                .send(ActorEvent::StdoutLine { generation, line })
                                .is_err()
                            {
                                break;
                            }
                        }
                        Err(error) => {
                            let _ = event_tx.send(ActorEvent::ChildIoError {
                                generation,
                                stream: "stdout",
                                message: error.to_string(),
                            });
                            break;
                        }
                    }
                }
            });
        }
        {
            let event_tx = self.event_tx.clone();
            tokio::spawn(async move {
                let mut reader = BufReader::new(stderr);
                let mut buffer = Vec::new();
                loop {
                    buffer.clear();
                    match reader.read_until(b'\n', &mut buffer).await {
                        Ok(0) => break,
                        Ok(_) => {
                            let text = String::from_utf8_lossy(&buffer);
                            let line = text.trim_end_matches(&['\r', '\n'][..]).to_owned();
                            if line.trim().is_empty() {
                                continue;
                            }
                            if event_tx
                                .send(ActorEvent::StderrLine { generation, line })
                                .is_err()
                            {
                                break;
                            }
                        }
                        Err(error) => {
                            let _ = event_tx.send(ActorEvent::ChildIoError {
                                generation,
                                stream: "stderr",
                                message: error.to_string(),
                            });
                            break;
                        }
                    }
                }
            });
        }
        let (kill_tx, mut kill_rx) = oneshot::channel::<()>();
        {
            let event_tx = self.event_tx.clone();
            tokio::spawn(async move {
                let mut process = process;
                let mut wait = Box::pin(process.wait());
                let outcome = tokio::select! {
                    result = wait.as_mut() => Some(result),
                    _ = &mut kill_rx => None,
                };
                drop(wait);
                let status = match outcome {
                    Some(result) => result,
                    None => {
                        let _ = process.start_kill();
                        process.wait().await
                    }
                };
                match status {
                    Ok(exit_status) => {
                        let _ = event_tx.send(ActorEvent::ChildExited {
                            generation,
                            code: exit_status.code(),
                        });
                    }
                    Err(error) => {
                        let _ = event_tx.send(ActorEvent::ChildIoError {
                            generation,
                            stream: "wait",
                            message: error.to_string(),
                        });
                        let _ = event_tx.send(ActorEvent::ChildExited {
                            generation,
                            code: None,
                        });
                    }
                }
            });
        }
        let probe_interval = self.config.probe_interval;
        let probe_task = {
            let event_tx = self.event_tx.clone();
            tokio::spawn(async move {
                loop {
                    tokio::time::sleep(probe_interval).await;
                    if event_tx.send(ActorEvent::ProbeTick { generation }).is_err() {
                        break;
                    }
                }
            })
        };

        self.child = Some(ActiveChild {
            generation,
            pid,
            out_tx,
            kill_tx: Some(kill_tx),
            probe_task: Some(probe_task),
            _bootstrap: bootstrap,
            initialized: false,
            intent: ExitIntent::Crash,
            probe: ProbeState::default(),
            force_kill_scheduled: false,
        });
        self.log(
            ExtensionLogLevel::Info,
            None,
            format!(
                "spawned extension host gen={generation} pid={}",
                pid.map(|value| value.to_string())
                    .unwrap_or_else(|| "unknown".into())
            ),
        );
        let init_params = json!({ "gen": generation });
        let request_id = match self.send_request_raw(methods::INIT, &init_params) {
            Ok(id) => id,
            Err(error) => {
                self.fail_initialization(generation, format!("failed to send init: {error}"), None);
                return;
            }
        };
        self.pending
            .insert(request_id, PendingCall::Init { generation });
        self.spawn_timeout(request_id, self.config.init_timeout);
    }

    fn handle_spawn_failure(&mut self, error: SupervisorError) {
        let message = error.to_string();
        let generation = self.generation;
        self.shared.push_log(
            ExtensionLogLevel::Error,
            generation,
            None,
            &format!("failed to start extension host: {message}"),
        );
        self.set_status(
            ExtensionHostState::Stopped,
            generation,
            Some(message.clone()),
        );
        for waiter in self.ready_waiters.drain(..) {
            let _ = waiter.send(Err(SupervisorError::Spawn(message.clone())));
        }
    }

    fn on_child_ready(&mut self, generation: u64) {
        let pid = {
            let Some(child) = self
                .child
                .as_mut()
                .filter(|child| child.generation == generation)
            else {
                return;
            };
            if child.initialized {
                return;
            }
            child.initialized = true;
            child.pid
        };
        self.set_status(ExtensionHostState::Running, generation, None);
        self.log(
            ExtensionLogLevel::Info,
            None,
            format!(
                "extension host ready gen={generation} pid={}",
                pid.map(|value| value.to_string())
                    .unwrap_or_else(|| "unknown".into())
            ),
        );
        for waiter in self.ready_waiters.drain(..) {
            let _ = waiter.send(Ok(()));
        }
        if self.declarations_configured && !self.disposed {
            let params = self.declarations.to_wire_json();
            self.send_fire_and_forget(methods::SET_DECLARATIONS, params);
        }
    }

    fn fail_initialization(&mut self, generation: u64, reason: String, timeout_ms: Option<u64>) {
        let matches = self
            .child
            .as_ref()
            .is_some_and(|child| child.generation == generation);
        if !matches {
            return;
        }
        if let Some(child) = self.child.as_mut() {
            child.intent = ExitIntent::InitializationFailed;
            if let Some(kill) = child.kill_tx.take() {
                let _ = kill.send(());
            }
        }
        let message = format!("initialization failed: {reason}");
        self.shared
            .push_log(ExtensionLogLevel::Error, generation, None, &message);
        self.set_status(
            ExtensionHostState::Stopped,
            generation,
            Some(message.clone()),
        );
        for waiter in self.ready_waiters.drain(..) {
            let error = match timeout_ms {
                Some(timeout_ms) => SupervisorError::Timeout {
                    method: methods::INIT.to_owned(),
                    timeout_ms,
                },
                None => SupervisorError::Protocol(message.clone()),
            };
            let _ = waiter.send(Err(error));
        }
    }

    fn begin_planned_stop(&mut self) {
        let mut dispose_target = None;
        if let Some(child) = self.child.as_mut() {
            match child.intent {
                ExitIntent::Crash => {
                    child.intent = ExitIntent::Planned;
                    dispose_target = Some(child.generation);
                }
                ExitIntent::Unresponsive | ExitIntent::InitializationFailed => {
                    // Kill signal is already in flight; respawn without counting a crash.
                    child.intent = ExitIntent::Planned;
                }
                ExitIntent::Planned | ExitIntent::Dispose | ExitIntent::Shutdown => {}
            }
        }
        if let Some(generation) = dispose_target {
            self.request_dispose_for_child(generation);
        }
    }

    fn request_dispose_for_child(&mut self, generation: u64) {
        let request_id = self.next_request_id;
        self.next_request_id += 1;
        let line = encode_request(request_id, methods::DISPOSE, &json!({}));
        let mut schedule = false;
        if let Some(child) = self.child.as_mut() {
            if child.generation == generation {
                let _ = child.out_tx.send(line);
                if !child.force_kill_scheduled {
                    child.force_kill_scheduled = true;
                    schedule = true;
                }
            }
        }
        if schedule {
            self.schedule_force_kill(generation);
        }
    }

    fn schedule_force_kill(&self, generation: u64) {
        let timeout = self.config.dispose_timeout;
        let event_tx = self.event_tx.clone();
        tokio::spawn(async move {
            tokio::time::sleep(timeout).await;
            let _ = event_tx.send(ActorEvent::ForceKill { generation });
        });
    }

    fn handle_force_kill(&mut self, generation: u64) {
        let pid = {
            let Some(child) = self.child.as_mut() else {
                return;
            };
            if child.generation != generation {
                return;
            }
            if let Some(kill) = child.kill_tx.take() {
                let _ = kill.send(());
            }
            child.pid
        };
        self.log(
            ExtensionLogLevel::Warn,
            None,
            format!(
                "dispose timed out; force killing pid={}",
                pid.map(|value| value.to_string())
                    .unwrap_or_else(|| "unknown".into())
            ),
        );
    }

    fn handle_child_exited(&mut self, generation: u64, code: Option<i32>) {
        let Some(mut child) = self.child.take() else {
            return;
        };
        if child.generation != generation {
            self.child = Some(child);
            return;
        }
        if let Some(task) = child.probe_task.take() {
            task.abort();
        }
        child.kill_tx.take();
        let initialized = child.initialized;
        let intent = child.intent;

        let pending_ids: Vec<u64> = self
            .pending
            .iter()
            .filter(|(_, call)| call.generation() == generation)
            .map(|(id, _)| *id)
            .collect();
        for id in pending_ids {
            if let Some(PendingCall::HostRequest { method, reply, .. }) = self.pending.remove(&id) {
                let _ = reply.send(Err(SupervisorError::Unavailable(format!(
                    "extension host exited before responding to {method}"
                ))));
            }
        }
        let subscription_ids: Vec<String> = self
            .active_subscriptions
            .iter()
            .filter(|(_, subscription)| subscription.generation == generation)
            .map(|(id, _)| id.clone())
            .collect();
        for id in subscription_ids {
            self.active_subscriptions.remove(&id);
            self.spawn_host_unsubscribe(id);
        }
        self.shared.clear_contributions();

        let code_text = code
            .map(|value| value.to_string())
            .unwrap_or_else(|| "unknown".to_owned());
        let reason = if intent == ExitIntent::Unresponsive {
            "unresponsive".to_owned()
        } else {
            format!("crashed (code={code_text})")
        };
        self.shared.push_log(
            ExtensionLogLevel::Info,
            generation,
            None,
            &format!("extension host exited gen={generation} code={code_text} intent={intent:?}"),
        );
        let auto_restart = matches!(intent, ExitIntent::Crash | ExitIntent::Unresponsive);
        if !initialized && (auto_restart || intent == ExitIntent::InitializationFailed) {
            let message = format!("extension host exited before initialization (code={code_text})");
            for waiter in self.ready_waiters.drain(..) {
                let _ = waiter.send(Err(SupervisorError::Unavailable(message.clone())));
            }
        }
        drop(child);

        match intent {
            ExitIntent::Dispose | ExitIntent::Shutdown => {
                self.set_status(ExtensionHostState::Stopped, generation, None);
                for waiter in self.dispose_waiters.drain(..) {
                    let _ = waiter.send(Ok(()));
                }
            }
            ExitIntent::InitializationFailed => {}
            ExitIntent::Planned => {
                if self.disposed || self.shutdown_after_exit {
                    self.set_status(ExtensionHostState::Stopped, generation, None);
                    for waiter in self.dispose_waiters.drain(..) {
                        let _ = waiter.send(Ok(()));
                    }
                } else {
                    self.spawn_child();
                }
            }
            ExitIntent::Crash | ExitIntent::Unresponsive => {
                if self.disposed || self.shutdown_after_exit {
                    self.set_status(ExtensionHostState::Stopped, generation, None);
                    for waiter in self.dispose_waiters.drain(..) {
                        let _ = waiter.send(Ok(()));
                    }
                    return;
                }
                let now = Instant::now();
                let window = self.config.crash_window;
                self.crash_times
                    .retain(|time| now.duration_since(*time) < window);
                self.crash_times.push(now);
                let max_restarts = self.config.restart_backoff.len();
                if self.crash_times.len() > max_restarts {
                    let minutes = window.as_secs() / 60;
                    let message = format!(
                        "crash budget exhausted ({} in {minutes} min); not restarting",
                        self.crash_times.len()
                    );
                    self.shared
                        .push_log(ExtensionLogLevel::Error, generation, None, &message);
                    let stopped_reason =
                        format!("{reason}; crash budget exhausted; not restarting");
                    self.set_status(
                        ExtensionHostState::Stopped,
                        generation,
                        Some(stopped_reason.clone()),
                    );
                    for waiter in self.ready_waiters.drain(..) {
                        let _ = waiter.send(Err(SupervisorError::Unavailable(format!(
                            "extension host stopped: {stopped_reason}"
                        ))));
                    }
                } else {
                    let index = self.crash_times.len() - 1;
                    let delay = self
                        .config
                        .restart_backoff
                        .get(index)
                        .copied()
                        .unwrap_or_else(|| {
                            *self
                                .config
                                .restart_backoff
                                .last()
                                .expect("restart_backoff validated non-empty")
                        });
                    self.set_status(ExtensionHostState::Restarting, generation, Some(reason));
                    self.shared.push_log(
                        ExtensionLogLevel::Warn,
                        generation,
                        None,
                        &format!(
                            "restarting in {}ms (restart {}/{max_restarts})",
                            delay.as_millis(),
                            self.crash_times.len()
                        ),
                    );
                    self.restart_token += 1;
                    let token = self.restart_token;
                    let event_tx = self.event_tx.clone();
                    tokio::spawn(async move {
                        tokio::time::sleep(delay).await;
                        let _ = event_tx.send(ActorEvent::RestartDue { token });
                    });
                }
            }
        }
    }

    // -----------------------------------------------------------------------
    // Events
    // -----------------------------------------------------------------------

    fn handle_event(&mut self, event: ActorEvent) -> bool {
        match event {
            ActorEvent::StdoutLine { generation, line } => {
                self.handle_stdout_line(generation, &line);
                false
            }
            ActorEvent::StderrLine { generation, line } => {
                if self
                    .child
                    .as_ref()
                    .is_some_and(|child| child.generation == generation)
                {
                    self.shared
                        .push_log(ExtensionLogLevel::Warn, generation, None, &line);
                }
                false
            }
            ActorEvent::ChildIoError {
                generation,
                stream,
                message,
            } => {
                if self
                    .child
                    .as_ref()
                    .is_some_and(|child| child.generation == generation)
                {
                    self.shared.push_log(
                        ExtensionLogLevel::Warn,
                        generation,
                        None,
                        &format!("{stream} error: {message}"),
                    );
                }
                false
            }
            ActorEvent::ChildExited { generation, code } => {
                self.handle_child_exited(generation, code);
                self.shutdown_after_exit && self.child.is_none()
            }
            ActorEvent::ProbeTick { generation } => {
                self.handle_probe_tick(generation);
                false
            }
            ActorEvent::RequestTimeout { id } => {
                self.handle_request_timeout(id);
                false
            }
            ActorEvent::RestartDue { token } => {
                if token == self.restart_token
                    && !self.disposed
                    && !self.shutdown_after_exit
                    && self.child.is_none()
                {
                    self.spawn_child();
                }
                false
            }
            ActorEvent::ForceKill { generation } => {
                self.handle_force_kill(generation);
                false
            }
            ActorEvent::HostCallFinished {
                generation,
                request_id,
                result,
            } => {
                self.handle_host_call_finished(generation, request_id, result);
                false
            }
            ActorEvent::HostSubscribeFinished {
                generation,
                request_id,
                subscription_id,
                result,
            } => {
                self.handle_host_subscribe_finished(
                    generation,
                    request_id,
                    subscription_id,
                    result,
                );
                false
            }
            ActorEvent::HostUnsubscribeFinished {
                subscription_id,
                result,
            } => {
                if let Err(error) = result {
                    self.log(
                        ExtensionLogLevel::Warn,
                        None,
                        format!(
                            "unsubscribe {subscription_id} failed: {}: {}",
                            error.code, error.message
                        ),
                    );
                }
                false
            }
        }
    }

    fn handle_stdout_line(&mut self, generation: u64, line: &str) {
        if self.child.as_ref().map(|child| child.generation) != Some(generation) {
            // Preserve late log lines (for example, deactivate logs emitted
            // right before the child exits) from already-exited generations.
            if generation <= self.generation {
                if let Ok(IncomingMessage::Notification { method, params }) = decode_line(line) {
                    if method == methods::LOG {
                        if let Ok(parsed) = serde_json::from_value::<LogNotificationParams>(params)
                        {
                            self.shared.push_log(
                                parsed.level,
                                generation,
                                parsed.plugin_id.as_deref(),
                                &parsed.message,
                            );
                        }
                    }
                }
            }
            return;
        }
        match decode_line(line) {
            Ok(IncomingMessage::Notification { method, params }) => {
                self.handle_node_notification(generation, &method, params);
            }
            Ok(IncomingMessage::Request { id, method, params }) => {
                self.handle_node_request(generation, id, &method, params);
            }
            Ok(IncomingMessage::Response { id, result }) => {
                self.handle_node_response(id, result);
            }
            Err(error) => {
                self.shared.push_log(
                    ExtensionLogLevel::Warn,
                    generation,
                    None,
                    &format!("protocol error: {error}"),
                );
            }
        }
    }

    fn handle_node_notification(&mut self, generation: u64, method: &str, params: Json) {
        match method {
            methods::LOG => match serde_json::from_value::<LogNotificationParams>(params) {
                Ok(parsed) => {
                    self.shared.push_log(
                        parsed.level,
                        generation,
                        parsed.plugin_id.as_deref(),
                        &parsed.message,
                    );
                }
                Err(error) => {
                    self.shared.push_log(
                        ExtensionLogLevel::Warn,
                        generation,
                        None,
                        &format!("dropped invalid extension-host/log message: {error}"),
                    );
                }
            },
            methods::CONTRIBUTIONS => {
                if let Err(reason) = self.shared.apply_contribution_message(&params) {
                    self.shared.push_log(
                        ExtensionLogLevel::Warn,
                        generation,
                        None,
                        &format!("dropped invalid contribution message: {reason}"),
                    );
                }
            }
            methods::VIEW_NOTIFICATION => match validate_view_notification(&params) {
                Ok(()) => {
                    self.shared.broadcast_view_notification(params);
                }
                Err(reason) => {
                    self.shared.push_log(
                        ExtensionLogLevel::Warn,
                        generation,
                        None,
                        &format!("dropped invalid view notification: {reason}"),
                    );
                }
            },
            methods::REQUEST_RESTART => {
                match serde_json::from_value::<RequestRestartParams>(params) {
                    Ok(parsed) => {
                        self.log(
                            ExtensionLogLevel::Info,
                            None,
                            format!("planned restart requested: {}", parsed.reason),
                        );
                        if !self.disposed {
                            self.begin_planned_stop();
                        }
                    }
                    Err(error) => self.log(
                        ExtensionLogLevel::Warn,
                        None,
                        format!("dropped invalid request-restart: {error}"),
                    ),
                }
            }
            other => {
                self.shared.push_log(
                    ExtensionLogLevel::Warn,
                    generation,
                    None,
                    &format!("ignored unknown extension host notification: {other}"),
                );
            }
        }
    }

    fn handle_node_request(&mut self, generation: u64, id: u64, method: &str, params: Json) {
        match method {
            methods::WINDOW_CALL => self.handle_window_call(generation, id, params),
            methods::WINDOW_SUBSCRIBE => self.handle_window_subscribe(generation, id, params),
            methods::WINDOW_UNSUBSCRIBE => self.handle_window_unsubscribe(generation, id, params),
            other => self.respond_node_error(
                generation,
                id,
                ExtensionError::new(
                    "invalid-input",
                    format!("unknown extension host request: {other}"),
                ),
            ),
        }
    }

    fn handle_node_response(&mut self, id: u64, result: Result<Json, WireError>) {
        let Some(call) = self.pending.remove(&id) else {
            return;
        };
        match call {
            PendingCall::HostRequest {
                generation,
                method,
                reply,
                ..
            } => {
                if !self
                    .child
                    .as_ref()
                    .is_some_and(|child| child.generation == generation)
                {
                    let _ = reply.send(Err(SupervisorError::Unavailable(format!(
                        "extension host exited before responding to {method}"
                    ))));
                    return;
                }
                match result {
                    Ok(value) => {
                        let _ = reply.send(Ok(value));
                    }
                    Err(error) => {
                        let _ = reply.send(Err(SupervisorError::from(error)));
                    }
                }
            }
            PendingCall::Init { generation } => match result {
                Ok(_) => self.on_child_ready(generation),
                Err(error) => self.fail_initialization(
                    generation,
                    format!("init failed: {}: {}", error.code, error.message),
                    None,
                ),
            },
            PendingCall::Probe { generation, seq } => {
                let mut probe_error = None;
                if let Some(child) = self.child.as_mut() {
                    if child.generation == generation && child.probe.seq == seq {
                        child.probe.awaiting = false;
                        child.probe.misses = 0;
                    }
                }
                if let Err(error) = result {
                    probe_error = Some(error);
                }
                if let Some(error) = probe_error {
                    self.shared.push_log(
                        ExtensionLogLevel::Warn,
                        generation,
                        None,
                        &format!("probe response error: {error}"),
                    );
                }
            }
        }
    }

    fn handle_request_timeout(&mut self, id: u64) {
        let Some(call) = self.pending.remove(&id) else {
            return;
        };
        match call {
            PendingCall::HostRequest {
                method,
                timeout_ms,
                reply,
                ..
            } => {
                self.shared.push_log(
                    ExtensionLogLevel::Warn,
                    self.generation,
                    None,
                    &format!("request `{method}` timed out after {timeout_ms} ms"),
                );
                let _ = reply.send(Err(SupervisorError::Timeout { method, timeout_ms }));
            }
            PendingCall::Init { generation } => {
                let timeout_ms = self.config.init_timeout.as_millis() as u64;
                self.fail_initialization(
                    generation,
                    format!("initialization timed out after {timeout_ms} ms"),
                    Some(timeout_ms),
                );
            }
            PendingCall::Probe { .. } => {}
        }
    }

    fn handle_probe_tick(&mut self, generation: u64) {
        let max_misses = self.config.probe_max_misses;
        let killed = {
            let Some(child) = self.child.as_mut() else {
                return;
            };
            if child.generation != generation || child.intent != ExitIntent::Crash {
                return;
            }
            if child.probe.awaiting {
                child.probe.misses += 1;
                if child.probe.misses >= max_misses {
                    child.intent = ExitIntent::Unresponsive;
                    if let Some(kill) = child.kill_tx.take() {
                        let _ = kill.send(());
                    }
                    Some((child.probe.misses, child.pid))
                } else {
                    None
                }
            } else {
                child.probe.seq += 1;
                let seq = child.probe.seq;
                child.probe.awaiting = true;
                let request_id = self.next_request_id;
                self.next_request_id += 1;
                let line = encode_request(request_id, methods::PROBE, &json!({ "seq": seq }));
                if child.out_tx.send(line).is_ok() {
                    self.pending
                        .insert(request_id, PendingCall::Probe { generation, seq });
                }
                None
            }
        };
        if let Some((misses, pid)) = killed {
            let seconds = (u128::from(misses) * self.config.probe_interval.as_millis()) / 1000;
            self.log(
                ExtensionLogLevel::Warn,
                None,
                format!(
                    "unresponsive: {misses} probes missed in {seconds}s, killing pid={}",
                    pid.map(|value| value.to_string())
                        .unwrap_or_else(|| "unknown".into())
                ),
            );
        }
    }

    fn respond_node_result(&mut self, generation: u64, request_id: u64, result: &Json) {
        if let Some(child) = self
            .child
            .as_ref()
            .filter(|child| child.generation == generation)
        {
            let _ = child.out_tx.send(encode_result(request_id, result));
        }
    }

    fn respond_node_error(&mut self, generation: u64, request_id: u64, error: ExtensionError) {
        if let Some(child) = self
            .child
            .as_ref()
            .filter(|child| child.generation == generation)
        {
            let wire = WireError::from(error);
            let _ = child.out_tx.send(encode_error(request_id, &wire));
        }
    }

    fn authorize_plugin_capability(
        &self,
        plugin_id: &str,
        capability_id: &str,
        kind: CapabilityKind,
    ) -> Result<(), ExtensionError> {
        let Some(declaration) = self
            .declarations
            .plugins
            .iter()
            .find(|declaration| declaration.plugin_id == plugin_id)
        else {
            return Err(ExtensionError::not_declared(format!(
                "plugin is not declared: {plugin_id}"
            )));
        };
        let policy = declaration.policy();
        authorize_capability(&policy, capability_id, kind).map(|_| ())
    }

    fn handle_window_call(&mut self, generation: u64, request_id: u64, params: Json) {
        let Some(is_crash) = self
            .child
            .as_ref()
            .filter(|child| child.generation == generation && child.initialized)
            .map(|child| child.intent == ExitIntent::Crash)
        else {
            return;
        };
        if !is_crash {
            self.respond_node_error(
                generation,
                request_id,
                ExtensionError::host_unavailable("extension host is stopping"),
            );
            return;
        }
        let input = match parse_capability_request_input(&params) {
            Ok(input) => input,
            Err(error) => {
                self.respond_node_error(generation, request_id, error);
                return;
            }
        };
        if let Err(error) = self.authorize_plugin_capability(
            &input.plugin_id,
            &input.capability_id,
            CapabilityKind::Call,
        ) {
            self.respond_node_error(generation, request_id, error);
            return;
        }
        if !self.capability_host.is_available() {
            self.respond_node_error(
                generation,
                request_id,
                ExtensionError::host_unavailable("no host capability bridge is attached"),
            );
            return;
        }
        let host = Arc::clone(&self.capability_host);
        let event_tx = self.event_tx.clone();
        let timeout = self.config.request_timeout;
        tokio::spawn(async move {
            let future = host.call(&input.plugin_id, &input.capability_id, &input.input);
            let result = match tokio::time::timeout(timeout, future).await {
                Ok(result) => result,
                Err(_) => Err(ExtensionError::new(
                    "timeout",
                    format!(
                        "capability {} timed out after {} ms",
                        input.capability_id,
                        timeout.as_millis()
                    ),
                )),
            };
            let _ = event_tx.send(ActorEvent::HostCallFinished {
                generation,
                request_id,
                result,
            });
        });
    }

    fn handle_window_subscribe(&mut self, generation: u64, request_id: u64, params: Json) {
        let Some(is_crash) = self
            .child
            .as_ref()
            .filter(|child| child.generation == generation && child.initialized)
            .map(|child| child.intent == ExitIntent::Crash)
        else {
            return;
        };
        if !is_crash {
            self.respond_node_error(
                generation,
                request_id,
                ExtensionError::host_unavailable("extension host is stopping"),
            );
            return;
        }
        let input = match parse_capability_request_input(&params) {
            Ok(input) => input,
            Err(error) => {
                self.respond_node_error(generation, request_id, error);
                return;
            }
        };
        if let Err(error) = self.authorize_plugin_capability(
            &input.plugin_id,
            &input.capability_id,
            CapabilityKind::Subscribe,
        ) {
            self.respond_node_error(generation, request_id, error);
            return;
        }
        if !self.capability_host.is_available() {
            self.respond_node_error(
                generation,
                request_id,
                ExtensionError::host_unavailable("no host capability bridge is attached"),
            );
            return;
        }
        let subscription_id = format!("sub-{generation}-{}", self.next_subscription_id);
        self.next_subscription_id += 1;
        let host = Arc::clone(&self.capability_host);
        let event_tx = self.event_tx.clone();
        let timeout = self.config.request_timeout;
        tokio::spawn(async move {
            let future = host.subscribe(
                &input.plugin_id,
                &input.capability_id,
                &subscription_id,
                &input.input,
            );
            let result = match tokio::time::timeout(timeout, future).await {
                Ok(result) => result,
                Err(_) => Err(ExtensionError::new(
                    "timeout",
                    format!(
                        "capability subscription {} timed out after {} ms",
                        input.capability_id,
                        timeout.as_millis()
                    ),
                )),
            };
            let _ = event_tx.send(ActorEvent::HostSubscribeFinished {
                generation,
                request_id,
                subscription_id,
                result,
            });
        });
    }

    fn handle_window_unsubscribe(&mut self, generation: u64, request_id: u64, params: Json) {
        let subscription_id = params.as_object().and_then(|object| {
            if object.len() != 1 {
                return None;
            }
            object
                .get("subscriptionId")
                .and_then(Json::as_str)
                .filter(|value| !value.is_empty())
                .map(ToOwned::to_owned)
        });
        let Some(subscription_id) = subscription_id else {
            self.respond_node_error(
                generation,
                request_id,
                ExtensionError::invalid_input(
                    "unsubscribe params.subscriptionId must be a non-empty string",
                ),
            );
            return;
        };
        self.active_subscriptions.remove(&subscription_id);
        self.spawn_host_unsubscribe(subscription_id);
        self.respond_node_result(generation, request_id, &Json::Null);
    }

    fn handle_host_call_finished(
        &mut self,
        generation: u64,
        request_id: u64,
        result: Result<Json, ExtensionError>,
    ) {
        if self
            .child
            .as_ref()
            .is_some_and(|child| child.generation == generation && child.initialized)
        {
            match result {
                Ok(value) => self.respond_node_result(generation, request_id, &value),
                Err(error) => self.respond_node_error(generation, request_id, error),
            }
        }
    }

    fn handle_host_subscribe_finished(
        &mut self,
        generation: u64,
        request_id: u64,
        subscription_id: String,
        result: Result<(), ExtensionError>,
    ) {
        let child_ready = self
            .child
            .as_ref()
            .is_some_and(|child| child.generation == generation && child.initialized);
        let active = self.child.as_ref().is_some_and(|child| {
            child.generation == generation && child.initialized && child.intent == ExitIntent::Crash
        });
        match result {
            Ok(()) => {
                if active {
                    self.active_subscriptions
                        .insert(subscription_id.clone(), ActiveSubscription { generation });
                    self.respond_node_result(
                        generation,
                        request_id,
                        &json!({ "subscriptionId": subscription_id }),
                    );
                } else {
                    if child_ready {
                        self.respond_node_error(
                            generation,
                            request_id,
                            ExtensionError::host_unavailable("extension host is stopping"),
                        );
                    }
                    self.spawn_host_unsubscribe(subscription_id);
                }
            }
            Err(error) => {
                if child_ready {
                    self.respond_node_error(generation, request_id, error);
                }
            }
        }
    }

    fn spawn_host_unsubscribe(&self, subscription_id: String) {
        let host = Arc::clone(&self.capability_host);
        let event_tx = self.event_tx.clone();
        let timeout = self.config.request_timeout;
        tokio::spawn(async move {
            let result =
                match tokio::time::timeout(timeout, host.unsubscribe(&subscription_id)).await {
                    Ok(result) => result,
                    Err(_) => Err(ExtensionError::new("timeout", "unsubscribe timed out")),
                };
            let _ = event_tx.send(ActorEvent::HostUnsubscribeFinished {
                subscription_id,
                result,
            });
        });
    }

    // -----------------------------------------------------------------------
    // Outgoing requests
    // -----------------------------------------------------------------------

    fn send_request_raw(
        &mut self,
        method: &'static str,
        params: &Json,
    ) -> Result<u64, SupervisorError> {
        let request_id = self.next_request_id;
        self.next_request_id += 1;
        let line = encode_request(request_id, method, params);
        let Some(child) = self.child.as_ref() else {
            return Err(SupervisorError::Unavailable(
                "extension host is not running".into(),
            ));
        };
        child.out_tx.send(line).map_err(|error| {
            SupervisorError::Unavailable(format!("failed to write to extension host: {error}"))
        })?;
        Ok(request_id)
    }

    fn start_request(
        &mut self,
        method: &'static str,
        params: Json,
        timeout: Duration,
        reply: oneshot::Sender<Result<Json, SupervisorError>>,
    ) {
        let timeout_ms = timeout.as_millis() as u64;
        let Some(generation) = self
            .child
            .as_ref()
            .filter(|child| child.initialized && child.intent == ExitIntent::Crash)
            .map(|child| child.generation)
        else {
            let _ = reply.send(Err(SupervisorError::Unavailable(
                "extension host is not running".into(),
            )));
            return;
        };
        let id = match self.send_request_raw(method, &params) {
            Ok(id) => id,
            Err(error) => {
                let _ = reply.send(Err(error));
                return;
            }
        };
        self.pending.insert(
            id,
            PendingCall::HostRequest {
                generation,
                method: method.to_owned(),
                timeout_ms,
                reply,
            },
        );
        self.spawn_timeout(id, timeout);
    }

    fn send_fire_and_forget(&mut self, method: &'static str, params: Json) {
        let (reply, _receiver) = oneshot::channel();
        let timeout = self.config.request_timeout;
        self.start_request(method, params, timeout, reply);
    }

    fn spawn_timeout(&self, id: u64, timeout: Duration) {
        let event_tx = self.event_tx.clone();
        tokio::spawn(async move {
            tokio::time::sleep(timeout).await;
            let _ = event_tx.send(ActorEvent::RequestTimeout { id });
        });
    }
}

/// Windows `CREATE_NO_WINDOW` process creation flag.
#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Returns the process creation flags used when spawning the Node extension host.
///
/// The desktop host is a GUI-subsystem executable without an attached console,
/// so spawning the console-subsystem `node.exe` without `CREATE_NO_WINDOW`
/// allocates a fresh console (`conhost.exe`) and pops up a visible terminal
/// window. Non-Windows targets have no equivalent flag.
fn extension_host_creation_flags() -> u32 {
    #[cfg(windows)]
    {
        CREATE_NO_WINDOW
    }
    #[cfg(not(windows))]
    {
        0
    }
}

/// Applies the extension host creation flags to a pending spawn command.
fn apply_extension_host_creation_flags(command: &mut TokioCommand) {
    let flags = extension_host_creation_flags();
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // CREATE_NO_WINDOW: hide the extension host console window.
        command.as_std_mut().creation_flags(flags);
    }
    #[cfg(not(windows))]
    {
        let _ = (command, flags);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extension_host_creation_flags_hide_console_window_on_windows() {
        #[cfg(windows)]
        assert_eq!(extension_host_creation_flags(), 0x0800_0000);
        #[cfg(not(windows))]
        assert_eq!(extension_host_creation_flags(), 0);
    }
}
