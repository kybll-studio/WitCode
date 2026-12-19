//! WebView peers for the native host channel hubs.
//!
//! `witcode-host` exposes three request/response hubs
//! ([`witcode_host::extensions::backend::HostChannelHub`]): `plugin-ui`,
//! `extension-host` and `session-agent`.  Until now the Tauri shell never
//! subscribed a peer, so every request failed with the host's built-in
//! `unavailable` error.  This module connects a WebView (the renderer) as a
//! peer through two Tauri events and three commands:
//!
//! - Rust -> JS: one `*-request` event per role with
//!   `{ requestId, method, params }`, and one `*-notification` event with
//!   `{ method, params }`.
//! - JS -> Rust: `witcode_hub_peer_connect` / `witcode_hub_peer_disconnect` /
//!   `witcode_hub_peer_respond`; `witcode_hub_peer_status` reports the peer state.
//!
//! Everything stays fail-closed:
//!
//! - a response is accepted only for a request this bridge actually received
//!   and only from the window that owns the subscription;
//! - if the request event cannot be delivered to the WebView, the request is
//!   failed immediately with `unavailable` instead of waiting for the timeout;
//! - closing the window or replacing the peer disposes the hub subscription,
//!   which makes the hub fail all in-flight requests with `unavailable`.
//!
//! `plugin-ui` host methods: MCP App `callTool` / `subscribeResource` /
//! `unsubscribeResource` (and the `cancelToolCall` notification) are answered
//! in-process by [`HostPluginUiExecutor`] through the host
//! [`witcode_host::HostServices`] MCP runtime instead of round-tripping into the
//! renderer. Executing them in the WebView peer would recurse through
//! `plugin-ui-bridge` and bypass the host ownership checks; every request must
//! name a registered MCP App instance and a `plugin:<pluginId>:<serverName>`
//! that the plugin actually declares, otherwise it is rejected fail-closed
//! with a readable error. The WebView peer keeps defensive `unavailable`
//! handlers for those methods.
//!
//! There is deliberately no generic "request from WebView into the hub" or
//! "notify" command: the WebView peers only answer host requests, while the
//! renderer -> host direction already uses the RPC connection and the platform
//! bridge.  Adding a generic command would widen the attack surface without a
//! current caller.

use std::collections::{BTreeMap, HashMap};
use std::path::Path;
#[cfg(test)]
use std::sync::atomic::AtomicBool;
use std::sync::atomic::{AtomicU8, Ordering as AtomicOrdering};
use std::sync::{Arc, Mutex, MutexGuard, Weak};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value as Json};
use tauri::{AppHandle, Emitter, Manager, State, WebviewWindow, Window, WindowEvent};
use witcode_host::extensions::backend::{HostChannelHub, HostChannelListener, HostChannelMessage};
use witcode_host::witcode_mcp::{
    to_mcp_tool_name, CallToolResult, CancelToken, McpError, McpManager, McpManagerEvent,
};
use witcode_host::{HostMcpWorkspaceHandle, HostServices};

use crate::host::HostState;

pub const PLUGIN_UI_REQUEST_EVENT: &str = "witcode://plugin-ui-request";
pub const PLUGIN_UI_NOTIFICATION_EVENT: &str = "witcode://plugin-ui-notification";
pub const EXTENSION_HOST_REQUEST_EVENT: &str = "witcode://extension-host-request";
pub const EXTENSION_HOST_NOTIFICATION_EVENT: &str = "witcode://extension-host-notification";
pub const SESSION_REQUEST_EVENT: &str = "witcode://session-request";
pub const SESSION_NOTIFICATION_EVENT: &str = "witcode://session-notification";

/// Peer roles exposed by [`HostServices`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum HubPeerRole {
    PluginUi,
    ExtensionHost,
    SessionAgent,
}

impl HubPeerRole {
    pub fn parse(value: &str) -> Result<Self, String> {
        match value {
            "plugin-ui" => Ok(Self::PluginUi),
            "extension-host" => Ok(Self::ExtensionHost),
            "session-agent" => Ok(Self::SessionAgent),
            other => Err(format!("unknown hub peer role: {other}")),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::PluginUi => "plugin-ui",
            Self::ExtensionHost => "extension-host",
            Self::SessionAgent => "session-agent",
        }
    }

    pub fn request_event(self) -> &'static str {
        match self {
            Self::PluginUi => PLUGIN_UI_REQUEST_EVENT,
            Self::ExtensionHost => EXTENSION_HOST_REQUEST_EVENT,
            Self::SessionAgent => SESSION_REQUEST_EVENT,
        }
    }

    pub fn notification_event(self) -> &'static str {
        match self {
            Self::PluginUi => PLUGIN_UI_NOTIFICATION_EVENT,
            Self::ExtensionHost => EXTENSION_HOST_NOTIFICATION_EVENT,
            Self::SessionAgent => SESSION_NOTIFICATION_EVENT,
        }
    }

    fn hub(self, services: &HostServices) -> &Arc<HostChannelHub> {
        match self {
            Self::PluginUi => services.plugin_ui_hub(),
            Self::ExtensionHost => services.extension_host_hub(),
            Self::SessionAgent => services.session_hub(),
        }
    }
}

/// State returned by connect / disconnect / status commands.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HubPeerStatus {
    pub role: String,
    pub connected: bool,
    pub owner_label: Option<String>,
    /// Increments on every successful (re)connect; 0 means "never connected".
    pub generation: u64,
    /// Requests emitted to this WebView that have not been answered yet.
    pub pending_count: usize,
    /// Listeners currently subscribed to the underlying hub (may include peers
    /// that did not come from the WebView, e.g. a future supervisor).
    pub listener_count: usize,
}

/// One response from the WebView. Exactly one of success / error is carried by
/// the tagged `kind`, so a successful `null` result stays distinguishable from
/// a missing result.
#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum HubPeerOutcome {
    Result { result: Json },
    Error { code: String, message: String },
}

/// Event sink used by [`HubPeerBridge`]. Injectable so the bridge can be tested
/// without a Tauri application handle.
pub trait HubPeerEventSink: Send + Sync {
    fn emit(&self, window_label: &str, event: &str, payload: Json) -> Result<(), String>;
}

/// Tauri implementation: deliver events only to the window that owns the peer.
pub struct TauriHubPeerSink {
    app: AppHandle,
}

impl TauriHubPeerSink {
    pub fn new(app: AppHandle) -> Self {
        Self { app }
    }
}

impl HubPeerEventSink for TauriHubPeerSink {
    fn emit(&self, window_label: &str, event: &str, payload: Json) -> Result<(), String> {
        self.app
            .emit_to(window_label, event, payload)
            .map_err(|error| format!("failed to emit {event} to window {window_label}: {error}"))
    }
}

type DisposeCallback = Box<dyn FnOnce() + Send + Sync + 'static>;

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Response handle for a hub request that was answered by the native host
/// instead of being forwarded to the WebView peer.
#[derive(Clone)]
pub struct HostRequestResponder {
    hub: Arc<HostChannelHub>,
    request_id: u64,
}

impl HostRequestResponder {
    fn new(hub: Arc<HostChannelHub>, request_id: u64) -> Self {
        Self { hub, request_id }
    }

    pub fn ok(&self, result: Json) -> bool {
        self.hub.respond_ok(self.request_id, result)
    }

    pub fn err(&self, code: &str, message: impl Into<String>) -> bool {
        let code = code.trim();
        let code = if code.is_empty() { "failed" } else { code };
        let code: String = code.chars().take(128).collect();
        let message = message.into();
        let message = message.trim();
        let message = if message.is_empty() {
            "Plugin UI host request failed"
        } else {
            message
        };
        let message: String = message.chars().take(8192).collect();
        self.hub.respond_err(self.request_id, code, message)
    }
}

/// Native executor for `plugin-ui` host methods that must not be answered by
/// the WebView (tool calls, resource subscriptions and cancellation).
pub trait PluginUiHostExecutor: Send + Sync {
    fn call_tool(&self, _request_id: u64, _params: Json, _responder: HostRequestResponder);
    fn cancel_tool_call(&self, _params: Json);
    fn subscribe_resource(&self, _request_id: u64, _params: Json, _responder: HostRequestResponder);
    fn unsubscribe_resource(
        &self,
        _request_id: u64,
        _params: Json,
        _responder: HostRequestResponder,
    );
    /// A non-intercepted request is about to be emitted to the WebView peer.
    /// `timeout` is the hub's request timeout, used to expire the pending
    /// candidate if no response arrives in time.
    fn forwarded_request(
        &self,
        _request_id: u64,
        _method: &str,
        _params: &Json,
        _timeout: Duration,
    ) {
    }
    /// The WebView answered a non-intercepted request (or delivery failed).
    fn forwarded_response(&self, _request_id: u64, _outcome: &HubPeerOutcome) {}
    /// A forwarded request expired (hub timeout) before a valid response; the
    /// executor must drop any pending candidate/ledger entry for it.
    fn expire_forwarded_request(&self, _request_id: u64) {}
    /// Drops all expired forwarded-request candidates (timeout sweep).
    fn prune_expired(&self) {}
    /// The peer connection was replaced or torn down.
    fn reset(&self) {}
}

fn is_plugin_ui_host_method(method: &str) -> bool {
    matches!(
        method,
        "callTool" | "subscribeResource" | "unsubscribeResource"
    )
}

struct HubPeerInner {
    connected: bool,
    owner_label: Option<String>,
    generation: u64,
    hub: Option<Arc<HostChannelHub>>,
    /// Dropping the subscription disconnects the peer; keeping an explicit
    /// callback lets `disconnect` dispose it eagerly and break the hub link.
    dispose: Option<DisposeCallback>,
    /// Request ids delivered to this WebView and not answered yet, mapped to
    /// the instant after which the hub will have timed the request out.
    pending: HashMap<u64, Instant>,
}

impl HubPeerInner {
    fn new() -> Self {
        Self {
            connected: false,
            owner_label: None,
            generation: 0,
            hub: None,
            dispose: None,
            pending: HashMap::new(),
        }
    }

    fn take_expired_pending(&mut self, now: Instant) -> Vec<u64> {
        let mut expired = Vec::new();
        self.pending.retain(|request_id, expires_at| {
            if *expires_at <= now {
                expired.push(*request_id);
                false
            } else {
                true
            }
        });
        expired
    }
}

/// One WebView peer for one hub role.
pub struct HubPeerBridge {
    role: HubPeerRole,
    sink: Arc<dyn HubPeerEventSink>,
    inner: Mutex<HubPeerInner>,
    plugin_ui_executor: Arc<Mutex<Option<Arc<dyn PluginUiHostExecutor>>>>,
}

impl std::fmt::Debug for HubPeerBridge {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let inner = lock(&self.inner);
        formatter
            .debug_struct("HubPeerBridge")
            .field("role", &self.role)
            .field("connected", &inner.connected)
            .field("owner_label", &inner.owner_label)
            .field("generation", &inner.generation)
            .field("pending", &inner.pending.len())
            .finish()
    }
}

impl HubPeerBridge {
    fn new(
        role: HubPeerRole,
        sink: Arc<dyn HubPeerEventSink>,
        plugin_ui_executor: Arc<Mutex<Option<Arc<dyn PluginUiHostExecutor>>>>,
    ) -> Self {
        Self {
            role,
            sink,
            inner: Mutex::new(HubPeerInner::new()),
            plugin_ui_executor,
        }
    }

    fn plugin_ui_executor(&self) -> Option<Arc<dyn PluginUiHostExecutor>> {
        if self.role != HubPeerRole::PluginUi {
            return None;
        }
        lock(&self.plugin_ui_executor).clone()
    }

    /// Subscribes this WebView as the peer. An existing subscription for the
    /// same role is replaced; the old subscription is disposed after the new
    /// one is installed, so in-flight requests fail with `unavailable`.
    fn connect(self: &Arc<Self>, hub: Arc<HostChannelHub>, owner_label: &str) -> HubPeerStatus {
        let mut guard = lock(&self.inner);
        let previous = guard.dispose.take();
        guard.connected = false;
        guard.pending.clear();
        let generation = guard.generation.wrapping_add(1).max(1);
        guard.generation = generation;
        // No message can pass the generation check while `guard` is held, so
        // resetting the native executor here cannot race with a new request.
        if let Some(executor) = self.plugin_ui_executor() {
            executor.reset();
        }

        let weak: Weak<Self> = Arc::downgrade(self);
        let listener_hub = Arc::clone(&hub);
        let listener_role = self.role;
        let listener: HostChannelListener = Arc::new(move |message| {
            let Some(bridge) = weak.upgrade() else {
                if let HostChannelMessage::Request {
                    request_id, method, ..
                } = message
                {
                    let _ = listener_hub.respond_err(
                        request_id,
                        "unavailable",
                        format!(
                            "{} peer is no longer attached: cannot deliver `{method}`",
                            listener_role.as_str()
                        ),
                    );
                }
                return;
            };
            bridge.handle_message(message, generation, &listener_hub);
        });
        let subscription = hub.subscribe(listener);
        let dispose: DisposeCallback = Box::new(move || subscription.dispose());

        guard.hub = Some(Arc::clone(&hub));
        guard.dispose = Some(dispose);
        guard.connected = true;
        guard.owner_label = Some(owner_label.to_owned());
        drop(guard);

        // `src-tauri` has no direct async timer dependency, so use a tiny
        // detached sweeper thread that only holds a Weak bridge and exits as
        // soon as the generation changes, the peer disconnects or the bridge
        // is dropped.
        let weak_bridge: Weak<Self> = Arc::downgrade(self);
        let prune_hub = Arc::clone(&hub);
        let _ = std::thread::Builder::new()
            .name("witcode-hub-peer-prune".to_owned())
            .spawn(move || loop {
                let timeout = prune_hub.timeout();
                let interval = (timeout / 4)
                    .max(Duration::from_millis(10))
                    .min(Duration::from_millis(500));
                std::thread::sleep(interval);
                let Some(bridge) = weak_bridge.upgrade() else {
                    break;
                };
                if !bridge.prune_generation(generation) {
                    break;
                }
            });

        if let Some(previous) = previous {
            previous();
        }
        self.status()
    }

    /// Drops `pending` entries whose hub timeout already elapsed and informs
    /// the native executor so its candidate tables are cleaned as well.
    fn expire_forwarded_ids(&self, ids: &[u64]) {
        if ids.is_empty() {
            return;
        }
        if let Some(executor) = self.plugin_ui_executor() {
            for request_id in ids {
                executor.expire_forwarded_request(*request_id);
            }
        }
    }

    fn prune_generation(&self, generation: u64) -> bool {
        let expired = {
            let mut guard = lock(&self.inner);
            if !guard.connected || guard.generation != generation {
                return false;
            }
            guard.take_expired_pending(Instant::now())
        };
        self.expire_forwarded_ids(&expired);
        if let Some(executor) = self.plugin_ui_executor() {
            executor.prune_expired();
        }
        true
    }

    fn prune_now(&self) {
        let expired = {
            let mut guard = lock(&self.inner);
            guard.take_expired_pending(Instant::now())
        };
        self.expire_forwarded_ids(&expired);
        if let Some(executor) = self.plugin_ui_executor() {
            executor.prune_expired();
        }
    }

    fn handle_message(
        &self,
        message: HostChannelMessage,
        generation: u64,
        hub: &Arc<HostChannelHub>,
    ) {
        match message {
            HostChannelMessage::Request {
                request_id,
                method,
                params,
            } => {
                let (owner_label, executor) = {
                    let mut guard = lock(&self.inner);
                    if !guard.connected || guard.generation != generation {
                        drop(guard);
                        let _ = hub.respond_err(
                            request_id,
                            "unavailable",
                            format!(
                                "{} peer connection was replaced before `{method}` was delivered",
                                self.role.as_str()
                            ),
                        );
                        return;
                    }
                    if self.role == HubPeerRole::PluginUi && is_plugin_ui_host_method(&method) {
                        let Some(executor) = self.plugin_ui_executor() else {
                            drop(guard);
                            let _ = hub.respond_err(
                                request_id,
                                "unavailable",
                                format!(
                                    "Plugin UI host executor is unavailable in this runtime: cannot execute `{method}`"
                                ),
                            );
                            return;
                        };
                        let responder = HostRequestResponder::new(Arc::clone(hub), request_id);
                        match method.as_str() {
                            "callTool" => executor.call_tool(request_id, params, responder),
                            "subscribeResource" => {
                                executor.subscribe_resource(request_id, params, responder)
                            }
                            "unsubscribeResource" => {
                                executor.unsubscribe_resource(request_id, params, responder)
                            }
                            _ => unreachable!("method checked by is_plugin_ui_host_method"),
                        }
                        return;
                    }
                    let executor = self.plugin_ui_executor();
                    let expires_at = Instant::now()
                        .checked_add(hub.timeout())
                        .unwrap_or_else(Instant::now);
                    guard.pending.insert(request_id, expires_at);
                    let owner_label = guard
                        .owner_label
                        .clone()
                        .unwrap_or_else(|| "main".to_owned());
                    (owner_label, executor)
                };
                let payload = json!({
                    "requestId": request_id,
                    "method": method,
                    "params": params,
                });
                if let Some(executor) = &executor {
                    executor.forwarded_request(
                        request_id,
                        &method,
                        &payload["params"],
                        hub.timeout(),
                    );
                }
                if let Err(error) = self
                    .sink
                    .emit(&owner_label, self.role.request_event(), payload)
                {
                    lock(&self.inner).pending.remove(&request_id);
                    let outcome = HubPeerOutcome::Error {
                        code: "unavailable".to_owned(),
                        message: format!(
                            "failed to deliver `{method}` to the {} WebView peer: {error}",
                            self.role.as_str()
                        ),
                    };
                    if let Some(executor) = &executor {
                        executor.forwarded_response(request_id, &outcome);
                    }
                    if let HubPeerOutcome::Error { code, message } = outcome {
                        let _ = hub.respond_err(request_id, code, message);
                    }
                }
            }
            HostChannelMessage::Notification { method, params } => {
                let owner_label = {
                    let guard = lock(&self.inner);
                    if !guard.connected || guard.generation != generation {
                        return;
                    }
                    if self.role == HubPeerRole::PluginUi && method == "cancelToolCall" {
                        if let Some(executor) = self.plugin_ui_executor() {
                            executor.cancel_tool_call(params);
                        }
                        return;
                    }
                    guard
                        .owner_label
                        .clone()
                        .unwrap_or_else(|| "main".to_owned())
                };
                let payload = json!({ "method": method, "params": params });
                if let Err(error) =
                    self.sink
                        .emit(&owner_label, self.role.notification_event(), payload)
                {
                    eprintln!(
                        "witcode: failed to deliver {} notification `{method}`: {error}",
                        self.role.as_str()
                    );
                }
            }
        }
    }

    /// Answers a request previously emitted to this WebView.
    ///
    /// Returns `Ok(false)` when the request id was never delivered to this
    /// bridge (for example an answer that arrived after a timeout), matching the
    /// hub's "already answered or unknown" semantics. Unknown ids are never
    /// forwarded to the hub, so one peer cannot answer another peer's request.
    fn respond(
        &self,
        owner_label: &str,
        request_id: u64,
        outcome: HubPeerOutcome,
    ) -> Result<bool, String> {
        if let HubPeerOutcome::Error { code, message } = &outcome {
            if code.trim().is_empty() {
                return Err("hub peer response error code must not be empty".to_owned());
            }
            if message.trim().is_empty() {
                return Err("hub peer response error message must not be empty".to_owned());
            }
            if code.chars().count() > 128 || message.chars().count() > 8192 {
                return Err("hub peer response error is too large".to_owned());
            }
        }

        let (hub, executor, expired_ids, pending_present) = {
            let mut guard = lock(&self.inner);
            let expired_ids = guard.take_expired_pending(Instant::now());
            if !guard.connected {
                let executor = self.plugin_ui_executor();
                drop(guard);
                if let Some(executor) = executor {
                    for request_id in expired_ids {
                        executor.expire_forwarded_request(request_id);
                    }
                }
                return Err(format!("{} hub peer is not connected", self.role.as_str()));
            }
            if guard.owner_label.as_deref() != Some(owner_label) {
                let executor = self.plugin_ui_executor();
                drop(guard);
                if let Some(executor) = executor {
                    for request_id in expired_ids {
                        executor.expire_forwarded_request(request_id);
                    }
                }
                return Err(format!(
                    "{} hub peer is owned by another window",
                    self.role.as_str()
                ));
            }
            let pending_present = guard.pending.remove(&request_id).is_some();
            let executor = self.plugin_ui_executor();
            let hub = guard
                .hub
                .clone()
                .ok_or_else(|| format!("{} hub peer has no hub", self.role.as_str()))?;
            (hub, executor, expired_ids, pending_present)
        };

        if let Some(executor) = &executor {
            for expired in expired_ids {
                executor.expire_forwarded_request(expired);
            }
        }
        if !pending_present {
            // Late or duplicate response: never feed it to the executor
            // ledger, and drop any stale candidate for this id.
            if let Some(executor) = &executor {
                executor.expire_forwarded_request(request_id);
            }
            return Ok(false);
        }
        // The hub is the source of truth for whether the caller still awaits
        // this response. Let it accept the outcome first and only then apply
        // the executor ledger side effects (register/recycle), so a response
        // that arrived after the hub timed out or cancelled cannot mutate the
        // instance ledger.
        let accepted = match &outcome {
            HubPeerOutcome::Result { result } => hub.respond_ok(request_id, result.clone()),
            HubPeerOutcome::Error { code, message } => {
                hub.respond_err(request_id, code.clone(), message.clone())
            }
        };
        if let Some(executor) = &executor {
            if accepted {
                executor.forwarded_response(request_id, &outcome);
            } else {
                executor.expire_forwarded_request(request_id);
            }
        }
        Ok(accepted)
    }

    fn disconnect_impl(
        &self,
        owner_label: Option<&str>,
        strict: bool,
    ) -> Result<HubPeerStatus, String> {
        let (dispose, executor) = {
            let mut guard = lock(&self.inner);
            if let Some(owner) = owner_label {
                if guard.connected && guard.owner_label.as_deref() != Some(owner) {
                    if strict {
                        return Err(format!(
                            "{} hub peer is owned by another window",
                            self.role.as_str()
                        ));
                    }
                    return Ok(self.status_locked(&guard));
                }
                if !guard.connected && strict {
                    return Ok(self.status_locked(&guard));
                }
            }
            guard.connected = false;
            guard.owner_label = None;
            guard.hub = None;
            guard.pending.clear();
            let dispose = guard.dispose.take();
            let executor = if dispose.is_some() {
                self.plugin_ui_executor()
            } else {
                None
            };
            (dispose, executor)
        };
        if let Some(executor) = executor {
            executor.reset();
        }
        if let Some(dispose) = dispose {
            dispose();
        }
        Ok(self.status())
    }

    fn status_locked(&self, guard: &MutexGuard<'_, HubPeerInner>) -> HubPeerStatus {
        HubPeerStatus {
            role: self.role.as_str().to_owned(),
            connected: guard.connected,
            owner_label: guard.owner_label.clone(),
            generation: guard.generation,
            pending_count: guard.pending.len(),
            listener_count: guard
                .hub
                .as_ref()
                .map(|hub| hub.listener_count())
                .unwrap_or(0),
        }
    }

    fn status(&self) -> HubPeerStatus {
        self.prune_now();
        let guard = lock(&self.inner);
        self.status_locked(&guard)
    }

    /// Explicit disconnect from the owning window. Disconnecting an already
    /// disconnected peer is a successful no-op.
    fn disconnect(&self, owner_label: &str) -> Result<HubPeerStatus, String> {
        self.disconnect_impl(Some(owner_label), true)
    }

    /// Cleanup when a window is destroyed. Never tears down another window's
    /// peer (roles are single-peer today, but the check keeps that explicit).
    fn disconnect_if_owner(&self, owner_label: &str) {
        let _ = self.disconnect_impl(Some(owner_label), false);
    }
}

/// Registry of one bridge per role.
pub struct HubPeerManager {
    sink: Arc<dyn HubPeerEventSink>,
    bridges: Mutex<HashMap<HubPeerRole, Arc<HubPeerBridge>>>,
    plugin_ui_executor: Arc<Mutex<Option<Arc<dyn PluginUiHostExecutor>>>>,
}

impl HubPeerManager {
    pub fn new(sink: Arc<dyn HubPeerEventSink>) -> Self {
        Self {
            sink,
            bridges: Mutex::new(HashMap::new()),
            plugin_ui_executor: Arc::new(Mutex::new(None)),
        }
    }

    /// Installs the native executor for `plugin-ui` host methods. Replacing an
    /// executor resets the previous one so in-flight calls and subscriptions
    /// are cancelled instead of leaking across connections.
    pub fn install_plugin_ui_executor(&self, executor: Arc<dyn PluginUiHostExecutor>) {
        let previous = lock(&self.plugin_ui_executor).replace(executor);
        if let Some(previous) = previous {
            previous.reset();
        }
    }

    fn bridge(&self, role: HubPeerRole) -> Arc<HubPeerBridge> {
        let mut bridges = lock(&self.bridges);
        Arc::clone(bridges.entry(role).or_insert_with(|| {
            Arc::new(HubPeerBridge::new(
                role,
                Arc::clone(&self.sink),
                Arc::clone(&self.plugin_ui_executor),
            ))
        }))
    }

    pub fn connect(
        &self,
        role: HubPeerRole,
        hub: Arc<HostChannelHub>,
        owner_label: &str,
    ) -> Result<HubPeerStatus, String> {
        if hub.role() != role.as_str() {
            return Err(format!(
                "hub role mismatch: expected {}, got {}",
                role.as_str(),
                hub.role()
            ));
        }
        Ok(self.bridge(role).connect(hub, owner_label))
    }

    pub fn disconnect(
        &self,
        role: HubPeerRole,
        owner_label: &str,
    ) -> Result<HubPeerStatus, String> {
        self.bridge(role).disconnect(owner_label)
    }

    pub fn respond(
        &self,
        role: HubPeerRole,
        owner_label: &str,
        request_id: u64,
        outcome: HubPeerOutcome,
    ) -> Result<bool, String> {
        self.bridge(role).respond(owner_label, request_id, outcome)
    }

    pub fn status(&self, role: HubPeerRole) -> HubPeerStatus {
        self.bridge(role).status()
    }

    /// Disposes every peer owned by `window_label`.
    pub fn disconnect_for_window(&self, window_label: &str) {
        let bridges: Vec<Arc<HubPeerBridge>> = lock(&self.bridges).values().cloned().collect();
        for bridge in bridges {
            bridge.disconnect_if_owner(window_label);
        }
    }
}

/// Subscribes the calling WebView as the peer for `role`.
#[tauri::command]
pub async fn witcode_hub_peer_connect(
    window: WebviewWindow,
    manager: State<'_, Arc<HubPeerManager>>,
    host_state: State<'_, HostState>,
    role: String,
) -> Result<HubPeerStatus, String> {
    let role = HubPeerRole::parse(&role)?;
    let services = host_state.services()?;
    if role == HubPeerRole::PluginUi {
        manager
            .install_plugin_ui_executor(Arc::new(HostPluginUiExecutor::new(Arc::clone(&services))));
    }
    let hub = Arc::clone(role.hub(&services));
    manager.connect(role, hub, window.label())
}

/// Disposes the calling window's peer subscription.
#[tauri::command]
pub fn witcode_hub_peer_disconnect(
    window: WebviewWindow,
    manager: State<'_, Arc<HubPeerManager>>,
    role: String,
) -> Result<HubPeerStatus, String> {
    let role = HubPeerRole::parse(&role)?;
    manager.disconnect(role, window.label())
}

/// Delivers one response for a request emitted on the role's `*-request` event.
#[tauri::command]
pub fn witcode_hub_peer_respond(
    window: WebviewWindow,
    manager: State<'_, Arc<HubPeerManager>>,
    role: String,
    request_id: u64,
    outcome: HubPeerOutcome,
) -> Result<bool, String> {
    let role = HubPeerRole::parse(&role)?;
    manager.respond(role, window.label(), request_id, outcome)
}

/// Reports the current peer state (connectivity, owner, pending requests).
#[tauri::command]
pub fn witcode_hub_peer_status(
    manager: State<'_, Arc<HubPeerManager>>,
    role: String,
) -> Result<HubPeerStatus, String> {
    let role = HubPeerRole::parse(&role)?;
    Ok(manager.status(role))
}

/// Window teardown hook. Must be called from `on_window_event`.
pub fn handle_window_event<R: tauri::Runtime>(window: &Window<R>, event: &WindowEvent) {
    if matches!(event, WindowEvent::Destroyed) {
        if let Some(manager) = window.app_handle().try_state::<Arc<HubPeerManager>>() {
            manager.disconnect_for_window(window.label());
        }
    }
}

// ── Native plugin-ui host executor ──────────────────────────────────────────

const MAX_WORKSPACE_PATH_CHARS: usize = 4096;
const MAX_WORKSPACE_IDENTITY_CHARS: usize = 4096;
const MAX_SESSION_ID_CHARS: usize = 512;
const MAX_PLUGIN_ID_CHARS: usize = 4096;
const MAX_SERVER_NAME_CHARS: usize = 4096;
const MAX_INSTANCE_RUNTIME_ID_CHARS: usize = 4096;
const MAX_INSTANCE_TOKEN_CHARS: usize = 16_384;
const MAX_TOOL_NAME_CHARS: usize = 4096;
const MAX_CALL_ID_CHARS: usize = 128;
/// Maximum serialized JSON size of `callTool.arguments`.
const MAX_ARGUMENTS_BYTES: usize = 1024 * 1024;
const MAX_SCOPE_ID_CHARS: usize = 256;
const MAX_URI_CHARS: usize = 2048;

/// Per-call timeout enforced by the executor. Kept below the hub's 30 second
/// request timeout so the caller receives the specific `timeout` error.
const PLUGIN_UI_DEFAULT_CALL_TIMEOUT: Duration = Duration::from_secs(25);

const SCOPE_KEYS: &[&str] = &[
    "workspacePath",
    "workspaceIdentity",
    "instance",
    "sessionId",
    "pluginId",
    "serverName",
];

#[derive(Debug, Clone)]
struct HostExecError {
    code: &'static str,
    message: String,
}

impl HostExecError {
    fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct InstanceId {
    runtime_id: String,
    generation: i64,
    app_identity: String,
    token: String,
}

impl InstanceId {
    fn to_json(&self) -> Json {
        json!({
            "runtimeId": self.runtime_id,
            "generation": self.generation,
            "appIdentity": self.app_identity,
            "token": self.token,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct PluginScope {
    workspace_path: String,
    workspace_identity: Option<String>,
    instance: InstanceId,
    session_id: String,
    plugin_id: String,
    server_name: String,
}

impl PluginScope {
    fn workspace_key(&self) -> String {
        normalized_identity(self.workspace_identity.as_deref())
            .unwrap_or(&self.workspace_path)
            .to_owned()
    }

    fn to_json(&self) -> Json {
        let mut object = Map::new();
        object.insert(
            "workspacePath".to_owned(),
            Json::String(self.workspace_path.clone()),
        );
        if let Some(identity) = &self.workspace_identity {
            object.insert(
                "workspaceIdentity".to_owned(),
                Json::String(identity.clone()),
            );
        }
        object.insert("instance".to_owned(), self.instance.to_json());
        object.insert(
            "sessionId".to_owned(),
            Json::String(self.session_id.clone()),
        );
        object.insert("pluginId".to_owned(), Json::String(self.plugin_id.clone()));
        object.insert(
            "serverName".to_owned(),
            Json::String(self.server_name.clone()),
        );
        Json::Object(object)
    }
}

#[derive(Debug, Clone)]
struct CallToolRequest {
    scope: PluginScope,
    tool_name: String,
    arguments: Map<String, Json>,
    call_id: String,
}

#[derive(Debug, Clone)]
struct ResourceSubscriptionRequest {
    scope: PluginScope,
    scope_id: String,
    generation: i64,
    uri: String,
}

#[derive(Debug, Clone, Copy)]
struct SubscriptionCommit {
    added_subscriber: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct ToolCallKey {
    session_id: String,
    instance_token: String,
    call_id: String,
}

struct ActiveCall {
    id: u64,
    scope: PluginScope,
    cancel: CancelToken,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct ManagedKey {
    workspace_key: String,
    server_name: String,
    uri: String,
}

struct ManagedSubscription {
    manager: McpManager,
    subscribers: Vec<ResourceSubscriber>,
}

#[derive(Debug, Clone)]
struct ResourceSubscriber {
    scope: PluginScope,
    scope_id: String,
    generation: i64,
    uri: String,
}

impl ResourceSubscriber {
    fn same_request(&self, request: &ResourceSubscriptionRequest) -> bool {
        self.scope == request.scope
            && self.scope_id == request.scope_id
            && self.generation == request.generation
            && self.uri == request.uri
    }

    fn same_subscriber(&self, other: &Self) -> bool {
        self.scope == other.scope
            && self.scope_id == other.scope_id
            && self.generation == other.generation
            && self.uri == other.uri
    }
}

fn restore_unsubscribed_subscribers(
    state: &mut ExecutorState,
    key: &ManagedKey,
    removed: ManagedSubscription,
) {
    if let Some(existing) = state.subscriptions.get_mut(key) {
        // A concurrent new subscription may have occupied the same key while
        // the remote unsubscribe was in flight. Keep it and merge back the
        // removed subscriber instead of dropping either side.
        for subscriber in removed.subscribers {
            if !existing
                .subscribers
                .iter()
                .any(|current| current.same_subscriber(&subscriber))
            {
                existing.subscribers.push(subscriber);
            }
        }
    } else {
        state.subscriptions.insert(key.clone(), removed);
    }
}

struct WatcherEntry {
    id: u64,
    handle: tauri::async_runtime::JoinHandle<()>,
}

#[derive(Clone)]
struct ForwardCandidate {
    epoch: u64,
    scope: PluginScope,
    expires_at: Instant,
}

fn prune_forward_candidates(state: &mut ExecutorState, now: Instant) {
    state
        .register_candidates
        .retain(|_, candidate| candidate.expires_at > now);
    state
        .recycle_candidates
        .retain(|_, candidate| candidate.expires_at > now);
}

#[derive(Default)]
struct ExecutorState {
    epoch: u64,
    next_call_id: u64,
    next_watcher_id: u64,
    instances: HashMap<String, PluginScope>,
    register_candidates: HashMap<u64, ForwardCandidate>,
    recycle_candidates: HashMap<u64, ForwardCandidate>,
    active_calls: HashMap<ToolCallKey, ActiveCall>,
    subscriptions: HashMap<ManagedKey, ManagedSubscription>,
    watchers: HashMap<String, WatcherEntry>,
}

#[derive(Default)]
struct RemovalActions {
    unsubscribes: Vec<(McpManager, String, String)>,
}

impl RemovalActions {
    fn run(self) {
        if !self.unsubscribes.is_empty() {
            let _task = tauri::async_runtime::spawn(async move {
                for (manager, server_name, uri) in self.unsubscribes {
                    unsubscribe_remote_best_effort(&manager, &server_name, &uri).await;
                }
            });
        }
    }
}

fn normalized_identity(value: Option<&str>) -> Option<&str> {
    value.map(str::trim).filter(|value| !value.is_empty())
}

fn same_ledger_scope(stored: &PluginScope, requested: &PluginScope) -> bool {
    stored.workspace_path == requested.workspace_path
        && normalized_identity(stored.workspace_identity.as_deref())
            == normalized_identity(requested.workspace_identity.as_deref())
        && stored.instance == requested.instance
        && stored.session_id == requested.session_id
        && stored.plugin_id == requested.plugin_id
        && stored.server_name == requested.server_name
}

fn utf16_len(value: &str) -> usize {
    value.encode_utf16().count()
}

fn is_lower_hex_64(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

fn required_string(
    object: &Map<String, Json>,
    key: &str,
    max_chars: usize,
    what: &str,
) -> Result<String, String> {
    let Some(value) = object.get(key) else {
        return Err(format!("{what}.{key} is required"));
    };
    let Some(text) = value.as_str() else {
        return Err(format!("{what}.{key} must be a string"));
    };
    if text.is_empty() {
        return Err(format!("{what}.{key} must not be empty"));
    }
    if utf16_len(text) > max_chars {
        return Err(format!("{what}.{key} exceeds {max_chars} characters"));
    }
    Ok(text.to_owned())
}

fn optional_string(
    object: &Map<String, Json>,
    key: &str,
    max_chars: usize,
    what: &str,
) -> Result<Option<String>, String> {
    match object.get(key) {
        None | Some(Json::Null) => Ok(None),
        Some(Json::String(text)) => {
            if utf16_len(text) > max_chars {
                return Err(format!("{what}.{key} exceeds {max_chars} characters"));
            }
            Ok(Some(text.clone()))
        }
        Some(_) => Err(format!("{what}.{key} must be a string")),
    }
}

fn reject_unknown_keys(
    object: &Map<String, Json>,
    allowed: &[&str],
    what: &str,
) -> Result<(), String> {
    for key in object.keys() {
        if !allowed.contains(&key.as_str()) {
            return Err(format!("{what} has unknown field `{key}`"));
        }
    }
    Ok(())
}

fn parse_instance(value: &Json, what: &str) -> Result<InstanceId, String> {
    let object = value
        .as_object()
        .ok_or_else(|| format!("{what} must be a JSON object"))?;
    const ALLOWED: &[&str] = &["runtimeId", "generation", "appIdentity", "token"];
    reject_unknown_keys(object, ALLOWED, what)?;
    let runtime_id = required_string(object, "runtimeId", MAX_INSTANCE_RUNTIME_ID_CHARS, what)?;
    let generation = object
        .get("generation")
        .and_then(Json::as_i64)
        .filter(|generation| *generation > 0)
        .ok_or_else(|| format!("{what}.generation must be a positive integer"))?;
    let app_identity = required_string(object, "appIdentity", 64, what)?;
    if !is_lower_hex_64(&app_identity) {
        return Err(format!(
            "{what}.appIdentity must be a 64-character lowercase hex string"
        ));
    }
    let token = required_string(object, "token", MAX_INSTANCE_TOKEN_CHARS, what)?;
    Ok(InstanceId {
        runtime_id,
        generation,
        app_identity,
        token,
    })
}

fn parse_scope_fields(object: &Map<String, Json>, what: &str) -> Result<PluginScope, String> {
    let workspace_path = required_string(object, "workspacePath", MAX_WORKSPACE_PATH_CHARS, what)?;
    let workspace_identity = optional_string(
        object,
        "workspaceIdentity",
        MAX_WORKSPACE_IDENTITY_CHARS,
        what,
    )?;
    let instance_value = object
        .get("instance")
        .ok_or_else(|| format!("{what}.instance is required"))?;
    let instance = parse_instance(instance_value, &format!("{what}.instance"))?;
    let session_id = required_string(object, "sessionId", MAX_SESSION_ID_CHARS, what)?;
    let plugin_id = required_string(object, "pluginId", MAX_PLUGIN_ID_CHARS, what)?;
    let server_name = required_string(object, "serverName", MAX_SERVER_NAME_CHARS, what)?;
    Ok(PluginScope {
        workspace_path,
        workspace_identity,
        instance,
        session_id,
        plugin_id,
        server_name,
    })
}

fn parse_scope_subset(value: &Json, what: &str) -> Result<PluginScope, String> {
    let object = value
        .as_object()
        .ok_or_else(|| format!("{what} params must be a JSON object"))?;
    parse_scope_fields(object, what)
}

fn parse_call_tool_request(params: &Json) -> Result<CallToolRequest, String> {
    let what = "callTool";
    let object = params
        .as_object()
        .ok_or_else(|| format!("{what} params must be a JSON object"))?;
    let mut allowed = SCOPE_KEYS.to_vec();
    allowed.extend(["toolName", "arguments", "callId"]);
    reject_unknown_keys(object, &allowed, what)?;
    let scope = parse_scope_fields(object, what)?;
    let tool_name = required_string(object, "toolName", MAX_TOOL_NAME_CHARS, what)?;
    let arguments = match object.get("arguments") {
        None | Some(Json::Null) => Map::new(),
        Some(value @ Json::Object(arguments)) => {
            let serialized_bytes = serde_json::to_vec(value)
                .map_err(|error| format!("{what}.arguments could not be serialized: {error}"))?
                .len();
            if serialized_bytes > MAX_ARGUMENTS_BYTES {
                return Err(format!(
                    "{what}.arguments exceeds {MAX_ARGUMENTS_BYTES} bytes (got {serialized_bytes})"
                ));
            }
            arguments.clone()
        }
        Some(_) => return Err(format!("{what}.arguments must be a JSON object")),
    };
    let call_id = required_string(object, "callId", MAX_CALL_ID_CHARS, what)?;
    Ok(CallToolRequest {
        scope,
        tool_name,
        arguments,
        call_id,
    })
}

fn parse_cancel_request(params: &Json) -> Result<(PluginScope, String), String> {
    let what = "cancelToolCall";
    let object = params
        .as_object()
        .ok_or_else(|| format!("{what} params must be a JSON object"))?;
    let mut allowed = SCOPE_KEYS.to_vec();
    allowed.push("callId");
    reject_unknown_keys(object, &allowed, what)?;
    let scope = parse_scope_fields(object, what)?;
    let call_id = required_string(object, "callId", MAX_CALL_ID_CHARS, what)?;
    Ok((scope, call_id))
}

fn parse_subscription_request(
    params: &Json,
    what: &str,
) -> Result<ResourceSubscriptionRequest, String> {
    let object = params
        .as_object()
        .ok_or_else(|| format!("{what} params must be a JSON object"))?;
    let mut allowed = SCOPE_KEYS.to_vec();
    allowed.extend(["scopeId", "generation", "uri"]);
    reject_unknown_keys(object, &allowed, what)?;
    let scope = parse_scope_fields(object, what)?;
    let scope_id = required_string(object, "scopeId", MAX_SCOPE_ID_CHARS, what)?;
    let generation = object
        .get("generation")
        .and_then(Json::as_i64)
        .filter(|generation| *generation >= 0)
        .ok_or_else(|| format!("{what}.generation must be a non-negative integer"))?;
    let uri = required_string(object, "uri", MAX_URI_CHARS, what)?;
    Ok(ResourceSubscriptionRequest {
        scope,
        scope_id,
        generation,
        uri,
    })
}

fn handle_matches_instance(result: &Json, expected: &InstanceId) -> bool {
    let Some(object) = result.as_object() else {
        return false;
    };
    let Some(returned) = object
        .get("instance")
        .and_then(|value| parse_instance(value, "registerSandbox result.instance").ok())
    else {
        return false;
    };
    if returned != *expected {
        return false;
    }
    let sandbox_id_ok = object
        .get("sandboxId")
        .and_then(Json::as_str)
        .is_some_and(|value| !value.is_empty());
    let init_id_ok = object
        .get("initId")
        .and_then(Json::as_i64)
        .is_some_and(|value| value > 0);
    let shell_url_ok = object
        .get("shellUrl")
        .and_then(Json::as_str)
        .is_some_and(|value| !value.is_empty());
    let partition_ok = object
        .get("partition")
        .and_then(Json::as_str)
        .is_some_and(|value| !value.is_empty());
    sandbox_id_ok && init_id_ok && shell_url_ok && partition_ok
}

fn remove_instance_locked(
    state: &mut ExecutorState,
    epoch: u64,
    scope: &PluginScope,
) -> RemovalActions {
    let mut actions = RemovalActions::default();
    if state.epoch != epoch {
        return actions;
    }
    let Some(existing) = state.instances.get(&scope.instance.token) else {
        return actions;
    };
    if existing.instance != scope.instance || !same_ledger_scope(existing, scope) {
        return actions;
    }
    let token = scope.instance.token.clone();
    state.instances.remove(&token);
    let active_keys: Vec<ToolCallKey> = state
        .active_calls
        .iter()
        .filter(|(_, call)| call.scope.instance.token == token)
        .map(|(key, _)| key.clone())
        .collect();
    for key in active_keys {
        if let Some(call) = state.active_calls.remove(&key) {
            // Cancel while the executor state lock is held so a task that
            // observes the removed instance/active call also observes the
            // cancellation and reports `cancelled` instead of a stale
            // instance-ledger error.
            call.cancel
                .cancel(Some("MCP App instance was recycled".to_owned()));
        }
    }
    let empty_keys: Vec<ManagedKey> = state
        .subscriptions
        .iter_mut()
        .filter_map(|(key, entry)| {
            let before = entry.subscribers.len();
            entry
                .subscribers
                .retain(|subscriber| subscriber.scope.instance.token != token);
            (entry.subscribers.len() != before && entry.subscribers.is_empty()).then(|| key.clone())
        })
        .collect();
    for key in empty_keys {
        if let Some(removed) = state.subscriptions.remove(&key) {
            actions
                .unsubscribes
                .push((removed.manager, key.server_name, key.uri));
        }
    }
    actions
}

fn json_type_name(value: &Json) -> &'static str {
    match value {
        Json::Null => "null",
        Json::Bool(_) => "boolean",
        Json::Number(_) => "number",
        Json::String(_) => "string",
        Json::Array(_) => "array",
        Json::Object(_) => "object",
    }
}

fn call_tool_result_to_json(result: CallToolResult) -> Result<Json, HostExecError> {
    let mut content = Vec::with_capacity(result.content.len());
    for block in result.content {
        match block {
            Json::Object(object) => content.push(Json::Object(object)),
            other => {
                return Err(HostExecError::new(
                    "protocol_error",
                    format!(
                        "MCP tool returned a content block that is not a JSON object: {}",
                        json_type_name(&other)
                    ),
                ));
            }
        }
    }
    let mut object = Map::new();
    object.insert("content".to_owned(), Json::Array(content));
    if let Some(structured) = result.structured_content {
        object.insert("structuredContent".to_owned(), structured);
    }
    if let Some(is_error) = result.is_error {
        object.insert("isError".to_owned(), Json::Bool(is_error));
    }
    if let Some(meta) = result.meta {
        object.insert("_meta".to_owned(), Json::Object(meta));
    }
    Ok(Json::Object(object))
}

fn map_subscribe_error(error: McpError, server_name: &str) -> HostExecError {
    match error {
        McpError::ResourceSubscribeUnsupported(server) => HostExecError::new(
            "mcp_ui_resource_subscribe_unsupported",
            format!("MCP server `{server}` does not support resource subscriptions"),
        ),
        McpError::NotSupported(feature) => HostExecError::new(
            "mcp_ui_resource_subscribe_unsupported",
            format!(
                "MCP server `{server_name}` does not support resource subscriptions (unsupported capability `{feature}`)"
            ),
        ),
        McpError::JsonRpc(rpc) if rpc.code == -32601 => HostExecError::new(
            "mcp_ui_resource_subscribe_unsupported",
            format!(
                "MCP server `{server_name}` does not support resource subscriptions (JSON-RPC -32601: {})",
                rpc.message
            ),
        ),
        McpError::ServerNotFound(server) => HostExecError::new(
            "mcp_ui_server_unknown",
            format!("MCP server `{server}` is not configured"),
        ),
        McpError::Timeout { timeout_ms, .. } => HostExecError::new(
            "timeout",
            format!(
                "MCP resource subscription on `{server_name}` timed out after {timeout_ms}ms"
            ),
        ),
        McpError::Cancelled { reason, .. } => {
            let message = match reason.filter(|value| !value.trim().is_empty()) {
                Some(reason) => {
                    format!("MCP resource subscription on `{server_name}` was cancelled: {reason}")
                }
                None => format!("MCP resource subscription on `{server_name}` was cancelled"),
            };
            HostExecError::new("cancelled", message)
        }
        other => HostExecError::new("mcp_error", other.to_string()),
    }
}

/// Best-effort cleanup of a remote resource subscription: retries once before
/// surfacing the failure. Used by background cleanup paths that only log.
async fn unsubscribe_remote_best_effort(manager: &McpManager, server_name: &str, uri: &str) {
    if let Err(error) = unsubscribe_remote_with_retry(manager, server_name, uri).await {
        eprintln!(
            "witcode: failed to unsubscribe MCP resource `{uri}` on `{server_name}` after retry: {error}"
        );
    }
}

/// Unsubscribes a remote resource with a single retry, returning the last
/// error if both attempts fail so request paths can report it explicitly.
async fn unsubscribe_remote_with_retry(
    manager: &McpManager,
    server_name: &str,
    uri: &str,
) -> Result<(), McpError> {
    let mut last_error = None;
    for _ in 0..2 {
        match manager.unsubscribe_resource(server_name, uri).await {
            Ok(()) => return Ok(()),
            Err(error) => last_error = Some(error),
        }
    }
    Err(last_error.expect("unsubscribe attempted at least once"))
}

fn cancelled_call_error(tool_name: &str, cancel: &CancelToken) -> HostExecError {
    let detail = match cancel.reason().filter(|reason| !reason.trim().is_empty()) {
        Some(reason) => format!("MCP App tool call `{tool_name}` was cancelled: {reason}"),
        None => format!("MCP App tool call `{tool_name}` was cancelled"),
    };
    HostExecError::new("cancelled", detail)
}

fn map_validate_instance_error(error: &witcode_rpc::Error) -> HostExecError {
    let code = error
        .as_rpc()
        .and_then(|rpc| rpc.code.as_ref())
        .and_then(|code| code.as_str());
    let mapped = match code {
        Some("mcp_ui_server_forbidden") => "mcp_ui_server_forbidden",
        Some("mcp_ui_instance_not_registered") => "mcp_ui_instance_not_registered",
        Some("mcp_ui_server_unknown") => "mcp_ui_server_unknown",
        Some("mcp_runtime_unavailable" | "unavailable") => "mcp_runtime_unavailable",
        Some("mcp_error") => "mcp_error",
        _ => "mcp_ui_instance_not_registered",
    };
    let message = error.message();
    let message = if message.trim().is_empty() {
        "MCP App instance validation failed".to_owned()
    } else {
        message
    };
    HostExecError::new(mapped, message)
}

fn now_unix_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .min(i64::MAX as u128) as i64
}

#[cfg(test)]
struct SubscribeConfirmGate {
    entered: tokio::sync::Notify,
    release: tokio::sync::Notify,
}

#[cfg(test)]
struct UnsubscribeFailureGate {
    entered: tokio::sync::Notify,
    release: tokio::sync::Notify,
}

#[cfg(test)]
struct CallAuthorizeGate {
    entered: tokio::sync::Notify,
    release: tokio::sync::Notify,
}

struct HostPluginUiExecutorInner {
    services: Arc<HostServices>,
    state: Mutex<ExecutorState>,
    subscription_gate: tauri::async_runtime::Mutex<()>,
    call_timeout: Duration,
    #[cfg(test)]
    subscribe_confirm_gate: Mutex<Option<Arc<SubscribeConfirmGate>>>,
    #[cfg(test)]
    unsubscribe_failure_gate: Mutex<Option<Arc<UnsubscribeFailureGate>>>,
    #[cfg(test)]
    call_authorize_gate: Mutex<Option<Arc<CallAuthorizeGate>>>,
    /// Test-only switch: the bundled mock MCP server answers
    /// `resources/subscribe` with -32601, so rollback tests opt into a
    /// simulated successful remote subscribe.
    #[cfg(test)]
    accept_remote_subscribe: AtomicBool,
}

/// Native host executor for `plugin-ui` tool calls and resource subscriptions.
///
/// Authorization is fail-closed:
///
/// 1. the requested `serverName` must be in the calling plugin's namespace
///    (`plugin:<pluginId>:<server>`), the plugin must be installed and enabled
///    in the workspace catalog and declare that MCP server;
/// 2. the instance token must have been registered by a completed
///    `registerSandbox` handshake for the exact same workspace/identity,
///    session, plugin and server scope and for the same instance identity;
/// 3. the agent-side instance registry is re-validated through
///    `PluginUiBridgeService::validate_instance` before any MCP operation.
#[derive(Clone)]
struct HostPluginUiExecutor {
    inner: Arc<HostPluginUiExecutorInner>,
}

impl HostPluginUiExecutor {
    fn new(services: Arc<HostServices>) -> Self {
        Self::from_parts(services, PLUGIN_UI_DEFAULT_CALL_TIMEOUT)
    }

    #[cfg(test)]
    fn with_call_timeout(services: Arc<HostServices>, call_timeout: Duration) -> Self {
        Self::from_parts(services, call_timeout)
    }

    fn from_parts(services: Arc<HostServices>, call_timeout: Duration) -> Self {
        Self {
            inner: Arc::new(HostPluginUiExecutorInner {
                services,
                state: Mutex::new(ExecutorState::default()),
                subscription_gate: tauri::async_runtime::Mutex::new(()),
                call_timeout,
                #[cfg(test)]
                subscribe_confirm_gate: Mutex::new(None),
                #[cfg(test)]
                unsubscribe_failure_gate: Mutex::new(None),
                #[cfg(test)]
                call_authorize_gate: Mutex::new(None),
                #[cfg(test)]
                accept_remote_subscribe: AtomicBool::new(false),
            }),
        }
    }

    async fn authorize_scope(&self, scope: &PluginScope, epoch: u64) -> Result<(), HostExecError> {
        #[cfg(test)]
        {
            let gate = lock(&self.inner.call_authorize_gate).clone();
            if let Some(gate) = gate {
                gate.entered.notify_one();
                gate.release.notified().await;
            }
        }
        {
            let state = lock(&self.inner.state);
            if state.epoch != epoch {
                return Err(HostExecError::new(
                    "unavailable",
                    "Plugin UI peer connection was replaced",
                ));
            }
        }
        self.authorize_plugin_namespace(scope).await?;
        {
            let state = lock(&self.inner.state);
            if state.epoch != epoch {
                return Err(HostExecError::new(
                    "unavailable",
                    "Plugin UI peer connection was replaced",
                ));
            }
            let Some(registered) = state.instances.get(&scope.instance.token) else {
                return Err(HostExecError::new(
                    "mcp_ui_instance_not_registered",
                    format!(
                        "MCP App instance `{}` is not registered for plugin `{}` (registerSandbox must complete first)",
                        scope.instance.token, scope.plugin_id
                    ),
                ));
            };
            if !same_ledger_scope(registered, scope) {
                return Err(HostExecError::new(
                    "mcp_ui_instance_not_registered",
                    "MCP App instance is not registered for this workspace/session/plugin/server scope",
                ));
            }
        }
        let typed = serde_json::from_value(scope.to_json()).map_err(|error| {
            HostExecError::new(
                "mcp_ui_instance_not_registered",
                format!("Invalid MCP App instance scope: {error}"),
            )
        })?;
        self.inner
            .services
            .plugin_ui_bridge_service
            .validate_instance(&typed)
            .await
            .map_err(|error| map_validate_instance_error(&error))
    }

    async fn authorize_plugin_namespace(&self, scope: &PluginScope) -> Result<(), HostExecError> {
        let prefix = format!("plugin:{}:", scope.plugin_id);
        let Some(short_name) = scope
            .server_name
            .strip_prefix(&prefix)
            .filter(|name| !name.is_empty())
        else {
            return Err(HostExecError::new(
                "mcp_ui_server_forbidden",
                format!(
                    "MCP server `{}` does not belong to plugin `{}`",
                    scope.server_name, scope.plugin_id
                ),
            ));
        };
        let store = self.inner.services.plugin_management_service.store();
        let workspace_path = scope.workspace_path.clone();
        // `list_plugins` performs synchronous catalog/disk IO; keep it off the
        // async runtime worker threads.
        let outcome =
            tauri::async_runtime::spawn_blocking(move || store.list_plugins(&workspace_path, None))
                .await
                .map_err(|error| {
                    HostExecError::new(
                        "mcp_runtime_unavailable",
                        format!("Plugin catalog task failed: {error}"),
                    )
                })?
                .map_err(|error| {
                    HostExecError::new(
                        "mcp_runtime_unavailable",
                        format!("Plugin catalog is unavailable: {error}"),
                    )
                })?;
        let Some(plugin) = outcome
            .plugins
            .iter()
            .find(|plugin| plugin.id == scope.plugin_id)
        else {
            return Err(HostExecError::new(
                "mcp_ui_server_forbidden",
                format!(
                    "Plugin `{}` is not installed for workspace `{}`",
                    scope.plugin_id, scope.workspace_path
                ),
            ));
        };
        if !plugin.enabled {
            return Err(HostExecError::new(
                "mcp_ui_server_forbidden",
                format!("Plugin `{}` is disabled", scope.plugin_id),
            ));
        }
        if let Some(status) = &plugin.package_status {
            return Err(HostExecError::new(
                "mcp_ui_server_forbidden",
                format!(
                    "Plugin `{}` is not ready (status: {status})",
                    scope.plugin_id
                ),
            ));
        }
        if !plugin
            .declared_mcp_server_names
            .iter()
            .any(|name| name == short_name)
        {
            return Err(HostExecError::new(
                "mcp_ui_server_forbidden",
                format!(
                    "MCP server `{}` is not declared by plugin `{}`",
                    scope.server_name, scope.plugin_id
                ),
            ));
        }
        Ok(())
    }

    async fn ensure_workspace(
        &self,
        scope: &PluginScope,
    ) -> Result<HostMcpWorkspaceHandle, HostExecError> {
        let handle = self
            .inner
            .services
            .mcp
            .ensure_workspace_with_identity(
                Path::new(&scope.workspace_path),
                scope.workspace_identity.as_deref(),
            )
            .await
            .map_err(|error| {
                HostExecError::new(
                    "mcp_runtime_unavailable",
                    format!("MCP runtime unavailable: {error}"),
                )
            })?;
        if !handle.runtime.has_server(&scope.server_name) {
            return Err(HostExecError::new(
                "mcp_ui_server_unknown",
                format!("MCP server `{}` is not configured", scope.server_name),
            ));
        }
        Ok(handle)
    }

    async fn execute_call_tool(
        &self,
        epoch: u64,
        scope: &PluginScope,
        tool_name: &str,
        arguments: Map<String, Json>,
        cancel: &CancelToken,
    ) -> Result<Json, HostExecError> {
        // A cancel token can fire while authorization or workspace setup is
        // still in flight (recycleInstance, cancelToolCall or peer reset).
        // Once cancellation has been requested the call must report
        // `cancelled` instead of surfacing a stale ledger/setup error.
        self.authorize_scope(scope, epoch).await.map_err(|error| {
            if cancel.is_cancelled() {
                cancelled_call_error(tool_name, cancel)
            } else {
                error
            }
        })?;
        if cancel.is_cancelled() {
            return Err(cancelled_call_error(tool_name, cancel));
        }
        let handle = self.ensure_workspace(scope).await.map_err(|error| {
            if cancel.is_cancelled() {
                cancelled_call_error(tool_name, cancel)
            } else {
                error
            }
        })?;
        if cancel.is_cancelled() {
            return Err(cancelled_call_error(tool_name, cancel));
        }
        let qualified = to_mcp_tool_name(&scope.server_name, tool_name);
        let arguments = Json::Object(arguments);
        let timeout = self.inner.call_timeout;
        let flag = Arc::new(AtomicU8::new(0));
        let timer_flag = Arc::clone(&flag);
        let timer_cancel = cancel.clone();
        let _timer = tauri::async_runtime::spawn_blocking(move || {
            let deadline = Instant::now() + timeout;
            loop {
                if timer_flag.load(AtomicOrdering::Acquire) != 0 {
                    return;
                }
                let now = Instant::now();
                if now >= deadline {
                    if timer_flag
                        .compare_exchange(0, 2, AtomicOrdering::AcqRel, AtomicOrdering::Acquire)
                        .is_ok()
                    {
                        timer_cancel.cancel(Some("timed out".to_owned()));
                    }
                    return;
                }
                let remaining = deadline.saturating_duration_since(now);
                std::thread::sleep(
                    remaining
                        .min(Duration::from_millis(20))
                        .max(Duration::from_millis(1)),
                );
            }
        });
        let result = handle
            .runtime
            .call_tool(&qualified, arguments, Some(cancel.clone()))
            .await;
        let finished_first = flag
            .compare_exchange(0, 1, AtomicOrdering::AcqRel, AtomicOrdering::Acquire)
            .is_ok();
        let timed_out = !finished_first && flag.load(AtomicOrdering::Acquire) == 2;
        if timed_out {
            return Err(HostExecError::new(
                "timeout",
                format!(
                    "MCP App tool call `{tool_name}` timed out after {} ms",
                    timeout.as_millis()
                ),
            ));
        }
        match result {
            Ok(result) => call_tool_result_to_json(result),
            Err(error) => {
                let message = error.to_string();
                if error.is_cancelled() {
                    Err(cancelled_call_error(tool_name, cancel))
                } else if error.is_timeout() {
                    Err(HostExecError::new("timeout", message))
                } else if error.is_untrusted() {
                    Err(HostExecError::new("mcp_server_untrusted", message))
                } else if error.is_disabled() {
                    Err(HostExecError::new("mcp_server_disabled", message))
                } else {
                    Err(HostExecError::new("mcp_error", message))
                }
            }
        }
    }

    async fn run_call_tool(
        self,
        epoch: u64,
        key: ToolCallKey,
        active_id: u64,
        cancel: CancelToken,
        request: CallToolRequest,
        responder: HostRequestResponder,
    ) {
        let CallToolRequest {
            scope,
            tool_name,
            arguments,
            call_id: _,
        } = request;
        let mut outcome = self
            .execute_call_tool(epoch, &scope, &tool_name, arguments, &cancel)
            .await;
        {
            let mut state = lock(&self.inner.state);
            if state.epoch != epoch {
                outcome = Err(HostExecError::new(
                    "unavailable",
                    "Plugin UI peer connection was replaced during `callTool`",
                ));
            }
            if state
                .active_calls
                .get(&key)
                .is_some_and(|call| call.id == active_id)
            {
                state.active_calls.remove(&key);
            }
        }
        match outcome {
            Ok(value) => {
                responder.ok(value);
            }
            Err(error) => {
                responder.err(error.code, error.message);
            }
        }
    }

    async fn subscribe_remote(
        &self,
        manager: &McpManager,
        server_name: &str,
        uri: &str,
    ) -> Result<(), HostExecError> {
        #[cfg(test)]
        if self
            .inner
            .accept_remote_subscribe
            .load(AtomicOrdering::SeqCst)
        {
            return Ok(());
        }
        manager
            .subscribe_resource(server_name, uri)
            .await
            .map_err(|error| map_subscribe_error(error, server_name))
    }

    async fn subscribe_resource_inner(
        &self,
        epoch: u64,
        request: ResourceSubscriptionRequest,
    ) -> Result<SubscriptionCommit, HostExecError> {
        self.authorize_scope(&request.scope, epoch).await?;
        let handle = self.ensure_workspace(&request.scope).await?;
        let manager = handle.runtime.manager().clone();
        let key = ManagedKey {
            workspace_key: request.scope.workspace_key(),
            server_name: request.scope.server_name.clone(),
            uri: request.uri.clone(),
        };
        let subscriber = ResourceSubscriber {
            scope: request.scope.clone(),
            scope_id: request.scope_id.clone(),
            generation: request.generation,
            uri: request.uri.clone(),
        };
        let (already_present, needs_remote) = {
            let state = lock(&self.inner.state);
            if state.epoch != epoch {
                return Err(HostExecError::new(
                    "unavailable",
                    "Plugin UI peer connection was replaced during `subscribeResource`",
                ));
            }
            let existing = state.subscriptions.get(&key);
            (
                existing.is_some_and(|entry| {
                    entry
                        .subscribers
                        .iter()
                        .any(|current| current.same_request(&request))
                }),
                existing.is_none(),
            )
        };
        if already_present {
            self.ensure_watcher(&key.workspace_key, &manager);
            return Ok(SubscriptionCommit {
                added_subscriber: false,
            });
        }
        let mut remote_subscribed = false;
        if needs_remote {
            self.subscribe_remote(&manager, &request.scope.server_name, &request.uri)
                .await?;
            remote_subscribed = true;
        }
        let commit_result =
            {
                let mut state = lock(&self.inner.state);
                if state.epoch != epoch {
                    Err(HostExecError::new(
                        "unavailable",
                        "Plugin UI peer connection was replaced during `subscribeResource`",
                    ))
                } else if state
                    .instances
                    .get(&request.scope.instance.token)
                    .is_none_or(|stored| !same_ledger_scope(stored, &request.scope))
                {
                    Err(HostExecError::new(
                        "mcp_ui_instance_not_registered",
                        "MCP App instance was recycled during `subscribeResource`",
                    ))
                } else {
                    let entry = state.subscriptions.entry(key.clone()).or_insert_with(|| {
                        ManagedSubscription {
                            manager: manager.clone(),
                            subscribers: Vec::new(),
                        }
                    });
                    let mut added = false;
                    if !entry
                        .subscribers
                        .iter()
                        .any(|current| current.same_request(&request))
                    {
                        entry.subscribers.push(subscriber);
                        added = true;
                    }
                    Ok(added)
                }
            };
        let added_subscriber = match commit_result {
            Ok(added) => added,
            Err(error) => {
                if remote_subscribed {
                    unsubscribe_remote_best_effort(
                        &manager,
                        &request.scope.server_name,
                        &request.uri,
                    )
                    .await;
                }
                return Err(error);
            }
        };
        self.ensure_watcher(&key.workspace_key, &manager);
        Ok(SubscriptionCommit { added_subscriber })
    }

    async fn unsubscribe_resource_inner(
        &self,
        epoch: u64,
        request: ResourceSubscriptionRequest,
    ) -> Result<(), HostExecError> {
        self.authorize_scope(&request.scope, epoch).await?;
        let key = ManagedKey {
            workspace_key: request.scope.workspace_key(),
            server_name: request.scope.server_name.clone(),
            uri: request.uri.clone(),
        };
        let mut remote_unsubscribe = None;
        {
            let mut state = lock(&self.inner.state);
            if state.epoch != epoch {
                return Err(HostExecError::new(
                    "unavailable",
                    "Plugin UI peer connection was replaced during `unsubscribeResource`",
                ));
            }
            let mut remove_entry = false;
            let mut rollback_entry = None;
            if let Some(entry) = state.subscriptions.get_mut(&key) {
                let before = entry.subscribers.len();
                let mut removed_subscribers = Vec::new();
                entry.subscribers.retain(|current| {
                    if current.same_request(&request) {
                        removed_subscribers.push(current.clone());
                        false
                    } else {
                        true
                    }
                });
                if entry.subscribers.len() != before && entry.subscribers.is_empty() {
                    remove_entry = true;
                    rollback_entry = Some(ManagedSubscription {
                        manager: entry.manager.clone(),
                        subscribers: removed_subscribers,
                    });
                }
            }
            if remove_entry {
                state.subscriptions.remove(&key);
                if let Some(rollback_entry) = rollback_entry {
                    remote_unsubscribe =
                        Some((rollback_entry, key.server_name.clone(), key.uri.clone()));
                }
            }
        }
        if let Some((removed_entry, server_name, uri)) = remote_unsubscribe {
            let manager = removed_entry.manager.clone();
            #[cfg(test)]
            {
                let gate = lock(&self.inner.unsubscribe_failure_gate).clone();
                if let Some(gate) = gate {
                    gate.entered.notify_one();
                    gate.release.notified().await;
                }
            }
            if let Err(error) = unsubscribe_remote_with_retry(&manager, &server_name, &uri).await {
                // Remote unsubscribe failed after retry: restore the local entry
                // (merging with any concurrent new subscription) so callers see
                // an explicit error and can retry consistently.
                let mut state = lock(&self.inner.state);
                if state.epoch == epoch {
                    restore_unsubscribed_subscribers(&mut state, &key, removed_entry);
                }
                return Err(HostExecError::new(
                    "mcp_error",
                    format!(
                        "Failed to unsubscribe MCP resource `{uri}` on `{server_name}`: {error}"
                    ),
                ));
            }
        }
        Ok(())
    }

    /// Removes a subscriber committed by a `subscribeResource` call whose
    /// response the hub no longer accepts (timeout/cancel), tearing down the
    /// entry, watcher and remote subscription when nothing else needs them.
    /// Runs under the executor state lock; returned actions/watcher must be
    /// executed after releasing the lock.
    fn rollback_unaccepted_subscription_locked(
        &self,
        state: &mut ExecutorState,
        epoch: u64,
        request: &ResourceSubscriptionRequest,
        added_subscriber: bool,
    ) -> (RemovalActions, Option<WatcherEntry>) {
        if !added_subscriber || state.epoch != epoch {
            return (RemovalActions::default(), None);
        }
        let key = ManagedKey {
            workspace_key: request.scope.workspace_key(),
            server_name: request.scope.server_name.clone(),
            uri: request.uri.clone(),
        };
        let workspace_key = key.workspace_key.clone();
        let mut actions = RemovalActions::default();
        let mut remove_entry = false;
        if let Some(entry) = state.subscriptions.get_mut(&key) {
            entry
                .subscribers
                .retain(|current| !current.same_request(request));
            remove_entry = entry.subscribers.is_empty();
        }
        if remove_entry {
            if let Some(removed) = state.subscriptions.remove(&key) {
                actions
                    .unsubscribes
                    .push((removed.manager, key.server_name, key.uri));
            }
        }
        let watcher = if state
            .subscriptions
            .keys()
            .all(|current| current.workspace_key != workspace_key)
        {
            state.watchers.remove(&workspace_key)
        } else {
            None
        };
        (actions, watcher)
    }

    fn confirm_subscription_state(
        state: &ExecutorState,
        epoch: u64,
        request: &ResourceSubscriptionRequest,
    ) -> Result<(), HostExecError> {
        if state.epoch != epoch {
            return Err(HostExecError::new(
                "unavailable",
                "Plugin UI peer connection was replaced during `subscribeResource`",
            ));
        }
        if state
            .instances
            .get(&request.scope.instance.token)
            .is_none_or(|stored| !same_ledger_scope(stored, &request.scope))
        {
            return Err(HostExecError::new(
                "mcp_ui_instance_not_registered",
                "MCP App instance was recycled during `subscribeResource`",
            ));
        }
        let key = ManagedKey {
            workspace_key: request.scope.workspace_key(),
            server_name: request.scope.server_name.clone(),
            uri: request.uri.clone(),
        };
        let active = state.subscriptions.get(&key).is_some_and(|entry| {
            entry
                .subscribers
                .iter()
                .any(|current| current.same_request(request))
        });
        if !active {
            return Err(HostExecError::new(
                "unavailable",
                "Plugin UI subscription changed before `subscribeResource` was confirmed",
            ));
        }
        Ok(())
    }

    fn ensure_watcher(&self, workspace_key: &str, manager: &McpManager) {
        let mut state = lock(&self.inner.state);
        if state.watchers.contains_key(workspace_key) {
            return;
        }
        let mut receiver = manager.subscribe();
        state.next_watcher_id = state.next_watcher_id.wrapping_add(1);
        let watcher_id = state.next_watcher_id;
        let this = self.clone();
        let key = workspace_key.to_owned();
        let handle = tauri::async_runtime::spawn(async move {
            loop {
                match receiver.recv().await {
                    Ok(McpManagerEvent::ResourceUpdated { name, uri }) => {
                        this.deliver_resource_updated(&key, &name, &uri).await;
                    }
                    Ok(_) => {}
                    Err(error) if error.to_string().contains("closed") => break,
                    Err(error) => {
                        eprintln!("witcode: plugin-ui resource watcher missed events: {error}");
                    }
                }
            }
            this.note_watcher_exit(&key, watcher_id);
        });
        state.watchers.insert(
            workspace_key.to_owned(),
            WatcherEntry {
                id: watcher_id,
                handle,
            },
        );
    }

    fn note_watcher_exit(&self, workspace_key: &str, watcher_id: u64) {
        let mut state = lock(&self.inner.state);
        if state
            .watchers
            .get(workspace_key)
            .is_some_and(|watcher| watcher.id == watcher_id)
        {
            state.watchers.remove(workspace_key);
        }
    }

    async fn deliver_resource_updated(
        &self,
        workspace_key: &str,
        runtime_server_name: &str,
        uri: &str,
    ) {
        let mut groups: BTreeMap<(String, String, String), Vec<ResourceSubscriber>> =
            BTreeMap::new();
        {
            let state = lock(&self.inner.state);
            for (key, entry) in &state.subscriptions {
                if key.workspace_key != workspace_key
                    || key.server_name != runtime_server_name
                    || key.uri != uri
                {
                    continue;
                }
                for subscriber in &entry.subscribers {
                    let group_key = (
                        subscriber.scope.session_id.clone(),
                        subscriber.scope.plugin_id.clone(),
                        subscriber.scope.server_name.clone(),
                    );
                    groups
                        .entry(group_key)
                        .or_default()
                        .push(subscriber.clone());
                }
            }
        }
        for ((session_id, plugin_id, server_name), subscribers) in groups {
            if self
                .inner
                .services
                .v4_runtime
                .snapshot(&session_id)
                .await
                .is_none()
            {
                continue;
            }
            // `ingest_event_auto` allocates the next sequence atomically under
            // the runtime's session lock, so concurrent turn/goal/resource
            // events can never duplicate or rewind the sequence.
            let event_json = Self::resource_updated_event_json(
                &session_id,
                &plugin_id,
                &server_name,
                uri,
                &subscribers,
                0,
            );
            let event = match serde_json::from_value(event_json) {
                Ok(event) => event,
                Err(error) => {
                    eprintln!(
                        "witcode: failed to encode plugin-ui resource update event for session `{session_id}`: {error}"
                    );
                    continue;
                }
            };
            if let Err(error) = self
                .inner
                .services
                .v4_runtime
                .ingest_event_auto(event)
                .await
            {
                eprintln!(
                    "witcode: failed to ingest plugin-ui resource update for session `{session_id}`: {error}"
                );
            }
        }
    }

    fn resource_updated_event_json(
        session_id: &str,
        plugin_id: &str,
        server_name: &str,
        uri: &str,
        subscribers: &[ResourceSubscriber],
        sequence_number: i64,
    ) -> Json {
        let serialized_subscribers: Vec<Json> = subscribers
            .iter()
            .map(|subscriber| {
                json!({
                    "scopeId": subscriber.scope_id,
                    "generation": subscriber.generation,
                    "instance": subscriber.scope.instance.to_json(),
                })
            })
            .collect();
        json!({
            "id": format!("evt-plugin-ui-{}", uuid::Uuid::new_v4().simple()),
            "sessionId": session_id,
            "type": "plugin_ui_resource_updated",
            "timestamp": now_unix_ms(),
            "traceId": "",
            "sequenceNumber": sequence_number,
            "payload": {
                "pluginId": plugin_id,
                "serverName": server_name,
                "uri": uri,
                "subscribers": serialized_subscribers,
            },
        })
    }
}

impl PluginUiHostExecutor for HostPluginUiExecutor {
    fn call_tool(&self, _request_id: u64, params: Json, responder: HostRequestResponder) {
        let request = match parse_call_tool_request(&params) {
            Ok(request) => request,
            Err(error) => {
                responder.err(
                    "mcp_ui_invalid_params",
                    format!("Invalid callTool params: {error}"),
                );
                return;
            }
        };
        let key = ToolCallKey {
            session_id: request.scope.session_id.clone(),
            instance_token: request.scope.instance.token.clone(),
            call_id: request.call_id.clone(),
        };
        let (epoch, active_id, cancel) = {
            let mut state = lock(&self.inner.state);
            if state.active_calls.contains_key(&key) {
                drop(state);
                responder.err(
                    "invalid_params",
                    format!("Duplicate MCP App callId `{}`", request.call_id),
                );
                return;
            }
            state.next_call_id = state.next_call_id.wrapping_add(1);
            let active_id = state.next_call_id;
            let cancel = CancelToken::new();
            state.active_calls.insert(
                key.clone(),
                ActiveCall {
                    id: active_id,
                    scope: request.scope.clone(),
                    cancel: cancel.clone(),
                },
            );
            (state.epoch, active_id, cancel)
        };
        let this = self.clone();
        let _task = tauri::async_runtime::spawn(async move {
            this.run_call_tool(epoch, key, active_id, cancel, request, responder)
                .await;
        });
    }

    fn cancel_tool_call(&self, params: Json) {
        let (scope, call_id) = match parse_cancel_request(&params) {
            Ok(request) => request,
            Err(error) => {
                eprintln!("witcode: ignoring invalid cancelToolCall params: {error}");
                return;
            }
        };
        let key = ToolCallKey {
            session_id: scope.session_id.clone(),
            instance_token: scope.instance.token.clone(),
            call_id,
        };
        {
            let mut state = lock(&self.inner.state);
            let call = match state.active_calls.get(&key) {
                Some(call) if call.scope == scope => state.active_calls.remove(&key),
                _ => None,
            };
            if let Some(call) = call {
                // Cancel while the executor state lock is held so a task that
                // has not yet reached its next cancellation check still
                // observes the cancellation before it can execute the tool.
                call.cancel
                    .cancel(Some("cancelled by plugin UI".to_owned()));
            }
        }
    }

    fn subscribe_resource(&self, _request_id: u64, params: Json, responder: HostRequestResponder) {
        let request = match parse_subscription_request(&params, "subscribeResource") {
            Ok(request) => request,
            Err(error) => {
                responder.err(
                    "mcp_ui_invalid_params",
                    format!("Invalid subscribeResource params: {error}"),
                );
                return;
            }
        };
        let epoch = lock(&self.inner.state).epoch;
        let request_for_confirm = request.clone();
        let this = self.clone();
        let _task = tauri::async_runtime::spawn(async move {
            let _gate = this.inner.subscription_gate.lock().await;
            let commit = match this.subscribe_resource_inner(epoch, request).await {
                Ok(commit) => commit,
                Err(error) => {
                    responder.err(error.code, error.message);
                    return;
                }
            };
            #[cfg(test)]
            {
                let gate = lock(&this.inner.subscribe_confirm_gate).clone();
                if let Some(gate) = gate {
                    gate.entered.notify_one();
                    gate.release.notified().await;
                }
            }
            // Re-check the ledger and subscription under the state lock and
            // send the success response while holding it, so a concurrent
            // recycle can only yield success (before recycle) or an explicit
            // failure (after recycle). If the hub no longer accepts the
            // response (timeout/cancel), roll the subscription back instead of
            // leaving an orphan ledger entry, watcher and remote subscription.
            let rollback = {
                let mut state = lock(&this.inner.state);
                let confirmed =
                    Self::confirm_subscription_state(&state, epoch, &request_for_confirm);
                match confirmed {
                    Ok(()) => {
                        if responder.ok(Json::Null) {
                            None
                        } else {
                            Some(this.rollback_unaccepted_subscription_locked(
                                &mut state,
                                epoch,
                                &request_for_confirm,
                                commit.added_subscriber,
                            ))
                        }
                    }
                    Err(error) => {
                        let rollback = this.rollback_unaccepted_subscription_locked(
                            &mut state,
                            epoch,
                            &request_for_confirm,
                            commit.added_subscriber,
                        );
                        responder.err(error.code, error.message);
                        Some(rollback)
                    }
                }
            };
            if let Some((actions, watcher)) = rollback {
                if let Some(watcher) = watcher {
                    watcher.handle.abort();
                }
                actions.run();
            }
        });
    }

    fn unsubscribe_resource(
        &self,
        _request_id: u64,
        params: Json,
        responder: HostRequestResponder,
    ) {
        let request = match parse_subscription_request(&params, "unsubscribeResource") {
            Ok(request) => request,
            Err(error) => {
                responder.err(
                    "mcp_ui_invalid_params",
                    format!("Invalid unsubscribeResource params: {error}"),
                );
                return;
            }
        };
        let epoch = lock(&self.inner.state).epoch;
        let this = self.clone();
        let _task = tauri::async_runtime::spawn(async move {
            let _gate = this.inner.subscription_gate.lock().await;
            match this.unsubscribe_resource_inner(epoch, request).await {
                Ok(()) => {
                    responder.ok(Json::Null);
                }
                Err(error) => {
                    responder.err(error.code, error.message);
                }
            }
        });
    }

    fn forwarded_request(&self, request_id: u64, method: &str, params: &Json, timeout: Duration) {
        let (is_register, scope) = match method {
            "registerSandbox" | "sandbox.register" => {
                let Ok(scope) = parse_scope_subset(params, method) else {
                    return;
                };
                (true, scope)
            }
            "recycleInstance" => {
                let Ok(scope) = parse_scope_subset(params, method) else {
                    return;
                };
                (false, scope)
            }
            _ => return,
        };
        let now = Instant::now();
        let mut state = lock(&self.inner.state);
        prune_forward_candidates(&mut state, now);
        let epoch = state.epoch;
        let candidate = ForwardCandidate {
            epoch,
            scope,
            expires_at: now.checked_add(timeout).unwrap_or(now),
        };
        if is_register {
            state.register_candidates.insert(request_id, candidate);
        } else {
            state.recycle_candidates.insert(request_id, candidate);
        }
    }

    fn forwarded_response(&self, request_id: u64, outcome: &HubPeerOutcome) {
        let mut actions = RemovalActions::default();
        {
            let mut state = lock(&self.inner.state);
            let now = Instant::now();
            // Expired candidates (hub timeout already elapsed) are dropped
            // without touching the ledger, so a late registerSandbox response
            // can never register an instance after the caller timed out.
            prune_forward_candidates(&mut state, now);
            let register = state.register_candidates.remove(&request_id);
            let recycle = state.recycle_candidates.remove(&request_id);
            if let Some(candidate) = register {
                let epoch = candidate.epoch;
                let scope = candidate.scope;
                if state.epoch == epoch {
                    if let HubPeerOutcome::Result { result } = outcome {
                        let matches_existing = state
                            .instances
                            .get(&scope.instance.token)
                            .is_none_or(|existing| {
                                existing.instance == scope.instance
                                    && same_ledger_scope(existing, &scope)
                            });
                        if matches_existing && handle_matches_instance(result, &scope.instance) {
                            state.instances.insert(scope.instance.token.clone(), scope);
                        }
                    }
                }
            }
            if let Some(candidate) = recycle {
                let epoch = candidate.epoch;
                let scope = candidate.scope;
                if matches!(outcome, HubPeerOutcome::Result { result } if result == &Json::Bool(true))
                {
                    actions = remove_instance_locked(&mut state, epoch, &scope);
                }
            }
        }
        actions.run();
    }

    fn expire_forwarded_request(&self, request_id: u64) {
        let mut state = lock(&self.inner.state);
        state.register_candidates.remove(&request_id);
        state.recycle_candidates.remove(&request_id);
    }

    fn prune_expired(&self) {
        let mut state = lock(&self.inner.state);
        prune_forward_candidates(&mut state, Instant::now());
    }

    fn reset(&self) {
        let (cancels, unsubscribes, watchers) = {
            let mut state = lock(&self.inner.state);
            state.epoch = state.epoch.wrapping_add(1).max(1);
            state.instances.clear();
            state.register_candidates.clear();
            state.recycle_candidates.clear();
            let active_calls = std::mem::take(&mut state.active_calls);
            let subscriptions = std::mem::take(&mut state.subscriptions);
            let watchers = std::mem::take(&mut state.watchers);
            let cancels: Vec<CancelToken> =
                active_calls.into_values().map(|call| call.cancel).collect();
            let unsubscribes: Vec<(McpManager, String, String)> = subscriptions
                .into_iter()
                .map(|(key, entry)| (entry.manager, key.server_name, key.uri))
                .collect();
            (cancels, unsubscribes, watchers)
        };
        for cancel in cancels {
            cancel.cancel(Some("Plugin UI peer connection was reset".to_owned()));
        }
        for watcher in watchers.into_values() {
            watcher.handle.abort();
        }
        if !unsubscribes.is_empty() {
            let _task = tauri::async_runtime::spawn(async move {
                for (manager, server_name, uri) in unsubscribes {
                    unsubscribe_remote_best_effort(&manager, &server_name, &uri).await;
                }
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::time::{Duration, Instant};

    #[derive(Default)]
    struct RecordingSink {
        events: Mutex<Vec<(String, String, Json)>>,
        fail: AtomicBool,
    }

    impl HubPeerEventSink for RecordingSink {
        fn emit(&self, window_label: &str, event: &str, payload: Json) -> Result<(), String> {
            if self.fail.load(Ordering::SeqCst) {
                return Err("sink unavailable".to_owned());
            }
            lock(&self.events).push((window_label.to_owned(), event.to_owned(), payload));
            Ok(())
        }
    }

    fn wait_events(sink: &RecordingSink, count: usize) -> Vec<(String, String, Json)> {
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            let events = lock(&sink.events).clone();
            if events.len() >= count {
                return events;
            }
            if Instant::now() > deadline {
                panic!("timed out waiting for {count} peer events, got {events:?}");
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn manager() -> (Arc<HubPeerManager>, Arc<RecordingSink>) {
        let sink = Arc::new(RecordingSink::default());
        (Arc::new(HubPeerManager::new(sink.clone())), sink)
    }

    fn request_id(payload: &Json) -> u64 {
        payload
            .get("requestId")
            .and_then(Json::as_u64)
            .expect("requestId")
    }

    #[test]
    fn role_names_events_and_errors_are_explicit() {
        assert_eq!(
            HubPeerRole::parse("plugin-ui").unwrap(),
            HubPeerRole::PluginUi
        );
        assert_eq!(
            HubPeerRole::parse("extension-host").unwrap(),
            HubPeerRole::ExtensionHost
        );
        assert_eq!(
            HubPeerRole::parse("session-agent").unwrap(),
            HubPeerRole::SessionAgent
        );
        assert!(HubPeerRole::parse("plugin").is_err());
        assert_eq!(
            HubPeerRole::PluginUi.request_event(),
            PLUGIN_UI_REQUEST_EVENT
        );
        assert_eq!(
            HubPeerRole::ExtensionHost.notification_event(),
            EXTENSION_HOST_NOTIFICATION_EVENT
        );
        assert_eq!(
            HubPeerRole::SessionAgent.request_event(),
            SESSION_REQUEST_EVENT
        );
        assert_eq!(PLUGIN_UI_REQUEST_EVENT, "witcode://plugin-ui-request");
        assert_eq!(
            PLUGIN_UI_NOTIFICATION_EVENT,
            "witcode://plugin-ui-notification"
        );
        assert_eq!(
            EXTENSION_HOST_REQUEST_EVENT,
            "witcode://extension-host-request"
        );
        assert_eq!(SESSION_NOTIFICATION_EVENT, "witcode://session-notification");
    }

    #[test]
    fn hub_without_peer_keeps_the_hosts_unavailable_error() {
        let hub = HostChannelHub::new("plugin-ui").with_timeout(Duration::from_secs(2));
        let error = hub
            .request_sync("registerSandbox", json!({}))
            .expect_err("no peer must fail");
        assert_eq!(error.code, "unavailable");
        assert!(error.message.contains("no plugin-ui peer is connected"));
        assert!(error.message.contains("registerSandbox"));
    }

    #[test]
    fn manager_rejects_a_hub_with_the_wrong_role() {
        let (manager, _sink) = manager();
        let hub = Arc::new(HostChannelHub::new("session-agent"));
        let error = manager
            .connect(HubPeerRole::PluginUi, hub, "main")
            .expect_err("role mismatch");
        assert!(error.contains("hub role mismatch"));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn request_round_trip_reaches_the_webview_and_answers() {
        let hub = Arc::new(HostChannelHub::new("plugin-ui").with_timeout(Duration::from_secs(3)));
        let (manager, sink) = manager();
        let status = manager
            .connect(HubPeerRole::PluginUi, Arc::clone(&hub), "main")
            .unwrap();
        assert!(status.connected);
        assert_eq!(status.listener_count, 1);

        let request_hub = Arc::clone(&hub);
        let request = tokio::task::spawn_blocking(move || {
            request_hub.request_sync("registerSandbox", json!({ "scopeId": "tool:1" }))
        });
        let events = wait_events(&sink, 1);
        let (label, event, payload) = &events[0];
        assert_eq!(label, "main");
        assert_eq!(event, PLUGIN_UI_REQUEST_EVENT);
        assert_eq!(payload["method"], json!("registerSandbox"));
        assert_eq!(payload["params"]["scopeId"], json!("tool:1"));
        let id = request_id(payload);
        assert_eq!(manager.status(HubPeerRole::PluginUi).pending_count, 1);

        let answered = manager
            .respond(
                HubPeerRole::PluginUi,
                "main",
                id,
                HubPeerOutcome::Result {
                    result: json!({ "sandboxId": "sandbox-1", "initId": 7 }),
                },
            )
            .unwrap();
        assert!(answered);
        let result = request.await.unwrap().expect("host request succeeds");
        assert_eq!(result["sandboxId"], json!("sandbox-1"));
        assert_eq!(manager.status(HubPeerRole::PluginUi).pending_count, 0);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn peer_disconnect_fails_in_flight_requests() {
        let hub = Arc::new(HostChannelHub::new("plugin-ui").with_timeout(Duration::from_secs(3)));
        let (manager, sink) = manager();
        manager
            .connect(HubPeerRole::PluginUi, Arc::clone(&hub), "main")
            .unwrap();
        let request_hub = Arc::clone(&hub);
        let request = tokio::task::spawn_blocking(move || {
            request_hub.request_sync("registerSandbox", json!({}))
        });
        let events = wait_events(&sink, 1);
        assert_eq!(request_id(&events[0].2), 0);

        let status = manager.disconnect(HubPeerRole::PluginUi, "main").unwrap();
        assert!(!status.connected);
        assert_eq!(hub.listener_count(), 0);
        let error = request.await.unwrap().expect_err("in-flight request fails");
        assert_eq!(error.code, "unavailable");
        assert!(error.message.contains("peer disconnected"));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn delivery_failure_fails_the_request_immediately() {
        let hub = Arc::new(HostChannelHub::new("plugin-ui").with_timeout(Duration::from_secs(3)));
        let (manager, sink) = manager();
        manager
            .connect(HubPeerRole::PluginUi, Arc::clone(&hub), "main")
            .unwrap();
        sink.fail.store(true, Ordering::SeqCst);
        let started = Instant::now();
        let error = hub
            .request_sync("registerSandbox", json!({}))
            .expect_err("emit failure must fail the request");
        assert_eq!(error.code, "unavailable");
        assert!(error.message.contains("failed to deliver"));
        assert!(started.elapsed() < Duration::from_secs(2));
        assert_eq!(manager.status(HubPeerRole::PluginUi).pending_count, 0);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn notifications_are_forwarded_and_unknown_responses_are_rejected() {
        let hub = Arc::new(HostChannelHub::new("plugin-ui").with_timeout(Duration::from_secs(2)));
        let (manager, sink) = manager();
        manager
            .connect(HubPeerRole::PluginUi, Arc::clone(&hub), "main")
            .unwrap();
        // `cancelToolCall` is a native host executor method: it must never reach
        // the renderer even when no executor is installed.
        hub.notify("cancelToolCall", json!({ "callId": "call-1" }))
            .unwrap();
        assert!(lock(&sink.events).is_empty());
        hub.notify("surfaceChanged", json!({ "surfaceId": "surface-1" }))
            .unwrap();
        let events = wait_events(&sink, 1);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].1, PLUGIN_UI_NOTIFICATION_EVENT);
        assert_eq!(events[0].2["method"], json!("surfaceChanged"));
        assert_eq!(events[0].2["params"]["surfaceId"], json!("surface-1"));

        assert!(!manager
            .respond(
                HubPeerRole::PluginUi,
                "main",
                999,
                HubPeerOutcome::Result { result: Json::Null },
            )
            .unwrap());
        let wrong_owner = manager
            .respond(
                HubPeerRole::PluginUi,
                "other",
                0,
                HubPeerOutcome::Result { result: Json::Null },
            )
            .expect_err("answers from another window must be rejected");
        assert!(wrong_owner.contains("another window"));
        let empty_error = manager
            .respond(
                HubPeerRole::PluginUi,
                "main",
                0,
                HubPeerOutcome::Error {
                    code: String::new(),
                    message: "x".to_owned(),
                },
            )
            .expect_err("empty code must be rejected");
        assert!(empty_error.contains("code"));
    }

    #[derive(Default)]
    struct RecordingExecutor {
        calls: Mutex<Vec<(String, Json)>>,
        forwarded_requests: Mutex<Vec<(u64, String)>>,
        forwarded_responses: Mutex<Vec<u64>>,
        resets: AtomicUsize,
    }

    impl PluginUiHostExecutor for RecordingExecutor {
        fn call_tool(&self, _request_id: u64, params: Json, responder: HostRequestResponder) {
            lock(&self.calls).push(("callTool".to_owned(), params));
            responder.ok(json!({ "content": [], "handled": "callTool" }));
        }

        fn cancel_tool_call(&self, params: Json) {
            lock(&self.calls).push(("cancelToolCall".to_owned(), params));
        }

        fn subscribe_resource(
            &self,
            _request_id: u64,
            params: Json,
            responder: HostRequestResponder,
        ) {
            lock(&self.calls).push(("subscribeResource".to_owned(), params));
            responder.ok(Json::Null);
        }

        fn unsubscribe_resource(
            &self,
            _request_id: u64,
            params: Json,
            responder: HostRequestResponder,
        ) {
            lock(&self.calls).push(("unsubscribeResource".to_owned(), params));
            responder.ok(Json::Null);
        }

        fn forwarded_request(
            &self,
            request_id: u64,
            method: &str,
            _params: &Json,
            _timeout: Duration,
        ) {
            lock(&self.forwarded_requests).push((request_id, method.to_owned()));
        }

        fn forwarded_response(&self, request_id: u64, _outcome: &HubPeerOutcome) {
            lock(&self.forwarded_responses).push(request_id);
        }

        fn reset(&self) {
            self.resets.fetch_add(1, Ordering::SeqCst);
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn plugin_ui_host_methods_use_the_executor_and_never_reach_the_webview() {
        let hub = Arc::new(HostChannelHub::new("plugin-ui").with_timeout(Duration::from_secs(3)));
        let (manager, sink) = manager();
        manager
            .connect(HubPeerRole::PluginUi, Arc::clone(&hub), "main")
            .unwrap();

        for method in ["callTool", "subscribeResource", "unsubscribeResource"] {
            let error = hub
                .request(method, json!({ "x": 1 }))
                .await
                .expect_err("missing host executor must fail closed");
            assert_eq!(error.code, "unavailable", "{method}: {error:?}");
            assert!(
                error.message.contains("host executor is unavailable"),
                "{method}: {}",
                error.message
            );
        }
        assert!(lock(&sink.events).is_empty());
        assert_eq!(manager.status(HubPeerRole::PluginUi).pending_count, 0);

        let executor = Arc::new(RecordingExecutor::default());
        manager.install_plugin_ui_executor(executor.clone());

        let call = hub
            .request("callTool", json!({ "toolName": "echo" }))
            .await
            .unwrap();
        assert_eq!(call["handled"], json!("callTool"));
        assert_eq!(
            hub.request("subscribeResource", json!({ "uri": "mock://a" }))
                .await
                .unwrap(),
            Json::Null
        );
        assert_eq!(
            hub.request("unsubscribeResource", json!({ "uri": "mock://a" }))
                .await
                .unwrap(),
            Json::Null
        );
        hub.notify("cancelToolCall", json!({ "callId": "c1" }))
            .unwrap();

        {
            let calls = lock(&executor.calls);
            let methods: Vec<&str> = calls.iter().map(|(method, _)| method.as_str()).collect();
            assert_eq!(
                methods,
                vec![
                    "callTool",
                    "subscribeResource",
                    "unsubscribeResource",
                    "cancelToolCall"
                ]
            );
            assert_eq!(calls[0].1["toolName"], json!("echo"));
            assert_eq!(calls[3].1["callId"], json!("c1"));
        }
        assert!(lock(&sink.events).is_empty());
        assert_eq!(manager.status(HubPeerRole::PluginUi).pending_count, 0);

        let request_hub = Arc::clone(&hub);
        let forwarded = tokio::task::spawn_blocking(move || {
            request_hub.request_sync(
                "registerSandbox",
                json!({ "workspacePath": "/tmp/workspace" }),
            )
        });
        let events = wait_events(&sink, 1);
        assert_eq!(events[0].1, PLUGIN_UI_REQUEST_EVENT);
        assert_eq!(events[0].2["method"], json!("registerSandbox"));
        let id = request_id(&events[0].2);
        assert_eq!(manager.status(HubPeerRole::PluginUi).pending_count, 1);
        assert!(lock(&executor.forwarded_requests)
            .iter()
            .any(|(request, method)| *request == id && method == "registerSandbox"));
        assert!(manager
            .respond(
                HubPeerRole::PluginUi,
                "main",
                id,
                HubPeerOutcome::Result {
                    result: json!({ "skipped": true }),
                },
            )
            .unwrap());
        let result = forwarded.await.unwrap().expect("forwarded request answers");
        assert_eq!(result["skipped"], json!(true));
        assert!(lock(&executor.forwarded_responses).contains(&id));
        assert_eq!(manager.status(HubPeerRole::PluginUi).pending_count, 0);

        manager.disconnect(HubPeerRole::PluginUi, "main").unwrap();
        assert_eq!(executor.resets.load(Ordering::SeqCst), 1);
        manager
            .connect(HubPeerRole::PluginUi, Arc::clone(&hub), "main")
            .unwrap();
        assert_eq!(executor.resets.load(Ordering::SeqCst), 2);
    }

    // ── Native host executor integration tests ─────────────────────────────

    use witcode_host::{HostOptions, WitcodePaths};

    fn locate_mock_server() -> PathBuf {
        if let Some(value) = std::env::var_os("WITCODE_MCP_MOCK_SERVER") {
            let path = PathBuf::from(value);
            assert!(
                path.is_file(),
                "WITCODE_MCP_MOCK_SERVER does not point to a file: {}",
                path.display()
            );
            return path;
        }
        let exe_name = if cfg!(windows) {
            "witcode-mcp-runtime-mock-server.exe"
        } else {
            "witcode-mcp-runtime-mock-server"
        };
        let mut roots: Vec<PathBuf> = Vec::new();
        if let Some(target_dir) = std::env::var_os("CARGO_TARGET_DIR") {
            roots.push(PathBuf::from(target_dir));
        }
        let current = std::env::current_exe().expect("current test executable path");
        let mut ancestor = current.parent();
        let mut levels = 0;
        while let Some(directory) = ancestor {
            roots.push(directory.to_path_buf());
            levels += 1;
            if levels > 8 {
                break;
            }
            ancestor = directory.parent();
        }
        for root in &roots {
            for candidate in [
                root.join(exe_name),
                root.join("deps").join(exe_name),
                root.join("debug").join(exe_name),
                root.join("release").join(exe_name),
                root.join("target").join("debug").join(exe_name),
                root.join("target").join("release").join(exe_name),
            ] {
                if candidate.is_file() {
                    return candidate;
                }
            }
        }
        panic!(
            "mock MCP server binary not found; run `cargo build -p witcode-mcp-runtime --bin witcode-mcp-runtime-mock-server` first (searched ancestors of {})",
            current.display()
        );
    }

    fn write_test_json(path: &Path, value: &Json) {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).expect("create test config directory");
        }
        std::fs::write(
            path,
            serde_json::to_string_pretty(value).expect("serialize test json"),
        )
        .expect("write test json");
    }

    async fn wait_until_async<F>(timeout: Duration, condition: F) -> bool
    where
        F: FnMut() -> bool,
    {
        let deadline = Instant::now() + timeout;
        let mut condition = condition;
        loop {
            if condition() {
                return true;
            }
            if Instant::now() >= deadline {
                return false;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    async fn wait_event_async<F>(
        sink: &RecordingSink,
        timeout: Duration,
        predicate: F,
    ) -> (String, String, Json)
    where
        F: Fn(&(String, String, Json)) -> bool,
    {
        let deadline = Instant::now() + timeout;
        loop {
            {
                let events = lock(&sink.events);
                if let Some(event) = events.iter().find(|event| predicate(event)) {
                    return event.clone();
                }
            }
            if Instant::now() >= deadline {
                let events = lock(&sink.events).clone();
                panic!("timed out waiting for peer event; got {events:?}");
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    struct TestHost {
        base: PathBuf,
        workspace: PathBuf,
        plugin_root: PathBuf,
        log_path: PathBuf,
        config_path: PathBuf,
        services: Arc<HostServices>,
        hub: Arc<HostChannelHub>,
        sink: Arc<RecordingSink>,
        manager: Arc<HubPeerManager>,
        executor: HostPluginUiExecutor,
        runtime_handle: HostMcpWorkspaceHandle,
        plugin_id: String,
        server_name: String,
    }

    impl TestHost {
        async fn start(call_timeout: Option<Duration>) -> Self {
            let mock = locate_mock_server();
            let base = std::env::temp_dir().join(format!(
                "witcode-desktop-hub-peer-{}",
                uuid::Uuid::new_v4().simple()
            ));
            let workspace = base.join("workspace");
            let plugin_root = base.join("plugin").join("mock-plugin");
            let log_path = base.join("logs").join("mock-server.log");
            let config_path = base.join(".witcode").join("cli").join("config.json");
            std::fs::create_dir_all(&workspace).expect("create test workspace");
            std::fs::create_dir_all(log_path.parent().unwrap()).expect("create log directory");
            let mock_arg = mock.to_string_lossy().into_owned();
            let log_arg = log_path.to_string_lossy().into_owned();
            let plugin_dir_arg = plugin_root.to_string_lossy().into_owned();
            let config = json!({
                "plugins": {
                    "dirs": [plugin_dir_arg],
                },
                "mcp": {
                    "servers": {
                        "plugin:mock-plugin@inline:mock": {
                            "command": mock_arg,
                            "args": ["--log", log_arg],
                        }
                    }
                }
            });
            write_test_json(&config_path, &config);
            write_test_json(
                &plugin_root.join(".witcode-plugin").join("plugin.json"),
                &json!({
                    "name": "mock-plugin",
                    "version": "0.1.0",
                    "description": "Mock MCP plugin used by hub_peer tests",
                    "mcpServers": { "mock": { "command": mock_arg } },
                }),
            );

            let paths = WitcodePaths::with_base_dir(&base);
            let services = Arc::new(
                HostServices::with_options(HostOptions::new(paths)).expect("host services"),
            );
            // Plugin-UI instance open/validation checks the session exists and
            // belongs to this workspace; seed the persisted session used by the
            // executor tests.
            services
                .session_service
                .create_session(&json!({
                    "workspacePath": workspace.to_string_lossy(),
                    "sessionId": "session-g2",
                }))
                .await
                .expect("seed session-g2 for plugin UI scope validation");
            let hub = Arc::clone(services.plugin_ui_hub());
            let sink = Arc::new(RecordingSink::default());
            let manager = Arc::new(HubPeerManager::new(sink.clone()));
            let executor = HostPluginUiExecutor::with_call_timeout(
                Arc::clone(&services),
                call_timeout.unwrap_or(PLUGIN_UI_DEFAULT_CALL_TIMEOUT),
            );
            manager.install_plugin_ui_executor(Arc::new(executor.clone()));
            manager
                .connect(HubPeerRole::PluginUi, Arc::clone(&hub), "main")
                .expect("connect plugin-ui peer");
            let runtime_handle = services
                .mcp
                .ensure_workspace_with_identity(&workspace, None)
                .await
                .expect("ensure workspace mcp runtime");
            let plugin_id = "mock-plugin@inline".to_owned();
            let server_name = "plugin:mock-plugin@inline:mock".to_owned();
            let echo = to_mcp_tool_name(&server_name, "echo");
            assert!(
                wait_until_async(Duration::from_secs(20), || {
                    runtime_handle.runtime.find_tool(&echo).is_some()
                })
                .await,
                "mock MCP server did not connect in time"
            );
            Self {
                base,
                workspace,
                plugin_root,
                log_path,
                config_path,
                services,
                hub,
                sink,
                manager,
                executor,
                runtime_handle,
                plugin_id,
                server_name,
            }
        }

        fn workspace_path(&self) -> String {
            self.workspace.to_string_lossy().into_owned()
        }

        fn workspace_key(&self) -> String {
            self.workspace_path()
        }

        fn scope_json(&self, instance: &Json) -> Json {
            json!({
                "workspacePath": self.workspace_path(),
                "instance": instance,
                "sessionId": "session-g2",
                "pluginId": self.plugin_id,
                "serverName": self.server_name,
            })
        }

        fn call_tool_params(
            &self,
            instance: &Json,
            tool_name: &str,
            call_id: &str,
            arguments: Json,
        ) -> Json {
            let mut params = self.scope_json(instance);
            params["toolName"] = json!(tool_name);
            params["arguments"] = arguments;
            params["callId"] = json!(call_id);
            params
        }

        fn subscription_params(
            &self,
            instance: &Json,
            scope_id: &str,
            generation: i64,
            uri: &str,
        ) -> Json {
            let mut params = self.scope_json(instance);
            params["scopeId"] = json!(scope_id);
            params["generation"] = json!(generation);
            params["uri"] = json!(uri);
            params
        }

        async fn prepare_instance(&self) -> Json {
            lock(&self.sink.events).clear();
            let params = json!({
                "workspacePath": self.workspace_path(),
                "sessionId": "session-g2",
                "pluginId": self.plugin_id,
                "serverName": self.server_name,
                "scopeId": "scope-1",
                "resourceUri": "mock://alpha/ui",
                "ownerWebContentsId": 7,
            });
            let bridge = Arc::clone(&self.services.plugin_ui_bridge_service);
            let task = tokio::spawn(async move {
                let params = serde_json::from_value(params).expect("prepare params");
                bridge.prepare_sandbox(params).await
            });
            let event = wait_event_async(&self.sink, Duration::from_secs(15), |event| {
                event.1 == PLUGIN_UI_REQUEST_EVENT && event.2["method"] == json!("registerSandbox")
            })
            .await;
            let event_id = request_id(&event.2);
            assert_eq!(
                event.2["params"]["workspacePath"],
                json!(self.workspace_path())
            );
            assert_eq!(event.2["params"]["pluginId"], json!(self.plugin_id));
            assert_eq!(event.2["params"]["serverName"], json!(self.server_name));
            let instance = event.2["params"]["instance"].clone();
            let answered = self
                .manager
                .respond(
                    HubPeerRole::PluginUi,
                    "main",
                    event_id,
                    HubPeerOutcome::Result {
                        result: json!({
                            "instance": instance,
                            "sandboxId": "sandbox-g2-1",
                            "initId": 1,
                            "shellUrl": "http://witcode-sandbox.localhost/sandbox/sandbox-g2-1/shell?init=1",
                            "partition": "persist:witcode-plugin-mock",
                        }),
                    },
                )
                .expect("respond to registerSandbox");
            assert!(answered, "registerSandbox request must be pending");
            let handle = task
                .await
                .expect("prepare task joined")
                .expect("prepare_sandbox succeeds");
            let serialized = serde_json::to_value(&handle).expect("serialize sandbox handle");
            assert_eq!(serialized["instance"], instance);
            instance
        }

        async fn shutdown(self) {
            let _ = self.manager.disconnect(HubPeerRole::PluginUi, "main");
            self.services.mcp.shutdown().await;
            drop(self.runtime_handle);
            let _ = std::fs::remove_dir_all(&self.base);
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn plugin_ui_executor_calls_tools_and_propagates_results_and_errors() {
        let host = TestHost::start(None).await;
        let instance = host.prepare_instance().await;

        let echo = host
            .hub
            .request(
                "callTool",
                host.call_tool_params(&instance, "echo", "call-echo-1", json!({ "text": "hi" })),
            )
            .await
            .expect("echo tool succeeds");
        assert_eq!(
            echo["content"],
            json!([
                { "type": "text", "text": "hi" },
                { "type": "text", "text": "echo-tail" }
            ])
        );
        assert_eq!(echo["structuredContent"], json!({ "echo": "hi" }));
        assert_eq!(echo["_meta"], json!({ "mock/trace": "echo-1" }));
        assert!(echo.get("isError").is_none(), "echo: {echo}");

        let failure = host
            .hub
            .request(
                "callTool",
                host.call_tool_params(&instance, "fail", "call-fail-1", json!({})),
            )
            .await
            .expect("isError tool result is still a result");
        assert_eq!(failure["isError"], json!(true));
        assert_eq!(failure["content"][0]["text"], json!("boom"));

        let rpc_error = host
            .hub
            .request(
                "callTool",
                host.call_tool_params(&instance, "rpc_error", "call-rpc-1", json!({})),
            )
            .await
            .expect_err("JSON-RPC tool failure must propagate");
        assert_eq!(rpc_error.code, "mcp_error");
        assert!(
            rpc_error.message.contains("mock rpc failure"),
            "{}",
            rpc_error.message
        );

        let missing = host
            .hub
            .request(
                "callTool",
                host.call_tool_params(&instance, "definitely_missing", "call-missing-1", json!({})),
            )
            .await
            .expect_err("unknown tool must fail");
        assert_eq!(missing.code, "mcp_error");
        assert!(
            missing.message.contains("not found") || missing.message.contains("definitely_missing"),
            "{}",
            missing.message
        );

        host.shutdown().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn plugin_ui_executor_rejects_unauthorized_scopes_and_invalid_params() {
        let host = TestHost::start(None).await;
        let instance = host.prepare_instance().await;

        let mut missing_plugin = host.call_tool_params(&instance, "echo", "call-bad-1", json!({}));
        missing_plugin.as_object_mut().unwrap().remove("pluginId");
        let error = host
            .hub
            .request("callTool", missing_plugin)
            .await
            .expect_err("missing pluginId must fail");
        assert_eq!(error.code, "mcp_ui_invalid_params");
        assert!(error.message.contains("Invalid callTool params"));
        assert!(error.message.contains("pluginId"));

        let mut unknown_field = host.call_tool_params(&instance, "echo", "call-bad-2", json!({}));
        unknown_field["unexpected"] = json!(true);
        let error = host
            .hub
            .request("callTool", unknown_field)
            .await
            .expect_err("unknown field must fail");
        assert_eq!(error.code, "mcp_ui_invalid_params");
        assert!(error.message.contains("unexpected"));

        let mut bad_identity = host.call_tool_params(&instance, "echo", "call-bad-3", json!({}));
        bad_identity["instance"]["appIdentity"] = json!("z".repeat(64));
        let error = host
            .hub
            .request("callTool", bad_identity)
            .await
            .expect_err("invalid appIdentity must fail");
        assert_eq!(error.code, "mcp_ui_invalid_params");
        assert!(error.message.contains("appIdentity"));

        let mut bad_arguments = host.call_tool_params(&instance, "echo", "call-bad-4", json!({}));
        bad_arguments["arguments"] = json!([1, 2, 3]);
        let error = host
            .hub
            .request("callTool", bad_arguments)
            .await
            .expect_err("non-object arguments must fail");
        assert_eq!(error.code, "mcp_ui_invalid_params");
        assert!(error.message.contains("arguments"));

        let oversized_arguments = host.call_tool_params(
            &instance,
            "echo",
            "call-bad-5",
            json!({ "blob": "x".repeat(MAX_ARGUMENTS_BYTES + 1) }),
        );
        let error = host
            .hub
            .request("callTool", oversized_arguments)
            .await
            .expect_err("oversized arguments must fail");
        assert_eq!(error.code, "mcp_ui_invalid_params");
        assert!(error.message.contains("arguments"), "{}", error.message);
        assert!(error.message.contains("exceeds"), "{}", error.message);

        let long_call_id = "c".repeat(129);
        let error = host
            .hub
            .request(
                "callTool",
                host.call_tool_params(&instance, "echo", &long_call_id, json!({})),
            )
            .await
            .expect_err("oversized callId must fail");
        assert_eq!(error.code, "mcp_ui_invalid_params");
        assert!(error.message.contains("callId"));

        let mut forged = host.call_tool_params(&instance, "echo", "call-forged", json!({}));
        forged["instance"]["token"] = json!("mcp-ui-token-forged");
        let error = host
            .hub
            .request("callTool", forged)
            .await
            .expect_err("forged instance token must fail");
        assert_eq!(error.code, "mcp_ui_instance_not_registered");
        assert!(
            error.message.contains("not registered"),
            "{}",
            error.message
        );

        let mut other_session = host.call_tool_params(&instance, "echo", "call-session", json!({}));
        other_session["sessionId"] = json!("other-session");
        let error = host
            .hub
            .request("callTool", other_session)
            .await
            .expect_err("other session must fail");
        assert_eq!(error.code, "mcp_ui_instance_not_registered");

        let mut foreign_server =
            host.call_tool_params(&instance, "echo", "call-server-1", json!({}));
        foreign_server["serverName"] = json!("plugin:other:mock");
        let error = host
            .hub
            .request("callTool", foreign_server)
            .await
            .expect_err("foreign namespace must fail");
        assert_eq!(error.code, "mcp_ui_server_forbidden");
        assert!(
            error.message.contains("does not belong"),
            "{}",
            error.message
        );

        let mut wrong_plugin = host.call_tool_params(&instance, "echo", "call-server-2", json!({}));
        wrong_plugin["pluginId"] = json!("other-plugin@inline");
        wrong_plugin["serverName"] = json!("plugin:other-plugin@inline:mock");
        let error = host
            .hub
            .request("callTool", wrong_plugin)
            .await
            .expect_err("uninstalled plugin must fail");
        assert_eq!(error.code, "mcp_ui_server_forbidden");
        assert!(error.message.contains("not installed"), "{}", error.message);

        let mut undeclared = host.call_tool_params(&instance, "echo", "call-server-3", json!({}));
        undeclared["serverName"] = json!("plugin:mock-plugin@inline:not-declared");
        let error = host
            .hub
            .request("callTool", undeclared)
            .await
            .expect_err("undeclared server must fail");
        assert_eq!(error.code, "mcp_ui_server_forbidden");
        assert!(error.message.contains("not declared"), "{}", error.message);

        // Disable the plugin in the user catalog; the namespace check must fail
        // closed before touching the ledger or the MCP runtime.
        let mock_arg = locate_mock_server().to_string_lossy().into_owned();
        let log_arg = host.log_path.to_string_lossy().into_owned();
        let plugin_dir_arg = host.plugin_root.to_string_lossy().into_owned();
        write_test_json(
            &host.config_path,
            &json!({
                "plugins": {
                    "dirs": [plugin_dir_arg],
                    "enabledPlugins": { "mock-plugin@inline": false }
                },
                "mcp": {
                    "servers": {
                        "plugin:mock-plugin@inline:mock": {
                            "command": mock_arg,
                            "args": ["--log", log_arg]
                        }
                    }
                }
            }),
        );
        let error = host
            .hub
            .request(
                "callTool",
                host.call_tool_params(&instance, "echo", "call-disabled", json!({})),
            )
            .await
            .expect_err("disabled plugin must fail");
        assert_eq!(error.code, "mcp_ui_server_forbidden");
        assert!(error.message.contains("disabled"), "{}", error.message);

        host.shutdown().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn plugin_ui_executor_call_timeout_cancel_and_duplicate_call_id() {
        let host = TestHost::start(Some(Duration::from_millis(800))).await;
        let instance = host.prepare_instance().await;

        let call_hub = Arc::clone(&host.hub);
        let call_params =
            host.call_tool_params(&instance, "slow", "call-slow", json!({ "ms": 3000 }));
        let slow = tokio::spawn(async move { call_hub.request("callTool", call_params).await });
        assert!(
            wait_until_async(Duration::from_secs(5), || {
                lock(&host.executor.inner.state)
                    .active_calls
                    .keys()
                    .any(|key| key.call_id == "call-slow")
            })
            .await,
            "slow call was not registered as active"
        );

        let duplicate = host
            .hub
            .request(
                "callTool",
                host.call_tool_params(&instance, "echo", "call-slow", json!({})),
            )
            .await
            .expect_err("duplicate callId must fail");
        assert_eq!(duplicate.code, "invalid_params");
        assert!(
            duplicate.message.contains("Duplicate MCP App callId"),
            "{}",
            duplicate.message
        );

        let mut cancel_params = host.scope_json(&instance);
        cancel_params["callId"] = json!("call-slow");
        host.hub
            .notify("cancelToolCall", cancel_params)
            .expect("cancel notification delivers");
        let cancelled = slow
            .await
            .expect("slow task joins")
            .expect_err("cancelled call must fail");
        assert_eq!(cancelled.code, "cancelled");
        assert!(
            cancelled.message.contains("cancelled"),
            "{}",
            cancelled.message
        );
        assert!(
            wait_until_async(Duration::from_secs(3), || {
                lock(&host.executor.inner.state).active_calls.is_empty()
            })
            .await,
            "active call must be removed after cancellation"
        );

        let started = Instant::now();
        let timeout = host
            .hub
            .request(
                "callTool",
                host.call_tool_params(&instance, "slow", "call-timeout", json!({ "ms": 3000 })),
            )
            .await
            .expect_err("timed out call must fail");
        assert_eq!(timeout.code, "timeout");
        assert!(timeout.message.contains("timed out"), "{}", timeout.message);
        assert!(
            started.elapsed() < Duration::from_millis(2500),
            "timeout took too long: {:?}",
            started.elapsed()
        );
        assert!(
            wait_until_async(Duration::from_secs(3), || {
                lock(&host.executor.inner.state).active_calls.is_empty()
            })
            .await,
            "active call must be removed after timeout"
        );

        host.shutdown().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn plugin_ui_executor_recycle_removes_the_instance_ledger() {
        let host = TestHost::start(None).await;
        let instance = host.prepare_instance().await;

        let slow_hub = Arc::clone(&host.hub);
        let slow_params =
            host.call_tool_params(&instance, "slow", "call-recycle", json!({ "ms": 3000 }));
        let slow = tokio::spawn(async move { slow_hub.request("callTool", slow_params).await });
        assert!(
            wait_until_async(Duration::from_secs(5), || {
                lock(&host.executor.inner.state)
                    .active_calls
                    .keys()
                    .any(|key| key.call_id == "call-recycle")
            })
            .await,
            "slow call was not registered as active"
        );

        lock(&host.sink.events).clear();
        let recycle_hub = Arc::clone(&host.hub);
        let scope = host.scope_json(&instance);
        let recycle =
            tokio::spawn(async move { recycle_hub.request("recycleInstance", scope).await });
        let event = wait_event_async(&host.sink, Duration::from_secs(5), |event| {
            event.1 == PLUGIN_UI_REQUEST_EVENT && event.2["method"] == json!("recycleInstance")
        })
        .await;
        let event_id = request_id(&event.2);
        assert!(host
            .manager
            .respond(
                HubPeerRole::PluginUi,
                "main",
                event_id,
                HubPeerOutcome::Result {
                    result: json!(true),
                },
            )
            .expect("respond recycleInstance"));
        let recycled = recycle
            .await
            .expect("recycle task joins")
            .expect("recycleInstance succeeds");
        assert_eq!(recycled, json!(true));

        let cancelled = slow
            .await
            .expect("slow task joins")
            .expect_err("active call is cancelled when the instance is recycled");
        assert_eq!(cancelled.code, "cancelled");
        assert!(
            cancelled.message.contains("cancelled"),
            "{}",
            cancelled.message
        );

        let error = host
            .hub
            .request(
                "callTool",
                host.call_tool_params(&instance, "echo", "call-after-recycle", json!({})),
            )
            .await
            .expect_err("recycled instance must be rejected");
        assert_eq!(error.code, "mcp_ui_instance_not_registered");
        assert!(
            error.message.contains("not registered"),
            "{}",
            error.message
        );

        host.shutdown().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn plugin_ui_executor_recycle_before_authorize_completes_returns_cancelled() {
        let host = TestHost::start(None).await;
        let instance = host.prepare_instance().await;
        let gate = Arc::new(CallAuthorizeGate {
            entered: tokio::sync::Notify::new(),
            release: tokio::sync::Notify::new(),
        });
        *lock(&host.executor.inner.call_authorize_gate) = Some(Arc::clone(&gate));

        let hub = Arc::clone(&host.hub);
        let params = host.call_tool_params(
            &instance,
            "slow",
            "call-recycle-authorize",
            json!({ "ms": 3000 }),
        );
        let call = tokio::spawn(async move { hub.request("callTool", params).await });
        tokio::time::timeout(Duration::from_secs(5), gate.entered.notified())
            .await
            .expect("callTool reached authorize_scope");
        assert!(
            lock(&host.executor.inner.state)
                .active_calls
                .keys()
                .any(|key| key.call_id == "call-recycle-authorize"),
            "call must be registered as active before authorize completes"
        );

        // Recycle the instance while the active call is still blocked in
        // authorize_scope, then let it observe the removed ledger entry.
        let scope_json = host.scope_json(&instance);
        host.executor.forwarded_request(
            9_101,
            "recycleInstance",
            &scope_json,
            Duration::from_secs(30),
        );
        host.executor.forwarded_response(
            9_101,
            &HubPeerOutcome::Result {
                result: json!(true),
            },
        );
        {
            let state = lock(&host.executor.inner.state);
            assert!(
                state.instances.is_empty(),
                "recycle must remove the instance ledger entry"
            );
            assert!(
                state.active_calls.is_empty(),
                "recycle must remove the active call"
            );
        }

        gate.release.notify_one();
        let error = tokio::time::timeout(Duration::from_secs(5), call)
            .await
            .expect("callTool task joins")
            .expect("callTool task did not panic")
            .expect_err("recycled in-flight call must fail");
        assert_eq!(error.code, "cancelled", "unexpected error: {error:?}");
        assert!(error.message.contains("cancelled"), "{}", error.message);
        assert!(
            error.message.contains("MCP App instance was recycled"),
            "{}",
            error.message
        );
        *lock(&host.executor.inner.call_authorize_gate) = None;
        host.shutdown().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn plugin_ui_executor_cancel_before_authorize_completes_returns_cancelled() {
        let host = TestHost::start(None).await;
        let instance = host.prepare_instance().await;
        let token = instance["token"]
            .as_str()
            .expect("instance token")
            .to_owned();
        let gate = Arc::new(CallAuthorizeGate {
            entered: tokio::sync::Notify::new(),
            release: tokio::sync::Notify::new(),
        });
        *lock(&host.executor.inner.call_authorize_gate) = Some(Arc::clone(&gate));

        let hub = Arc::clone(&host.hub);
        let params = host.call_tool_params(
            &instance,
            "slow",
            "call-cancel-authorize",
            json!({ "ms": 3000 }),
        );
        let call = tokio::spawn(async move { hub.request("callTool", params).await });
        tokio::time::timeout(Duration::from_secs(5), gate.entered.notified())
            .await
            .expect("callTool reached authorize_scope");
        assert!(
            lock(&host.executor.inner.state)
                .active_calls
                .keys()
                .any(|key| key.call_id == "call-cancel-authorize"),
            "call must be registered as active before authorize completes"
        );

        let mut cancel_params = host.scope_json(&instance);
        cancel_params["callId"] = json!("call-cancel-authorize");
        host.hub
            .notify("cancelToolCall", cancel_params)
            .expect("cancel notification delivers");
        assert!(
            wait_until_async(Duration::from_secs(5), || {
                lock(&host.executor.inner.state).active_calls.is_empty()
            })
            .await,
            "cancelToolCall must remove the active call"
        );
        assert!(
            lock(&host.executor.inner.state)
                .instances
                .contains_key(&token),
            "cancelToolCall must not remove the instance ledger entry"
        );

        gate.release.notify_one();
        let error = tokio::time::timeout(Duration::from_secs(5), call)
            .await
            .expect("callTool task joins")
            .expect("callTool task did not panic")
            .expect_err("cancelled in-flight call must fail");
        assert_eq!(error.code, "cancelled", "unexpected error: {error:?}");
        assert!(error.message.contains("cancelled"), "{}", error.message);
        assert!(
            error.message.contains("cancelled by plugin UI"),
            "{}",
            error.message
        );
        *lock(&host.executor.inner.call_authorize_gate) = None;
        host.shutdown().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn plugin_ui_executor_resource_subscription_rejects_and_delivers_v4_events() {
        let host = TestHost::start(None).await;
        let instance = host.prepare_instance().await;

        let mut missing_scope =
            host.subscription_params(&instance, "scope-sub-1", 1, "mock://alpha/readme");
        missing_scope.as_object_mut().unwrap().remove("scopeId");
        let error = host
            .hub
            .request("subscribeResource", missing_scope)
            .await
            .expect_err("missing scopeId must fail");
        assert_eq!(error.code, "mcp_ui_invalid_params");
        assert!(error.message.contains("scopeId"), "{}", error.message);

        let error = host
            .hub
            .request(
                "subscribeResource",
                host.subscription_params(&instance, "scope-sub-1", -1, "mock://alpha/readme"),
            )
            .await
            .expect_err("negative generation must fail");
        assert_eq!(error.code, "mcp_ui_invalid_params");
        assert!(error.message.contains("generation"), "{}", error.message);

        let mut foreign =
            host.subscription_params(&instance, "scope-sub-1", 1, "mock://alpha/readme");
        foreign["serverName"] = json!("plugin:other:mock");
        let error = host
            .hub
            .request("subscribeResource", foreign)
            .await
            .expect_err("foreign server must fail");
        assert_eq!(error.code, "mcp_ui_server_forbidden");

        let error = host
            .hub
            .request(
                "subscribeResource",
                host.subscription_params(&instance, "scope-sub-1", 1, "mock://alpha/readme"),
            )
            .await
            .expect_err("mock server does not implement resources/subscribe");
        assert_eq!(error.code, "mcp_ui_resource_subscribe_unsupported");
        assert!(
            error
                .message
                .contains("does not support resource subscriptions"),
            "{}",
            error.message
        );

        let unsubscribed = host
            .hub
            .request(
                "unsubscribeResource",
                host.subscription_params(&instance, "scope-sub-1", 1, "mock://alpha/readme"),
            )
            .await
            .expect("idempotent unsubscribe succeeds");
        assert_eq!(unsubscribed, Json::Null);

        // The session was created in the shared V4 runtime when TestHost::start
        // seeded the workspace session, so live resource-update events can be
        // projected directly.
        let snapshot_before = host
            .services
            .v4_runtime
            .snapshot("session-g2")
            .await
            .expect("v4 session exists");
        let seq_before = snapshot_before.seq;

        // The mock server declares `subscribe: true` but answers -32601, so inject
        // the local subscription entry and drive the real manager notification path.
        let scope = parse_scope_subset(&host.scope_json(&instance), "test").expect("test scope");
        let uri = "mock://alpha/readme";
        let key = ManagedKey {
            workspace_key: host.workspace_key(),
            server_name: host.server_name.clone(),
            uri: uri.to_owned(),
        };
        let manager = host.runtime_handle.runtime.manager().clone();
        lock(&host.executor.inner.state).subscriptions.insert(
            key.clone(),
            ManagedSubscription {
                manager: manager.clone(),
                subscribers: vec![ResourceSubscriber {
                    scope: scope.clone(),
                    scope_id: "scope-sub-1".to_owned(),
                    generation: 1,
                    uri: uri.to_owned(),
                }],
            },
        );
        host.executor.ensure_watcher(&key.workspace_key, &manager);

        host.runtime_handle
            .runtime
            .call_tool(
                &to_mcp_tool_name(&host.server_name, "notify_resource"),
                json!({ "uri": uri }),
                None,
            )
            .await
            .expect("notify_resource succeeds");
        let deadline = Instant::now() + Duration::from_secs(10);
        let snapshot_after = loop {
            let snapshot = host
                .services
                .v4_runtime
                .snapshot("session-g2")
                .await
                .expect("v4 session exists");
            if snapshot.seq > seq_before {
                break snapshot;
            }
            assert!(
                Instant::now() < deadline,
                "watcher must ingest a plugin_ui_resource_updated event (before={seq_before}, after={})",
                snapshot.seq
            );
            tokio::time::sleep(Duration::from_millis(25)).await;
        };

        let subscribers = [ResourceSubscriber {
            scope: scope.clone(),
            scope_id: "scope-sub-1".to_owned(),
            generation: 1,
            uri: uri.to_owned(),
        }];
        let event_json = HostPluginUiExecutor::resource_updated_event_json(
            "session-g2",
            &host.plugin_id,
            &host.server_name,
            uri,
            &subscribers,
            snapshot_after.seq + 1,
        );
        let event = serde_json::from_value(event_json).expect("session event");
        let deltas = host
            .services
            .v4_runtime
            .ingest_event(event)
            .await
            .expect("ingest plugin-ui resource update");
        let serialized = serde_json::to_value(&deltas).expect("serialize deltas");
        assert_eq!(serialized[0]["op"], json!("pluginUi.resourceUpdated"));
        assert_eq!(serialized[0]["pluginId"], json!(host.plugin_id));
        assert_eq!(serialized[0]["serverName"], json!(host.server_name));
        assert_eq!(serialized[0]["uri"], json!(uri));
        assert_eq!(
            serialized[0]["subscribers"][0]["scopeId"],
            json!("scope-sub-1")
        );
        assert_eq!(serialized[0]["subscribers"][0]["generation"], json!(1));
        assert_eq!(serialized[0]["subscribers"][0]["instance"], instance);

        host.executor.reset();
        {
            let state = lock(&host.executor.inner.state);
            assert!(state.instances.is_empty());
            assert!(state.active_calls.is_empty());
            assert!(state.subscriptions.is_empty());
            assert!(state.watchers.is_empty());
            assert!(state.register_candidates.is_empty());
            assert!(state.recycle_candidates.is_empty());
        }

        host.shutdown().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn late_register_sandbox_after_hub_timeout_does_not_write_the_ledger() {
        let host = TestHost::start(None).await;
        host.hub.set_timeout(Duration::from_millis(200));
        lock(&host.sink.events).clear();
        let params = json!({
            "workspacePath": host.workspace_path(),
            "sessionId": "session-g2",
            "pluginId": host.plugin_id,
            "serverName": host.server_name,
            "scopeId": "scope-late-1",
            "resourceUri": "mock://alpha/ui",
            "ownerWebContentsId": 7,
        });
        let bridge = Arc::clone(&host.services.plugin_ui_bridge_service);
        let task = tokio::spawn(async move {
            let params = serde_json::from_value(params).expect("prepare params");
            bridge.prepare_sandbox(params).await
        });
        let event = wait_event_async(&host.sink, Duration::from_secs(5), |event| {
            event.1 == PLUGIN_UI_REQUEST_EVENT && event.2["method"] == json!("registerSandbox")
        })
        .await;
        let request_id = request_id(&event.2);
        let instance = event.2["params"]["instance"].clone();
        let token = instance["token"]
            .as_str()
            .expect("instance token")
            .to_owned();
        let result = tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .expect("prepare task joins")
            .expect("prepare task did not panic")
            .expect_err("prepare_sandbox must time out at the hub");
        let rendered = format!("{result:?} {}", result);
        assert!(
            rendered.contains("timeout") || rendered.contains("did not answer"),
            "unexpected prepare error: {rendered}"
        );
        assert_eq!(
            host.manager.status(HubPeerRole::PluginUi).pending_count,
            0,
            "timed-out request must be pruned"
        );

        // A delayed renderer reply for the timed-out registerSandbox must be
        // ignored and must not register the instance in the native ledger.
        let answered = host
            .manager
            .respond(
                HubPeerRole::PluginUi,
                "main",
                request_id,
                HubPeerOutcome::Result {
                    result: json!({
                        "instance": instance,
                        "sandboxId": "sandbox-late-1",
                        "initId": 1,
                        "shellUrl": "http://witcode-sandbox.localhost/sandbox/sandbox-late-1/shell?init=1",
                        "partition": "persist:witcode-plugin-mock",
                    }),
                },
            )
            .expect("late response is ignored, not an error");
        assert!(!answered, "late response must not be accepted");
        {
            let state = lock(&host.executor.inner.state);
            assert!(
                !state.instances.contains_key(&token),
                "late registerSandbox response must not write the instance ledger"
            );
            assert!(
                state.register_candidates.is_empty(),
                "expired register candidate must be cleaned up"
            );
            assert!(state.recycle_candidates.is_empty());
        }
        host.shutdown().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn subscribe_confirmation_rejects_a_concurrent_recycle() {
        let host = TestHost::start(None).await;
        let instance = host.prepare_instance().await;
        let scope = parse_scope_subset(&host.scope_json(&instance), "test").expect("scope");
        let uri = "mock://alpha/ui";
        let key = ManagedKey {
            workspace_key: host.workspace_key(),
            server_name: host.server_name.clone(),
            uri: uri.to_owned(),
        };
        let manager = host.runtime_handle.runtime.manager().clone();
        lock(&host.executor.inner.state).subscriptions.insert(
            key.clone(),
            ManagedSubscription {
                manager,
                subscribers: vec![ResourceSubscriber {
                    scope: scope.clone(),
                    scope_id: "scope-race-1".to_owned(),
                    generation: 1,
                    uri: uri.to_owned(),
                }],
            },
        );
        let gate = Arc::new(SubscribeConfirmGate {
            entered: tokio::sync::Notify::new(),
            release: tokio::sync::Notify::new(),
        });
        *lock(&host.executor.inner.subscribe_confirm_gate) = Some(Arc::clone(&gate));

        let hub = Arc::clone(&host.hub);
        let params = host.subscription_params(&instance, "scope-race-1", 1, uri);
        let subscribe = tokio::spawn(async move { hub.request("subscribeResource", params).await });
        tokio::time::timeout(Duration::from_secs(5), gate.entered.notified())
            .await
            .expect("subscribeResource reached its confirmation point");

        // Recycle the instance while subscribeResource is waiting to answer.
        let scope_json = host.scope_json(&instance);
        host.executor.forwarded_request(
            9_001,
            "recycleInstance",
            &scope_json,
            Duration::from_secs(30),
        );
        host.executor.forwarded_response(
            9_001,
            &HubPeerOutcome::Result {
                result: json!(true),
            },
        );
        assert!(
            !lock(&host.executor.inner.state)
                .instances
                .contains_key(&scope.instance.token),
            "recycle must remove the instance"
        );

        gate.release.notify_one();
        let outcome = tokio::time::timeout(Duration::from_secs(5), subscribe)
            .await
            .expect("subscribe task joins")
            .expect("subscribe task did not panic");
        let error =
            outcome.expect_err("recycled subscription must fail explicitly, not fake success");
        assert_eq!(
            error.code, "mcp_ui_instance_not_registered",
            "unexpected error: {error:?}"
        );
        {
            let state = lock(&host.executor.inner.state);
            assert!(!state.subscriptions.contains_key(&key));
        }
        *lock(&host.executor.inner.subscribe_confirm_gate) = None;
        host.shutdown().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn failed_remote_unsubscribe_reports_error_and_restores_subscription() {
        let host = TestHost::start(None).await;
        let instance = host.prepare_instance().await;
        let scope = parse_scope_subset(&host.scope_json(&instance), "test").expect("scope");
        let uri = "mock://alpha/readme";
        let key = ManagedKey {
            workspace_key: host.workspace_key(),
            server_name: host.server_name.clone(),
            uri: uri.to_owned(),
        };
        let manager = host.runtime_handle.runtime.manager().clone();
        lock(&host.executor.inner.state).subscriptions.insert(
            key.clone(),
            ManagedSubscription {
                manager: manager.clone(),
                subscribers: vec![ResourceSubscriber {
                    scope: scope.clone(),
                    scope_id: "scope-unsub-1".to_owned(),
                    generation: 1,
                    uri: uri.to_owned(),
                }],
            },
        );
        let error = host
            .hub
            .request(
                "unsubscribeResource",
                host.subscription_params(&instance, "scope-unsub-1", 1, uri),
            )
            .await
            .expect_err("remote unsubscribe failure must be reported");
        assert_eq!(error.code, "mcp_error");
        assert!(
            error.message.contains("Failed to unsubscribe"),
            "{}",
            error.message
        );
        {
            let state = lock(&host.executor.inner.state);
            let parsed = parse_subscription_request(
                &host.subscription_params(&instance, "scope-unsub-1", 1, uri),
                "test",
            )
            .expect("request");
            let mut detail = format!(
                "subs={}, has_key={}, epoch={}",
                state.subscriptions.len(),
                state.subscriptions.contains_key(&key),
                state.epoch
            );
            let restored = state.subscriptions.get(&key).is_some_and(|entry| {
                if let Some(current) = entry.subscribers.first() {
                    detail.push_str(&format!(
                        " len={} same_scope={} same_scope_id={} gen={}/{} uri={}/{}",
                        entry.subscribers.len(),
                        current.scope == parsed.scope,
                        current.scope_id == parsed.scope_id,
                        current.generation,
                        parsed.generation,
                        current.uri,
                        parsed.uri
                    ));
                }
                entry.subscribers.len() == 1 && entry.subscribers[0].same_request(&parsed)
            });
            assert!(
                restored,
                "failed remote unsubscribe must restore the local subscription entry ({detail})"
            );
        }
        lock(&host.executor.inner.state).subscriptions.clear();
        host.shutdown().await;
    }

    #[test]
    fn reconnect_replaces_the_previous_subscription_and_clears_owner_on_teardown() {
        let hub = Arc::new(HostChannelHub::new("session-agent"));
        let (manager, _sink) = manager();
        let first = manager
            .connect(HubPeerRole::SessionAgent, Arc::clone(&hub), "main")
            .unwrap();
        let second = manager
            .connect(HubPeerRole::SessionAgent, Arc::clone(&hub), "main")
            .unwrap();
        assert_eq!(second.generation, first.generation + 1);
        assert_eq!(hub.listener_count(), 1);
        assert_eq!(
            manager
                .disconnect(HubPeerRole::SessionAgent, "other")
                .expect_err("other windows cannot disconnect"),
            "session-agent hub peer is owned by another window"
        );
        let disconnected = manager
            .disconnect(HubPeerRole::SessionAgent, "main")
            .unwrap();
        assert!(!disconnected.connected);
        assert_eq!(hub.listener_count(), 0);

        manager
            .connect(HubPeerRole::SessionAgent, Arc::clone(&hub), "main")
            .unwrap();
        manager.disconnect_for_window("main");
        assert_eq!(hub.listener_count(), 0);
        assert!(!manager.status(HubPeerRole::SessionAgent).connected);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn subscribe_completed_after_hub_timeout_is_rolled_back() {
        let host = TestHost::start(None).await;
        let instance = host.prepare_instance().await;
        host.executor
            .inner
            .accept_remote_subscribe
            .store(true, Ordering::SeqCst);
        host.hub.set_timeout(Duration::from_millis(500));
        let gate = Arc::new(SubscribeConfirmGate {
            entered: tokio::sync::Notify::new(),
            release: tokio::sync::Notify::new(),
        });
        *lock(&host.executor.inner.subscribe_confirm_gate) = Some(Arc::clone(&gate));
        let uri = "mock://alpha/ui";
        let key = ManagedKey {
            workspace_key: host.workspace_key(),
            server_name: host.server_name.clone(),
            uri: uri.to_owned(),
        };
        let params = host.subscription_params(&instance, "scope-timeout-1", 1, uri);
        let hub = Arc::clone(&host.hub);
        let request = tokio::spawn(async move { hub.request("subscribeResource", params).await });
        tokio::time::timeout(Duration::from_secs(5), gate.entered.notified())
            .await
            .expect("subscribeResource reached its confirmation point");
        let outcome = tokio::time::timeout(Duration::from_secs(5), request)
            .await
            .expect("subscribe task joins")
            .expect("subscribe task did not panic");
        let error = outcome.expect_err("hub request must time out before subscription replies");
        assert_eq!(error.code, "timeout", "unexpected error: {error:?}");
        {
            let state = lock(&host.executor.inner.state);
            assert!(
                state
                    .subscriptions
                    .get(&key)
                    .is_some_and(|entry| entry.subscribers.len() == 1),
                "subscription should be staged before confirmation"
            );
            assert!(state.watchers.contains_key(&host.workspace_key()));
        }

        gate.release.notify_one();
        let rolled_back = wait_until_async(Duration::from_secs(5), || {
            let state = lock(&host.executor.inner.state);
            state.subscriptions.is_empty() && state.watchers.is_empty()
        })
        .await;
        {
            let state = lock(&host.executor.inner.state);
            assert!(
                rolled_back,
                "late subscribe completion must roll back subscription and watcher (subscriptions={}, watchers={})",
                state.subscriptions.len(),
                state.watchers.len()
            );
        }
        let remote_unsubscribed = wait_until_async(Duration::from_secs(5), || {
            std::fs::read_to_string(&host.log_path)
                .map(|log| log.contains("request resources/unsubscribe"))
                .unwrap_or(false)
        })
        .await;
        assert!(
            remote_unsubscribed,
            "rollback must also unsubscribe the remote resource"
        );
        *lock(&host.executor.inner.subscribe_confirm_gate) = None;
        host.executor
            .inner
            .accept_remote_subscribe
            .store(false, Ordering::SeqCst);
        host.shutdown().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn hub_rejected_register_response_leaves_the_ledger_unchanged() {
        let host = TestHost::start(None).await;
        lock(&host.sink.events).clear();
        let params = json!({
            "workspacePath": host.workspace_path(),
            "sessionId": "session-g2",
            "pluginId": host.plugin_id,
            "serverName": host.server_name,
            "scopeId": "scope-rejected-1",
            "resourceUri": "mock://alpha/ui",
            "ownerWebContentsId": 7,
        });
        let bridge = Arc::clone(&host.services.plugin_ui_bridge_service);
        let task = tokio::spawn(async move {
            let params = serde_json::from_value(params).expect("prepare params");
            bridge.prepare_sandbox(params).await
        });
        let event = wait_event_async(&host.sink, Duration::from_secs(5), |event| {
            event.1 == PLUGIN_UI_REQUEST_EVENT && event.2["method"] == json!("registerSandbox")
        })
        .await;
        let request_id = request_id(&event.2);
        let instance = event.2["params"]["instance"].clone();
        let token = instance["token"]
            .as_str()
            .expect("instance token")
            .to_owned();

        // Drop the caller's request future: the hub removes its pending
        // responder while the peer still tracks the request as live.
        task.abort();
        let _ = task.await;
        assert_eq!(host.hub.pending_count(), 0);
        assert_eq!(
            host.manager.status(HubPeerRole::PluginUi).pending_count,
            1,
            "peer pending entry should still be present"
        );
        let answered = host
            .manager
            .respond(
                HubPeerRole::PluginUi,
                "main",
                request_id,
                HubPeerOutcome::Result {
                    result: json!({
                        "instance": instance,
                        "sandboxId": "sandbox-rejected-1",
                        "initId": 1,
                        "shellUrl": "http://witcode-sandbox.localhost/sandbox/sandbox-rejected-1/shell?init=1",
                        "partition": "persist:witcode-plugin-mock",
                    }),
                },
            )
            .expect("respond returns a bool");
        assert!(
            !answered,
            "hub must reject the response after the caller vanished"
        );
        {
            let state = lock(&host.executor.inner.state);
            assert!(
                !state.instances.contains_key(&token),
                "rejected response must not register the instance"
            );
            assert!(
                state.register_candidates.is_empty(),
                "rejected candidate must be dropped"
            );
        }
        host.shutdown().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn hub_rejected_recycle_response_keeps_the_instance_ledger() {
        let host = TestHost::start(None).await;
        let instance = host.prepare_instance().await;
        let scope = parse_scope_subset(&host.scope_json(&instance), "test").expect("scope");
        let token = scope.instance.token.clone();
        lock(&host.sink.events).clear();
        let hub = Arc::clone(&host.hub);
        let params = host.scope_json(&instance);
        let task = tokio::spawn(async move { hub.request("recycleInstance", params).await });
        let event = wait_event_async(&host.sink, Duration::from_secs(5), |event| {
            event.1 == PLUGIN_UI_REQUEST_EVENT && event.2["method"] == json!("recycleInstance")
        })
        .await;
        let request_id = request_id(&event.2);

        // Drop the caller's request future so the hub no longer expects a response.
        task.abort();
        let _ = task.await;
        assert_eq!(host.hub.pending_count(), 0);
        assert_ne!(host.manager.status(HubPeerRole::PluginUi).pending_count, 0);
        let answered = host
            .manager
            .respond(
                HubPeerRole::PluginUi,
                "main",
                request_id,
                HubPeerOutcome::Result {
                    result: json!(true),
                },
            )
            .expect("respond returns a bool");
        assert!(!answered, "hub must reject the late recycle response");
        {
            let state = lock(&host.executor.inner.state);
            assert!(
                state.instances.contains_key(&token),
                "rejected recycle must keep the instance ledger"
            );
            assert!(
                state.recycle_candidates.is_empty(),
                "rejected candidate must be dropped"
            );
        }
        host.shutdown().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn failed_unsubscribe_recovery_preserves_a_concurrent_new_subscription() {
        let host = TestHost::start(None).await;
        let instance = host.prepare_instance().await;
        let scope = parse_scope_subset(&host.scope_json(&instance), "test").expect("scope");
        let uri = "mock://alpha/readme";
        let key = ManagedKey {
            workspace_key: host.workspace_key(),
            server_name: host.server_name.clone(),
            uri: uri.to_owned(),
        };
        let manager = host.runtime_handle.runtime.manager().clone();
        let old_subscriber = ResourceSubscriber {
            scope: scope.clone(),
            scope_id: "scope-old".to_owned(),
            generation: 1,
            uri: uri.to_owned(),
        };
        let new_subscriber = ResourceSubscriber {
            scope: scope.clone(),
            scope_id: "scope-new".to_owned(),
            generation: 2,
            uri: uri.to_owned(),
        };
        lock(&host.executor.inner.state).subscriptions.insert(
            key.clone(),
            ManagedSubscription {
                manager: manager.clone(),
                subscribers: vec![old_subscriber.clone()],
            },
        );
        let gate = Arc::new(UnsubscribeFailureGate {
            entered: tokio::sync::Notify::new(),
            release: tokio::sync::Notify::new(),
        });
        *lock(&host.executor.inner.unsubscribe_failure_gate) = Some(Arc::clone(&gate));
        let hub = Arc::clone(&host.hub);
        let params = host.subscription_params(&instance, "scope-old", 1, uri);
        let task = tokio::spawn(async move { hub.request("unsubscribeResource", params).await });
        tokio::time::timeout(Duration::from_secs(5), gate.entered.notified())
            .await
            .expect("unsubscribeResource reached its remote call");

        // A concurrent new subscription occupies the same key while the remote
        // unsubscribe is still in flight.
        {
            let mut state = lock(&host.executor.inner.state);
            assert!(
                !state.subscriptions.contains_key(&key),
                "entry must be removed while the remote unsubscribe is pending"
            );
            state.subscriptions.insert(
                key.clone(),
                ManagedSubscription {
                    manager: manager.clone(),
                    subscribers: vec![new_subscriber.clone()],
                },
            );
        }
        gate.release.notify_one();
        let outcome = tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .expect("unsubscribe task joins")
            .expect("unsubscribe task did not panic");
        let error = outcome.expect_err("remote unsubscribe failure must be reported");
        assert_eq!(error.code, "mcp_error");
        {
            let state = lock(&host.executor.inner.state);
            let entry = state
                .subscriptions
                .get(&key)
                .expect("failed unsubscribe must restore the old subscriber");
            assert!(
                entry
                    .subscribers
                    .iter()
                    .any(|subscriber| subscriber.same_subscriber(&new_subscriber)),
                "concurrent new subscriber must be preserved"
            );
            assert!(
                entry
                    .subscribers
                    .iter()
                    .any(|subscriber| subscriber.same_subscriber(&old_subscriber)),
                "old subscriber must be restored alongside the new one"
            );
            assert_eq!(entry.subscribers.len(), 2);
        }
        *lock(&host.executor.inner.unsubscribe_failure_gate) = None;
        lock(&host.executor.inner.state).subscriptions.clear();
        host.shutdown().await;
    }
}
