//! Host-side remote connection session manager.
//!
//! Owns the per-window logical session table, shared live connections,
//! pending-connect cancellation tokens, the sanitized runtime log ring buffer
//! and close / reconnect event fan-out. All transport work goes through an
//! injected [`RemoteSessionTransport`].

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use serde::Serialize;
use serde_json::Value as Json;
use witcode_remote::codes::{
    REMOTE_CONNECTION_CANCELED, REMOTE_CONNECTION_UNKNOWN, REMOTE_RECOVERY_BUDGET_EXHAUSTED,
    REMOTE_WORKSPACE_BIND_SESSION_MISSING,
};
use witcode_remote::normalize::{
    normalize_remote_connection_error, remote_connection_failure_log_level,
};
use witcode_remote::{ServiceError, TransportContext, TransportLogEvent, TransportLogSink};

use crate::cancellation::CancellationToken;
use crate::time::{format_iso8601_utc, system_now_ms, Clock};
use crate::transport::{
    sanitize_error_message, RemoteSessionTransport, RemoteTransportConnectRequest,
    RemoteTransportError, SourceSettingsAttachmentHandle, TransportConnection,
};
use crate::types::{
    compute_workspace_identity, BindRemoteWorkspaceSessionContextIpcResult,
    BindRemoteWorkspaceSessionContextRequest, BindRemoteWorkspaceSessionContextResult,
    ConnectRemoteContext, ConnectRemoteResult, RemoteConnectionRuntimeLog, RemoteLogLevel,
    RemoteSessionClosedEvent, RemoteSessionClosedReason, RemoteSessionError,
    RemoteSessionReconnectedEvent, RemoteTarget, RemoteTargetInput, ResolvedWslTarget,
    SourceSettingsAttachmentResult, WorkspacePurpose,
};

/// Default window id when the manager is not bound to a specific window.
pub const DEFAULT_WINDOW_ID: &str = "main";
/// Default recovery budget (attempts allowed after a host exits).
pub const DEFAULT_RECOVERY_LIMIT: u32 = 3;
/// Default runtime log ring buffer capacity.
pub const DEFAULT_LOG_CAPACITY: usize = 200;
/// Scope marker for source-settings-only attachments (no workspace access).
pub const SOURCE_SETTINGS_ATTACHMENT_SCOPE: &str = "source-settings";
/// Error code when no connected Source can provide a settings attachment.
pub const SOURCE_SETTINGS_ATTACHMENT_UNAVAILABLE: &str = "source-settings-attachment-unavailable";
/// Error code when the connected Source lacks the required capabilities.
pub const SOURCE_SETTINGS_ATTACHMENT_UNSUPPORTED: &str = "source-settings-attachment-unsupported";

/// Log label used when a discarded reconnect transport has no session/target label.
const DISCARDED_CONNECTION_FALLBACK_LABEL: &str = "remote-session";

static NEXT_MANAGER_ID: AtomicU64 = AtomicU64::new(1);

type LogListener = Arc<dyn Fn(&RemoteConnectionRuntimeLog) + Send + Sync>;
type ClosedListener = Arc<dyn Fn(&RemoteSessionClosedEvent) + Send + Sync>;
type ReconnectedListener = Arc<dyn Fn(&RemoteSessionReconnectedEvent) + Send + Sync>;

/// A log subscriber. While a subscription is replaying its snapshot, new log
/// entries are queued in `pending` instead of being delivered immediately so
/// the replay strictly precedes any later entries.
struct LogSubscription {
    handler: LogListener,
    buffering: bool,
    pending: VecDeque<RemoteConnectionRuntimeLog>,
}

/// Manager configuration.
pub struct RemoteSessionManagerOptions {
    pub transport: Arc<dyn RemoteSessionTransport>,
    pub window_id: String,
    pub recovery_limit: u32,
    pub log_capacity: usize,
    pub now_ms: Clock,
}

impl RemoteSessionManagerOptions {
    pub fn new(transport: Arc<dyn RemoteSessionTransport>) -> Self {
        Self {
            transport,
            window_id: DEFAULT_WINDOW_ID.to_owned(),
            recovery_limit: DEFAULT_RECOVERY_LIMIT,
            log_capacity: DEFAULT_LOG_CAPACITY,
            now_ms: Arc::new(system_now_ms),
        }
    }

    pub fn with_window_id(mut self, window_id: impl Into<String>) -> Self {
        self.window_id = window_id.into();
        self
    }

    pub fn with_recovery_limit(mut self, recovery_limit: u32) -> Self {
        self.recovery_limit = recovery_limit;
        self
    }

    pub fn with_log_capacity(mut self, log_capacity: usize) -> Self {
        self.log_capacity = log_capacity;
        self
    }

    pub fn with_now_ms(mut self, now_ms: Clock) -> Self {
        self.now_ms = now_ms;
        self
    }
}

/// Host-exit detail reported by a transport session monitor.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HostExitDetail {
    pub exit_code: Option<i32>,
    pub signal: Option<String>,
    pub error: Option<String>,
    /// `None` lets the recovery budget decide; `Some(false)` forces terminal.
    pub recoverable: Option<bool>,
    pub reason_code: Option<String>,
    pub retryable: Option<bool>,
}

/// Introspection snapshot of a logical remote session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoteSessionSnapshot {
    pub session_id: String,
    pub connection_id: String,
    pub target: RemoteTarget,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_server_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub profile_id: Option<String>,
    pub state: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub recovery_attempt: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub workspace_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub workspace_identity: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub workspace_purpose: Option<WorkspacePurpose>,
    pub tab_ids: Vec<String>,
}

/// Introspection snapshot of a workspace-less source settings attachment.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SourceSettingsAttachmentSnapshot {
    pub attachment_id: String,
    pub source_server_id: String,
    pub scope: String,
    pub has_workspace: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SessionState {
    Active,
    Recovering { attempt: u32 },
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct WorkspaceBinding {
    workspace_path: String,
    workspace_identity: String,
    workspace_purpose: Option<WorkspacePurpose>,
}

#[derive(Debug, Clone)]
struct ConnectionRecord {
    connection_id: String,
    key: String,
    target: RemoteTarget,
    transport: TransportConnection,
    session_ids: HashSet<String>,
    settings_attachment_ids: HashSet<String>,
    degraded: bool,
}

#[derive(Debug, Clone)]
struct SessionRecord {
    session_id: String,
    connection_id: String,
    owner_window: String,
    target: RemoteTarget,
    state: SessionState,
    workspace: Option<WorkspaceBinding>,
}

#[derive(Debug, Clone)]
struct PendingConnect {
    token: CancellationToken,
}

#[derive(Debug, Clone)]
struct SettingsAttachmentRecord {
    attachment_id: String,
    source_server_id: String,
    scope: String,
}

#[derive(Default)]
struct State {
    next_session_seq: u64,
    next_request_seq: u64,
    next_connection_seq: u64,
    next_subscription_seq: u64,
    connections: HashMap<String, ConnectionRecord>,
    sessions: HashMap<String, SessionRecord>,
    pending: HashMap<String, PendingConnect>,
    settings_attachments: HashMap<String, SettingsAttachmentRecord>,
    tab_bindings: HashMap<String, String>,
    logs: VecDeque<RemoteConnectionRuntimeLog>,
    log_listeners: HashMap<u64, LogSubscription>,
    closed_listeners: HashMap<u64, ClosedListener>,
    reconnected_listeners: HashMap<u64, ReconnectedListener>,
}

struct Inner {
    manager_id: u64,
    transport: Arc<dyn RemoteSessionTransport>,
    window_id: String,
    recovery_limit: u32,
    log_capacity: usize,
    now_ms: Clock,
    state: Mutex<State>,
}

impl Inner {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn now_ms(&self) -> i64 {
        (self.now_ms)()
    }

    fn push_log(&self, entry: RemoteConnectionRuntimeLog) {
        let listeners: Vec<LogListener> = {
            let mut state = self.lock();
            while state.logs.len() >= self.log_capacity {
                state.logs.pop_front();
            }
            state.logs.push_back(entry.clone());
            let mut listeners = Vec::new();
            for subscription in state.log_listeners.values_mut() {
                if subscription.buffering {
                    subscription.pending.push_back(entry.clone());
                } else {
                    listeners.push(Arc::clone(&subscription.handler));
                }
            }
            listeners
        };
        for listener in listeners {
            listener(&entry);
        }
    }

    fn subscribe_log(&self, handler: LogListener, replay: bool) -> u64 {
        let (id, snapshot) = {
            let mut state = self.lock();
            state.next_subscription_seq += 1;
            let id = state.next_subscription_seq;
            let snapshot = if replay {
                state.logs.iter().cloned().collect()
            } else {
                Vec::new()
            };
            state.log_listeners.insert(
                id,
                LogSubscription {
                    handler: Arc::clone(&handler),
                    buffering: replay,
                    pending: VecDeque::new(),
                },
            );
            (id, snapshot)
        };
        if !replay {
            return id;
        }
        for entry in &snapshot {
            if !self.is_log_subscribed(id) {
                return id;
            }
            handler(entry);
        }
        // Flush entries pushed while the snapshot was replaying, in order,
        // then hand off to live delivery atomically with respect to `push_log`.
        loop {
            let pending: Vec<RemoteConnectionRuntimeLog> = {
                let mut state = self.lock();
                let Some(subscription) = state.log_listeners.get_mut(&id) else {
                    return id;
                };
                if subscription.pending.is_empty() {
                    subscription.buffering = false;
                    return id;
                }
                subscription.pending.drain(..).collect()
            };
            for entry in &pending {
                if !self.is_log_subscribed(id) {
                    return id;
                }
                handler(entry);
            }
        }
    }

    fn is_log_subscribed(&self, id: u64) -> bool {
        self.lock().log_listeners.contains_key(&id)
    }

    fn emit_closed(&self, event: &RemoteSessionClosedEvent) {
        let listeners: Vec<ClosedListener> = {
            let state = self.lock();
            state.closed_listeners.values().cloned().collect()
        };
        for listener in listeners {
            listener(event);
        }
    }

    fn emit_reconnected(&self, event: &RemoteSessionReconnectedEvent) {
        let listeners: Vec<ReconnectedListener> = {
            let state = self.lock();
            state.reconnected_listeners.values().cloned().collect()
        };
        for listener in listeners {
            listener(event);
        }
    }
}

impl Drop for Inner {
    fn drop(&mut self) {
        let state = self
            .state
            .get_mut()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let sessions = state.sessions.len();
        let connections = state.connections.len();
        let attachments = state.settings_attachments.len();
        if sessions > 0 || connections > 0 || attachments > 0 {
            tracing::warn!(
                "RemoteSessionManager dropped with {sessions} active session(s), {connections} connection(s) and {attachments} settings attachment(s); call shutdown() to release resources"
            );
        }
    }
}

/// Removes a pending connect entry on every early return path.
struct PendingGuard {
    inner: Arc<Inner>,
    request_id: String,
    token_id: u64,
}

impl Drop for PendingGuard {
    fn drop(&mut self) {
        let mut state = self.inner.lock();
        let same_entry = state
            .pending
            .get(&self.request_id)
            .is_some_and(|pending| pending.token.id() == self.token_id);
        if same_entry {
            state.pending.remove(&self.request_id);
        }
    }
}

#[derive(Clone)]
pub struct RemoteSessionManager {
    inner: Arc<Inner>,
}

fn normalize_request_id(request_id: Option<String>) -> Option<String> {
    request_id
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
}

fn missing_bind_session_error(session_id: &str) -> RemoteSessionError {
    RemoteSessionError::new(format!("Remote workspace session not found: {session_id}"))
        .with_code(REMOTE_WORKSPACE_BIND_SESSION_MISSING)
        .with_retryable(true)
}

fn sanitize_plain(message: &str) -> String {
    sanitize_error_message(message, &[]).trim().to_owned()
}

impl RemoteSessionManager {
    pub fn new(options: RemoteSessionManagerOptions) -> Self {
        let window_id = options.window_id.trim();
        let window_id = if window_id.is_empty() {
            DEFAULT_WINDOW_ID.to_owned()
        } else {
            window_id.to_owned()
        };
        let inner = Inner {
            manager_id: NEXT_MANAGER_ID.fetch_add(1, Ordering::SeqCst),
            transport: options.transport,
            window_id,
            recovery_limit: options.recovery_limit,
            log_capacity: options.log_capacity.max(1),
            now_ms: options.now_ms,
            state: Mutex::new(State::default()),
        };
        Self {
            inner: Arc::new(inner),
        }
    }

    fn next_request_id(&self) -> String {
        let mut state = self.inner.lock();
        state.next_request_seq += 1;
        format!(
            "remote-request-{}-{}",
            self.inner.manager_id, state.next_request_seq
        )
    }

    fn push_log_line(
        &self,
        label: &str,
        request_id: Option<&str>,
        session_id: Option<&str>,
        level: RemoteLogLevel,
        source: &str,
        message: &str,
    ) {
        let message = sanitize_plain(message);
        if message.is_empty() {
            return;
        }
        let source = sanitize_plain(source);
        let source = if source.is_empty() {
            "remote-session".to_owned()
        } else {
            source
        };
        let entry = RemoteConnectionRuntimeLog {
            label: label.to_owned(),
            request_id: request_id.map(ToOwned::to_owned),
            session_id: session_id.map(ToOwned::to_owned),
            level,
            source,
            message,
            timestamp: format_iso8601_utc(self.inner.now_ms()),
        };
        self.inner.push_log(entry);
    }

    fn transport_log_sink(
        &self,
        label: String,
        request_id: String,
        session_id: Option<String>,
        secrets: Vec<String>,
    ) -> TransportLogSink {
        let inner = Arc::clone(&self.inner);
        Arc::new(move |event: TransportLogEvent| {
            let level = match event.level.as_deref() {
                Some("warn") => RemoteLogLevel::Warn,
                Some("error") => RemoteLogLevel::Error,
                _ => RemoteLogLevel::Info,
            };
            let phase = sanitize_error_message(&event.phase, &secrets);
            let source = phase.trim();
            let source = if source.is_empty() {
                "transport".to_owned()
            } else {
                source.to_owned()
            };
            let message = sanitize_error_message(&event.message, &secrets);
            let message = message.trim();
            if message.is_empty() {
                return;
            }
            inner.push_log(RemoteConnectionRuntimeLog {
                label: label.clone(),
                request_id: Some(request_id.clone()),
                session_id: session_id.clone(),
                level,
                source,
                message: message.to_owned(),
                timestamp: format_iso8601_utc(inner.now_ms()),
            });
        })
    }

    // ── connectRemote ───────────────────────────────────────────────────────

    /// Parses the TS contract payload and connects; invalid input is reported
    /// as a structured failure (never panics or fabricates success).
    pub async fn connect_remote_json(
        &self,
        target: &Json,
        request_id: Option<String>,
        context: Option<&Json>,
    ) -> ConnectRemoteResult {
        let request_id = normalize_request_id(request_id);
        let parsed_target = match RemoteTargetInput::from_json(target) {
            Ok(parsed) => parsed,
            Err(error) => {
                let message = format!("Invalid remote target: {}", sanitize_plain(&error.message));
                self.push_log_line(
                    "remote-target",
                    request_id.as_deref(),
                    None,
                    RemoteLogLevel::Error,
                    "connect",
                    &message,
                );
                return ConnectRemoteResult::failure(
                    message,
                    Some(REMOTE_CONNECTION_UNKNOWN.to_owned()),
                    Some(false),
                );
            }
        };
        let parsed_context = match ConnectRemoteContext::from_json(context) {
            Ok(parsed) => parsed,
            Err(error) => {
                let message = format!(
                    "Invalid connect context: {}",
                    sanitize_plain(&error.message)
                );
                self.push_log_line(
                    "remote-target",
                    request_id.as_deref(),
                    None,
                    RemoteLogLevel::Error,
                    "connect",
                    &message,
                );
                return ConnectRemoteResult::failure(
                    message,
                    Some(REMOTE_CONNECTION_UNKNOWN.to_owned()),
                    Some(false),
                );
            }
        };
        self.connect_remote(parsed_target, request_id, Some(parsed_context))
            .await
    }

    pub async fn connect_remote(
        &self,
        options: RemoteTargetInput,
        request_id: Option<String>,
        context: Option<ConnectRemoteContext>,
    ) -> ConnectRemoteResult {
        let (target, secrets) = options.strip_secrets();
        let label = target.log_label();
        let context = context.unwrap_or_default();
        let secret_values = secrets.secret_values(&target);
        let request_id = normalize_request_id(request_id).unwrap_or_else(|| self.next_request_id());

        let token = {
            let mut state = self.inner.lock();
            if state.pending.contains_key(&request_id) {
                drop(state);
                let message =
                    format!("Remote connection request is already in progress: {request_id}");
                self.push_log_line(
                    &label,
                    Some(&request_id),
                    None,
                    RemoteLogLevel::Error,
                    "connect",
                    &message,
                );
                return ConnectRemoteResult::failure(
                    message,
                    Some(REMOTE_CONNECTION_UNKNOWN.to_owned()),
                    Some(false),
                );
            }
            state.next_request_seq += 1;
            let token = CancellationToken::new(state.next_request_seq);
            state.pending.insert(
                request_id.clone(),
                PendingConnect {
                    token: token.clone(),
                },
            );
            token
        };
        let _pending_guard = PendingGuard {
            inner: Arc::clone(&self.inner),
            request_id: request_id.clone(),
            token_id: token.id(),
        };
        self.push_log_line(
            &label,
            Some(&request_id),
            None,
            RemoteLogLevel::Info,
            "connect",
            "Checking the remote device",
        );

        if let Some(result) =
            self.try_reuse_connection(&target, &context, &request_id, &token, &label)
        {
            return result;
        }

        let transport_request = RemoteTransportConnectRequest {
            request_id: request_id.clone(),
            target: target.clone(),
            secrets,
            context: context.clone(),
            window_id: self.inner.window_id.clone(),
            cancellation: token.clone(),
        };
        let sink = self.transport_log_sink(
            label.clone(),
            request_id.clone(),
            None,
            secret_values.clone(),
        );
        let transport_context = TransportContext {
            signal: Some(token.signal()),
            on_log: Some(sink),
        };

        let outcome = self
            .inner
            .transport
            .connect(&transport_request, transport_context)
            .await;

        if token.is_cancelled() {
            if let Ok(connection) = outcome {
                if let Err(error) = self.inner.transport.close(&connection).await {
                    self.push_log_line(
                        &label,
                        Some(&request_id),
                        None,
                        RemoteLogLevel::Warn,
                        "connect",
                        &format!(
                            "Failed to close canceled connection: {}",
                            sanitize_plain(&error.message)
                        ),
                    );
                }
            }
            self.push_log_line(
                &label,
                Some(&request_id),
                None,
                RemoteLogLevel::Info,
                "connect",
                "Remote connection canceled",
            );
            return ConnectRemoteResult::failure(
                "Remote connection canceled",
                Some(REMOTE_CONNECTION_CANCELED.to_owned()),
                Some(true),
            );
        }

        let connection = match outcome {
            Ok(connection) => connection,
            Err(transport_error) => {
                return self.connect_failure_result(
                    transport_error,
                    &label,
                    &request_id,
                    &secret_values,
                );
            }
        };

        match self.register_connected_session(&connection, &target, &context, &request_id, &token) {
            Registration::Cancelled => {
                if let Err(error) = self.inner.transport.close(&connection).await {
                    self.push_log_line(
                        &label,
                        Some(&request_id),
                        None,
                        RemoteLogLevel::Warn,
                        "connect",
                        &format!(
                            "Failed to close canceled connection: {}",
                            sanitize_plain(&error.message)
                        ),
                    );
                }
                self.push_log_line(
                    &label,
                    Some(&request_id),
                    None,
                    RemoteLogLevel::Info,
                    "connect",
                    "Remote connection canceled",
                );
                ConnectRemoteResult::failure(
                    "Remote connection canceled",
                    Some(REMOTE_CONNECTION_CANCELED.to_owned()),
                    Some(true),
                )
            }
            Registration::Failed {
                error,
                stale_connection,
            } => {
                if let Some(stale) = stale_connection {
                    if let Err(close_error) = self.inner.transport.close(&stale).await {
                        self.push_log_line(
                            &label,
                            Some(&request_id),
                            None,
                            RemoteLogLevel::Warn,
                            "connect",
                            &format!(
                                "Failed to close unused connection: {}",
                                sanitize_plain(&close_error.message)
                            ),
                        );
                    }
                }
                self.failure_from_session_error(error, &label, Some(&request_id), &secret_values)
            }
            Registration::Created {
                session_id,
                reused,
                stale_connection,
                profile_id,
                resolved_wsl_target,
            } => {
                if let Some(stale) = stale_connection {
                    if let Err(error) = self.inner.transport.close(&stale).await {
                        self.push_log_line(
                            &label,
                            Some(&request_id),
                            Some(&session_id),
                            RemoteLogLevel::Warn,
                            "connect",
                            &format!(
                                "Failed to close duplicate connection: {}",
                                sanitize_plain(&error.message)
                            ),
                        );
                    }
                }
                self.push_log_line(
                    &label,
                    Some(&request_id),
                    Some(&session_id),
                    RemoteLogLevel::Info,
                    "connect",
                    "Remote connection ready",
                );
                ConnectRemoteResult {
                    success: true,
                    error: None,
                    reason_code: None,
                    retryable: None,
                    session_id: Some(session_id),
                    reused_connection_target: reused.then(|| target.clone()),
                    profile_id,
                    resolved_wsl_target,
                }
            }
        }
    }

    fn try_reuse_connection(
        &self,
        target: &RemoteTarget,
        context: &ConnectRemoteContext,
        request_id: &str,
        token: &CancellationToken,
        label: &str,
    ) -> Option<ConnectRemoteResult> {
        let key = target.connection_key();
        let mut state = self.inner.lock();
        if token.is_cancelled() {
            drop(state);
            self.push_log_line(
                label,
                Some(request_id),
                None,
                RemoteLogLevel::Info,
                "connect",
                "Remote connection canceled",
            );
            return Some(ConnectRemoteResult::failure(
                "Remote connection canceled",
                Some(REMOTE_CONNECTION_CANCELED.to_owned()),
                Some(true),
            ));
        }
        let existing = state
            .connections
            .values()
            .find(|connection| connection.key == key && !connection.degraded)
            .cloned()?;
        let session = match self.build_session(
            &mut state,
            &existing.connection_id,
            target,
            existing.transport.source_server_id.as_deref(),
            existing.transport.resolved_wsl_target.as_ref(),
            context,
        ) {
            Ok(session) => session,
            Err(error) => {
                drop(state);
                return Some(self.failure_from_session_error(error, label, Some(request_id), &[]));
            }
        };
        let session_id = session.session_id.clone();
        state.sessions.insert(session_id.clone(), session);
        if let Some(record) = state.connections.get_mut(&existing.connection_id) {
            record.session_ids.insert(session_id.clone());
        }
        state.pending.remove(request_id);
        let profile_id = existing.transport.profile_id.clone();
        let resolved_wsl_target = existing.transport.resolved_wsl_target.clone();
        drop(state);
        self.push_log_line(
            label,
            Some(request_id),
            Some(&session_id),
            RemoteLogLevel::Info,
            "connect",
            "Remote connection ready",
        );
        Some(ConnectRemoteResult {
            success: true,
            error: None,
            reason_code: None,
            retryable: None,
            session_id: Some(session_id),
            reused_connection_target: Some(target.clone()),
            profile_id,
            resolved_wsl_target,
        })
    }

    fn build_session(
        &self,
        state: &mut State,
        connection_id: &str,
        target: &RemoteTarget,
        source_server_id: Option<&str>,
        resolved_wsl: Option<&ResolvedWslTarget>,
        context: &ConnectRemoteContext,
    ) -> Result<SessionRecord, RemoteSessionError> {
        let workspace = match context
            .workspace_path
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            Some(path) => {
                let identity = match context
                    .workspace_identity
                    .as_deref()
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                {
                    Some(identity) => identity.to_owned(),
                    None => {
                        compute_workspace_identity(target, source_server_id, path, resolved_wsl)
                            .map_err(RemoteSessionError::from_service)?
                    }
                };
                Some(WorkspaceBinding {
                    workspace_path: path.to_owned(),
                    workspace_identity: identity,
                    workspace_purpose: None,
                })
            }
            None => None,
        };
        state.next_session_seq += 1;
        let session_id = format!(
            "remote-session-{}-{}",
            self.inner.manager_id, state.next_session_seq
        );
        Ok(SessionRecord {
            session_id,
            connection_id: connection_id.to_owned(),
            owner_window: self.inner.window_id.clone(),
            target: target.clone(),
            state: SessionState::Active,
            workspace,
        })
    }

    fn register_connected_session(
        &self,
        connection: &TransportConnection,
        target: &RemoteTarget,
        context: &ConnectRemoteContext,
        request_id: &str,
        token: &CancellationToken,
    ) -> Registration {
        let key = target.connection_key();
        let mut state = self.inner.lock();
        if token.is_cancelled() {
            return Registration::Cancelled;
        }
        let existing_id = state
            .connections
            .values()
            .find(|record| record.key == key && !record.degraded)
            .map(|record| record.connection_id.clone());

        if let Some(existing_id) = existing_id {
            let (source_server_id, resolved_wsl, profile_id) =
                match state.connections.get(&existing_id) {
                    Some(record) => (
                        record.transport.source_server_id.clone(),
                        record.transport.resolved_wsl_target.clone(),
                        record.transport.profile_id.clone(),
                    ),
                    None => (None, None, None),
                };
            let session = match self.build_session(
                &mut state,
                &existing_id,
                target,
                source_server_id.as_deref(),
                resolved_wsl.as_ref(),
                context,
            ) {
                Ok(session) => session,
                Err(error) => {
                    return Registration::Failed {
                        error,
                        stale_connection: Some(connection.clone()),
                    }
                }
            };
            let session_id = session.session_id.clone();
            state.sessions.insert(session_id.clone(), session);
            if let Some(record) = state.connections.get_mut(&existing_id) {
                record.session_ids.insert(session_id.clone());
            }
            state.pending.remove(request_id);
            return Registration::Created {
                session_id,
                reused: true,
                stale_connection: Some(connection.clone()),
                profile_id,
                resolved_wsl_target: resolved_wsl,
            };
        }

        let session = match self.build_session(
            &mut state,
            "",
            target,
            connection.source_server_id.as_deref(),
            connection.resolved_wsl_target.as_ref(),
            context,
        ) {
            Ok(session) => session,
            Err(error) => {
                return Registration::Failed {
                    error,
                    stale_connection: Some(connection.clone()),
                }
            }
        };
        state.next_connection_seq += 1;
        let connection_id = format!(
            "remote-connection-{}-{}",
            self.inner.manager_id, state.next_connection_seq
        );
        let mut session = session;
        session.connection_id = connection_id.clone();
        let session_id = session.session_id.clone();
        let mut session_ids = HashSet::new();
        session_ids.insert(session_id.clone());
        state.connections.insert(
            connection_id.clone(),
            ConnectionRecord {
                connection_id,
                key,
                target: target.clone(),
                transport: connection.clone(),
                session_ids,
                settings_attachment_ids: HashSet::new(),
                degraded: false,
            },
        );
        state.sessions.insert(session_id.clone(), session);
        state.pending.remove(request_id);
        Registration::Created {
            session_id,
            reused: false,
            stale_connection: None,
            profile_id: connection.profile_id.clone(),
            resolved_wsl_target: connection.resolved_wsl_target.clone(),
        }
    }

    fn failure_from_session_error(
        &self,
        error: RemoteSessionError,
        label: &str,
        request_id: Option<&str>,
        secrets: &[String],
    ) -> ConnectRemoteResult {
        let sanitized = sanitize_error_message(&error.message, secrets);
        let message = if sanitized.trim().is_empty() {
            "Remote connection failed".to_owned()
        } else {
            sanitized
        };
        let code = error
            .code
            .filter(|code| witcode_remote::codes::is_public_witcode_error_code(code))
            .unwrap_or_else(|| REMOTE_CONNECTION_UNKNOWN.to_owned());
        self.push_log_line(
            label,
            request_id,
            None,
            RemoteLogLevel::Error,
            "connect",
            &message,
        );
        ConnectRemoteResult::failure(message, Some(code), error.retryable)
    }

    fn failure_from_service_error(
        &self,
        error: ServiceError,
        label: &str,
        request_id: Option<&str>,
        secrets: &[String],
    ) -> ConnectRemoteResult {
        let failure = normalize_remote_connection_error(&error, None);
        let sanitized = sanitize_error_message(&failure.message, secrets);
        let message = if sanitized.trim().is_empty() {
            "Remote connection failed".to_owned()
        } else {
            sanitized
        };
        let retryable = error.retryable.or(failure.retryable);
        let level = match remote_connection_failure_log_level(&failure.code) {
            "info" => RemoteLogLevel::Info,
            "warn" => RemoteLogLevel::Warn,
            _ => RemoteLogLevel::Error,
        };
        self.push_log_line(label, request_id, None, level, "connect", &message);
        ConnectRemoteResult {
            success: false,
            error: Some(message),
            reason_code: Some(failure.code),
            retryable,
            session_id: None,
            reused_connection_target: None,
            profile_id: None,
            resolved_wsl_target: None,
        }
    }

    fn connect_failure_result(
        &self,
        transport_error: RemoteTransportError,
        label: &str,
        request_id: &str,
        secrets: &[String],
    ) -> ConnectRemoteResult {
        let RemoteTransportError {
            error,
            profile_id,
            resolved_wsl_target,
        } = transport_error;
        let mut result = self.failure_from_service_error(*error, label, Some(request_id), secrets);
        result.profile_id = profile_id;
        result.resolved_wsl_target = resolved_wsl_target;
        result
    }

    // ── cancelPendingRemoteConnection ───────────────────────────────────────

    /// Cancels pending connection attempts. Passing `None` cancels every
    /// in-flight attempt in this window. Never emits a close event.
    pub fn cancel_pending_remote_connection(&self, request_id: Option<&str>) {
        let state = self.inner.lock();
        let target = request_id.map(str::trim).filter(|value| !value.is_empty());
        match target {
            Some(request_id) => {
                if let Some(pending) = state.pending.get(request_id) {
                    pending.token.cancel();
                }
            }
            None => {
                for pending in state.pending.values() {
                    pending.token.cancel();
                }
            }
        }
    }

    // ── bindRemoteWorkspaceSessionContext ───────────────────────────────────

    pub fn bind_remote_workspace_session_context_json(
        &self,
        value: &Json,
    ) -> BindRemoteWorkspaceSessionContextIpcResult {
        match BindRemoteWorkspaceSessionContextRequest::from_json(value) {
            Ok(request) => self.bind_remote_workspace_session_context(request),
            Err(error) => {
                BindRemoteWorkspaceSessionContextIpcResult::failure(&RemoteSessionError {
                    message: sanitize_plain(&error.message),
                    code: None,
                    retryable: Some(false),
                })
            }
        }
    }

    pub fn bind_remote_workspace_session_context(
        &self,
        request: BindRemoteWorkspaceSessionContextRequest,
    ) -> BindRemoteWorkspaceSessionContextIpcResult {
        match self.try_bind_remote_workspace_session_context(request) {
            Ok(result) => BindRemoteWorkspaceSessionContextIpcResult::success(result),
            Err(error) => BindRemoteWorkspaceSessionContextIpcResult::failure(&error),
        }
    }

    fn try_bind_remote_workspace_session_context(
        &self,
        request: BindRemoteWorkspaceSessionContextRequest,
    ) -> Result<BindRemoteWorkspaceSessionContextResult, RemoteSessionError> {
        let session_id = request.remote_session_id.trim();
        if session_id.is_empty() {
            return Err(missing_bind_session_error(""));
        }
        let workspace_path = request.workspace_path.trim();
        if workspace_path.is_empty() {
            return Err(
                RemoteSessionError::new("workspacePath must be a non-empty string")
                    .with_retryable(false),
            );
        }
        let mut state = self.inner.lock();
        let Some(session) = state.sessions.get(session_id) else {
            return Err(missing_bind_session_error(session_id));
        };
        if session.owner_window != self.inner.window_id {
            return Err(missing_bind_session_error(session_id));
        }
        let connection = state.connections.get(&session.connection_id);
        let source_server_id =
            connection.and_then(|record| record.transport.source_server_id.clone());
        let resolved_wsl =
            connection.and_then(|record| record.transport.resolved_wsl_target.clone());
        let target = session.target.clone();
        let previous_bound = session
            .workspace
            .as_ref()
            .map(|binding| binding.workspace_identity.clone());
        let identity = compute_workspace_identity(
            &target,
            source_server_id.as_deref(),
            workspace_path,
            resolved_wsl.as_ref(),
        )
        .map_err(|error| {
            let sanitized = sanitize_plain(&error.message);
            let message = if sanitized.is_empty() {
                "Unable to resolve remote workspace identity".to_owned()
            } else {
                sanitized
            };
            RemoteSessionError::new(message).with_retryable(false)
        })?;
        let provided_identity = request
            .workspace_identity
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(ToOwned::to_owned);
        let previous_workspace_identity = previous_bound
            .or(provided_identity)
            .filter(|previous| previous != &identity);
        if let Some(session) = state.sessions.get_mut(session_id) {
            session.workspace = Some(WorkspaceBinding {
                workspace_path: workspace_path.to_owned(),
                workspace_identity: identity.clone(),
                workspace_purpose: request.workspace_purpose,
            });
        }
        Ok(BindRemoteWorkspaceSessionContextResult {
            source_server_id,
            remote_session_id: session_id.to_owned(),
            workspace_path: workspace_path.to_owned(),
            workspace_identity: identity,
            workspace_purpose: request.workspace_purpose,
            previous_workspace_identity,
        })
    }

    // ── disposeRemoteSession ────────────────────────────────────────────────

    /// Releases a logical session. Idempotent: unknown ids are a no-op. The
    /// underlying transport connection closes only when its last session is
    /// disposed; tab bindings and settings attachments are cleaned up. No
    /// session-close event is emitted for a user-initiated dispose.
    pub async fn dispose_remote_session(&self, session_id: &str) -> Result<(), RemoteSessionError> {
        let session_id = session_id.trim();
        if session_id.is_empty() {
            return Ok(());
        }
        let cleanup = {
            let mut state = self.inner.lock();
            let Some(session) = state.sessions.remove(session_id) else {
                return Ok(());
            };
            state.tab_bindings.retain(|_, bound| bound != session_id);
            let label = session.target.log_label();
            let connection_id = session.connection_id.clone();
            let connection_empty = match state.connections.get_mut(&connection_id) {
                Some(connection) => {
                    connection.session_ids.remove(session_id);
                    connection.session_ids.is_empty()
                }
                None => false,
            };
            let close_connection = if connection_empty {
                state.connections.remove(&connection_id).map(|connection| {
                    let mut attachments = Vec::new();
                    for attachment_id in &connection.settings_attachment_ids {
                        if let Some(record) = state.settings_attachments.remove(attachment_id) {
                            attachments.push(SourceSettingsAttachmentHandle {
                                attachment_id: record.attachment_id,
                            });
                        }
                    }
                    (connection.transport, attachments)
                })
            } else {
                None
            };
            DisposeCleanup {
                label,
                session_id: session_id.to_owned(),
                close_connection,
            }
        };
        self.push_log_line(
            &cleanup.label,
            None,
            Some(&cleanup.session_id),
            RemoteLogLevel::Info,
            "session",
            "Remote session disposed",
        );
        if let Some((connection, attachments)) = cleanup.close_connection {
            let mut first_error: Option<ServiceError> = None;
            for handle in &attachments {
                if let Err(error) = self
                    .inner
                    .transport
                    .release_settings_attachment(handle)
                    .await
                {
                    if first_error.is_none() {
                        first_error = Some(error);
                    }
                }
            }
            if let Err(error) = self.inner.transport.close(&connection).await {
                if first_error.is_none() {
                    first_error = Some(error);
                }
            }
            if let Some(error) = first_error {
                let message = sanitize_plain(&error.message);
                self.push_log_line(
                    &cleanup.label,
                    None,
                    Some(&cleanup.session_id),
                    RemoteLogLevel::Error,
                    "session",
                    &format!("Failed to release remote session resources: {message}"),
                );
                return Err(RemoteSessionError {
                    message: if message.is_empty() {
                        "Failed to release remote session resources".to_owned()
                    } else {
                        message
                    },
                    code: error.code,
                    retryable: error.retryable,
                });
            }
        }
        Ok(())
    }

    // ── shutdown ────────────────────────────────────────────────────────────

    /// Releases every logical session, settings attachment and transport
    /// connection owned by this manager. Idempotent; individual release or
    /// close failures are logged and do not stop the remaining cleanup.
    pub async fn shutdown(&self) {
        let (attachments, connections) = {
            let mut state = self.inner.lock();
            for pending in state.pending.values() {
                pending.token.cancel();
            }
            state.sessions.clear();
            state.tab_bindings.clear();
            let mut attachment_ids: Vec<String> =
                state.settings_attachments.keys().cloned().collect();
            attachment_ids.sort();
            state.settings_attachments.clear();
            let attachments = attachment_ids
                .into_iter()
                .map(|attachment_id| SourceSettingsAttachmentHandle { attachment_id })
                .collect::<Vec<_>>();
            let mut connections: Vec<(String, TransportConnection)> = state
                .connections
                .drain()
                .map(|(_, connection)| (connection.target.log_label(), connection.transport))
                .collect();
            connections.sort_by(|left, right| left.0.cmp(&right.0));
            (attachments, connections)
        };
        for handle in attachments {
            if let Err(error) = self
                .inner
                .transport
                .release_settings_attachment(&handle)
                .await
            {
                let sanitized = sanitize_plain(&error.message);
                let message = if sanitized.is_empty() {
                    "Failed to release source settings attachment during shutdown".to_owned()
                } else {
                    format!(
                        "Failed to release source settings attachment during shutdown: {sanitized}"
                    )
                };
                self.push_log_line(
                    "remote-session",
                    None,
                    None,
                    RemoteLogLevel::Warn,
                    "shutdown",
                    &message,
                );
            }
        }
        for (label, connection) in connections {
            if let Err(error) = self.inner.transport.close(&connection).await {
                let sanitized = sanitize_plain(&error.message);
                let message = if sanitized.is_empty() {
                    "Failed to close remote connection during shutdown".to_owned()
                } else {
                    format!("Failed to close remote connection during shutdown: {sanitized}")
                };
                self.push_log_line(
                    &label,
                    None,
                    None,
                    RemoteLogLevel::Warn,
                    "shutdown",
                    &message,
                );
            }
        }
    }

    // ── requestSourceSettingsAttachment ─────────────────────────────────────

    /// Requests a workspace-less configuration attachment for an online
    /// Source. Requires `desktopContinuous` + `websocketRpc` capabilities and
    /// a transport that actually opens attachments; unsupported cases return
    /// explicit errors and never fabricate an attachment id.
    pub async fn request_source_settings_attachment(
        &self,
        source_server_id: &str,
    ) -> Result<SourceSettingsAttachmentResult, RemoteSessionError> {
        let source_server_id = source_server_id.trim();
        if source_server_id.is_empty() {
            return Err(
                RemoteSessionError::new("sourceServerId must be a non-empty string")
                    .with_retryable(false),
            );
        }
        let (connection_id, connection, label) = {
            let state = self.inner.lock();
            let Some(connection) = state.connections.values().find(|connection| {
                !connection.degraded
                    && connection.transport.source_server_id.as_deref() == Some(source_server_id)
            }) else {
                return Err(RemoteSessionError::new(format!(
                    "Source Server is not connected: {source_server_id}"
                ))
                .with_code(SOURCE_SETTINGS_ATTACHMENT_UNAVAILABLE)
                .with_retryable(false));
            };
            if !connection
                .transport
                .capabilities
                .supports_source_settings_attachment()
            {
                return Err(RemoteSessionError::new(format!(
                    "Source Server {source_server_id} does not declare desktopContinuous and websocketRpc capabilities required for source settings attachments"
                ))
                .with_code(SOURCE_SETTINGS_ATTACHMENT_UNSUPPORTED)
                .with_retryable(false));
            }
            (
                connection.connection_id.clone(),
                connection.transport.clone(),
                connection.target.log_label(),
            )
        };
        let handle = match self
            .inner
            .transport
            .request_settings_attachment(&connection)
            .await
        {
            Ok(handle) => handle,
            Err(error) => {
                let sanitized = sanitize_plain(&error.message);
                let message = if sanitized.is_empty() {
                    "Failed to open source settings attachment".to_owned()
                } else {
                    sanitized
                };
                self.push_log_line(
                    &label,
                    None,
                    None,
                    RemoteLogLevel::Error,
                    "attachment",
                    &format!("Failed to open source settings attachment: {message}"),
                );
                return Err(RemoteSessionError {
                    message,
                    code: error.code,
                    retryable: error.retryable,
                });
            }
        };
        let Some(handle) = handle else {
            return Err(RemoteSessionError::new(format!(
                "Source Server {source_server_id} transport does not support source settings attachments"
            ))
            .with_code(SOURCE_SETTINGS_ATTACHMENT_UNAVAILABLE)
            .with_retryable(false));
        };
        if handle.attachment_id.trim().is_empty() {
            return Err(RemoteSessionError::new(
                "Source Server transport returned an empty attachment id",
            )
            .with_code(SOURCE_SETTINGS_ATTACHMENT_UNAVAILABLE)
            .with_retryable(false));
        }
        let registered = {
            let mut state = self.inner.lock();
            let still_live = state
                .connections
                .get(&connection_id)
                .is_some_and(|record| !record.degraded);
            if !still_live
                || state
                    .settings_attachments
                    .contains_key(&handle.attachment_id)
            {
                false
            } else {
                if let Some(record) = state.connections.get_mut(&connection_id) {
                    record
                        .settings_attachment_ids
                        .insert(handle.attachment_id.clone());
                }
                state.settings_attachments.insert(
                    handle.attachment_id.clone(),
                    SettingsAttachmentRecord {
                        attachment_id: handle.attachment_id.clone(),
                        source_server_id: source_server_id.to_owned(),
                        scope: SOURCE_SETTINGS_ATTACHMENT_SCOPE.to_owned(),
                    },
                );
                true
            }
        };
        if !registered {
            let _ = self
                .inner
                .transport
                .release_settings_attachment(&handle)
                .await;
            return Err(RemoteSessionError::new(
                "Source settings attachment could not be registered on a live connection",
            )
            .with_code(SOURCE_SETTINGS_ATTACHMENT_UNAVAILABLE)
            .with_retryable(true));
        }
        self.push_log_line(
            &label,
            None,
            None,
            RemoteLogLevel::Info,
            "attachment",
            "Source settings attachment opened",
        );
        Ok(SourceSettingsAttachmentResult {
            attachment_id: handle.attachment_id,
        })
    }

    // ── Transport monitor events ────────────────────────────────────────────

    /// Handles a `host-exit` report for a logical session. Returns the emitted
    /// `onRemoteSessionClosed` event (`None` when the session is unknown).
    pub async fn handle_host_exit(
        &self,
        session_id: &str,
        detail: HostExitDetail,
    ) -> Option<RemoteSessionClosedEvent> {
        let session_id = session_id.trim();
        if session_id.is_empty() {
            return None;
        }
        let (event, outcome) = {
            let mut state = self.inner.lock();
            let session = state.sessions.get(session_id).cloned()?;
            let label = session.target.log_label();
            let limit = self.inner.recovery_limit;
            let prior_attempt = match session.state {
                SessionState::Active => 0,
                SessionState::Recovering { attempt } => attempt,
            };
            let transport_recoverable = detail.recoverable.unwrap_or(true);
            let (
                recoverable,
                recovery_attempt,
                recovery_limit,
                recovery_budget_exhausted,
                reason_code,
                retryable,
            ) = if !transport_recoverable {
                (
                    false,
                    (prior_attempt > 0).then_some(prior_attempt),
                    (limit > 0).then_some(limit),
                    None,
                    normalized_reason_code(detail.reason_code.as_deref()),
                    detail.retryable,
                )
            } else {
                let next_attempt = prior_attempt.saturating_add(1);
                if limit > 0 && next_attempt <= limit {
                    (
                        true,
                        Some(next_attempt),
                        Some(limit),
                        None,
                        normalized_reason_code(detail.reason_code.as_deref()),
                        detail.retryable,
                    )
                } else {
                    (
                        false,
                        (prior_attempt > 0).then_some(prior_attempt),
                        Some(limit),
                        Some(true),
                        Some(REMOTE_RECOVERY_BUDGET_EXHAUSTED.to_owned()),
                        Some(detail.retryable.unwrap_or(true)),
                    )
                }
            };
            let error = detail
                .error
                .as_deref()
                .map(sanitize_plain)
                .filter(|value| !value.is_empty());
            let signal = detail
                .signal
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(ToOwned::to_owned);
            let event = RemoteSessionClosedEvent {
                session_id: session_id.to_owned(),
                reason: RemoteSessionClosedReason::HostExit,
                exit_code: detail.exit_code,
                signal,
                error,
                recoverable: Some(recoverable),
                recovery_attempt,
                recovery_limit,
                recovery_budget_exhausted,
                reason_code,
                retryable,
            };
            if let Some(connection) = state.connections.get_mut(&session.connection_id) {
                connection.degraded = true;
            }
            if recoverable {
                if let Some(record) = state.sessions.get_mut(session_id) {
                    record.state = SessionState::Recovering {
                        attempt: recovery_attempt.unwrap_or(1),
                    };
                }
                (
                    event,
                    HostExitOutcome {
                        label,
                        terminal: None,
                    },
                )
            } else {
                state.sessions.remove(session_id);
                state.tab_bindings.retain(|_, bound| bound != session_id);
                let connection_id = session.connection_id.clone();
                let connection_empty = match state.connections.get_mut(&connection_id) {
                    Some(connection) => {
                        connection.session_ids.remove(session_id);
                        connection.session_ids.is_empty()
                    }
                    None => false,
                };
                let terminal = if connection_empty {
                    state.connections.remove(&connection_id).map(|connection| {
                        let mut attachments = Vec::new();
                        for attachment_id in &connection.settings_attachment_ids {
                            if let Some(record) = state.settings_attachments.remove(attachment_id) {
                                attachments.push(SourceSettingsAttachmentHandle {
                                    attachment_id: record.attachment_id,
                                });
                            }
                        }
                        TerminalCleanup {
                            transport: connection.transport,
                            attachments,
                        }
                    })
                } else {
                    None
                };
                (event, HostExitOutcome { label, terminal })
            }
        };
        let recoverable = event.recoverable == Some(true);
        let message = if recoverable {
            "Remote session host exited; recovery scheduled"
        } else if event.recovery_budget_exhausted == Some(true) {
            "Remote session host exited; recovery budget exhausted"
        } else {
            "Remote session host exited"
        };
        self.push_log_line(
            &outcome.label,
            None,
            Some(&event.session_id),
            if recoverable {
                RemoteLogLevel::Warn
            } else {
                RemoteLogLevel::Error
            },
            "session",
            message,
        );
        if let Some(terminal) = outcome.terminal {
            for handle in &terminal.attachments {
                let _ = self
                    .inner
                    .transport
                    .release_settings_attachment(handle)
                    .await;
            }
            if let Err(error) = self.inner.transport.close(&terminal.transport).await {
                self.push_log_line(
                    &outcome.label,
                    None,
                    Some(&event.session_id),
                    RemoteLogLevel::Warn,
                    "session",
                    &format!(
                        "Failed to close exited session transport: {}",
                        sanitize_plain(&error.message)
                    ),
                );
            }
        }
        self.inner.emit_closed(&event);
        Some(event)
    }

    /// Rotates a logical session to a fresh `sessionId` after a transport
    /// auto-reconnect and emits `onRemoteSessionReconnected` for bound
    /// sessions. The owning connection's session set and tab bindings follow
    /// the new session id; foreign-window sessions are rejected.
    ///
    /// Every failure path hands a caller-provided `updated_connection` to
    /// `close_discarded_connection` so the established transport is never
    /// dropped without being closed, and replacing an existing connection's
    /// transport closes the previous transport outside the lock.
    pub fn handle_session_reconnected(
        &self,
        previous_session_id: &str,
        updated_connection: Option<TransportConnection>,
    ) -> Result<Option<RemoteSessionReconnectedEvent>, RemoteSessionError> {
        let previous = previous_session_id.trim();
        let mut updated_connection = updated_connection;
        let mut discarded_connection: Option<(TransportConnection, String)> = None;
        let mut replaced_connection: Option<(TransportConnection, String)> = None;
        let outcome: Result<
            (Option<RemoteSessionReconnectedEvent>, String, String),
            RemoteSessionError,
        > = 'locked: {
            if previous.is_empty() {
                if let Some(updated) = updated_connection.take() {
                    discarded_connection =
                        Some((updated, DISCARDED_CONNECTION_FALLBACK_LABEL.to_owned()));
                }
                break 'locked Err(RemoteSessionError::new(
                    "previousSessionId must be a non-empty string",
                )
                .with_retryable(false));
            }
            let mut state = self.inner.lock();
            let Some(existing) = state.sessions.get(previous) else {
                if let Some(updated) = updated_connection.take() {
                    discarded_connection =
                        Some((updated, DISCARDED_CONNECTION_FALLBACK_LABEL.to_owned()));
                }
                break 'locked Err(missing_bind_session_error(previous));
            };
            if existing.owner_window != self.inner.window_id {
                if let Some(updated) = updated_connection.take() {
                    discarded_connection =
                        Some((updated, DISCARDED_CONNECTION_FALLBACK_LABEL.to_owned()));
                }
                break 'locked Err(missing_bind_session_error(previous));
            }
            let connection_id = existing.connection_id.clone();
            let label = existing.target.log_label();
            if !state.connections.contains_key(&connection_id) {
                if let Some(updated) = updated_connection.take() {
                    discarded_connection = Some((updated, label));
                    break 'locked Err(RemoteSessionError::new(format!(
                        "Remote session connection not found: {previous}"
                    ))
                    .with_code(REMOTE_WORKSPACE_BIND_SESSION_MISSING)
                    .with_retryable(true));
                }
            }
            let Some(mut session) = state.sessions.remove(previous) else {
                if let Some(updated) = updated_connection.take() {
                    discarded_connection = Some((updated, label));
                }
                break 'locked Err(missing_bind_session_error(previous));
            };
            state.next_session_seq += 1;
            let new_id = format!(
                "remote-session-{}-{}",
                self.inner.manager_id, state.next_session_seq
            );
            session.session_id = new_id.clone();
            session.state = SessionState::Active;
            if let Some(connection) = state.connections.get_mut(&session.connection_id) {
                if let Some(updated) = updated_connection.take() {
                    let previous_transport = std::mem::replace(&mut connection.transport, updated);
                    replaced_connection = Some((previous_transport, label.clone()));
                }
                connection.session_ids.remove(previous);
                connection.session_ids.insert(new_id.clone());
                connection.degraded = false;
            } else if let Some(updated) = updated_connection.take() {
                discarded_connection = Some((updated, label.clone()));
            }
            for bound in state.tab_bindings.values_mut() {
                if bound == previous {
                    *bound = new_id.clone();
                }
            }
            let event = session
                .workspace
                .as_ref()
                .map(|workspace| RemoteSessionReconnectedEvent {
                    previous_session_id: previous.to_owned(),
                    session_id: new_id.clone(),
                    workspace_path: workspace.workspace_path.clone(),
                    workspace_identity: workspace.workspace_identity.clone(),
                });
            state.sessions.insert(new_id.clone(), session);
            Ok((event, label, new_id))
        };
        if let Some((connection, label)) = discarded_connection {
            self.close_discarded_connection(connection, &label);
        }
        if let Some((connection, label)) = replaced_connection {
            self.close_discarded_connection(connection, &label);
        }
        let (event, label, new_session_id) = outcome?;
        self.push_log_line(
            &label,
            None,
            Some(&new_session_id),
            RemoteLogLevel::Info,
            "session",
            "Remote session reconnected",
        );
        if let Some(event) = &event {
            self.inner.emit_reconnected(event);
        }
        Ok(event)
    }

    /// Closes a transport connection that cannot be handed back to a session
    /// (for example a reconnect report for a missing connection record). Close
    /// failures are logged (sanitized) and never block the caller.
    fn close_discarded_connection(&self, connection: TransportConnection, label: &str) {
        let inner = Arc::clone(&self.inner);
        let transport = Arc::clone(&self.inner.transport);
        let label = label.to_owned();
        let close_future = async move {
            if let Err(error) = transport.close(&connection).await {
                let sanitized = sanitize_plain(&error.message);
                let message = if sanitized.is_empty() {
                    "Failed to close unused remote connection".to_owned()
                } else {
                    format!("Failed to close unused remote connection: {sanitized}")
                };
                inner.push_log(RemoteConnectionRuntimeLog {
                    label,
                    request_id: None,
                    session_id: None,
                    level: RemoteLogLevel::Warn,
                    source: "session".to_owned(),
                    message,
                    timestamp: format_iso8601_utc(inner.now_ms()),
                });
            }
        };
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            runtime.spawn(close_future);
            return;
        }
        let spawned = std::thread::Builder::new()
            .name("witcode-remote-close".to_owned())
            .spawn(move || {
                match tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                {
                    Ok(runtime) => runtime.block_on(close_future),
                    Err(error) => tracing::warn!(
                        "Failed to start a runtime for closing an unused remote connection: {error}"
                    ),
                }
            });
        if let Err(error) = spawned {
            tracing::warn!(
                "Failed to spawn a task for closing an unused remote connection: {error}"
            );
        }
    }

    // ── Tab bindings ────────────────────────────────────────────────────────

    /// Records that a window tab is owned by `session_id`; dispose/reconnect
    /// keep these bindings consistent.
    pub fn bind_tab_to_session(
        &self,
        session_id: &str,
        tab_id: &str,
    ) -> Result<(), RemoteSessionError> {
        let session_id = session_id.trim();
        let tab_id = tab_id.trim();
        if session_id.is_empty() || tab_id.is_empty() {
            return Err(
                RemoteSessionError::new("sessionId and tabId must be non-empty strings")
                    .with_retryable(false),
            );
        }
        let mut state = self.inner.lock();
        let Some(session) = state.sessions.get(session_id) else {
            return Err(missing_bind_session_error(session_id));
        };
        if session.owner_window != self.inner.window_id {
            return Err(missing_bind_session_error(session_id));
        }
        state
            .tab_bindings
            .insert(tab_id.to_owned(), session_id.to_owned());
        Ok(())
    }

    pub fn unbind_tab(&self, tab_id: &str) -> Option<String> {
        self.inner.lock().tab_bindings.remove(tab_id.trim())
    }

    pub fn tab_bindings_for_session(&self, session_id: &str) -> Vec<String> {
        let state = self.inner.lock();
        let session_id = session_id.trim();
        let mut tabs: Vec<String> = state
            .tab_bindings
            .iter()
            .filter(|(_, bound)| bound.as_str() == session_id)
            .map(|(tab, _)| tab.clone())
            .collect();
        tabs.sort();
        tabs
    }

    pub fn session_id_for_tab(&self, tab_id: &str) -> Option<String> {
        self.inner.lock().tab_bindings.get(tab_id.trim()).cloned()
    }

    // ── Events / subscriptions ──────────────────────────────────────────────

    /// Subscribes to `onRemoteConnectionLog`; replaying the ring buffer
    /// (oldest → newest) before live entries arrive.
    pub fn subscribe_connection_log(&self, handler: LogListener) -> u64 {
        self.inner.subscribe_log(handler, true)
    }

    pub fn unsubscribe_connection_log(&self, subscription_id: u64) {
        self.inner.lock().log_listeners.remove(&subscription_id);
    }

    pub fn subscribe_session_closed(&self, handler: ClosedListener) -> u64 {
        let mut state = self.inner.lock();
        state.next_subscription_seq += 1;
        let id = state.next_subscription_seq;
        state.closed_listeners.insert(id, handler);
        id
    }

    pub fn unsubscribe_session_closed(&self, subscription_id: u64) {
        self.inner.lock().closed_listeners.remove(&subscription_id);
    }

    pub fn subscribe_session_reconnected(&self, handler: ReconnectedListener) -> u64 {
        let mut state = self.inner.lock();
        state.next_subscription_seq += 1;
        let id = state.next_subscription_seq;
        state.reconnected_listeners.insert(id, handler);
        id
    }

    pub fn unsubscribe_session_reconnected(&self, subscription_id: u64) {
        self.inner
            .lock()
            .reconnected_listeners
            .remove(&subscription_id);
    }

    /// Removes every log / session-closed / session-reconnected subscriber and returns how
    /// many were removed. Used by runtime teardown so event bridges are released promptly.
    pub fn clear_subscriptions(&self) -> usize {
        let mut state = self.inner.lock();
        let removed = state.log_listeners.len()
            + state.closed_listeners.len()
            + state.reconnected_listeners.len();
        state.log_listeners.clear();
        state.closed_listeners.clear();
        state.reconnected_listeners.clear();
        removed
    }

    pub fn subscription_count(&self) -> usize {
        let state = self.inner.lock();
        state.log_listeners.len() + state.closed_listeners.len() + state.reconnected_listeners.len()
    }

    // ── Introspection ───────────────────────────────────────────────────────

    pub fn connection_logs(&self) -> Vec<RemoteConnectionRuntimeLog> {
        self.inner.lock().logs.iter().cloned().collect()
    }

    pub fn pending_request_ids(&self) -> Vec<String> {
        let mut ids: Vec<String> = self.inner.lock().pending.keys().cloned().collect();
        ids.sort();
        ids
    }

    pub fn session_snapshot(&self, session_id: &str) -> Option<RemoteSessionSnapshot> {
        let state = self.inner.lock();
        let session = state.sessions.get(session_id.trim())?;
        Some(build_session_snapshot(&state, session))
    }

    pub fn session_snapshots(&self) -> Vec<RemoteSessionSnapshot> {
        let state = self.inner.lock();
        let mut snapshots: Vec<RemoteSessionSnapshot> = state
            .sessions
            .values()
            .map(|session| build_session_snapshot(&state, session))
            .collect();
        snapshots.sort_by(|left, right| left.session_id.cmp(&right.session_id));
        snapshots
    }

    pub fn settings_attachments(&self) -> Vec<SourceSettingsAttachmentSnapshot> {
        let state = self.inner.lock();
        let mut attachments: Vec<SourceSettingsAttachmentSnapshot> = state
            .settings_attachments
            .values()
            .map(|record| SourceSettingsAttachmentSnapshot {
                attachment_id: record.attachment_id.clone(),
                source_server_id: record.source_server_id.clone(),
                scope: record.scope.clone(),
                has_workspace: false,
            })
            .collect();
        attachments.sort_by(|left, right| left.attachment_id.cmp(&right.attachment_id));
        attachments
    }
}

struct DisposeCleanup {
    label: String,
    session_id: String,
    close_connection: Option<(TransportConnection, Vec<SourceSettingsAttachmentHandle>)>,
}

struct TerminalCleanup {
    transport: TransportConnection,
    attachments: Vec<SourceSettingsAttachmentHandle>,
}

struct HostExitOutcome {
    label: String,
    terminal: Option<TerminalCleanup>,
}

enum Registration {
    Cancelled,
    Failed {
        error: RemoteSessionError,
        stale_connection: Option<TransportConnection>,
    },
    Created {
        session_id: String,
        reused: bool,
        stale_connection: Option<TransportConnection>,
        profile_id: Option<String>,
        resolved_wsl_target: Option<ResolvedWslTarget>,
    },
}

fn normalized_reason_code(value: Option<&str>) -> Option<String> {
    value
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(ToOwned::to_owned)
}

fn build_session_snapshot(state: &State, session: &SessionRecord) -> RemoteSessionSnapshot {
    let connection = state.connections.get(&session.connection_id);
    let (state_name, recovery_attempt) = match session.state {
        SessionState::Active => ("active".to_owned(), None),
        SessionState::Recovering { attempt } => ("recovering".to_owned(), Some(attempt)),
    };
    let mut tab_ids: Vec<String> = state
        .tab_bindings
        .iter()
        .filter(|(_, bound)| bound.as_str() == session.session_id.as_str())
        .map(|(tab, _)| tab.clone())
        .collect();
    tab_ids.sort();
    RemoteSessionSnapshot {
        session_id: session.session_id.clone(),
        connection_id: session.connection_id.clone(),
        target: session.target.clone(),
        source_server_id: connection.and_then(|record| record.transport.source_server_id.clone()),
        profile_id: connection.and_then(|record| record.transport.profile_id.clone()),
        state: state_name,
        recovery_attempt,
        workspace_path: session
            .workspace
            .as_ref()
            .map(|binding| binding.workspace_path.clone()),
        workspace_identity: session
            .workspace
            .as_ref()
            .map(|binding| binding.workspace_identity.clone()),
        workspace_purpose: session
            .workspace
            .as_ref()
            .and_then(|binding| binding.workspace_purpose),
        tab_ids,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory::MemoryRemoteSessionTransport;

    #[test]
    fn sanitize_plain_redacts_and_trims() {
        assert!(sanitize_plain("password=abc token=xyz https://host").contains("[redacted]"));
        assert!(sanitize_plain("  ").is_empty());
        let random = sanitize_plain("close failed raw-secret-9f8e7d6c5b4a");
        assert!(!random.contains("raw-secret-9f8e7d6c5b4a"));
        assert!(random.contains("close failed"));
    }

    #[tokio::test]
    async fn reconnect_with_missing_connection_rejects_and_closes_updated_connection() {
        let transport = MemoryRemoteSessionTransport::new();
        let manager = RemoteSessionManager::new(RemoteSessionManagerOptions::new(Arc::new(
            transport.clone(),
        )));
        let connected = manager
            .connect_remote_json(
                &serde_json::json!({ "kind": "server", "url": "https://device.example" }),
                Some("req-missing-connection".to_owned()),
                None,
            )
            .await;
        assert!(connected.success);
        let session_id = connected.session_id.unwrap();
        {
            let mut state = manager.inner.lock();
            let connection_id = state
                .sessions
                .get(&session_id)
                .unwrap()
                .connection_id
                .clone();
            state.connections.remove(&connection_id);
        }
        let updated = TransportConnection {
            transport_handle: "reconnect-orphan-handle".to_owned(),
            backend: crate::transport::TransportBackend::ServerEndpoint,
            source_server_id: Some("srv-orphan".to_owned()),
            profile_id: None,
            resolved_wsl_target: None,
            server_version: None,
            capabilities: crate::types::ServerCapabilities::default(),
        };
        let error = manager
            .handle_session_reconnected(&session_id, Some(updated))
            .unwrap_err();
        assert!(error.message.contains("connection not found"));
        assert_eq!(
            error.code.as_deref(),
            Some(REMOTE_WORKSPACE_BIND_SESSION_MISSING)
        );
        // The logical session is preserved when the reconnect is rejected.
        assert!(manager.session_snapshot(&session_id).is_some());
        // The orphaned reconnect handle is closed instead of being dropped.
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        let mut closed = false;
        while tokio::time::Instant::now() < deadline {
            if transport
                .closed_handles()
                .iter()
                .any(|handle| handle == "reconnect-orphan-handle")
            {
                closed = true;
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        assert!(closed, "orphaned updated connection handle must be closed");
    }

    #[tokio::test]
    async fn reconnect_rejects_session_owned_by_another_window() {
        let transport = MemoryRemoteSessionTransport::new();
        let manager = RemoteSessionManager::new(RemoteSessionManagerOptions::new(Arc::new(
            transport.clone(),
        )));
        let connected = manager
            .connect_remote_json(
                &serde_json::json!({ "kind": "server", "url": "https://device.example" }),
                Some("req-owner".to_owned()),
                None,
            )
            .await;
        let session_id = connected.session_id.unwrap();
        {
            let mut state = manager.inner.lock();
            state.sessions.get_mut(&session_id).unwrap().owner_window = "other-window".to_owned();
        }
        let error = manager
            .handle_session_reconnected(&session_id, None)
            .unwrap_err();
        assert_eq!(
            error.code.as_deref(),
            Some(REMOTE_WORKSPACE_BIND_SESSION_MISSING)
        );
        assert!(manager.session_snapshot(&session_id).is_some());
        assert!(transport.closed_handles().is_empty());
    }

    #[tokio::test]
    async fn reconnect_rejects_foreign_window_session_and_closes_updated_connection() {
        let transport = MemoryRemoteSessionTransport::new();
        let manager = RemoteSessionManager::new(RemoteSessionManagerOptions::new(Arc::new(
            transport.clone(),
        )));
        let connected = manager
            .connect_remote_json(
                &serde_json::json!({ "kind": "server", "url": "https://device.example" }),
                Some("req-foreign-reconnect".to_owned()),
                None,
            )
            .await;
        let session_id = connected.session_id.unwrap();
        {
            let mut state = manager.inner.lock();
            state.sessions.get_mut(&session_id).unwrap().owner_window = "other-window".to_owned();
        }
        let updated = TransportConnection {
            transport_handle: "reconnect-foreign-window-handle".to_owned(),
            backend: crate::transport::TransportBackend::ServerEndpoint,
            source_server_id: Some("srv-foreign".to_owned()),
            profile_id: None,
            resolved_wsl_target: None,
            server_version: None,
            capabilities: crate::types::ServerCapabilities::default(),
        };
        let error = manager
            .handle_session_reconnected(&session_id, Some(updated))
            .unwrap_err();
        assert_eq!(
            error.code.as_deref(),
            Some(REMOTE_WORKSPACE_BIND_SESSION_MISSING)
        );
        assert!(manager.session_snapshot(&session_id).is_some());
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        while tokio::time::Instant::now() < deadline
            && !transport
                .closed_handles()
                .iter()
                .any(|handle| handle == "reconnect-foreign-window-handle")
        {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        assert_eq!(
            transport.closed_handles(),
            vec!["reconnect-foreign-window-handle".to_owned()]
        );
    }
}
