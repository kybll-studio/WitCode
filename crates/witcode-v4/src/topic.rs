//! Topic publishers: conversation, sessions-index and workspace-config
//! (`conversation-topic-publisher.ts`, `sessions-index-publisher.ts`,
//! `workspace-config-publisher.ts`, `topic-frame-reservation.ts`).

use std::collections::{HashMap, VecDeque};

use serde::Serialize;
use serde_json::Value;

use crate::constants::{
    conversation_topic, limits, sessions_index_topic, workspace_config_topic, DeliveryProfileName,
};
use crate::delta::{
    apply_conversation_deltas, coalesce_conversation_deltas,
    filter_conversation_deltas_for_profile, filter_conversation_rows_for_profile,
    ConversationDelta, WorkflowRunWireBounds,
};
use crate::projection::{ConversationProjection, SessionEvent};
use crate::rows::{ConversationRow, ToolCallRow, ToolCallStatus};
use crate::sessions_index::{
    SessionSummary, SessionSummaryDeriveExtra, SessionsIndexDelta, SessionsIndexProjection,
};
use crate::snapshot::workflow_runs::WorkflowRunsState;
use crate::snapshot::{ConversationSnapshot, StatePatch};
use crate::transport::{
    ConversationFramePayload, ConversationSubscribeAck, ConversationTopicFrame, PlansResult,
    RowsRangeParams, RowsRangeResult, SessionsIndexFramePayload, SessionsIndexTopicFrame,
    SubscribeAck, SubscribeBase, SubscribeMode, WorkspaceConfigFramePayload,
    WorkspaceConfigTopicFrame,
};
use crate::wire::TopicFrameDeliveryKind;
use crate::workspace_config::{WorkspaceConfigDelta, WorkspaceConfigState};

const PROJECTION_TERMINAL_RESERVE_BYTES: usize = 64 * 1024;

fn clock_now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis() as i64)
        .unwrap_or(0)
}

pub type NowFn = Box<dyn FnMut() -> i64 + Send>;

fn measure_json_utf8<T: Serialize>(value: &T) -> usize {
    serde_json::to_vec(value)
        .map(|bytes| bytes.len())
        .unwrap_or(usize::MAX)
}

// ── conversation wire snapshot ──

/// `conversationWireSnapshot`: profile row filter + tail window of 60 rows while keeping
/// `totalCount`/`firstRowId` over the full visible order.
pub fn conversation_wire_snapshot(
    snapshot: &ConversationSnapshot,
    profile_name: DeliveryProfileName,
) -> ConversationSnapshot {
    let profile = profile_name.profile();
    let visible_rows = filter_conversation_rows_for_profile(&snapshot.rows.window, profile);
    let mut next = snapshot.clone();
    next.rows.total_count = visible_rows.len() as f64;
    next.rows.first_row_id = visible_rows.first().map(|row| row.row_id() as f64);
    let limit = limits::SNAPSHOT_TAIL_WINDOW_ROWS;
    if visible_rows.len() > limit {
        next.rows.window = visible_rows[visible_rows.len() - limit..].to_vec();
    } else {
        next.rows.window = visible_rows;
    }
    next
}

fn plugin_install_snapshot_for_connection(
    mut snapshot: ConversationSnapshot,
    plugin_discovery_ui: bool,
) -> ConversationSnapshot {
    if plugin_discovery_ui {
        return snapshot;
    }
    snapshot
        .pending_interactions
        .retain(|interaction| interaction.kind != crate::snapshot::InteractionKind::PluginInstall);
    snapshot
}

fn plugin_install_deltas_for_connection(
    deltas: Vec<ConversationDelta>,
    plugin_discovery_ui: bool,
) -> Vec<ConversationDelta> {
    if plugin_discovery_ui {
        return deltas;
    }
    deltas
        .into_iter()
        .map(|delta| match delta {
            ConversationDelta::StateUpdated { mut patch } => {
                if let Some(pending) = &mut patch.pending_interactions {
                    pending.retain(|interaction| {
                        interaction.kind != crate::snapshot::InteractionKind::PluginInstall
                    });
                }
                ConversationDelta::StateUpdated { patch }
            }
            other => other,
        })
        .collect()
}

fn clamp_workflow_runs_keeping_live<T: Clone>(
    list: &[T],
    limit: usize,
    is_live: impl Fn(&T) -> bool,
) -> Vec<T> {
    if list.len() <= limit {
        return list.to_vec();
    }
    let mut kept = vec![false; list.len()];
    let mut count = 0usize;
    for (index, entry) in list.iter().enumerate() {
        if count >= limit {
            break;
        }
        if is_live(entry) {
            kept[index] = true;
            count += 1;
        }
    }
    for (index, _) in list.iter().enumerate() {
        if count >= limit {
            break;
        }
        if !kept[index] {
            kept[index] = true;
            count += 1;
        }
    }
    list.iter()
        .zip(kept)
        .filter(|(_, keep)| *keep)
        .map(|(entry, _)| entry.clone())
        .collect()
}

/// `clampWorkflowRunsForLegacy`.
pub fn clamp_workflow_runs_for_legacy(state: &WorkflowRunsState) -> WorkflowRunsState {
    let mut clamped = false;
    let runs = state
        .runs
        .iter()
        .map(|run| {
            let actors = clamp_workflow_runs_keeping_live(&run.actors, 256, |actor| {
                actor.status != crate::snapshot::workflow_runs::WorkflowRunActorStatus::Completed
            });
            let nodes = clamp_workflow_runs_keeping_live(&run.nodes, 256, |node| {
                node.phase != crate::snapshot::workflow_runs::WorkflowRunNodePhase::Settled
            });
            if actors.len() == run.actors.len() && nodes.len() == run.nodes.len() {
                return run.clone();
            }
            clamped = true;
            let mut next = run.clone();
            next.actors = actors;
            next.nodes = nodes;
            next.truncated = Some(true);
            next
        })
        .collect();
    if clamped {
        WorkflowRunsState {
            revision: state.revision,
            runs,
        }
    } else {
        state.clone()
    }
}

fn is_workflow_run_delta(delta: &ConversationDelta) -> bool {
    matches!(
        delta,
        ConversationDelta::WorkflowRunUpdated { .. } | ConversationDelta::WorkflowRunRemoved { .. }
    )
}

/// `encodeConversationDeltasForLegacy`.
pub fn encode_conversation_deltas_for_legacy(
    deltas: Vec<ConversationDelta>,
    workflow_runs: Option<&WorkflowRunsState>,
) -> Vec<ConversationDelta> {
    let Some(last_index) = deltas.iter().rposition(is_workflow_run_delta) else {
        return deltas;
    };
    let replacement = workflow_runs.map(|runs| ConversationDelta::StateUpdated {
        patch: StatePatch {
            workflow_runs: Some(clamp_workflow_runs_for_legacy(runs)),
            ..StatePatch::default()
        },
    });
    let mut encoded = Vec::with_capacity(deltas.len());
    for (index, delta) in deltas.into_iter().enumerate() {
        if !is_workflow_run_delta(&delta) {
            encoded.push(delta);
            continue;
        }
        if index == last_index {
            if let Some(replacement) = &replacement {
                encoded.push(replacement.clone());
            }
        }
    }
    encoded
}

// ── subscriber buffer ──

#[derive(Debug, Clone, Copy)]
pub struct ConversationSubscriberBufferLimits {
    pub max_ops: usize,
    pub max_bytes: usize,
    pub snapshot_bytes_upper_bound: usize,
}

pub fn conversation_subscriber_buffer_byte_limit(
    floor_bytes: usize,
    snapshot_bytes_upper_bound: usize,
) -> usize {
    let cap = limits::LOGICAL_FRAME_ASSEMBLY_MAX_BYTES - PROJECTION_TERMINAL_RESERVE_BYTES;
    floor_bytes.max(snapshot_bytes_upper_bound).min(cap)
}

#[derive(Debug, Clone, PartialEq)]
pub enum ConversationSubscriberBufferResult {
    Buffered {
        deltas: Vec<ConversationDelta>,
        encoded_bytes: usize,
    },
    Overflow,
}

/// `appendConversationSubscriberBuffer`.
pub fn append_conversation_subscriber_buffer(
    current: &[ConversationDelta],
    incoming: &[ConversationDelta],
    limits: ConversationSubscriberBufferLimits,
) -> ConversationSubscriberBufferResult {
    let max_ops = limits.max_ops.min(limits::SUBSCRIBER_BUFFER_MAX_OPS);
    let max_bytes = limits.max_bytes.min(limits::SUBSCRIBER_BUFFER_MAX_BYTES);
    let byte_limit =
        conversation_subscriber_buffer_byte_limit(max_bytes, limits.snapshot_bytes_upper_bound);
    let mut combined = Vec::with_capacity(current.len() + incoming.len());
    combined.extend_from_slice(current);
    combined.extend_from_slice(incoming);
    let deltas = coalesce_conversation_deltas(&combined, WorkflowRunWireBounds::default());
    if deltas.len() > max_ops {
        return ConversationSubscriberBufferResult::Overflow;
    }
    let encoded_bytes = measure_json_utf8(&ConversationFramePayload::Deltas {
        deltas: deltas.clone(),
    });
    if encoded_bytes > byte_limit {
        return ConversationSubscriberBufferResult::Overflow;
    }
    ConversationSubscriberBufferResult::Buffered {
        deltas,
        encoded_bytes,
    }
}

// ── ConversationTopicPublisher ──

#[derive(Debug, Clone)]
pub struct ConversationSubscribeParams {
    pub connection_id: String,
    pub delivery_profile: Option<DeliveryProfileName>,
    pub workflow_run_deltas: bool,
    pub plugin_discovery_ui: bool,
    pub base: Option<SubscribeBase>,
}

impl ConversationSubscribeParams {
    pub fn new(connection_id: impl Into<String>) -> Self {
        Self {
            connection_id: connection_id.into(),
            delivery_profile: None,
            workflow_run_deltas: false,
            plugin_discovery_ui: false,
            base: None,
        }
    }

    pub fn with_profile(mut self, profile: DeliveryProfileName) -> Self {
        self.delivery_profile = Some(profile);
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

    pub fn with_plugin_discovery_ui(mut self, supported: bool) -> Self {
        self.plugin_discovery_ui = supported;
        self
    }
}

#[derive(Debug, Clone)]
pub struct ConversationResyncRequest {
    pub base: Option<SubscribeBase>,
    pub force_snapshot: bool,
}

pub struct ConversationPublisherOptions {
    pub now: Option<NowFn>,
    pub retention: usize,
    pub subscriber_buffer_max_ops: usize,
    pub subscriber_buffer_max_bytes: usize,
}

impl Default for ConversationPublisherOptions {
    fn default() -> Self {
        Self {
            now: None,
            retention: limits::EVENT_RETENTION_PER_SESSION,
            subscriber_buffer_max_ops: limits::SUBSCRIBER_BUFFER_MAX_OPS,
            subscriber_buffer_max_bytes: limits::SUBSCRIBER_BUFFER_MAX_BYTES,
        }
    }
}

#[derive(Debug, Clone)]
pub struct ConversationReservation {
    pub subscription_id: String,
    pub delivery_kind: TopicFrameDeliveryKind,
    pub logical_frame_id: String,
    pub logical_frame_ordinal: i64,
    pub frame: ConversationTopicFrame,
}

#[derive(Debug, Clone)]
pub struct ConversationSubscribeResult {
    pub ack: ConversationSubscribeAck,
    pub reservation: Option<ConversationReservation>,
}

impl ConversationSubscribeResult {
    pub fn subscription_id(&self) -> &str {
        &self.ack.subscription_id
    }
    pub fn mode(&self) -> SubscribeMode {
        self.ack.mode
    }
}

#[derive(Debug, Clone)]
struct LogEntry {
    seq: i64,
    deltas: Vec<ConversationDelta>,
}

#[derive(Debug, Clone)]
struct InFlightFrame {
    logical_frame_id: String,
    logical_frame_ordinal: i64,
    delivery_kind: TopicFrameDeliveryKind,
    frame: ConversationTopicFrame,
    snapshot_recovery: bool,
}

#[derive(Debug, Clone)]
struct ResyncPrevious {
    buffer: Vec<ConversationDelta>,
    resync_required: bool,
    sent_seq: i64,
    in_flight: Option<InFlightFrame>,
}

#[derive(Debug, Clone)]
struct ConversationSubscription {
    subscription_id: String,
    connection_id: String,
    profile: DeliveryProfileName,
    workflow_run_deltas: bool,
    plugin_discovery_ui: bool,
    buffer: Vec<ConversationDelta>,
    buffer_bytes: usize,
    resync_required: bool,
    sent_seq: i64,
    in_flight: Option<InFlightFrame>,
    next_logical_frame_ordinal: i64,
    committed_frames: VecDeque<String>,
    previous_subscription: Option<Box<ConversationSubscription>>,
    resync_previous: Option<ResyncPrevious>,
}

impl ConversationSubscription {
    fn remembers_committed(&self, logical_frame_id: &str) -> bool {
        self.committed_frames
            .iter()
            .any(|id| id == logical_frame_id)
    }

    fn remember_committed(&mut self, logical_frame_id: String) {
        self.committed_frames.push_back(logical_frame_id);
        while self.committed_frames.len() > 64 {
            self.committed_frames.pop_front();
        }
    }
}

pub struct ConversationTopicPublisher {
    pub session_id: String,
    pub log_epoch: String,
    pub topic: String,
    pub projection: ConversationProjection,
    now: NowFn,
    retention: usize,
    subscriber_buffer_max_ops: usize,
    subscriber_buffer_max_bytes: usize,
    log: Vec<LogEntry>,
    floor_seq: i64,
    subscriptions: HashMap<String, ConversationSubscription>,
    subscription_id_by_connection: HashMap<String, String>,
    next_subscription_serial: u64,
    next_logical_frame_serial: u64,
    wire_snapshot_bytes_upper_bound: usize,
}

impl ConversationTopicPublisher {
    pub fn new(
        session_id: impl Into<String>,
        log_epoch: impl Into<String>,
        options: ConversationPublisherOptions,
    ) -> Self {
        let session_id = session_id.into();
        let log_epoch = log_epoch.into();
        let topic = conversation_topic(&session_id);
        let projection = ConversationProjection::for_session(&session_id, &log_epoch);
        let mut publisher = Self {
            session_id,
            log_epoch,
            topic,
            projection,
            now: options.now.unwrap_or_else(|| Box::new(clock_now)),
            retention: options.retention.min(limits::EVENT_RETENTION_PER_SESSION),
            subscriber_buffer_max_ops: options
                .subscriber_buffer_max_ops
                .min(limits::SUBSCRIBER_BUFFER_MAX_OPS),
            subscriber_buffer_max_bytes: options
                .subscriber_buffer_max_bytes
                .min(limits::SUBSCRIBER_BUFFER_MAX_BYTES),
            log: Vec::new(),
            floor_seq: 0,
            subscriptions: HashMap::new(),
            subscription_id_by_connection: HashMap::new(),
            next_subscription_serial: 1,
            next_logical_frame_serial: 1,
            wire_snapshot_bytes_upper_bound: 0,
        };
        publisher.wire_snapshot_bytes_upper_bound =
            publisher.measure_wire_snapshot_bytes(&publisher.wire_snapshot());
        publisher
    }

    pub fn with_projection(
        session_id: impl Into<String>,
        log_epoch: impl Into<String>,
        projection: ConversationProjection,
        options: ConversationPublisherOptions,
    ) -> Self {
        let mut publisher = Self::new(session_id, log_epoch, options);
        publisher.projection = projection;
        publisher.wire_snapshot_bytes_upper_bound =
            publisher.measure_wire_snapshot_bytes(&publisher.wire_snapshot());
        publisher
    }

    /// Re-measure the conservative wire snapshot upper bound after direct seed/config edits.
    pub fn refresh_wire_bounds(&mut self) {
        self.wire_snapshot_bytes_upper_bound =
            self.measure_wire_snapshot_bytes(&self.wire_snapshot());
    }

    pub fn current_seq(&self) -> i64 {
        self.projection.snapshot.seq
    }

    pub fn floor_seq(&self) -> i64 {
        self.floor_seq
    }

    pub fn get_snapshot(&self) -> &ConversationSnapshot {
        &self.projection.snapshot
    }

    pub fn projection_mut(&mut self) -> &mut ConversationProjection {
        &mut self.projection
    }

    pub fn wire_snapshot(&self) -> ConversationSnapshot {
        conversation_wire_snapshot(&self.projection.snapshot, DeliveryProfileName::Continuous)
    }

    fn wire_snapshot_for_profile(&self, profile: DeliveryProfileName) -> ConversationSnapshot {
        conversation_wire_snapshot(&self.projection.snapshot, profile)
    }

    fn wire_snapshot_for_subscription(
        &self,
        subscription: &ConversationSubscription,
    ) -> ConversationSnapshot {
        let snapshot = plugin_install_snapshot_for_connection(
            self.wire_snapshot_for_profile(subscription.profile),
            subscription.plugin_discovery_ui,
        );
        if subscription.workflow_run_deltas {
            return snapshot;
        }
        let Some(workflow_runs) = snapshot.workflow_runs.as_ref() else {
            return snapshot;
        };
        let clamped = clamp_workflow_runs_for_legacy(workflow_runs);
        let mut next = snapshot;
        next.workflow_runs = Some(clamped);
        next
    }

    fn measure_wire_snapshot_bytes(&self, snapshot: &ConversationSnapshot) -> usize {
        let frame = ConversationTopicFrame {
            topic: self.topic.clone(),
            subscription_id: format!("sub-{}-{}", self.log_epoch, i64::MAX),
            from_seq: 0,
            to_seq: snapshot.seq,
            sent_at: i64::MAX,
            payload: ConversationFramePayload::Snapshot {
                snapshot: snapshot.clone(),
            },
            ttft: None,
            ttft_related: None,
        };
        measure_json_utf8(&frame)
    }

    fn subscriber_buffer_limits(&self) -> ConversationSubscriberBufferLimits {
        ConversationSubscriberBufferLimits {
            max_ops: self.subscriber_buffer_max_ops,
            max_bytes: self.subscriber_buffer_max_bytes,
            snapshot_bytes_upper_bound: self.wire_snapshot_bytes_upper_bound,
        }
    }

    fn encode_deltas_for_subscription(
        &self,
        deltas: &[ConversationDelta],
        subscription: &ConversationSubscription,
    ) -> Vec<ConversationDelta> {
        let filtered = plugin_install_deltas_for_connection(
            filter_conversation_deltas_for_profile(deltas, subscription.profile.profile()),
            subscription.plugin_discovery_ui,
        );
        if subscription.workflow_run_deltas {
            return filtered;
        }
        encode_conversation_deltas_for_legacy(
            filtered,
            self.projection.snapshot.workflow_runs.as_ref(),
        )
    }

    /// `ingest(event)`.
    pub fn ingest(&mut self, event: &SessionEvent) -> Vec<ConversationDelta> {
        let deltas = self.projection.project_event(event);
        self.wire_snapshot_bytes_upper_bound =
            self.measure_wire_snapshot_bytes(&self.wire_snapshot());
        self.append_deltas(event.sequence_number, deltas.clone());
        deltas
    }

    /// Cold-start restore: applies persisted history to a pristine projection.
    ///
    /// This intentionally differs from [`Self::ingest`]: it neither appends to
    /// the bounded replay log nor fans deltas out to subscribers. Restore runs
    /// before any live subscriber is attached, so the first subscription
    /// snapshot already carries the replayed rows and no duplicate deltas can
    /// reach the UI. `seq_floor` is the highest persisted sequence (including
    /// events the projection ignores); it becomes the snapshot sequence and a
    /// new log floor so a stale client base cannot resume with an empty delta
    /// stream.
    pub fn restore_projection(
        &mut self,
        events: &[SessionEvent],
        seq_floor: i64,
    ) -> Result<(), String> {
        if seq_floor < 0 {
            return Err(format!(
                "restore seq floor must be non-negative, got {seq_floor}"
            ));
        }
        let snapshot = &self.projection.snapshot;
        if snapshot.seq != 0 || !snapshot.rows.window.is_empty() || snapshot.rows.total_count > 0.0
        {
            return Err(format!(
                "conversation projection for session `{}` is not empty (seq={}, rows={})",
                self.session_id,
                snapshot.seq,
                snapshot.rows.window.len()
            ));
        }
        // Validate the whole batch before mutating the projection so a
        // malformed history cannot leave a half-restored snapshot behind.
        let mut previous_seq = 0i64;
        for event in events {
            if event.session_id != self.session_id {
                return Err(format!(
                    "event `{}` targets session `{}` but restore is for `{}`",
                    event.id, event.session_id, self.session_id
                ));
            }
            if event.sequence_number <= previous_seq {
                return Err(format!(
                    "event `{}` sequence {} is not strictly increasing after {previous_seq}",
                    event.id, event.sequence_number
                ));
            }
            if event.sequence_number > seq_floor {
                return Err(format!(
                    "event `{}` sequence {} exceeds restore floor {seq_floor}",
                    event.id, event.sequence_number
                ));
            }
            previous_seq = event.sequence_number;
        }
        for event in events {
            self.projection.project_event(event);
        }
        if !events.is_empty() && self.projection.snapshot.rows.window.is_empty() {
            return Err(format!(
                "replaying {} persisted events for session `{}` produced no conversation rows",
                events.len(),
                self.session_id
            ));
        }
        self.projection.snapshot.seq = seq_floor;
        self.floor_seq = self.floor_seq.max(seq_floor);
        // A restored projection must not replay pre-restore log entries behind
        // the new floor; the fresh runtime has none, but clear defensively.
        self.log.clear();
        self.refresh_wire_bounds();
        Ok(())
    }

    /// Append a delta batch at `seq` to the bounded log and fan out to subscribers.
    pub fn append_deltas(&mut self, seq: i64, deltas: Vec<ConversationDelta>) {
        self.log.push(LogEntry {
            seq,
            deltas: deltas.clone(),
        });
        while self.log.len() > self.retention {
            let evicted = self.log.remove(0);
            self.floor_seq = evicted.seq;
        }
        if deltas.is_empty() {
            return;
        }
        let limits = self.subscriber_buffer_limits();
        let subscription_ids: Vec<String> = self.subscriptions.keys().cloned().collect();
        for subscription_id in subscription_ids {
            let Some(subscription) = self.subscriptions.get(&subscription_id) else {
                continue;
            };
            if subscription.resync_required {
                continue;
            }
            let filtered = self.encode_deltas_for_subscription(&deltas, subscription);
            let Some(subscription) = self.subscriptions.get_mut(&subscription_id) else {
                continue;
            };
            match append_conversation_subscriber_buffer(&subscription.buffer, &filtered, limits) {
                ConversationSubscriberBufferResult::Overflow => {
                    subscription.buffer.clear();
                    subscription.buffer_bytes = 0;
                    subscription.resync_required = true;
                }
                ConversationSubscriberBufferResult::Buffered {
                    deltas,
                    encoded_bytes,
                } => {
                    subscription.buffer = deltas;
                    subscription.buffer_bytes = encoded_bytes;
                }
            }
        }
    }

    /// Apply a state patch outside event ingestion (runtime initialization, pending commands),
    /// bumping revision as needed and turning it into a delta at `seq`.
    pub fn apply_state_patch(&mut self, seq: i64, patch: StatePatch) -> Vec<ConversationDelta> {
        let mut deltas = vec![ConversationDelta::StateUpdated { patch }];
        let bumps = deltas.iter().any(ConversationDelta::bumps_revision);
        if bumps {
            let revision = (self.projection.snapshot.revision + 1) as f64;
            delta_revision_placeholder(&mut deltas, revision);
        }
        let snapshot = std::mem::replace(
            &mut self.projection.snapshot,
            crate::snapshot::create_initial_conversation_snapshot("", ""),
        );
        self.projection.snapshot = apply_conversation_deltas(snapshot, &deltas);
        self.projection.snapshot.seq = seq;
        crate::snapshot::recompute_derived(&mut self.projection.snapshot);
        self.wire_snapshot_bytes_upper_bound =
            self.measure_wire_snapshot_bytes(&self.wire_snapshot());
        self.append_deltas(seq, deltas.clone());
        deltas
    }

    fn make_frame(
        &mut self,
        subscription_id: &str,
        from_seq: i64,
        to_seq: i64,
        payload: ConversationFramePayload,
    ) -> ConversationTopicFrame {
        ConversationTopicFrame {
            topic: self.topic.clone(),
            subscription_id: subscription_id.to_string(),
            from_seq,
            to_seq,
            sent_at: (self.now)(),
            payload,
            ttft: None,
            ttft_related: None,
        }
    }

    pub fn subscribe(
        &mut self,
        params: ConversationSubscribeParams,
    ) -> ConversationSubscribeResult {
        let result = self.subscribe_reserved(params);
        if let Some(reservation) = &result.reservation {
            self.commit_reservation(reservation);
        }
        result
    }

    pub fn subscribe_reserved(
        &mut self,
        params: ConversationSubscribeParams,
    ) -> ConversationSubscribeResult {
        let profile = params
            .delivery_profile
            .unwrap_or(DeliveryProfileName::Replayable);
        let previous_id = self
            .subscription_id_by_connection
            .get(&params.connection_id)
            .cloned();
        let previous_subscription = previous_id
            .as_ref()
            .and_then(|id| self.subscriptions.remove(id));
        let subscription_id = format!("sub-{}-{}", self.log_epoch, self.next_subscription_serial);
        self.next_subscription_serial += 1;
        let subscription = ConversationSubscription {
            subscription_id: subscription_id.clone(),
            connection_id: params.connection_id.clone(),
            profile,
            workflow_run_deltas: params.workflow_run_deltas,
            plugin_discovery_ui: params.plugin_discovery_ui,
            buffer: Vec::new(),
            buffer_bytes: 0,
            resync_required: false,
            sent_seq: 0,
            in_flight: None,
            next_logical_frame_ordinal: 1,
            committed_frames: VecDeque::new(),
            // Previous subscription restored only by rollback; stored as history.
            previous_subscription: previous_subscription.map(Box::new),
            resync_previous: None,
        };
        let same_projection = match &subscription.previous_subscription {
            Some(previous) => previous.plugin_discovery_ui == subscription.plugin_discovery_ui,
            None => !self
                .projection
                .snapshot
                .pending_interactions
                .iter()
                .any(|item| item.kind == crate::snapshot::InteractionKind::PluginInstall),
        };
        self.subscriptions
            .insert(subscription_id.clone(), subscription);
        self.subscription_id_by_connection
            .insert(params.connection_id.clone(), subscription_id.clone());

        let base = if same_projection {
            params.base.clone()
        } else {
            None
        };
        let current_seq = self.current_seq();
        let resumable = match &base {
            Some(base) => {
                base.log_epoch == self.log_epoch
                    && base.seq >= self.floor_seq
                    && base.seq <= current_seq
            }
            None => false,
        };
        if !resumable {
            let snapshot = self.wire_snapshot_for_subscription(
                self.subscriptions
                    .get(&subscription_id)
                    .expect("subscription exists"),
            );
            let frame = self.make_frame(
                &subscription_id,
                0,
                current_seq,
                ConversationFramePayload::Snapshot { snapshot },
            );
            let reservation = self.reserve_frame(
                &subscription_id,
                frame,
                false,
                TopicFrameDeliveryKind::Initial,
            );
            return ConversationSubscribeResult {
                ack: self.ack_for(&subscription_id, SubscribeMode::Snapshot),
                reservation: Some(reservation),
            };
        }
        let base = base.expect("resumable base exists");
        let subscription = self
            .subscriptions
            .get(&subscription_id)
            .expect("subscription exists");
        let replayed: Vec<ConversationDelta> = self
            .log
            .iter()
            .filter(|entry| entry.seq > base.seq)
            .flat_map(|entry| self.encode_deltas_for_subscription(&entry.deltas, subscription))
            .collect();
        let replay = coalesce_conversation_deltas(&replayed, WorkflowRunWireBounds::default());
        if base.seq == current_seq {
            if let Some(subscription) = self.subscriptions.get_mut(&subscription_id) {
                subscription.sent_seq = base.seq;
            }
            return ConversationSubscribeResult {
                ack: self.ack_for(&subscription_id, SubscribeMode::Resume),
                reservation: None,
            };
        }
        if let Some(subscription) = self.subscriptions.get_mut(&subscription_id) {
            subscription.sent_seq = base.seq;
        }
        let frame = self.make_frame(
            &subscription_id,
            base.seq,
            current_seq,
            ConversationFramePayload::Deltas { deltas: replay },
        );
        let reservation = self.reserve_frame(
            &subscription_id,
            frame,
            false,
            TopicFrameDeliveryKind::Initial,
        );
        ConversationSubscribeResult {
            ack: self.ack_for(&subscription_id, SubscribeMode::Resume),
            reservation: Some(reservation),
        }
    }

    fn ack_for(&self, subscription_id: &str, mode: SubscribeMode) -> ConversationSubscribeAck {
        ConversationSubscribeAck {
            subscription_id: subscription_id.to_string(),
            mode,
            log_epoch: self.log_epoch.clone(),
            open_timing: None,
        }
    }

    fn reserve_frame(
        &mut self,
        subscription_id: &str,
        frame: ConversationTopicFrame,
        snapshot_recovery: bool,
        delivery_kind: TopicFrameDeliveryKind,
    ) -> ConversationReservation {
        let serial = self.next_logical_frame_serial;
        self.next_logical_frame_serial += 1;
        let logical_frame_id = format!("{subscription_id}-lf-{serial}");
        let subscription = self
            .subscriptions
            .get_mut(subscription_id)
            .expect("subscription exists for reserve_frame");
        let logical_frame_ordinal = subscription.next_logical_frame_ordinal;
        subscription.next_logical_frame_ordinal += 1;
        subscription.in_flight = Some(InFlightFrame {
            logical_frame_id: logical_frame_id.clone(),
            logical_frame_ordinal,
            delivery_kind,
            frame: frame.clone(),
            snapshot_recovery,
        });
        ConversationReservation {
            subscription_id: subscription_id.to_string(),
            delivery_kind,
            logical_frame_id,
            logical_frame_ordinal,
            frame,
        }
    }

    /// Commits a reservation; validates subscription identity and in-flight match.
    pub fn commit_reservation(&mut self, reservation: &ConversationReservation) -> bool {
        let current_seq = self.current_seq();
        let Some(subscription) = self.subscriptions.get_mut(&reservation.subscription_id) else {
            return false;
        };
        if subscription.remembers_committed(&reservation.logical_frame_id) {
            return true;
        }
        let matches = subscription
            .in_flight
            .as_ref()
            .map(|in_flight| in_flight.logical_frame_id == reservation.logical_frame_id)
            .unwrap_or(false);
        if !matches {
            return false;
        }
        let in_flight = subscription.in_flight.take().expect("in flight checked");
        subscription.sent_seq = in_flight.frame.to_seq;
        if in_flight.snapshot_recovery {
            subscription.resync_required = current_seq > in_flight.frame.to_seq;
        }
        subscription.remember_committed(reservation.logical_frame_id.clone());
        true
    }

    /// Rollback for `subscribe_reserved`: only valid while the initial reservation has not
    /// been committed; restores the replaced subscription.
    pub fn rollback_subscription(&mut self, subscription_id: &str) -> bool {
        let Some(subscription) = self.subscriptions.get(subscription_id) else {
            return false;
        };
        let Some(in_flight) = &subscription.in_flight else {
            return false;
        };
        if subscription.remembers_committed(&in_flight.logical_frame_id) {
            return false;
        }
        let Some(subscription) = self.subscriptions.remove(subscription_id) else {
            return false;
        };
        if self
            .subscription_id_by_connection
            .get(&subscription.connection_id)
            .map(|id| id == subscription_id)
            .unwrap_or(false)
        {
            self.subscription_id_by_connection
                .remove(&subscription.connection_id);
        }
        if let Some(previous) = subscription.previous_subscription {
            let previous = *previous;
            let previous_id = previous.subscription_id.clone();
            let connection_id = previous.connection_id.clone();
            self.subscriptions.insert(previous_id.clone(), previous);
            self.subscription_id_by_connection
                .insert(connection_id, previous_id);
        }
        true
    }

    pub fn unsubscribe(&mut self, subscription_id: &str, connection_id: Option<&str>) {
        let Some(subscription) = self.subscriptions.get(subscription_id) else {
            return;
        };
        if let Some(connection_id) = connection_id {
            if subscription.connection_id != connection_id {
                return;
            }
        }
        let Some(removed) = self.subscriptions.remove(subscription_id) else {
            return;
        };
        if self
            .subscription_id_by_connection
            .get(&removed.connection_id)
            .map(|id| id == subscription_id)
            .unwrap_or(false)
        {
            self.subscription_id_by_connection
                .remove(&removed.connection_id);
        }
    }

    pub fn has_subscription(&self, subscription_id: &str, connection_id: Option<&str>) -> bool {
        self.subscriptions
            .get(subscription_id)
            .map(|subscription| {
                connection_id
                    .map(|id| subscription.connection_id == id)
                    .unwrap_or(true)
            })
            .unwrap_or(false)
    }

    pub fn has_subscribers(&self) -> bool {
        !self.subscriptions.is_empty()
    }

    pub fn connection_id_for_subscription(&self, subscription_id: &str) -> Option<&str> {
        self.subscriptions
            .get(subscription_id)
            .map(|subscription| subscription.connection_id.as_str())
    }

    pub fn subscription_ids(&self) -> Vec<String> {
        self.subscriptions.keys().cloned().collect()
    }

    /// Versions (`sentSeq`, `inFlight`, `resyncRequired`, buffer length) for tests/runtime.
    pub fn subscription_sent_seq(&self, subscription_id: &str) -> Option<i64> {
        self.subscriptions
            .get(subscription_id)
            .map(|subscription| subscription.sent_seq)
    }

    pub fn subscription_resync_required(&self, subscription_id: &str) -> Option<bool> {
        self.subscriptions
            .get(subscription_id)
            .map(|subscription| subscription.resync_required)
    }

    pub fn subscription_buffer_len(&self, subscription_id: &str) -> Option<usize> {
        self.subscriptions
            .get(subscription_id)
            .map(|subscription| subscription.buffer.len())
    }

    pub fn subscription_profile(&self, subscription_id: &str) -> Option<DeliveryProfileName> {
        self.subscriptions
            .get(subscription_id)
            .map(|subscription| subscription.profile)
    }

    pub fn reserve_flush(&mut self, subscription_id: &str) -> Option<ConversationReservation> {
        let in_flight = self.subscriptions.get(subscription_id)?.in_flight.clone();
        if let Some(in_flight) = in_flight {
            return Some(ConversationReservation {
                subscription_id: subscription_id.to_string(),
                delivery_kind: in_flight.delivery_kind,
                logical_frame_id: in_flight.logical_frame_id,
                logical_frame_ordinal: in_flight.logical_frame_ordinal,
                frame: in_flight.frame,
            });
        }
        let (resync_required, buffer_len, sent_seq, current_seq) = {
            let subscription = self.subscriptions.get(subscription_id)?;
            (
                subscription.resync_required,
                subscription.buffer.len(),
                subscription.sent_seq,
                self.current_seq(),
            )
        };
        if resync_required {
            if let Some(subscription) = self.subscriptions.get_mut(subscription_id) {
                subscription.buffer.clear();
                subscription.buffer_bytes = 0;
            }
            let snapshot = self.wire_snapshot_for_subscription(
                self.subscriptions
                    .get(subscription_id)
                    .expect("subscription exists"),
            );
            let frame = self.make_frame(
                subscription_id,
                0,
                current_seq,
                ConversationFramePayload::Snapshot { snapshot },
            );
            return Some(self.reserve_frame(
                subscription_id,
                frame,
                true,
                TopicFrameDeliveryKind::Online,
            ));
        }
        if buffer_len == 0 && sent_seq == current_seq {
            return None;
        }
        let (deltas, from_seq) = {
            let subscription = self.subscriptions.get_mut(subscription_id)?;
            let from_seq = subscription.sent_seq;
            subscription.buffer_bytes = 0;
            let deltas = std::mem::take(&mut subscription.buffer);
            (deltas, from_seq)
        };
        let frame = self.make_frame(
            subscription_id,
            from_seq,
            current_seq,
            ConversationFramePayload::Deltas { deltas },
        );
        Some(self.reserve_frame(
            subscription_id,
            frame,
            false,
            TopicFrameDeliveryKind::Online,
        ))
    }

    /// `flush(subscriptionId)`: reserve + commit, returning the frame.
    pub fn flush(&mut self, subscription_id: &str) -> Option<ConversationTopicFrame> {
        let reservation = self.reserve_flush(subscription_id)?;
        if self.commit_reservation(&reservation) {
            Some(reservation.frame)
        } else {
            None
        }
    }

    /// `resyncReserved`: same-sub recovery from the client base, ignoring `sentSeq`.
    pub fn resync_reserved(
        &mut self,
        subscription_id: &str,
        request: ConversationResyncRequest,
    ) -> Option<ConversationSubscribeResult> {
        let subscription = self.subscriptions.get(subscription_id)?;
        let previous = ResyncPrevious {
            buffer: subscription.buffer.clone(),
            resync_required: subscription.resync_required,
            sent_seq: subscription.sent_seq,
            in_flight: subscription.in_flight.clone(),
        };
        {
            let subscription = self.subscriptions.get_mut(subscription_id)?;
            subscription.in_flight = None;
            subscription.buffer.clear();
            subscription.buffer_bytes = 0;
            subscription.resync_required = false;
        }
        let current_seq = self.current_seq();
        let resumable = match &request.base {
            Some(base) => {
                !request.force_snapshot
                    && base.log_epoch == self.log_epoch
                    && base.seq >= self.floor_seq
                    && base.seq <= current_seq
            }
            None => false,
        };
        if !resumable {
            {
                let subscription = self.subscriptions.get_mut(subscription_id)?;
                subscription.sent_seq = 0;
            }
            let snapshot = self.wire_snapshot_for_subscription(
                self.subscriptions
                    .get(subscription_id)
                    .expect("subscription exists"),
            );
            let frame = self.make_frame(
                subscription_id,
                0,
                current_seq,
                ConversationFramePayload::Snapshot { snapshot },
            );
            let reservation = self.reserve_frame(
                subscription_id,
                frame,
                false,
                TopicFrameDeliveryKind::Recovery,
            );
            if let Some(subscription) = self.subscriptions.get_mut(subscription_id) {
                subscription.resync_previous = Some(previous);
            }
            return Some(ConversationSubscribeResult {
                ack: self.ack_for(subscription_id, SubscribeMode::Snapshot),
                reservation: Some(reservation),
            });
        }
        let base = request.base.expect("resumable base");
        {
            let subscription = self.subscriptions.get_mut(subscription_id)?;
            subscription.sent_seq = base.seq;
        }
        let subscription = self.subscriptions.get(subscription_id)?;
        let replayed: Vec<ConversationDelta> = self
            .log
            .iter()
            .filter(|entry| entry.seq > base.seq)
            .flat_map(|entry| self.encode_deltas_for_subscription(&entry.deltas, subscription))
            .collect();
        let replay = coalesce_conversation_deltas(&replayed, WorkflowRunWireBounds::default());
        let frame = self.make_frame(
            subscription_id,
            base.seq,
            current_seq,
            ConversationFramePayload::Deltas { deltas: replay },
        );
        let reservation = self.reserve_frame(
            subscription_id,
            frame,
            false,
            TopicFrameDeliveryKind::Recovery,
        );
        if let Some(subscription) = self.subscriptions.get_mut(subscription_id) {
            subscription.resync_previous = Some(previous);
        }
        Some(ConversationSubscribeResult {
            ack: self.ack_for(subscription_id, SubscribeMode::Resume),
            reservation: Some(reservation),
        })
    }

    fn resync_rollback_locked(&mut self, subscription_id: &str, logical_frame_id: &str) -> bool {
        let limits = self.subscriber_buffer_limits();
        let Some(subscription) = self.subscriptions.get_mut(subscription_id) else {
            return false;
        };
        let matches = subscription
            .in_flight
            .as_ref()
            .map(|in_flight| in_flight.logical_frame_id == logical_frame_id)
            .unwrap_or(false);
        if !matches {
            return false;
        }
        let Some(previous) = subscription.resync_previous.take() else {
            return false;
        };
        let recovery_buffer = std::mem::take(&mut subscription.buffer);
        let recovery_resync_required = subscription.resync_required;
        let merged =
            append_conversation_subscriber_buffer(&previous.buffer, &recovery_buffer, limits);
        match merged {
            ConversationSubscriberBufferResult::Buffered {
                deltas,
                encoded_bytes,
            } if !previous.resync_required && !recovery_resync_required => {
                subscription.buffer = deltas;
                subscription.buffer_bytes = encoded_bytes;
                subscription.resync_required = false;
            }
            _ => {
                subscription.buffer.clear();
                subscription.buffer_bytes = 0;
                subscription.resync_required = true;
            }
        }
        subscription.sent_seq = previous.sent_seq;
        subscription.in_flight = previous.in_flight;
        true
    }

    /// Rollback of `resync_reserved` before commit: restores previous buffer/sentSeq/inFlight
    /// and merges deltas ingested during recovery.
    pub fn rollback_resync(&mut self, subscription_id: &str, logical_frame_id: &str) -> bool {
        self.resync_rollback_locked(subscription_id, logical_frame_id)
    }

    /// `resync(subscriptionId)`: overflow recovery snapshot (force snapshot, commit).
    pub fn resync(&mut self, subscription_id: &str) -> Option<ConversationTopicFrame> {
        let result = self.resync_reserved(
            subscription_id,
            ConversationResyncRequest {
                base: None,
                force_snapshot: true,
            },
        )?;
        let reservation = result.reservation?;
        if self.commit_reservation(&reservation) {
            Some(reservation.frame)
        } else {
            None
        }
    }

    /// `getRowsRange`: cursor-based rows pagination backed by full projection rows.
    pub fn get_rows_range(
        &self,
        params: &RowsRangeParams,
        delivery_profile: DeliveryProfileName,
    ) -> RowsRangeResult {
        let snapshot = &self.projection.snapshot;
        let limit = params.limit.clamp(1, limits::ROWS_RANGE_MAX_LIMIT as i64) as usize;
        let visible =
            filter_conversation_rows_for_profile(&snapshot.rows.window, delivery_profile.profile());
        let eligible: Vec<ConversationRow> = match params.before_row_id {
            Some(before) => visible
                .into_iter()
                .filter(|row| row.row_id() < before)
                .collect(),
            None => visible,
        };
        let rows: Vec<crate::rows::ConversationRowOrUnreadable> = if eligible.len() > limit {
            eligible[eligible.len() - limit..]
                .iter()
                .cloned()
                .map(crate::rows::ConversationRowOrUnreadable::Wire)
                .collect()
        } else {
            eligible
                .iter()
                .cloned()
                .map(crate::rows::ConversationRowOrUnreadable::Wire)
                .collect()
        };
        RowsRangeResult {
            rows,
            at_seq: snapshot.seq,
            at_revision: snapshot.revision,
            at_log_epoch: snapshot.log_epoch.clone(),
            has_more: eligible.len() > limit,
        }
    }

    /// `conversationPlans`: terminal `ExitPlanMode` tool rows with plan markdown, rowId desc.
    pub fn get_plans(&self) -> PlansResult {
        let snapshot = &self.projection.snapshot;
        let mut plans: Vec<ToolCallRow> = snapshot
            .rows
            .window
            .iter()
            .filter_map(|row| match row {
                ConversationRow::ToolCall(tool)
                    if tool.tool_name == "ExitPlanMode"
                        && matches!(
                            tool.status,
                            ToolCallStatus::Success
                                | ToolCallStatus::Error
                                | ToolCallStatus::Cancelled
                        )
                        && has_plan_markdown(tool) =>
                {
                    Some(tool.clone())
                }
                _ => None,
            })
            .collect();
        plans.sort_by_key(|plan| std::cmp::Reverse(plan.base.row_id));
        PlansResult {
            plans,
            at_seq: snapshot.seq,
            at_log_epoch: snapshot.log_epoch.clone(),
        }
    }

    /// Row lookup helper for tests/runtime.
    pub fn find_row(&self, row_id: i64) -> Option<&ConversationRow> {
        self.projection
            .snapshot
            .rows
            .window
            .iter()
            .find(|row| row.row_id() == row_id)
    }
}

fn delta_revision_placeholder(deltas: &mut [ConversationDelta], revision: f64) {
    if let Some(ConversationDelta::StateUpdated { patch }) = deltas.last_mut() {
        patch.revision = Some(revision);
    }
}

fn has_plan_markdown(row: &ToolCallRow) -> bool {
    if let Some(input) = &row.input {
        if input
            .get("plan")
            .and_then(Value::as_str)
            .map(|plan| !plan.trim().is_empty())
            .unwrap_or(false)
        {
            return true;
        }
    }
    if !row.input_text.trim().is_empty() {
        if let Ok(Value::Object(parsed)) = serde_json::from_str::<Value>(&row.input_text) {
            if parsed
                .get("plan")
                .and_then(Value::as_str)
                .map(|plan| !plan.trim().is_empty())
                .unwrap_or(false)
            {
                return true;
            }
        }
    }
    false
}

// ── SessionsIndexPublisher ──

#[derive(Debug, Clone)]
struct IndexLogEntry {
    seq: i64,
    delta: SessionsIndexDelta,
}

#[derive(Debug, Clone)]
struct InFlightIndexFrame {
    logical_frame_id: String,
    logical_frame_ordinal: i64,
    delivery_kind: TopicFrameDeliveryKind,
    frame: SessionsIndexTopicFrame,
}

#[derive(Debug, Clone)]
struct IndexResyncPrevious {
    sent_seq: i64,
    in_flight: Option<InFlightIndexFrame>,
}

#[derive(Debug, Clone)]
struct IndexSubscription {
    subscription_id: String,
    connection_id: String,
    sent_seq: i64,
    in_flight: Option<InFlightIndexFrame>,
    next_logical_frame_ordinal: i64,
    committed_frames: VecDeque<String>,
    previous_subscription: Option<Box<IndexSubscription>>,
    resync_previous: Option<IndexResyncPrevious>,
}

impl IndexSubscription {
    fn remembers_committed(&self, logical_frame_id: &str) -> bool {
        self.committed_frames
            .iter()
            .any(|id| id == logical_frame_id)
    }
    fn remember_committed(&mut self, logical_frame_id: String) {
        self.committed_frames.push_back(logical_frame_id);
        while self.committed_frames.len() > 64 {
            self.committed_frames.pop_front();
        }
    }
}

#[derive(Debug, Clone)]
pub struct IndexReservation {
    pub subscription_id: String,
    pub delivery_kind: TopicFrameDeliveryKind,
    pub logical_frame_id: String,
    pub logical_frame_ordinal: i64,
    pub frame: SessionsIndexTopicFrame,
}

#[derive(Debug, Clone)]
pub struct IndexSubscribeResult {
    pub ack: SubscribeAck,
    pub reservation: Option<IndexReservation>,
}

#[derive(Debug, Clone)]
pub struct IndexResyncRequest {
    pub base: Option<SubscribeBase>,
    pub force_snapshot: bool,
}

pub struct SessionsIndexPublisher {
    pub workspace_id: String,
    pub log_epoch: String,
    pub topic: String,
    pub projection: SessionsIndexProjection,
    current_seq: i64,
    delta_log: VecDeque<IndexLogEntry>,
    max_delta_log: usize,
    subscriptions: HashMap<String, IndexSubscription>,
    subscription_id_by_connection: HashMap<String, String>,
    next_subscription_serial: u64,
    next_logical_frame_serial: u64,
    now: NowFn,
}

impl SessionsIndexPublisher {
    pub fn new(
        workspace_id: impl Into<String>,
        log_epoch: impl Into<String>,
        now: Option<NowFn>,
    ) -> Self {
        let workspace_id = workspace_id.into();
        let log_epoch = log_epoch.into();
        let topic = sessions_index_topic(&workspace_id);
        let projection = SessionsIndexProjection::new(&workspace_id, &log_epoch);
        Self {
            workspace_id,
            log_epoch,
            topic,
            projection,
            current_seq: 0,
            delta_log: VecDeque::new(),
            max_delta_log: 512,
            subscriptions: HashMap::new(),
            subscription_id_by_connection: HashMap::new(),
            next_subscription_serial: 1,
            next_logical_frame_serial: 1,
            now: now.unwrap_or_else(|| Box::new(clock_now)),
        }
    }

    pub fn seq(&self) -> i64 {
        self.current_seq
    }

    pub fn seed(&mut self, summary: SessionSummary) {
        self.projection.seed(summary);
    }

    pub fn merge_missing_stored_summaries(&mut self, summaries: &[SessionSummary]) -> bool {
        let deltas: Vec<SessionsIndexDelta> = summaries
            .iter()
            .flat_map(|summary| self.projection.insert_seed_if_missing(summary.clone()))
            .collect();
        self.record(deltas)
    }

    pub fn ingest_conversation(
        &mut self,
        snapshot: &ConversationSnapshot,
        extra: &SessionSummaryDeriveExtra,
    ) -> bool {
        let deltas = self.projection.upsert_from_conversation(snapshot, extra);
        self.record(deltas)
    }

    pub fn remove_session(&mut self, session_id: &str) -> bool {
        let deltas = self.projection.remove(session_id);
        self.record(deltas)
    }

    fn record(&mut self, deltas: Vec<SessionsIndexDelta>) -> bool {
        if deltas.is_empty() {
            return false;
        }
        for delta in deltas {
            self.current_seq += 1;
            self.delta_log.push_back(IndexLogEntry {
                seq: self.current_seq,
                delta,
            });
        }
        while self.delta_log.len() > self.max_delta_log {
            self.delta_log.pop_front();
        }
        true
    }

    fn can_resume_from(&self, seq: i64) -> bool {
        if seq < 0 || seq > self.current_seq {
            return false;
        }
        if seq == self.current_seq {
            return true;
        }
        self.delta_log
            .iter()
            .find(|entry| entry.seq > seq)
            .map(|entry| entry.seq == seq + 1)
            .unwrap_or(false)
    }

    fn snapshot_frame(&mut self, subscription_id: &str) -> SessionsIndexTopicFrame {
        let sent_at = (self.now)();
        SessionsIndexTopicFrame {
            topic: self.topic.clone(),
            subscription_id: subscription_id.to_string(),
            from_seq: 0,
            to_seq: self.current_seq,
            sent_at,
            payload: SessionsIndexFramePayload::Snapshot {
                snapshot: self.projection.get_snapshot(),
            },
        }
    }

    fn empty_deltas_frame(&mut self, subscription_id: &str, seq: i64) -> SessionsIndexTopicFrame {
        let sent_at = (self.now)();
        SessionsIndexTopicFrame {
            topic: self.topic.clone(),
            subscription_id: subscription_id.to_string(),
            from_seq: seq,
            to_seq: seq,
            sent_at,
            payload: SessionsIndexFramePayload::Deltas { deltas: Vec::new() },
        }
    }

    fn reserve_frame(
        &mut self,
        subscription_id: &str,
        frame: SessionsIndexTopicFrame,
        delivery_kind: TopicFrameDeliveryKind,
    ) -> IndexReservation {
        let serial = self.next_logical_frame_serial;
        self.next_logical_frame_serial += 1;
        let logical_frame_id = format!("{subscription_id}-lf-{serial}");
        let subscription = self
            .subscriptions
            .get_mut(subscription_id)
            .expect("index subscription exists");
        let logical_frame_ordinal = subscription.next_logical_frame_ordinal;
        subscription.next_logical_frame_ordinal += 1;
        subscription.in_flight = Some(InFlightIndexFrame {
            logical_frame_id: logical_frame_id.clone(),
            logical_frame_ordinal,
            delivery_kind,
            frame: frame.clone(),
        });
        IndexReservation {
            subscription_id: subscription_id.to_string(),
            delivery_kind,
            logical_frame_id,
            logical_frame_ordinal,
            frame,
        }
    }

    fn reserve_delta_frame(
        &mut self,
        subscription_id: &str,
        delivery_kind: TopicFrameDeliveryKind,
    ) -> IndexReservation {
        let (sent_seq, pending) = {
            let subscription = self
                .subscriptions
                .get(subscription_id)
                .expect("index subscription exists");
            let pending: Vec<SessionsIndexDelta> = self
                .delta_log
                .iter()
                .filter(|entry| entry.seq > subscription.sent_seq)
                .map(|entry| entry.delta.clone())
                .collect();
            (subscription.sent_seq, pending)
        };
        let first_seq = self
            .delta_log
            .iter()
            .find(|entry| entry.seq > sent_seq)
            .map(|entry| entry.seq);
        if pending.is_empty() || first_seq != Some(sent_seq + 1) {
            let frame = self.snapshot_frame(subscription_id);
            return self.reserve_frame(subscription_id, frame, delivery_kind);
        }
        let sent_at = (self.now)();
        let frame = SessionsIndexTopicFrame {
            topic: self.topic.clone(),
            subscription_id: subscription_id.to_string(),
            from_seq: sent_seq,
            to_seq: self.current_seq,
            sent_at,
            payload: SessionsIndexFramePayload::Deltas { deltas: pending },
        };
        self.reserve_frame(subscription_id, frame, delivery_kind)
    }

    pub fn commit_reservation(&mut self, reservation: &IndexReservation) -> bool {
        let Some(subscription) = self.subscriptions.get_mut(&reservation.subscription_id) else {
            return false;
        };
        if subscription.remembers_committed(&reservation.logical_frame_id) {
            return true;
        }
        let matches = subscription
            .in_flight
            .as_ref()
            .map(|in_flight| in_flight.logical_frame_id == reservation.logical_frame_id)
            .unwrap_or(false);
        if !matches {
            return false;
        }
        let in_flight = subscription.in_flight.take().expect("in flight checked");
        subscription.sent_seq = in_flight.frame.to_seq;
        subscription.remember_committed(reservation.logical_frame_id.clone());
        true
    }

    fn ack_for(&self, subscription_id: &str, mode: SubscribeMode) -> SubscribeAck {
        SubscribeAck {
            subscription_id: subscription_id.to_string(),
            mode,
            log_epoch: self.log_epoch.clone(),
        }
    }

    pub fn subscribe(
        &mut self,
        connection_id: &str,
        base: Option<SubscribeBase>,
    ) -> IndexSubscribeResult {
        let result = self.subscribe_reserved(connection_id, base);
        if let Some(reservation) = &result.reservation {
            self.commit_reservation(reservation);
        }
        result
    }

    pub fn subscribe_reserved(
        &mut self,
        connection_id: &str,
        base: Option<SubscribeBase>,
    ) -> IndexSubscribeResult {
        let previous_id = self
            .subscription_id_by_connection
            .get(connection_id)
            .cloned();
        let previous_subscription = previous_id
            .as_ref()
            .and_then(|id| self.subscriptions.remove(id));
        let subscription_id = format!("six-{}-{}", self.log_epoch, self.next_subscription_serial);
        self.next_subscription_serial += 1;
        let subscription = IndexSubscription {
            subscription_id: subscription_id.clone(),
            connection_id: connection_id.to_string(),
            sent_seq: 0,
            in_flight: None,
            next_logical_frame_ordinal: 1,
            committed_frames: VecDeque::new(),
            previous_subscription: previous_subscription.map(Box::new),
            resync_previous: None,
        };
        self.subscriptions
            .insert(subscription_id.clone(), subscription);
        self.subscription_id_by_connection
            .insert(connection_id.to_string(), subscription_id.clone());
        let can_resume = base
            .as_ref()
            .map(|base| base.log_epoch == self.log_epoch && self.can_resume_from(base.seq))
            .unwrap_or(false);
        if can_resume {
            let base = base.expect("can_resume implies base");
            self.subscriptions
                .get_mut(&subscription_id)
                .expect("subscription exists")
                .sent_seq = base.seq;
            let reservation = if base.seq == self.current_seq {
                None
            } else {
                Some(self.reserve_delta_frame(&subscription_id, TopicFrameDeliveryKind::Initial))
            };
            return IndexSubscribeResult {
                ack: self.ack_for(&subscription_id, SubscribeMode::Resume),
                reservation,
            };
        }
        let frame = self.snapshot_frame(&subscription_id);
        let reservation =
            self.reserve_frame(&subscription_id, frame, TopicFrameDeliveryKind::Initial);
        IndexSubscribeResult {
            ack: self.ack_for(&subscription_id, SubscribeMode::Snapshot),
            reservation: Some(reservation),
        }
    }

    pub fn rollback_subscription(&mut self, subscription_id: &str) -> bool {
        let Some(subscription) = self.subscriptions.get(subscription_id) else {
            return false;
        };
        if subscription
            .in_flight
            .as_ref()
            .map(|in_flight| subscription.remembers_committed(&in_flight.logical_frame_id))
            .unwrap_or(true)
        {
            return false;
        }
        let Some(subscription) = self.subscriptions.remove(subscription_id) else {
            return false;
        };
        if self
            .subscription_id_by_connection
            .get(&subscription.connection_id)
            .map(|id| id == subscription_id)
            .unwrap_or(false)
        {
            self.subscription_id_by_connection
                .remove(&subscription.connection_id);
        }
        if let Some(previous) = subscription.previous_subscription {
            let previous = *previous;
            let previous_id = previous.subscription_id.clone();
            let connection_id = previous.connection_id.clone();
            self.subscriptions.insert(previous_id.clone(), previous);
            self.subscription_id_by_connection
                .insert(connection_id, previous_id);
        }
        true
    }

    pub fn resync_reserved(
        &mut self,
        subscription_id: &str,
        request: IndexResyncRequest,
    ) -> Option<IndexSubscribeResult> {
        let previous = {
            let subscription = self.subscriptions.get(subscription_id)?;
            IndexResyncPrevious {
                sent_seq: subscription.sent_seq,
                in_flight: subscription.in_flight.clone(),
            }
        };
        {
            let subscription = self.subscriptions.get_mut(subscription_id)?;
            subscription.in_flight = None;
            subscription.resync_previous = Some(previous);
        }
        let can_resume = match &request.base {
            Some(base) => {
                !request.force_snapshot
                    && base.log_epoch == self.log_epoch
                    && self.can_resume_from(base.seq)
            }
            None => false,
        };
        if can_resume {
            let base = request.base.expect("can_resume implies base");
            self.subscriptions.get_mut(subscription_id)?.sent_seq = base.seq;
            let reservation = if base.seq == self.current_seq {
                let frame = self.empty_deltas_frame(subscription_id, base.seq);
                self.reserve_frame(subscription_id, frame, TopicFrameDeliveryKind::Recovery)
            } else {
                self.reserve_delta_frame(subscription_id, TopicFrameDeliveryKind::Recovery)
            };
            return Some(IndexSubscribeResult {
                ack: self.ack_for(subscription_id, SubscribeMode::Resume),
                reservation: Some(reservation),
            });
        }
        self.subscriptions.get_mut(subscription_id)?.sent_seq = 0;
        let frame = self.snapshot_frame(subscription_id);
        let reservation =
            self.reserve_frame(subscription_id, frame, TopicFrameDeliveryKind::Recovery);
        Some(IndexSubscribeResult {
            ack: self.ack_for(subscription_id, SubscribeMode::Snapshot),
            reservation: Some(reservation),
        })
    }

    pub fn rollback_resync(&mut self, subscription_id: &str, logical_frame_id: &str) -> bool {
        let Some(subscription) = self.subscriptions.get_mut(subscription_id) else {
            return false;
        };
        let matches = subscription
            .in_flight
            .as_ref()
            .map(|in_flight| in_flight.logical_frame_id == logical_frame_id)
            .unwrap_or(false);
        if !matches {
            return false;
        }
        let Some(previous) = subscription.resync_previous.take() else {
            return false;
        };
        subscription.sent_seq = previous.sent_seq;
        subscription.in_flight = previous.in_flight;
        true
    }

    pub fn unsubscribe(&mut self, subscription_id: &str, connection_id: Option<&str>) {
        let Some(subscription) = self.subscriptions.get(subscription_id) else {
            return;
        };
        if let Some(connection_id) = connection_id {
            if subscription.connection_id != connection_id {
                return;
            }
        }
        if let Some(removed) = self.subscriptions.remove(subscription_id) {
            if self
                .subscription_id_by_connection
                .get(&removed.connection_id)
                .map(|id| id == subscription_id)
                .unwrap_or(false)
            {
                self.subscription_id_by_connection
                    .remove(&removed.connection_id);
            }
        }
    }

    pub fn has_subscription(&self, subscription_id: &str, connection_id: Option<&str>) -> bool {
        self.subscriptions
            .get(subscription_id)
            .map(|subscription| {
                connection_id
                    .map(|id| subscription.connection_id == id)
                    .unwrap_or(true)
            })
            .unwrap_or(false)
    }

    pub fn has_subscribers(&self) -> bool {
        !self.subscriptions.is_empty()
    }

    pub fn subscription_ids(&self) -> Vec<String> {
        self.subscriptions.keys().cloned().collect()
    }

    pub fn connection_id_for_subscription(&self, subscription_id: &str) -> Option<&str> {
        self.subscriptions
            .get(subscription_id)
            .map(|subscription| subscription.connection_id.as_str())
    }

    pub fn subscription_sent_seq(&self, subscription_id: &str) -> Option<i64> {
        self.subscriptions
            .get(subscription_id)
            .map(|subscription| subscription.sent_seq)
    }

    pub fn reserve_flush(&mut self, subscription_id: &str) -> Option<IndexReservation> {
        let in_flight = self.subscriptions.get(subscription_id)?.in_flight.clone();
        if let Some(in_flight) = in_flight {
            return Some(IndexReservation {
                subscription_id: subscription_id.to_string(),
                delivery_kind: in_flight.delivery_kind,
                logical_frame_id: in_flight.logical_frame_id,
                logical_frame_ordinal: in_flight.logical_frame_ordinal,
                frame: in_flight.frame,
            });
        }
        let sent_seq = self.subscriptions.get(subscription_id)?.sent_seq;
        if sent_seq >= self.current_seq {
            return None;
        }
        Some(self.reserve_delta_frame(subscription_id, TopicFrameDeliveryKind::Online))
    }

    pub fn flush(&mut self, subscription_id: &str) -> Option<SessionsIndexTopicFrame> {
        let reservation = self.reserve_flush(subscription_id)?;
        if self.commit_reservation(&reservation) {
            Some(reservation.frame)
        } else {
            None
        }
    }

    pub fn resync(
        &mut self,
        subscription_id: &str,
        request: IndexResyncRequest,
    ) -> Option<SessionsIndexTopicFrame> {
        let result = self.resync_reserved(subscription_id, request)?;
        let reservation = result.reservation?;
        if self.commit_reservation(&reservation) {
            Some(reservation.frame)
        } else {
            None
        }
    }
}

// ── WorkspaceConfigPublisher ──

#[derive(Debug, Clone)]
struct ConfigLogEntry {
    seq: i64,
    delta: WorkspaceConfigDelta,
}

#[derive(Debug, Clone)]
struct InFlightConfigFrame {
    logical_frame_id: String,
    logical_frame_ordinal: i64,
    delivery_kind: TopicFrameDeliveryKind,
    frame: WorkspaceConfigTopicFrame,
}

#[derive(Debug, Clone)]
struct ConfigResyncPrevious {
    sent_seq: i64,
    in_flight: Option<InFlightConfigFrame>,
}

#[derive(Debug, Clone)]
struct ConfigSubscription {
    subscription_id: String,
    connection_id: String,
    sent_seq: i64,
    in_flight: Option<InFlightConfigFrame>,
    next_logical_frame_ordinal: i64,
    committed_frames: VecDeque<String>,
    previous_subscription: Option<Box<ConfigSubscription>>,
    resync_previous: Option<ConfigResyncPrevious>,
}

impl ConfigSubscription {
    fn remembers_committed(&self, logical_frame_id: &str) -> bool {
        self.committed_frames
            .iter()
            .any(|id| id == logical_frame_id)
    }
    fn remember_committed(&mut self, logical_frame_id: String) {
        self.committed_frames.push_back(logical_frame_id);
        while self.committed_frames.len() > 64 {
            self.committed_frames.pop_front();
        }
    }
}

#[derive(Debug, Clone)]
pub struct ConfigReservation {
    pub subscription_id: String,
    pub delivery_kind: TopicFrameDeliveryKind,
    pub logical_frame_id: String,
    pub logical_frame_ordinal: i64,
    pub frame: WorkspaceConfigTopicFrame,
}

#[derive(Debug, Clone)]
pub struct ConfigSubscribeResult {
    pub ack: SubscribeAck,
    pub reservation: Option<ConfigReservation>,
}

#[derive(Debug, Clone)]
pub struct ConfigResyncRequest {
    pub base: Option<SubscribeBase>,
    pub force_snapshot: bool,
}

pub struct WorkspaceConfigPublisher {
    pub workspace_id: String,
    pub log_epoch: String,
    pub topic: String,
    state: WorkspaceConfigState,
    current_seq: i64,
    delta_log: VecDeque<ConfigLogEntry>,
    max_delta_log: usize,
    subscriptions: HashMap<String, ConfigSubscription>,
    subscription_id_by_connection: HashMap<String, String>,
    next_subscription_serial: u64,
    next_logical_frame_serial: u64,
    now: NowFn,
}

impl WorkspaceConfigPublisher {
    pub fn new(
        workspace_id: impl Into<String>,
        log_epoch: impl Into<String>,
        now: Option<NowFn>,
    ) -> Self {
        let workspace_id = workspace_id.into();
        let log_epoch = log_epoch.into();
        let topic = workspace_config_topic(&workspace_id);
        Self {
            workspace_id,
            log_epoch,
            topic,
            state: WorkspaceConfigState::default(),
            current_seq: 0,
            delta_log: VecDeque::new(),
            max_delta_log: 32,
            subscriptions: HashMap::new(),
            subscription_id_by_connection: HashMap::new(),
            next_subscription_serial: 1,
            next_logical_frame_serial: 1,
            now: now.unwrap_or_else(|| Box::new(clock_now)),
        }
    }

    pub fn seq(&self) -> i64 {
        self.current_seq
    }

    pub fn get_state(&self) -> &WorkspaceConfigState {
        &self.state
    }

    /// `publish(state)`: deep JSON equality conflation; returns whether anything changed.
    pub fn publish(&mut self, state: WorkspaceConfigState) -> bool {
        let equal = serde_json::to_value(&self.state).ok() == serde_json::to_value(&state).ok();
        if equal {
            return false;
        }
        self.state = state.clone();
        self.current_seq += 1;
        self.delta_log.push_back(ConfigLogEntry {
            seq: self.current_seq,
            delta: WorkspaceConfigDelta::ConfigUpdated { config: state },
        });
        while self.delta_log.len() > self.max_delta_log {
            self.delta_log.pop_front();
        }
        true
    }

    fn can_resume_from(&self, seq: i64) -> bool {
        if seq < 0 || seq > self.current_seq {
            return false;
        }
        if seq == self.current_seq {
            return true;
        }
        self.delta_log
            .iter()
            .find(|entry| entry.seq > seq)
            .map(|entry| entry.seq == seq + 1)
            .unwrap_or(false)
    }

    fn snapshot_frame(&mut self, subscription_id: &str) -> WorkspaceConfigTopicFrame {
        let sent_at = (self.now)();
        WorkspaceConfigTopicFrame {
            topic: self.topic.clone(),
            subscription_id: subscription_id.to_string(),
            from_seq: 0,
            to_seq: self.current_seq,
            sent_at,
            payload: WorkspaceConfigFramePayload::Snapshot {
                snapshot: crate::workspace_config::WorkspaceConfigSnapshot {
                    protocol_version: 1,
                    workspace_id: self.workspace_id.clone(),
                    log_epoch: self.log_epoch.clone(),
                    config: self.state.clone(),
                },
            },
        }
    }

    fn empty_deltas_frame(&mut self, subscription_id: &str, seq: i64) -> WorkspaceConfigTopicFrame {
        let sent_at = (self.now)();
        WorkspaceConfigTopicFrame {
            topic: self.topic.clone(),
            subscription_id: subscription_id.to_string(),
            from_seq: seq,
            to_seq: seq,
            sent_at,
            payload: WorkspaceConfigFramePayload::Deltas { deltas: Vec::new() },
        }
    }

    fn reserve_frame(
        &mut self,
        subscription_id: &str,
        frame: WorkspaceConfigTopicFrame,
        delivery_kind: TopicFrameDeliveryKind,
    ) -> ConfigReservation {
        let serial = self.next_logical_frame_serial;
        self.next_logical_frame_serial += 1;
        let logical_frame_id = format!("{subscription_id}-lf-{serial}");
        let subscription = self
            .subscriptions
            .get_mut(subscription_id)
            .expect("config subscription exists");
        let logical_frame_ordinal = subscription.next_logical_frame_ordinal;
        subscription.next_logical_frame_ordinal += 1;
        subscription.in_flight = Some(InFlightConfigFrame {
            logical_frame_id: logical_frame_id.clone(),
            logical_frame_ordinal,
            delivery_kind,
            frame: frame.clone(),
        });
        ConfigReservation {
            subscription_id: subscription_id.to_string(),
            delivery_kind,
            logical_frame_id,
            logical_frame_ordinal,
            frame,
        }
    }

    fn reserve_delta_frame(
        &mut self,
        subscription_id: &str,
        delivery_kind: TopicFrameDeliveryKind,
    ) -> ConfigReservation {
        let (sent_seq, pending): (i64, Vec<WorkspaceConfigDelta>) = {
            let subscription = self
                .subscriptions
                .get(subscription_id)
                .expect("config subscription exists");
            let pending = self
                .delta_log
                .iter()
                .filter(|entry| entry.seq > subscription.sent_seq)
                .map(|entry| entry.delta.clone())
                .collect();
            (subscription.sent_seq, pending)
        };
        let first_seq = self
            .delta_log
            .iter()
            .find(|entry| entry.seq > sent_seq)
            .map(|entry| entry.seq);
        if pending.is_empty() || first_seq != Some(sent_seq + 1) {
            let frame = self.snapshot_frame(subscription_id);
            return self.reserve_frame(subscription_id, frame, delivery_kind);
        }
        let sent_at = (self.now)();
        let frame = WorkspaceConfigTopicFrame {
            topic: self.topic.clone(),
            subscription_id: subscription_id.to_string(),
            from_seq: sent_seq,
            to_seq: self.current_seq,
            sent_at,
            payload: WorkspaceConfigFramePayload::Deltas { deltas: pending },
        };
        self.reserve_frame(subscription_id, frame, delivery_kind)
    }

    pub fn commit_reservation(&mut self, reservation: &ConfigReservation) -> bool {
        let Some(subscription) = self.subscriptions.get_mut(&reservation.subscription_id) else {
            return false;
        };
        if subscription.remembers_committed(&reservation.logical_frame_id) {
            return true;
        }
        let matches = subscription
            .in_flight
            .as_ref()
            .map(|in_flight| in_flight.logical_frame_id == reservation.logical_frame_id)
            .unwrap_or(false);
        if !matches {
            return false;
        }
        let in_flight = subscription.in_flight.take().expect("in flight checked");
        subscription.sent_seq = in_flight.frame.to_seq;
        subscription.remember_committed(reservation.logical_frame_id.clone());
        true
    }

    fn ack_for(&self, subscription_id: &str, mode: SubscribeMode) -> SubscribeAck {
        SubscribeAck {
            subscription_id: subscription_id.to_string(),
            mode,
            log_epoch: self.log_epoch.clone(),
        }
    }

    pub fn subscribe(
        &mut self,
        connection_id: &str,
        base: Option<SubscribeBase>,
    ) -> ConfigSubscribeResult {
        let result = self.subscribe_reserved(connection_id, base);
        if let Some(reservation) = &result.reservation {
            self.commit_reservation(reservation);
        }
        result
    }

    pub fn subscribe_reserved(
        &mut self,
        connection_id: &str,
        base: Option<SubscribeBase>,
    ) -> ConfigSubscribeResult {
        let previous_id = self
            .subscription_id_by_connection
            .get(connection_id)
            .cloned();
        let previous_subscription = previous_id
            .as_ref()
            .and_then(|id| self.subscriptions.remove(id));
        let subscription_id = format!("wcs-{}-{}", self.log_epoch, self.next_subscription_serial);
        self.next_subscription_serial += 1;
        let subscription = ConfigSubscription {
            subscription_id: subscription_id.clone(),
            connection_id: connection_id.to_string(),
            sent_seq: 0,
            in_flight: None,
            next_logical_frame_ordinal: 1,
            committed_frames: VecDeque::new(),
            previous_subscription: previous_subscription.map(Box::new),
            resync_previous: None,
        };
        self.subscriptions
            .insert(subscription_id.clone(), subscription);
        self.subscription_id_by_connection
            .insert(connection_id.to_string(), subscription_id.clone());
        let can_resume = base
            .as_ref()
            .map(|base| base.log_epoch == self.log_epoch && self.can_resume_from(base.seq))
            .unwrap_or(false);
        if can_resume {
            let base = base.expect("can_resume implies base");
            self.subscriptions
                .get_mut(&subscription_id)
                .expect("subscription exists")
                .sent_seq = base.seq;
            let reservation = if base.seq == self.current_seq {
                None
            } else {
                Some(self.reserve_delta_frame(&subscription_id, TopicFrameDeliveryKind::Initial))
            };
            return ConfigSubscribeResult {
                ack: self.ack_for(&subscription_id, SubscribeMode::Resume),
                reservation,
            };
        }
        let frame = self.snapshot_frame(&subscription_id);
        let reservation =
            self.reserve_frame(&subscription_id, frame, TopicFrameDeliveryKind::Initial);
        ConfigSubscribeResult {
            ack: self.ack_for(&subscription_id, SubscribeMode::Snapshot),
            reservation: Some(reservation),
        }
    }

    pub fn rollback_subscription(&mut self, subscription_id: &str) -> bool {
        let Some(subscription) = self.subscriptions.get(subscription_id) else {
            return false;
        };
        if subscription
            .in_flight
            .as_ref()
            .map(|in_flight| subscription.remembers_committed(&in_flight.logical_frame_id))
            .unwrap_or(true)
        {
            return false;
        }
        let Some(subscription) = self.subscriptions.remove(subscription_id) else {
            return false;
        };
        if self
            .subscription_id_by_connection
            .get(&subscription.connection_id)
            .map(|id| id == subscription_id)
            .unwrap_or(false)
        {
            self.subscription_id_by_connection
                .remove(&subscription.connection_id);
        }
        if let Some(previous) = subscription.previous_subscription {
            let previous = *previous;
            let previous_id = previous.subscription_id.clone();
            let connection_id = previous.connection_id.clone();
            self.subscriptions.insert(previous_id.clone(), previous);
            self.subscription_id_by_connection
                .insert(connection_id, previous_id);
        }
        true
    }

    pub fn resync_reserved(
        &mut self,
        subscription_id: &str,
        request: ConfigResyncRequest,
    ) -> Option<ConfigSubscribeResult> {
        let previous = {
            let subscription = self.subscriptions.get(subscription_id)?;
            ConfigResyncPrevious {
                sent_seq: subscription.sent_seq,
                in_flight: subscription.in_flight.clone(),
            }
        };
        {
            let subscription = self.subscriptions.get_mut(subscription_id)?;
            subscription.in_flight = None;
            subscription.resync_previous = Some(previous);
        }
        let can_resume = match &request.base {
            Some(base) => {
                !request.force_snapshot
                    && base.log_epoch == self.log_epoch
                    && self.can_resume_from(base.seq)
            }
            None => false,
        };
        if can_resume {
            let base = request.base.expect("can_resume implies base");
            self.subscriptions.get_mut(subscription_id)?.sent_seq = base.seq;
            let reservation = if base.seq == self.current_seq {
                let frame = self.empty_deltas_frame(subscription_id, base.seq);
                self.reserve_frame(subscription_id, frame, TopicFrameDeliveryKind::Recovery)
            } else {
                self.reserve_delta_frame(subscription_id, TopicFrameDeliveryKind::Recovery)
            };
            return Some(ConfigSubscribeResult {
                ack: self.ack_for(subscription_id, SubscribeMode::Resume),
                reservation: Some(reservation),
            });
        }
        self.subscriptions.get_mut(subscription_id)?.sent_seq = 0;
        let frame = self.snapshot_frame(subscription_id);
        let reservation =
            self.reserve_frame(subscription_id, frame, TopicFrameDeliveryKind::Recovery);
        Some(ConfigSubscribeResult {
            ack: self.ack_for(subscription_id, SubscribeMode::Snapshot),
            reservation: Some(reservation),
        })
    }

    pub fn rollback_resync(&mut self, subscription_id: &str, logical_frame_id: &str) -> bool {
        let Some(subscription) = self.subscriptions.get_mut(subscription_id) else {
            return false;
        };
        let matches = subscription
            .in_flight
            .as_ref()
            .map(|in_flight| in_flight.logical_frame_id == logical_frame_id)
            .unwrap_or(false);
        if !matches {
            return false;
        }
        let Some(previous) = subscription.resync_previous.take() else {
            return false;
        };
        subscription.sent_seq = previous.sent_seq;
        subscription.in_flight = previous.in_flight;
        true
    }

    pub fn unsubscribe(&mut self, subscription_id: &str, connection_id: Option<&str>) {
        let Some(subscription) = self.subscriptions.get(subscription_id) else {
            return;
        };
        if let Some(connection_id) = connection_id {
            if subscription.connection_id != connection_id {
                return;
            }
        }
        if let Some(removed) = self.subscriptions.remove(subscription_id) {
            if self
                .subscription_id_by_connection
                .get(&removed.connection_id)
                .map(|id| id == subscription_id)
                .unwrap_or(false)
            {
                self.subscription_id_by_connection
                    .remove(&removed.connection_id);
            }
        }
    }

    pub fn has_subscription(&self, subscription_id: &str, connection_id: Option<&str>) -> bool {
        self.subscriptions
            .get(subscription_id)
            .map(|subscription| {
                connection_id
                    .map(|id| subscription.connection_id == id)
                    .unwrap_or(true)
            })
            .unwrap_or(false)
    }

    pub fn has_subscribers(&self) -> bool {
        !self.subscriptions.is_empty()
    }

    pub fn subscription_ids(&self) -> Vec<String> {
        self.subscriptions.keys().cloned().collect()
    }

    pub fn connection_id_for_subscription(&self, subscription_id: &str) -> Option<&str> {
        self.subscriptions
            .get(subscription_id)
            .map(|subscription| subscription.connection_id.as_str())
    }

    pub fn subscription_sent_seq(&self, subscription_id: &str) -> Option<i64> {
        self.subscriptions
            .get(subscription_id)
            .map(|subscription| subscription.sent_seq)
    }

    pub fn reserve_flush(&mut self, subscription_id: &str) -> Option<ConfigReservation> {
        let in_flight = self.subscriptions.get(subscription_id)?.in_flight.clone();
        if let Some(in_flight) = in_flight {
            return Some(ConfigReservation {
                subscription_id: subscription_id.to_string(),
                delivery_kind: in_flight.delivery_kind,
                logical_frame_id: in_flight.logical_frame_id,
                logical_frame_ordinal: in_flight.logical_frame_ordinal,
                frame: in_flight.frame,
            });
        }
        let sent_seq = self.subscriptions.get(subscription_id)?.sent_seq;
        if sent_seq >= self.current_seq {
            return None;
        }
        Some(self.reserve_delta_frame(subscription_id, TopicFrameDeliveryKind::Online))
    }

    pub fn flush(&mut self, subscription_id: &str) -> Option<WorkspaceConfigTopicFrame> {
        let reservation = self.reserve_flush(subscription_id)?;
        if self.commit_reservation(&reservation) {
            Some(reservation.frame)
        } else {
            None
        }
    }

    pub fn resync(
        &mut self,
        subscription_id: &str,
        request: ConfigResyncRequest,
    ) -> Option<WorkspaceConfigTopicFrame> {
        let result = self.resync_reserved(subscription_id, request)?;
        let reservation = result.reservation?;
        if self.commit_reservation(&reservation) {
            Some(reservation.frame)
        } else {
            None
        }
    }
}
