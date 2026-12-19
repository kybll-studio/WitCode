//! In-memory V4 runtime: commands → inbox → effects/events → topic publishers.
//!
//! No model is attached; commands produce real ACK/result shapes and mutate the same
//! projection/reducer state that events drive, so snapshot/delta/seq/recovery behavior is real.

use std::collections::HashMap;
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};

use crate::command::{
    AmendWorkflowRunSettingsPayload, ApplyFileRewindPayload, CancelBackgroundWorkPayload,
    EditQueueItemPayload, ForkAssistantPayload, RequestedDelivery, ResolveInteractionPayload,
};
use crate::command::{
    CommandAck, CommandAckStatus, CommandFinal, CommandKey, CommandPayload, CommandQueryItem,
    CommandQueryResultValue, CommandQueryTurn, CommandResult, CommandType, CommandsQueryParams,
    CommandsQueryResult, CreateSessionPayload, EditUserQueryDisposition, EditUserQueryPayload,
    FileRewindPreviewResult, InputDelivery, ResolvedBy, ResumeWorkflowRunPayload,
    SavedWorkflowScope, SendGoalCommandPayload, SendTextPayload, SessionCreatedInputAck,
    StartSavedWorkflowPayload, WorkflowRunSettingsRejectionReason,
};
use crate::constants::{
    parse_conversation_topic, parse_sessions_index_topic, parse_workspace_config_topic,
    DeliveryProfileName,
};
use crate::delta::ConversationDelta;
use crate::inbox::{
    apply_command_final, CommandInbox, CommandInboxHost, CommandInboxOutcome, ExecuteCommand,
    GuardDecision, PersistentLookup,
};
use crate::model::{FollowupMode, InputOrigin, LocalTtftClock, ModelSelection, SessionConfigState};
use crate::projection::{ConversationProjection, SessionEvent};
use crate::rows::ConversationRow;
use crate::sessions_index::{SessionLastOutcome, SessionSummaryDeriveExtra, SessionsIndexSnapshot};
use crate::snapshot::{
    create_initial_conversation_snapshot, recompute_derived, ConversationSnapshot, GoalStatus,
    InputRoutingMode, InteractionKind, QueueItem, SessionPhase, StatePatch,
};
use crate::topic::{
    ConfigResyncRequest, ConfigSubscribeResult, ConversationPublisherOptions,
    ConversationReservation, ConversationResyncRequest, ConversationSubscribeParams,
    ConversationSubscribeResult, ConversationTopicPublisher, IndexResyncRequest,
    IndexSubscribeResult, SessionsIndexPublisher, WorkspaceConfigPublisher,
};
use crate::transport::{SubscribeBase, V4ConversationSubscribeParams};
use crate::workspace_config::WorkspaceConfigState;

pub fn runtime_now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as i64)
        .unwrap_or(0)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RuntimeError {
    SessionNotFound(String),
    WorkspaceNotFound(String),
    UnknownTopic(String),
    SubscriptionNotFound(String),
    InvalidParams(String),
}

impl std::fmt::Display for RuntimeError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RuntimeError::SessionNotFound(id) => write!(formatter, "session not found: {id}"),
            RuntimeError::WorkspaceNotFound(id) => write!(formatter, "workspace not found: {id}"),
            RuntimeError::UnknownTopic(topic) => write!(formatter, "unknown topic: {topic}"),
            RuntimeError::SubscriptionNotFound(id) => {
                write!(formatter, "subscription not found: {id}")
            }
            RuntimeError::InvalidParams(message) => write!(formatter, "invalid params: {message}"),
        }
    }
}

impl std::error::Error for RuntimeError {}

pub type GuardHook =
    Arc<dyn Fn(&crate::command::ParsedCommandEnvelope) -> GuardDecision + Send + Sync>;

#[derive(Default)]
pub struct RuntimeHooks {
    pub guard: Option<GuardHook>,
    pub validate_row_target: Option<GuardHook>,
    pub lookup_transcript: Option<Arc<PersistentLookup>>,
    pub lookup_timeline: Option<Arc<PersistentLookup>>,
    pub lookup_child: Option<Arc<PersistentLookup>>,
    pub lookup_discarded: Option<Arc<PersistentLookup>>,
}

impl std::fmt::Debug for RuntimeHooks {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("RuntimeHooks")
            .field("has_guard", &self.guard.is_some())
            .field(
                "has_validate_row_target",
                &self.validate_row_target.is_some(),
            )
            .finish()
    }
}

struct SessionRuntime {
    workspace_id: String,
    parent_session_id: Option<String>,
    created_at: i64,
    last_activity_at: i64,
    last_outcome: Option<SessionLastOutcome>,
    event_serial: i64,
    publisher: ConversationTopicPublisher,
}

struct WorkspaceRuntime {
    index: SessionsIndexPublisher,
    config: WorkspaceConfigPublisher,
}

#[derive(Default)]
struct RuntimeData {
    workspaces: HashMap<String, WorkspaceRuntime>,
    sessions: HashMap<String, SessionRuntime>,
    next_session_serial: u64,
    next_workspace_serial: u64,
}

struct RuntimeHost {
    data: Arc<StdMutex<RuntimeData>>,
    hooks: Arc<RuntimeHooks>,
}

impl CommandInboxHost for RuntimeHost {
    fn get_revision(&self, session_id: &str) -> Option<i64> {
        let data = self.data.lock().ok()?;
        data.sessions
            .get(session_id)
            .map(|session| session.publisher.get_snapshot().revision)
    }

    fn get_log_epoch(&self, session_id: &str) -> Option<String> {
        let data = self.data.lock().ok()?;
        data.sessions
            .get(session_id)
            .map(|session| session.publisher.log_epoch.clone())
    }

    fn validate_row_target(
        &self,
        envelope: &crate::command::ParsedCommandEnvelope,
    ) -> GuardDecision {
        match &self.hooks.validate_row_target {
            Some(hook) => hook(envelope),
            None => GuardDecision::Allow,
        }
    }

    fn guard(&self, envelope: &crate::command::ParsedCommandEnvelope) -> GuardDecision {
        match &self.hooks.guard {
            Some(hook) => hook(envelope),
            None => GuardDecision::Allow,
        }
    }

    fn lookup_transcript_command(&self, key: &CommandKey) -> Result<Option<CommandAck>, String> {
        match &self.hooks.lookup_transcript {
            Some(hook) => hook(key),
            None => Ok(None),
        }
    }

    fn lookup_timeline_command(&self, key: &CommandKey) -> Result<Option<CommandAck>, String> {
        match &self.hooks.lookup_timeline {
            Some(hook) => hook(key),
            None => Ok(None),
        }
    }

    fn lookup_child_command(&self, key: &CommandKey) -> Result<Option<CommandAck>, String> {
        match &self.hooks.lookup_child {
            Some(hook) => hook(key),
            None => Ok(None),
        }
    }

    fn lookup_discarded_command(&self, key: &CommandKey) -> Result<Option<CommandAck>, String> {
        match &self.hooks.lookup_discarded {
            Some(hook) => hook(key),
            None => Ok(None),
        }
    }
}

#[derive(Debug, Clone)]
pub struct AdmissionInfo {
    pub admission_seq: i64,
    pub admitted_at: i64,
    pub queue_item_id: String,
}

#[derive(Debug, Clone)]
pub struct ConversationSubscribeRequest {
    pub session_id: String,
    pub connection_id: String,
    pub profile: DeliveryProfileName,
    pub base: Option<SubscribeBase>,
    pub workflow_run_deltas: bool,
    pub plugin_discovery_ui: bool,
}

impl ConversationSubscribeRequest {
    pub fn new(session_id: impl Into<String>, connection_id: impl Into<String>) -> Self {
        Self {
            session_id: session_id.into(),
            connection_id: connection_id.into(),
            profile: DeliveryProfileName::Replayable,
            base: None,
            workflow_run_deltas: false,
            plugin_discovery_ui: false,
        }
    }

    pub fn from_v4_params(params: &V4ConversationSubscribeParams) -> Option<Self> {
        let session_id = parse_conversation_topic(&params.topic)?.to_string();
        Some(Self {
            session_id,
            connection_id: params.connection_id.clone(),
            profile: params.client_mode.delivery_profile(),
            base: params.base.clone(),
            workflow_run_deltas: params.workflow_run_deltas.unwrap_or(false),
            plugin_discovery_ui: params.plugin_discovery_ui.unwrap_or(false),
        })
    }

    pub fn with_profile(mut self, profile: DeliveryProfileName) -> Self {
        self.profile = profile;
        self
    }

    pub fn with_base(mut self, base: Option<SubscribeBase>) -> Self {
        self.base = base;
        self
    }

    pub fn with_workflow_run_deltas(mut self, supported: bool) -> Self {
        self.workflow_run_deltas = supported;
        self
    }
}

#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone)]
pub enum RuntimeSubscribeResult {
    Conversation(ConversationSubscribeResult),
    SessionsIndex(IndexSubscribeResult),
    WorkspaceConfig(ConfigSubscribeResult),
}

#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone)]
pub enum RuntimeFrame {
    Conversation(crate::transport::ConversationTopicFrame),
    SessionsIndex(crate::transport::SessionsIndexTopicFrame),
    WorkspaceConfig(crate::transport::WorkspaceConfigTopicFrame),
}

#[allow(clippy::large_enum_variant)]
pub enum RuntimeSubmitOutcome {
    Ack(CommandAck),
    Execute {
        envelope: crate::command::ParsedCommandEnvelope,
        ack: CommandAck,
        admission: AdmissionInfo,
        execute: ExecuteCommand,
    },
}

/// Result of rebuilding an empty conversation projection from persisted
/// history (`InMemoryRuntime::restore_conversation`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConversationRestoreOutcome {
    /// Number of history events applied to the projection.
    pub applied_events: usize,
    /// Snapshot sequence after restore (the persisted sequence floor).
    pub seq: i64,
    /// Snapshot revision after restore.
    pub revision: i64,
    /// Number of rows in the restored (tail) row window.
    pub rows: usize,
    /// Deterministic conversation log epoch (`g1-{session_id}`).
    pub log_epoch: String,
}

#[derive(Clone)]
pub struct InMemoryRuntime {
    data: Arc<StdMutex<RuntimeData>>,
    hooks: Arc<RuntimeHooks>,
    inbox: CommandInbox,
    instance_id: String,
}

impl InMemoryRuntime {
    pub fn new(hooks: RuntimeHooks) -> Self {
        let data = Arc::new(StdMutex::new(RuntimeData::default()));
        let hooks = Arc::new(hooks);
        let host = Arc::new(RuntimeHost {
            data: data.clone(),
            hooks: hooks.clone(),
        });
        let inbox = CommandInbox::new(host);
        Self {
            data,
            hooks,
            inbox,
            instance_id: "witcode-v4-memory-runtime".to_string(),
        }
    }

    pub fn with_defaults() -> Self {
        Self::new(RuntimeHooks::default())
    }

    pub fn inbox(&self) -> &CommandInbox {
        &self.inbox
    }

    pub fn hooks(&self) -> &Arc<RuntimeHooks> {
        &self.hooks
    }

    // ── workspace/session management ──

    pub fn ensure_workspace(&self, workspace_id: &str) -> &Self {
        let mut data = self.data.lock().expect("runtime data lock");
        if !data.workspaces.contains_key(workspace_id) {
            let serial = data.next_workspace_serial;
            data.next_workspace_serial += 1;
            let log_epoch = format!("epoch-{workspace_id}-{serial}");
            data.workspaces.insert(
                workspace_id.to_string(),
                WorkspaceRuntime {
                    index: SessionsIndexPublisher::new(workspace_id, &log_epoch, None),
                    config: WorkspaceConfigPublisher::new(workspace_id, &log_epoch, None),
                },
            );
        }
        self
    }

    pub fn workspace_log_epoch(&self, workspace_id: &str) -> Option<String> {
        let data = self.data.lock().ok()?;
        data.workspaces
            .get(workspace_id)
            .map(|workspace| workspace.index.log_epoch.clone())
    }

    pub async fn snapshot(&self, session_id: &str) -> Option<ConversationSnapshot> {
        let data = self.data.lock().ok()?;
        data.sessions
            .get(session_id)
            .map(|session| session.publisher.projection.snapshot.clone())
    }

    pub async fn sessions_index_snapshot(
        &self,
        workspace_id: &str,
    ) -> Option<SessionsIndexSnapshot> {
        let data = self.data.lock().ok()?;
        data.workspaces
            .get(workspace_id)
            .map(|workspace| workspace.index.projection.get_snapshot())
    }

    pub async fn workspace_config_state(&self, workspace_id: &str) -> Option<WorkspaceConfigState> {
        let data = self.data.lock().ok()?;
        data.workspaces
            .get(workspace_id)
            .map(|workspace| workspace.config.get_state().clone())
    }

    pub async fn session_ids(&self) -> Vec<String> {
        let data = self.data.lock().expect("runtime data lock");
        data.sessions.keys().cloned().collect()
    }

    /// Returns the workspace id that owns `session_id`, when the session is
    /// resident in this runtime. Used by callers to enforce workspace-scoped
    /// read/write authorization instead of trusting caller-supplied ids.
    pub fn session_workspace_id(&self, session_id: &str) -> Option<String> {
        let data = self.data.lock().ok()?;
        data.sessions
            .get(session_id)
            .map(|session| session.workspace_id.clone())
    }

    // ── event ingestion ──

    /// Atomically reserves the next monotonic sequence number for `session_id`.
    /// The reservation advances the session sequence head under the runtime
    /// data lock so concurrent callers can never observe the same next
    /// sequence.
    ///
    /// A reservation is *not* written to the replay log and does not change
    /// the snapshot: reserved numbers are consumed from the log and skipped
    /// when no event is written for them. Callers writing external events
    /// should therefore prefer [`Self::ingest_event_auto`], which allocates and
    /// ingests under the same lock. Passing a reserved number to
    /// [`Self::ingest_event`] is treated like any stale sequence (the session
    /// head already includes it) and the event is re-sequenced to `head + 1`.
    ///
    /// This API has no production callers (kept for compatibility); it remains
    /// atomic and returns an explicit error instead of overflowing
    /// `i64::MAX`.
    pub async fn allocate_external_seq(&self, session_id: &str) -> Result<i64, RuntimeError> {
        let mut data = self.data.lock().expect("runtime data lock");
        let session = data
            .sessions
            .get_mut(session_id)
            .ok_or_else(|| RuntimeError::SessionNotFound(session_id.to_string()))?;
        let snapshot_seq = session.publisher.projection.snapshot.seq;
        let current = session.event_serial.max(snapshot_seq);
        let next = current
            .checked_add(1)
            .ok_or_else(|| RuntimeError::InvalidParams("event sequence overflow".to_string()))?;
        session.event_serial = next;
        Ok(next)
    }

    /// Ingest an external session event into the conversation projection, its topic
    /// publisher and the workspace-sessions-index.
    ///
    /// The caller-supplied `sequence_number` is accepted verbatim only when it
    /// is exactly the next contiguous number (`current_seq + 1`). Duplicates,
    /// rewinds, non-positive values, forward jumps and values that would
    /// overflow `i64::MAX` are all re-sequenced to `current_seq + 1` instead.
    /// This keeps the replay log and snapshot `seq` strictly contiguous and
    /// increasing even for writers that computed their sequence from a stale
    /// snapshot or supplied an arbitrary number; subscriptions resuming from
    /// `current_seq` therefore never have to fall back to a snapshot because
    /// of a gap. When the sequence head is already `i64::MAX`, ingesting another
    /// event returns an `invalid params` overflow error without panicking or
    /// wrapping.
    pub async fn ingest_event(
        &self,
        event: SessionEvent,
    ) -> Result<Vec<ConversationDelta>, RuntimeError> {
        let mut data = self.data.lock().expect("runtime data lock");
        Self::ingest_event_locked(&mut data, event, false)
    }

    /// Ingests an event while atomically allocating its next sequence number
    /// inside the same session lock, regardless of the value carried by
    /// `event.sequence_number`. Preferred by native host writers (resource
    /// updates, goal projections) that must not race with concurrent turn or
    /// command events.
    pub async fn ingest_event_auto(
        &self,
        event: SessionEvent,
    ) -> Result<Vec<ConversationDelta>, RuntimeError> {
        let mut data = self.data.lock().expect("runtime data lock");
        Self::ingest_event_locked(&mut data, event, true)
    }

    fn ingest_event_locked(
        data: &mut RuntimeData,
        mut event: SessionEvent,
        allocate_sequence: bool,
    ) -> Result<Vec<ConversationDelta>, RuntimeError> {
        let RuntimeData {
            sessions,
            workspaces,
            ..
        } = data;
        let session = sessions
            .get_mut(&event.session_id)
            .ok_or_else(|| RuntimeError::SessionNotFound(event.session_id.clone()))?;
        let snapshot_seq = session.publisher.projection.snapshot.seq;
        let current_seq = session.event_serial.max(snapshot_seq);
        let next_seq = current_seq
            .checked_add(1)
            .ok_or_else(|| RuntimeError::InvalidParams("event sequence overflow".to_string()))?;
        if allocate_sequence || event.sequence_number != next_seq {
            event.sequence_number = next_seq;
        }
        let workspace_id = session.workspace_id.clone();
        session.event_serial = session.event_serial.max(event.sequence_number);
        let deltas = session.publisher.ingest(&event);
        session.last_activity_at = event.timestamp;
        session.last_outcome = session.publisher.projection.last_outcome();
        let workspace = workspaces.entry(workspace_id.clone()).or_insert_with(|| {
            let log_epoch = format!("epoch-{workspace_id}-auto");
            WorkspaceRuntime {
                index: SessionsIndexPublisher::new(&workspace_id, &log_epoch, None),
                config: WorkspaceConfigPublisher::new(&workspace_id, &log_epoch, None),
            }
        });
        workspace.index.ingest_conversation(
            &session.publisher.projection.snapshot,
            &SessionSummaryDeriveExtra {
                workspace_id,
                created_at: session.created_at,
                last_activity_at: session.last_activity_at,
                last_outcome: session.last_outcome,
                parent_session_id: session.parent_session_id.clone(),
            },
        );
        Ok(deltas)
    }

    /// Rebuilds an empty conversation projection from persisted history.
    ///
    /// The runtime must have just created/resumed the session (empty snapshot,
    /// `seq == 0`) and no live turn may have run yet. Events are applied only
    /// to the projection: nothing is appended to the replay log and no delta
    /// frames are fanned out. `seq_floor` is the highest persisted sequence for
    /// the session (including events the projection ignores) and becomes the
    /// snapshot sequence and log floor, so subsequent live events continue
    /// strictly above it and stale client bases fall back to a snapshot.
    pub async fn restore_conversation(
        &self,
        session_id: &str,
        events: &[SessionEvent],
        seq_floor: i64,
    ) -> Result<ConversationRestoreOutcome, RuntimeError> {
        let mut data = self.data.lock().expect("runtime data lock");
        let RuntimeData {
            sessions,
            workspaces,
            ..
        } = &mut *data;
        let session = sessions
            .get_mut(session_id)
            .ok_or_else(|| RuntimeError::SessionNotFound(session_id.to_string()))?;
        session
            .publisher
            .restore_projection(events, seq_floor)
            .map_err(RuntimeError::InvalidParams)?;
        let last_timestamp = events
            .last()
            .map(|event| event.timestamp)
            .unwrap_or(session.last_activity_at);
        session.event_serial = session.event_serial.max(seq_floor);
        session.last_activity_at = session.last_activity_at.max(last_timestamp);
        session.last_outcome = session.publisher.projection.last_outcome();
        let workspace_id = session.workspace_id.clone();
        let created_at = session.created_at;
        let last_activity_at = session.last_activity_at;
        let last_outcome = session.last_outcome;
        let parent_session_id = session.parent_session_id.clone();
        let snapshot = session.publisher.projection.snapshot.clone();
        let log_epoch = session.publisher.log_epoch.clone();
        let workspace = workspaces.entry(workspace_id.clone()).or_insert_with(|| {
            let log_epoch = format!("epoch-{workspace_id}-auto");
            WorkspaceRuntime {
                index: SessionsIndexPublisher::new(&workspace_id, &log_epoch, None),
                config: WorkspaceConfigPublisher::new(&workspace_id, &log_epoch, None),
            }
        });
        workspace.index.ingest_conversation(
            &snapshot,
            &SessionSummaryDeriveExtra {
                workspace_id,
                created_at,
                last_activity_at,
                last_outcome,
                parent_session_id,
            },
        );
        Ok(ConversationRestoreOutcome {
            applied_events: events.len(),
            seq: snapshot.seq,
            revision: snapshot.revision,
            rows: snapshot.rows.window.len(),
            log_epoch,
        })
    }

    // ── commands ──

    /// Submit raw envelope JSON through the inbox only (caller handles execution).
    pub async fn submit_command(&self, raw: Value) -> RuntimeSubmitOutcome {
        match self.inbox.handle(raw).await {
            CommandInboxOutcome::Ack(ack) => RuntimeSubmitOutcome::Ack(ack),
            CommandInboxOutcome::Execute(execute) => RuntimeSubmitOutcome::Execute {
                envelope: execute.envelope.clone(),
                ack: execute.ack.clone(),
                admission: AdmissionInfo {
                    admission_seq: execute.admission_seq,
                    admitted_at: execute.admitted_at,
                    queue_item_id: execute.queue_item_id.clone(),
                },
                execute,
            },
        }
    }

    /// Full command path: inbox admission + effects + settle; returns the final ACK.
    pub async fn dispatch_command(&self, raw: Value) -> CommandAck {
        match self.submit_command(raw).await {
            RuntimeSubmitOutcome::Ack(ack) => ack,
            RuntimeSubmitOutcome::Execute {
                envelope,
                ack,
                admission,
                execute,
            } => {
                let final_state = self.apply_command(&envelope, &admission).await;
                let final_ack = apply_command_final(ack, final_state.clone());
                execute.settle(final_state);
                // Let the settle task update in-flight/live memory and release the gate.
                tokio::task::yield_now().await;
                final_ack
            }
        }
    }

    async fn apply_command(
        &self,
        envelope: &crate::command::ParsedCommandEnvelope,
        admission: &AdmissionInfo,
    ) -> CommandFinal {
        let now = runtime_now_ms();
        match (&envelope.command_type, &envelope.payload) {
            (CommandType::CreateSession, CommandPayload::CreateSession(payload)) => {
                self.execute_create_session(envelope, payload, admission, now)
            }
            (CommandType::SendText, CommandPayload::SendText(payload)) => {
                self.execute_send_text(envelope, payload, admission, now)
                    .await
            }
            (CommandType::SendGoalCommand, CommandPayload::SendGoalCommand(payload)) => {
                self.execute_send_goal(envelope, payload, admission, now)
                    .await
            }
            (CommandType::Stop, CommandPayload::Stop(_)) => self.execute_stop(envelope, now).await,
            (CommandType::RenameSession, CommandPayload::RenameSession(payload)) => {
                self.execute_simple_event(
                    envelope,
                    "session_title_updated",
                    json!({ "title": payload.title, "source": "custom" }),
                    Some(CommandResult::InputDisposition {
                        delivery: InputDelivery::StartNow,
                    }),
                    now,
                )
                .await
            }
            (
                CommandType::SwitchCollaborationMode,
                CommandPayload::SwitchCollaborationMode(payload),
            ) => {
                let mode = match payload.mode {
                    crate::command::SwitchableCollaborationMode::Build => "build",
                    crate::command::SwitchableCollaborationMode::Edit => "edit",
                    crate::command::SwitchableCollaborationMode::Plan => "plan",
                    crate::command::SwitchableCollaborationMode::Yolo => "yolo",
                    crate::command::SwitchableCollaborationMode::Guarded => "guarded",
                };
                self.execute_simple_event(
                    envelope,
                    "session_mode_changed",
                    json!({
                        "mode": mode,
                        "planEnabled": mode == "plan",
                        "previousMode": self.session_config(envelope.session_id.as_deref()).await.map(|config| config.mode).unwrap_or_default(),
                        "source": "command",
                    }),
                    None,
                    now,
                )
                .await
            }
            (CommandType::SetFollowupMode, CommandPayload::SetFollowupMode(payload)) => {
                let mode = match payload.mode {
                    FollowupMode::Queue => "queue",
                    FollowupMode::Guide => "guide",
                };
                self.execute_simple_event(
                    envelope,
                    "followup_mode_changed",
                    json!({ "mode": mode }),
                    None,
                    now,
                )
                .await
            }
            (CommandType::SetAutoDrain, CommandPayload::SetAutoDrain(payload)) => {
                self.execute_simple_event(
                    envelope,
                    "queue_auto_drain_changed",
                    json!({ "autoDrain": payload.auto_drain }),
                    None,
                    now,
                )
                .await
            }
            (CommandType::SwitchModelConfig, CommandPayload::SwitchModelConfig(payload)) => {
                self.execute_switch_model(envelope, payload, now).await
            }
            (CommandType::Compact, CommandPayload::Compact(_)) => {
                self.execute_compact(envelope, now).await
            }
            (CommandType::DeleteSession, CommandPayload::DeleteSession(_)) => {
                self.execute_delete_session(envelope).await
            }
            (CommandType::PauseGoal, _) => {
                self.execute_goal_status(envelope, GoalStatus::Paused).await
            }
            (CommandType::ResumeGoal, _) => {
                self.execute_goal_status(envelope, GoalStatus::Active).await
            }
            (CommandType::ResolveInteraction, CommandPayload::ResolveInteraction(payload)) => {
                self.execute_resolve_interaction(envelope, payload).await
            }
            (CommandType::LockQueueItemEdit, CommandPayload::LockQueueItemEdit(payload)) => {
                self.execute_queue_edit_lock(
                    envelope,
                    &payload.queue_item_id,
                    Some((payload.editor_id.clone(), envelope.client_id.clone())),
                    now,
                )
                .await
            }
            (CommandType::ReleaseQueueItemEdit, CommandPayload::ReleaseQueueItemEdit(payload)) => {
                self.execute_queue_edit_lock(envelope, &payload.queue_item_id, None, now)
                    .await
            }
            (CommandType::EditQueueItem, CommandPayload::EditQueueItem(payload)) => {
                self.execute_edit_queue_item(envelope, payload, now).await
            }
            (CommandType::DeleteQueueItem, CommandPayload::DeleteQueueItem(payload)) => {
                self.execute_delete_queue_item(envelope, &payload.queue_item_id)
                    .await
            }
            (CommandType::ReorderQueueItem, CommandPayload::ReorderQueueItem(payload)) => {
                self.execute_reorder_queue(envelope, payload).await
            }
            (CommandType::SendQueuedNow, CommandPayload::SendQueuedNow(payload)) => {
                self.execute_send_queued_now(envelope, &payload.queue_item_id, now)
                    .await
            }
            (
                CommandType::ApplyQueueItemsConfig,
                CommandPayload::ApplyQueueItemsConfig(payload),
            ) => self.execute_apply_queue_config(envelope, payload).await,
            (CommandType::StopSubagent, CommandPayload::StopSubagent(payload)) => {
                self.execute_simple_event(
                    envelope,
                    "subagent_stopped",
                    json!({
                        "taskId": payload.task_id,
                        "executionId": payload.execution_id,
                        "status": "cancelled",
                    }),
                    None,
                    now,
                )
                .await
            }
            (CommandType::CancelBackgroundWork, CommandPayload::CancelBackgroundWork(payload)) => {
                self.execute_cancel_background(envelope, payload, now).await
            }
            (CommandType::ResumeWorkflowRun, CommandPayload::ResumeWorkflowRun(payload)) => {
                self.execute_resume_workflow(envelope, payload, now).await
            }
            (CommandType::StartSavedWorkflow, CommandPayload::StartSavedWorkflow(payload)) => {
                self.execute_start_saved_workflow(envelope, payload, now)
                    .await
            }
            (
                CommandType::AmendWorkflowRunSettings,
                CommandPayload::AmendWorkflowRunSettings(payload),
            ) => self.execute_amend_workflow(envelope, payload).await,
            (CommandType::ApplyFileRewind, CommandPayload::ApplyFileRewind(payload)) => {
                self.execute_apply_file_rewind(envelope, payload).await
            }
            (CommandType::ForkAssistant, CommandPayload::ForkAssistant(payload)) => {
                self.execute_fork_assistant(envelope, payload, now).await
            }
            (CommandType::EditUserQuery, CommandPayload::EditUserQuery(payload)) => {
                self.execute_edit_user_query(envelope, payload, now).await
            }
            (CommandType::RetryTurn, _) => {
                self.execute_simple_event(
                    envelope,
                    "turn_started",
                    json!({ "input": "", "turnNumber": 1, "inputSource": "synthetic" }),
                    None,
                    now,
                )
                .await
            }
            (CommandType::ResolveInteraction, _) | (_, _) => {
                // Remaining commands are accepted as no-op state updates when no specific
                // effect applies; unsupported combinations are rejected explicitly.
                match envelope.command_type {
                    CommandType::CreateSelectionSideSession
                    | CommandType::SetAssistantFeedback
                    | CommandType::SetHighspeedMetrics
                    | CommandType::RespondWorkspaceHookReview
                    | CommandType::ToggleWorkspaceHookReviewItem
                    | CommandType::RevokeWorkspaceHookTrust
                    | CommandType::RequestWorkspaceHookReview
                    | CommandType::SnoozeInteractionAutoResolution
                    | CommandType::DiscardSharedContext
                    | CommandType::PauseGoal
                    | CommandType::ResumeGoal
                    | CommandType::RetryTurn => CommandFinal::accepted(),
                    _ => CommandFinal {
                        status: Some(CommandAckStatus::Rejected),
                        reason_code: Some("proto.unsupportedCommand".to_string()),
                        message: Some(format!(
                            "command {} is not handled by the in-memory runtime",
                            envelope.command_type.as_str()
                        )),
                        ..CommandFinal::default()
                    },
                }
            }
        }
    }

    async fn session_config(&self, session_id: Option<&str>) -> Option<SessionConfigState> {
        let session_id = session_id?;
        let data = self.data.lock().ok()?;
        data.sessions
            .get(session_id)
            .map(|session| session.publisher.get_snapshot().config.clone())
    }

    fn execute_create_session(
        &self,
        envelope: &crate::command::ParsedCommandEnvelope,
        payload: &CreateSessionPayload,
        admission: &AdmissionInfo,
        now: i64,
    ) -> CommandFinal {
        if payload.workspace_id.is_empty() {
            return reject(
                "proto.invalidPayload",
                Some("workspaceId must be non-empty"),
            );
        }
        let mut data = self.data.lock().expect("runtime data lock");
        let workspace_id = payload.workspace_id.clone();
        if !data.workspaces.contains_key(&workspace_id) {
            let serial = data.next_workspace_serial;
            data.next_workspace_serial += 1;
            let log_epoch = format!("epoch-{workspace_id}-{serial}");
            data.workspaces.insert(
                workspace_id.clone(),
                WorkspaceRuntime {
                    index: SessionsIndexPublisher::new(&workspace_id, &log_epoch, None),
                    config: WorkspaceConfigPublisher::new(&workspace_id, &log_epoch, None),
                },
            );
        }
        let session_id = match &payload.session_id {
            Some(id) if !id.is_empty() => id.clone(),
            _ => {
                data.next_session_serial += 1;
                format!("session-{}", data.next_session_serial)
            }
        };
        if data.sessions.contains_key(&session_id) {
            return reject("proto.sessionAlreadyExists", Some("session already exists"));
        }
        let log_epoch = format!("g1-{session_id}");
        let mut publisher = ConversationTopicPublisher::new(
            &session_id,
            &log_epoch,
            ConversationPublisherOptions::default(),
        );
        let raw_mode = payload
            .config
            .as_ref()
            .and_then(|config| config.mode.clone())
            .or_else(|| {
                payload
                    .first_input
                    .as_ref()
                    .and_then(|input| input.mode)
                    .map(|mode| match mode {
                        crate::model::SubmissionMode::Build => "build",
                        crate::model::SubmissionMode::Edit => "edit",
                        crate::model::SubmissionMode::Plan => "plan",
                        crate::model::SubmissionMode::Yolo => "yolo",
                        crate::model::SubmissionMode::Guarded => "guarded",
                    })
                    .map(str::to_string)
            })
            .unwrap_or_else(|| "build".to_string());
        let mode = crate::constants::normalize_collaboration_mode_alias(&raw_mode)
            .map(str::to_string)
            .unwrap_or(raw_mode);
        let plan_enabled = payload
            .config
            .as_ref()
            .and_then(|config| config.plan_enabled)
            .or_else(|| {
                payload
                    .first_input
                    .as_ref()
                    .and_then(|input| input.plan_enabled)
            })
            .or(if mode == "plan" { Some(true) } else { None });
        let model_selection = payload
            .config
            .as_ref()
            .and_then(|config| config.model_selection.clone())
            .or_else(|| {
                payload
                    .first_input
                    .as_ref()
                    .and_then(|input| input.model_selection.clone())
            });
        {
            let config = &mut publisher.projection.snapshot.config;
            config.mode = mode;
            config.plan_enabled = plan_enabled;
            if let Some(selection) = &model_selection {
                config.provider = selection.provider_id.clone();
                config.model = selection.model_id.clone();
                config.thought = selection
                    .options
                    .as_ref()
                    .and_then(|options| options.reasoning_level.clone())
                    .unwrap_or_else(|| "medium".to_string());
                config.model_selection = Some(selection.clone());
            }
            if let Some(requested) = &payload.config {
                if let Some(provider) = &requested.provider {
                    config.provider = provider.clone();
                }
                if let Some(model) = &requested.model {
                    config.model = model.clone();
                }
                if let Some(thought) = &requested.thought {
                    config.thought = thought.clone();
                }
                if let Some(followup) = requested.followup_mode {
                    config.followup_mode = followup;
                }
            }
            recompute_derived(&mut publisher.projection.snapshot);
            publisher.refresh_wire_bounds();
        }
        data.sessions.insert(
            session_id.clone(),
            SessionRuntime {
                workspace_id: workspace_id.clone(),
                parent_session_id: None,
                created_at: now,
                last_activity_at: now,
                last_outcome: None,
                event_serial: 0,
                publisher,
            },
        );
        let first_input = payload.first_input.as_ref();
        let input_ack = if let Some(first_input) = first_input {
            let event = json!({
                "input": first_input.text,
                "turnNumber": 1,
                "inputSource": "real_user",
                "inputOrigin": envelope.input_origin.map(|origin| match origin {
                    InputOrigin::Desktop => "desktop",
                    InputOrigin::Mobile => "mobile",
                }),
                "clientId": envelope.client_id,
                "sourceCommandId": envelope.command_id,
                "mode": payload.config.as_ref().and_then(|config| config.mode.clone()),
                "planEnabled": first_input.plan_enabled,
            });
            let _ = data.ingest_locked(&session_id, "turn_started", None, event, now);
            Some(SessionCreatedInputAck {
                delivery: InputDelivery::StartNow,
                input_id: format!("input-{}", envelope.command_id),
                message_id: Some(format!("message-{}", envelope.command_id)),
            })
        } else {
            None
        };
        // Record the accepted session in the sessions-index.
        data.index_session(&session_id);
        let _ = admission;
        CommandFinal {
            status: Some(CommandAckStatus::Accepted),
            reason_code: None,
            message: None,
            result: Some(CommandResult::CreateSession {
                session_id,
                input: input_ack,
            }),
            memory_enabled: None,
        }
    }

    async fn execute_send_text(
        &self,
        envelope: &crate::command::ParsedCommandEnvelope,
        payload: &SendTextPayload,
        admission: &AdmissionInfo,
        now: i64,
    ) -> CommandFinal {
        self.execute_input(
            envelope,
            &payload.text,
            payload.requested_delivery,
            payload.mode.map(|mode| match mode {
                crate::model::SubmissionMode::Build => "build",
                crate::model::SubmissionMode::Edit => "edit",
                crate::model::SubmissionMode::Plan => "plan",
                crate::model::SubmissionMode::Yolo => "yolo",
                crate::model::SubmissionMode::Guarded => "guarded",
            }),
            payload.plan_enabled,
            "sendText",
            admission,
            now,
        )
        .await
    }

    async fn execute_send_goal(
        &self,
        envelope: &crate::command::ParsedCommandEnvelope,
        payload: &SendGoalCommandPayload,
        admission: &AdmissionInfo,
        now: i64,
    ) -> CommandFinal {
        self.execute_input(
            envelope,
            &payload.text,
            payload
                .model_selection
                .as_ref()
                .map(|_| RequestedDelivery::StartNow),
            None,
            payload.plan_enabled,
            "sendGoalCommand",
            admission,
            now,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn execute_input(
        &self,
        envelope: &crate::command::ParsedCommandEnvelope,
        text: &str,
        requested_delivery: Option<RequestedDelivery>,
        mode: Option<&'static str>,
        plan_enabled: Option<bool>,
        kind: &str,
        admission: &AdmissionInfo,
        now: i64,
    ) -> CommandFinal {
        let Some(session_id) = envelope.session_id.clone() else {
            return reject("proto.sessionNotFound", None);
        };
        let (delivery, routing, running, pinned_intent) = {
            let data = self.data.lock().expect("runtime data lock");
            let Some(session) = data.sessions.get(&session_id) else {
                return reject("proto.sessionNotFound", None);
            };
            let snapshot = &session.publisher.projection.snapshot;
            let delivery = match requested_delivery {
                Some(RequestedDelivery::StartNow) => InputDelivery::StartNow,
                Some(RequestedDelivery::Queue) => InputDelivery::Queue,
                Some(RequestedDelivery::Guide) => InputDelivery::Guide,
                None => match snapshot.input_routing.mode {
                    InputRoutingMode::StartNow => InputDelivery::StartNow,
                    InputRoutingMode::Guide => InputDelivery::Guide,
                    _ => InputDelivery::Queue,
                },
            };
            let running = matches!(snapshot.control.phase, SessionPhase::Running);
            let delivery = if running && delivery == InputDelivery::StartNow {
                InputDelivery::Queue
            } else {
                delivery
            };
            let routing = snapshot.input_routing.clone();
            let queue_item_id = admission.queue_item_id.clone();
            let intent = if delivery == InputDelivery::StartNow {
                None
            } else {
                Some(build_queue_item(
                    &session_id,
                    kind,
                    text,
                    delivery,
                    &envelope.command_id,
                    &queue_item_id,
                    admission,
                    now,
                ))
            };
            (delivery, routing, running, intent)
        };
        let _ = (routing, running);
        let _ = pinned_intent;
        if delivery == InputDelivery::StartNow {
            let mut data = self.data.lock().expect("runtime data lock");
            let has_session = data.sessions.contains_key(&session_id);
            if !has_session {
                return reject("proto.sessionNotFound", None);
            }
            let event = json!({
                "input": text,
                "turnNumber": 1,
                "inputSource": "real_user",
                "inputOrigin": envelope.input_origin.map(|origin| match origin {
                    InputOrigin::Desktop => "desktop",
                    InputOrigin::Mobile => "mobile",
                }),
                "clientId": envelope.client_id,
                "sourceCommandId": envelope.command_id,
                "mode": mode,
                "planEnabled": plan_enabled,
                "inputKind": if kind == "sendGoalCommand" { "sendGoalCommand" } else { "sendText" },
            });
            if data
                .ingest_locked(&session_id, "turn_started", None, event, now)
                .is_err()
            {
                return reject("proto.sessionNotFound", None);
            }
            let result = CommandResult::InputAccepted {
                delivery: InputDelivery::StartNow,
                input_id: format!("input-{}", envelope.command_id),
                message_id: Some(format!("message-{}", envelope.command_id)),
            };
            return accepted_result(result);
        }
        // Queue / guide: pin the full live input intent and append the queue event.
        let queue_item_id = admission.queue_item_id.clone();
        let intent = {
            let item = build_queue_item(
                &session_id,
                kind,
                text,
                delivery,
                &envelope.command_id,
                &queue_item_id,
                admission,
                now,
            );
            item.to_intent()
        };
        {
            let mut data = self.data.lock().expect("runtime data lock");
            let has_session = data.sessions.contains_key(&session_id);
            if !has_session {
                return reject("proto.sessionNotFound", None);
            }
            let event = json!({
                "pendingInputId": queue_item_id,
                "input": text,
                "delivery": match delivery {
                    InputDelivery::Guide => "guide",
                    _ => "queue",
                },
                "intent": {
                    "kind": kind,
                    "text": text,
                    "sourceCommandId": envelope.command_id,
                    "clientId": envelope.client_id,
                    "mode": mode,
                    "planEnabled": plan_enabled,
                    "provenance": {
                        "sourceCommandId": envelope.command_id,
                        "queueItemId": queue_item_id,
                        "clientId": envelope.client_id,
                    },
                },
                "targetTurnId": data.sessions.get(&session_id).map(|session| {
                    session.publisher.projection.current_turn_id.clone().unwrap_or_default()
                }),
            });
            if data
                .ingest_locked(&session_id, "turn_steer_queued", None, event, now)
                .is_err()
            {
                return reject("proto.sessionNotFound", None);
            }
        }
        let ack = CommandAck::accepted(envelope.command_id.clone(), 0);
        self.inbox
            .pin_live_input(&session_id, intent, Some(ack))
            .await;
        accepted_result(CommandResult::InputDisposition { delivery })
    }

    async fn execute_stop(
        &self,
        envelope: &crate::command::ParsedCommandEnvelope,
        now: i64,
    ) -> CommandFinal {
        let Some(session_id) = envelope.session_id.as_deref() else {
            return reject("proto.sessionNotFound", None);
        };
        let running = {
            let data = self.data.lock().expect("runtime data lock");
            match data.sessions.get(session_id) {
                Some(session) => matches!(
                    session.publisher.projection.snapshot.control.phase,
                    SessionPhase::Running
                ),
                None => return reject("proto.sessionNotFound", None),
            }
        };
        if !running {
            return accepted_result(CommandResult::InputDisposition {
                delivery: InputDelivery::StartNow,
            });
        }
        self.execute_simple_event(
            envelope,
            "turn_complete",
            json!({ "resultType": "cancelled", "response": "", "tokenCount": 0, "toolCallCount": 0, "duration": 0 }),
            None,
            now,
        )
        .await
    }

    async fn execute_compact(
        &self,
        envelope: &crate::command::ParsedCommandEnvelope,
        now: i64,
    ) -> CommandFinal {
        let Some(session_id) = envelope.session_id.clone() else {
            return reject("proto.sessionNotFound", None);
        };
        let operation_id = format!("compact-{}", envelope.command_id);
        if self
            .simple_event(
                &session_id,
                "compact_started",
                json!({ "operationId": operation_id, "trigger": "manual", "status": "started" }),
                now,
            )
            .is_err()
        {
            return reject("proto.sessionNotFound", None);
        }
        if self
            .simple_event(
                &session_id,
                "compact_completed",
                json!({ "operationId": operation_id, "trigger": "manual", "status": "completed" }),
                now,
            )
            .is_err()
        {
            return reject("proto.sessionNotFound", None);
        }
        CommandFinal::accepted()
    }

    async fn execute_simple_event(
        &self,
        envelope: &crate::command::ParsedCommandEnvelope,
        event_type: &str,
        payload: Value,
        result: Option<CommandResult>,
        now: i64,
    ) -> CommandFinal {
        let Some(session_id) = envelope.session_id.clone() else {
            return reject("proto.sessionNotFound", None);
        };
        if self
            .simple_event(&session_id, event_type, payload, now)
            .is_err()
        {
            return reject("proto.sessionNotFound", None);
        }
        match result {
            Some(result) => accepted_result(result),
            None => CommandFinal::accepted(),
        }
    }

    fn simple_event(
        &self,
        session_id: &str,
        event_type: &str,
        payload: Value,
        now: i64,
    ) -> Result<(), RuntimeError> {
        let mut data = self.data.lock().expect("runtime data lock");
        data.ingest_locked(session_id, event_type, None, payload, now)
            .map(|_| ())
    }

    async fn execute_switch_model(
        &self,
        envelope: &crate::command::ParsedCommandEnvelope,
        payload: &crate::command::SwitchModelConfigPayload,
        now: i64,
    ) -> CommandFinal {
        let Some(session_id) = envelope.session_id.as_deref() else {
            return reject("proto.sessionNotFound", None);
        };
        let mut data = self.data.lock().expect("runtime data lock");
        let Some(session) = data.sessions.get(session_id) else {
            return reject("proto.sessionNotFound", None);
        };
        let mut config = session.publisher.get_snapshot().config.clone();
        config.provider = payload.provider.clone();
        config.model = payload.model.clone();
        config.thought = payload.thought.clone();
        config.model_selection = Some(ModelSelection {
            provider_id: payload.provider.clone(),
            model_id: payload.model.clone(),
            options: if payload.thought.is_empty() {
                None
            } else {
                Some(crate::model::ModelSelectionOptions {
                    reasoning_level: Some(payload.thought.clone()),
                })
            },
        });
        if data
            .patch_locked(
                session_id,
                StatePatch {
                    config: Some(config),
                    ..StatePatch::default()
                },
                now,
            )
            .is_err()
        {
            return reject("proto.sessionNotFound", None);
        }
        CommandFinal::accepted()
    }

    async fn execute_goal_status(
        &self,
        envelope: &crate::command::ParsedCommandEnvelope,
        status: GoalStatus,
    ) -> CommandFinal {
        let Some(session_id) = envelope.session_id.as_deref() else {
            return reject("proto.sessionNotFound", None);
        };
        let mut data = self.data.lock().expect("runtime data lock");
        let Some(session) = data.sessions.get(session_id) else {
            return reject("proto.sessionNotFound", None);
        };
        if let Some(goal) = &session.publisher.get_snapshot().goal {
            let mut goal = goal.clone();
            goal.status = status;
            if data
                .patch_locked(
                    session_id,
                    StatePatch {
                        goal: Some(Some(goal)),
                        ..StatePatch::default()
                    },
                    runtime_now_ms(),
                )
                .is_err()
            {
                return reject("proto.sessionNotFound", None);
            }
            CommandFinal::accepted()
        } else {
            reject("proto.noGoal", None)
        }
    }

    async fn execute_resolve_interaction(
        &self,
        envelope: &crate::command::ParsedCommandEnvelope,
        payload: &ResolveInteractionPayload,
    ) -> CommandFinal {
        let Some(session_id) = envelope.session_id.as_deref() else {
            return reject("proto.sessionNotFound", None);
        };
        let mut data = self.data.lock().expect("runtime data lock");
        let Some(session) = data.sessions.get(session_id) else {
            return reject("proto.sessionNotFound", None);
        };
        let interaction = session
            .publisher
            .get_snapshot()
            .pending_interactions
            .iter()
            .find(|item| item.interaction_id == payload.interaction_id)
            .cloned();
        let Some(interaction) = interaction else {
            return reject("proto.interactionNotFound", None);
        };
        let option_id = payload.answer.option_id.clone();
        let tool_call_id = interaction.payload.tool_call_id().map(str::to_string);
        if matches!(interaction.kind, InteractionKind::Permission) {
            if let Some(tool_call_id) = &tool_call_id {
                let event_type = if matches!(
                    payload.answer.action,
                    Some(crate::command::ResolveInteractionAction::Decline)
                        | Some(crate::command::ResolveInteractionAction::Cancel)
                ) || option_id.as_deref() == Some("deny")
                {
                    "permission_denied"
                } else {
                    "permission_resolved"
                };
                let _ = data.ingest_locked(
                    session_id,
                    event_type,
                    None,
                    json!({
                        "toolCallId": tool_call_id,
                        "toolName": match &interaction.payload {
                            crate::snapshot::InteractionPayload::Permission(p) => p.tool_name.clone(),
                            _ => String::new(),
                        },
                        "decision": if event_type == "permission_denied" { "deny" } else { "allow" },
                    }),
                    runtime_now_ms(),
                );
            }
        } else {
            let pending: Vec<_> = session
                .publisher
                .get_snapshot()
                .pending_interactions
                .iter()
                .filter(|item| item.interaction_id != payload.interaction_id)
                .cloned()
                .collect();
            let _ = data.patch_locked(
                session_id,
                StatePatch {
                    pending_interactions: Some(pending),
                    ..StatePatch::default()
                },
                runtime_now_ms(),
            );
        }
        CommandFinal {
            status: Some(CommandAckStatus::Accepted),
            reason_code: None,
            message: None,
            result: Some(CommandResult::ResolveInteraction {
                resolved_by: ResolvedBy {
                    client_id: envelope.client_id.clone(),
                    option_id,
                },
            }),
            memory_enabled: None,
        }
    }

    async fn execute_queue_edit_lock(
        &self,
        envelope: &crate::command::ParsedCommandEnvelope,
        queue_item_id: &str,
        lock: Option<(String, String)>,
        now: i64,
    ) -> CommandFinal {
        let Some(session_id) = envelope.session_id.as_deref() else {
            return reject("proto.sessionNotFound", None);
        };
        let edit_lock = lock.map(|(editor_id, client_id)| {
            json!({
                "editorId": editor_id,
                "clientId": client_id,
                "inputOrigin": envelope.input_origin.map(|origin| match origin {
                    InputOrigin::Desktop => "desktop",
                    InputOrigin::Mobile => "mobile",
                }),
            })
        });
        let mut data = self.data.lock().expect("runtime data lock");
        if !data
            .sessions
            .get(session_id)
            .map(|session| {
                session
                    .publisher
                    .get_snapshot()
                    .queue
                    .items
                    .iter()
                    .any(|item| item.queue_item_id == queue_item_id)
            })
            .unwrap_or(false)
        {
            return reject("proto.queueItemNotFound", None);
        }
        let target_turn = data
            .sessions
            .get(session_id)
            .and_then(|session| session.publisher.projection.current_turn_id.clone())
            .unwrap_or_default();
        if data
            .ingest_locked(
                session_id,
                "turn_steer_edit_lock_changed",
                None,
                json!({
                    "pendingInputId": queue_item_id,
                    "targetTurnId": target_turn,
                    "editLock": edit_lock,
                }),
                now,
            )
            .is_err()
        {
            return reject("proto.sessionNotFound", None);
        }
        CommandFinal::accepted()
    }

    async fn execute_edit_queue_item(
        &self,
        envelope: &crate::command::ParsedCommandEnvelope,
        payload: &EditQueueItemPayload,
        now: i64,
    ) -> CommandFinal {
        let Some(session_id) = envelope.session_id.as_deref() else {
            return reject("proto.sessionNotFound", None);
        };
        let mut data = self.data.lock().expect("runtime data lock");
        let Some(session) = data.sessions.get(session_id) else {
            return reject("proto.sessionNotFound", None);
        };
        let mut queue = session.publisher.get_snapshot().queue.clone();
        let Some(item) = queue
            .items
            .iter_mut()
            .find(|item| item.queue_item_id == payload.queue_item_id)
        else {
            return reject("proto.queueItemNotFound", None);
        };
        if payload.editor_id.is_some() {
            let allowed = item
                .edit_lock
                .as_ref()
                .map(|lock| Some(&lock.editor_id) == payload.editor_id.as_ref())
                .unwrap_or(false);
            if !allowed {
                return reject("proto.queueItemEditLocked", None);
            }
        }
        item.text = payload.new_text.clone();
        if let Some(attachments) = &payload.attachments {
            item.attachments = attachments.clone();
        }
        if let Some(model_selection) = &payload.model_selection {
            item.model_selection = Some(model_selection.clone());
        }
        if let Some(mode) = payload.mode {
            item.mode = Some(mode);
        }
        if let Some(plan_enabled) = payload.plan_enabled {
            item.plan_enabled = Some(plan_enabled);
        }
        if data
            .patch_locked(
                session_id,
                StatePatch {
                    queue: Some(queue),
                    ..StatePatch::default()
                },
                now,
            )
            .is_err()
        {
            return reject("proto.sessionNotFound", None);
        }
        CommandFinal::accepted()
    }

    async fn execute_delete_queue_item(
        &self,
        envelope: &crate::command::ParsedCommandEnvelope,
        queue_item_id: &str,
    ) -> CommandFinal {
        let Some(session_id) = envelope.session_id.clone() else {
            return reject("proto.sessionNotFound", None);
        };
        let exists = {
            let data = self.data.lock().expect("runtime data lock");
            data.sessions
                .get(&session_id)
                .map(|session| {
                    session
                        .publisher
                        .get_snapshot()
                        .queue
                        .items
                        .iter()
                        .any(|item| item.queue_item_id == queue_item_id)
                })
                .unwrap_or(false)
        };
        if !exists {
            return reject("proto.queueItemNotFound", None);
        }
        let locked = {
            let data = self.data.lock().expect("runtime data lock");
            data.sessions
                .get(&session_id)
                .and_then(|session| {
                    session
                        .publisher
                        .get_snapshot()
                        .queue
                        .items
                        .iter()
                        .find(|item| item.queue_item_id == queue_item_id)
                })
                .map(|item| item.edit_lock.is_some())
                .unwrap_or(false)
        };
        if locked {
            return reject("guard.queueItemEditLocked", None);
        }
        if self
            .simple_event(
                &session_id,
                "turn_steer_discarded",
                json!({ "pendingInputIds": [queue_item_id], "targetTurnId": "" }),
                runtime_now_ms(),
            )
            .is_err()
        {
            return reject("proto.sessionNotFound", None);
        }
        self.inbox
            .release_live_input(
                CommandKey {
                    session_id: Some(session_id),
                    command_id: queue_item_id
                        .strip_prefix("queue_")
                        .unwrap_or(queue_item_id)
                        .to_string(),
                },
                None,
            )
            .await;
        CommandFinal::accepted()
    }

    async fn execute_reorder_queue(
        &self,
        envelope: &crate::command::ParsedCommandEnvelope,
        payload: &crate::command::ReorderQueueItemPayload,
    ) -> CommandFinal {
        let Some(session_id) = envelope.session_id.as_deref() else {
            return reject("proto.sessionNotFound", None);
        };
        let mut data = self.data.lock().expect("runtime data lock");
        let Some(session) = data.sessions.get(session_id) else {
            return reject("proto.sessionNotFound", None);
        };
        let mut ids: Vec<String> = session
            .publisher
            .get_snapshot()
            .queue
            .items
            .iter()
            .map(|item| item.queue_item_id.clone())
            .collect();
        let Some(from) = ids.iter().position(|id| id == &payload.queue_item_id) else {
            return reject("proto.queueItemNotFound", None);
        };
        let moved = ids.remove(from);
        let insert_at = match &payload.before_queue_item_id {
            Some(before) => match ids.iter().position(|id| id == before) {
                Some(index) => index,
                None => return reject("proto.queueItemNotFound", None),
            },
            None => ids.len(),
        };
        ids.insert(insert_at, moved);
        let target_turn = data
            .sessions
            .get(session_id)
            .and_then(|session| session.publisher.projection.current_turn_id.clone())
            .unwrap_or_default();
        if data
            .ingest_locked(
                session_id,
                "turn_steer_reordered",
                None,
                json!({ "orderedPendingInputIds": ids, "targetTurnId": target_turn }),
                runtime_now_ms(),
            )
            .is_err()
        {
            return reject("proto.sessionNotFound", None);
        }
        CommandFinal::accepted()
    }

    async fn execute_send_queued_now(
        &self,
        envelope: &crate::command::ParsedCommandEnvelope,
        queue_item_id: &str,
        now: i64,
    ) -> CommandFinal {
        let Some(session_id) = envelope.session_id.clone() else {
            return reject("proto.sessionNotFound", None);
        };
        // Keep the std mutex strictly inside a synchronous closure (no guard across await).
        let prepared: Result<String, (&str, Option<&str>)> = (|| {
            let mut data = self.data.lock().expect("runtime data lock");
            let Some(session) = data.sessions.get(&session_id) else {
                return Err(("proto.sessionNotFound", None));
            };
            let snapshot = session.publisher.get_snapshot();
            let running = matches!(snapshot.control.phase, SessionPhase::Running);
            if !running {
                return Err(("proto.sendQueuedNowRequiresRunning", None));
            }
            let Some(item) = snapshot
                .queue
                .items
                .iter()
                .find(|item| item.queue_item_id == queue_item_id)
                .cloned()
            else {
                return Err(("proto.queueItemNotFound", None));
            };
            // Promotion: abort the active turn, drop the queued item, then start a fresh turn
            // carrying the full queued item intent (text, sourceCommandId, clientId, mode).
            let cancel_payload = json!({
                "resultType": "cancelled",
                "response": "",
                "tokenCount": 0,
                "toolCallCount": 0,
                "duration": 0,
                "preserveQueueAutoDrainOnCancel": true,
            });
            if data
                .ingest_locked(&session_id, "turn_complete", None, cancel_payload, now)
                .is_err()
            {
                return Err(("proto.sessionNotFound", None));
            }
            let discard_payload = json!({
                "pendingInputIds": [queue_item_id],
                "targetTurnId": "",
            });
            if data
                .ingest_locked(
                    &session_id,
                    "turn_steer_discarded",
                    None,
                    discard_payload,
                    now,
                )
                .is_err()
            {
                return Err(("proto.sessionNotFound", None));
            }
            let input_kind = match item.kind {
                crate::snapshot::InputIntentKind::SendGoalCommand => "sendGoalCommand",
                crate::snapshot::InputIntentKind::Compact => "compact",
                crate::snapshot::InputIntentKind::SendText => "sendText",
            };
            let client_id = if item.client_id.is_empty() {
                envelope.client_id.clone()
            } else {
                item.client_id.clone()
            };
            let started_payload = json!({
                "input": item.text,
                "inputKind": input_kind,
                "turnNumber": 1,
                "inputSource": if input_kind == "sendGoalCommand" { "goal_command" } else { "real_user" },
                "clientId": client_id,
                "sourceCommandId": item.source_command_id,
                "mode": item.mode.map(submission_mode_str),
                "planEnabled": item.plan_enabled,
            });
            if data
                .ingest_locked(&session_id, "turn_started", None, started_payload, now)
                .is_err()
            {
                return Err(("proto.sessionNotFound", None));
            }
            Ok(item.source_command_id.clone())
        })();
        let source_command_id = match prepared {
            Ok(source_command_id) => source_command_id,
            Err((reason_code, message)) => return reject(reason_code, message),
        };
        // The promoted queue item leaves live-input state; its final command state stays queryable.
        self.inbox
            .release_live_input(
                CommandKey {
                    session_id: Some(session_id),
                    command_id: source_command_id,
                },
                None,
            )
            .await;
        accepted_result(CommandResult::InputAccepted {
            delivery: InputDelivery::StartNow,
            input_id: format!("input-{}", envelope.command_id),
            message_id: Some(format!("message-{}", envelope.command_id)),
        })
    }

    async fn execute_apply_queue_config(
        &self,
        envelope: &crate::command::ParsedCommandEnvelope,
        payload: &crate::command::ApplyQueueItemsConfigPayload,
    ) -> CommandFinal {
        let Some(session_id) = envelope.session_id.as_deref() else {
            return reject("proto.sessionNotFound", None);
        };
        let mut data = self.data.lock().expect("runtime data lock");
        let Some(session) = data.sessions.get(session_id) else {
            return reject("proto.sessionNotFound", None);
        };
        let mut queue = session.publisher.get_snapshot().queue.clone();
        let mut touched = false;
        for item in &mut queue.items {
            if payload.queue_item_ids.contains(&item.queue_item_id) {
                touched = true;
                if let Some(model_selection) = &payload.model_selection {
                    item.model_selection = Some(model_selection.clone());
                }
                if let Some(mode) = payload.mode {
                    item.mode = Some(mode);
                }
            }
        }
        if !touched {
            return reject("proto.queueItemNotFound", None);
        }
        if data
            .patch_locked(
                session_id,
                StatePatch {
                    queue: Some(queue),
                    ..StatePatch::default()
                },
                runtime_now_ms(),
            )
            .is_err()
        {
            return reject("proto.sessionNotFound", None);
        }
        CommandFinal::accepted()
    }

    async fn execute_cancel_background(
        &self,
        envelope: &crate::command::ParsedCommandEnvelope,
        payload: &CancelBackgroundWorkPayload,
        now: i64,
    ) -> CommandFinal {
        let Some(session_id) = envelope.session_id.as_deref() else {
            return reject("proto.sessionNotFound", None);
        };
        let mut data = self.data.lock().expect("runtime data lock");
        let Some(session) = data.sessions.get(session_id) else {
            return reject("proto.sessionNotFound", None);
        };
        let Some(work) = session
            .publisher
            .get_snapshot()
            .background_works
            .iter()
            .find(|work| work.work_id == payload.work_id)
            .cloned()
        else {
            return reject("proto.backgroundWorkNotFound", None);
        };
        if work.cancellable == Some(false) {
            return reject(
                &crate::command::background_work_cancel_rejected_reason("notCancellable"),
                None,
            );
        }
        if data
            .ingest_locked(
                session_id,
                "background_task_completed",
                None,
                json!({ "taskId": work.work_id, "taskKind": "bash", "status": "cancelled" }),
                now,
            )
            .is_err()
        {
            return reject("proto.sessionNotFound", None);
        }
        CommandFinal::accepted()
    }

    async fn execute_resume_workflow(
        &self,
        envelope: &crate::command::ParsedCommandEnvelope,
        payload: &ResumeWorkflowRunPayload,
        now: i64,
    ) -> CommandFinal {
        let work_id = payload.work_id.clone();
        let name = payload.name.clone().unwrap_or_else(|| work_id.clone());
        let result = self
            .execute_start_saved_workflow(
                envelope,
                &StartSavedWorkflowPayload {
                    name,
                    scope: Some(SavedWorkflowScope::Project),
                    args: None,
                },
                now,
            )
            .await;
        let reason_code = result.reason_code.clone();
        let message = result.message.clone();
        match result.result {
            Some(CommandResult::StartSavedWorkflow {
                run_id,
                tool_call_id,
            }) => CommandFinal {
                status: Some(CommandAckStatus::Accepted),
                result: Some(CommandResult::StartSavedWorkflow {
                    run_id,
                    tool_call_id,
                }),
                ..CommandFinal::default()
            },
            _ => CommandFinal {
                status: Some(CommandAckStatus::Rejected),
                reason_code,
                message,
                result: None,
                ..CommandFinal::default()
            },
        }
    }

    async fn execute_start_saved_workflow(
        &self,
        envelope: &crate::command::ParsedCommandEnvelope,
        payload: &StartSavedWorkflowPayload,
        now: i64,
    ) -> CommandFinal {
        let Some(session_id) = envelope.session_id.clone() else {
            return reject("proto.sessionNotFound", None);
        };
        if payload.name.is_empty() {
            return rejected_workflow(
                WorkflowRunSettingsRejectionReason::ScriptMissing,
                "saved workflow name is empty",
            );
        }
        let run_id = format!("run-{}", envelope.command_id);
        let tool_call_id = format!("workflow-tool-{}", envelope.command_id);
        let mut data = self.data.lock().expect("runtime data lock");
        let Some(session) = data.sessions.get(&session_id) else {
            return reject("proto.sessionNotFound", None);
        };
        let mut runs = session
            .publisher
            .get_snapshot()
            .workflow_runs
            .clone()
            .unwrap_or_else(crate::snapshot::workflow_runs::WorkflowRunsState::empty);
        runs.revision += 1;
        let run = crate::snapshot::workflow_runs::WorkflowRunState {
            run_id: run_id.clone(),
            tool_call_id: Some(tool_call_id.clone()),
            status: crate::snapshot::workflow_runs::WorkflowRunStatus::Running,
            stop_reason: None,
            resumed_from: None,
            superseded_by: None,
            usage: crate::snapshot::workflow_runs::WorkflowRunUsage {
                spent_tokens: 0,
                nodes_used: 0,
                nodes_unlisted: None,
                nodes_unlisted_settled: None,
            },
            error: None,
            resumable: None,
            result_preview: None,
            actors: Vec::new(),
            nodes: Vec::new(),
            reports: None,
            pending_questions: None,
            concurrency: None,
            concurrency_ceiling: None,
            subagent_model: None,
            artifacts: None,
            phases: None,
            current_phase: None,
            phase_names: None,
            phase_alongside: None,
            phase_holes: None,
            holes: None,
            unlisted_by_phase: None,
            truncated: None,
            last_event_sequence: 1,
        };
        runs.runs.push(run);
        if data
            .patch_locked(
                &session_id,
                StatePatch {
                    workflow_runs: Some(runs),
                    ..StatePatch::default()
                },
                now,
            )
            .is_err()
        {
            return reject("proto.sessionNotFound", None);
        }
        CommandFinal {
            status: Some(CommandAckStatus::Accepted),
            reason_code: None,
            message: None,
            result: Some(CommandResult::StartSavedWorkflow {
                run_id,
                tool_call_id,
            }),
            memory_enabled: None,
        }
    }

    async fn execute_amend_workflow(
        &self,
        envelope: &crate::command::ParsedCommandEnvelope,
        payload: &AmendWorkflowRunSettingsPayload,
    ) -> CommandFinal {
        let Some(session_id) = envelope.session_id.as_deref() else {
            return reject("proto.sessionNotFound", None);
        };
        let mut data = self.data.lock().expect("runtime data lock");
        let Some(session) = data.sessions.get(session_id) else {
            return reject("proto.sessionNotFound", None);
        };
        let Some(mut runs) = session.publisher.get_snapshot().workflow_runs.clone() else {
            return rejected_workflow(
                WorkflowRunSettingsRejectionReason::NotFound,
                "no workflow runs",
            );
        };
        let Some(run) = runs
            .runs
            .iter_mut()
            .find(|run| run.run_id == payload.work_id)
        else {
            return rejected_workflow(
                WorkflowRunSettingsRejectionReason::NotFound,
                "workflow run not found",
            );
        };
        let mut changed = false;
        if let Some(model) = &payload.subagent_model {
            if run.subagent_model == *model {
                return rejected_workflow(
                    WorkflowRunSettingsRejectionReason::Unchanged,
                    "subagentModel unchanged",
                );
            }
            run.subagent_model = model.clone();
            changed = true;
        }
        if let Some(limit) = payload.max_concurrency {
            if run.concurrency_ceiling == limit {
                return rejected_workflow(
                    WorkflowRunSettingsRejectionReason::Unchanged,
                    "maxConcurrency unchanged",
                );
            }
            run.concurrency_ceiling = limit;
            changed = true;
        }
        if !changed {
            return rejected_workflow(
                WorkflowRunSettingsRejectionReason::Unchanged,
                "no settings supplied",
            );
        }
        runs.revision += 1;
        let tool_call_id = run.tool_call_id.clone().unwrap_or_default();
        if data
            .patch_locked(
                session_id,
                StatePatch {
                    workflow_runs: Some(runs),
                    ..StatePatch::default()
                },
                runtime_now_ms(),
            )
            .is_err()
        {
            return reject("proto.sessionNotFound", None);
        }
        CommandFinal {
            status: Some(CommandAckStatus::Accepted),
            reason_code: None,
            message: None,
            result: Some(CommandResult::AmendWorkflowRunSettings {
                run_id: payload.work_id.clone(),
                tool_call_id,
                superseded_run_id: None,
            }),
            memory_enabled: None,
        }
    }

    async fn execute_apply_file_rewind(
        &self,
        envelope: &crate::command::ParsedCommandEnvelope,
        payload: &ApplyFileRewindPayload,
    ) -> CommandFinal {
        let Some(session_id) = envelope.session_id.as_deref() else {
            return reject("proto.sessionNotFound", None);
        };
        let data = self.data.lock().expect("runtime data lock");
        let Some(session) = data.sessions.get(session_id) else {
            return reject("proto.sessionNotFound", None);
        };
        let target_row = session
            .publisher
            .projection
            .snapshot
            .rows
            .window
            .iter()
            .find(|row| row.row_id() == payload.target.row_id);
        let Some(row) = target_row else {
            return reject("proto.staleRowTarget", None);
        };
        let entity_matches = row_entity_id(row)
            .map(|entity| entity == payload.target.entity_id)
            .unwrap_or(false);
        if !entity_matches {
            return reject("proto.staleRowTarget", None);
        }
        let preview = FileRewindPreviewResult {
            can_apply: true,
            ignored_files: Vec::new(),
            safe_files: Vec::new(),
            unsafe_files: Vec::new(),
        };
        CommandFinal {
            status: Some(CommandAckStatus::Accepted),
            reason_code: None,
            message: None,
            result: Some(CommandResult::ApplyFileRewind {
                applied: true,
                preview,
                response: "rewound".to_string(),
            }),
            memory_enabled: None,
        }
    }

    async fn execute_fork_assistant(
        &self,
        envelope: &crate::command::ParsedCommandEnvelope,
        payload: &ForkAssistantPayload,
        now: i64,
    ) -> CommandFinal {
        let Some(session_id) = envelope.session_id.as_deref() else {
            return reject("proto.sessionNotFound", None);
        };
        let (workspace_id, parent_created_at) = {
            let data = self.data.lock().expect("runtime data lock");
            let Some(session) = data.sessions.get(session_id) else {
                return reject("proto.sessionNotFound", None);
            };
            let row_ok = session
                .publisher
                .projection
                .snapshot
                .rows
                .window
                .iter()
                .any(|row| row.row_id() == payload.target.row_id);
            if !row_ok {
                return reject("proto.staleRowTarget", None);
            }
            (session.workspace_id.clone(), session.created_at)
        };
        let _ = parent_created_at;
        let mut data = self.data.lock().expect("runtime data lock");
        data.next_session_serial += 1;
        let child_session_id = payload
            .target_cwd
            .as_ref()
            .map(|target| target.child_session_id.clone())
            .unwrap_or_else(|| format!("session-fork-{}", data.next_session_serial));
        if data.sessions.contains_key(&child_session_id) {
            return reject("proto.sessionAlreadyExists", None);
        }
        let log_epoch = format!("g1-{child_session_id}");
        let mut publisher = ConversationTopicPublisher::new(
            &child_session_id,
            &log_epoch,
            ConversationPublisherOptions::default(),
        );
        if let Some(parent) = data.sessions.get(session_id) {
            let snapshot = &parent.publisher.projection.snapshot;
            let mut child_snapshot =
                create_initial_conversation_snapshot(&child_session_id, &log_epoch);
            child_snapshot.config = snapshot.config.clone();
            child_snapshot.meta = snapshot.meta.clone();
            child_snapshot.usage = snapshot.usage.clone();
            recompute_derived(&mut child_snapshot);
            publisher = ConversationTopicPublisher::with_projection(
                &child_session_id,
                &log_epoch,
                ConversationProjection::new(child_snapshot),
                ConversationPublisherOptions::default(),
            );
        }
        data.sessions.insert(
            child_session_id.clone(),
            SessionRuntime {
                workspace_id,
                parent_session_id: Some(session_id.to_string()),
                created_at: now,
                last_activity_at: now,
                last_outcome: None,
                event_serial: 0,
                publisher,
            },
        );
        data.index_session(&child_session_id);
        CommandFinal {
            status: Some(CommandAckStatus::Accepted),
            reason_code: None,
            message: None,
            result: Some(CommandResult::ForkAssistant {
                session_id: child_session_id,
                input: None,
            }),
            memory_enabled: None,
        }
    }

    async fn execute_edit_user_query(
        &self,
        envelope: &crate::command::ParsedCommandEnvelope,
        payload: &EditUserQueryPayload,
        now: i64,
    ) -> CommandFinal {
        let Some(session_id) = envelope.session_id.clone() else {
            return reject("proto.sessionNotFound", None);
        };
        {
            let data = self.data.lock().expect("runtime data lock");
            let Some(session) = data.sessions.get(&session_id) else {
                return reject("proto.sessionNotFound", None);
            };
            let target = session
                .publisher
                .projection
                .snapshot
                .rows
                .window
                .iter()
                .find(|row| row.row_id() == payload.target.row_id);
            let Some(target) = target else {
                return reject("proto.staleRowTarget", None);
            };
            if !matches!(target, ConversationRow::UserInput(_)) {
                return reject("proto.editTargetNotUserInput", None);
            }
        }
        let reason = match payload.replacement_kind {
            Some(crate::command::ReplacementInputKind::CreateSelectionSideSession) => {
                Some("replacementKindUnsupported")
            }
            _ => None,
        };
        if let Some(reason) = reason {
            return CommandFinal {
                status: Some(CommandAckStatus::Accepted),
                reason_code: None,
                message: None,
                result: Some(CommandResult::EditUserQuery {
                    disposition: EditUserQueryDisposition::Blocked,
                    session_id,
                    replacement_kind: payload.replacement_kind,
                    reason_code: Some(reason.to_string()),
                    preview: None,
                }),
                memory_enabled: None,
            };
        }
        if let Err(error) = self.simple_event(
            &session_id,
            "turn_started",
            json!({
                "input": payload.new_text,
                "turnNumber": 1,
                "inputSource": "synthetic",
                "clientId": envelope.client_id,
            }),
            now,
        ) {
            let _ = error;
            return reject("proto.sessionNotFound", None);
        }
        CommandFinal {
            status: Some(CommandAckStatus::Accepted),
            reason_code: None,
            message: None,
            result: Some(CommandResult::EditUserQuery {
                disposition: EditUserQueryDisposition::Rewind,
                session_id,
                replacement_kind: payload.replacement_kind,
                reason_code: None,
                preview: None,
            }),
            memory_enabled: None,
        }
    }

    async fn execute_delete_session(
        &self,
        envelope: &crate::command::ParsedCommandEnvelope,
    ) -> CommandFinal {
        let Some(session_id) = envelope.session_id.clone() else {
            return reject("proto.sessionNotFound", None);
        };
        let mut data = self.data.lock().expect("runtime data lock");
        let Some(session) = data.sessions.remove(&session_id) else {
            return reject("proto.sessionNotFound", None);
        };
        if let Some(workspace) = data.workspaces.get_mut(&session.workspace_id) {
            workspace.index.remove_session(&session_id);
        }
        CommandFinal::accepted()
    }

    // ── topics ──

    pub async fn subscribe_conversation_reserved(
        &self,
        request: ConversationSubscribeRequest,
    ) -> Result<ConversationSubscribeResult, RuntimeError> {
        let mut data = self.data.lock().expect("runtime data lock");
        let session = data
            .sessions
            .get_mut(&request.session_id)
            .ok_or_else(|| RuntimeError::SessionNotFound(request.session_id.clone()))?;
        let params = ConversationSubscribeParams {
            connection_id: request.connection_id,
            delivery_profile: Some(request.profile),
            workflow_run_deltas: request.workflow_run_deltas,
            plugin_discovery_ui: request.plugin_discovery_ui,
            base: request.base,
        };
        Ok(session.publisher.subscribe_reserved(params))
    }

    pub async fn subscribe_conversation(
        &self,
        request: ConversationSubscribeRequest,
    ) -> Result<ConversationSubscribeResult, RuntimeError> {
        let mut data = self.data.lock().expect("runtime data lock");
        let session = data
            .sessions
            .get_mut(&request.session_id)
            .ok_or_else(|| RuntimeError::SessionNotFound(request.session_id.clone()))?;
        let params = ConversationSubscribeParams {
            connection_id: request.connection_id,
            delivery_profile: Some(request.profile),
            workflow_run_deltas: request.workflow_run_deltas,
            plugin_discovery_ui: request.plugin_discovery_ui,
            base: request.base,
        };
        Ok(session.publisher.subscribe(params))
    }

    pub async fn subscribe_topic(
        &self,
        params: &V4ConversationSubscribeParams,
    ) -> Result<RuntimeSubscribeResult, RuntimeError> {
        if let Some(session_id) = parse_conversation_topic(&params.topic) {
            let request = ConversationSubscribeRequest::from_v4_params(params)
                .ok_or_else(|| RuntimeError::UnknownTopic(params.topic.clone()))?;
            let _ = session_id;
            return self
                .subscribe_conversation(request)
                .await
                .map(RuntimeSubscribeResult::Conversation);
        }
        if let Some(workspace_id) = parse_sessions_index_topic(&params.topic) {
            let workspace_id = workspace_id.to_string();
            let base = params.base.clone();
            let connection_id = params.connection_id.clone();
            let mut data = self.data.lock().expect("runtime data lock");
            let workspace = data
                .workspaces
                .get_mut(&workspace_id)
                .ok_or_else(|| RuntimeError::WorkspaceNotFound(workspace_id.clone()))?;
            return Ok(RuntimeSubscribeResult::SessionsIndex(
                workspace.index.subscribe(&connection_id, base),
            ));
        }
        if let Some(workspace_id) = parse_workspace_config_topic(&params.topic) {
            let workspace_id = workspace_id.to_string();
            let base = params.base.clone();
            let connection_id = params.connection_id.clone();
            let mut data = self.data.lock().expect("runtime data lock");
            let workspace = data
                .workspaces
                .get_mut(&workspace_id)
                .ok_or_else(|| RuntimeError::WorkspaceNotFound(workspace_id.clone()))?;
            return Ok(RuntimeSubscribeResult::WorkspaceConfig(
                workspace.config.subscribe(&connection_id, base),
            ));
        }
        Err(RuntimeError::UnknownTopic(params.topic.clone()))
    }

    pub fn publish_workspace_config(
        &self,
        workspace_id: &str,
        state: WorkspaceConfigState,
    ) -> Result<bool, RuntimeError> {
        let mut data = self.data.lock().expect("runtime data lock");
        let workspace = data
            .workspaces
            .get_mut(workspace_id)
            .ok_or_else(|| RuntimeError::WorkspaceNotFound(workspace_id.to_string()))?;
        Ok(workspace.config.publish(state))
    }

    pub fn flush(&self, subscription_id: &str) -> Option<RuntimeFrame> {
        let mut data = self.data.lock().expect("runtime data lock");
        for session in data.sessions.values_mut() {
            if session.publisher.has_subscription(subscription_id, None) {
                return session
                    .publisher
                    .flush(subscription_id)
                    .map(RuntimeFrame::Conversation);
            }
        }
        for workspace in data.workspaces.values_mut() {
            if workspace.index.has_subscription(subscription_id, None) {
                return workspace
                    .index
                    .flush(subscription_id)
                    .map(RuntimeFrame::SessionsIndex);
            }
            if workspace.config.has_subscription(subscription_id, None) {
                return workspace
                    .config
                    .flush(subscription_id)
                    .map(RuntimeFrame::WorkspaceConfig);
            }
        }
        None
    }

    pub fn commit_conversation_reservation(
        &self,
        session_id: &str,
        reservation: &ConversationReservation,
    ) -> Result<bool, RuntimeError> {
        let mut data = self.data.lock().expect("runtime data lock");
        let session = data
            .sessions
            .get_mut(session_id)
            .ok_or_else(|| RuntimeError::SessionNotFound(session_id.to_string()))?;
        Ok(session.publisher.commit_reservation(reservation))
    }

    pub fn resync_conversation(
        &self,
        session_id: &str,
        subscription_id: &str,
        request: ConversationResyncRequest,
    ) -> Result<Option<ConversationSubscribeResult>, RuntimeError> {
        let mut data = self.data.lock().expect("runtime data lock");
        let session = data
            .sessions
            .get_mut(session_id)
            .ok_or_else(|| RuntimeError::SessionNotFound(session_id.to_string()))?;
        Ok(session.publisher.resync_reserved(subscription_id, request))
    }

    pub fn resync_sessions_index(
        &self,
        workspace_id: &str,
        subscription_id: &str,
        request: IndexResyncRequest,
    ) -> Result<Option<IndexSubscribeResult>, RuntimeError> {
        let mut data = self.data.lock().expect("runtime data lock");
        let workspace = data
            .workspaces
            .get_mut(workspace_id)
            .ok_or_else(|| RuntimeError::WorkspaceNotFound(workspace_id.to_string()))?;
        Ok(workspace.index.resync_reserved(subscription_id, request))
    }

    pub fn resync_workspace_config(
        &self,
        workspace_id: &str,
        subscription_id: &str,
        request: ConfigResyncRequest,
    ) -> Result<Option<ConfigSubscribeResult>, RuntimeError> {
        let mut data = self.data.lock().expect("runtime data lock");
        let workspace = data
            .workspaces
            .get_mut(workspace_id)
            .ok_or_else(|| RuntimeError::WorkspaceNotFound(workspace_id.to_string()))?;
        Ok(workspace.config.resync_reserved(subscription_id, request))
    }

    pub fn unsubscribe(
        &self,
        topic: &str,
        subscription_id: &str,
        connection_id: Option<&str>,
    ) -> bool {
        let mut data = self.data.lock().expect("runtime data lock");
        if let Some(session_id) = parse_conversation_topic(topic) {
            if let Some(session) = data.sessions.get_mut(session_id) {
                if session
                    .publisher
                    .has_subscription(subscription_id, connection_id)
                {
                    session
                        .publisher
                        .unsubscribe(subscription_id, connection_id);
                    return true;
                }
            }
            return false;
        }
        if let Some(workspace_id) = parse_sessions_index_topic(topic) {
            if let Some(workspace) = data.workspaces.get_mut(workspace_id) {
                if workspace
                    .index
                    .has_subscription(subscription_id, connection_id)
                {
                    workspace.index.unsubscribe(subscription_id, connection_id);
                    return true;
                }
            }
            return false;
        }
        if let Some(workspace_id) = parse_workspace_config_topic(topic) {
            if let Some(workspace) = data.workspaces.get_mut(workspace_id) {
                if workspace
                    .config
                    .has_subscription(subscription_id, connection_id)
                {
                    workspace.config.unsubscribe(subscription_id, connection_id);
                    return true;
                }
            }
            return false;
        }
        false
    }

    pub fn topic_for_subscription(&self, subscription_id: &str) -> Option<String> {
        let data = self.data.lock().ok()?;
        for session in data.sessions.values() {
            if session.publisher.has_subscription(subscription_id, None) {
                return Some(session.publisher.topic.clone());
            }
        }
        for workspace in data.workspaces.values() {
            if workspace.index.has_subscription(subscription_id, None) {
                return Some(workspace.index.topic.clone());
            }
            if workspace.config.has_subscription(subscription_id, None) {
                return Some(workspace.config.topic.clone());
            }
        }
        None
    }

    // ── queries ──

    pub async fn query_commands(
        &self,
        params: &CommandsQueryParams,
    ) -> Result<CommandsQueryResult, RuntimeError> {
        params.validate().map_err(RuntimeError::InvalidParams)?;
        let received_at = runtime_now_ms();
        if params.clock == Some(true) {
            return Ok(CommandsQueryResult {
                results: params
                    .commands
                    .iter()
                    .cloned()
                    .map(|key| CommandQueryItem {
                        key,
                        result: CommandQueryResultValue::Unknown,
                        turn: None,
                    })
                    .collect(),
                clock: Some(LocalTtftClock {
                    instance_id: self.instance_id.clone(),
                    received_at,
                    sent_at: runtime_now_ms(),
                }),
            });
        }
        let results = self.inbox.query(&params.commands).await;
        let mut items = Vec::with_capacity(results.len());
        for (key, value) in results {
            let turn = self.lookup_turn(&key);
            items.push(CommandQueryItem {
                key,
                result: value,
                turn,
            });
        }
        Ok(CommandsQueryResult {
            results: items,
            clock: None,
        })
    }

    /// Mirrors the gateway: the first `turnHeader` row (tail window) whose
    /// `sourceCommandId` equals the queried commandId answers `turn`.
    fn lookup_turn(&self, key: &CommandKey) -> Option<CommandQueryTurn> {
        let session_id = key.session_id.as_deref()?;
        let data = self.data.lock().ok()?;
        let session = data.sessions.get(session_id)?;
        session
            .publisher
            .get_snapshot()
            .rows
            .window
            .iter()
            .find_map(|row| match row {
                ConversationRow::TurnHeader(header)
                    if header.source_command_id.as_deref() == Some(key.command_id.as_str()) =>
                {
                    Some(CommandQueryTurn {
                        turn_id: header.base.turn_id.clone(),
                        state: header.state,
                    })
                }
                _ => None,
            })
    }

    /// Topic subscription inspection helpers for runtime tests.
    pub fn conversation_has_subscribers(&self, session_id: &str) -> bool {
        self.data
            .lock()
            .ok()
            .and_then(|data| {
                data.sessions
                    .get(session_id)
                    .map(|session| session.publisher.has_subscribers())
            })
            .unwrap_or(false)
    }
}

impl RuntimeData {
    fn ingest_locked(
        &mut self,
        session_id: &str,
        event_type: &str,
        turn_id: Option<String>,
        payload: Value,
        now: i64,
    ) -> Result<SessionEvent, RuntimeError> {
        let RuntimeData {
            sessions,
            workspaces,
            ..
        } = self;
        let session = sessions
            .get_mut(session_id)
            .ok_or_else(|| RuntimeError::SessionNotFound(session_id.to_string()))?;
        let seq = session
            .event_serial
            .checked_add(1)
            .ok_or_else(|| RuntimeError::InvalidParams("event sequence overflow".to_string()))?;
        session.event_serial = seq;
        let event = SessionEvent {
            id: format!("evt-{session_id}-{seq}"),
            session_id: session_id.to_string(),
            turn_id,
            event_type: event_type.to_string(),
            timestamp: now,
            trace_id: "in-memory-runtime".to_string(),
            sequence_number: seq,
            payload,
        };
        session.publisher.ingest(&event);
        session.last_activity_at = now;
        session.last_outcome = session.publisher.projection.last_outcome();
        let workspace_id = session.workspace_id.clone();
        if let Some(workspace) = workspaces.get_mut(&workspace_id) {
            workspace.index.ingest_conversation(
                &session.publisher.projection.snapshot,
                &SessionSummaryDeriveExtra {
                    workspace_id,
                    created_at: session.created_at,
                    last_activity_at: session.last_activity_at,
                    last_outcome: session.last_outcome,
                    parent_session_id: session.parent_session_id.clone(),
                },
            );
        }
        Ok(event)
    }

    fn patch_locked(
        &mut self,
        session_id: &str,
        patch: StatePatch,
        now: i64,
    ) -> Result<Vec<ConversationDelta>, RuntimeError> {
        let RuntimeData {
            sessions,
            workspaces,
            ..
        } = self;
        let session = sessions
            .get_mut(session_id)
            .ok_or_else(|| RuntimeError::SessionNotFound(session_id.to_string()))?;
        let seq = session
            .event_serial
            .checked_add(1)
            .ok_or_else(|| RuntimeError::InvalidParams("event sequence overflow".to_string()))?;
        session.event_serial = seq;
        let deltas = session.publisher.apply_state_patch(seq, patch);
        session.last_activity_at = now;
        session.last_outcome = session.publisher.projection.last_outcome();
        let workspace_id = session.workspace_id.clone();
        if let Some(workspace) = workspaces.get_mut(&workspace_id) {
            workspace.index.ingest_conversation(
                &session.publisher.projection.snapshot,
                &SessionSummaryDeriveExtra {
                    workspace_id,
                    created_at: session.created_at,
                    last_activity_at: session.last_activity_at,
                    last_outcome: session.last_outcome,
                    parent_session_id: session.parent_session_id.clone(),
                },
            );
        }
        Ok(deltas)
    }

    fn index_session(&mut self, session_id: &str) {
        let RuntimeData {
            sessions,
            workspaces,
            ..
        } = self;
        let Some(session) = sessions.get(session_id) else {
            return;
        };
        let workspace_id = session.workspace_id.clone();
        if let Some(workspace) = workspaces.get_mut(&workspace_id) {
            workspace.index.ingest_conversation(
                &session.publisher.projection.snapshot,
                &SessionSummaryDeriveExtra {
                    workspace_id,
                    created_at: session.created_at,
                    last_activity_at: session.last_activity_at,
                    last_outcome: session.last_outcome,
                    parent_session_id: session.parent_session_id.clone(),
                },
            );
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn build_queue_item(
    _session_id: &str,
    kind: &str,
    text: &str,
    delivery: InputDelivery,
    source_command_id: &str,
    queue_item_id: &str,
    admission: &AdmissionInfo,
    now: i64,
) -> QueueItem {
    use crate::snapshot::{
        ConversationInputDelivery, ConversationInputOrder, ConversationInputSteer,
        InputAdmittedDelivery, InputIntentKind, InputRequestedDelivery, QueueDispatchState,
        QueueItemDispatch, SteerState,
    };
    QueueItem {
        input_origin: None,
        bot_group_source: None,
        conversation_quotes: None,
        source_command_id: source_command_id.to_string(),
        queue_item_id: queue_item_id.to_string(),
        client_id: String::new(),
        kind: if kind == "sendGoalCommand" {
            InputIntentKind::SendGoalCommand
        } else {
            InputIntentKind::SendText
        },
        text: text.to_string(),
        attachments: Vec::new(),
        model_selection: None,
        mode: None,
        plan_enabled: None,
        gen_ui_context: None,
        shared_context_refs: None,
        delivery: ConversationInputDelivery {
            requested: match delivery {
                InputDelivery::Guide => InputRequestedDelivery::Guide,
                InputDelivery::Queue => InputRequestedDelivery::Queue,
                InputDelivery::StartNow => InputRequestedDelivery::StartNow,
            },
            admitted: match delivery {
                InputDelivery::Guide => InputAdmittedDelivery::Guide,
                _ => InputAdmittedDelivery::Queue,
            },
            fallback_reason_code: None,
        },
        order: ConversationInputOrder {
            admission_seq: admission.admission_seq,
            queue_position: Some(0),
        },
        steer: ConversationInputSteer {
            state: SteerState::NotRequested,
            reason_code: None,
        },
        dispatch: QueueItemDispatch {
            state: QueueDispatchState::Queued,
            reservation_id: None,
        },
        admitted_at: admission.admitted_at.max(now),
        highspeed: None,
        provenance: None,
        source: None,
        automation_id: None,
        tool_disallowlist: None,
        edit_lock: None,
    }
}

fn submission_mode_str(mode: crate::model::SubmissionMode) -> &'static str {
    match mode {
        crate::model::SubmissionMode::Build => "build",
        crate::model::SubmissionMode::Edit => "edit",
        crate::model::SubmissionMode::Plan => "plan",
        crate::model::SubmissionMode::Yolo => "yolo",
        crate::model::SubmissionMode::Guarded => "guarded",
    }
}

fn row_entity_id(row: &ConversationRow) -> Option<&str> {
    let base = match row {
        ConversationRow::TurnHeader(row) => &row.base,
        ConversationRow::UserInput(row) => &row.base,
        ConversationRow::AssistantText(row) => &row.base,
        ConversationRow::Reasoning(row) => &row.base,
        ConversationRow::ToolCall(row) => &row.base,
        ConversationRow::Artifact(row) => &row.base,
        ConversationRow::Subagent(row) => &row.base,
        ConversationRow::HookInvocation(row) => &row.base,
        ConversationRow::TimelineMarker(row) => &row.base,
    };
    base.entity_id.as_deref()
}

fn accepted_result(result: CommandResult) -> CommandFinal {
    CommandFinal {
        status: Some(CommandAckStatus::Accepted),
        reason_code: None,
        message: None,
        result: Some(result),
        memory_enabled: None,
    }
}

fn reject(reason_code: &str, message: Option<&str>) -> CommandFinal {
    CommandFinal {
        status: Some(CommandAckStatus::Rejected),
        reason_code: Some(reason_code.to_string()),
        message: message.map(str::to_string),
        result: None,
        memory_enabled: None,
    }
}

fn rejected_workflow(reason: WorkflowRunSettingsRejectionReason, message: &str) -> CommandFinal {
    let suffix = match reason {
        WorkflowRunSettingsRejectionReason::NotFound => "notFound",
        WorkflowRunSettingsRejectionReason::NotConfigurable => "notConfigurable",
        WorkflowRunSettingsRejectionReason::Unchanged => "unchanged",
        WorkflowRunSettingsRejectionReason::ScriptMissing => "scriptMissing",
        WorkflowRunSettingsRejectionReason::ModelUnavailable => "modelUnavailable",
        WorkflowRunSettingsRejectionReason::CompileFailed => "compileFailed",
        WorkflowRunSettingsRejectionReason::MissingBoundaries => "missingBoundaries",
        WorkflowRunSettingsRejectionReason::StartFailed => "startFailed",
    };
    CommandFinal {
        status: Some(CommandAckStatus::Rejected),
        reason_code: Some(crate::command::workflow_run_settings_rejected_reason(
            suffix,
        )),
        message: Some(message.to_string()),
        result: None,
        memory_enabled: None,
    }
}
