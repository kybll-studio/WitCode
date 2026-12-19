//! `WitCodeAgentService`: assembles the native Rust backends and owns the shared
//! state, event bus, V4 frame pump and lifecycle bookkeeping for the
//! `witcode-agent` channel.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use serde_json::{json, Map, Value as Json};
use uuid::Uuid;

use witcode_agent::events::{SessionEvent as AgentSessionEvent, SessionEventType};
use witcode_extensions::{PluginManagementService, PluginStore};
use witcode_host::{
    is_mirrored_subagent_interaction_event, AgentRuntimeUpdate, HostServices, SubagentTaskStatus,
    SUBAGENT_INTERRUPTED_SUMMARY,
};
use witcode_plugin_ui::{PluginUiAppToolsService, PluginUiBridgeService, PluginUiSamplingService};
use witcode_rpc::{ChannelServer, Error, Value};
use witcode_storage::paths::WitcodePaths;
use witcode_v4::constants::conversation_topic;
use witcode_v4::model::{ModelSelection, ModelSelectionOptions, SessionConfigState};
use witcode_v4::projection::SessionEvent as V4SessionEvent;
use witcode_v4::rows::{ConversationRow, SubagentStatus, TurnHeaderState};
use witcode_v4::runtime::{
    ConversationSubscribeRequest, InMemoryRuntime, RuntimeFrame, RuntimeSubscribeResult,
};
use witcode_v4::snapshot::{SessionPhase, StopState};
use witcode_v4::transport::{ConversationOpenTiming, SessionRuntimeState};
use witcode_v4::wire::TopicFrameDeliveryKind;

use crate::events::{EventBus, EventFilter};
use crate::state::{
    InnerState, PendingModelRequest, SessionLifecycle, SessionModelTracker, SubscriptionRoute,
    TopicKind,
};
use crate::usage_observability::{turn_usage_status, UsageWrite};
use crate::wire::{now_ms, plain, WorkspaceTarget};
use witcode_storage::sqlite::usage_store::{ModelUsageRecord, UsageStatus};

/// Hook mirroring a promoted native V4 session into `tasks-index.sqlite`.
///
/// Installed by the desktop host assembly (`src-tauri/src/host.rs`) so the
/// project sidebar and draft-promotion barrier can observe V4 sessions. When
/// unset (unit tests without a task service) task-index mirroring is skipped.
pub type TaskIndexSyncHook = Arc<dyn Fn(&Json) -> Result<Json, String> + Send + Sync>;

/// Injectable dependencies for [`WitCodeAgentService`].
pub struct WitCodeAgentServiceOptions {
    /// Shared native host services (providers, sessions, V4 runtime, storage…).
    pub host: Arc<HostServices>,
    /// Optional override for the plugin-management backend.
    pub plugin_management: Option<Arc<PluginManagementService>>,
    /// Optional override for the plugin-ui bridge backend.
    pub plugin_ui_bridge: Option<Arc<PluginUiBridgeService>>,
    /// Optional override for the plugin-ui sampling backend.
    pub plugin_ui_sampling: Option<Arc<PluginUiSamplingService>>,
    /// Optional override for the plugin-ui app-tools backend.
    pub plugin_ui_app_tools: Option<Arc<PluginUiAppToolsService>>,
    /// Optional task-index mirror for promoted V4 sessions.
    pub task_index_sync: Option<TaskIndexSyncHook>,
}

impl WitCodeAgentServiceOptions {
    pub fn new(host: Arc<HostServices>) -> Self {
        Self {
            host,
            plugin_management: None,
            plugin_ui_bridge: None,
            plugin_ui_sampling: None,
            plugin_ui_app_tools: None,
            task_index_sync: None,
        }
    }

    pub fn with_plugin_management(mut self, service: Arc<PluginManagementService>) -> Self {
        self.plugin_management = Some(service);
        self
    }

    pub fn with_plugin_ui_bridge(mut self, service: Arc<PluginUiBridgeService>) -> Self {
        self.plugin_ui_bridge = Some(service);
        self
    }

    pub fn with_plugin_ui_sampling(mut self, service: Arc<PluginUiSamplingService>) -> Self {
        self.plugin_ui_sampling = Some(service);
        self
    }

    pub fn with_plugin_ui_app_tools(mut self, service: Arc<PluginUiAppToolsService>) -> Self {
        self.plugin_ui_app_tools = Some(service);
        self
    }

    pub fn with_task_index_sync(mut self, hook: TaskIndexSyncHook) -> Self {
        self.task_index_sync = Some(hook);
        self
    }
}

/// Report of a cold-start V4 conversation projection restore.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct V4ProjectionRestoreReport {
    /// Persisted events applied to the projection.
    pub(crate) applied_events: usize,
    /// Persisted events skipped because the projection has no reducer for them.
    pub(crate) skipped_events: usize,
    /// Snapshot sequence after restore (persisted sequence floor).
    pub(crate) seq: i64,
    /// Snapshot revision after restore.
    pub(crate) revision: i64,
    /// Number of rows in the restored row window.
    pub(crate) rows: usize,
}

/// Synthetic terminal outcome used when a V4 turn projection left in Running
/// must be settled without a live terminal event.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum StuckTurnSettlement {
    /// User stop / process interruption: projects `CompletedInterrupted`.
    Interrupted,
    /// Native turn failed before its terminal event could be projected.
    Failed { message: String },
    /// Native turn completed but its terminal projection event was lost.
    Completed { result_type: String },
}

/// Native Rust implementation of the WitCode v4.2.0 `witcode-agent` service
/// channel (144 methods, 27 events).
pub struct WitCodeAgentService {
    pub(crate) host: Arc<HostServices>,
    pub(crate) paths: WitcodePaths,
    pub(crate) plugin_management: Arc<PluginManagementService>,
    pub(crate) plugin_ui_bridge: Arc<PluginUiBridgeService>,
    pub(crate) plugin_ui_sampling: Arc<PluginUiSamplingService>,
    pub(crate) plugin_ui_app_tools: Arc<PluginUiAppToolsService>,
    pub(crate) task_index_sync: Option<TaskIndexSyncHook>,
    pub(crate) events: EventBus,
    pub(crate) inner: Arc<Mutex<InnerState>>,
    /// Dedicated connection for usage observability writes. Kept separate
    /// from `inner` so SQLite I/O never runs while the state lock is held.
    pub(crate) usage_db: Mutex<Option<rusqlite::Connection>>,
    pub(crate) connection_id: String,
    pump_started: AtomicBool,
    automation_scheduler_started: AtomicBool,
    update_listener_id: Mutex<Option<u64>>,
    /// Serializes goal mutations so `expectedRevision` checks are atomic with
    /// the subsequent projection/persistence updates.
    pub(crate) goal_mutation_lock: tokio::sync::Mutex<()>,
    /// Native off-peak execution controller (initialized in `with_options`
    /// once the `Arc<Self>` exists because it holds only weak references).
    off_peak: OnceLock<Arc<crate::off_peak_controller::OffPeakController>>,
}

impl WitCodeAgentService {
    /// Builds the service with default native backends derived from `host`.
    pub fn new(host: Arc<HostServices>) -> Arc<Self> {
        Self::with_options(WitCodeAgentServiceOptions::new(host))
    }

    /// Builds the service from explicit options (injectable backends).
    pub fn with_options(options: WitCodeAgentServiceOptions) -> Arc<Self> {
        let WitCodeAgentServiceOptions {
            host,
            plugin_management,
            plugin_ui_bridge,
            plugin_ui_sampling,
            plugin_ui_app_tools,
            task_index_sync,
        } = options;
        let paths = host.paths.clone();
        let plugin_management = plugin_management
            .unwrap_or_else(|| Arc::new(PluginManagementService::new(paths.clone())));
        let plugin_ui_bridge =
            plugin_ui_bridge.unwrap_or_else(|| Arc::new(PluginUiBridgeService::new()));
        let plugin_ui_sampling =
            plugin_ui_sampling.unwrap_or_else(|| Arc::new(PluginUiSamplingService::new()));
        let plugin_ui_app_tools =
            plugin_ui_app_tools.unwrap_or_else(|| Arc::new(PluginUiAppToolsService::new()));
        let service = Arc::new(Self {
            host,
            paths,
            plugin_management,
            plugin_ui_bridge,
            plugin_ui_sampling,
            plugin_ui_app_tools,
            task_index_sync,
            events: EventBus::new(),
            inner: Arc::new(Mutex::new(InnerState::new())),
            usage_db: Mutex::new(None),
            connection_id: format!("native-v4-{}", Uuid::new_v4()),
            pump_started: AtomicBool::new(false),
            automation_scheduler_started: AtomicBool::new(false),
            update_listener_id: Mutex::new(None),
            goal_mutation_lock: tokio::sync::Mutex::new(()),
            off_peak: OnceLock::new(),
        });
        let off_peak = Arc::new(crate::off_peak_controller::OffPeakController::for_service(
            &service,
        ));
        let _ = service.off_peak.set(off_peak);
        let weak = Arc::downgrade(&service);
        let listener_id = service
            .host
            .agent
            .subscribe_updates(Arc::new(move |update| {
                if let Some(service) = weak.upgrade() {
                    service.on_agent_runtime_update(update);
                }
            }));
        if let Ok(mut guard) = service.update_listener_id.lock() {
            *guard = Some(listener_id);
        }
        service.ensure_off_peak_scheduler_started();
        service
    }

    /// Shared host services.
    pub fn host(&self) -> &Arc<HostServices> {
        &self.host
    }

    /// Storage path oracle used by this service.
    pub fn paths(&self) -> &WitcodePaths {
        &self.paths
    }

    /// Returns the tool-facing automation port backed by this service's
    /// `tasks-index.sqlite` store (workspace derived from `ToolContext`).
    pub fn automation_port(&self) -> Arc<dyn witcode_tools::AutomationPort> {
        crate::automation_port::automation_port_for_service(self)
    }

    /// Returns a tool-facing automation port bound to a specific workspace
    /// (`workspaceIdentity?.trim() || workspacePath`), for per-turn host
    /// wiring where the workspace identity is known.
    pub fn automation_port_for_workspace(
        &self,
        workspace_path: impl Into<String>,
        workspace_identity: Option<String>,
    ) -> Result<Arc<dyn witcode_tools::AutomationPort>, crate::AutomationStoreError> {
        crate::automation_port::automation_port_for_workspace(
            self,
            workspace_path,
            workspace_identity,
        )
    }

    /// Returns a tool-facing automation port that resolves each call's
    /// workspace from the session id (in-memory session→workspace target, then
    /// the persisted session row). Unknown sessions fail closed.
    pub fn automation_port_resolving_sessions(&self) -> Arc<dyn witcode_tools::AutomationPort> {
        crate::automation_port::automation_port_for_sessions(self)
    }

    /// Returns the SQLite automation store backing this service.
    pub fn automation_store(&self) -> crate::SqliteAutomationStore {
        crate::automation_port::automation_store_for_service(self)
    }

    /// Shared V4 in-memory runtime.
    pub fn v4_runtime(&self) -> &Arc<InMemoryRuntime> {
        &self.host.v4_runtime
    }

    /// Shared event bus (for diagnostics/tests).
    #[allow(dead_code)]
    pub(crate) fn event_bus(&self) -> &EventBus {
        &self.events
    }

    /// Locks the internal state.
    pub(crate) fn lock_inner(&self) -> std::sync::MutexGuard<'_, InnerState> {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Mirrors a promoted V4 session into the task index. Failures are
    /// logged (never silently swallowed) and do not abort the agent turn.
    pub(crate) fn sync_task_index(&self, params: Json) {
        let Some(hook) = &self.task_index_sync else {
            return;
        };
        if let Err(error) = hook(&params) {
            tracing::warn!(
                session_id = params
                    .get("sessionId")
                    .and_then(Json::as_str)
                    .unwrap_or_default(),
                %error,
                "failed to mirror V4 session into task index"
            );
        }
    }

    /// Resolves the workspace target from params (path/identity/key).
    pub(crate) fn workspace_target(&self, params: &Json) -> Result<WorkspaceTarget, Error> {
        WorkspaceTarget::from_params(params)
    }

    /// Records the session → workspace mapping used by event filters.
    ///
    /// The map is only a cache for already-verified ownership, so an existing
    /// binding is never overwritten with a different workspace key.
    pub(crate) fn record_session_workspace(&self, session_id: &str, workspace_key: &str) {
        let session_id = session_id.trim();
        let workspace_key = workspace_key.trim();
        if session_id.is_empty() || workspace_key.is_empty() {
            return;
        }
        let mut state = self.lock_inner();
        match state.session_workspaces.get(session_id) {
            Some(existing) if existing.trim() == workspace_key => {}
            Some(_) => {
                tracing::warn!(session_id, "ignoring conflicting session workspace mapping");
            }
            None => {
                state
                    .session_workspaces
                    .insert(session_id.to_string(), workspace_key.to_string());
            }
        }
    }

    /// Looks up a session's workspace key.
    #[allow(dead_code)]
    pub(crate) fn session_workspace_key(&self, session_id: &str) -> Option<String> {
        let state = self.lock_inner();
        state.workspace_for_session(session_id).map(str::to_string)
    }

    /// Marks that the background automation scheduler task actually started on
    /// its runtime (used for lifecycle diagnostics and host startup tests).
    pub(crate) fn mark_automation_scheduler_started(&self) {
        self.automation_scheduler_started
            .store(true, Ordering::SeqCst);
    }

    /// Whether the background automation scheduler loop has started for this
    /// service instance.
    pub fn automation_scheduler_started(&self) -> bool {
        self.automation_scheduler_started.load(Ordering::SeqCst)
    }

    /// Ensures the native off-peak execution controller has installed its
    /// ticket/execution hooks on the off-peak task service and started its
    /// scheduling loop on the current Tokio runtime (idempotent).
    pub fn ensure_off_peak_scheduler_started(self: &Arc<Self>) {
        if let Some(controller) = self.off_peak.get() {
            controller.ensure_started();
        }
    }

    /// Stops the off-peak execution controller: cancels in-flight turns (their
    /// completions requeue the persisted tasks) and stops the loop.
    pub fn stop_off_peak_scheduler(&self) {
        if let Some(controller) = self.off_peak.get() {
            controller.stop();
        }
    }

    /// Claims due off-peak tasks at `now` and spawns their execution turns on
    /// the current Tokio runtime. Returns the number of executions started.
    pub fn tick_off_peak_scheduler(self: &Arc<Self>, now: i64) -> usize {
        self.off_peak
            .get()
            .map(|controller| controller.tick_and_spawn(now))
            .unwrap_or(0)
    }

    /// Number of active off-peak executions currently tracked by the
    /// controller (diagnostics/tests).
    pub fn off_peak_execution_count(&self) -> usize {
        self.off_peak
            .get()
            .map(|controller| controller.active_count())
            .unwrap_or(0)
    }

    pub(crate) async fn control_off_peak_execution(
        &self,
        target: &WorkspaceTarget,
        control: &Json,
    ) -> Result<bool, crate::off_peak_controller::OffPeakControlError> {
        match self.off_peak.get() {
            Some(controller) => controller.handle_control(target, control).await,
            None => Ok(false),
        }
    }

    /// Registers a running automation turn so pause/disable/restart/delete can
    /// cancel it.
    pub(crate) fn register_automation_turn(
        &self,
        automation_id: &str,
        run_id: &str,
        cancel: witcode_agent::cancel::CancelToken,
    ) {
        let automation_id = automation_id.trim();
        let run_id = run_id.trim();
        if automation_id.is_empty() {
            return;
        }
        let mut state = self.lock_inner();
        let handles = state
            .automation_turns
            .entry(automation_id.to_string())
            .or_default();
        if handles.iter().any(|handle| handle.run_id == run_id) {
            return;
        }
        handles.push(crate::state::AutomationTurnHandle {
            run_id: run_id.to_string(),
            cancel,
        });
    }

    /// Removes a finished automation turn from the cancellation registry.
    pub(crate) fn unregister_automation_turn(&self, automation_id: &str, run_id: &str) {
        let automation_id = automation_id.trim();
        let run_id = run_id.trim();
        if automation_id.is_empty() {
            return;
        }
        let mut state = self.lock_inner();
        let remove_entry = if let Some(handles) = state.automation_turns.get_mut(automation_id) {
            handles.retain(|handle| handle.run_id != run_id);
            handles.is_empty()
        } else {
            false
        };
        if remove_entry {
            state.automation_turns.remove(automation_id);
        }
    }

    /// Cancels every in-flight automation turn registered for `automation_id`.
    /// Returns the number of turns whose cancel token was signalled.
    pub(crate) fn cancel_automation_turns(&self, automation_id: &str) -> usize {
        self.lock_inner().cancel_automation_turns(automation_id)
    }

    /// Lazily starts the V4 frame pump task (weak reference so it exits when
    /// the service is dropped).
    pub(crate) fn ensure_pump(self: &Arc<Self>) {
        if self.pump_started.swap(true, Ordering::SeqCst) {
            return;
        }
        let weak = Arc::downgrade(self);
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            self.pump_started.store(false, Ordering::SeqCst);
            return;
        };
        handle.spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_millis(10)).await;
                let Some(service) = weak.upgrade() else {
                    break;
                };
                service.pump_subscriptions();
                drop(service);
            }
        });
    }

    /// Drains buffered frames for every tracked V4 subscription and emits them
    /// as online wire frames.
    pub(crate) fn pump_subscriptions(&self) {
        let ids: Vec<String> = {
            let state = self.lock_inner();
            state.subscriptions.keys().cloned().collect()
        };
        for id in ids {
            while let Some(frame) = self.host.v4_runtime.flush(&id) {
                self.deliver_online_frame(&id, frame);
            }
        }
    }

    fn deliver_online_frame(&self, subscription_id: &str, frame: RuntimeFrame) {
        let (kind, topic, frame_json) = match frame {
            RuntimeFrame::Conversation(frame) => (
                TopicKind::Conversation,
                frame.topic.clone(),
                serde_json::to_value(&frame).unwrap_or(Json::Null),
            ),
            RuntimeFrame::SessionsIndex(frame) => (
                TopicKind::SessionsIndex,
                frame.topic.clone(),
                serde_json::to_value(&frame).unwrap_or(Json::Null),
            ),
            RuntimeFrame::WorkspaceConfig(frame) => (
                TopicKind::WorkspaceConfig,
                frame.topic.clone(),
                serde_json::to_value(&frame).unwrap_or(Json::Null),
            ),
        };
        let ordinal = {
            let mut state = self.lock_inner();
            let Some(route) = state.subscriptions.get_mut(subscription_id) else {
                return;
            };
            let ordinal = route.next_ordinal;
            route.next_ordinal += 1;
            ordinal
        };
        let logical_frame_id = format!("{subscription_id}:{ordinal}");
        self.emit_wire_frame(
            kind,
            &topic,
            subscription_id,
            ordinal,
            &logical_frame_id,
            TopicFrameDeliveryKind::Online,
            frame_json,
        );
    }

    /// Emits one complete `TopicWireFrame` for a tracked subscription.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn emit_wire_frame(
        &self,
        kind: TopicKind,
        topic: &str,
        subscription_id: &str,
        ordinal: i64,
        logical_frame_id: &str,
        delivery_kind: TopicFrameDeliveryKind,
        frame: Json,
    ) {
        let delivery_kind_json =
            serde_json::to_value(delivery_kind).unwrap_or_else(|_| json!("online"));
        let payload = json!({
            "kind": "complete",
            "wireVersion": witcode_v4::constants::V4_WIRE_PROTOCOL_VERSION,
            "deliveryKind": delivery_kind_json,
            "logicalFrameId": logical_frame_id,
            "logicalFrameOrdinal": ordinal,
            "topic": topic,
            "subscriptionId": subscription_id,
            "frame": frame,
        });
        self.events.emit(kind.frame_event(), &payload);
    }

    /// Registers a tracked subscription route (returns nothing; replaces an
    /// existing route with the same subscription id).
    pub(crate) fn register_route(
        &self,
        kind: TopicKind,
        topic: &str,
        subscription_id: &str,
        workspace_key: &str,
        connection_id: &str,
        next_ordinal: i64,
    ) {
        let mut state = self.lock_inner();
        state.subscriptions.insert(
            subscription_id.to_string(),
            SubscriptionRoute {
                topic: topic.to_string(),
                subscription_id: subscription_id.to_string(),
                kind,
                workspace_key: workspace_key.to_string(),
                connection_id: connection_id.to_string(),
                next_ordinal,
            },
        );
    }

    /// Removes a subscription route.
    pub(crate) fn remove_route(&self, subscription_id: &str) -> Option<SubscriptionRoute> {
        let mut state = self.lock_inner();
        state.subscriptions.remove(subscription_id)
    }

    /// Looks up a subscription route.
    pub(crate) fn route(&self, subscription_id: &str) -> Option<SubscriptionRoute> {
        let state = self.lock_inner();
        state.subscriptions.get(subscription_id).cloned()
    }

    /// Emits a session lifecycle snapshot and stores it.
    pub(crate) fn set_session_lifecycle(
        &self,
        session_id: &str,
        workspace_key: &str,
        state_name: &str,
        last_error: Option<Json>,
        revision: Option<i64>,
    ) {
        let record = {
            let mut state = self.lock_inner();
            let generation = state.generation;
            let existing = state.session_lifecycles.get(session_id);
            let rev = revision
                .or_else(|| existing.map(|entry| entry.revision))
                .unwrap_or(0);
            let record = SessionLifecycle {
                session_id: session_id.to_string(),
                workspace_key: workspace_key.to_string(),
                state: state_name.to_string(),
                generation,
                revision: rev,
                last_error,
            };
            state
                .session_lifecycles
                .insert(session_id.to_string(), record.clone());
            record
        };
        let payload = record.to_json();
        self.events.emit("onDynamicSessionLifecycle", &payload);
    }

    /// Current lifecycle snapshot for a session (if tracked).
    pub(crate) fn session_lifecycle(&self, session_id: &str) -> Option<Json> {
        let state = self.lock_inner();
        state
            .session_lifecycles
            .get(session_id)
            .map(|rec| rec.to_json())
    }

    /// Emits `onAgentRuntimeLifecycle` for a workspace.
    pub(crate) fn emit_runtime_lifecycle(&self, target: &WorkspaceTarget, state_name: &str) {
        let generation = self.lock_inner().generation;
        let identity = format!(
            "{}:{}:{}",
            target.workspace_key,
            generation,
            std::process::id()
        );
        let mut payload = Map::new();
        payload.insert(
            "workspacePath".to_string(),
            Json::String(target.workspace_path.clone()),
        );
        if let Some(identity_value) = &target.workspace_identity {
            payload.insert(
                "workspaceIdentity".to_string(),
                Json::String(identity_value.clone()),
            );
        }
        payload.insert(
            "workspaceKey".to_string(),
            Json::String(target.workspace_key.clone()),
        );
        payload.insert(
            "runtimeIdentity".to_string(),
            json!({
                "generation": generation,
                "identity": identity,
                "processId": std::process::id(),
                "workspaceKey": target.workspace_key,
            }),
        );
        payload.insert("state".to_string(), Json::String(state_name.to_string()));
        self.events
            .emit("onAgentRuntimeLifecycle", &Json::Object(payload));
    }

    /// Emits `onAgentRuntimeRestarted` (`{workspaceKey}`).
    pub(crate) fn emit_runtime_restarted(&self, workspace_key: &str) {
        self.events.emit(
            "onAgentRuntimeRestarted",
            &json!({"workspaceKey": workspace_key}),
        );
    }

    /// Emits `onDynamicContextCompositionChanged` (`{sessionId, revision}`),
    /// allocating a monotonically increasing revision when live telemetry is
    /// being tracked for the session.
    pub(crate) fn emit_context_composition_changed(&self, session_id: &str, revision: i64) {
        let emitted = {
            let mut state = self.lock_inner();
            if let Some(tracker) = state.model_trackers.get_mut(session_id) {
                tracker.composition_revision =
                    tracker.composition_revision.max(revision).saturating_add(1);
                tracker.composition_revision
            } else {
                revision.max(0)
            }
        };
        self.emit_context_composition_event(session_id, emitted);
    }

    fn emit_context_composition_event(&self, session_id: &str, revision: i64) {
        self.events.emit(
            "onDynamicContextCompositionChanged",
            &json!({"sessionId": session_id, "revision": revision}),
        );
    }

    /// Emits `onDynamicStorageStartupState` and records the state.
    pub(crate) fn publish_storage_state(&self, workspace_key: &str, state: Json) -> u64 {
        let (generation, payload) = {
            let mut inner = self.lock_inner();
            inner.storage_generation += 1;
            let generation = inner.storage_generation;
            inner.storage_states.insert(
                workspace_key.to_string(),
                crate::state::StorageEntry {
                    generation,
                    state: Some(state.clone()),
                },
            );
            (
                generation,
                json!({
                    "workspaceKey": workspace_key,
                    "generation": generation,
                    "state": state,
                }),
            )
        };
        self.events.emit("onDynamicStorageStartupState", &payload);
        generation
    }

    /// Subscribes to a V4 conversation topic and emits the initial frame.
    pub(crate) async fn subscribe_conversation_route(
        self: &Arc<Self>,
        session_id: &str,
        workspace_key: &str,
        connection_id: &str,
        client_mode: witcode_v4::constants::ClientMode,
        base: Option<witcode_v4::transport::SubscribeBase>,
        workflow_run_deltas: bool,
    ) -> Result<witcode_v4::topic::ConversationSubscribeResult, Error> {
        let runtime = &self.host.v4_runtime;
        let started = std::time::Instant::now();
        let request = ConversationSubscribeRequest::new(session_id, connection_id)
            .with_profile(client_mode.delivery_profile())
            .with_base(base)
            .with_workflow_run_deltas(workflow_run_deltas);
        let mut result = runtime
            .subscribe_conversation(request)
            .await
            .map_err(|error| plain(format!("subscribeConversationV4 failed: {error}")))?;
        let subscription_id = result.ack.subscription_id.clone();
        let topic = conversation_topic(session_id);
        let next_ordinal = result
            .reservation
            .as_ref()
            .map(|reservation| reservation.logical_frame_ordinal + 1)
            .unwrap_or(1);
        self.record_session_workspace(session_id, workspace_key);
        self.register_route(
            TopicKind::Conversation,
            &topic,
            &subscription_id,
            workspace_key,
            connection_id,
            next_ordinal,
        );
        if let Some(reservation) = &result.reservation {
            let frame = serde_json::to_value(&reservation.frame).unwrap_or(Json::Null);
            self.emit_wire_frame(
                TopicKind::Conversation,
                &reservation.frame.topic,
                &reservation.subscription_id,
                reservation.logical_frame_ordinal,
                &reservation.logical_frame_id,
                reservation.delivery_kind,
                frame,
            );
        }
        let snapshot_row_count = runtime
            .snapshot(session_id)
            .await
            .map(|snapshot| snapshot.rows.window.len() as i64);
        let elapsed_ms = started.elapsed().as_millis().min(i64::MAX as u128) as i64;
        result.ack.open_timing = Some(ConversationOpenTiming {
            version: 1,
            host_prepare_ms: Some(elapsed_ms),
            provider_registry_sync_ms: None,
            task_meta_read_ms: None,
            cli_request_ms: None,
            cli_bootstrap_ms: None,
            cli_session_restore_ms: None,
            history_ready_ms: None,
            initial_frame_encode_ms: Some(0),
            cli_process_state: None,
            session_runtime_state: Some(if snapshot_row_count.is_some() {
                SessionRuntimeState::Warm
            } else {
                SessionRuntimeState::Cold
            }),
            snapshot_row_count,
        });
        self.ensure_pump();
        Ok(result)
    }

    /// Subscribes to a workspace topic (`sessions-index/*` or
    /// `workspace-config/*`) and emits the initial frame.
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn subscribe_workspace_topic_route(
        self: &Arc<Self>,
        _kind: TopicKind,
        topic: String,
        workspace_key: &str,
        connection_id: &str,
        client_mode: witcode_v4::constants::ClientMode,
        base: Option<witcode_v4::transport::SubscribeBase>,
        visibility: Option<witcode_v4::transport::SubscribeVisibility>,
    ) -> Result<Value, Error> {
        let runtime = &self.host.v4_runtime;
        runtime.ensure_workspace(workspace_key);
        let params = witcode_v4::transport::V4ConversationSubscribeParams {
            topic: topic.clone(),
            base,
            retry_initialization: None,
            visibility,
            additional_directories: None,
            connection_id: connection_id.to_string(),
            client_mode,
            workspace: None,
            legacy_task_ids: None,
            worktree_session_ids: None,
            resume_thought_level: None,
            workflow_run_deltas: None,
            plugin_discovery_ui: None,
            history_first: None,
        };
        let result = runtime
            .subscribe_topic(&params)
            .await
            .map_err(|error| plain(format!("subscribe failed: {error}")))?;
        match result {
            RuntimeSubscribeResult::SessionsIndex(result) => {
                let ack = serde_json::to_value(&result.ack).unwrap_or(Json::Null);
                let next_ordinal = result
                    .reservation
                    .as_ref()
                    .map(|reservation| reservation.logical_frame_ordinal + 1)
                    .unwrap_or(1);
                self.register_route(
                    TopicKind::SessionsIndex,
                    &topic,
                    &result.ack.subscription_id,
                    workspace_key,
                    connection_id,
                    next_ordinal,
                );
                if let Some(reservation) = &result.reservation {
                    let frame = serde_json::to_value(&reservation.frame).unwrap_or(Json::Null);
                    self.emit_wire_frame(
                        TopicKind::SessionsIndex,
                        &reservation.frame.topic,
                        &reservation.subscription_id,
                        reservation.logical_frame_ordinal,
                        &reservation.logical_frame_id,
                        reservation.delivery_kind,
                        frame,
                    );
                }
                self.ensure_pump();
                Ok(Value::from(json!({ "ack": ack })))
            }
            RuntimeSubscribeResult::WorkspaceConfig(result) => {
                let ack = serde_json::to_value(&result.ack).unwrap_or(Json::Null);
                let next_ordinal = result
                    .reservation
                    .as_ref()
                    .map(|reservation| reservation.logical_frame_ordinal + 1)
                    .unwrap_or(1);
                self.register_route(
                    TopicKind::WorkspaceConfig,
                    &topic,
                    &result.ack.subscription_id,
                    workspace_key,
                    connection_id,
                    next_ordinal,
                );
                if let Some(reservation) = &result.reservation {
                    let frame = serde_json::to_value(&reservation.frame).unwrap_or(Json::Null);
                    self.emit_wire_frame(
                        TopicKind::WorkspaceConfig,
                        &reservation.frame.topic,
                        &reservation.subscription_id,
                        reservation.logical_frame_ordinal,
                        &reservation.logical_frame_id,
                        reservation.delivery_kind,
                        frame,
                    );
                }
                self.ensure_pump();
                Ok(Value::from(json!({ "ack": ack })))
            }
            RuntimeSubscribeResult::Conversation(_) => {
                Err(plain(format!("unexpected conversation topic: {topic}")))
            }
        }
    }

    /// Converts a live agent runtime update into `session.event` bus events.
    ///
    /// Host-originated subagent lifecycle events are persisted for cold
    /// restore but intentionally not broadcast on the legacy `session.event`
    /// bus: the UI's strict session-event schema does not accept them and
    /// would drop the whole event batch. The host runtime has already ingested
    /// them into the V4 projection before notifying this listener, so
    /// re-ingesting here would duplicate projection deltas.
    fn on_agent_runtime_update(&self, update: &AgentRuntimeUpdate) {
        match update {
            AgentRuntimeUpdate::AgentEvent(event) => self.handle_agent_session_event(event),
            // The host runtime flushes its own internal subscriptions; frames
            // for UI-facing subscriptions are drained by `pump_subscriptions`.
            AgentRuntimeUpdate::ConversationFrame(_)
            | AgentRuntimeUpdate::SessionsIndexFrame(_) => {}
        }
    }

    fn handle_agent_session_event(&self, event: &AgentSessionEvent) {
        // Mirrored subagent interactions are live-projection only: the host
        // runtime has already ingested them into the parent V4 projection and
        // flushed frames. Never persist them or broadcast legacy
        // `session.event` entries (which would duplicate the dialog and leak
        // namespaced tool call ids into the legacy timeline).
        if is_mirrored_subagent_interaction_event(event) {
            return;
        }
        let (revision, model_usage) = self.track_runtime_model_event(event);
        if let Some(write) = model_usage {
            self.apply_usage_write(write);
        }
        if let Some(revision) = revision {
            self.emit_context_composition_event(&event.session_id, revision);
        }
        // Usage observability rows are written before the UI-facing event is
        // emitted, so a subscriber observing `turn.completed` can read the
        // settled row immediately. Writes never hold `inner`.
        if let Some(write) = self.usage_write_for_session_event(event) {
            self.apply_usage_write(write);
        }
        if let Some((ui_type, mapped)) = map_agent_event_payload(event) {
            let seq = self.allocate_session_event_seq(&event.session_id);
            let envelope = build_session_event_envelope(event, ui_type, mapped, seq);
            persist_agent_session_event(&self.paths, &event.session_id, &envelope);
            self.emit_session_event(json!({
                "type": "session.event",
                "event": envelope,
            }));
        } else if is_subagent_projection_event(event.event_type) {
            // Subagent events carry the native payload shape that the V4
            // projection consumes live; persist it unchanged for cold replay.
            let seq = self.allocate_session_event_seq(&event.session_id);
            let payload = match &event.payload {
                Json::Object(payload) => Json::Object(payload.clone()),
                _ => Json::Object(Map::new()),
            };
            let envelope =
                build_session_event_envelope(event, event.event_type.as_str(), payload, seq);
            persist_agent_session_event(&self.paths, &event.session_id, &envelope);
        }
    }

    /// Public helper for tests/integration: feeds one host agent session event
    /// through the same persistence pipeline as the live runtime update
    /// listener (`on_agent_runtime_update`).
    pub fn ingest_agent_session_event_for_test(&self, event: &AgentSessionEvent) {
        self.handle_agent_session_event(event);
    }

    /// Records real runtime model lifecycle events into the per-session
    /// telemetry tracker. Returns the new context-composition revision when
    /// the composition changed and listeners should be notified, plus a
    /// `model_usage` write collected under the same lock (applied by the
    /// caller after the lock is released).
    fn track_runtime_model_event(
        &self,
        event: &AgentSessionEvent,
    ) -> (Option<i64>, Option<UsageWrite>) {
        let raw_type = event.event_type.as_str();
        if !matches!(
            raw_type,
            "model_request" | "model_streaming" | "model_complete" | "model_error"
        ) {
            return (None, None);
        }
        let session_id = event.session_id.clone();
        let recorded_at = event.timestamp.timestamp_millis();
        let event_key = event.id.clone();
        let trace_id = event.trace_id.clone();
        let mut usage_write: Option<UsageWrite> = None;
        let mut state = self.lock_inner();
        let revision = match raw_type {
            "model_request" => {
                {
                    let counts = state
                        .model_request_counts
                        .entry(session_id.clone())
                        .or_insert((0, 0));
                    counts.0 += 1;
                }
                let tracker = state.model_trackers.entry(session_id.clone()).or_default();
                let request_index = tracker.next_request_index;
                tracker.next_request_index += 1;
                let provider_id = payload_non_empty_str(&event.payload, "providerId");
                let model_id = payload_non_empty_str(&event.payload, "modelId");
                let query_source = payload_non_empty_str(&event.payload, "querySource");
                if let Some(provider) = &provider_id {
                    tracker.last_provider_id = Some(provider.clone());
                }
                if let Some(model) = &model_id {
                    tracker.last_model_id = Some(model.clone());
                }
                tracker.first_output_at_ms = None;
                tracker.active_request = Some(PendingModelRequest {
                    event_key: event_key.clone(),
                    request_id: event_key.clone(),
                    request_index,
                    started_at_ms: recorded_at,
                    provider_id: provider_id.clone(),
                    model_id: model_id.clone(),
                    query_source: query_source.clone(),
                });
                push_network_entry(
                    tracker,
                    build_network_entry(
                        &event_key,
                        &trace_id,
                        recorded_at,
                        "model_request_started",
                        Some(&event_key),
                        provider_id.as_deref(),
                        model_id.as_deref(),
                        query_source.as_deref(),
                        None,
                        None,
                        None,
                        None,
                    ),
                );
                if let Some(composition) = event
                    .payload
                    .get("contextComposition")
                    .filter(|value| value.is_object())
                {
                    tracker.composition = Some(composition.clone());
                    tracker.composition_measured_at = Some(recorded_at);
                    tracker.composition_revision += 1;
                    Some(tracker.composition_revision)
                } else {
                    None
                }
            }
            "model_streaming" => {
                let tracker = state.model_trackers.entry(session_id.clone()).or_default();
                if tracker.active_request.is_some() && tracker.first_output_at_ms.is_none() {
                    let kind = event
                        .payload
                        .get("kind")
                        .and_then(Json::as_str)
                        .unwrap_or_default();
                    let has_delta = event
                        .payload
                        .get("delta")
                        .and_then(Json::as_str)
                        .is_some_and(|delta| !delta.is_empty());
                    let is_output_kind = matches!(
                        kind,
                        "text_start"
                            | "text_delta"
                            | "reasoning_start"
                            | "reasoning_delta"
                            | "tool_input_start"
                            | "tool_input_delta"
                            | "tool_call"
                    );
                    if has_delta || is_output_kind {
                        tracker.first_output_at_ms = Some(recorded_at);
                    }
                }
                None
            }
            "model_complete" => {
                // Failures recorded for the current logical request survive
                // until the turn settles, so a replayed `model_complete`
                // recomputes the same `retry_count` instead of resetting it.
                let completed_retry_count = state
                    .model_trackers
                    .get(&session_id)
                    .and_then(|tracker| tracker.active_request.as_ref())
                    .and_then(|request| {
                        state
                            .model_attempts
                            .get(&(session_id.clone(), request.request_id.clone()))
                    })
                    .map(|attempts| attempts.failed_event_ids.len() as i64)
                    .unwrap_or(0);
                let tracker = state.model_trackers.entry(session_id.clone()).or_default();
                let pending = tracker.active_request.take();
                let first_output_at_ms = tracker.first_output_at_ms.take();
                let request_index = pending
                    .as_ref()
                    .map(|request| request.request_index)
                    .unwrap_or_else(|| {
                        let index = tracker.next_request_index;
                        tracker.next_request_index += 1;
                        index
                    });
                let request_id = pending
                    .as_ref()
                    .map(|request| request.request_id.clone())
                    .unwrap_or_else(|| event_key.clone());
                let provider_id = pending
                    .as_ref()
                    .and_then(|request| request.provider_id.clone())
                    .or_else(|| tracker.last_provider_id.clone());
                let model_id = pending
                    .as_ref()
                    .and_then(|request| request.model_id.clone())
                    .or_else(|| tracker.last_model_id.clone());
                let query_source = payload_non_empty_str(&event.payload, "querySource")
                    .or_else(|| {
                        pending
                            .as_ref()
                            .and_then(|request| request.query_source.clone())
                    })
                    .unwrap_or_else(|| "unknown".to_string());
                let usage = event.payload.get("usage").cloned().unwrap_or(Json::Null);
                let input = non_negative_u64(usage.get("inputTokens"));
                let output = non_negative_u64(usage.get("outputTokens"));
                let reasoning = non_negative_u64(usage.get("reasoningTokens"));
                let cache_read = non_negative_u64(usage.get("cacheReadTokens"));
                let cache_write = non_negative_u64(usage.get("cacheWriteTokens"));
                let provider_total = non_negative_u64(usage.get("totalTokens"));
                let (_computed_input, total, input_window, context_tokens) =
                    derive_usage_totals(input, output, provider_total, cache_read, cache_write);

                let hit_rate = input
                    .filter(|value| *value > 0)
                    .map(|value| cache_read.unwrap_or(0) as f64 / value as f64);
                let generation_duration_ms = first_output_at_ms
                    .filter(|first| recorded_at >= *first)
                    .map(|first| (recorded_at - first) as f64);
                let tokens_per_second = match (output, generation_duration_ms) {
                    (Some(output_tokens), Some(duration_ms)) if duration_ms > 0.0 => {
                        Some(output_tokens as f64 * 1000.0 / duration_ms)
                    }
                    _ => None,
                };

                let mut usage_json = Map::new();
                if let Some(value) = input {
                    usage_json.insert("inputTokens".to_string(), json!(value));
                }
                if let Some(value) = output {
                    usage_json.insert("outputTokens".to_string(), json!(value));
                }
                usage_json.insert("totalTokens".to_string(), json!(total));
                if let Some(value) = reasoning {
                    usage_json.insert("reasoningTokens".to_string(), json!(value));
                }
                if let Some(value) = cache_read {
                    usage_json.insert("cachedInputTokens".to_string(), json!(value));
                }
                if let Some(value) = cache_write {
                    usage_json.insert("cachedWriteInputTokens".to_string(), json!(value));
                }
                let round = json!({
                    "eventKey": event_key,
                    "requestId": request_id,
                    "requestIndex": request_index,
                    "recordedAt": recorded_at.max(0),
                    "usage": Json::Object(usage_json),
                    "hitRate": hit_rate,
                    "generationDurationMs": generation_duration_ms,
                    "tokensPerSecond": tokens_per_second,
                });
                tracker.rounds.push(round);
                if tracker.rounds.len() > 200 {
                    let excess = tracker.rounds.len() - 200;
                    tracker.rounds.drain(0..excess);
                }

                let input_tokens = input.unwrap_or(0);
                let output_tokens = output.unwrap_or(0);
                accumulate_tracker_usage(
                    tracker,
                    input_tokens,
                    output_tokens,
                    total,
                    reasoning.unwrap_or(0),
                    cache_write.unwrap_or(0),
                    cache_read.unwrap_or(0),
                    &query_source,
                );
                tracker.provider_input_tokens = input_window;
                tracker.provider_context_tokens = context_tokens;
                if let Some(context_window) = non_negative_u64(event.payload.get("contextWindow")) {
                    tracker.context_window = Some(context_window);
                }

                let duration_ms = pending.as_ref().and_then(|request| {
                    (recorded_at >= request.started_at_ms)
                        .then_some((recorded_at - request.started_at_ms) as u64)
                });
                let started_at = pending
                    .as_ref()
                    .map(|request| request.started_at_ms)
                    .unwrap_or(recorded_at);
                let first_token_at = first_output_at_ms.filter(|first| *first >= started_at);
                usage_write = Some(UsageWrite::Model(Box::new(ModelUsageRecord {
                    id: format!("mu_{}_{}", session_id, request_id),
                    logical_request_id: request_id.clone(),
                    attempt_index: completed_retry_count,
                    session_id: session_id.clone(),
                    turn_id: event
                        .turn_id
                        .as_deref()
                        .map(str::trim)
                        .filter(|value| !value.is_empty())
                        .map(str::to_string),
                    trace_id: Some(trace_id.clone()).filter(|value| !value.trim().is_empty()),
                    query_source: query_source.clone(),
                    provider_id: provider_id.clone().unwrap_or_else(|| "unknown".to_string()),
                    model_id: model_id.clone().unwrap_or_else(|| "unknown".to_string()),
                    status: UsageStatus::Completed,
                    started_at,
                    first_token_at,
                    completed_at: Some(recorded_at),
                    duration_ms: (recorded_at >= started_at).then_some(recorded_at - started_at),
                    time_to_first_token_ms: first_token_at.map(|first| first - started_at),
                    finish_reason: payload_non_empty_str(&event.payload, "stopReason"),
                    tool_call_count: event
                        .payload
                        .get("toolCallCount")
                        .and_then(Json::as_u64)
                        .unwrap_or(0) as i64,
                    input_tokens: input.unwrap_or(0) as i64,
                    output_tokens: output.unwrap_or(0) as i64,
                    reasoning_tokens: reasoning.unwrap_or(0) as i64,
                    cache_creation_input_tokens: cache_write.unwrap_or(0) as i64,
                    cache_read_input_tokens: cache_read.unwrap_or(0) as i64,
                    provider_total_tokens: provider_total.map(|value| value as i64),
                    computed_total_tokens: total as i64,
                    retry_count: completed_retry_count,
                    retryable: false,
                    context_exceeded: false,
                    error_type: None,
                    error_code: None,
                    error_message: None,
                    raw_usage_json: event
                        .payload
                        .get("usage")
                        .filter(|value| !value.is_null())
                        .map(Json::to_string),
                })));
                push_network_entry(
                    tracker,
                    build_network_entry(
                        &event_key,
                        &trace_id,
                        recorded_at,
                        "model_request_completed",
                        Some(&request_id),
                        provider_id.as_deref(),
                        model_id.as_deref(),
                        Some(query_source.as_str()),
                        duration_ms,
                        None,
                        None,
                        None,
                    ),
                );
                if tracker.composition.is_some() {
                    tracker.composition_revision += 1;
                    Some(tracker.composition_revision)
                } else {
                    None
                }
            }
            "model_error" => {
                {
                    let counts = state
                        .model_request_counts
                        .entry(session_id.clone())
                        .or_insert((0, 0));
                    counts.1 += 1;
                }
                let pending = state
                    .model_trackers
                    .get(&session_id)
                    .and_then(|tracker| tracker.active_request.clone());
                // The runtime retries inside one logical request: the single
                // `model_request` is re-issued without another event, so the
                // failed attempt is attributed to the request it belongs to.
                // Distinct event ids make the count replay-safe.
                let turn_id = event
                    .turn_id
                    .as_deref()
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                    .map(str::to_string);
                let failed_attempts = pending
                    .as_ref()
                    .map(|request| {
                        let entry = state
                            .model_attempts
                            .entry((session_id.clone(), request.request_id.clone()))
                            .or_default();
                        entry.failed_event_ids.insert(event_key.clone());
                        entry.failed_event_ids.len() as i64
                    })
                    .unwrap_or(0);
                let tracker = state.model_trackers.entry(session_id.clone()).or_default();
                let request_id = pending
                    .as_ref()
                    .map(|request| request.request_id.clone())
                    .unwrap_or_else(|| event_key.clone());
                let provider_id = pending
                    .as_ref()
                    .and_then(|request| request.provider_id.clone())
                    .or_else(|| tracker.last_provider_id.clone());
                let model_id = pending
                    .as_ref()
                    .and_then(|request| request.model_id.clone())
                    .or_else(|| tracker.last_model_id.clone());
                let query_source = pending
                    .as_ref()
                    .and_then(|request| request.query_source.clone());
                let error = event.payload.get("error").cloned().unwrap_or(Json::Null);
                let retryable = event
                    .payload
                    .get("retryable")
                    .and_then(Json::as_bool)
                    .or_else(|| error.get("retryable").and_then(Json::as_bool));
                let message = payload_non_empty_str(&error, "message");
                let reason = payload_non_empty_str(&error, "code")
                    .or_else(|| payload_non_empty_str(&error, "type"));
                let duration_ms = pending.as_ref().and_then(|request| {
                    (recorded_at >= request.started_at_ms)
                        .then_some((recorded_at - request.started_at_ms) as u64)
                });
                if let Some(request) = pending.as_ref() {
                    let started_at = request.started_at_ms;
                    usage_write = Some(UsageWrite::Model(Box::new(ModelUsageRecord {
                        id: format!("mu_{}_{}", session_id, request_id),
                        logical_request_id: request_id.clone(),
                        attempt_index: failed_attempts.saturating_sub(1),
                        session_id: session_id.clone(),
                        turn_id: turn_id.clone(),
                        trace_id: Some(trace_id.clone()).filter(|value| !value.trim().is_empty()),
                        query_source: query_source
                            .clone()
                            .unwrap_or_else(|| "unknown".to_string()),
                        provider_id: provider_id.clone().unwrap_or_else(|| "unknown".to_string()),
                        model_id: model_id.clone().unwrap_or_else(|| "unknown".to_string()),
                        status: UsageStatus::Error,
                        started_at,
                        first_token_at: None,
                        completed_at: Some(recorded_at),
                        duration_ms: (recorded_at >= started_at)
                            .then_some(recorded_at - started_at),
                        time_to_first_token_ms: None,
                        finish_reason: None,
                        tool_call_count: 0,
                        input_tokens: 0,
                        output_tokens: 0,
                        reasoning_tokens: 0,
                        cache_creation_input_tokens: 0,
                        cache_read_input_tokens: 0,
                        provider_total_tokens: None,
                        computed_total_tokens: 0,
                        retry_count: failed_attempts,
                        retryable: retryable.unwrap_or(false),
                        context_exceeded: payload_indicates_context_exceeded(&error),
                        error_type: payload_non_empty_str(&error, "type"),
                        error_code: payload_non_empty_str(&error, "code"),
                        error_message: message.clone(),
                        raw_usage_json: None,
                    })));
                }
                push_network_entry(
                    tracker,
                    build_network_entry(
                        &event_key,
                        &trace_id,
                        recorded_at,
                        "model_request_failed",
                        Some(&request_id),
                        provider_id.as_deref(),
                        model_id.as_deref(),
                        query_source.as_deref(),
                        duration_ms,
                        retryable,
                        reason.as_deref(),
                        message.as_deref(),
                    ),
                );
                None
            }
            _ => None,
        };
        (revision, usage_write)
    }

    /// Allocates the next session-scoped, strictly increasing event sequence
    /// number. Existing persisted events in both the native session event table
    /// and this service's agent event table are taken into account.
    pub(crate) fn allocate_session_event_seq(&self, session_id: &str) -> i64 {
        let mut state = self.lock_inner();
        let db_max = self.session_db_max_seq(session_id);
        let next = state
            .session_event_seq
            .get(session_id)
            .copied()
            .unwrap_or(0)
            .max(db_max)
            + 1;
        state.session_event_seq.insert(session_id.to_string(), next);
        next
    }

    fn session_db_max_seq(&self, session_id: &str) -> i64 {
        use rusqlite::{Connection, OpenFlags};
        let path = self.paths.session_db_path();
        if !path.exists() {
            return 0;
        }
        let Ok(conn) = Connection::open_with_flags(
            &path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        ) else {
            return 0;
        };
        let _ = conn.busy_timeout(Duration::from_secs(5));
        let mut max = 0i64;
        for table in ["witcode_session_events", "witcode_agent_session_events"] {
            let sql = format!("select coalesce(max(seq), 0) from {table} where session_id = ?1");
            if let Ok(value) = conn.query_row(&sql, [session_id], |row| row.get::<_, i64>(0)) {
                max = max.max(value.max(0));
            }
        }
        max
    }

    /// Snapshot of native session event ids for reconciliation around
    /// `witcode-session` operations that append native events.
    pub(crate) fn native_event_ids(
        &self,
        session_id: &str,
    ) -> Option<std::collections::HashSet<String>> {
        use rusqlite::{Connection, OpenFlags};
        let path = self.paths.session_db_path();
        if !path.exists() {
            return Some(std::collections::HashSet::new());
        }
        let conn = Connection::open_with_flags(
            &path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .ok()?;
        let _ = conn.busy_timeout(Duration::from_secs(5));
        let mut ids = std::collections::HashSet::new();
        let Ok(mut statement) =
            conn.prepare("select event_id from witcode_session_events where session_id = ?1")
        else {
            return Some(ids);
        };
        let rows = statement.query_map([session_id], |row| row.get::<_, String>(0));
        if let Ok(rows) = rows {
            for id in rows.flatten() {
                ids.insert(id);
            }
        }
        Some(ids)
    }

    /// `witcode-session` keeps an in-memory per-session event counter that does
    /// not observe the agent event table written by this service. After any
    /// `witcode-session` call that may append a native event, move those brand
    /// new native rows above the highest persisted sequence so the merged
    /// stream stays strictly monotonic and collision-free.
    pub(crate) fn reconcile_new_native_events(
        &self,
        session_id: &str,
        before: Option<std::collections::HashSet<String>>,
    ) {
        use rusqlite::Connection;
        let Some(before) = before else {
            return;
        };
        let path = self.paths.session_db_path();
        if !path.exists() {
            return;
        }
        let Ok(conn) = Connection::open(&path) else {
            return;
        };
        let _ = conn.busy_timeout(Duration::from_secs(5));
        let Ok(mut statement) = conn.prepare(
            "select seq, event_id from witcode_session_events \
             where session_id = ?1 order by seq asc",
        ) else {
            return;
        };
        let Ok(rows) = statement.query_map([session_id], |row| {
            Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
        }) else {
            return;
        };
        let rows: Vec<(i64, String)> = rows.flatten().collect();
        drop(statement);
        let agent_max: i64 = conn
            .query_row(
                "select coalesce(max(seq), 0) from witcode_agent_session_events where session_id = ?1",
                [session_id],
                |row| row.get::<_, i64>(0),
            )
            .unwrap_or(0);
        let mut high = agent_max.max(0);
        for (seq, event_id) in &rows {
            if before.contains(event_id) {
                high = high.max(*seq);
            }
        }
        let mut moved_any = false;
        for (seq, event_id) in &rows {
            if before.contains(event_id) {
                continue;
            }
            if *seq > high {
                high = *seq;
                continue;
            }
            let new_seq = high + 1;
            if conn
                .execute(
                    "update witcode_session_events set seq = ?1 \
                     where session_id = ?2 and seq = ?3 and event_id = ?4",
                    rusqlite::params![new_seq, session_id, *seq, event_id],
                )
                .is_ok()
            {
                high = new_seq;
                moved_any = true;
            }
        }
        if moved_any || high > 0 {
            let mut state = self.lock_inner();
            let entry = state
                .session_event_seq
                .entry(session_id.to_string())
                .or_insert(0);
            if high > *entry {
                *entry = high;
            }
        }
    }

    /// Reads session events merged from `witcode-session` (session lifecycle and
    /// state mutations) and this service's persisted agent turn events.
    pub(crate) async fn read_all_session_events(&self, params: &Json) -> Result<Json, Error> {
        let session_id = params
            .get("sessionId")
            .and_then(Json::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string)
            .ok_or_else(|| crate::wire::invalid_params("sessionId must be a non-empty string"))?;
        let after_seq = params.get("afterSeq").and_then(Json::as_i64);
        if let Some(after) = after_seq {
            if after < 0 {
                return Err(crate::wire::invalid_params(
                    "afterSeq must be a non-negative integer",
                ));
            }
        }
        let limit = params
            .get("limit")
            .and_then(Json::as_u64)
            .map(|value| value as usize);
        let mut base_params = params.clone();
        if let Some(object) = base_params.as_object_mut() {
            object.remove("limit");
        }
        let mut events: Vec<Json> = match self
            .host
            .session_service
            .read_session_events(&base_params)
            .await
        {
            Ok(Json::Array(items)) => items,
            Ok(_) => Vec::new(),
            Err(error) => {
                match read_events_from_table(
                    &self.paths.session_db_path(),
                    "witcode_session_events",
                    &session_id,
                    after_seq,
                ) {
                    Some(items) => items,
                    None => return Err(error),
                }
            }
        };
        let agent_events = read_events_from_table(
            &self.paths.session_db_path(),
            "witcode_agent_session_events",
            &session_id,
            after_seq,
        )
        .unwrap_or_default();
        events.extend(agent_events);
        events.retain(|event| {
            after_seq
                .map(|after| event.get("seq").and_then(Json::as_i64).unwrap_or(0) > after)
                .unwrap_or(true)
        });
        events.sort_by_key(|event| event.get("seq").and_then(Json::as_i64).unwrap_or(0));
        if let Some(limit) = limit {
            if events.len() > limit {
                events.truncate(limit);
            }
        }
        Ok(Json::Array(events))
    }

    /// Cold-start recovery for the V4 conversation projection.
    ///
    /// `ensure_v4_session` resumes a persisted session by creating an empty V4
    /// session; without replaying the persisted agent events the UI would only
    /// see turns produced after this process started. When the runtime snapshot
    /// for `session_id` is still pristine (`seq == 0`, no rows), this reads
    /// `witcode_agent_session_events`, inverse-maps the persisted protocol events
    /// back to native agent event types and rebuilds the projection in place.
    ///
    /// Returns `Ok(None)` when the projection is already populated or no
    /// persisted agent events exist (a brand-new/deferred session). Any read,
    /// decode or replay failure is an error: the caller must never continue
    /// with a silently empty projection.
    pub(crate) async fn restore_v4_projection_if_empty(
        &self,
        session_id: &str,
    ) -> Result<Option<V4ProjectionRestoreReport>, Error> {
        let Some(snapshot) = self.v4_runtime().snapshot(session_id).await else {
            return Err(plain(format!(
                "session `{session_id}` is not present in the V4 runtime"
            )));
        };
        if snapshot.seq != 0 || !snapshot.rows.window.is_empty() || snapshot.rows.total_count > 0.0
        {
            return Ok(None);
        }
        let persisted = read_persisted_agent_events(&self.paths.session_db_path(), session_id)
            .map_err(|message| {
                plain(format!(
                    "failed to read persisted agent events for session `{session_id}`: {message}"
                ))
            })?;
        if persisted.is_empty() {
            return Ok(None);
        }
        let mut events = Vec::with_capacity(persisted.len());
        let mut skipped_events = 0usize;
        for envelope in &persisted {
            match decode_persisted_projection_event(envelope, session_id, &snapshot.config) {
                Ok(Some(event)) => events.push(event),
                Ok(None) => skipped_events += 1,
                Err(message) => {
                    return Err(plain(format!(
                        "failed to replay persisted events for session `{session_id}`: {message}"
                    )))
                }
            }
        }
        if events.is_empty() {
            return Err(plain(format!(
                "persisted events for session `{session_id}` contain no replayable projection events"
            )));
        }
        let last_event_seq = events
            .last()
            .map(|event| event.sequence_number)
            .unwrap_or(0);
        let seq_floor = self.session_db_max_seq(session_id).max(last_event_seq);
        let outcome = match self
            .v4_runtime()
            .restore_conversation(session_id, &events, seq_floor)
            .await
        {
            Ok(outcome) => outcome,
            Err(error) => {
                // Two cold-start queries (e.g. subscribe + rows range) may race
                // here. The runtime refuses to apply history twice, so if the
                // projection is populated now the other caller already won.
                let populated = self
                    .v4_runtime()
                    .snapshot(session_id)
                    .await
                    .is_some_and(|snapshot| snapshot.seq != 0 || !snapshot.rows.window.is_empty());
                if populated {
                    return Ok(None);
                }
                return Err(plain(format!(
                    "failed to restore conversation projection for session `{session_id}`: {error}"
                )));
            }
        };
        // A persisted history that ends inside a turn (process killed while a
        // turn/tool was running) replays into a Running projection with an open
        // turn header and no terminal event. Settle it as interrupted so a
        // cold-started UI never reopens a session stuck in "working", and
        // persist the synthetic terminal so later restores replay a complete
        // history instead of settling again.
        let settled = self
            .settle_stuck_v4_turn(session_id, StuckTurnSettlement::Interrupted)
            .await;
        if settled {
            tracing::info!(
                session_id,
                "settled interrupted V4 turn projection while restoring persisted history"
            );
        }
        // Subagents that were running when the previous process died otherwise
        // replay as permanent `Running` rows. Explicitly settle each one as
        // interrupted (persisted synthetic `subagent_stopped`) so a
        // cold-started UI never shows a Running ghost or fabricates success.
        let settled_subagents = self.settle_interrupted_v4_subagents(session_id).await;
        if settled_subagents > 0 {
            tracing::info!(
                session_id,
                settled = settled_subagents,
                "settled interrupted V4 subagent projections while restoring persisted history"
            );
        }
        let final_snapshot = self.v4_runtime().snapshot(session_id).await;
        Ok(Some(V4ProjectionRestoreReport {
            applied_events: outcome.applied_events,
            skipped_events,
            seq: final_snapshot
                .as_ref()
                .map(|snapshot| snapshot.seq)
                .unwrap_or(outcome.seq),
            revision: final_snapshot
                .as_ref()
                .map(|snapshot| snapshot.revision)
                .unwrap_or(outcome.revision),
            rows: final_snapshot
                .as_ref()
                .map(|snapshot| snapshot.rows.window.len())
                .unwrap_or(outcome.rows),
        }))
    }

    /// Settles a V4 conversation projection that is still Running (or exposes a
    /// stoppable control / active work) even though no live turn is going to
    /// emit its terminal event.
    ///
    /// This is idempotent: once the control reaches a terminal phase
    /// (`can_stop == false`, `active_works` empty, phase not Running/Prewarming)
    /// it does nothing and returns `false`. It is used for three cases:
    /// - `stop` on an orphan Running projection with no active turn,
    /// - the fallback after cancelling an active turn that never settles,
    /// - cold-start replay whose persisted history ends inside a turn.
    ///
    /// The synthetic terminal is persisted into `witcode_agent_session_events`
    /// with the next monotonic session sequence (so the protocol event log and
    /// future cold restores stay ordered and complete) and ingested through
    /// `ingest_event_auto`, which fans the resulting deltas out to every V4
    /// conversation/sessions-index subscription; tracked UI subscriptions are
    /// drained immediately by `pump_subscriptions`.
    pub(crate) async fn settle_stuck_v4_turn(
        &self,
        session_id: &str,
        settlement: StuckTurnSettlement,
    ) -> bool {
        let Some(snapshot) = self.v4_runtime().snapshot(session_id).await else {
            return false;
        };
        let control = &snapshot.control;
        let active = matches!(
            control.phase,
            SessionPhase::Running | SessionPhase::Prewarming
        ) || control.can_stop
            || control.stop_state == StopState::Stoppable
            || !control.active_works.is_empty();
        if !active {
            return false;
        }
        let mut targets: Vec<Option<String>> = snapshot
            .rows
            .window
            .iter()
            .filter_map(|row| match row {
                ConversationRow::TurnHeader(header) if header.state == TurnHeaderState::Running => {
                    Some(Some(header.base.turn_id.clone()))
                }
                _ => None,
            })
            .collect();
        if targets.is_empty() {
            // Control still running but no turn header to address: let the
            // projection fall back to its tracked current turn id.
            targets.push(None);
        }
        let timestamp = now_ms();
        let mut injected = false;
        for turn_id in targets {
            if self
                .inject_synthetic_turn_terminal(session_id, turn_id, &settlement, timestamp)
                .await
            {
                injected = true;
            }
        }
        if injected {
            // Flush tracked conversation / sessions-index routes right away so
            // subscribers observe the settlement without waiting for the next
            // pump tick (cold restore has no routes yet; this is a no-op then).
            self.pump_subscriptions();
        }
        injected
    }

    /// Settles subagent rows left `Running` in a cold-restored V4 projection
    /// (the previous process stopped while a child subagent was running).
    ///
    /// For every still-running subagent this persists one synthetic
    /// `subagent_stopped` event (status `interrupted`, bounded summary, the
    /// same native payload shape the host emits) with the next session event
    /// sequence and ingests it into the projection. This makes cold-started
    /// UIs and `listSessionSubagents` show an explicit terminal outcome
    /// instead of a permanent Running ghost; it never marks a task completed
    /// or resumes it. Idempotent: once settled, no running rows remain and a
    /// later restore replays the persisted stop event unchanged.
    pub(crate) async fn settle_interrupted_v4_subagents(&self, session_id: &str) -> usize {
        struct InterruptedSubagent {
            agent_id: String,
            child_session_id: String,
            parent_tool_call_id: Option<String>,
            subagent_type: String,
            description: String,
            turn_id: Option<String>,
            background: bool,
            task_id: Option<String>,
            execution_id: Option<String>,
        }

        let Some(snapshot) = self.v4_runtime().snapshot(session_id).await else {
            return 0;
        };
        let Some(projection) = snapshot.subagents.as_ref() else {
            return 0;
        };
        let mut targets: Vec<InterruptedSubagent> = Vec::new();
        // Merge row-derived and projection-derived views of one subagent and
        // fill any missing fields so each subagent is settled exactly once.
        let push_target = |targets: &mut Vec<InterruptedSubagent>, target: InterruptedSubagent| {
            if let Some(existing) = targets.iter_mut().find(|existing| {
                (!existing.child_session_id.trim().is_empty()
                    && existing.child_session_id == target.child_session_id)
                    || (!existing.agent_id.trim().is_empty()
                        && existing.agent_id == target.agent_id)
            }) {
                if existing.agent_id.trim().is_empty() {
                    existing.agent_id = target.agent_id;
                }
                if existing.child_session_id.trim().is_empty() {
                    existing.child_session_id = target.child_session_id;
                }
                if existing.parent_tool_call_id.is_none() {
                    existing.parent_tool_call_id = target.parent_tool_call_id;
                }
                if existing.subagent_type.trim().is_empty() {
                    existing.subagent_type = target.subagent_type;
                }
                if existing.description.trim().is_empty() {
                    existing.description = target.description;
                }
                if existing.turn_id.is_none() {
                    existing.turn_id = target.turn_id;
                }
                if existing.task_id.is_none() {
                    existing.task_id = target.task_id;
                }
                if existing.execution_id.is_none() {
                    existing.execution_id = target.execution_id;
                }
                existing.background |= target.background;
                return;
            }
            targets.push(target);
        };
        for row in &snapshot.rows.window {
            if let ConversationRow::Subagent(subagent) = row {
                if subagent.status != SubagentStatus::Running {
                    continue;
                }
                let running = projection.running.iter().find(|entry| {
                    (!entry.child_session_id.is_empty()
                        && Some(entry.child_session_id.as_str())
                            == subagent.child_session_id.as_deref())
                        || (entry.agent_id.as_deref().is_some_and(|id| !id.is_empty())
                            && entry.agent_id.as_deref() == subagent.base.entity_id.as_deref())
                });
                let (task_id, execution_id) = running
                    .and_then(|entry| entry.stop_control.as_ref())
                    .map(|control| {
                        (
                            Some(control.task_id.clone()),
                            Some(control.execution_id.clone()),
                        )
                    })
                    .unwrap_or((None, None));
                push_target(
                    &mut targets,
                    InterruptedSubagent {
                        agent_id: subagent.base.entity_id.clone().unwrap_or_default(),
                        child_session_id: subagent.child_session_id.clone().unwrap_or_default(),
                        parent_tool_call_id: subagent
                            .parent_tool_call_id
                            .clone()
                            .or_else(|| running.and_then(|entry| entry.tool_call_id.clone())),
                        subagent_type: if subagent.subagent_type.trim().is_empty() {
                            running
                                .map(|entry| entry.subagent_type.clone())
                                .unwrap_or_default()
                        } else {
                            subagent.subagent_type.clone()
                        },
                        description: if subagent.summary_text.trim().is_empty() {
                            running.map(|entry| entry.title.clone()).unwrap_or_default()
                        } else {
                            subagent.summary_text.clone()
                        },
                        turn_id: Some(subagent.base.turn_id.clone())
                            .filter(|value| !value.trim().is_empty()),
                        background: subagent.backgrounded == Some(true),
                        task_id,
                        execution_id,
                    },
                );
            }
        }
        // A running projection entry may have no row in the current window
        // (window pagination); settle it from the projection summary.
        for entry in &projection.running {
            let (task_id, execution_id) = entry
                .stop_control
                .as_ref()
                .map(|control| {
                    (
                        Some(control.task_id.clone()),
                        Some(control.execution_id.clone()),
                    )
                })
                .unwrap_or((None, None));
            push_target(
                &mut targets,
                InterruptedSubagent {
                    agent_id: entry.agent_id.clone().unwrap_or_default(),
                    child_session_id: entry.child_session_id.clone(),
                    parent_tool_call_id: entry.tool_call_id.clone(),
                    subagent_type: entry.subagent_type.clone(),
                    description: entry.title.clone(),
                    turn_id: None,
                    background: false,
                    task_id,
                    execution_id,
                },
            );
        }
        if targets.is_empty() {
            return 0;
        }

        // Match against the durable registry (already settled as interrupted
        // during host startup) to recover full safe metadata when available.
        let registry_tasks = self.host.agent.list_subagents(Some(session_id));
        let mut settled = 0usize;
        for target in targets {
            let task = registry_tasks.iter().find(|task| {
                task.status == SubagentTaskStatus::Interrupted
                    && ((!target.agent_id.is_empty() && task.agent_id == target.agent_id)
                        || (!target.child_session_id.is_empty()
                            && task.child_session_id == target.child_session_id)
                        || target
                            .execution_id
                            .as_deref()
                            .is_some_and(|id| !id.is_empty() && task.execution_id == id))
            });
            let agent_id = if target.agent_id.trim().is_empty() {
                task.map(|task| task.agent_id.clone()).unwrap_or_default()
            } else {
                target.agent_id.clone()
            };
            let child_session_id = if target.child_session_id.trim().is_empty() {
                task.map(|task| task.child_session_id.clone())
                    .unwrap_or_default()
            } else {
                target.child_session_id.clone()
            };
            if agent_id.trim().is_empty() && child_session_id.trim().is_empty() {
                continue;
            }
            let task_id = target
                .task_id
                .clone()
                .filter(|value| !value.trim().is_empty())
                .or_else(|| task.map(|task| task.task_id.clone()));
            let execution_id = target
                .execution_id
                .clone()
                .filter(|value| !value.trim().is_empty())
                .or_else(|| task.map(|task| task.execution_id.clone()));
            let parent_tool_call_id = target
                .parent_tool_call_id
                .clone()
                .filter(|value| !value.trim().is_empty())
                .or_else(|| task.and_then(|task| task.parent_tool_call_id.clone()));
            let agent_type = if target.subagent_type.trim().is_empty() {
                task.map(|task| task.agent_type.clone())
                    .filter(|value| !value.trim().is_empty())
                    .unwrap_or_else(|| "subagent".to_string())
            } else {
                target.subagent_type.clone()
            };
            let description = if target.description.trim().is_empty() {
                task.map(|task| task.description.clone())
                    .unwrap_or_default()
            } else {
                target.description.clone()
            };
            let background = target.background || task.is_some_and(|task| task.background);
            let depth = task.map(|task| task.depth);
            let parent_session_id = task
                .map(|task| task.parent_session_id.clone())
                .filter(|value| !value.trim().is_empty())
                .unwrap_or_else(|| session_id.to_string());
            let root_session_id = task
                .map(|task| task.root_session_id.clone())
                .filter(|value| !value.trim().is_empty())
                .unwrap_or_else(|| parent_session_id.clone());

            let mut payload = Map::new();
            payload.insert("agentId".to_string(), json!(agent_id));
            if let Some(task_id) = task_id.filter(|value| !value.trim().is_empty()) {
                payload.insert("taskId".to_string(), json!(task_id));
            }
            if let Some(execution_id) = execution_id.filter(|value| !value.trim().is_empty()) {
                payload.insert("executionId".to_string(), json!(execution_id));
            }
            if !child_session_id.trim().is_empty() {
                payload.insert("childSessionId".to_string(), json!(child_session_id));
            }
            payload.insert("parentSessionId".to_string(), json!(parent_session_id));
            if let Some(tool_call_id) = parent_tool_call_id.filter(|value| !value.trim().is_empty())
            {
                payload.insert("parentToolCallId".to_string(), json!(tool_call_id));
            }
            payload.insert("agentType".to_string(), json!(agent_type));
            payload.insert("description".to_string(), json!(description));
            payload.insert("status".to_string(), json!("interrupted"));
            payload.insert("summary".to_string(), json!(SUBAGENT_INTERRUPTED_SUMMARY));
            payload.insert("background".to_string(), json!(background));
            if let Some(depth) = depth {
                payload.insert("depth".to_string(), json!(depth));
            }
            payload.insert("rootSessionId".to_string(), json!(root_session_id));
            let payload = Json::Object(payload);

            let event_id = format!("evt_{}", Uuid::new_v4());
            let seq = self.allocate_session_event_seq(session_id);
            let timestamp = now_ms();
            let mut envelope = Map::new();
            envelope.insert("eventId".to_string(), Json::String(event_id.clone()));
            envelope.insert(
                "sessionId".to_string(),
                Json::String(session_id.to_string()),
            );
            if let Some(turn_id) = target
                .turn_id
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())
            {
                envelope.insert("turnId".to_string(), Json::String(turn_id.to_string()));
            }
            envelope.insert("seq".to_string(), json!(seq));
            envelope.insert("timestamp".to_string(), json!(timestamp));
            envelope.insert(
                "type".to_string(),
                Json::String("subagent_stopped".to_string()),
            );
            envelope.insert("payload".to_string(), payload.clone());
            // Persist before projecting so a crash right after this point
            // still replays the interrupted stop event on the next cold start.
            persist_agent_session_event(&self.paths, session_id, &Json::Object(envelope));
            let event = V4SessionEvent {
                id: event_id,
                session_id: session_id.to_string(),
                turn_id: target
                    .turn_id
                    .clone()
                    .filter(|value| !value.trim().is_empty()),
                event_type: "subagent_stopped".to_string(),
                timestamp,
                trace_id: String::new(),
                sequence_number: 0,
                payload,
            };
            match self.v4_runtime().ingest_event_auto(event).await {
                Ok(_) => settled += 1,
                Err(error) => {
                    tracing::warn!(
                        session_id,
                        error = %error,
                        "failed to project synthetic interrupted subagent event"
                    );
                }
            }
        }
        if settled > 0 {
            self.pump_subscriptions();
        }
        settled
    }

    async fn inject_synthetic_turn_terminal(
        &self,
        session_id: &str,
        turn_id: Option<String>,
        settlement: &StuckTurnSettlement,
        timestamp: i64,
    ) -> bool {
        let (event_type, ui_type, native_payload, ui_payload) = match settlement {
            StuckTurnSettlement::Interrupted => (
                "turn_complete",
                "turn.completed",
                json!({
                    "resultType": "cancelled",
                    "response": "",
                    "duration": 0,
                }),
                json!({
                    "response": "",
                    "tokenCount": 0,
                    "toolCallCount": 0,
                    "duration": 0,
                    "resultType": "cancelled",
                }),
            ),
            StuckTurnSettlement::Completed { result_type } => (
                "turn_complete",
                "turn.completed",
                json!({
                    "resultType": result_type,
                    "response": "",
                    "duration": 0,
                }),
                json!({
                    "response": "",
                    "tokenCount": 0,
                    "toolCallCount": 0,
                    "duration": 0,
                    "resultType": result_type,
                }),
            ),
            StuckTurnSettlement::Failed { message } => (
                "turn_error",
                "turn.failed",
                json!({
                    "error": {"type": "turn_error", "message": message},
                    "turnPhase": "turn",
                }),
                json!({
                    "error": {"type": "turn_error", "message": message},
                    "turnPhase": "turn",
                }),
            ),
        };
        let event_id = format!("evt_{}", Uuid::new_v4());
        // Persist before projecting so a crash right after this point still
        // restores a complete history on the next cold start.
        let seq = self.allocate_session_event_seq(session_id);
        let mut envelope = Map::new();
        envelope.insert("eventId".to_string(), Json::String(event_id.clone()));
        envelope.insert(
            "sessionId".to_string(),
            Json::String(session_id.to_string()),
        );
        if let Some(turn_id) = &turn_id {
            envelope.insert("turnId".to_string(), Json::String(turn_id.clone()));
        }
        envelope.insert("seq".to_string(), json!(seq));
        envelope.insert("timestamp".to_string(), json!(timestamp));
        envelope.insert("type".to_string(), Json::String(ui_type.to_string()));
        envelope.insert("payload".to_string(), ui_payload);
        let envelope = Json::Object(envelope);
        persist_agent_session_event(&self.paths, session_id, &envelope);
        if let Some(turn_id) = turn_id
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            let status = match settlement {
                StuckTurnSettlement::Interrupted => UsageStatus::Cancelled,
                StuckTurnSettlement::Completed { result_type } => turn_usage_status(result_type),
                StuckTurnSettlement::Failed { .. } => UsageStatus::Error,
            };
            self.record_synthetic_turn_settlement(session_id, turn_id, timestamp, status);
        }
        let event = V4SessionEvent {
            id: event_id,
            session_id: session_id.to_string(),
            turn_id,
            event_type: event_type.to_string(),
            timestamp,
            trace_id: String::new(),
            // The runtime allocates the next contiguous sequence atomically
            // under its session lock; persisted protocol events keep their own
            // monotonic session sequence above.
            sequence_number: 0,
            payload: native_payload,
        };
        match self.v4_runtime().ingest_event_auto(event).await {
            Ok(_) => {
                // Mirror the persisted protocol event on the legacy
                // session-event bus, matching live agent event delivery.
                self.emit_session_event(json!({
                    "type": "session.event",
                    "event": envelope,
                }));
                true
            }
            Err(error) => {
                tracing::warn!(
                    session_id,
                    error = %error,
                    "failed to project synthetic turn terminal event"
                );
                false
            }
        }
    }

    /// Public helper for tests/integration: injects a provider runtime headers
    /// request for a session, emits it, and returns the request id.
    pub fn inject_provider_runtime_headers_request(
        &self,
        workspace_key: &str,
        session_id: &str,
        provider_id: &str,
        model_selection: Option<Json>,
    ) -> String {
        let request_id = format!("prh_{}", Uuid::new_v4());
        let payload = json!({
            "requestId": request_id,
            "sessionId": session_id,
            "workspaceKey": workspace_key,
            "providerId": provider_id,
            "modelSelection": model_selection.unwrap_or(Json::Null),
            "requestedAt": now_ms(),
        });
        {
            let mut state = self.lock_inner();
            state.pending_session_headers.insert(
                request_id.clone(),
                crate::state::PendingSessionHeaders {
                    request_id: request_id.clone(),
                    session_id: session_id.to_string(),
                    workspace_key: workspace_key.to_string(),
                    payload: payload.clone(),
                },
            );
        }
        self.events
            .emit("onDynamicProviderRuntimeHeadersRequest", &payload);
        request_id
    }

    /// Public helper for tests/integration: injects a workspace provider
    /// runtime headers request, emits it, and returns the request id.
    pub fn inject_workspace_provider_runtime_headers_request(
        &self,
        workspace_key: &str,
        provider_id: &str,
    ) -> String {
        let request_id = format!("wprh_{}", Uuid::new_v4());
        let payload = json!({
            "requestId": request_id,
            "workspaceKey": workspace_key,
            "providerId": provider_id,
            "requestedAt": now_ms(),
        });
        {
            let mut state = self.lock_inner();
            state.pending_workspace_headers.insert(
                request_id.clone(),
                crate::state::PendingWorkspaceHeaders {
                    request_id: request_id.clone(),
                    workspace_key: workspace_key.to_string(),
                    payload: payload.clone(),
                },
            );
        }
        self.events
            .emit("onDynamicWorkspaceProviderRuntimeHeadersRequest", &payload);
        request_id
    }

    /// Public helper for tests/integration: injects a session runtime
    /// preferences request and returns the request id.
    pub fn inject_session_runtime_preferences_request(&self, session_id: &str) -> String {
        let request_id = format!("srp_{}", Uuid::new_v4());
        let payload = json!({
            "requestId": request_id,
            "sessionId": session_id,
            "requestedAt": now_ms(),
        });
        {
            let mut state = self.lock_inner();
            state
                .pending_preferences
                .insert(request_id.clone(), payload.clone());
        }
        self.events
            .emit("onDynamicSessionRuntimePreferencesRequest", &payload);
        request_id
    }

    /// Public helper: cancels a pending workspace provider runtime headers
    /// request (emits `onDynamicWorkspaceProviderRuntimeHeadersCancelled`).
    pub fn cancel_workspace_provider_runtime_headers_request(
        &self,
        workspace_key: &str,
        request_id: &str,
    ) -> bool {
        let removed = {
            let mut state = self.lock_inner();
            state.pending_workspace_headers.remove(request_id).is_some()
        };
        if removed {
            self.events.emit(
                "onDynamicWorkspaceProviderRuntimeHeadersCancelled",
                &json!({"workspaceKey": workspace_key, "requestId": request_id}),
            );
        }
        removed
    }

    /// Registers a listener for tests/diagnostics without channel plumbing.
    pub fn subscribe_event(
        &self,
        event: &str,
        filter: Option<EventFilter>,
        listener: witcode_rpc::EventListener,
    ) -> witcode_rpc::Subscription {
        self.events.listen(event, filter, listener)
    }

    /// Access to the plugin store (used by `listPluginUiSurfaces`).
    pub(crate) fn plugin_store(&self) -> PluginStore {
        PluginStore::new(self.paths.clone())
    }
}

impl Drop for WitCodeAgentService {
    fn drop(&mut self) {
        if let Some(controller) = self.off_peak.get() {
            controller.stop();
        }
        if let Ok(mut guard) = self.update_listener_id.lock() {
            if let Some(id) = guard.take() {
                self.host.agent.unsubscribe_updates(id);
            }
        }
    }
}

const MODEL_STREAMING_KINDS: [&str; 13] = [
    "start",
    "finish",
    "error",
    "text_start",
    "text_delta",
    "text_end",
    "reasoning_start",
    "reasoning_delta",
    "reasoning_end",
    "tool_input_start",
    "tool_input_delta",
    "tool_input_end",
    "tool_call",
];

const STREAM_RECOVERY_EVENTS: [&str; 6] = [
    "stream_recovery_anchor_created",
    "stream_recovery_started",
    "stream_recovery_anchor_selected",
    "stream_recovery_tail_discarded",
    "stream_recovery_retry_started",
    "stream_recovery_blocked",
];

const INPUT_SOURCES: [&str; 14] = [
    "agent_listing_delta",
    "background_task",
    "fork",
    "goal_state_change",
    "goal-continuation",
    "plugin_reference",
    "bot_topic_context",
    "rewind",
    "selection_side_chat",
    "subagent",
    "subagent_message",
    "todo_reminder",
    "workflow_launch",
    "shared_context",
];

fn non_empty_string(value: Option<&Json>) -> Option<String> {
    value
        .and_then(Json::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_string)
}

fn copy_non_empty_string(src: &Map<String, Json>, target: &mut Map<String, Json>, key: &str) {
    if let Some(value) = non_empty_string(src.get(key)) {
        target.insert(key.to_string(), Json::String(value));
    }
}

fn copy_optional_string(src: &Map<String, Json>, target: &mut Map<String, Json>, key: &str) {
    if let Some(value) = src.get(key).and_then(Json::as_str) {
        target.insert(key.to_string(), Json::String(value.to_string()));
    }
}

fn copy_if<F: Fn(&Json) -> bool>(
    src: &Map<String, Json>,
    target: &mut Map<String, Json>,
    key: &str,
    predicate: F,
) {
    if let Some(value) = src.get(key) {
        if !value.is_null() && predicate(value) {
            target.insert(key.to_string(), value.clone());
        }
    }
}

fn is_non_negative_number(value: &Json) -> bool {
    value
        .as_f64()
        .is_some_and(|number| number.is_finite() && number >= 0.0)
}

fn is_non_empty_string_array(value: &Json) -> bool {
    value
        .as_array()
        .map(|items| {
            items
                .iter()
                .all(|item| item.as_str().is_some_and(|text| !text.trim().is_empty()))
        })
        .unwrap_or(false)
}

/// Strips `ErrorPayload` / frontend error objects down to the strict
/// The shared protocol error-detail schema's field set.
fn sanitize_error_detail(value: &Json) -> Option<Json> {
    let object = value.as_object()?;
    let error_type = non_empty_string(object.get("type"))
        .or_else(|| non_empty_string(object.get("errorType")))?;
    let message = non_empty_string(object.get("message"))?;
    let mut map = Map::new();
    map.insert("type".to_string(), Json::String(error_type));
    map.insert("message".to_string(), Json::String(message));
    for key in [
        "stack",
        "code",
        "detail",
        "underlyingErrorMessage",
        "underlyingErrorDetail",
    ] {
        if let Some(value) = object.get(key).and_then(Json::as_str) {
            map.insert(key.to_string(), Json::String(value.to_string()));
        }
    }
    if let Some(retryable) = object.get("retryable").and_then(Json::as_bool) {
        map.insert("retryable".to_string(), Json::Bool(retryable));
    }
    if let Some(data) = object.get("data") {
        if !data.is_null() {
            map.insert("data".to_string(), data.clone());
        }
    }
    if let Some(attribution) = object.get("attribution").and_then(Json::as_object) {
        let mut clean = Map::new();
        for key in [
            "source",
            "reason",
            "errorPhase",
            "exceptionKind",
            "providerId",
            "modelId",
        ] {
            if let Some(value) = attribution.get(key).and_then(Json::as_str) {
                clean.insert(key.to_string(), Json::String(value.to_string()));
            }
        }
        if !clean.is_empty() {
            map.insert("attribution".to_string(), Json::Object(clean));
        }
    }
    Some(Json::Object(map))
}

fn copy_tool_base_fields(src: &Map<String, Json>, target: &mut Map<String, Json>) {
    copy_non_empty_string(src, target, "toolName");
    copy_non_empty_string(src, target, "parentToolCallId");
    if src.get("source").and_then(Json::as_str) == Some("subagent") {
        target.insert("source".to_string(), Json::String("subagent".to_string()));
    }
    copy_non_empty_string(src, target, "agentId");
    copy_non_empty_string(src, target, "agentType");
    copy_if(src, target, "background", Json::is_boolean);
    copy_non_empty_string(src, target, "childSessionId");
    copy_non_empty_string(src, target, "childToolCallId");
    copy_optional_string(src, target, "description");
}

fn build_tool_payload(
    payload: &Map<String, Json>,
    kind: &str,
) -> Option<(String, Map<String, Json>)> {
    let tool_call_id = non_empty_string(payload.get("toolCallId"))?;
    let mut map = Map::new();
    map.insert("kind".to_string(), Json::String(kind.to_string()));
    map.insert("toolCallId".to_string(), Json::String(tool_call_id.clone()));
    copy_tool_base_fields(payload, &mut map);
    Some((tool_call_id, map))
}

fn map_turn_started(payload: &Map<String, Json>) -> Json {
    let mut map = Map::new();
    let input = payload
        .get("input")
        .and_then(Json::as_str)
        .unwrap_or("")
        .to_string();
    let turn_number = payload
        .get("turnNumber")
        .and_then(Json::as_u64)
        .unwrap_or(1);
    map.insert("turnNumber".to_string(), json!(turn_number));
    map.insert("input".to_string(), Json::String(input));
    if let Some(value) = payload.get("epilogueStart").and_then(Json::as_u64) {
        map.insert("epilogueStart".to_string(), json!(value));
    }
    copy_if(
        payload,
        &mut map,
        "executionStartedAt",
        is_non_negative_number,
    );
    copy_if(payload, &mut map, "workflowLaunch", Json::is_object);
    for key in [
        "inputId",
        "queryId",
        "targetId",
        "messageId",
        "foregroundExecutionId",
        "automationId",
        "offPeakTaskId",
    ] {
        copy_non_empty_string(payload, &mut map, key);
    }
    copy_if(payload, &mut map, "offPeakRunType", |value| {
        matches!(value.as_str(), Some("init" | "resume"))
    });
    copy_if(payload, &mut map, "inputOrigin", |value| {
        matches!(value.as_str(), Some("desktop" | "mobile"))
    });
    copy_if(payload, &mut map, "executionKind", |value| {
        matches!(value.as_str(), Some("agent" | "controlOnly"))
    });
    copy_if(payload, &mut map, "backgroundSource", |value| {
        matches!(value.as_str(), Some("bash" | "subagent"))
    });
    copy_if(payload, &mut map, "inputSource", |value| {
        value
            .as_str()
            .is_some_and(|text| INPUT_SOURCES.contains(&text))
    });
    copy_if(payload, &mut map, "inputVisibility", |value| {
        matches!(value.as_str(), Some("user-visible" | "model-only"))
    });
    copy_if(payload, &mut map, "intent", Json::is_object);
    copy_if(payload, &mut map, "originMeta", Json::is_object);
    if let Some(attachments) = payload.get("attachments").and_then(Json::as_array) {
        let clean: Vec<Json> = attachments
            .iter()
            .filter(|item| item.is_object())
            .cloned()
            .collect();
        map.insert("attachments".to_string(), Json::Array(clean));
    }
    Json::Object(map)
}

fn map_model_streaming(payload: &Map<String, Json>) -> Option<Json> {
    let kind = payload.get("kind").and_then(Json::as_str)?;
    if !MODEL_STREAMING_KINDS.contains(&kind) {
        return None;
    }
    let mut map = Map::new();
    map.insert("kind".to_string(), Json::String(kind.to_string()));
    copy_optional_string(payload, &mut map, "delta");
    copy_if(payload, &mut map, "done", Json::is_boolean);
    copy_optional_string(payload, &mut map, "assistantMessageId");
    copy_optional_string(payload, &mut map, "partId");
    copy_optional_string(payload, &mut map, "toolCallId");
    copy_optional_string(payload, &mut map, "toolName");
    copy_if(payload, &mut map, "providerExecuted", Json::is_boolean);
    copy_if(payload, &mut map, "input", |value| !value.is_null());
    Some(Json::Object(map))
}

fn map_turn_complete(payload: &Map<String, Json>) -> Json {
    let mut map = Map::new();
    let response = payload
        .get("response")
        .and_then(Json::as_str)
        .unwrap_or("")
        .to_string();
    map.insert("response".to_string(), Json::String(response));
    map.insert(
        "tokenCount".to_string(),
        json!(payload
            .get("tokenCount")
            .and_then(Json::as_u64)
            .unwrap_or(0)),
    );
    map.insert(
        "toolCallCount".to_string(),
        json!(payload
            .get("toolCallCount")
            .and_then(Json::as_u64)
            .unwrap_or(0)),
    );
    map.insert(
        "duration".to_string(),
        json!(payload.get("duration").and_then(Json::as_u64).unwrap_or(0)),
    );
    let result_type = payload
        .get("resultType")
        .and_then(Json::as_str)
        .filter(|value| {
            matches!(
                *value,
                "success"
                    | "cancelled"
                    | "error_max_turns"
                    | "error_max_budget"
                    | "error_during_execution"
                    | "error_max_tool_calls"
            )
        })
        .unwrap_or("success");
    map.insert(
        "resultType".to_string(),
        Json::String(result_type.to_string()),
    );
    if let Some(usage) = payload.get("usage") {
        if !usage.is_null() {
            map.insert("usage".to_string(), usage.clone());
        }
    }
    if let Some(value) = payload.get("historyRoundCount").and_then(Json::as_u64) {
        map.insert("historyRoundCount".to_string(), json!(value));
    }
    if let Some(value) = non_empty_string(payload.get("inputId")) {
        map.insert("inputId".to_string(), Json::String(value));
    }
    if let Some(value) = payload
        .get("backgroundSubagentResultConsumed")
        .and_then(Json::as_bool)
    {
        map.insert(
            "backgroundSubagentResultConsumed".to_string(),
            Json::Bool(value),
        );
    }
    if let Some(stats) = payload.get("cacheStats").and_then(Json::as_object) {
        let valid = stats
            .get("totalMessages")
            .map(Json::is_u64)
            .unwrap_or(false)
            && stats
                .get("cachedMessages")
                .map(Json::is_u64)
                .unwrap_or(false)
            && stats
                .get("lastCacheHit")
                .map(Json::is_boolean)
                .unwrap_or(false);
        if valid {
            let mut clean = Map::new();
            clean.insert(
                "totalMessages".to_string(),
                stats.get("totalMessages").cloned().unwrap_or(json!(0)),
            );
            clean.insert(
                "cachedMessages".to_string(),
                stats.get("cachedMessages").cloned().unwrap_or(json!(0)),
            );
            clean.insert(
                "lastCacheHit".to_string(),
                stats.get("lastCacheHit").cloned().unwrap_or(json!(false)),
            );
            if let Some(value) = stats.get("cacheReadTokens").and_then(Json::as_u64) {
                clean.insert("cacheReadTokens".to_string(), json!(value));
            }
            map.insert("cacheStats".to_string(), Json::Object(clean));
        }
    }
    Json::Object(map)
}

fn map_turn_error(payload: &Map<String, Json>) -> Json {
    let error = payload
        .get("error")
        .and_then(sanitize_error_detail)
        .unwrap_or_else(|| {
            json!({
                "type": "turn_error",
                "message": "Turn failed",
            })
        });
    let turn_phase = payload
        .get("turnPhase")
        .and_then(Json::as_str)
        .unwrap_or("turn")
        .to_string();
    let mut map = Map::new();
    map.insert("error".to_string(), error);
    map.insert("turnPhase".to_string(), Json::String(turn_phase));
    if let Some(value) = non_empty_string(payload.get("inputId")) {
        map.insert("inputId".to_string(), Json::String(value));
    }
    Json::Object(map)
}

fn map_message_upserted(payload: &Map<String, Json>) -> Json {
    let mut map = Map::new();
    let content = payload
        .get("content")
        .and_then(Json::as_str)
        .unwrap_or("")
        .to_string();
    map.insert("content".to_string(), Json::String(content));
    if let Some(attachments) = payload.get("attachments").and_then(Json::as_array) {
        map.insert("attachments".to_string(), Json::Array(attachments.clone()));
    }
    if let Some(tool_calls) = payload.get("toolCalls").and_then(Json::as_array) {
        map.insert("toolCalls".to_string(), Json::Array(tool_calls.clone()));
    }
    copy_optional_string(payload, &mut map, "type");
    if let Some(value) = payload.get("compactBoundary") {
        if !value.is_null() {
            map.insert("compactBoundary".to_string(), value.clone());
        }
    }
    Json::Object(map)
}

fn map_tool_updated(
    event: &AgentSessionEvent,
    raw_type: &str,
    payload: &Map<String, Json>,
) -> Option<Json> {
    match raw_type {
        "tool_call_scheduled" => {
            non_empty_string(payload.get("toolName"))?;
            let (_, mut map) = build_tool_payload(payload, "scheduled")?;
            copy_non_empty_string(payload, &mut map, "assistantMessageId");
            copy_if(payload, &mut map, "input", |value| !value.is_null());
            copy_if(payload, &mut map, "dependencies", is_non_empty_string_array);
            copy_if(payload, &mut map, "parallelGroupIndex", Json::is_u64);
            copy_if(payload, &mut map, "canRunParallel", Json::is_boolean);
            copy_if(payload, &mut map, "schedule", Json::is_object);
            Some(Json::Object(map))
        }
        "tool_call_started" => {
            let (_, mut map) = build_tool_payload(payload, "started")?;
            let started_at = payload
                .get("startedAt")
                .filter(|value| {
                    value.as_str().is_some_and(|text| !text.trim().is_empty())
                        || is_non_negative_number(value)
                })
                .cloned()
                .unwrap_or_else(|| json!(event.timestamp.timestamp_millis()));
            map.insert("startedAt".to_string(), started_at);
            Some(Json::Object(map))
        }
        "tool_call_progress" => {
            let (_, mut map) = build_tool_payload(payload, "progress")?;
            copy_if(payload, &mut map, "elapsedMs", is_non_negative_number);
            Some(Json::Object(map))
        }
        "tool_call_result" => {
            let (_, mut map) = build_tool_payload(payload, "result")?;
            let result = payload.get("result").filter(|value| value.is_object())?;
            let duration = payload
                .get("duration")
                .filter(|value| is_non_negative_number(value))
                .cloned()
                .unwrap_or_else(|| json!(0));
            map.insert("result".to_string(), result.clone());
            map.insert("duration".to_string(), duration);
            Some(Json::Object(map))
        }
        "tool_call_error" => {
            let (_, mut map) = build_tool_payload(payload, "error")?;
            let error = payload.get("error").and_then(sanitize_error_detail)?;
            map.insert("error".to_string(), error);
            Some(Json::Object(map))
        }
        "tool_batch_complete" => {
            let ids = payload
                .get("toolCallIds")
                .and_then(Json::as_array)?
                .iter()
                .filter_map(|item| non_empty_string(Some(item)))
                .collect::<Vec<_>>();
            let mut map = Map::new();
            map.insert("kind".to_string(), Json::String("batch".to_string()));
            map.insert(
                "toolCallIds".to_string(),
                Json::Array(ids.into_iter().map(Json::String).collect()),
            );
            map.insert(
                "successCount".to_string(),
                json!(payload
                    .get("successCount")
                    .and_then(Json::as_u64)
                    .unwrap_or(0)),
            );
            map.insert(
                "errorCount".to_string(),
                json!(payload
                    .get("errorCount")
                    .and_then(Json::as_u64)
                    .unwrap_or(0)),
            );
            Some(Json::Object(map))
        }
        _ => None,
    }
}

fn map_permission_resolved(raw_type: &str, payload: &Map<String, Json>) -> Option<Json> {
    let tool_call_id = non_empty_string(payload.get("toolCallId"))?;
    let mut map = Map::new();
    map.insert("toolCallId".to_string(), Json::String(tool_call_id));
    copy_non_empty_string(payload, &mut map, "requestId");
    copy_non_empty_string(payload, &mut map, "toolName");
    if raw_type == "permission_denied" {
        map.insert("decision".to_string(), Json::String("deny".to_string()));
        if let Some(reason) = payload.get("reason").and_then(Json::as_str) {
            map.insert("reason".to_string(), Json::String(reason.to_string()));
        }
        copy_if(payload, &mut map, "inputSummary", |value| !value.is_null());
        return Some(Json::Object(map));
    }
    if let Some(decision) = payload
        .get("decision")
        .and_then(Json::as_str)
        .filter(|value| matches!(*value, "allow" | "deny" | "escalate" | "modify"))
    {
        map.insert("decision".to_string(), Json::String(decision.to_string()));
    }
    if let Some(reason) = payload.get("reason").and_then(Json::as_str) {
        map.insert("reason".to_string(), Json::String(reason.to_string()));
    }
    copy_if(payload, &mut map, "modifiedInput", |value| !value.is_null());
    copy_if(payload, &mut map, "inputSummary", |value| !value.is_null());
    Some(Json::Object(map))
}

fn payload_non_empty_str(payload: &Json, key: &str) -> Option<String> {
    payload
        .get(key)
        .and_then(Json::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
}

/// True when a `model_error` payload is the provider rejecting a request for
/// exceeding the model context window. Mirrors the provider error
/// classification (`model_context_exceeded` / `context_length_exceeded` /
/// message phrases) so the status bar can flag context overflow from
/// `model_usage.context_exceeded`.
fn payload_indicates_context_exceeded(error: &Json) -> bool {
    fn is_code(value: &str) -> bool {
        matches!(
            value.to_ascii_lowercase().as_str(),
            "context_length_exceeded"
                | "context_window_exceeded"
                | "model_context_exceeded"
                | "model_context_window_exceeded"
                | "context_exceeded"
        )
    }
    fn is_message(message: &str) -> bool {
        let message = message.to_ascii_lowercase();
        message == "model_context_window_exceeded"
            || (message.contains("context") && message.contains("exceed"))
            || (message.contains("maximum context length") && message.contains("token"))
            || message.contains("prompt is too long")
            || (message.contains("input token count") && message.contains("exceed"))
    }
    let code = payload_non_empty_str(error, "code");
    let error_type = payload_non_empty_str(error, "type");
    let message = payload_non_empty_str(error, "message");
    code.as_deref().is_some_and(is_code)
        || error_type.as_deref().is_some_and(is_code)
        || message.as_deref().is_some_and(is_message)
}

/// Upper bound for token counts accepted from provider usage payloads. Keeps
/// every derived sum representable as a JSON-safe integer and bounded under
/// hostile/malformed usage values.
pub(crate) const MAX_TOKEN_COUNT: u64 = 9_007_199_254_740_991;

/// Adds two token counts with saturation and clamps the result to
/// [`MAX_TOKEN_COUNT`] so every JSON number stays within the JS safe integer
/// range.
pub(crate) fn clamped_token_add(left: u64, right: u64) -> u64 {
    left.saturating_add(right).min(MAX_TOKEN_COUNT)
}

/// Derives the provider-input, total, input-window and context token counts
/// from a `model_complete` usage object, clamping every sum to
/// [`MAX_TOKEN_COUNT`].
fn derive_usage_totals(
    input: Option<u64>,
    output: Option<u64>,
    provider_total: Option<u64>,
    cache_read: Option<u64>,
    cache_write: Option<u64>,
) -> (u64, u64, Option<u64>, Option<u64>) {
    let computed_input = input
        .map(|value| value.min(MAX_TOKEN_COUNT))
        .unwrap_or_else(|| clamped_token_add(cache_read.unwrap_or(0), cache_write.unwrap_or(0)));
    let total = provider_total
        .map(|value| value.min(MAX_TOKEN_COUNT))
        .unwrap_or_else(|| clamped_token_add(computed_input, output.unwrap_or(0)));
    let output_tokens = output.unwrap_or(0).min(MAX_TOKEN_COUNT);
    let input_window = if let Some(value) = input.filter(|value| *value > 0) {
        Some(value.min(MAX_TOKEN_COUNT))
    } else if let Some(value) = provider_total.filter(|value| *value > 0) {
        Some(value.saturating_sub(output_tokens).min(MAX_TOKEN_COUNT))
    } else {
        let cache = clamped_token_add(cache_read.unwrap_or(0), cache_write.unwrap_or(0));
        (cache > 0).then_some(cache)
    };
    let context_tokens = {
        let context = clamped_token_add(input_window.unwrap_or(0), output_tokens);
        if context > 0 {
            Some(context)
        } else {
            provider_total
                .filter(|value| *value > 0)
                .map(|value| value.min(MAX_TOKEN_COUNT))
        }
    };
    (computed_input, total, input_window, context_tokens)
}

/// Accumulates one completed request's usage into the per-session tracker,
/// clamping every cumulative field to [`MAX_TOKEN_COUNT`].
#[allow(clippy::too_many_arguments)]
fn accumulate_tracker_usage(
    tracker: &mut SessionModelTracker,
    input_tokens: u64,
    output_tokens: u64,
    total_tokens: u64,
    reasoning_tokens: u64,
    cache_creation_tokens: u64,
    cache_read_tokens: u64,
    query_source: &str,
) {
    tracker.input_tokens = clamped_token_add(tracker.input_tokens, input_tokens);
    tracker.output_tokens = clamped_token_add(tracker.output_tokens, output_tokens);
    tracker.total_tokens = clamped_token_add(tracker.total_tokens, total_tokens);
    tracker.reasoning_tokens = clamped_token_add(tracker.reasoning_tokens, reasoning_tokens);
    tracker.cache_creation_tokens =
        clamped_token_add(tracker.cache_creation_tokens, cache_creation_tokens);
    tracker.cache_read_tokens = clamped_token_add(tracker.cache_read_tokens, cache_read_tokens);
    let source_entry = tracker
        .input_baseline_by_source
        .entry(query_source.to_string())
        .or_insert(0);
    *source_entry = clamped_token_add(*source_entry, input_tokens);
    if input_tokens > 0 {
        tracker.cache_hit_rate_request_count = tracker
            .cache_hit_rate_request_count
            .saturating_add(1)
            .min(MAX_TOKEN_COUNT);
        tracker.cache_total_input_tokens =
            clamped_token_add(tracker.cache_total_input_tokens, input_tokens);
        tracker.cache_total_cache_read_tokens =
            clamped_token_add(tracker.cache_total_cache_read_tokens, cache_read_tokens);
    }
}

/// Clamps a non-negative floating token count into `0..=MAX_TOKEN_COUNT`.
/// Negative and NaN values map to `0`; positive infinity saturates.
pub(crate) fn clamp_token_count_f64(value: f64) -> u64 {
    if value.is_nan() || value <= 0.0 {
        return 0;
    }
    if value.is_infinite() || value >= MAX_TOKEN_COUNT as f64 {
        return MAX_TOKEN_COUNT;
    }
    (value.round() as u64).min(MAX_TOKEN_COUNT)
}

fn non_negative_u64(value: Option<&Json>) -> Option<u64> {
    value.and_then(|value| {
        if let Some(number) = value.as_u64() {
            return Some(number.min(MAX_TOKEN_COUNT));
        }
        if let Some(number) = value.as_i64() {
            return (number >= 0).then(|| (number as u64).min(MAX_TOKEN_COUNT));
        }
        let number = value.as_f64()?;
        if number.is_nan() || number < 0.0 {
            return None;
        }
        if number.is_infinite() {
            return Some(MAX_TOKEN_COUNT);
        }
        Some(clamp_token_count_f64(number))
    })
}

#[allow(clippy::too_many_arguments)]
fn build_network_entry(
    event_key: &str,
    trace_id: &str,
    recorded_at: i64,
    status_type: &str,
    request_id: Option<&str>,
    provider_id: Option<&str>,
    model_id: Option<&str>,
    query_source: Option<&str>,
    duration_ms: Option<u64>,
    retryable: Option<bool>,
    reason: Option<&str>,
    message: Option<&str>,
) -> Json {
    let mut entry = Map::new();
    entry.insert("eventKey".to_string(), json!(event_key));
    entry.insert("traceId".to_string(), json!(trace_id));
    entry.insert("recordedAt".to_string(), json!(recorded_at.max(0)));
    entry.insert("statusType".to_string(), json!(status_type));
    if let Some(value) = request_id {
        entry.insert("requestId".to_string(), json!(value));
    }
    if let Some(value) = provider_id {
        entry.insert("providerId".to_string(), json!(value));
    }
    if let Some(value) = model_id {
        entry.insert("modelId".to_string(), json!(value));
    }
    if let Some(value) = query_source {
        entry.insert("querySource".to_string(), json!(value));
    }
    if let Some(value) = duration_ms {
        entry.insert("durationMs".to_string(), json!(value));
    }
    if let Some(value) = retryable {
        entry.insert("retryable".to_string(), json!(value));
    }
    if let Some(value) = reason {
        entry.insert("reason".to_string(), json!(value));
    }
    if let Some(value) = message {
        entry.insert("message".to_string(), json!(value));
    }
    entry.insert("requestHeaders".to_string(), json!({}));
    entry.insert("responseHeaders".to_string(), json!({}));
    entry.insert("requestHeaderCount".to_string(), json!(0));
    entry.insert("responseHeaderCount".to_string(), json!(0));
    Json::Object(entry)
}

fn push_network_entry(tracker: &mut SessionModelTracker, entry: Json) {
    tracker.network_entries.push(entry);
    if tracker.network_entries.len() > 100 {
        let excess = tracker.network_entries.len() - 100;
        tracker.network_entries.drain(0..excess);
    }
}

/// True for host-originated subagent lifecycle events that are projected into
/// V4 and persisted for cold replay but are not part of the strict legacy
/// `session.event` protocol.
fn is_subagent_projection_event(event_type: SessionEventType) -> bool {
    matches!(
        event_type,
        SessionEventType::SubagentSpawned
            | SessionEventType::SubagentStopped
            | SessionEventType::SubagentMessage
    )
}

/// Maps one native `witcode-agent` session event into a protocol-valid
/// `session.event` payload (the session-event schema). Events without an
/// exact strict-schema mapping are skipped rather than fabricating shapes.
fn map_agent_event_payload(event: &AgentSessionEvent) -> Option<(&'static str, Json)> {
    let raw_type = event.event_type.as_str();
    if STREAM_RECOVERY_EVENTS.contains(&raw_type) {
        let payload = event.payload.as_object()?;
        return Some(("streamRecovery.updated", Json::Object(payload.clone())));
    }
    let payload = event.payload.as_object();
    match raw_type {
        "turn_started" => {
            let payload = payload?;
            Some(("turn.started", map_turn_started(payload)))
        }
        "model_streaming" => {
            let payload = payload?;
            Some(("model.streaming", map_model_streaming(payload)?))
        }
        "turn_complete" => {
            let payload = payload?;
            Some(("turn.completed", map_turn_complete(payload)))
        }
        "turn_error" => {
            let payload = payload?;
            Some(("turn.failed", map_turn_error(payload)))
        }
        "user_message" | "assistant_message" | "system_message" => {
            let payload = payload?;
            Some(("message.upserted", map_message_upserted(payload)))
        }
        "tool_call_scheduled"
        | "tool_call_started"
        | "tool_call_progress"
        | "tool_call_result"
        | "tool_call_error"
        | "tool_batch_complete" => {
            let payload = payload?;
            Some(("tool.updated", map_tool_updated(event, raw_type, payload)?))
        }
        "permission_resolved" | "permission_denied" => {
            let payload = payload?;
            Some((
                "permission.resolved",
                map_permission_resolved(raw_type, payload)?,
            ))
        }
        "checkpoint_created" | "rewind_triggered" => {
            let ui_type = if raw_type == "checkpoint_created" {
                "checkpoint.created"
            } else {
                "rewind.triggered"
            };
            let value = payload
                .map(|payload| Json::Object(payload.clone()))
                .unwrap_or_else(|| json!({}));
            Some((ui_type, value))
        }
        // `permission_requested` is skipped: its strict schema requires a
        // non-empty `options` array, while the native agent event only carries
        // an options policy and full-access capability flag. Fabricating option
        // IDs would weaken the fail-closed approval contract.
        _ => None,
    }
}

fn build_session_event_envelope(
    event: &AgentSessionEvent,
    ui_type: &str,
    mapped: Json,
    seq: i64,
) -> Json {
    let mut envelope = Map::new();
    let event_id = if event.id.trim().is_empty() {
        format!("evt_{}", Uuid::new_v4())
    } else {
        event.id.clone()
    };
    envelope.insert("eventId".to_string(), Json::String(event_id));
    envelope.insert(
        "sessionId".to_string(),
        Json::String(event.session_id.clone()),
    );
    if let Some(turn_id) = event
        .turn_id
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        envelope.insert("turnId".to_string(), Json::String(turn_id.to_string()));
    }
    envelope.insert("seq".to_string(), json!(seq));
    if !event.trace_id.trim().is_empty() {
        envelope.insert("traceId".to_string(), Json::String(event.trace_id.clone()));
    }
    envelope.insert(
        "timestamp".to_string(),
        json!(event.timestamp.timestamp_millis()),
    );
    envelope.insert("type".to_string(), Json::String(ui_type.to_string()));
    envelope.insert("payload".to_string(), mapped);
    Json::Object(envelope)
}

/// Persists a protocol session event emitted from an agent turn into the
/// session database (separate table so `witcode-session`'s own in-memory event
/// counter cannot overwrite agent history).
fn persist_agent_session_event(paths: &WitcodePaths, session_id: &str, envelope: &Json) {
    use rusqlite::{params, Connection};
    let Some(object) = envelope.as_object() else {
        return;
    };
    let Some(seq) = object.get("seq").and_then(Json::as_i64) else {
        return;
    };
    let Some(event_id) = object.get("eventId").and_then(Json::as_str) else {
        return;
    };
    let Some(event_type) = object.get("type").and_then(Json::as_str) else {
        return;
    };
    let path = paths.session_db_path();
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            let _ = std::fs::create_dir_all(parent);
        }
    }
    let Ok(conn) = Connection::open(&path) else {
        tracing::warn!(
            session_id,
            "failed to open session db for agent event persistence"
        );
        return;
    };
    let _ = conn.busy_timeout(Duration::from_secs(5));
    let init = r#"
        create table if not exists witcode_agent_session_events (
          session_id text not null,
          seq integer not null,
          event_id text not null,
          turn_id text,
          trace_id text,
          timestamp integer not null,
          delivery_kind text,
          type text not null,
          payload text,
          primary key (session_id, seq)
        );
        create index if not exists witcode_agent_session_events_session_seq_idx
          on witcode_agent_session_events(session_id, seq);
    "#;
    if let Err(error) = conn.execute_batch(init) {
        tracing::warn!(%error, session_id, "failed to initialize agent session event table");
        return;
    }
    let turn_id = object.get("turnId").and_then(Json::as_str);
    let trace_id = object.get("traceId").and_then(Json::as_str);
    let timestamp = object.get("timestamp").and_then(Json::as_i64).unwrap_or(0);
    let delivery_kind = object.get("deliveryKind").and_then(Json::as_str);
    let payload = object
        .get("payload")
        .filter(|value| !value.is_null())
        .map(Json::to_string);
    if let Err(error) = conn.execute(
        r#"
        insert or replace into witcode_agent_session_events (
          session_id, seq, event_id, turn_id, trace_id, timestamp,
          delivery_kind, type, payload
        ) values (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
        "#,
        params![
            session_id,
            seq,
            event_id,
            turn_id,
            trace_id,
            timestamp,
            delivery_kind,
            event_type,
            payload,
        ],
    ) {
        tracing::warn!(%error, session_id, seq, "failed to persist agent session event");
    }
}

/// Reads persisted agent (protocol-shaped) events for one session.
///
/// A missing database file or event table means "no persisted agent history"
/// (fresh/deferred session) and returns an empty list. Any other database
/// failure is reported so callers can fail closed instead of showing an empty
/// timeline.
fn read_persisted_agent_events(
    path: &std::path::Path,
    session_id: &str,
) -> Result<Vec<Json>, String> {
    use rusqlite::{Connection, OpenFlags};
    if !path.exists() {
        return Ok(Vec::new());
    }
    let conn = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|error| format!("open session db: {error}"))?;
    let _ = conn.busy_timeout(Duration::from_secs(5));
    let table_count: i64 = conn
        .query_row(
            "select count(*) from sqlite_master \
             where type = 'table' and name = 'witcode_agent_session_events'",
            [],
            |row| row.get(0),
        )
        .map_err(|error| format!("inspect session db: {error}"))?;
    drop(conn);
    if table_count == 0 {
        return Ok(Vec::new());
    }
    read_events_from_table(path, "witcode_agent_session_events", session_id, None)
        .ok_or_else(|| "failed to query witcode_agent_session_events".to_string())
}

/// Inverse-maps one persisted `witcode_agent_session_events` row back into the
/// native agent event shape the V4 projection understands.
///
/// The persisted table stores protocol `session.event` events, not
/// raw agent events, so `turn.started`, `model.streaming`, `tool.updated`,
/// `turn.completed`/`turn.failed`, `permission.resolved` and the persisted
/// subagent lifecycle events are mapped back.
/// `Ok(None)` marks events with no V4 projection reducer (message upserts,
/// checkpoints, rewind, stream recovery and unknown future types).
fn decode_persisted_projection_event(
    envelope: &Json,
    session_id: &str,
    config: &SessionConfigState,
) -> Result<Option<V4SessionEvent>, String> {
    let object = envelope
        .as_object()
        .ok_or_else(|| "event is not an object".to_string())?;
    let seq = object
        .get("seq")
        .and_then(Json::as_i64)
        .ok_or_else(|| "event is missing seq".to_string())?;
    if seq <= 0 {
        return Err(format!("event seq must be positive, got {seq}"));
    }
    let event_id = non_empty_string(object.get("eventId"))
        .ok_or_else(|| format!("event seq {seq} is missing eventId"))?;
    let event_type = non_empty_string(object.get("type"))
        .ok_or_else(|| format!("event seq {seq} is missing type"))?;
    let timestamp = object
        .get("timestamp")
        .and_then(Json::as_i64)
        .ok_or_else(|| format!("event seq {seq} is missing timestamp"))?;
    let turn_id = non_empty_string(object.get("turnId"));
    let trace_id = object
        .get("traceId")
        .and_then(Json::as_str)
        .unwrap_or("")
        .to_string();
    let payload = object.get("payload").cloned().unwrap_or(Json::Null);
    let payload_object = || -> Result<Map<String, Json>, String> {
        payload
            .as_object()
            .cloned()
            .ok_or_else(|| format!("event seq {seq} ({event_type}) payload must be an object"))
    };
    let (native_type, native_payload) = match event_type.as_str() {
        "turn.started" => {
            if turn_id.is_none() {
                return Err(format!("event seq {seq} turn.started is missing turnId"));
            }
            let mut payload = payload_object()?;
            enrich_turn_started_payload(&mut payload, config);
            ("turn_started".to_string(), Json::Object(payload))
        }
        "model.streaming" => {
            let payload = payload_object()?;
            let kind = payload.get("kind").and_then(Json::as_str).unwrap_or("");
            if !MODEL_STREAMING_KINDS.contains(&kind) {
                return Err(format!(
                    "event seq {seq} has unknown model.streaming kind `{kind}`"
                ));
            }
            ("model_streaming".to_string(), Json::Object(payload))
        }
        "tool.updated" => {
            let payload = payload_object()?;
            let kind = payload.get("kind").and_then(Json::as_str).unwrap_or("");
            let native_type = match kind {
                "scheduled" => "tool_call_scheduled",
                "started" => "tool_call_started",
                "progress" => "tool_call_progress",
                "result" => "tool_call_result",
                "error" => "tool_call_error",
                // Batch completion is telemetry; the V4 projection ignores it.
                "batch" => return Ok(None),
                other => {
                    return Err(format!(
                        "event seq {seq} has unknown tool.updated kind `{other}`"
                    ))
                }
            };
            (native_type.to_string(), Json::Object(payload))
        }
        "turn.completed" => ("turn_complete".to_string(), Json::Object(payload_object()?)),
        "turn.failed" => {
            let payload = payload_object()?;
            if !payload.get("error").is_some_and(|value| value.is_object()) {
                return Err(format!(
                    "event seq {seq} turn.failed is missing error object"
                ));
            }
            ("turn_error".to_string(), Json::Object(payload))
        }
        "permission.resolved" => {
            let payload = payload_object()?;
            if non_empty_string(payload.get("toolCallId")).is_none() {
                return Err(format!(
                    "event seq {seq} permission.resolved is missing toolCallId"
                ));
            }
            ("permission_resolved".to_string(), Json::Object(payload))
        }
        // Host-originated subagent lifecycle events are persisted with the
        // same native type names and object payloads the V4 projection
        // consumes live, so cold replay restores the same rows and messages.
        "subagent_spawned" => (
            "subagent_spawned".to_string(),
            Json::Object(payload_object()?),
        ),
        "subagent_stopped" => (
            "subagent_stopped".to_string(),
            Json::Object(payload_object()?),
        ),
        "subagent_message" => (
            "subagent_message".to_string(),
            Json::Object(payload_object()?),
        ),
        // UI-only or transcript events with no V4 projection reducer.
        "message.upserted"
        | "checkpoint.created"
        | "rewind.triggered"
        | "streamRecovery.updated" => return Ok(None),
        // Forward compatibility: unknown future protocol events are skipped,
        // never fabricated into projection input.
        _ => return Ok(None),
    };
    Ok(Some(V4SessionEvent {
        id: event_id,
        session_id: session_id.to_string(),
        turn_id,
        event_type: native_type,
        timestamp,
        trace_id,
        sequence_number: seq,
        payload: native_payload,
    }))
}

/// The persisted `turn.started` payload does not carry the bridge's `intent`
/// enrichment (mode / planEnabled / modelSelection). Rebuild it from the
/// session config that `resume_session` just restored into the empty V4
/// session so historical user-input rows and model markers project correctly.
fn enrich_turn_started_payload(payload: &mut Map<String, Json>, config: &SessionConfigState) {
    let mut intent = payload
        .get("intent")
        .and_then(Json::as_object)
        .cloned()
        .unwrap_or_default();
    if !intent
        .get("mode")
        .and_then(Json::as_str)
        .is_some_and(|mode| !mode.trim().is_empty())
    {
        intent.insert("mode".to_string(), Json::String(config.mode.clone()));
    }
    if intent.get("planEnabled").and_then(Json::as_bool).is_none() {
        intent.insert(
            "planEnabled".to_string(),
            Json::Bool(config.plan_enabled.unwrap_or(config.mode == "plan")),
        );
    }
    if intent.get("modelSelection").is_none() {
        if let Some(selection) = replay_model_selection(config) {
            intent.insert("modelSelection".to_string(), selection);
        }
    }
    payload.insert("intent".to_string(), Json::Object(intent));
}

fn replay_model_selection(config: &SessionConfigState) -> Option<Json> {
    if let Some(selection) = &config.model_selection {
        if selection.validate().is_ok() {
            return serde_json::to_value(selection).ok();
        }
    }
    if config.provider.is_empty() || config.model.is_empty() {
        return None;
    }
    let selection = ModelSelection {
        provider_id: config.provider.clone(),
        model_id: config.model.clone(),
        options: (!config.thought.is_empty()).then(|| ModelSelectionOptions {
            reasoning_level: Some(config.thought.clone()),
        }),
    };
    selection.validate().ok()?;
    serde_json::to_value(selection).ok()
}

/// Reads protocol events from one session event table in the shared session
/// SQLite database. Returns `None` when the database/table cannot be read.
fn read_events_from_table(
    path: &std::path::Path,
    table: &str,
    session_id: &str,
    after_seq: Option<i64>,
) -> Option<Vec<Json>> {
    use rusqlite::{Connection, OpenFlags};
    if !path.exists() {
        return None;
    }
    let conn = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .ok()?;
    let _ = conn.busy_timeout(Duration::from_secs(5));
    let sql = format!(
        "select event_id, turn_id, trace_id, timestamp, delivery_kind, seq, type, payload \
         from {table} where session_id = ?1 order by seq asc"
    );
    let mut statement = conn.prepare(&sql).ok()?;
    let rows = statement
        .query_map([session_id], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, Option<String>>(1)?,
                row.get::<_, Option<String>>(2)?,
                row.get::<_, i64>(3)?,
                row.get::<_, Option<String>>(4)?,
                row.get::<_, i64>(5)?,
                row.get::<_, String>(6)?,
                row.get::<_, Option<String>>(7)?,
            ))
        })
        .ok()?;
    let mut events = Vec::new();
    for row in rows.flatten() {
        let (event_id, turn_id, trace_id, timestamp, delivery_kind, seq, event_type, payload_text) =
            row;
        if let Some(after) = after_seq {
            if seq <= after {
                continue;
            }
        }
        let mut event = Map::new();
        event.insert("eventId".to_string(), Json::String(event_id));
        event.insert(
            "sessionId".to_string(),
            Json::String(session_id.to_string()),
        );
        if let Some(turn_id) = turn_id.filter(|value| !value.is_empty()) {
            event.insert("turnId".to_string(), Json::String(turn_id));
        }
        event.insert("seq".to_string(), json!(seq));
        if let Some(trace_id) = trace_id.filter(|value| !value.is_empty()) {
            event.insert("traceId".to_string(), Json::String(trace_id));
        }
        event.insert("timestamp".to_string(), json!(timestamp.max(0)));
        if let Some(delivery_kind) = delivery_kind.filter(|value| !value.is_empty()) {
            event.insert("deliveryKind".to_string(), Json::String(delivery_kind));
        }
        event.insert("type".to_string(), Json::String(event_type));
        if let Some(payload_text) = payload_text {
            if let Ok(payload) = serde_json::from_str::<Json>(&payload_text) {
                if !payload.is_null() {
                    event.insert("payload".to_string(), payload);
                }
            }
        }
        events.push(Json::Object(event));
    }
    Some(events)
}

/// Registers the `witcode-agent` channel on a [`ChannelServer`].
pub fn register_witcode_agent_channel<C: Send + Sync + 'static>(
    server: &ChannelServer<C>,
    service: Arc<WitCodeAgentService>,
) {
    server.register_channel(
        witcode_shared::channels::service_channels::WITCODE_AGENT,
        Arc::new(crate::dispatch::WitCodeAgentChannel::new(service)),
    );
}

/// Registers all channels owned by this crate (just `witcode-agent`).
pub fn register_all<C: Send + Sync + 'static>(
    server: &ChannelServer<C>,
    service: Arc<WitCodeAgentService>,
) {
    register_witcode_agent_channel(server, service);
}

/// Maps a workspace target to its `HashMap` key (diagnostics helper).
#[allow(dead_code)]
pub(crate) fn workspace_map_key(target: &WorkspaceTarget) -> String {
    target.workspace_key.clone()
}

#[allow(dead_code)]
pub(crate) fn empty_map() -> HashMap<String, Json> {
    HashMap::new()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn token_usage_values_are_clamped_and_bounded() {
        assert_eq!(
            non_negative_u64(Some(&json!(u64::MAX))),
            Some(MAX_TOKEN_COUNT)
        );
        assert_eq!(non_negative_u64(Some(&json!(1e30))), Some(MAX_TOKEN_COUNT));
        assert_eq!(non_negative_u64(Some(&json!(-5))), None);
        assert_eq!(non_negative_u64(Some(&json!(-1.5))), None);
        assert_eq!(non_negative_u64(Some(&json!(42))), Some(42));
        assert_eq!(clamp_token_count_f64(f64::NAN), 0);
        assert_eq!(clamp_token_count_f64(f64::INFINITY), MAX_TOKEN_COUNT);
        assert_eq!(clamp_token_count_f64(f64::NEG_INFINITY), 0);
        assert_eq!(clamp_token_count_f64(-3.0), 0);
        assert_eq!(clamp_token_count_f64(1.6), 2);

        let bounded = MAX_TOKEN_COUNT
            .saturating_add(MAX_TOKEN_COUNT)
            .saturating_add(MAX_TOKEN_COUNT);
        assert_eq!(bounded, MAX_TOKEN_COUNT.saturating_mul(3));
        assert_eq!(u64::MAX.saturating_add(MAX_TOKEN_COUNT), u64::MAX);
        assert_eq!(
            clamped_token_add(MAX_TOKEN_COUNT, MAX_TOKEN_COUNT),
            MAX_TOKEN_COUNT
        );
        assert_eq!(
            clamped_token_add(u64::MAX, MAX_TOKEN_COUNT),
            MAX_TOKEN_COUNT
        );
    }

    #[test]
    fn derived_usage_and_tracker_accumulations_stay_below_safe_integer_limit() {
        let (_, total, input_window, context) = derive_usage_totals(
            Some(MAX_TOKEN_COUNT),
            Some(MAX_TOKEN_COUNT),
            None,
            Some(MAX_TOKEN_COUNT),
            Some(MAX_TOKEN_COUNT),
        );
        assert_eq!(total, MAX_TOKEN_COUNT);
        assert_eq!(input_window, Some(MAX_TOKEN_COUNT));
        assert_eq!(context, Some(MAX_TOKEN_COUNT));

        let (_, total, _, _) = derive_usage_totals(
            None,
            Some(MAX_TOKEN_COUNT),
            None,
            Some(MAX_TOKEN_COUNT),
            Some(MAX_TOKEN_COUNT),
        );
        assert_eq!(total, MAX_TOKEN_COUNT);

        let (_, total, _, _) = derive_usage_totals(
            None,
            Some(MAX_TOKEN_COUNT),
            Some(MAX_TOKEN_COUNT),
            None,
            None,
        );
        assert_eq!(total, MAX_TOKEN_COUNT);

        let mut tracker = crate::state::SessionModelTracker::default();
        for _ in 0..4 {
            accumulate_tracker_usage(
                &mut tracker,
                MAX_TOKEN_COUNT,
                MAX_TOKEN_COUNT,
                MAX_TOKEN_COUNT,
                MAX_TOKEN_COUNT,
                MAX_TOKEN_COUNT,
                MAX_TOKEN_COUNT,
                "main_turn",
            );
        }
        assert_eq!(tracker.input_tokens, MAX_TOKEN_COUNT);
        assert_eq!(tracker.output_tokens, MAX_TOKEN_COUNT);
        assert_eq!(tracker.total_tokens, MAX_TOKEN_COUNT);
        assert_eq!(tracker.reasoning_tokens, MAX_TOKEN_COUNT);
        assert_eq!(tracker.cache_creation_tokens, MAX_TOKEN_COUNT);
        assert_eq!(tracker.cache_read_tokens, MAX_TOKEN_COUNT);
        assert_eq!(tracker.cache_total_input_tokens, MAX_TOKEN_COUNT);
        assert_eq!(tracker.cache_total_cache_read_tokens, MAX_TOKEN_COUNT);
        assert_eq!(
            tracker.input_baseline_by_source.get("main_turn"),
            Some(&MAX_TOKEN_COUNT)
        );
        assert!(tracker.cache_hit_rate_request_count <= MAX_TOKEN_COUNT);
    }

    #[test]
    fn payload_indicates_context_exceeded_recognizes_provider_error_shapes() {
        assert!(payload_indicates_context_exceeded(&serde_json::json!({
            "code": "context_length_exceeded",
            "message": "nope"
        })));
        assert!(payload_indicates_context_exceeded(&serde_json::json!({
            "type": "model_context_window_exceeded"
        })));
        assert!(payload_indicates_context_exceeded(&serde_json::json!({
            "message": "This model's maximum context length is 128000 tokens"
        })));
        assert!(payload_indicates_context_exceeded(&serde_json::json!({
            "message": "prompt is too long: 210000 tokens"
        })));
        assert!(payload_indicates_context_exceeded(&serde_json::json!({
            "message": "input token count exceeds the maximum"
        })));
        assert!(!payload_indicates_context_exceeded(&serde_json::json!({
            "code": "rate_limit_exceeded",
            "message": "Too many requests"
        })));
        assert!(!payload_indicates_context_exceeded(&serde_json::json!({})));
    }
}
