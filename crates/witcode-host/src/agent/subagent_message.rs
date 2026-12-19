//! Native `SendMessage` / subagent message protocol (SPEC §8.2 / §8.3).
//!
//! This module defines the wire-neutral data contract for subagent-to-subagent
//! messages and the in-memory state machine that enforces it. It is the
//! foundation for later background/registry work; it does **not** spawn
//! agents, run turns, mirror approvals, or grant any permission.
//!
//! Design invariants (fail-closed):
//!
//! - Every envelope has a stable `message_id`, a monotonic `seq` per
//!   `(from.agent_id, to.agent_id)` pair, a `session_id` binding and a
//!   `task_id`/`execution_id` binding. Validation never infers or repairs
//!   missing identity fields.
//! - Only addresses present in the [`SubagentMessageBroker`] participant table
//!   may send or receive. Unknown recipients, cross-session delivery, stale
//!   generations, terminated tasks and expired messages are explicit
//!   [`AckStatus::Rejected`] results with a machine-readable
//!   [`RejectReason`] — never a fake success.
//! - `message_id` deduplication is idempotent: repeating a message returns
//!   `duplicate` and cannot create a second inbox entry.
//! - Participant registration and participant termination are separate,
//!   explicit operations. This module never approves a subagent or widens a
//!   tool scope; approval and permission flows remain untouched.
//! - Snapshots are plain serializable data for the future persistent task
//!   registry; restoring them rebuilds dedup/inbox/sequence state verbatim
//!   without executing messages.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use chrono::{DateTime, SecondsFormat, Utc};
use serde::{Deserialize, Serialize};

use crate::agent::subagent::{BackgroundTaskNotification, SubagentTaskStatus};

/// Default maximum messages queued for one receiver.
pub const DEFAULT_INBOX_CAPACITY: usize = 64;
/// Default time-to-live of an envelope when the caller does not specify one.
pub const DEFAULT_MESSAGE_TTL: Duration = Duration::from_secs(10 * 60);

fn now_rfc3339() -> String {
    let now: DateTime<Utc> = Utc::now();
    now.to_rfc3339_opts(SecondsFormat::Millis, true)
}

fn parse_timestamp(value: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(value)
        .ok()
        .map(|date| date.with_timezone(&Utc))
}

fn elapsed_millis(value: &str) -> Option<u64> {
    parse_timestamp(value).and_then(|created| {
        let now = Utc::now().signed_duration_since(created);
        u64::try_from(now.num_milliseconds()).ok()
    })
}

/// Delivery class. `control` outranks `steer`, which outranks `inform`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeliveryClass {
    Control,
    Steer,
    Inform,
}

impl DeliveryClass {
    /// Stable lowercase code used by the protocol wire.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Control => "control",
            Self::Steer => "steer",
            Self::Inform => "inform",
        }
    }

    /// Higher values are drained first across senders; FIFO is preserved
    /// inside one `(from, to)` pair.
    pub fn priority(self) -> u8 {
        match self {
            Self::Control => 2,
            Self::Steer => 1,
            Self::Inform => 0,
        }
    }

    /// `immediate` is reserved for control messages per SPEC §8.3.
    pub fn allows_point(self, point: DeliveryPoint) -> bool {
        point != DeliveryPoint::Immediate || self == Self::Control
    }
}

/// Point at which a queued message is drained into the receiver's turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeliveryPoint {
    AfterToolBatch,
    NextModelCall,
    Immediate,
}

impl DeliveryPoint {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::AfterToolBatch => "after_tool_batch",
            Self::NextModelCall => "next_model_call",
            Self::Immediate => "immediate",
        }
    }
}

/// Stable identity of a subagent (or the parent agent) for one generation.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct AgentAddress {
    pub session_id: String,
    pub agent_id: String,
    pub generation: u32,
}

impl AgentAddress {
    pub fn new(
        session_id: impl Into<String>,
        agent_id: impl Into<String>,
        generation: u32,
    ) -> Self {
        Self {
            session_id: session_id.into(),
            agent_id: agent_id.into(),
            generation,
        }
    }

    pub fn is_valid(&self) -> bool {
        !self.session_id.trim().is_empty()
            && !self.agent_id.trim().is_empty()
            && self.generation > 0
    }
}

/// Body part. `data` is intentionally structured JSON — never flattened into
/// a display string by this protocol layer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum MessagePart {
    Text {
        text: String,
    },
    Data {
        data: serde_json::Value,
    },
    Url {
        url: String,
        media_type: Option<String>,
    },
}

/// Business payload carried by an envelope.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentPayloadKind {
    Task,
    Info,
    Question,
    Answer,
    Control,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct AgentPayload {
    pub kind: AgentPayloadKind,
    pub parts: Vec<MessagePart>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub artifact_refs: Vec<String>,
}

/// Wire envelope. All stable identifiers are caller-supplied and validated;
/// the broker never synthesizes an identity for an unregistered participant.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct AgentMessageEnvelope {
    pub message_id: String,
    pub seq: u64,
    pub from: AgentAddress,
    pub to: AgentAddress,
    pub class: DeliveryClass,
    pub point: DeliveryPoint,
    pub body: AgentPayload,
    pub created_at: String,
    pub ttl_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub correlation_id: Option<String>,
    /// Task identity of the recipient — binds delivery to a live task.
    pub task_id: String,
    /// Execution identity of the recipient — binds delivery to one run.
    pub execution_id: String,
    /// Short human-readable preview; never used as an authorization token.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
}

impl AgentMessageEnvelope {
    pub fn is_expired(&self) -> bool {
        elapsed_millis(&self.created_at).is_some_and(|age| age >= self.ttl_ms)
    }
}

/// Machine-readable rejection reason. Mirrors SPEC §8.3 `RejectReason` and
/// adds the explicit fail-closed cases needed by the native host.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RejectReason {
    /// Recipient not registered / name resolution failed.
    UnknownRecipient,
    /// Recipient generation no longer matches the live task.
    StaleGeneration,
    /// Recipient currently has no turn that can drain messages.
    NoActiveTurn,
    /// Recipient task has been finished/killed/failed or was never reserved.
    AgentStopped,
    /// Sender is not a registered participant or lacks send authorization.
    NotAllowed,
    /// Cross-session delivery attempt.
    CrossSession,
    /// Envelope TTL elapsed.
    Expired,
    /// `message_id` already accepted for this `(from, to)` pair.
    Duplicate,
    /// Bounded inbox is full (inform messages may be dropped, control never).
    InboxFull,
    /// Structurally invalid envelope / illegal class+point combination.
    InvalidEnvelope,
    /// Wire sequence does not match the next expected `seq` for this pair.
    OutOfOrder,
}

impl RejectReason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::UnknownRecipient => "unknown_recipient",
            Self::StaleGeneration => "stale_generation",
            Self::NoActiveTurn => "no_active_turn",
            Self::AgentStopped => "agent_stopped",
            Self::NotAllowed => "not_allowed",
            Self::CrossSession => "cross_session",
            Self::Expired => "expired",
            Self::Duplicate => "duplicate",
            Self::InboxFull => "inbox_full",
            Self::InvalidEnvelope => "invalid_envelope",
            Self::OutOfOrder => "out_of_order",
        }
    }
}

impl std::fmt::Display for RejectReason {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// Structured acknowledgement returned for every `send` attempt.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum MessageAck {
    Queued {
        message_id: String,
        seq: u64,
        point: DeliveryPoint,
    },
    Delivered {
        message_id: String,
        seq: u64,
    },
    Rejected {
        message_id: Option<String>,
        reason: RejectReason,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        retry_after_ms: Option<u64>,
    },
}

impl MessageAck {
    pub fn accepted(&self) -> bool {
        matches!(self, Self::Queued { .. } | Self::Delivered { .. })
    }

    pub fn reason(&self) -> Option<RejectReason> {
        match self {
            Self::Rejected { reason, .. } => Some(*reason),
            _ => None,
        }
    }
}

/// State of a registered participant. Termination is explicit; sending to a
/// non-running participant is rejected with `agent_stopped`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ParticipantState {
    Running,
    Finished,
    Killed,
    Failed,
}

impl ParticipantState {
    pub fn is_running(self) -> bool {
        self == Self::Running
    }
}

/// Task identity registered with a participant. Registration is the only way
/// to make an address deliverable; the broker does not guess generations.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct Participant {
    pub address: AgentAddress,
    pub task_id: String,
    pub execution_id: String,
    pub state: ParticipantState,
    /// Whether this participant has a turn that can currently drain messages.
    pub has_active_turn: bool,
}

/// Queued message with the wall-clock time it entered the inbox.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct QueuedMessage {
    pub envelope: AgentMessageEnvelope,
    pub queued_at: String,
}

/// Snapshot of all broker state. Plain data only: no approval state, no tool
/// grants, no executable payloads. Suitable for a future persistent registry.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct MessageBrokerSnapshot {
    pub participants: Vec<Participant>,
    pub queued: BTreeMap<String, Vec<QueuedMessage>>,
    pub seen_ids: BTreeMap<String, BTreeMap<String, String>>,
    pub next_seq: BTreeMap<String, u64>,
    pub dead_letters: Vec<DeadLetter>,
    pub inbox_capacity: usize,
    pub default_ttl_ms: u64,
}

/// Message moved to `agent/message-dead` because it expired or was rejected
/// terminally. Contains only metadata plus the body for later operator review.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct DeadLetter {
    pub message_id: String,
    pub reason: RejectReason,
    pub envelope: AgentMessageEnvelope,
    pub recorded_at: String,
}

#[derive(Debug, Clone, Default)]
struct MessageBrokerState {
    participants: HashMap<String, Participant>,
    inbox: HashMap<String, VecDeque<QueuedMessage>>,
    /// `(from.agent_id, to.agent_id)` -> message ids already accepted.
    seen_ids: HashMap<String, HashMap<String, String>>,
    next_seq: HashMap<String, u64>,
    dead_letters: Vec<DeadLetter>,
}

fn pair_key(from: &AgentAddress, to: &AgentAddress) -> String {
    format!("{}\u{1f}{}", from.agent_id, to.agent_id)
}

/// In-process message broker for subagent communication.
///
/// This is a pure protocol/state component. It never invokes approval gates,
/// model turns or tool execution; a later runtime task can drain [`Self::drain`]
/// and decide what to do with returned envelopes.
pub struct SubagentMessageBroker {
    inbox_capacity: usize,
    default_ttl: Duration,
    state: std::sync::Mutex<MessageBrokerState>,
}

impl std::fmt::Debug for SubagentMessageBroker {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("SubagentMessageBroker")
            .field("inbox_capacity", &self.inbox_capacity)
            .field(
                "default_ttl_ms",
                &(u64::try_from(self.default_ttl.as_millis()).unwrap_or(u64::MAX)),
            )
            .finish_non_exhaustive()
    }
}

impl Default for SubagentMessageBroker {
    fn default() -> Self {
        Self::new(DEFAULT_INBOX_CAPACITY, DEFAULT_MESSAGE_TTL)
    }
}

impl SubagentMessageBroker {
    pub fn new(inbox_capacity: usize, default_ttl: Duration) -> Self {
        Self {
            inbox_capacity: inbox_capacity.max(1),
            default_ttl,
            state: std::sync::Mutex::new(MessageBrokerState::default()),
        }
    }

    /// Register or replace a participant identity. Re-registering the same
    /// `agent_id` at a newer generation invalidates the old generation.
    pub fn register_participant(&self, participant: Participant) -> Result<(), RejectReason> {
        if !participant.address.is_valid()
            || participant.task_id.trim().is_empty()
            || participant.execution_id.trim().is_empty()
        {
            return Err(RejectReason::InvalidEnvelope);
        }
        let mut state = self.lock();
        if let Some(existing) = state.participants.get(&participant.address.agent_id) {
            if participant.address.generation < existing.address.generation {
                return Err(RejectReason::StaleGeneration);
            }
        }
        state
            .participants
            .insert(participant.address.agent_id.clone(), participant);
        Ok(())
    }

    /// Mark a registered participant as terminated. Idempotent. Any
    /// undelivered queued messages are moved to dead letters with
    /// `agent_stopped` so a later generation can never receive stale traffic.
    pub fn terminate_participant(
        &self,
        agent_id: &str,
        execution_id: &str,
        state: ParticipantState,
    ) -> bool {
        if state.is_running() {
            return false;
        }
        let mut registry = self.lock();
        let matches = registry
            .participants
            .get(agent_id)
            .is_some_and(|participant| participant.execution_id == execution_id);
        if !matches {
            return false;
        }
        if let Some(participant) = registry.participants.get_mut(agent_id) {
            participant.state = state;
            participant.has_active_turn = false;
        }
        if let Some(inbox) = registry.inbox.remove(agent_id) {
            let recorded_at = now_rfc3339();
            for queued in inbox {
                registry.dead_letters.push(DeadLetter {
                    message_id: queued.envelope.message_id.clone(),
                    reason: RejectReason::AgentStopped,
                    envelope: queued.envelope,
                    recorded_at: recorded_at.clone(),
                });
            }
        }
        true
    }

    pub fn set_active_turn(&self, agent_id: &str, active: bool) -> bool {
        let mut state = self.lock();
        let Some(participant) = state.participants.get_mut(agent_id) else {
            return false;
        };
        participant.has_active_turn = active && participant.state.is_running();
        true
    }

    /// Look up a registered participant (including terminated participants,
    /// which retain their final state so late sends fail closed with
    /// `agent_stopped` instead of `unknown_recipient`).
    pub fn participant(&self, agent_id: &str) -> Option<Participant> {
        self.lock().participants.get(agent_id).cloned()
    }

    /// Validate and enqueue an envelope. `seq` must be the next expected value
    /// for the `(from, to)` pair; duplicates are rejected idempotently.
    pub fn send(&self, envelope: AgentMessageEnvelope) -> MessageAck {
        self.send_inner(envelope, false)
    }

    /// Validate and enqueue an envelope while atomically assigning the next
    /// monotonic `seq` for its `(from, to)` pair. Used by the host
    /// `SendMessage` port so concurrent senders cannot race on `seq`.
    pub fn send_next_seq(&self, envelope: AgentMessageEnvelope) -> MessageAck {
        self.send_inner(envelope, true)
    }

    fn send_inner(&self, mut envelope: AgentMessageEnvelope, auto_seq: bool) -> MessageAck {
        let message_id = envelope.message_id.clone();
        let rejected = |reason| MessageAck::Rejected {
            message_id: Some(message_id.clone()),
            reason,
            retry_after_ms: (reason == RejectReason::InboxFull).then_some(1_000),
        };
        if !envelope.from.is_valid()
            || !envelope.to.is_valid()
            || envelope.message_id.trim().is_empty()
            || envelope.task_id.trim().is_empty()
            || envelope.execution_id.trim().is_empty()
            || envelope.body.parts.is_empty()
            || envelope.ttl_ms == 0
            || parse_timestamp(&envelope.created_at).is_none()
            || !envelope.class.allows_point(envelope.point)
        {
            return rejected(RejectReason::InvalidEnvelope);
        }
        if envelope.is_expired() {
            return rejected(RejectReason::Expired);
        }
        if envelope.from.session_id != envelope.to.session_id {
            return rejected(RejectReason::CrossSession);
        }
        let mut state = self.lock();
        let Some(sender) = state.participants.get(&envelope.from.agent_id) else {
            return rejected(RejectReason::NotAllowed);
        };
        if sender.address != envelope.from || !sender.state.is_running() || !sender.has_active_turn
        {
            return rejected(RejectReason::NotAllowed);
        }
        let Some(recipient) = state.participants.get(&envelope.to.agent_id) else {
            return rejected(RejectReason::UnknownRecipient);
        };
        if recipient.address.session_id != envelope.to.session_id {
            return rejected(RejectReason::CrossSession);
        }
        if recipient.address.generation != envelope.to.generation {
            return rejected(RejectReason::StaleGeneration);
        }
        if recipient.task_id != envelope.task_id || recipient.execution_id != envelope.execution_id
        {
            return rejected(RejectReason::AgentStopped);
        }
        if !recipient.state.is_running() {
            return rejected(RejectReason::AgentStopped);
        }
        if !recipient.has_active_turn {
            return rejected(RejectReason::NoActiveTurn);
        }
        let key = pair_key(&envelope.from, &envelope.to);
        if state
            .seen_ids
            .get(&key)
            .is_some_and(|seen| seen.contains_key(&envelope.message_id))
        {
            return rejected(RejectReason::Duplicate);
        }
        let expected_seq = state.next_seq.get(&key).copied().unwrap_or(0);
        if auto_seq {
            envelope.seq = expected_seq;
        }
        if envelope.seq != expected_seq {
            return rejected(RejectReason::OutOfOrder);
        }
        let evicted = {
            let inbox = state.inbox.entry(envelope.to.agent_id.clone()).or_default();
            if inbox.len() >= self.inbox_capacity {
                // `control` messages are never silently dropped. If the bounded
                // inbox is full, evict the oldest non-control message to make
                // room; if every slot is control, reject explicitly.
                let evict_index = inbox
                    .iter()
                    .position(|queued| queued.envelope.class != DeliveryClass::Control);
                match evict_index {
                    Some(index) if envelope.class == DeliveryClass::Control => {
                        Some(inbox.remove(index).expect("index came from position"))
                    }
                    _ => return rejected(RejectReason::InboxFull),
                }
            } else {
                None
            }
        };
        if let Some(evicted) = evicted {
            state.dead_letters.push(DeadLetter {
                message_id: evicted.envelope.message_id.clone(),
                reason: RejectReason::InboxFull,
                envelope: evicted.envelope,
                recorded_at: now_rfc3339(),
            });
        }
        let queued = QueuedMessage {
            envelope: envelope.clone(),
            queued_at: now_rfc3339(),
        };
        {
            let inbox = state.inbox.entry(envelope.to.agent_id.clone()).or_default();
            if envelope.class == DeliveryClass::Control {
                // `control` is prepended for immediate handling at next drain.
                inbox.push_front(queued);
            } else {
                inbox.push_back(queued);
            }
        }
        state
            .seen_ids
            .entry(key.clone())
            .or_default()
            .insert(envelope.message_id.clone(), envelope.created_at.clone());
        state.next_seq.insert(key, expected_seq.saturating_add(1));
        MessageAck::Queued {
            message_id: envelope.message_id,
            seq: envelope.seq,
            point: envelope.point,
        }
    }

    /// Drain messages for a receiver in priority order: control first ( newest
    /// first), then steer/inform in FIFO order. Expired messages are moved to
    /// dead letters and never delivered.
    pub fn drain(&self, agent_id: &str) -> Vec<AgentMessageEnvelope> {
        let mut state = self.lock();
        let Some(inbox) = state.inbox.get_mut(agent_id) else {
            return Vec::new();
        };
        let mut expired = Vec::new();
        let mut control = Vec::new();
        let mut steer = Vec::new();
        let mut inform = Vec::new();
        while let Some(queued) = inbox.pop_front() {
            if queued.envelope.is_expired() {
                expired.push(DeadLetter {
                    message_id: queued.envelope.message_id.clone(),
                    reason: RejectReason::Expired,
                    envelope: queued.envelope,
                    recorded_at: now_rfc3339(),
                });
                continue;
            }
            match queued.envelope.class {
                DeliveryClass::Control => control.push(queued.envelope),
                DeliveryClass::Steer => steer.push(queued.envelope),
                DeliveryClass::Inform => inform.push(queued.envelope),
            }
        }
        // Control messages were pushed to the front on enqueue (newest first),
        // so reverse them to drain oldest-first. Each class keeps FIFO order.
        control.reverse();
        control.extend(steer);
        control.extend(inform);
        state.dead_letters.extend(expired);
        control
    }

    pub fn dead_letters(&self) -> Vec<DeadLetter> {
        self.lock().dead_letters.clone()
    }

    pub fn inbox_len(&self, agent_id: &str) -> usize {
        self.lock().inbox.get(agent_id).map_or(0, VecDeque::len)
    }

    /// Export plain data for the future persistent registry.
    pub fn snapshot(&self) -> MessageBrokerSnapshot {
        let state = self.lock();
        let mut participants: Vec<_> = state.participants.values().cloned().collect();
        participants.sort_by(|left, right| left.address.agent_id.cmp(&right.address.agent_id));
        MessageBrokerSnapshot {
            participants,
            queued: state
                .inbox
                .iter()
                .map(|(agent_id, inbox)| (agent_id.clone(), inbox.iter().cloned().collect()))
                .collect(),
            seen_ids: state
                .seen_ids
                .iter()
                .map(|(key, ids)| {
                    (
                        key.clone(),
                        ids.iter()
                            .map(|(id, at)| (id.clone(), at.clone()))
                            .collect(),
                    )
                })
                .collect(),
            next_seq: state.next_seq.clone().into_iter().collect(),
            dead_letters: state.dead_letters.clone(),
            inbox_capacity: self.inbox_capacity,
            default_ttl_ms: u64::try_from(self.default_ttl.as_millis()).unwrap_or(u64::MAX),
        }
    }

    /// Restore from a previously exported snapshot. Message bodies are restored
    /// verbatim; no message is delivered or approved during restore.
    pub fn restore(snapshot: MessageBrokerSnapshot) -> Self {
        let state = MessageBrokerState {
            participants: snapshot
                .participants
                .into_iter()
                .map(|participant| (participant.address.agent_id.clone(), participant))
                .collect(),
            inbox: snapshot
                .queued
                .into_iter()
                .map(|(agent_id, messages)| (agent_id, messages.into_iter().collect()))
                .collect(),
            seen_ids: snapshot
                .seen_ids
                .into_iter()
                .map(|(k, v)| (k, v.into_iter().collect()))
                .collect(),
            next_seq: snapshot.next_seq.into_iter().collect(),
            dead_letters: snapshot.dead_letters,
        };
        Self {
            inbox_capacity: snapshot.inbox_capacity.max(1),
            default_ttl: Duration::from_millis(snapshot.default_ttl_ms),
            state: std::sync::Mutex::new(state),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, MessageBrokerState> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

/// Build a deterministic envelope for tests and for future runtime wiring.
/// Callers must supply stable ids; this helper only fills `created_at` and the
/// default TTL when the caller leaves them unset.
#[allow(clippy::too_many_arguments)] // mirrors the stable SPEC §8.3 envelope fields
pub fn new_envelope(
    message_id: impl Into<String>,
    seq: u64,
    from: AgentAddress,
    to: AgentAddress,
    class: DeliveryClass,
    point: DeliveryPoint,
    body: AgentPayload,
    task_id: impl Into<String>,
    execution_id: impl Into<String>,
) -> AgentMessageEnvelope {
    AgentMessageEnvelope {
        message_id: message_id.into(),
        seq,
        from,
        to,
        class,
        point,
        body,
        created_at: now_rfc3339(),
        ttl_ms: u64::try_from(DEFAULT_MESSAGE_TTL.as_millis()).unwrap_or(u64::MAX),
        correlation_id: None,
        task_id: task_id.into(),
        execution_id: execution_id.into(),
        summary: None,
    }
}

/// Monotonic test clock helper: seconds since Unix epoch as RFC3339.
#[doc(hidden)]
pub fn timestamp_from_secs(secs: u64) -> String {
    DateTime::<Utc>::from(UNIX_EPOCH + Duration::from_secs(secs))
        .to_rfc3339_opts(SecondsFormat::Millis, true)
}

/// Monotonic test clock helper using [`SystemTime`].
#[doc(hidden)]
pub fn timestamp_from_system_time(time: SystemTime) -> String {
    DateTime::<Utc>::from(time).to_rfc3339_opts(SecondsFormat::Millis, true)
}

/// Flattens structured message parts into plain text for the model-facing
/// incoming-message envelope. Structured `data` parts stay JSON (never
/// dropped); `url` parts keep their optional media type.
pub fn message_parts_text(parts: &[MessagePart]) -> String {
    parts
        .iter()
        .map(|part| match part {
            MessagePart::Text { text } => text.clone(),
            MessagePart::Data { data } => {
                serde_json::to_string(data).unwrap_or_else(|_| "null".to_string())
            }
            MessagePart::Url { url, media_type } => match media_type {
                Some(media_type) if !media_type.trim().is_empty() => {
                    format!("{url} ({media_type})")
                }
                _ => url.clone(),
            },
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Renders a delivered envelope as the provider-visible mid-turn user message
/// injected before the receiver's next model call.
///
/// The text is wrapped through the incoming-message system reminder source and
/// sanitized so a peer agent's message can never break out of the reminder or
/// claim user authority.
pub fn render_incoming_message_for_model(envelope: &AgentMessageEnvelope) -> String {
    let content = message_parts_text(&envelope.body.parts);
    let content = if content.trim().is_empty() {
        "(empty message)".to_string()
    } else {
        content
    };
    let body = format!(
        "From agent `{}` (messageId `{}`):\n{content}",
        envelope.from.agent_id, envelope.message_id
    );
    let formatted = witcode_agent::system_reminder::format_incoming_message(
        &body,
        witcode_agent::types::RuntimeInputPresentation::SubagentReplySteer,
        false,
    );
    witcode_agent::system_reminder::wrap_system_reminder_for_source(
        witcode_agent::system_reminder::SystemReminderSource::IncomingMessage,
        &formatted,
    )
    .unwrap_or(formatted)
}

fn escape_task_notification_text(value: &str) -> String {
    let mut escaped = String::with_capacity(value.len());
    for ch in value.chars() {
        match ch {
            '&' => escaped.push_str("&amp;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            _ => escaped.push(ch),
        }
    }
    escaped
}

/// Maximum character length of the rendered `<task-notification>` block
/// (before the outer system-reminder framing). Aligned with the upstream
/// `TASK_NOTIFICATION_MAX_CHARS`.
const TASK_NOTIFICATION_MAX_CHARS: usize = 120_000;

/// Terminal notification `<note>` text (upstream `LOCAL_AGENT_NOTIFICATION_NOTE`).
const LOCAL_AGENT_NOTIFICATION_NOTE: &str = "A task-notification fires each time this agent stops with no live background children of its own. The user can send it another message and resume it, so the same task-id may notify more than once.";

fn truncate_task_notification(value: &str) -> String {
    if value.chars().count() <= TASK_NOTIFICATION_MAX_CHARS {
        return value.to_string();
    }
    let mut truncated: String = value.chars().take(TASK_NOTIFICATION_MAX_CHARS).collect();
    truncated.push_str("\n[truncated]");
    truncated
}

/// Renders a background subagent terminal notice as a provider-visible
/// `<task-notification>` block. The block is wrapped through
/// [`RuntimeInputPresentation::TaskNotification`] (explicitly marked as a
/// system event, not user input) and the queued-system-notification reminder
/// source; embedded `<`/`>`/`&` in task fields are escaped so a child report
/// can never forge additional notification blocks. The raw report is scanned
/// for instruction-shaped lines before escaping.
pub fn render_background_task_notification(notification: &BackgroundTaskNotification) -> String {
    let description = notification.description.trim();
    let description = if description.is_empty() {
        "subagent"
    } else {
        description
    };
    let summary_line = match notification.status {
        SubagentTaskStatus::Completed => format!("Agent \"{description}\" finished"),
        SubagentTaskStatus::Cancelled => format!("Agent \"{description}\" was stopped"),
        _ => {
            let reason = notification.summary.trim();
            let reason = if reason.is_empty() {
                "Unknown error"
            } else {
                reason
            };
            format!("Agent \"{description}\" failed: {reason}")
        }
    };
    let mut lines = vec![
        "<task-notification>".to_string(),
        format!(
            "<task-id>{}</task-id>",
            escape_task_notification_text(&notification.task_id)
        ),
    ];
    if let Some(tool_call_id) = notification
        .parent_tool_call_id
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        lines.push(format!(
            "<tool-use-id>{}</tool-use-id>",
            escape_task_notification_text(tool_call_id)
        ));
    }
    if let Some(output_file) = notification
        .output_file
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        lines.push(format!(
            "<output-file>{}</output-file>",
            escape_task_notification_text(output_file)
        ));
    }
    lines.push(format!("<status>{}</status>", notification.status.as_str()));
    lines.push(format!(
        "<summary>{}</summary>",
        escape_task_notification_text(&summary_line)
    ));
    lines.push(format!("<note>{LOCAL_AGENT_NOTIFICATION_NOTE}</note>"));
    let result_text = match notification
        .report
        .as_deref()
        .filter(|report| !report.trim().is_empty())
    {
        Some(report) => witcode_tools::scan_subagent_report(report).text,
        None => notification.summary.trim().to_string(),
    };
    lines.push(format!(
        "<result>{}</result>",
        escape_task_notification_text(&result_text)
    ));
    if notification.status == SubagentTaskStatus::Completed {
        lines.push(format!(
            "<usage><subagent_tokens>{}</subagent_tokens><tool_uses>{}</tool_uses><duration_ms>{}</duration_ms></usage>",
            notification.total_tokens,
            notification.total_tool_use_count,
            notification.total_duration_ms
        ));
    }
    lines.push("</task-notification>".to_string());
    let body = truncate_task_notification(&lines.join("\n"));
    let formatted = witcode_agent::system_reminder::format_incoming_message(
        &body,
        witcode_agent::types::RuntimeInputPresentation::TaskNotification,
        false,
    );
    witcode_agent::system_reminder::wrap_system_reminder_for_source(
        witcode_agent::system_reminder::SystemReminderSource::QueuedSystemNotification,
        &formatted,
    )
    .unwrap_or(formatted)
}
