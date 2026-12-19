//! P2a L2 app payload handling, renderer response bridge and workspace-list push.
//!
//! Deserialization happens before any lock is taken and every accepted request is re-built from
//! explicit whitelisted fields; nothing from an inbound payload is echoed back except validated
//! contract fields. The pending renderer table is guarded by an independent short-lived lock that
//! is never nested with the lifecycle, controller, status-publish or event-emitter locks, and no
//! frame is sent while a lock is held.
//!
//! Security boundaries (design S11/S12):
//! - Only whitelisted platform methods are accepted and mapped onto host capabilities without
//!   arbitrary paths, commands or file writes.
//! - Renderer responses are accepted only for the two Web remote control events, only while a
//!   matching pending request is live, and are consumed exactly once.
//! - Every emitted payload is re-built from validated fields and checked against a size budget.

use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{json, Map, Value};
use witcode_web_remote::{ConnectionId, ServerError, ServerEvent};

use crate::platform::{files, mcp, remote_env};

use super::{
    lock, mcp_readonly, rpc_bridge, sanitize_error_text, WebRemoteShared, MAX_REQUEST_ID_CHARS,
    MAX_WORKSPACE_PATH_CHARS, UNSUPPORTED_PAYLOAD_ERROR,
    WEB_REMOTE_CONTROL_RECONNECT_WORKSPACE_EVENT, WEB_REMOTE_CONTROL_RENDERER_ACTION_EVENT,
};

/// Contract default for `workspace-reconnect-request` renderer round-trips (120 seconds).
pub const WEB_REMOTE_CONTROL_WORKSPACE_RECONNECT_TIMEOUT_MS: u64 = 120_000;
/// Contract default for renderer action round-trips (30 seconds).
pub const WEB_REMOTE_CONTROL_RENDERER_ACTION_TIMEOUT_MS: u64 = 30_000;
/// Maximum concurrently pending renderer requests.
pub const DEFAULT_MAX_PENDING_RENDERER_REQUESTS: usize = 64;
/// Conservative serialized response byte budget (the loopback frame cap defaults to 512 KiB).
pub const DEFAULT_MAX_APP_RESPONSE_BYTES: usize = 256 * 1024;

const MAX_TASK_ID_CHARS: usize = 512;
const MAX_WORKSPACE_NAME_CHARS: usize = 255;
const MAX_RENDERER_ID_CHARS: usize = 512;
const MAX_PLATFORM_METHOD_CHARS: usize = 128;
const MAX_TERMINAL_CLIENT_SESSION_ID_CHARS: usize = 256;
const MAX_INFLIGHT_PLATFORM_REQUESTS: usize = 8;

const ERROR_DESKTOP_RENDERER_UNAVAILABLE: &str = "desktop renderer is unavailable";
const ERROR_RENDERER_ACTION_TIMED_OUT: &str = "renderer action timed out";
const ERROR_RECONNECT_TIMED_OUT: &str = "workspace reconnect timed out";
const ERROR_INVALID_RENDERER_RESPONSE: &str = "renderer returned an invalid response";
const ERROR_RESPONSE_TOO_LARGE: &str = "web remote control response exceeds the payload limit";
const ERROR_INVALID_PLATFORM_REQUEST: &str = "invalid platform-request payload";
const ERROR_UNSUPPORTED_PLATFORM_METHOD: &str = "unsupported platform method";
const ERROR_PLATFORM_NOT_AVAILABLE: &str = "platform method is not available in this build";
const ERROR_PLATFORM_PAYLOAD_TOO_LARGE: &str = "platform response exceeds the payload limit";
const ERROR_ATTACHMENT_QUOTA_EXCEEDED: &str = "temporary attachment quota exceeded";
/// Returned when a request raced teardown (stop/auth-loss generation bump).
pub(super) const ERROR_TEARDOWN_IN_PROGRESS: &str = "web remote control session is stopping";
const ERROR_TOO_MANY_PLATFORM_REQUESTS: &str = "too many platform requests in flight";
const ERROR_PLATFORM_SPAWN_FAILED: &str = "failed to start platform task";

/// Remote `createTempTextAttachment` per-session quota (window starts at the first request).
pub(super) const ATTACHMENT_QUOTA_WINDOW: Duration = Duration::from_secs(60);
pub(super) const MAX_REMOTE_ATTACHMENTS_PER_WINDOW: usize = 32;
pub(super) const MAX_REMOTE_ATTACHMENT_BYTES: usize = 32 * 1024 * 1024;
/// Chosen so the final `<name>-<8hex>.txt` component stays well below filesystem limits.
const MAX_REMOTE_ATTACHMENT_FILENAME_CHARS: usize = 96;
/// UTF-8 byte budget for the sanitized name; leaves room for the `-<8hex>.txt` suffix (and a
/// reserved-name `_` prefix) within the common 255-byte component limit for CJK names.
const MAX_REMOTE_ATTACHMENT_FILENAME_BYTES: usize = 240;
/// Total exclusive-create attempts on collision (initial attempt + 2 retries).
const MAX_REMOTE_ATTACHMENT_CREATE_ATTEMPTS: usize = 3;

/// Timeouts and limits for renderer request round-trips (injectable for tests).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingConfig {
    pub reconnect_timeout: Duration,
    pub renderer_action_timeout: Duration,
    pub max_pending: usize,
    pub max_response_bytes: usize,
}

impl Default for PendingConfig {
    fn default() -> Self {
        Self {
            reconnect_timeout: Duration::from_millis(
                WEB_REMOTE_CONTROL_WORKSPACE_RECONNECT_TIMEOUT_MS,
            ),
            renderer_action_timeout: Duration::from_millis(
                WEB_REMOTE_CONTROL_RENDERER_ACTION_TIMEOUT_MS,
            ),
            max_pending: DEFAULT_MAX_PENDING_RENDERER_REQUESTS,
            max_response_bytes: DEFAULT_MAX_APP_RESPONSE_BYTES,
        }
    }
}

/// Host platform capability executor `(method, validated_args) -> result`. Production uses the
/// default implementation; tests may inject a deterministic executor without touching the host.
pub type WebRemotePlatformExecutor =
    Arc<dyn Fn(&str, &Value) -> Result<Value, String> + Send + Sync>;

/// Pending renderer round-trip kind and the validated request fields needed to rebuild a failure
/// or success response without trusting the renderer result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum PendingKind {
    Reconnect { workspace_key: String },
    RendererAction(RendererActionPending),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum RendererActionPending {
    WorkspaceCreate,
    TaskPin { task_id: String, pinned: bool },
    TaskArchive { task_id: String, archived: bool },
}

pub(super) struct PendingRendererRequest {
    pub(super) kind: PendingKind,
    pub(super) connection_id: ConnectionId,
    pub(super) generation: u64,
    pub(super) deadline: Instant,
    /// Dropping the table entry wakes the timeout thread immediately (channel disconnect).
    _cancel: Sender<()>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ActiveTerminal {
    generation: u64,
    connection_id: ConnectionId,
}

#[derive(Default)]
pub(super) struct PendingBridge {
    entries: HashMap<String, PendingRendererRequest>,
    active_terminal: Option<ActiveTerminal>,
}

#[cfg(test)]
impl PendingBridge {
    pub(super) fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub(super) fn active_terminal_info(&self) -> Option<(u64, ConnectionId)> {
        self.active_terminal
            .map(|active| (active.generation, active.connection_id))
    }

    pub(super) fn contains(&self, request_id: &str) -> bool {
        self.entries.contains_key(request_id)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PendingEventKind {
    Reconnect,
    RendererAction,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TaskAction {
    Pin,
    Archive,
}

struct PlatformInflightGuard {
    shared: Arc<WebRemoteShared>,
}

impl PlatformInflightGuard {
    fn try_acquire(shared: &Arc<WebRemoteShared>) -> Option<Self> {
        let mut current = shared.platform_inflight.load(Ordering::SeqCst);
        loop {
            if current >= MAX_INFLIGHT_PLATFORM_REQUESTS {
                return None;
            }
            match shared.platform_inflight.compare_exchange_weak(
                current,
                current + 1,
                Ordering::SeqCst,
                Ordering::SeqCst,
            ) {
                Ok(_) => {
                    return Some(Self {
                        shared: Arc::clone(shared),
                    })
                }
                Err(observed) => current = observed,
            }
        }
    }
}

impl Drop for PlatformInflightGuard {
    fn drop(&mut self) {
        self.shared.platform_inflight.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Upper bound teardown waits for already-admitted platform executors to finish. Above the
/// slowest platform probe (Docker/WSL commands time out at 8s) yet bounded so stop/auth-loss
/// cannot hang forever on a wedged capability call.
pub(super) const TEARDOWN_EXECUTOR_WAIT: Duration = Duration::from_secs(10);

/// Tracks one platform worker admitted to run its executor.
struct ExecutorInflightGuard {
    shared: Arc<WebRemoteShared>,
}

impl Drop for ExecutorInflightGuard {
    fn drop(&mut self) {
        let mut count = lock(&self.shared.executor_inflight);
        *count = count.saturating_sub(1);
        if *count == 0 {
            self.shared.executor_drained.notify_all();
        }
    }
}

/// Must be called while holding `event_dispatch_gate` after the generation check, so teardown
/// either observes this worker before bumping or the worker observes the new generation.
fn begin_executor_inflight(shared: &Arc<WebRemoteShared>) -> ExecutorInflightGuard {
    let mut count = lock(&shared.executor_inflight);
    *count = count.saturating_add(1);
    ExecutorInflightGuard {
        shared: Arc::clone(shared),
    }
}

/// Bounded wait for admitted platform executors to drain after a teardown generation bump.
pub(super) fn wait_for_inflight_executors(shared: &WebRemoteShared, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    let mut count = lock(&shared.executor_inflight);
    while *count > 0 {
        let now = Instant::now();
        if now >= deadline {
            eprintln!(
                "witcode: web remote control teardown timed out waiting for {} in-flight platform request(s)",
                *count
            );
            return;
        }
        let (guard, _) = shared
            .executor_drained
            .wait_timeout(count, deadline.saturating_duration_since(now))
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        count = guard;
    }
}

// ---------------------------------------------------------------------------
// Event entry points (called by WebRemoteHandler)
// ---------------------------------------------------------------------------

/// Handles one server event, dropping stale generations before touching any state.
pub(super) fn handle_event(
    shared: &Arc<WebRemoteShared>,
    generation: u64,
    event: ServerEvent,
) -> Option<Value> {
    if shared.generation.load(Ordering::SeqCst) != generation {
        return None;
    }
    match event {
        ServerEvent::TerminalConnected { connection_id, .. } => {
            on_terminal_connected(shared, generation, connection_id);
            // R1 already drove the controller to `Active`; publish the live status.
            shared.publish_status_if_changed(Some(generation));
            None
        }
        ServerEvent::TerminalDisconnected { connection_id, .. } => {
            on_terminal_disconnected(shared, generation, connection_id);
            // R1 already drove the controller back to `Running`; publish the live status.
            shared.publish_status_if_changed(Some(generation));
            None
        }
        ServerEvent::TerminalData {
            connection_id,
            payload,
            ..
        } => handle_terminal_data(shared, generation, connection_id, &payload),
    }
}

fn on_terminal_connected(
    shared: &Arc<WebRemoteShared>,
    generation: u64,
    connection_id: ConnectionId,
) {
    let _dispatch = lock(&shared.event_dispatch_gate);
    if shared.generation.load(Ordering::SeqCst) != generation {
        return;
    }
    let stale: Vec<PendingRendererRequest> = {
        let mut bridge = lock(&shared.pending_bridge);
        bridge.active_terminal = Some(ActiveTerminal {
            generation,
            connection_id,
        });
        let stale_keys: Vec<String> = bridge
            .entries
            .iter()
            .filter(|(_, entry)| {
                entry.generation != generation || entry.connection_id != connection_id
            })
            .map(|(key, _)| key.clone())
            .collect();
        let mut removed = Vec::new();
        for key in stale_keys {
            if let Some(entry) = bridge.entries.remove(&key) {
                removed.push(entry);
            }
        }
        removed
    };
    // Dropping the entries cancels their timeout threads; old connections are already gone.
    drop(stale);
    rpc_bridge::clear_stale_bridges(shared, connection_id);
}

fn on_terminal_disconnected(
    shared: &Arc<WebRemoteShared>,
    generation: u64,
    connection_id: ConnectionId,
) {
    let _dispatch = lock(&shared.event_dispatch_gate);
    if shared.generation.load(Ordering::SeqCst) != generation {
        return;
    }
    let _removed: Vec<PendingRendererRequest> = {
        let mut bridge = lock(&shared.pending_bridge);
        if bridge.active_terminal.is_some_and(|active| {
            active.generation == generation && active.connection_id == connection_id
        }) {
            bridge.active_terminal = None;
        }
        let keys: Vec<String> = bridge
            .entries
            .iter()
            .filter(|(_, entry)| entry.connection_id == connection_id)
            .map(|(key, _)| key.clone())
            .collect();
        let mut removed = Vec::new();
        for key in keys {
            if let Some(entry) = bridge.entries.remove(&key) {
                removed.push(entry);
            }
        }
        removed
    };
    // The terminal is gone and its timers are cancelled; nothing is sent on the closed socket.
    rpc_bridge::clear_connection_bridges(shared, connection_id);
}

/// Clears every pending request, the active-terminal record and all raw RPC bridges after a
/// generation bump or stop.
pub(super) fn clear_pending_for_teardown(shared: &WebRemoteShared) {
    {
        let mut bridge = lock(&shared.pending_bridge);
        bridge.entries.clear();
        bridge.active_terminal = None;
    }
    rpc_bridge::clear_all_bridges(shared);
}

// ---------------------------------------------------------------------------
// Workspace list push
// ---------------------------------------------------------------------------

/// Pushes `workspace-list-updated` to the current active authenticated terminal when its
/// generation matches; does nothing when no terminal is connected.
pub(super) fn push_workspace_list_updated(shared: &Arc<WebRemoteShared>, targets: &[Value]) {
    let generation = shared.generation.load(Ordering::SeqCst);
    let connection_id = {
        let bridge = lock(&shared.pending_bridge);
        match bridge.active_terminal {
            Some(active) if active.generation == generation => active.connection_id,
            _ => return,
        }
    };
    let result = workspace_list_result(shared, targets);
    let payload = json!({
        "witcode_type": "workspace-list-updated",
        "result": result,
    });
    let payload = apply_response_budget(shared, payload, None);
    shared.send_data_for_generation(generation, connection_id, payload);
}

// ---------------------------------------------------------------------------
// Inbound terminal payload dispatch
// ---------------------------------------------------------------------------

pub(super) fn handle_terminal_data(
    shared: &Arc<WebRemoteShared>,
    generation: u64,
    connection_id: ConnectionId,
    payload: &Value,
) -> Option<Value> {
    let object = payload.as_object()?;
    let witcode_type = object.get("witcode_type").and_then(Value::as_str)?;
    if matches!(witcode_type, "rpc-frame" | "rpc-frame-ack") {
        return rpc_bridge::handle_rpc_payload(shared, generation, connection_id, payload);
    }
    let is_request = witcode_type.ends_with("-request") || witcode_type == "workspace-bridge-open";
    if !is_request {
        return None;
    }
    let request_id = usable_request_id(object)?;
    match witcode_type {
        "bootstrap-request" => Some(handle_bootstrap(shared, object, request_id)),
        "workspace-list-request" => Some(handle_workspace_list(shared, object, request_id)),
        "workspace-reconnect-request" => {
            handle_workspace_reconnect(shared, generation, connection_id, object, request_id)
        }
        "workspace-create-request" => {
            handle_workspace_create(shared, generation, connection_id, object, request_id)
        }
        "task-pin-request" => handle_task_action(
            shared,
            generation,
            connection_id,
            object,
            request_id,
            TaskAction::Pin,
        ),
        "task-archive-request" => handle_task_action(
            shared,
            generation,
            connection_id,
            object,
            request_id,
            TaskAction::Archive,
        ),
        "platform-request" => {
            handle_platform_request(shared, generation, connection_id, object, request_id)
        }
        "workspace-bridge-open" | "future-request" => Some(budgeted_failure(
            shared,
            unsupported_payload_error(request_id),
        )),
        other if other.ends_with("-request") => Some(budgeted_failure(
            shared,
            unsupported_payload_error(request_id),
        )),
        _ => None,
    }
}

fn usable_request_id(object: &Map<String, Value>) -> Option<&str> {
    let request_id = object.get("requestId").and_then(Value::as_str)?;
    if request_id.trim().is_empty() || request_id.chars().count() > MAX_REQUEST_ID_CHARS {
        return None;
    }
    Some(request_id)
}

fn has_unknown_fields(object: &Map<String, Value>, allowed: &[&str]) -> bool {
    object.keys().any(|key| !allowed.contains(&key.as_str()))
}

fn unsupported_payload_error(request_id: &str) -> Value {
    json!({
        "witcode_type": "app-error",
        "requestId": request_id,
        "reason": "unsupported-action",
        "error": UNSUPPORTED_PAYLOAD_ERROR,
    })
}

fn app_error(request_id: Option<&str>, reason: &str, error: &str) -> Value {
    let mut map = Map::new();
    map.insert("witcode_type".to_owned(), json!("app-error"));
    if let Some(request_id) = request_id {
        map.insert("requestId".to_owned(), json!(request_id));
    }
    map.insert("reason".to_owned(), json!(reason));
    map.insert("error".to_owned(), json!(error));
    Value::Object(map)
}

fn invalid_request_error(shared: &WebRemoteShared, request_id: &str, witcode_type: &str) -> Value {
    let error = format!("invalid {witcode_type} payload");
    apply_response_budget(
        shared,
        app_error(Some(request_id), "unsupported-action", &error),
        Some(request_id),
    )
}

// ---------------------------------------------------------------------------
// bootstrap-request / workspace-list-request
// ---------------------------------------------------------------------------

fn handle_bootstrap(
    shared: &WebRemoteShared,
    object: &Map<String, Value>,
    request_id: &str,
) -> Value {
    const ALLOWED: [&str; 3] = ["witcode_type", "requestId", "terminalClientSessionId"];
    if has_unknown_fields(object, &ALLOWED)
        || !valid_optional_terminal_client_session_id(object.get("terminalClientSessionId"))
    {
        return invalid_request_error(shared, request_id, "bootstrap-request");
    }
    let targets = shared.workspace_targets_snapshot();
    let status = shared.live_status_json();
    let session_unavailable = || {
        apply_response_budget(
            shared,
            app_error(
                Some(request_id),
                "unexpected-error",
                "web remote control session is unavailable",
            ),
            Some(request_id),
        )
    };
    let status_kind = status.get("status").and_then(Value::as_str);
    if !matches!(status_kind, Some("running" | "active")) {
        return session_unavailable();
    }
    let Some(window_control_session_id) = status
        .get("windowControlSessionId")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
    else {
        return session_unavailable();
    };
    let Some(active_workspace_key) = session_workspace_key(&status) else {
        return session_unavailable();
    };
    let mut initial_view_state = Map::new();
    initial_view_state.insert("activeWorkspaceKey".to_owned(), json!(active_workspace_key));
    if let Some(active_task_id) = active_task_id(&status) {
        initial_view_state.insert("activeTaskId".to_owned(), json!(active_task_id));
    }
    initial_view_state.insert("updatedAt".to_owned(), json!(unix_ms_now()));
    let result = json!({
        "windowControlSessionId": window_control_session_id,
        "desktopAppVersion": env!("CARGO_PKG_VERSION"),
        "workspaces": targets,
        "initialViewState": Value::Object(initial_view_state),
    });
    let payload = json!({
        "witcode_type": "bootstrap-response",
        "requestId": request_id,
        "success": true,
        "result": result,
    });
    apply_response_budget(shared, payload, Some(request_id))
}

fn handle_workspace_list(
    shared: &WebRemoteShared,
    object: &Map<String, Value>,
    request_id: &str,
) -> Value {
    const ALLOWED: [&str; 2] = ["witcode_type", "requestId"];
    if has_unknown_fields(object, &ALLOWED) {
        return invalid_request_error(shared, request_id, "workspace-list-request");
    }
    let targets = shared.workspace_targets_snapshot();
    let result = workspace_list_result(shared, &targets);
    let payload = json!({
        "witcode_type": "workspace-list-response",
        "requestId": request_id,
        "success": true,
        "result": result,
    });
    apply_response_budget(shared, payload, Some(request_id))
}

fn workspace_list_result(shared: &WebRemoteShared, targets: &[Value]) -> Value {
    let status = shared.live_status_json();
    let mut result = Map::new();
    result.insert("workspaces".to_owned(), Value::Array(targets.to_vec()));
    if matches!(
        status.get("status").and_then(Value::as_str),
        Some("running" | "active")
    ) {
        if let Some(active_workspace_key) = session_workspace_key(&status) {
            result.insert("activeWorkspaceKey".to_owned(), json!(active_workspace_key));
        }
        if let Some(active_task_id) = active_task_id(&status) {
            result.insert("activeTaskId".to_owned(), json!(active_task_id));
        }
    }
    Value::Object(result)
}

fn session_workspace_key(status: &Value) -> Option<String> {
    if let Some(identity) = status
        .get("workspaceIdentity")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        return Some(identity.to_owned());
    }
    status
        .get("workspacePath")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
}

fn active_task_id(status: &Value) -> Option<&str> {
    status
        .get("initialTaskId")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
}

fn valid_optional_terminal_client_session_id(value: Option<&Value>) -> bool {
    match value {
        None => true,
        Some(Value::String(text)) => {
            let trimmed = text.trim();
            !trimmed.is_empty()
                && trimmed.chars().count() <= MAX_TERMINAL_CLIENT_SESSION_ID_CHARS
                && trimmed.bytes().all(|byte| {
                    byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'~' | b'-')
                })
        }
        Some(_) => false,
    }
}

fn unix_ms_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis().min(u128::from(u64::MAX)) as u64)
        .unwrap_or(0)
}

// ---------------------------------------------------------------------------
// workspace-reconnect-request
// ---------------------------------------------------------------------------

fn handle_workspace_reconnect(
    shared: &Arc<WebRemoteShared>,
    generation: u64,
    connection_id: ConnectionId,
    object: &Map<String, Value>,
    request_id: &str,
) -> Option<Value> {
    const ALLOWED: [&str; 3] = ["witcode_type", "requestId", "workspaceKey"];
    let Some(workspace_key) = object
        .get("workspaceKey")
        .and_then(Value::as_str)
        .filter(|key| !key.trim().is_empty() && key.chars().count() <= MAX_WORKSPACE_PATH_CHARS)
    else {
        return Some(invalid_request_error(
            shared,
            request_id,
            "workspace-reconnect-request",
        ));
    };
    if has_unknown_fields(object, &ALLOWED) {
        return Some(budgeted_failure(
            shared,
            reconnect_failure(
                request_id,
                workspace_key,
                "invalid workspace-reconnect-request payload",
            ),
        ));
    }
    let targets = shared.workspace_targets_snapshot();
    let is_synced = targets
        .iter()
        .any(|target| target_workspace_key(target).as_deref() == Some(workspace_key));
    if !is_synced {
        return Some(budgeted_failure(
            shared,
            reconnect_failure(request_id, workspace_key, "workspace is not available"),
        ));
    }
    let kind = PendingKind::Reconnect {
        workspace_key: workspace_key.to_owned(),
    };
    let event_payload = json!({
        "requestId": request_id,
        "workspaceKey": workspace_key,
    });
    match register_and_emit(
        shared,
        generation,
        connection_id,
        request_id,
        kind.clone(),
        WEB_REMOTE_CONTROL_RECONNECT_WORKSPACE_EVENT,
        event_payload,
    ) {
        Ok(()) => None,
        Err(error) => Some(budgeted_failure(
            shared,
            pending_failure_payload(&kind, request_id, &error),
        )),
    }
}

fn target_workspace_key(target: &Value) -> Option<String> {
    let object = target.as_object()?;
    if let Some(identity) = object
        .get("workspaceIdentity")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        return Some(identity.to_owned());
    }
    object
        .get("workspacePath")
        .and_then(Value::as_str)
        .map(str::to_owned)
}

fn workspace_path_in_targets(targets: &[Value], workspace_path: &str) -> bool {
    targets.iter().any(|target| {
        target
            .get("workspacePath")
            .and_then(Value::as_str)
            .is_some_and(|path| path == workspace_path)
    })
}

// ---------------------------------------------------------------------------
// workspace-create-request
// ---------------------------------------------------------------------------

fn handle_workspace_create(
    shared: &Arc<WebRemoteShared>,
    generation: u64,
    connection_id: ConnectionId,
    object: &Map<String, Value>,
    request_id: &str,
) -> Option<Value> {
    const ALLOWED: [&str; 3] = ["witcode_type", "requestId", "name"];
    let failure = |error: &str| {
        Some(budgeted_failure(
            shared,
            workspace_create_failure(request_id, error),
        ))
    };
    if has_unknown_fields(object, &ALLOWED) {
        return failure("invalid workspace-create-request payload");
    }
    let Some(name) = object.get("name").and_then(Value::as_str) else {
        return failure("invalid workspace-create-request payload");
    };
    let normalized_name = match normalize_workspace_name(name) {
        Ok(name) => name,
        Err(error) => return failure(&error),
    };
    let kind = PendingKind::RendererAction(RendererActionPending::WorkspaceCreate);
    let event_payload = json!({
        "requestId": request_id,
        "kind": "workspace-create",
        "name": normalized_name,
    });
    match register_and_emit(
        shared,
        generation,
        connection_id,
        request_id,
        kind.clone(),
        WEB_REMOTE_CONTROL_RENDERER_ACTION_EVENT,
        event_payload,
    ) {
        Ok(()) => None,
        Err(error) => Some(budgeted_failure(
            shared,
            pending_failure_payload(&kind, request_id, &error),
        )),
    }
}

/// Mirrors `normalizeWebRemoteControlWorkspaceName`: trim, non-empty, no path separators, not
/// `.`/`..`, bounded length. Returns the normalized (trimmed) name.
fn normalize_workspace_name(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("Workspace name is required.".to_owned());
    }
    if trimmed.contains('/') || trimmed.contains('\\') {
        return Err("Workspace name cannot contain path separators.".to_owned());
    }
    if trimmed == "." || trimmed == ".." {
        return Err("Workspace name is invalid.".to_owned());
    }
    if trimmed.chars().count() > MAX_WORKSPACE_NAME_CHARS {
        return Err("Workspace name is too long.".to_owned());
    }
    Ok(trimmed.to_owned())
}

// ---------------------------------------------------------------------------
// task-pin-request / task-archive-request
// ---------------------------------------------------------------------------

fn handle_task_action(
    shared: &Arc<WebRemoteShared>,
    generation: u64,
    connection_id: ConnectionId,
    object: &Map<String, Value>,
    request_id: &str,
    action: TaskAction,
) -> Option<Value> {
    let witcode_type = match action {
        TaskAction::Pin => "task-pin-request",
        TaskAction::Archive => "task-archive-request",
    };
    let Some(task_id) = object
        .get("taskId")
        .and_then(Value::as_str)
        .filter(|task_id| {
            !task_id.trim().is_empty() && task_id.chars().count() <= MAX_TASK_ID_CHARS
        })
    else {
        // The contract failure response requires a valid `taskId`, so an unusable one gets
        // `app-error` instead of echoing malformed data.
        return Some(invalid_request_error(shared, request_id, witcode_type));
    };
    let failure = |error: &str| {
        Some(budgeted_failure(
            shared,
            task_failure_payload(action, request_id, task_id, error),
        ))
    };
    const PIN_ALLOWED: [&str; 6] = [
        "witcode_type",
        "requestId",
        "taskId",
        "workspacePath",
        "workspaceIdentity",
        "pinned",
    ];
    const ARCHIVE_ALLOWED: [&str; 6] = [
        "witcode_type",
        "requestId",
        "taskId",
        "workspacePath",
        "workspaceIdentity",
        "archived",
    ];
    let allowed: &[&str] = match action {
        TaskAction::Pin => &PIN_ALLOWED,
        TaskAction::Archive => &ARCHIVE_ALLOWED,
    };
    if has_unknown_fields(object, allowed) {
        return failure(&format!("invalid {witcode_type} payload"));
    }
    let Some(workspace_path) = object
        .get("workspacePath")
        .and_then(Value::as_str)
        .filter(|path| !path.trim().is_empty() && path.chars().count() <= MAX_WORKSPACE_PATH_CHARS)
    else {
        return failure(&format!("invalid {witcode_type} payload"));
    };
    let workspace_identity = match object.get("workspaceIdentity") {
        None => None,
        Some(Value::String(identity))
            if !identity.trim().is_empty()
                && identity.chars().count() <= MAX_WORKSPACE_PATH_CHARS =>
        {
            Some(identity.as_str())
        }
        Some(_) => return failure(&format!("invalid {witcode_type} payload")),
    };
    let action_state = match action {
        TaskAction::Pin => {
            let Some(pinned) = object.get("pinned").and_then(Value::as_bool) else {
                return failure(&format!("invalid {witcode_type} payload"));
            };
            RendererActionPending::TaskPin {
                task_id: task_id.to_owned(),
                pinned,
            }
        }
        TaskAction::Archive => {
            let archived = match object.get("archived") {
                None => true,
                Some(Value::Bool(archived)) => *archived,
                Some(_) => return failure(&format!("invalid {witcode_type} payload")),
            };
            RendererActionPending::TaskArchive {
                task_id: task_id.to_owned(),
                archived,
            }
        }
    };

    let targets = shared.workspace_targets_snapshot();
    if !matches_task_target(&targets, workspace_path, workspace_identity) {
        return failure("workspace is not available");
    }
    let event_kind = match action {
        TaskAction::Pin => "task-pin",
        TaskAction::Archive => "task-archive",
    };
    let mut event_payload = Map::new();
    event_payload.insert("requestId".to_owned(), json!(request_id));
    event_payload.insert("kind".to_owned(), json!(event_kind));
    event_payload.insert("taskId".to_owned(), json!(task_id));
    event_payload.insert("workspacePath".to_owned(), json!(workspace_path));
    if let Some(identity) = workspace_identity {
        event_payload.insert("workspaceIdentity".to_owned(), json!(identity));
    }
    match action_state {
        RendererActionPending::TaskPin { pinned, .. } => {
            event_payload.insert("pinned".to_owned(), json!(pinned));
        }
        RendererActionPending::TaskArchive { archived, .. } => {
            event_payload.insert("archived".to_owned(), json!(archived));
        }
        RendererActionPending::WorkspaceCreate => unreachable!("task action kind"),
    }
    let kind = PendingKind::RendererAction(action_state);
    match register_and_emit(
        shared,
        generation,
        connection_id,
        request_id,
        kind.clone(),
        WEB_REMOTE_CONTROL_RENDERER_ACTION_EVENT,
        Value::Object(event_payload),
    ) {
        Ok(()) => None,
        Err(error) => Some(budgeted_failure(
            shared,
            pending_failure_payload(&kind, request_id, &error),
        )),
    }
}

fn matches_task_target(
    targets: &[Value],
    workspace_path: &str,
    workspace_identity: Option<&str>,
) -> bool {
    targets.iter().any(|target| {
        let Some(object) = target.as_object() else {
            return false;
        };
        if object.get("workspacePath").and_then(Value::as_str) != Some(workspace_path) {
            return false;
        }
        let target_identity = object
            .get("workspaceIdentity")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty());
        let has_remote_session_id = object
            .get("remoteSessionId")
            .and_then(Value::as_str)
            .map(str::trim)
            .is_some_and(|value| !value.is_empty());
        let kind = object.get("kind").and_then(Value::as_str);
        if kind == Some("remote") {
            let Some(target_identity) = target_identity else {
                return false;
            };
            if !has_remote_session_id {
                return false;
            }
            return workspace_identity.map(str::trim) == Some(target_identity);
        }
        // Local target: path match is required; an identity, when supplied on both sides, must
        // agree so a mismatched target cannot be selected.
        match (workspace_identity.map(str::trim), target_identity) {
            (Some(requested), Some(target)) => requested == target,
            _ => true,
        }
    })
}

// ---------------------------------------------------------------------------
// platform-request
// ---------------------------------------------------------------------------

fn handle_platform_request(
    shared: &Arc<WebRemoteShared>,
    generation: u64,
    connection_id: ConnectionId,
    object: &Map<String, Value>,
    request_id: &str,
) -> Option<Value> {
    const ALLOWED: [&str; 4] = ["witcode_type", "requestId", "method", "args"];
    let Some(method) = object
        .get("method")
        .and_then(Value::as_str)
        .filter(|method| echoable_platform_method(method))
    else {
        return Some(invalid_request_error(
            shared,
            request_id,
            "platform-request",
        ));
    };
    let failure = |error: &str| {
        Some(budgeted_failure(
            shared,
            platform_failure(request_id, method, error),
        ))
    };
    if has_unknown_fields(object, &ALLOWED) {
        return failure(ERROR_INVALID_PLATFORM_REQUEST);
    }
    if !is_platform_method_whitelisted(method) {
        return failure(ERROR_UNSUPPORTED_PLATFORM_METHOD);
    }
    if !is_platform_method_wired(method) {
        return failure(ERROR_PLATFORM_NOT_AVAILABLE);
    }
    let args_value = object.get("args").cloned().unwrap_or(Value::Null);
    let targets = shared.workspace_targets_snapshot();
    let normalized_args = match validate_platform_args(method, &args_value, &targets) {
        Ok(args) => args,
        Err(error) => return failure(&error),
    };
    if shared.generation.load(Ordering::SeqCst) != generation {
        return failure(ERROR_TEARDOWN_IN_PROGRESS);
    }
    let Some(guard) = PlatformInflightGuard::try_acquire(shared) else {
        return failure(ERROR_TOO_MANY_PLATFORM_REQUESTS);
    };
    let quota_reservation = if method == "createTempTextAttachment" {
        let bytes = normalized_args
            .get("text")
            .and_then(Value::as_str)
            .map(str::len)
            .unwrap_or(0);
        let reservation = lock(&shared.attachment_quota).try_reserve(shared, Instant::now(), bytes);
        match reservation {
            Some(reservation) => Some(reservation),
            None => return failure(ERROR_ATTACHMENT_QUOTA_EXCEEDED),
        }
    } else {
        None
    };
    let executor: WebRemotePlatformExecutor = match &shared.platform_executor {
        Some(executor) => Arc::clone(executor),
        None => Arc::new(execute_platform_capability),
    };
    let shared_clone = Arc::clone(shared);
    let request_id_owned = request_id.to_owned();
    let method_owned = method.to_owned();
    let max_response_bytes = shared.pending_config.max_response_bytes;
    let spawn = std::thread::Builder::new()
        .name(format!("web-remote-platform-{method_owned}"))
        .spawn(move || {
            let _guard = guard;
            #[cfg(test)]
            super::run_request_pause_hook(&shared_clone);
            let _inflight = {
                // Admission is linearized with teardown: a worker that loses the gate race
                // observes the new generation and skips the side-effecting executor entirely.
                // Once admitted, release the gate before the blocking executor runs so other
                // registrations/terminal dispatch never serialize behind it; teardown waits
                // for admitted executors through the in-flight counter instead.
                let _dispatch = lock(&shared_clone.event_dispatch_gate);
                if shared_clone.generation.load(Ordering::SeqCst) != generation {
                    return;
                }
                begin_executor_inflight(&shared_clone)
            };
            let outcome = executor(&method_owned, &normalized_args);
            if outcome.is_ok() {
                if let Some(reservation) = quota_reservation {
                    reservation.commit();
                }
            }
            drop(_inflight);
            let payload = build_platform_result(
                &method_owned,
                &request_id_owned,
                outcome,
                max_response_bytes,
            );
            shared_clone.send_data_for_generation(generation, connection_id, payload);
        });
    if spawn.is_err() {
        return failure(ERROR_PLATFORM_SPAWN_FAILED);
    }
    None
}

fn echoable_platform_method(method: &str) -> bool {
    !method.trim().is_empty()
        && method.chars().count() <= MAX_PLATFORM_METHOD_CHARS
        && !method.chars().any(char::is_control)
}

fn is_platform_method_whitelisted(method: &str) -> bool {
    matches!(
        method,
        "isDockerAvailable"
            | "listWSLDistros"
            | "listDockerContainers"
            | "listSSHConfigAliases"
            | "createTempTextAttachment"
            | "loadMcpFromUserDirectory"
            | "saveMcpToUserDirectory"
            | "migrateLegacyCommonMcp"
    )
}

/// Methods mapped onto host capabilities without arbitrary path/command/file-write risk.
/// `saveMcpToUserDirectory` (writes arbitrary project configs whose servers can spawn commands)
/// and `migrateLegacyCommonMcp` (reads arbitrary legacy storage directories) fail honestly.
fn is_platform_method_wired(method: &str) -> bool {
    matches!(
        method,
        "isDockerAvailable"
            | "listWSLDistros"
            | "listDockerContainers"
            | "listSSHConfigAliases"
            | "createTempTextAttachment"
            | "loadMcpFromUserDirectory"
    )
}

fn platform_failure(request_id: &str, method: &str, error: &str) -> Value {
    json!({
        "witcode_type": "platform-response",
        "requestId": request_id,
        "method": method,
        "success": false,
        "error": error,
    })
}

fn validate_platform_args(method: &str, args: &Value, targets: &[Value]) -> Result<Value, String> {
    match method {
        "isDockerAvailable"
        | "listWSLDistros"
        | "listDockerContainers"
        | "listSSHConfigAliases" => {
            if matches!(args, Value::Null) || matches!(args, Value::Object(map) if map.is_empty()) {
                Ok(Value::Null)
            } else {
                Err("invalid arguments for platform-request".to_owned())
            }
        }
        "createTempTextAttachment" => {
            let Some(object) = args.as_object() else {
                return Err("invalid arguments for platform-request".to_owned());
            };
            if has_unknown_fields(object, &["text", "filename"]) {
                return Err("invalid arguments for platform-request".to_owned());
            }
            files::parse_temp_text_attachment(std::slice::from_ref(args))
                .map_err(|error| sanitize_error_text(&error))?;
            Ok(args.clone())
        }
        "loadMcpFromUserDirectory" => match args {
            Value::Null => Ok(Value::Null),
            Value::Object(object) => {
                if has_unknown_fields(object, &["workspacePath"]) {
                    return Err("invalid arguments for platform-request".to_owned());
                }
                let request = mcp::parse_load_request(std::slice::from_ref(args))
                    .map_err(|error| sanitize_error_text(&error))?;
                if let Some(workspace_path) = request.workspace_path {
                    if workspace_path.chars().count() > MAX_WORKSPACE_PATH_CHARS
                        || !workspace_path_in_targets(targets, &workspace_path)
                    {
                        return Err("workspace is not available".to_owned());
                    }
                }
                Ok(args.clone())
            }
            _ => Err("invalid arguments for platform-request".to_owned()),
        },
        _ => Err(ERROR_PLATFORM_NOT_AVAILABLE.to_owned()),
    }
}

fn build_platform_result(
    method: &str,
    request_id: &str,
    outcome: Result<Value, String>,
    max_response_bytes: usize,
) -> Value {
    let payload = match outcome {
        Ok(result) => json!({
            "witcode_type": "platform-response",
            "requestId": request_id,
            "method": method,
            "success": true,
            "result": result,
        }),
        Err(error) => {
            let message = sanitize_non_empty(&error, "platform method failed");
            platform_failure(request_id, method, &message)
        }
    };
    if serialized_len(&payload) > max_response_bytes {
        return platform_failure(request_id, method, ERROR_PLATFORM_PAYLOAD_TOO_LARGE);
    }
    payload
}

/// Production capability mapping for wired whitelisted methods.
///
/// Failure text returned to remote callers is a fixed category message; raw provider/stderr
/// output (which can contain local paths or credentials) is sanitized and only logged locally.
fn execute_platform_capability(method: &str, args: &Value) -> Result<Value, String> {
    match method {
        "isDockerAvailable" => Ok(Value::Bool(remote_env::is_docker_available())),
        "listWSLDistros" => {
            let distros = remote_env::list_wsl_distros()
                .map_err(|error| capability_failure("WSL distribution listing", &error))?;
            serde_json::to_value(distros).map_err(|error| {
                capability_failure("WSL distribution serialization", &error.to_string())
            })
        }
        "listDockerContainers" => {
            let containers = remote_env::list_docker_containers()
                .map_err(|error| capability_failure("Docker container listing", &error))?;
            serde_json::to_value(containers).map_err(|error| {
                capability_failure("Docker container serialization", &error.to_string())
            })
        }
        "listSSHConfigAliases" => {
            let options = resolve_home_dir_env()
                .map(|home| remote_env::list_ssh_config_aliases_in(&home))
                .unwrap_or_default();
            serde_json::to_value(options).map_err(|error| {
                capability_failure("SSH config alias serialization", &error.to_string())
            })
        }
        "createTempTextAttachment" => {
            let request = files::parse_temp_text_attachment(std::slice::from_ref(args))
                .map_err(|error| sanitize_non_empty(&error, ERROR_INVALID_PLATFORM_REQUEST))?;
            let data_root = resolve_data_root_dir_env()
                .ok_or_else(|| "failed to resolve WitCode data directory".to_owned())?;
            let date_dir = files::format_utc_date(SystemTime::now());
            let result = create_remote_temp_attachment_in(&data_root, &request, &date_dir)
                .map_err(|error| {
                    capability_failure("temporary text attachment creation", &error)
                })?;
            serde_json::to_value(result).map_err(|error| {
                capability_failure("attachment result serialization", &error.to_string())
            })
        }
        "loadMcpFromUserDirectory" => {
            let request = mcp::parse_load_request(std::slice::from_ref(args))
                .map_err(|error| sanitize_non_empty(&error, ERROR_INVALID_PLATFORM_REQUEST))?;
            mcp_readonly::load_user_mcp_readonly(&request)
        }
        _ => Err(ERROR_PLATFORM_NOT_AVAILABLE.to_owned()),
    }
}

/// Logs the sanitized detail locally and returns a fixed category failure to remote callers.
fn capability_failure(category: &str, detail: &str) -> String {
    let sanitized = sanitize_error_text(detail);
    if !sanitized.is_empty() {
        eprintln!("witcode: web remote platform capability {category} failed: {sanitized}");
    }
    format!("{category} failed")
}

/// Pre-cleans a remote-supplied attachment filename before it reaches files.rs: strips path
/// separators/reserved characters/Unicode format controls, trailing dots/spaces, Windows
/// reserved device names and over-long components (by characters and UTF-8 bytes), falling back
/// to the default filename when nothing remains.
fn sanitize_remote_attachment_filename(raw: Option<&str>) -> Option<String> {
    let raw = raw?.trim();
    if raw.is_empty() {
        return None;
    }
    let mut cleaned: String = raw
        .chars()
        .map(|ch| {
            if ch == '\0'
                || ch.is_control()
                || is_format_control(ch)
                || matches!(ch, '\\' | '/' | ':' | '<' | '>' | '"' | '|' | '?' | '*')
            {
                '-'
            } else {
                ch
            }
        })
        .collect();
    cleaned = cleaned.trim_end_matches(['.', ' ']).to_owned();
    cleaned = truncate_attachment_filename(&cleaned);
    cleaned = cleaned.trim_end_matches(['.', ' ']).to_owned();
    if cleaned.is_empty() {
        return None;
    }
    if is_windows_reserved_name(&cleaned) {
        cleaned = format!("_{cleaned}");
    }
    Some(cleaned)
}

/// Unicode format controls (category Cf) such as bidi overrides and zero-width joiners that
/// can spoof the visible extension; replaced with `-` like other unsafe filename characters.
fn is_format_control(ch: char) -> bool {
    matches!(
        ch as u32,
        0x00AD
            | 0x061C
            | 0x180E
            | 0x200B..=0x200F
            | 0x202A..=0x202E
            | 0x2060..=0x2064
            | 0x2066..=0x206F
            | 0xFEFF
            | 0xFFF9..=0xFFFB
            | 0xE0001
            | 0xE0020..=0xE007F
    )
}

/// Truncates on a character boundary to both the character and UTF-8 byte budgets.
fn truncate_attachment_filename(name: &str) -> String {
    let mut out = String::new();
    for (count, ch) in name.chars().enumerate() {
        if count >= MAX_REMOTE_ATTACHMENT_FILENAME_CHARS
            || out.len() + ch.len_utf8() > MAX_REMOTE_ATTACHMENT_FILENAME_BYTES
        {
            break;
        }
        out.push(ch);
    }
    out
}

fn is_windows_reserved_name(name: &str) -> bool {
    let base = name
        .split('.')
        .next()
        .unwrap_or(name)
        .trim()
        .to_ascii_lowercase();
    matches!(
        base.as_str(),
        "con" | "prn" | "aux" | "nul" | "conin$" | "conout$" | "clock$"
    ) || (base.len() == 4
        && (base.starts_with("com") || base.starts_with("lpt"))
        && base.as_bytes()[3].is_ascii_digit()
        && base.as_bytes()[3] != b'0')
}

/// Creates a remote temp attachment with a pre-cleaned filename and bounded collision retries.
fn create_remote_temp_attachment_in(
    data_root: &Path,
    request: &files::TempTextAttachmentRequest,
    date_dir: &str,
) -> Result<files::TempTextAttachmentResult, String> {
    create_remote_temp_attachment_with(data_root, request, date_dir, &mut |path| {
        OpenOptions::new().write(true).create_new(true).open(path)
    })
}

/// Testable creation path: only `ErrorKind::AlreadyExists` from the exclusive create
/// (`files.rs` truncates suffixes to 8 hex chars) is retried, up to 3 total attempts; every
/// other error (permission, invalid name, directory creation) fails immediately.
fn create_remote_temp_attachment_with(
    data_root: &Path,
    request: &files::TempTextAttachmentRequest,
    date_dir: &str,
    open_new: &mut dyn FnMut(&Path) -> std::io::Result<std::fs::File>,
) -> Result<files::TempTextAttachmentResult, String> {
    if request.text.is_empty() {
        return Err("Temporary text attachment content is empty".to_owned());
    }
    if request.text.len() > files::MAX_TEMP_TEXT_ATTACHMENT_BYTES {
        return Err("Temporary text attachment is too large".to_owned());
    }
    let root_dir = data_root
        .join("tmp")
        .join("paste-attachments")
        .join(date_dir);
    fs::create_dir_all(&root_dir)
        .map_err(|error| format!("failed to create attachment directory: {error}"))?;
    let filename = sanitize_remote_attachment_filename(request.filename.as_deref());
    let content = request.text.as_bytes();
    let mut last_error: Option<String> = None;
    for _ in 0..MAX_REMOTE_ATTACHMENT_CREATE_ATTEMPTS {
        let suffix = uuid::Uuid::new_v4().simple().to_string();
        let candidate_name =
            files::build_temp_text_attachment_filename(filename.as_deref(), &suffix);
        let local_path = root_dir.join(&candidate_name);
        match open_new(&local_path) {
            Ok(mut file) => {
                if let Err(error) = file.write_all(content) {
                    let _ = fs::remove_file(&local_path);
                    return Err(format!(
                        "failed to write temporary text attachment: {error}"
                    ));
                }
                return Ok(files::TempTextAttachmentResult {
                    filename: candidate_name,
                    local_path: local_path.to_string_lossy().into_owned(),
                    mime_type: "text/plain",
                    size_bytes: content.len(),
                });
            }
            Err(error) if error.kind() == ErrorKind::AlreadyExists => {
                last_error = Some(format!(
                    "failed to create temporary text attachment: {error}"
                ));
            }
            Err(error) => {
                return Err(format!(
                    "failed to create temporary text attachment: {error}"
                ));
            }
        }
    }
    Err(last_error.unwrap_or_else(|| "failed to create temporary text attachment".to_owned()))
}

/// Per-window quota for remote-created temporary text attachments (32 files / 32 MiB / 60s).
#[derive(Default)]
pub(super) struct RemoteAttachmentQuota {
    window_started: Option<Instant>,
    count: usize,
    bytes: usize,
}

impl RemoteAttachmentQuota {
    pub(super) fn try_reserve(
        &mut self,
        shared: &Arc<WebRemoteShared>,
        now: Instant,
        bytes: usize,
    ) -> Option<AttachmentQuotaReservation> {
        if bytes == 0 {
            return None;
        }
        let reset = match self.window_started {
            Some(started) => now.saturating_duration_since(started) >= ATTACHMENT_QUOTA_WINDOW,
            None => true,
        };
        if reset {
            self.window_started = Some(now);
            self.count = 0;
            self.bytes = 0;
        }
        let window = self.window_started.expect("window initialized above");
        if self.count >= MAX_REMOTE_ATTACHMENTS_PER_WINDOW
            || self.bytes.saturating_add(bytes) > MAX_REMOTE_ATTACHMENT_BYTES
        {
            return None;
        }
        self.count += 1;
        self.bytes += bytes;
        Some(AttachmentQuotaReservation {
            shared: Arc::clone(shared),
            bytes,
            window,
            committed: false,
        })
    }

    fn release(&mut self, bytes: usize, window: Instant) {
        if self.window_started != Some(window) {
            return;
        }
        self.count = self.count.saturating_sub(1);
        self.bytes = self.bytes.saturating_sub(bytes);
    }

    #[cfg(test)]
    pub(super) fn active(&self) -> (usize, usize) {
        (self.count, self.bytes)
    }
}

pub(super) struct AttachmentQuotaReservation {
    shared: Arc<WebRemoteShared>,
    bytes: usize,
    window: Instant,
    committed: bool,
}

impl AttachmentQuotaReservation {
    pub(super) fn commit(mut self) {
        self.committed = true;
    }
}

impl Drop for AttachmentQuotaReservation {
    fn drop(&mut self) {
        if self.committed {
            return;
        }
        let mut quota = lock(&self.shared.attachment_quota);
        quota.release(self.bytes, self.window);
    }
}

fn resolve_home_dir_env() -> Option<PathBuf> {
    resolve_home_dir_from_env(&|key| std::env::var(key).ok())
}

fn resolve_home_dir_from_env(get: &dyn Fn(&str) -> Option<String>) -> Option<PathBuf> {
    for key in ["WITCODE_DESKTOP_HOME_DIR", "HOME", "USERPROFILE"] {
        if let Some(value) = get(key) {
            let trimmed = value.trim();
            if !trimmed.is_empty() {
                return Some(PathBuf::from(trimmed));
            }
        }
    }
    None
}

fn resolve_data_root_dir_env() -> Option<PathBuf> {
    resolve_data_root_dir_from_env(&|key| std::env::var(key).ok())
}

fn resolve_data_root_dir_from_env(get: &dyn Fn(&str) -> Option<String>) -> Option<PathBuf> {
    if let Some(base) = get("WITCODE_DATA_BASE_DIR") {
        let trimmed = base.trim();
        if !trimmed.is_empty() {
            return Some(PathBuf::from(trimmed).join(".witcode"));
        }
    }
    resolve_home_dir_from_env(get).map(|home| home.join(".witcode"))
}

// ---------------------------------------------------------------------------
// Pending registration and renderer response completion
// ---------------------------------------------------------------------------

fn register_and_emit(
    shared: &Arc<WebRemoteShared>,
    generation: u64,
    connection_id: ConnectionId,
    request_id: &str,
    kind: PendingKind,
    event: &str,
    event_payload: Value,
) -> Result<(), String> {
    #[cfg(test)]
    super::run_request_pause_hook(shared);
    // Serializes registration + renderer emission against teardown generation bumps (M1):
    // teardown either observes the pending entry and clears it, or this handler observes the
    // new generation and refuses to register/emit.
    let _dispatch = lock(&shared.event_dispatch_gate);
    if shared.generation.load(Ordering::SeqCst) != generation {
        return Err(ERROR_TEARDOWN_IN_PROGRESS.to_owned());
    }
    let timeout = match &kind {
        PendingKind::Reconnect { .. } => shared.pending_config.reconnect_timeout,
        PendingKind::RendererAction(_) => shared.pending_config.renderer_action_timeout,
    };
    let deadline = Instant::now() + timeout;
    let (cancel_tx, cancel_rx) = mpsc::channel::<()>();
    let entry = PendingRendererRequest {
        kind,
        connection_id,
        generation,
        deadline,
        _cancel: cancel_tx,
    };
    {
        let mut bridge = lock(&shared.pending_bridge);
        if bridge.entries.contains_key(request_id) {
            return Err("duplicate pending renderer request".to_owned());
        }
        if bridge.entries.len() >= shared.pending_config.max_pending {
            return Err("too many pending renderer requests".to_owned());
        }
        bridge.entries.insert(request_id.to_owned(), entry);
    }

    let shared_clone = Arc::clone(shared);
    let request_id_owned = request_id.to_owned();
    let spawn = std::thread::Builder::new()
        .name("web-remote-renderer-timeout".to_owned())
        .spawn(move || {
            let wait = deadline.saturating_duration_since(Instant::now());
            match cancel_rx.recv_timeout(wait) {
                Ok(()) | Err(RecvTimeoutError::Disconnected) => {}
                Err(RecvTimeoutError::Timeout) => {
                    expire_pending(
                        &shared_clone,
                        &request_id_owned,
                        generation,
                        connection_id,
                        deadline,
                    );
                }
            }
        });
    if spawn.is_err() {
        let removed = lock(&shared.pending_bridge).entries.remove(request_id);
        drop(removed);
        return Err("failed to start renderer timeout task".to_owned());
    }

    let subscriber_count = shared.emit_event(event, event_payload);
    if subscriber_count == 0 {
        let removed = {
            let mut bridge = lock(&shared.pending_bridge);
            match bridge.entries.get(request_id) {
                Some(entry)
                    if entry.generation == generation
                        && entry.connection_id == connection_id
                        && entry.deadline == deadline =>
                {
                    bridge.entries.remove(request_id)
                }
                _ => None,
            }
        };
        if removed.is_some() {
            return Err(ERROR_DESKTOP_RENDERER_UNAVAILABLE.to_owned());
        }
        // The emitter already completed and consumed this request synchronously.
    }
    Ok(())
}

fn expire_pending(
    shared: &Arc<WebRemoteShared>,
    request_id: &str,
    generation: u64,
    connection_id: ConnectionId,
    deadline: Instant,
) {
    let removed = {
        let mut bridge = lock(&shared.pending_bridge);
        match bridge.entries.get(request_id) {
            Some(entry)
                if entry.generation == generation
                    && entry.connection_id == connection_id
                    && entry.deadline == deadline =>
            {
                if Instant::now() < entry.deadline {
                    return;
                }
                bridge.entries.remove(request_id)
            }
            _ => None,
        }
    };
    let Some(entry) = removed else {
        return;
    };
    if entry.generation != shared.generation.load(Ordering::SeqCst) {
        return;
    }
    let payload = pending_timeout_payload(&entry.kind, request_id);
    let payload = apply_response_budget(shared, payload, Some(request_id));
    shared.send_data_for_generation(entry.generation, entry.connection_id, payload);
}

/// Completes one pending renderer round-trip. Unknown, duplicate, mismatched or stale requests are
/// ignored silently (`Ok(())`) so renderer retries do not surface errors and cannot leak state.
pub(super) fn complete_renderer_response(
    shared: &Arc<WebRemoteShared>,
    event: &str,
    request_id: &str,
    response: &Value,
) -> Result<(), String> {
    let expected_event_kind = match event {
        WEB_REMOTE_CONTROL_RECONNECT_WORKSPACE_EVENT => PendingEventKind::Reconnect,
        WEB_REMOTE_CONTROL_RENDERER_ACTION_EVENT => PendingEventKind::RendererAction,
        _ => return Err("unsupported web remote control renderer event".to_owned()),
    };
    if request_id.is_empty() {
        return Ok(());
    }
    let removed = {
        let mut bridge = lock(&shared.pending_bridge);
        let Some(entry) = bridge.entries.get(request_id) else {
            return Ok(());
        };
        let event_matches = matches!(
            (&entry.kind, expected_event_kind),
            (PendingKind::Reconnect { .. }, PendingEventKind::Reconnect)
                | (
                    PendingKind::RendererAction(_),
                    PendingEventKind::RendererAction
                )
        );
        if !event_matches {
            return Ok(());
        }
        bridge.entries.remove(request_id)
    };
    let Some(entry) = removed else {
        return Ok(());
    };
    if entry.generation != shared.generation.load(Ordering::SeqCst) {
        return Ok(());
    }
    if Instant::now() >= entry.deadline {
        let payload = pending_timeout_payload(&entry.kind, request_id);
        let payload = apply_response_budget(shared, payload, Some(request_id));
        shared.send_data_for_generation(entry.generation, entry.connection_id, payload);
        return Ok(());
    }
    let payload = match &entry.kind {
        PendingKind::Reconnect { workspace_key } => {
            validate_reconnect_result(request_id, workspace_key, response)
        }
        PendingKind::RendererAction(action) => {
            validate_renderer_action_result(request_id, action, response)
        }
    };
    let payload = apply_response_budget(shared, payload, Some(request_id));
    shared.send_data_for_generation(entry.generation, entry.connection_id, payload);
    Ok(())
}

fn validate_reconnect_result(request_id: &str, workspace_key: &str, response: &Value) -> Value {
    let invalid = || reconnect_failure(request_id, workspace_key, ERROR_INVALID_RENDERER_RESPONSE);
    let Some(object) = response.as_object() else {
        return invalid();
    };
    if object.keys().any(|key| {
        !matches!(
            key.as_str(),
            "requestId" | "workspaceKey" | "success" | "error"
        )
    }) {
        return invalid();
    }
    if object.get("requestId").and_then(Value::as_str) != Some(request_id) {
        return invalid();
    }
    let Some(success) = object.get("success").and_then(Value::as_bool) else {
        return invalid();
    };
    if success {
        if object.contains_key("error") {
            return invalid();
        }
        if object.get("workspaceKey").and_then(Value::as_str) != Some(workspace_key) {
            return invalid();
        }
        return json!({
            "witcode_type": "workspace-reconnect-response",
            "requestId": request_id,
            "workspaceKey": workspace_key,
            "success": true,
        });
    }
    match object.get("workspaceKey") {
        None => {}
        Some(Value::String(key)) if key == workspace_key => {}
        Some(_) => return invalid(),
    }
    let Some(error) = object.get("error").and_then(Value::as_str) else {
        return invalid();
    };
    let error = sanitize_non_empty(error, "workspace reconnect failed");
    reconnect_failure(request_id, workspace_key, &error)
}

fn validate_renderer_action_result(
    request_id: &str,
    action: &RendererActionPending,
    response: &Value,
) -> Value {
    let invalid =
        || renderer_action_failure_payload(action, request_id, ERROR_INVALID_RENDERER_RESPONSE);
    let Some(object) = response.as_object() else {
        return invalid();
    };
    if object.keys().any(|key| {
        !matches!(
            key.as_str(),
            "requestId" | "success" | "workspacePath" | "projectId" | "hostId" | "error"
        )
    }) {
        return invalid();
    }
    if object.get("requestId").and_then(Value::as_str) != Some(request_id) {
        return invalid();
    }
    let Some(success) = object.get("success").and_then(Value::as_bool) else {
        return invalid();
    };
    if !success {
        if object.contains_key("workspacePath")
            || object.contains_key("projectId")
            || object.contains_key("hostId")
        {
            return invalid();
        }
        let Some(error) = object.get("error").and_then(Value::as_str) else {
            return invalid();
        };
        let error = sanitize_non_empty(error, "renderer action failed");
        return renderer_action_failure_payload(action, request_id, &error);
    }
    if object.contains_key("error") {
        return invalid();
    }
    let workspace_path =
        match validate_optional_non_empty_string(object, "workspacePath", MAX_WORKSPACE_PATH_CHARS)
        {
            Ok(value) => value,
            Err(()) => return invalid(),
        };
    let project_id =
        match validate_optional_non_empty_string(object, "projectId", MAX_RENDERER_ID_CHARS) {
            Ok(value) => value,
            Err(()) => return invalid(),
        };
    let host_id = match validate_optional_non_empty_string(object, "hostId", MAX_RENDERER_ID_CHARS)
    {
        Ok(value) => value,
        Err(()) => return invalid(),
    };
    match action {
        RendererActionPending::WorkspaceCreate => {
            let Some(workspace_path) = workspace_path else {
                return invalid();
            };
            let mut map = Map::new();
            map.insert(
                "witcode_type".to_owned(),
                json!("workspace-create-response"),
            );
            map.insert("requestId".to_owned(), json!(request_id));
            map.insert("success".to_owned(), json!(true));
            map.insert("workspacePath".to_owned(), json!(workspace_path));
            map.insert("workspaceKey".to_owned(), json!(workspace_path));
            if let Some(project_id) = project_id {
                map.insert("projectId".to_owned(), json!(project_id));
            }
            if let Some(host_id) = host_id {
                map.insert("hostId".to_owned(), json!(host_id));
            }
            Value::Object(map)
        }
        RendererActionPending::TaskPin { task_id, pinned } => json!({
            "witcode_type": "task-pin-response",
            "requestId": request_id,
            "taskId": task_id,
            "success": true,
            "pinned": pinned,
        }),
        RendererActionPending::TaskArchive { task_id, archived } => json!({
            "witcode_type": "task-archive-response",
            "requestId": request_id,
            "taskId": task_id,
            "success": true,
            "archived": archived,
        }),
    }
}

fn validate_optional_non_empty_string(
    object: &Map<String, Value>,
    field: &str,
    max_chars: usize,
) -> Result<Option<String>, ()> {
    match object.get(field) {
        None => Ok(None),
        Some(Value::String(value))
            if !value.trim().is_empty() && value.chars().count() <= max_chars =>
        {
            Ok(Some(value.clone()))
        }
        Some(_) => Err(()),
    }
}

fn reconnect_failure(request_id: &str, workspace_key: &str, error: &str) -> Value {
    json!({
        "witcode_type": "workspace-reconnect-response",
        "requestId": request_id,
        "workspaceKey": workspace_key,
        "success": false,
        "error": error,
    })
}

fn workspace_create_failure(request_id: &str, error: &str) -> Value {
    json!({
        "witcode_type": "workspace-create-response",
        "requestId": request_id,
        "success": false,
        "error": error,
    })
}

fn task_failure_payload(action: TaskAction, request_id: &str, task_id: &str, error: &str) -> Value {
    match action {
        TaskAction::Pin => json!({
            "witcode_type": "task-pin-response",
            "requestId": request_id,
            "taskId": task_id,
            "success": false,
            "error": error,
        }),
        TaskAction::Archive => json!({
            "witcode_type": "task-archive-response",
            "requestId": request_id,
            "taskId": task_id,
            "success": false,
            "error": error,
        }),
    }
}

fn pending_failure_payload(kind: &PendingKind, request_id: &str, error: &str) -> Value {
    match kind {
        PendingKind::Reconnect { workspace_key } => {
            reconnect_failure(request_id, workspace_key, error)
        }
        PendingKind::RendererAction(action) => {
            renderer_action_failure_payload(action, request_id, error)
        }
    }
}

fn renderer_action_failure_payload(
    action: &RendererActionPending,
    request_id: &str,
    error: &str,
) -> Value {
    match action {
        RendererActionPending::WorkspaceCreate => workspace_create_failure(request_id, error),
        RendererActionPending::TaskPin { task_id, .. } => {
            task_failure_payload(TaskAction::Pin, request_id, task_id, error)
        }
        RendererActionPending::TaskArchive { task_id, .. } => {
            task_failure_payload(TaskAction::Archive, request_id, task_id, error)
        }
    }
}

fn pending_timeout_payload(kind: &PendingKind, request_id: &str) -> Value {
    match kind {
        PendingKind::Reconnect { workspace_key } => {
            reconnect_failure(request_id, workspace_key, ERROR_RECONNECT_TIMED_OUT)
        }
        PendingKind::RendererAction(_) => {
            pending_failure_payload(kind, request_id, ERROR_RENDERER_ACTION_TIMED_OUT)
        }
    }
}

fn sanitize_non_empty(raw: &str, fallback: &str) -> String {
    let cleaned = sanitize_error_text(raw);
    if cleaned.is_empty() {
        fallback.to_owned()
    } else {
        cleaned
    }
}

// ---------------------------------------------------------------------------
// Budget + outbound helper
// ---------------------------------------------------------------------------

fn serialized_len(value: &Value) -> usize {
    serde_json::to_vec(value)
        .map(|bytes| bytes.len())
        .unwrap_or(usize::MAX)
}

fn apply_response_budget(
    shared: &WebRemoteShared,
    payload: Value,
    request_id: Option<&str>,
) -> Value {
    if serialized_len(&payload) <= shared.pending_config.max_response_bytes {
        return payload;
    }
    app_error(request_id, "unexpected-error", ERROR_RESPONSE_TOO_LARGE)
}

fn budgeted_failure(shared: &WebRemoteShared, payload: Value) -> Value {
    let request_id = payload
        .get("requestId")
        .and_then(Value::as_str)
        .map(str::to_owned);
    apply_response_budget(shared, payload, request_id.as_deref())
}

impl WebRemoteShared {
    /// Sends one payload only when the current generation and server handle still match.
    fn send_data_for_generation(
        &self,
        generation: u64,
        connection_id: ConnectionId,
        payload: Value,
    ) {
        if self.generation.load(Ordering::SeqCst) != generation {
            return;
        }
        let handle = {
            let guard = lock(&self.server_handle);
            match guard.as_ref() {
                Some((handle_generation, handle)) if *handle_generation == generation => {
                    handle.clone()
                }
                _ => return,
            }
        };
        if self.generation.load(Ordering::SeqCst) != generation {
            return;
        }
        if let Err(error) = handle.send_data(connection_id, payload) {
            eprintln!(
                "witcode: web remote control async response failed to send: {}",
                server_send_error_label(&error)
            );
        }
    }
}

fn server_send_error_label(error: &ServerError) -> &'static str {
    match error {
        ServerError::UnknownTerminal => "unknown-terminal",
        ServerError::Closed => "closed",
        ServerError::Backpressure => "backpressure",
        ServerError::Stopped => "stopped",
        _ => "other",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pending_config_defaults_match_contract_timeouts() {
        let config = PendingConfig::default();
        assert_eq!(config.reconnect_timeout, Duration::from_millis(120_000));
        assert_eq!(
            config.renderer_action_timeout,
            Duration::from_millis(30_000)
        );
        assert_eq!(config.max_pending, 64);
        assert_eq!(config.max_response_bytes, 256 * 1024);
    }

    #[test]
    fn workspace_name_normalization_matches_shared_contract() {
        assert_eq!(normalize_workspace_name("  demo  ").unwrap(), "demo");
        assert_eq!(normalize_workspace_name("项目").unwrap(), "项目");
        for (name, expected) in [
            ("", "Workspace name is required."),
            ("   ", "Workspace name is required."),
            ("a/b", "Workspace name cannot contain path separators."),
            ("a\\b", "Workspace name cannot contain path separators."),
            (".", "Workspace name is invalid."),
            ("..", "Workspace name is invalid."),
        ] {
            assert_eq!(normalize_workspace_name(name).unwrap_err(), expected);
        }
        assert!(normalize_workspace_name(&"a".repeat(255)).is_ok());
        assert_eq!(
            normalize_workspace_name(&"a".repeat(256)).unwrap_err(),
            "Workspace name is too long."
        );
    }

    #[test]
    fn task_target_matching_requires_reconciled_remote_identity() {
        let targets = vec![
            json!({
                "workspacePath": "C:\\work\\local",
                "workspaceIdentity": "local:id",
                "label": "Local",
                "kind": "local",
            }),
            json!({
                "workspacePath": "/remote/proj",
                "workspaceIdentity": "remote:id",
                "remoteSessionId": "rs-1",
                "label": "Remote",
                "kind": "remote",
            }),
            json!({
                "workspacePath": "/remote/broken",
                "workspaceIdentity": "remote:broken",
                "label": "Broken",
                "kind": "remote",
            }),
        ];
        assert!(matches_task_target(
            &targets,
            "C:\\work\\local",
            Some("local:id")
        ));
        assert!(matches_task_target(&targets, "C:\\work\\local", None));
        assert!(!matches_task_target(
            &targets,
            "C:\\work\\local",
            Some("local:other")
        ));
        assert!(matches_task_target(
            &targets,
            "/remote/proj",
            Some("remote:id")
        ));
        assert!(!matches_task_target(&targets, "/remote/proj", None));
        assert!(!matches_task_target(
            &targets,
            "/remote/proj",
            Some("remote:other")
        ));
        assert!(!matches_task_target(
            &targets,
            "/remote/broken",
            Some("remote:broken")
        ));
        assert!(!matches_task_target(&targets, "/missing", None));
    }

    #[test]
    fn response_validation_rebuilds_only_contract_fields() {
        let reconnect = validate_reconnect_result(
            "r1",
            "ws-key",
            &json!({
                "requestId": "r1",
                "workspaceKey": "ws-key",
                "success": true,
                "error": "must not be ignored",
                "extra": "must not be echoed"
            }),
        );
        assert_eq!(reconnect["success"], json!(false));
        assert_eq!(reconnect["workspaceKey"], json!("ws-key"));
        assert_eq!(reconnect["error"], json!(ERROR_INVALID_RENDERER_RESPONSE));

        let reconnect = validate_reconnect_result(
            "r2",
            "ws-key",
            &json!({"requestId": "r2", "workspaceKey": "ws-key", "success": true}),
        );
        assert_eq!(reconnect["success"], json!(true));
        assert!(reconnect.get("error").is_none());

        let create = validate_renderer_action_result(
            "c1",
            &RendererActionPending::WorkspaceCreate,
            &json!({
                "requestId": "c1",
                "success": true,
                "workspacePath": "C:\\Users\\x\\WitCodeProject\\demo",
                "projectId": "p1",
                "hostId": "h1"
            }),
        );
        assert_eq!(create["success"], json!(true));
        assert_eq!(
            create["workspacePath"],
            json!("C:\\Users\\x\\WitCodeProject\\demo")
        );
        assert_eq!(create["workspaceKey"], create["workspacePath"]);
        assert_eq!(create["projectId"], json!("p1"));

        let create_missing_path = validate_renderer_action_result(
            "c2",
            &RendererActionPending::WorkspaceCreate,
            &json!({"requestId": "c2", "success": true}),
        );
        assert_eq!(create_missing_path["success"], json!(false));
        assert_eq!(
            create_missing_path["error"],
            json!(ERROR_INVALID_RENDERER_RESPONSE)
        );

        let pin = validate_renderer_action_result(
            "p1",
            &RendererActionPending::TaskPin {
                task_id: "t1".to_owned(),
                pinned: true,
            },
            &json!({"requestId": "p1", "success": true}),
        );
        assert_eq!(pin["witcode_type"], json!("task-pin-response"));
        assert_eq!(pin["pinned"], json!(true));
        assert_eq!(pin["taskId"], json!("t1"));
    }

    #[test]
    fn renderer_error_text_is_sanitized_and_bounded() {
        let raw = format!("\n{}\u{0007}", "e".repeat(400));
        let cleaned = sanitize_non_empty(&raw, "fallback");
        assert!(!cleaned.chars().any(char::is_control));
        assert!(cleaned.chars().count() <= 243);
        assert_eq!(sanitize_non_empty("   ", "fallback"), "fallback");
    }

    #[test]
    fn env_path_resolvers_follow_host_priority() {
        let env = |pairs: &[(&str, &str)]| {
            let pairs: Vec<(String, String)> = pairs
                .iter()
                .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
                .collect();
            move |key: &str| {
                pairs
                    .iter()
                    .find(|(name, _)| name == key)
                    .map(|(_, value)| value.clone())
            }
        };
        let with = env(&[
            ("WITCODE_DESKTOP_HOME_DIR", " /desk "),
            ("HOME", "/home"),
            ("USERPROFILE", "C:\\Users\\x"),
            ("WITCODE_DATA_BASE_DIR", "/data"),
        ]);
        assert_eq!(
            resolve_home_dir_from_env(&with),
            Some(PathBuf::from("/desk"))
        );
        assert_eq!(
            resolve_data_root_dir_from_env(&with),
            Some(PathBuf::from("/data").join(".witcode"))
        );
        let without_base = env(&[("HOME", "/home"), ("USERPROFILE", "C:\\Users\\x")]);
        assert_eq!(
            resolve_data_root_dir_from_env(&without_base),
            Some(PathBuf::from("/home").join(".witcode"))
        );
        let empty = env(&[("HOME", "  ")]);
        assert_eq!(resolve_home_dir_from_env(&empty), None);
        assert_eq!(resolve_data_root_dir_from_env(&empty), None);
    }

    #[test]
    fn platform_arg_validation_is_strict() {
        let targets = vec![json!({
            "workspacePath": "/w",
            "label": "W",
            "kind": "local"
        })];
        for method in [
            "isDockerAvailable",
            "listWSLDistros",
            "listDockerContainers",
            "listSSHConfigAliases",
        ] {
            assert!(validate_platform_args(method, &Value::Null, &targets).is_ok());
            assert!(validate_platform_args(method, &json!({}), &targets).is_ok());
            assert!(validate_platform_args(method, &json!({"x": 1}), &targets).is_err());
        }
        assert!(validate_platform_args(
            "createTempTextAttachment",
            &json!({"text": "hello", "filename": "a.txt"}),
            &targets
        )
        .is_ok());
        assert!(validate_platform_args(
            "createTempTextAttachment",
            &json!({"text": "hello", "extra": 1}),
            &targets
        )
        .is_err());
        assert!(
            validate_platform_args("createTempTextAttachment", &json!({"text": ""}), &targets)
                .is_err()
        );
        assert!(validate_platform_args("loadMcpFromUserDirectory", &json!({}), &targets).is_ok());
        assert!(validate_platform_args(
            "loadMcpFromUserDirectory",
            &json!({"workspacePath": "/w"}),
            &targets
        )
        .is_ok());
        assert!(validate_platform_args(
            "loadMcpFromUserDirectory",
            &json!({"workspacePath": "/other"}),
            &targets
        )
        .is_err());
        assert!(validate_platform_args(
            "loadMcpFromUserDirectory",
            &json!({"workspacePath": "/w", "extra": 1}),
            &targets
        )
        .is_err());
        assert!(validate_platform_args("saveMcpToUserDirectory", &json!({}), &targets).is_err());
        assert!(!is_platform_method_wired("saveMcpToUserDirectory"));
        assert!(!is_platform_method_wired("migrateLegacyCommonMcp"));
        assert!(!is_platform_method_whitelisted("openExternal"));
        assert!(!is_platform_method_whitelisted("executeDesktopCommand"));
    }

    #[test]
    fn response_budget_falls_back_to_small_app_error() {
        let runtime = crate::platform::web_remote_control::WebRemoteRuntime::with_loopback(
            witcode_web_remote::LoopbackHost::V4,
            0,
            witcode_web_remote::RemoteLimits::default(),
        )
        .unwrap()
        .with_pending_config(PendingConfig {
            max_response_bytes: 256,
            ..PendingConfig::default()
        });
        let shared = Arc::clone(&runtime.shared);
        let large = json!({
            "witcode_type": "workspace-list-response",
            "requestId": "r1",
            "success": true,
            "result": { "workspaces": vec![json!({"padding": "x".repeat(400)})] }
        });
        let fitted = apply_response_budget(&shared, large, Some("r1"));
        assert_eq!(fitted["witcode_type"], json!("app-error"));
        assert_eq!(fitted["requestId"], json!("r1"));
        assert_eq!(fitted["reason"], json!("unexpected-error"));
        assert!(serialized_len(&fitted) <= 256);
    }

    #[test]
    fn teardown_clears_pending_and_active_terminal() {
        let runtime = crate::platform::web_remote_control::WebRemoteRuntime::with_loopback(
            witcode_web_remote::LoopbackHost::V4,
            0,
            witcode_web_remote::RemoteLimits::default(),
        )
        .expect("valid loopback runtime settings");
        let shared = Arc::clone(&runtime.shared);
        let (cancel_tx, _cancel_rx) = mpsc::channel();
        {
            let mut bridge = lock(&shared.pending_bridge);
            bridge.active_terminal = Some(ActiveTerminal {
                generation: 1,
                connection_id: ConnectionId(1),
            });
            bridge.entries.insert(
                "r1".to_owned(),
                PendingRendererRequest {
                    kind: PendingKind::Reconnect {
                        workspace_key: "ws-key".to_owned(),
                    },
                    connection_id: ConnectionId(1),
                    generation: 1,
                    deadline: Instant::now() + Duration::from_secs(10),
                    _cancel: cancel_tx,
                },
            );
        }
        clear_pending_for_teardown(&shared);
        let bridge = lock(&shared.pending_bridge);
        assert!(bridge.entries.is_empty());
        assert!(bridge.active_terminal.is_none());
    }

    fn shared_for_quota() -> (
        crate::platform::web_remote_control::WebRemoteRuntime,
        Arc<WebRemoteShared>,
    ) {
        let runtime = crate::platform::web_remote_control::WebRemoteRuntime::with_loopback(
            witcode_web_remote::LoopbackHost::V4,
            0,
            witcode_web_remote::RemoteLimits::default(),
        )
        .expect("valid loopback runtime settings");
        let shared = Arc::clone(&runtime.shared);
        (runtime, shared)
    }

    #[test]
    fn sanitize_remote_attachment_filename_cleans_unsafe_forms() {
        assert_eq!(sanitize_remote_attachment_filename(None), None);
        assert_eq!(sanitize_remote_attachment_filename(Some("   ")), None);
        assert_eq!(sanitize_remote_attachment_filename(Some(" . . ")), None);
        assert_eq!(
            sanitize_remote_attachment_filename(Some("CON.txt")).as_deref(),
            Some("_CON.txt")
        );
        assert_eq!(
            sanitize_remote_attachment_filename(Some("com1.a")).as_deref(),
            Some("_com1.a")
        );
        assert_eq!(
            sanitize_remote_attachment_filename(Some("COM0")).as_deref(),
            Some("COM0")
        );
        assert_eq!(
            sanitize_remote_attachment_filename(Some("  notes...  ")).as_deref(),
            Some("notes")
        );
        let cleaned = sanitize_remote_attachment_filename(Some("C:\\Users\\alice/../evil.txt"))
            .expect("sanitized name");
        assert!(!cleaned.contains(['\\', '/', ':']), "cleaned: {cleaned}");
        assert!(cleaned.ends_with("evil.txt"), "cleaned: {cleaned}");
        let long = format!("{}.txt", "a".repeat(200));
        let cleaned = sanitize_remote_attachment_filename(Some(&long)).expect("sanitized name");
        assert_eq!(
            cleaned.chars().count(),
            MAX_REMOTE_ATTACHMENT_FILENAME_CHARS
        );
        assert!(!cleaned.ends_with('.'));
        for reserved in ["CONIN$", "CONOUT$", "clock$"] {
            let cleaned =
                sanitize_remote_attachment_filename(Some(reserved)).expect("sanitized name");
            assert!(
                cleaned.starts_with('_'),
                "{reserved} must be prefixed: {cleaned}"
            );
        }
        let bidi = "note\u{202E}txt.exe";
        let cleaned = sanitize_remote_attachment_filename(Some(bidi)).expect("sanitized name");
        assert_eq!(cleaned, "note-txt.exe");
        let cjk = "中".repeat(100);
        let cleaned = sanitize_remote_attachment_filename(Some(&cjk)).expect("sanitized name");
        assert_eq!(cleaned.len(), MAX_REMOTE_ATTACHMENT_FILENAME_BYTES);
        assert!(cleaned.len() <= MAX_REMOTE_ATTACHMENT_FILENAME_BYTES);
        assert!(cleaned.chars().count() <= MAX_REMOTE_ATTACHMENT_FILENAME_CHARS);
        assert_eq!(cleaned, "中".repeat(80));
    }

    #[test]
    fn build_platform_result_enforces_fixed_failures_and_budget() {
        let ok = build_platform_result(
            "isDockerAvailable",
            "r1",
            Ok(json!(true)),
            DEFAULT_MAX_APP_RESPONSE_BYTES,
        );
        assert_eq!(ok["witcode_type"], json!("platform-response"));
        assert_eq!(ok["requestId"], json!("r1"));
        assert_eq!(ok["method"], json!("isDockerAvailable"));
        assert_eq!(ok["success"], json!(true));
        assert_eq!(ok["result"], json!(true));

        let blank = build_platform_result(
            "isDockerAvailable",
            "r2",
            Err(" \n\u{0007} ".to_owned()),
            DEFAULT_MAX_APP_RESPONSE_BYTES,
        );
        assert_eq!(blank["success"], json!(false));
        assert_eq!(blank["error"], json!("platform method failed"));

        let secret = build_platform_result(
            "listDockerContainers",
            "r3",
            Err("token=supersecret at /home/alice/project".to_owned()),
            DEFAULT_MAX_APP_RESPONSE_BYTES,
        );
        let error = secret["error"].as_str().expect("error string");
        assert!(!error.contains("supersecret"), "error: {error}");
        assert!(!error.contains("/home/alice"), "error: {error}");
        assert!(error.contains("[redacted]"), "error: {error}");
        assert!(error.contains("[path]"), "error: {error}");

        let oversized = build_platform_result(
            "listDockerContainers",
            "r4",
            Ok(json!({"padding": "x".repeat(400)})),
            128,
        );
        assert_eq!(oversized["success"], json!(false));
        assert_eq!(oversized["requestId"], json!("r4"));
        assert_eq!(oversized["method"], json!("listDockerContainers"));
        assert_eq!(oversized["error"], json!(ERROR_PLATFORM_PAYLOAD_TOO_LARGE));
    }

    #[test]
    fn remote_attachment_quota_enforces_limits_and_rolls_back() {
        let (_runtime, shared) = shared_for_quota();
        let now = Instant::now();
        assert!(lock(&shared.attachment_quota)
            .try_reserve(&shared, now, 0)
            .is_none());
        {
            let reservation = lock(&shared.attachment_quota)
                .try_reserve(&shared, now, 10)
                .expect("reservation");
            assert_eq!(lock(&shared.attachment_quota).active(), (1, 10));
            drop(reservation);
        }
        assert_eq!(lock(&shared.attachment_quota).active(), (0, 0));

        let committed = lock(&shared.attachment_quota)
            .try_reserve(&shared, now, 10)
            .expect("reservation");
        committed.commit();
        assert_eq!(lock(&shared.attachment_quota).active(), (1, 10));
        let fills_bytes = lock(&shared.attachment_quota)
            .try_reserve(&shared, now, MAX_REMOTE_ATTACHMENT_BYTES - 10)
            .expect("fills byte quota");
        fills_bytes.commit();
        assert_eq!(
            lock(&shared.attachment_quota).active(),
            (2, MAX_REMOTE_ATTACHMENT_BYTES)
        );
        assert!(lock(&shared.attachment_quota)
            .try_reserve(&shared, now, 1)
            .is_none());

        let (_runtime2, shared2) = shared_for_quota();
        let start = Instant::now();
        let mut held = Vec::new();
        for _ in 0..MAX_REMOTE_ATTACHMENTS_PER_WINDOW {
            held.push(
                lock(&shared2.attachment_quota)
                    .try_reserve(&shared2, start, 1)
                    .expect("within count quota"),
            );
        }
        assert_eq!(
            lock(&shared2.attachment_quota).active(),
            (
                MAX_REMOTE_ATTACHMENTS_PER_WINDOW,
                MAX_REMOTE_ATTACHMENTS_PER_WINDOW
            )
        );
        assert!(lock(&shared2.attachment_quota)
            .try_reserve(&shared2, start, 1)
            .is_none());
        let next_window = start + ATTACHMENT_QUOTA_WINDOW;
        let fresh = lock(&shared2.attachment_quota)
            .try_reserve(&shared2, next_window, 5)
            .expect("window reset");
        assert_eq!(lock(&shared2.attachment_quota).active(), (1, 5));
        // Dropping a reservation from the previous window must not touch the new window.
        drop(held.pop());
        assert_eq!(lock(&shared2.attachment_quota).active(), (1, 5));
        fresh.commit();
    }

    #[test]
    fn remote_temp_attachment_creation_sanitizes_names_and_reports_failures() {
        let root = std::env::temp_dir().join(format!(
            "witcode-remote-attachment-{}",
            uuid::Uuid::new_v4().simple()
        ));
        let request = files::TempTextAttachmentRequest {
            text: "hello attachment".to_owned(),
            filename: Some("CON.txt".to_owned()),
        };
        let result = create_remote_temp_attachment_in(&root, &request, "2026-01-02")
            .expect("attachment created");
        assert!(result.filename.starts_with("_CON-"), "{}", result.filename);
        assert!(result.filename.ends_with(".txt"), "{}", result.filename);
        assert_eq!(result.mime_type, "text/plain");
        assert_eq!(result.size_bytes, "hello attachment".len());
        let local = Path::new(&result.local_path);
        assert_eq!(std::fs::read_to_string(local).unwrap(), "hello attachment");
        assert!(local.starts_with(
            root.join("tmp")
                .join("paste-attachments")
                .join("2026-01-02")
        ));

        let traversal = files::TempTextAttachmentRequest {
            text: "x".to_owned(),
            filename: Some("../../escape/evil.txt".to_owned()),
        };
        let created = create_remote_temp_attachment_in(&root, &traversal, "2026-01-02")
            .expect("traversal name is flattened");
        assert!(
            !created.filename.contains(['/', '\\']),
            "{}",
            created.filename
        );
        let created_path = Path::new(&created.local_path);
        assert!(created_path.starts_with(root.join("tmp").join("paste-attachments")));
        assert_eq!(created_path.parent(), local.parent());

        let _ = std::fs::remove_dir_all(&root);

        let file_root = std::env::temp_dir().join(format!(
            "witcode-remote-attachment-file-{}",
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::write(&file_root, b"not a directory").unwrap();
        let error = create_remote_temp_attachment_in(&file_root, &request, "2026-01-02")
            .expect_err("directory creation fails");
        assert!(
            error.starts_with("failed to create attachment directory"),
            "{error}"
        );
        let _ = std::fs::remove_file(&file_root);
    }

    #[test]
    fn remote_temp_attachment_retries_only_on_already_exists_and_fits_byte_budget() {
        use std::cell::Cell;

        let root = std::env::temp_dir().join(format!(
            "witcode-remote-attachment-retry-{}",
            uuid::Uuid::new_v4().simple()
        ));
        let request = files::TempTextAttachmentRequest {
            text: "retry body".to_owned(),
            filename: Some("中".repeat(100)),
        };

        // A collision (AlreadyExists) retries up to 3 attempts total, then fails explicitly.
        let calls = Cell::new(0usize);
        let mut always_collide = |_path: &Path| -> std::io::Result<std::fs::File> {
            calls.set(calls.get() + 1);
            Err(std::io::Error::new(
                std::io::ErrorKind::AlreadyExists,
                "collision",
            ))
        };
        let error =
            create_remote_temp_attachment_with(&root, &request, "2026-01-02", &mut always_collide)
                .expect_err("collisions must exhaust retries");
        assert!(
            error.starts_with("failed to create temporary text attachment"),
            "{error}"
        );
        assert_eq!(calls.get(), MAX_REMOTE_ATTACHMENT_CREATE_ATTEMPTS);

        // Permission errors are not collisions: fail immediately after one attempt.
        let calls = Cell::new(0usize);
        let mut denied = |_path: &Path| -> std::io::Result<std::fs::File> {
            calls.set(calls.get() + 1);
            Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "denied",
            ))
        };
        let error = create_remote_temp_attachment_with(&root, &request, "2026-01-02", &mut denied)
            .expect_err("permission errors must not retry");
        assert!(
            error.starts_with("failed to create temporary text attachment"),
            "{error}"
        );
        assert_eq!(calls.get(), 1);

        // Real creation with a long CJK name stays within the byte budget and suffix room.
        let created = create_remote_temp_attachment_in(&root, &request, "2026-01-02")
            .expect("attachment created");
        let name_bytes = created.filename.len();
        assert_eq!(name_bytes, 253, "{}", created.filename);
        assert!(
            name_bytes <= 255,
            "component exceeds 255 bytes: {name_bytes}"
        );
        assert!(created.filename.ends_with(".txt"), "{}", created.filename);
        assert!(
            created.filename.starts_with(&"中".repeat(80)),
            "{}",
            created.filename
        );
        assert_eq!(
            std::fs::read_to_string(&created.local_path).unwrap(),
            "retry body"
        );

        // One collision followed by success returns the created file on attempt 2.
        let calls = Cell::new(0usize);
        let root_two = root.join("second-attempt");
        let mut one_collision = |path: &Path| -> std::io::Result<std::fs::File> {
            calls.set(calls.get() + 1);
            if calls.get() == 1 {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::AlreadyExists,
                    "collision",
                ));
            }
            std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(path)
        };
        let created = create_remote_temp_attachment_with(
            &root_two,
            &request,
            "2026-01-02",
            &mut one_collision,
        )
        .expect("second attempt succeeds");
        assert_eq!(calls.get(), 2);
        assert!(created.local_path.ends_with(&created.filename));

        let _ = std::fs::remove_dir_all(&root);
    }
}
