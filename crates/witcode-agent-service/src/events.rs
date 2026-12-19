//! Event bus + `listen` implementations for the 27 `witcode-agent` events.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use serde_json::{json, Value as Json};
use witcode_rpc::{Error, EventListener, Subscription, Value};

use crate::service::WitCodeAgentService;
use crate::state::TopicKind;
use crate::wire::{
    invalid_params, json_to_value, optional_arg, plain, value_to_json, WorkspaceTarget,
};

pub(crate) type EventFilter = Arc<dyn Fn(&Json) -> bool + Send + Sync>;

struct ListenerEntry {
    id: u64,
    filter: Option<EventFilter>,
    listener: EventListener,
}

struct EventBusInner {
    next_id: AtomicU64,
    listeners: Mutex<HashMap<String, Vec<ListenerEntry>>>,
}

/// Cloneable in-process event bus used to deliver `ServerChannel::listen`
/// events to any number of subscribers.
#[derive(Clone)]
pub(crate) struct EventBus {
    inner: Arc<EventBusInner>,
}

impl EventBus {
    pub fn new() -> Self {
        Self {
            inner: Arc::new(EventBusInner {
                next_id: AtomicU64::new(1),
                listeners: Mutex::new(HashMap::new()),
            }),
        }
    }

    pub fn listen(
        &self,
        event: &str,
        filter: Option<EventFilter>,
        listener: EventListener,
    ) -> Subscription {
        let id = self.inner.next_id.fetch_add(1, Ordering::SeqCst);
        {
            let mut listeners = self
                .inner
                .listeners
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            listeners
                .entry(event.to_string())
                .or_default()
                .push(ListenerEntry {
                    id,
                    filter,
                    listener,
                });
        }
        let bus = self.clone();
        let event_name = event.to_string();
        Subscription::new(move || {
            bus.remove(&event_name, id);
        })
    }

    pub fn remove(&self, event: &str, id: u64) {
        let mut listeners = self
            .inner
            .listeners
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(entries) = listeners.get_mut(event) {
            entries.retain(|entry| entry.id != id);
            if entries.is_empty() {
                listeners.remove(event);
            }
        }
    }

    /// Emits `payload` to every listener whose filter accepts it.
    pub fn emit(&self, event: &str, payload: &Json) {
        let targets: Vec<EventListener> = {
            let listeners = self
                .inner
                .listeners
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let Some(entries) = listeners.get(event) else {
                return;
            };
            entries
                .iter()
                .filter(|entry| match &entry.filter {
                    Some(filter) => filter(payload),
                    None => true,
                })
                .map(|entry| entry.listener.clone())
                .collect()
        };
        for listener in targets {
            listener(json_to_value(payload.clone()));
        }
    }

    #[allow(dead_code)]
    pub fn listener_count(&self, event: &str) -> usize {
        let listeners = self
            .inner
            .listeners
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        listeners.get(event).map(Vec::len).unwrap_or(0)
    }
}

impl Default for EventBus {
    fn default() -> Self {
        Self::new()
    }
}

/// Target params object from a `listen` positional argument array.
fn listen_params(arg: &Value) -> Json {
    let args = crate::wire::args_from_value(arg);
    optional_arg(&args, 0)
        .map(value_to_json)
        .unwrap_or(Json::Null)
}

fn workspace_key_from_params(params: &Json) -> Option<String> {
    WorkspaceTarget::from_params(params)
        .ok()
        .map(|target| target.workspace_key)
}

impl WitCodeAgentService {
    /// Handles `ServerChannel::listen` for every contract event.
    pub(crate) fn listen_event(
        self: &Arc<Self>,
        event: &str,
        arg: Value,
        listener: EventListener,
    ) -> Result<Subscription, Error> {
        let params = listen_params(&arg);
        match event {
            // ── workspace-targeted wire frames ──
            "onDynamicConversationFrame"
            | "onDynamicSessionsIndexFrame"
            | "onDynamicWorkspaceConfigFrame" => {
                let key = workspace_key_from_params(&params)
                    .ok_or_else(|| invalid_params("workspacePath must be a non-empty string"))?;
                let inner = self.inner.clone();
                let filter: EventFilter = Arc::new(move |payload: &Json| {
                    frame_belongs_to_workspace(payload, &key, &inner)
                });
                Ok(self.events.listen(event, Some(filter), listener))
            }
            // ── session events (snapshot + replay + live) ──
            "onDynamicSessionEvent" => self.listen_session_event(&params, listener),

            // ── session lifecycle ──
            "onDynamicSessionLifecycle" => {
                let key = workspace_key_from_params(&params)
                    .ok_or_else(|| invalid_params("workspacePath must be a non-empty string"))?;
                let inner = self.inner.clone();
                let filter: EventFilter = Arc::new(move |payload: &Json| {
                    let Some(session_id) = payload.get("sessionId").and_then(Json::as_str) else {
                        return false;
                    };
                    let state = inner
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    state
                        .session_lifecycles
                        .get(session_id)
                        .map(|record| record.workspace_key == key)
                        .unwrap_or(false)
                });
                Ok(self.events.listen(event, Some(filter), listener))
            }

            // ── runtime lifecycle (0-param, payload carries workspaceKey) ──
            "onAgentRuntimeRestarted" | "onAgentRuntimeLifecycle" | "onAgentRuntimeExited" => {
                Ok(self.events.listen(event, None, listener))
            }

            // ── context composition ──
            "onDynamicContextCompositionChanged" => {
                let key = workspace_key_from_params(&params)
                    .ok_or_else(|| invalid_params("workspacePath must be a non-empty string"))?;
                let inner = self.inner.clone();
                let filter: EventFilter = Arc::new(move |payload: &Json| {
                    let Some(session_id) = payload.get("sessionId").and_then(Json::as_str) else {
                        return false;
                    };
                    let state = inner
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    state.workspace_for_session(session_id) == Some(key.as_str())
                });
                Ok(self.events.listen(event, Some(filter), listener))
            }

            // ── workspace-targeted telemetry / resource events ──
            "onDynamicModelRequestMetrics"
            | "onDynamicLocalTtftFacts"
            | "onDynamicConversationTelemetryFact"
            | "onDynamicOffPeakLifecycle"
            | "onDynamicPluginStartupDegraded" => {
                let key = workspace_key_from_params(&params)
                    .ok_or_else(|| invalid_params("workspacePath must be a non-empty string"))?;
                let inner = self.inner.clone();
                let filter: EventFilter = Arc::new(move |payload: &Json| {
                    payload_workspace_matches(payload, &key, &inner)
                });
                Ok(self.events.listen(event, Some(filter), listener))
            }

            // ── provider runtime headers (session-targeted) ──
            "onDynamicProviderRuntimeHeadersRequest" => {
                let target = WorkspaceTarget::from_params(&params)?;
                let session_id = params
                    .get("sessionId")
                    .and_then(Json::as_str)
                    .map(str::to_string)
                    .ok_or_else(|| invalid_params("sessionId must be a non-empty string"))?;
                let filter_session = session_id.clone();
                let filter: EventFilter = Arc::new(move |payload: &Json| {
                    payload.get("sessionId").and_then(Json::as_str) == Some(filter_session.as_str())
                });
                let subscription = self.events.listen(event, Some(filter), listener.clone());
                // Replay pending requests for this session.
                let pending: Vec<Json> = {
                    let state = self
                        .inner
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    state
                        .pending_session_headers
                        .values()
                        .filter(|entry| {
                            entry.session_id == session_id
                                && entry.workspace_key == target.workspace_key
                        })
                        .map(|entry| entry.payload.clone())
                        .collect()
                };
                for payload in pending {
                    listener(json_to_value(payload));
                }
                Ok(subscription)
            }
            "onDynamicWorkspaceProviderRuntimeHeadersRequest" => {
                let key = workspace_key_from_params(&params)
                    .ok_or_else(|| invalid_params("workspacePath must be a non-empty string"))?;
                let filter_key = key.clone();
                let filter: EventFilter = Arc::new(move |payload: &Json| {
                    payload.get("workspaceKey").and_then(Json::as_str) == Some(filter_key.as_str())
                });
                let subscription = self.events.listen(event, Some(filter), listener.clone());
                let pending: Vec<Json> = {
                    let state = self
                        .inner
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    state
                        .pending_workspace_headers
                        .values()
                        .filter(|entry| entry.workspace_key == key)
                        .map(|entry| entry.payload.clone())
                        .collect()
                };
                for payload in pending {
                    listener(json_to_value(payload));
                }
                Ok(subscription)
            }
            "onDynamicWorkspaceProviderRuntimeHeadersCancelled" => {
                let key = workspace_key_from_params(&params)
                    .ok_or_else(|| invalid_params("workspacePath must be a non-empty string"))?;
                let filter: EventFilter = Arc::new(move |payload: &Json| {
                    payload.get("workspaceKey").and_then(Json::as_str) == Some(key.as_str())
                });
                Ok(self.events.listen(event, Some(filter), listener))
            }

            // ── session runtime preferences (no params) ──
            "onDynamicSessionRuntimePreferencesRequest" => {
                let subscription = self.events.listen(event, None, listener.clone());
                let pending: Vec<Json> = {
                    let state = self
                        .inner
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    state.pending_preferences.values().cloned().collect()
                };
                for payload in pending {
                    listener(json_to_value(payload));
                }
                Ok(subscription)
            }

            // ── storage startup state (workspace-targeted, replay current) ──
            "onDynamicStorageStartupState" => {
                let key = workspace_key_from_params(&params)
                    .ok_or_else(|| invalid_params("workspacePath must be a non-empty string"))?;
                let filter_key = key.clone();
                let filter: EventFilter = Arc::new(move |payload: &Json| {
                    payload.get("workspaceKey").and_then(Json::as_str) == Some(filter_key.as_str())
                });
                let inner_listener = listener.clone();
                let deliver: EventListener = Arc::new(move |payload: Value| {
                    let mut value = value_to_json(&payload);
                    if let Some(object) = value.as_object_mut() {
                        object.remove("workspaceKey");
                    }
                    inner_listener(json_to_value(value));
                });
                let subscription = self.events.listen(event, Some(filter), deliver.clone());
                let current: Option<Json> = {
                    let state = self
                        .inner
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    state.storage_states.get(&key).map(|entry| {
                        json!({
                            "generation": entry.generation,
                            "state": entry.state,
                        })
                    })
                };
                if let Some(payload) = current {
                    deliver(json_to_value(payload));
                }
                Ok(subscription)
            }

            // ── plugin operation progress: delegated to plugin-management ──
            "onDynamicPluginOperationProgress" => {
                self.plugin_management.listen(event, &arg, listener)
            }

            // ── remaining dynamic events (subscribe-only; no fabricated events) ──
            "onDynamicProcessResourceSample"
            | "onDynamicToolExecResource"
            | "onDynamicMcpResourceSamples"
            | "onDynamicMcpTelemetry"
            | "onDynamicPluginUiToolResult"
            | "onDynamicCuaPermissionObservation"
            | "onDynamicRemoteConversationTelemetry" => {
                Ok(self.events.listen(event, None, listener))
            }

            other => Err(crate::wire::event_not_found(other)),
        }
    }

    fn listen_session_event(
        self: &Arc<Self>,
        params: &Json,
        listener: EventListener,
    ) -> Result<Subscription, Error> {
        let target = WorkspaceTarget::from_params(params)?;
        let session_id = params
            .get("sessionId")
            .and_then(Json::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string)
            .ok_or_else(|| invalid_params("sessionId must be a non-empty string"))?;
        let after_seq = params.get("afterSeq").and_then(Json::as_i64);
        let include_snapshot = params
            .get("includeSnapshot")
            .and_then(Json::as_bool)
            .unwrap_or(false);

        // Buffer live events until replay/snapshot is delivered to this
        // subscriber (mirrors upstream `subscriptionReady` gating).
        let gate = Arc::new(LiveGate::new());
        let gate_for_listener = gate.clone();
        let listener_for_live = listener.clone();
        let live: EventListener = Arc::new(move |value: Value| {
            let payload = value_to_json(&value);
            gate_for_listener.push_or_deliver(payload, &listener_for_live);
        });
        let filter_session = session_id.clone();
        let filter: EventFilter = Arc::new(move |payload: &Json| {
            let event = payload.get("event");
            let Some(event) = event else {
                return false;
            };
            if payload.get("type").and_then(Json::as_str) != Some("session.event") {
                return false;
            }
            event.get("sessionId").and_then(Json::as_str) == Some(filter_session.as_str())
        });
        let subscription = self
            .events
            .listen("onDynamicSessionEvent", Some(filter), live);

        let service = Arc::clone(self);
        let gate_for_task = gate.clone();
        let listener_for_task = listener.clone();
        let spawned = tokio::runtime::Handle::try_current().ok().map(|handle| {
            handle.spawn(async move {
                let mut events: Vec<Json> = Vec::new();
                let mut snapshot: Option<Json> = None;
                let workspace_params = {
                    let mut map = serde_json::Map::new();
                    map.insert(
                        "workspacePath".to_string(),
                        Json::String(target.workspace_path.clone()),
                    );
                    if let Some(identity) = &target.workspace_identity {
                        map.insert(
                            "workspaceIdentity".to_string(),
                            Json::String(identity.clone()),
                        );
                    }
                    map.insert("sessionId".to_string(), Json::String(session_id.clone()));
                    if let Some(after) = after_seq {
                        map.insert("afterSeq".to_string(), json!(after));
                    }
                    Json::Object(map)
                };
                if let Ok(Json::Array(items)) =
                    service.read_all_session_events(&workspace_params).await
                {
                    events = items;
                }
                if include_snapshot {
                    if let Ok(value) = service
                        .host
                        .session_service
                        .read_session(&workspace_params)
                        .await
                    {
                        snapshot = Some(value);
                    }
                }
                if let Some(snapshot) = snapshot {
                    listener_for_task(json_to_value(json!({
                        "type": "snapshot",
                        "snapshot": snapshot,
                    })));
                }
                for event in events {
                    listener_for_task(json_to_value(json!({
                        "type": "session.event",
                        "event": event,
                    })));
                }
                gate_for_task.release(&listener_for_task);
            })
        });
        if spawned.is_none() {
            gate.release(&listener);
        }
        Ok(subscription)
    }

    /// Emits a session service event to `onDynamicSessionEvent` listeners.
    pub(crate) fn emit_session_event(&self, payload: Json) {
        self.events.emit("onDynamicSessionEvent", &payload);
    }

    /// Emits an off-peak lifecycle notification to workspace-filtered
    /// `onDynamicOffPeakLifecycle` subscribers.
    pub(crate) fn emit_off_peak_lifecycle(&self, payload: &Json) {
        self.events.emit("onDynamicOffPeakLifecycle", payload);
    }

    /// Emits an arbitrary contract event through the bus.
    #[allow(dead_code)]
    pub(crate) fn emit_event(&self, event: &str, payload: &Json) {
        self.events.emit(event, payload);
    }
}

/// Serializes replay/live delivery for one `onDynamicSessionEvent` subscriber.
struct LiveGate {
    ready: AtomicBool,
    disposed: AtomicBool,
    buffer: Mutex<Vec<Json>>,
}

impl LiveGate {
    fn new() -> Self {
        Self {
            ready: AtomicBool::new(false),
            disposed: AtomicBool::new(false),
            buffer: Mutex::new(Vec::new()),
        }
    }

    fn push_or_deliver(&self, payload: Json, listener: &EventListener) {
        if self.disposed.load(Ordering::SeqCst) {
            return;
        }
        if self.ready.load(Ordering::SeqCst) {
            listener(json_to_value(payload));
            return;
        }
        let mut buffer = self
            .buffer
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if self.ready.load(Ordering::SeqCst) {
            drop(buffer);
            listener(json_to_value(payload));
        } else {
            buffer.push(payload);
        }
    }

    fn release(&self, listener: &EventListener) {
        if self.disposed.load(Ordering::SeqCst) {
            return;
        }
        let buffered = {
            let mut buffer = self
                .buffer
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            self.ready.store(true, Ordering::SeqCst);
            std::mem::take(&mut *buffer)
        };
        for payload in buffered {
            listener(json_to_value(payload));
        }
    }
}

impl Drop for LiveGate {
    fn drop(&mut self) {
        self.disposed.store(true, Ordering::SeqCst);
    }
}

/// Checks whether a wire frame payload belongs to a workspace subscription.
fn frame_belongs_to_workspace(
    payload: &Json,
    workspace_key: &str,
    inner: &Mutex<crate::state::InnerState>,
) -> bool {
    let Some(subscription_id) = payload.get("subscriptionId").and_then(Json::as_str) else {
        return false;
    };
    let state = inner
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    match state.subscriptions.get(subscription_id) {
        Some(route) => route.workspace_key == workspace_key,
        None => false,
    }
}

/// Workspace match for telemetry payloads: explicit `workspaceKey` first, then
/// `sessionId` lookup; payloads without either are delivered unfiltered.
fn payload_workspace_matches(
    payload: &Json,
    workspace_key: &str,
    inner: &Mutex<crate::state::InnerState>,
) -> bool {
    if let Some(payload_key) = payload.get("workspaceKey").and_then(Json::as_str) {
        return payload_key == workspace_key;
    }
    if let Some(session_id) = payload.get("sessionId").and_then(Json::as_str) {
        let state = inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        return state.workspace_for_session(session_id) == Some(workspace_key);
    }
    true
}

/// Parses a `V4` subscribe params topic kind (used by tests/helpers).
#[allow(dead_code)]
pub(crate) fn topic_kind_of(topic: &str) -> Option<TopicKind> {
    if topic.starts_with("conversation/") {
        Some(TopicKind::Conversation)
    } else if topic.starts_with("sessions-index/") {
        Some(TopicKind::SessionsIndex)
    } else if topic.starts_with("workspace-config/") {
        Some(TopicKind::WorkspaceConfig)
    } else {
        None
    }
}

#[allow(dead_code)]
pub(crate) fn not_supported(feature: &str) -> Error {
    plain(format!(
        "{feature} is not supported by the native host runtime"
    ))
}
