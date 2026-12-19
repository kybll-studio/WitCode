//! Command inbox (`command-inbox.ts`): command admission, idempotency, LRU, in-flight
//! final waiting, live-input pinning, per-key/per-session FIFO gates and persistent lookups.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::Value;
use sha2::{Digest, Sha256};
use tokio::sync::{watch, Mutex};

use crate::command::{
    parse_command_envelope, CommandAck, CommandAckStatus, CommandFinal, CommandKey,
    CommandQueryResultValue, CommandResult, CommandType, ParsedCommandEnvelope,
};
use crate::constants::{limits, COMMAND_QUERY_UNAVAILABLE_REASON};
use crate::snapshot::ConversationInputIntent;

pub const GLOBAL_BUCKET: &str = "@global";
const APP_CONTROL_COMMAND_PREFIX: &str = "app-control-";
const HOST_DERIVED_CREATE_SESSION_FIELDS: [&str; 4] = [
    "additionalDirectories",
    "dynamicWorkflowEnabled",
    "dynamicWorkflowMode",
    "offPeakToolEnabled",
];

#[derive(Debug, Clone, PartialEq)]
pub enum GuardDecision {
    Allow,
    Stale {
        reason_code: String,
        message: Option<String>,
    },
    Reject {
        reason_code: String,
        message: Option<String>,
    },
    Noop {
        reason_code: String,
        result: Option<CommandResult>,
    },
}

impl GuardDecision {
    pub fn stale(reason_code: impl Into<String>) -> Self {
        Self::Stale {
            reason_code: reason_code.into(),
            message: None,
        }
    }
    pub fn reject(reason_code: impl Into<String>) -> Self {
        Self::Reject {
            reason_code: reason_code.into(),
            message: None,
        }
    }
    pub fn noop(reason_code: impl Into<String>, result: Option<CommandResult>) -> Self {
        Self::Noop {
            reason_code: reason_code.into(),
            result,
        }
    }
}

pub type PersistentLookup = dyn Fn(&CommandKey) -> Result<Option<CommandAck>, String> + Send + Sync;

/// Host callbacks for admission decisions.
pub trait CommandInboxHost: Send + Sync {
    fn prepare_decision(&self, _envelope: &ParsedCommandEnvelope) -> Result<(), String> {
        Ok(())
    }
    fn get_revision(&self, session_id: &str) -> Option<i64>;
    fn get_log_epoch(&self, session_id: &str) -> Option<String>;
    fn validate_row_target(&self, _envelope: &ParsedCommandEnvelope) -> GuardDecision {
        GuardDecision::Allow
    }
    fn guard(&self, _envelope: &ParsedCommandEnvelope) -> GuardDecision {
        GuardDecision::Allow
    }
    fn lookup_transcript_command(&self, _key: &CommandKey) -> Result<Option<CommandAck>, String> {
        Ok(None)
    }
    fn lookup_timeline_command(&self, _key: &CommandKey) -> Result<Option<CommandAck>, String> {
        Ok(None)
    }
    fn lookup_child_command(&self, _key: &CommandKey) -> Result<Option<CommandAck>, String> {
        Ok(None)
    }
    fn lookup_discarded_command(&self, _key: &CommandKey) -> Result<Option<CommandAck>, String> {
        Ok(None)
    }
    fn now(&self) -> i64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_millis() as i64)
            .unwrap_or(0)
    }
}

/// Merge a command's terminal final state onto its admission ACK.
pub fn apply_command_final(mut ack: CommandAck, final_state: CommandFinal) -> CommandAck {
    if let Some(status) = final_state.status {
        ack.status = status;
    }
    if let Some(reason_code) = final_state.reason_code {
        ack.reason_code = Some(reason_code);
    }
    if let Some(message) = final_state.message {
        ack.message = Some(message);
    }
    if let Some(result) = final_state.result {
        ack.result = Some(result);
    }
    if let Some(memory_enabled) = final_state.memory_enabled {
        ack.memory_enabled = Some(memory_enabled);
    }
    ack
}

pub fn queue_item_id_for_command(command_id: &str) -> String {
    format!("queue_{command_id}")
}

fn is_host_deferred_fork(envelope: &ParsedCommandEnvelope) -> bool {
    matches!(
        &envelope.payload,
        crate::command::CommandPayload::ForkAssistant(payload) if payload.target_cwd.is_some()
    )
}

fn canonicalize(value: &Value) -> Value {
    match value {
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            let mut out = serde_json::Map::new();
            for key in keys {
                out.insert(key.clone(), canonicalize(&map[key]));
            }
            Value::Object(out)
        }
        Value::Array(items) => Value::Array(items.iter().map(canonicalize).collect()),
        other => other.clone(),
    }
}

/// `requestIdentity`: only `app-control-*` command IDs participate; hashes
/// `[clientId, type, payload]` with host-derived createSession fields, session title and
/// `modelExecution.requestAuth` stripped, and JSON object keys sorted recursively.
pub fn request_identity(envelope: &ParsedCommandEnvelope) -> Option<String> {
    if !envelope.command_id.starts_with(APP_CONTROL_COMMAND_PREFIX) {
        return None;
    }
    let mut payload = envelope.payload.to_json();
    if envelope.command_type == CommandType::CreateSession {
        if let Value::Object(map) = &mut payload {
            for key in HOST_DERIVED_CREATE_SESSION_FIELDS {
                map.remove(key);
            }
        }
    }
    if let Value::Object(map) = &mut payload {
        if let Some(Value::Object(source)) = map.get_mut("source") {
            if source.get("kind").and_then(Value::as_str) == Some("session") {
                source.remove("title");
            }
        }
        if let Some(Value::Object(execution)) = map.get_mut("modelExecution") {
            execution.remove("requestAuth");
        }
    }
    let content = Value::Array(vec![
        Value::String(envelope.client_id.clone()),
        Value::String(envelope.command_type.as_str().to_string()),
        payload,
    ]);
    let canonical = canonicalize(&content);
    let bytes = serde_json::to_vec(&canonical).ok()?;
    let mut hasher = Sha256::new();
    hasher.update(&bytes);
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(digest.len() * 2);
    for byte in digest {
        hex.push_str(&format!("{byte:02x}"));
    }
    Some(hex)
}

#[derive(Debug)]
struct CommandEntry {
    ack: CommandAck,
    request_identity: Option<String>,
}

#[derive(Debug)]
struct InFlightEntry {
    ack: CommandAck,
    request_identity: Option<String>,
    final_tx: watch::Sender<Option<CommandAck>>,
}

#[derive(Debug)]
struct LiveInputEntry {
    #[allow(dead_code)]
    intent: ConversationInputIntent,
    request_identity: Option<String>,
    ack: CommandAck,
}

#[derive(Debug, Default)]
struct OrderedLru {
    entries: Vec<(String, CommandEntry)>,
}

impl OrderedLru {
    fn peek(&self, command_id: &str) -> Option<&CommandEntry> {
        self.entries
            .iter()
            .find(|(id, _)| id == command_id)
            .map(|(_, entry)| entry)
    }

    fn get_touch(&mut self, command_id: &str) -> Option<&CommandEntry> {
        let index = self.entries.iter().position(|(id, _)| id == command_id)?;
        let entry = self.entries.remove(index);
        self.entries.push(entry);
        self.entries.last().map(|(_, entry)| entry)
    }

    fn insert(&mut self, command_id: String, entry: CommandEntry, limit: usize) {
        self.entries.retain(|(id, _)| id != &command_id);
        self.entries.push((command_id, entry));
        while self.entries.len() > limit {
            self.entries.remove(0);
        }
    }

    fn remove(&mut self, command_id: &str) {
        self.entries.retain(|(id, _)| id != command_id);
    }

    fn len(&self) -> usize {
        self.entries.len()
    }
}

#[derive(Debug, Default)]
struct InboxState {
    in_flight: HashMap<String, HashMap<String, InFlightEntry>>,
    live_inputs: HashMap<String, HashMap<String, LiveInputEntry>>,
    settled: HashMap<String, OrderedLru>,
    admission_seq: HashMap<String, i64>,
}

struct InboxInner {
    host: Arc<dyn CommandInboxHost>,
    state: Mutex<InboxState>,
    key_gates: Mutex<HashMap<String, Arc<Mutex<()>>>>,
    session_gates: Mutex<HashMap<String, Arc<Mutex<()>>>>,
}

impl InboxInner {
    async fn gate(
        &self,
        registry: &Mutex<HashMap<String, Arc<Mutex<()>>>>,
        key: &str,
    ) -> tokio::sync::OwnedMutexGuard<()> {
        let mutex = {
            let mut map = registry.lock().await;
            map.entry(key.to_string())
                .or_insert_with(|| Arc::new(Mutex::new(())))
                .clone()
        };
        mutex.lock_owned().await
    }

    fn bucket_key(session_id: Option<&str>) -> String {
        session_id.unwrap_or(GLOBAL_BUCKET).to_string()
    }

    fn key_gate_key(key: &CommandKey) -> String {
        format!(
            "{}\0{}",
            Self::bucket_key(key.session_id.as_deref()),
            key.command_id
        )
    }

    async fn lookup_exact(&self, key: &CommandKey) -> Result<Option<CommandAck>, String> {
        let bucket = Self::bucket_key(key.session_id.as_deref());
        #[allow(clippy::large_enum_variant)]
        enum Found {
            InFlight(watch::Receiver<Option<CommandAck>>),
            Ready(CommandAck),
            None,
        }
        let found = {
            let mut state = self.state.lock().await;
            let in_flight = state
                .in_flight
                .get(&bucket)
                .and_then(|bucket_map| bucket_map.get(&key.command_id))
                .map(|entry| Found::InFlight(entry.final_tx.subscribe()));
            let live = state
                .live_inputs
                .get(&bucket)
                .and_then(|bucket_map| bucket_map.get(&key.command_id))
                .map(|entry| Found::Ready(entry.ack.clone()));
            if let Some(found) = in_flight {
                found
            } else if let Some(found) = live {
                found
            } else if let Some(lru) = state.settled.get_mut(&bucket) {
                match lru.get_touch(&key.command_id) {
                    Some(entry) => Found::Ready(entry.ack.clone()),
                    None => Found::None,
                }
            } else {
                Found::None
            }
        };
        match found {
            Found::InFlight(mut rx) => loop {
                if let Some(ack) = rx.borrow().clone() {
                    return Ok(Some(ack));
                }
                if rx.changed().await.is_err() {
                    return Ok(rx.borrow().clone());
                }
            },
            Found::Ready(ack) => return Ok(Some(ack)),
            Found::None => {}
        }
        if let Some(found) = self.host.lookup_transcript_command(key)? {
            return Ok(Some(found));
        }
        if let Some(found) = self.host.lookup_timeline_command(key)? {
            return Ok(Some(found));
        }
        if let Some(found) = self.host.lookup_child_command(key)? {
            return Ok(Some(found));
        }
        if let Some(found) = self.host.lookup_discarded_command(key)? {
            return Ok(Some(found));
        }
        Ok(None)
    }

    async fn request_conflict(
        &self,
        key: &CommandKey,
        identity: Option<&str>,
    ) -> Option<CommandAck> {
        let identity = identity?;
        let bucket = Self::bucket_key(key.session_id.as_deref());
        let state = self.state.lock().await;
        let entry = state
            .in_flight
            .get(&bucket)
            .and_then(|map| map.get(&key.command_id))
            .map(|entry| (&entry.ack, &entry.request_identity))
            .or_else(|| {
                state
                    .live_inputs
                    .get(&bucket)
                    .and_then(|map| map.get(&key.command_id))
                    .map(|entry| (&entry.ack, &entry.request_identity))
            })
            .or_else(|| {
                state
                    .settled
                    .get(&bucket)
                    .and_then(|lru| lru.peek(&key.command_id))
                    .map(|entry| (&entry.ack, &entry.request_identity))
            });
        let (stored_ack, stored_identity) = entry?;
        let stored_identity = stored_identity.as_deref()?;
        if stored_identity == identity {
            return None;
        }
        Some(CommandAck {
            memory_enabled: None,
            ttft_excluded: None,
            command_id: key.command_id.clone(),
            status: CommandAckStatus::Rejected,
            reason_code: Some("proto.commandConflict".to_string()),
            message: Some("Command ID was already used for a different request.".to_string()),
            revision_at_decision: stored_ack.revision_at_decision,
            result: None,
        })
    }

    async fn remember_settled(&self, bucket: &str, command_id: &str, entry: CommandEntry) {
        let mut state = self.state.lock().await;
        let lru = state.settled.entry(bucket.to_string()).or_default();
        lru.insert(
            command_id.to_string(),
            entry,
            limits::IDEMPOTENCY_TABLE_PER_SESSION,
        );
    }

    fn retry_ack(ack: CommandAck) -> CommandAck {
        if ack.status == CommandAckStatus::Failed {
            ack
        } else {
            CommandAck {
                status: CommandAckStatus::Duplicate,
                ..ack
            }
        }
    }

    fn query_unavailable_ack(&self, key: &CommandKey) -> CommandAck {
        CommandAck {
            memory_enabled: None,
            ttft_excluded: None,
            command_id: key.command_id.clone(),
            status: CommandAckStatus::Failed,
            reason_code: Some(COMMAND_QUERY_UNAVAILABLE_REASON.to_string()),
            message: None,
            revision_at_decision: key
                .session_id
                .as_deref()
                .and_then(|session_id| self.host.get_revision(session_id))
                .unwrap_or(0),
            result: None,
        }
    }
}

enum Decision {
    Ack { ack: CommandAck, remember: bool },
    Execute { ack: CommandAck },
}

#[allow(clippy::large_enum_variant)]
pub enum CommandInboxOutcome {
    Ack(CommandAck),
    Execute(ExecuteCommand),
}

pub struct ExecuteCommand {
    pub envelope: ParsedCommandEnvelope,
    pub ack: CommandAck,
    pub admission_seq: i64,
    pub admitted_at: i64,
    pub queue_item_id: String,
    settle: Option<Box<dyn FnOnce(CommandFinal) + Send>>,
}

impl ExecuteCommand {
    /// Finalizes the command: resolves in-flight waiters, updates live/settled memory and
    /// releases the per-session FIFO gate.
    pub fn settle(mut self, final_state: CommandFinal) {
        if let Some(settle) = self.settle.take() {
            settle(final_state);
        }
    }
}

impl Drop for ExecuteCommand {
    fn drop(&mut self) {
        if let Some(settle) = self.settle.take() {
            settle(CommandFinal {
                status: Some(CommandAckStatus::Failed),
                reason_code: Some("proto.executeDropped".to_string()),
                ..CommandFinal::default()
            });
        }
    }
}

#[derive(Clone)]
pub struct CommandInbox {
    inner: Arc<InboxInner>,
}

impl CommandInbox {
    pub fn new(host: Arc<dyn CommandInboxHost>) -> Self {
        Self {
            inner: Arc::new(InboxInner {
                host,
                state: Mutex::new(InboxState::default()),
                key_gates: Mutex::new(HashMap::new()),
                session_gates: Mutex::new(HashMap::new()),
            }),
        }
    }

    pub fn host(&self) -> &Arc<dyn CommandInboxHost> {
        &self.inner.host
    }

    /// `handle(raw)`.
    pub async fn handle(&self, raw: Value) -> CommandInboxOutcome {
        let envelope = match parse_command_envelope(raw.clone()) {
            Ok(envelope) => envelope,
            Err(error) => {
                let command_id = raw
                    .get("commandId")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                return CommandInboxOutcome::Ack(CommandAck {
                    memory_enabled: None,
                    ttft_excluded: None,
                    command_id,
                    status: CommandAckStatus::Rejected,
                    reason_code: Some("proto.invalidPayload".to_string()),
                    message: Some(error.to_string()),
                    revision_at_decision: 0,
                    result: None,
                });
            }
        };
        let identity = request_identity(&envelope);
        let key = CommandKey {
            session_id: envelope.session_id.clone(),
            command_id: envelope.command_id.clone(),
        };
        let bucket = InboxInner::bucket_key(envelope.session_id.as_deref());
        let key_gate = self
            .inner
            .gate(&self.inner.key_gates, &InboxInner::key_gate_key(&key))
            .await;
        let mut key_gate = Some(key_gate);

        let inner = self.inner.clone();
        if let Some(conflict) = inner.request_conflict(&key, identity.as_deref()).await {
            return CommandInboxOutcome::Ack(conflict);
        }
        match inner.lookup_exact(&key).await {
            Ok(Some(existing)) => return CommandInboxOutcome::Ack(InboxInner::retry_ack(existing)),
            Ok(None) => {}
            Err(_) => return CommandInboxOutcome::Ack(inner.query_unavailable_ack(&key)),
        }

        let session_gate = inner.gate(&inner.session_gates, &bucket).await;
        if let Some(conflict) = inner.request_conflict(&key, identity.as_deref()).await {
            return CommandInboxOutcome::Ack(conflict);
        }
        match inner.lookup_exact(&key).await {
            Ok(Some(existing)) => return CommandInboxOutcome::Ack(InboxInner::retry_ack(existing)),
            Ok(None) => {}
            Err(_) => return CommandInboxOutcome::Ack(inner.query_unavailable_ack(&key)),
        }
        if inner.host.prepare_decision(&envelope).is_err() {
            return CommandInboxOutcome::Ack(inner.query_unavailable_ack(&key));
        }
        match self.decide(&envelope) {
            Decision::Ack { ack, remember } => {
                if remember {
                    inner
                        .remember_settled(
                            &bucket,
                            &envelope.command_id,
                            CommandEntry {
                                ack: ack.clone(),
                                request_identity: identity.clone(),
                            },
                        )
                        .await;
                }
                CommandInboxOutcome::Ack(ack)
            }
            Decision::Execute { ack } => {
                let (admission_seq, admitted_at) = {
                    let mut state = inner.state.lock().await;
                    let next = state.admission_seq.get(&bucket).copied().unwrap_or(0) + 1;
                    state.admission_seq.insert(bucket.clone(), next);
                    (next, inner.host.now())
                };
                let (final_tx, _) = watch::channel(None);
                {
                    let mut state = inner.state.lock().await;
                    state.in_flight.entry(bucket.clone()).or_default().insert(
                        envelope.command_id.clone(),
                        InFlightEntry {
                            ack: ack.clone(),
                            request_identity: identity.clone(),
                            final_tx,
                        },
                    );
                }
                // Pin in-flight before releasing the key gate.
                drop(key_gate.take());
                let decision_ack = ack.clone();
                let command_id = envelope.command_id.clone();
                let settle_inner = inner.clone();
                let settle_identity = identity.clone();
                let settle_bucket = bucket.clone();
                let settle = move |final_state: CommandFinal| {
                    let mut ack = decision_ack;
                    if let Some(status) = final_state.status {
                        ack.status = status;
                    }
                    if let Some(reason_code) = final_state.reason_code {
                        ack.reason_code = Some(reason_code);
                    }
                    if let Some(message) = final_state.message {
                        ack.message = Some(message);
                    }
                    if let Some(result) = final_state.result {
                        ack.result = Some(result);
                    }
                    if let Some(memory_enabled) = final_state.memory_enabled {
                        ack.memory_enabled = Some(memory_enabled);
                    }
                    // Resolve synchronously using a tiny runtime-independent lock? Use tokio Mutex
                    // through blocking would panic; instead the closure spawns a task on the
                    // current runtime. Fall back to std::sync::Mutex inside? state is tokio Mutex,
                    // used from async callers; here we use blocking_lock in a dedicated thread
                    // if no runtime, or spawn. Simpler: spawn a task when runtime exists.
                    let inner_for_task = settle_inner.clone();
                    let bucket_for_task = settle_bucket.clone();
                    let command_id_for_task = command_id.clone();
                    let identity_for_task = settle_identity.clone();
                    let final_ack = ack.clone();
                    let session_gate_for_task = session_gate;
                    let task = async move {
                        let (tx, live_exists) = {
                            let mut state = inner_for_task.state.lock().await;
                            let live = state
                                .live_inputs
                                .get_mut(&bucket_for_task)
                                .and_then(|map| map.get_mut(&command_id_for_task))
                                .map(|live| {
                                    live.ack = final_ack.clone();
                                    true
                                })
                                .unwrap_or(false);
                            let sender = state
                                .in_flight
                                .get_mut(&bucket_for_task)
                                .and_then(|map| map.remove(&command_id_for_task))
                                .map(|entry| entry.final_tx);
                            (sender, live)
                        };
                        if !live_exists {
                            inner_for_task
                                .remember_settled(
                                    &bucket_for_task,
                                    &command_id_for_task,
                                    CommandEntry {
                                        ack: final_ack.clone(),
                                        request_identity: identity_for_task,
                                    },
                                )
                                .await;
                        }
                        if let Some(tx) = tx {
                            let _ = tx.send(Some(final_ack));
                        }
                        drop(session_gate_for_task);
                    };
                    match tokio::runtime::Handle::try_current() {
                        Ok(handle) => {
                            handle.spawn(task);
                        }
                        Err(_) => {
                            // No runtime: finish synchronously on a helper thread is not possible
                            // without a runtime; block on a small runtime.
                            let _ = tokio::runtime::Builder::new_current_thread()
                                .build()
                                .map(|rt| rt.block_on(task));
                        }
                    }
                };
                CommandInboxOutcome::Execute(ExecuteCommand {
                    envelope,
                    ack,
                    admission_seq,
                    admitted_at,
                    queue_item_id: queue_item_id_for_command(&key.command_id),
                    settle: Some(Box::new(settle)),
                })
            }
        }
    }

    fn decide(&self, envelope: &ParsedCommandEnvelope) -> Decision {
        let revision = if envelope.session_id.is_none() {
            0
        } else {
            match self
                .inner
                .host
                .get_revision(envelope.session_id.as_deref().unwrap_or(""))
            {
                Some(revision) => revision,
                None => {
                    return Decision::Ack {
                        ack: CommandAck {
                            memory_enabled: None,
                            ttft_excluded: None,
                            command_id: envelope.command_id.clone(),
                            status: CommandAckStatus::Rejected,
                            reason_code: Some("proto.sessionNotFound".to_string()),
                            message: None,
                            revision_at_decision: 0,
                            result: None,
                        },
                        remember: false,
                    }
                }
            }
        };
        if envelope.session_id.is_none() && envelope.command_type != CommandType::CreateSession {
            return Decision::Ack {
                ack: CommandAck {
                    memory_enabled: None,
                    ttft_excluded: None,
                    command_id: envelope.command_id.clone(),
                    status: CommandAckStatus::Rejected,
                    reason_code: Some("proto.sessionNotFound".to_string()),
                    message: None,
                    revision_at_decision: 0,
                    result: None,
                },
                remember: false,
            };
        }
        if envelope.command_type.requires_base_revision() {
            if envelope.base_revision.is_none() {
                return Decision::Ack {
                    ack: CommandAck {
                        memory_enabled: None,
                        ttft_excluded: None,
                        command_id: envelope.command_id.clone(),
                        status: CommandAckStatus::Rejected,
                        reason_code: Some("proto.missingBaseRevision".to_string()),
                        message: None,
                        revision_at_decision: revision,
                        result: None,
                    },
                    remember: false,
                };
            }
            let log_epoch = envelope
                .session_id
                .as_deref()
                .and_then(|session_id| self.inner.host.get_log_epoch(session_id));
            if envelope.command_type.targets_row() && envelope.base_log_epoch != log_epoch {
                return Decision::Ack {
                    ack: CommandAck {
                        memory_enabled: None,
                        ttft_excluded: None,
                        command_id: envelope.command_id.clone(),
                        status: CommandAckStatus::Stale,
                        reason_code: Some("proto.staleLogEpoch".to_string()),
                        message: None,
                        revision_at_decision: revision,
                        result: None,
                    },
                    remember: false,
                };
            }
            if envelope.base_revision != Some(revision) && !is_host_deferred_fork(envelope) {
                return Decision::Ack {
                    ack: CommandAck {
                        memory_enabled: None,
                        ttft_excluded: None,
                        command_id: envelope.command_id.clone(),
                        status: CommandAckStatus::Stale,
                        reason_code: Some("proto.staleRevision".to_string()),
                        message: None,
                        revision_at_decision: revision,
                        result: None,
                    },
                    remember: false,
                };
            }
        }
        match self.inner.host.validate_row_target(envelope) {
            GuardDecision::Stale {
                reason_code,
                message,
            } => {
                return Decision::Ack {
                    ack: CommandAck {
                        memory_enabled: None,
                        ttft_excluded: None,
                        command_id: envelope.command_id.clone(),
                        status: CommandAckStatus::Stale,
                        reason_code: Some(reason_code),
                        message,
                        revision_at_decision: revision,
                        result: None,
                    },
                    remember: false,
                };
            }
            GuardDecision::Reject {
                reason_code,
                message,
            } => {
                return Decision::Ack {
                    ack: CommandAck {
                        memory_enabled: None,
                        ttft_excluded: None,
                        command_id: envelope.command_id.clone(),
                        status: CommandAckStatus::Rejected,
                        reason_code: Some(reason_code),
                        message,
                        revision_at_decision: revision,
                        result: None,
                    },
                    remember: false,
                };
            }
            _ => {}
        }
        match self.inner.host.guard(envelope) {
            GuardDecision::Allow => Decision::Execute {
                ack: CommandAck {
                    memory_enabled: None,
                    ttft_excluded: None,
                    command_id: envelope.command_id.clone(),
                    status: CommandAckStatus::Accepted,
                    reason_code: None,
                    message: None,
                    revision_at_decision: revision,
                    result: None,
                },
            },
            GuardDecision::Stale {
                reason_code,
                message,
            } => Decision::Ack {
                ack: CommandAck {
                    memory_enabled: None,
                    ttft_excluded: None,
                    command_id: envelope.command_id.clone(),
                    status: CommandAckStatus::Stale,
                    reason_code: Some(reason_code),
                    message,
                    revision_at_decision: revision,
                    result: None,
                },
                remember: false,
            },
            GuardDecision::Reject {
                reason_code,
                message,
            } => Decision::Ack {
                ack: CommandAck {
                    memory_enabled: None,
                    ttft_excluded: None,
                    command_id: envelope.command_id.clone(),
                    status: CommandAckStatus::Rejected,
                    reason_code: Some(reason_code),
                    message,
                    revision_at_decision: revision,
                    result: None,
                },
                remember: false,
            },
            GuardDecision::Noop {
                reason_code,
                result,
            } => Decision::Ack {
                ack: CommandAck {
                    memory_enabled: None,
                    ttft_excluded: None,
                    command_id: envelope.command_id.clone(),
                    status: CommandAckStatus::Noop,
                    reason_code: Some(reason_code),
                    message: None,
                    revision_at_decision: revision,
                    result,
                },
                remember: true,
            },
        }
    }

    /// `query(keys)` preserving input order.
    pub async fn query(&self, keys: &[CommandKey]) -> Vec<(CommandKey, CommandQueryResultValue)> {
        let mut results = Vec::with_capacity(keys.len());
        for key in keys {
            let gate = self
                .inner
                .gate(&self.inner.key_gates, &InboxInner::key_gate_key(key))
                .await;
            let value = match self.inner.lookup_exact(key).await {
                Ok(Some(ack)) => CommandQueryResultValue::Ack(ack),
                Ok(None) => CommandQueryResultValue::Unknown,
                Err(_) => CommandQueryResultValue::Ack(self.inner.query_unavailable_ack(key)),
            };
            drop(gate);
            results.push((key.clone(), value));
        }
        results
    }

    pub async fn pin_live_input(
        &self,
        session_id: &str,
        intent: ConversationInputIntent,
        ack: Option<CommandAck>,
    ) {
        let bucket = InboxInner::bucket_key(Some(session_id));
        let command_id = intent.source_command_id.clone();
        let mut state = self.inner.state.lock().await;
        let previous = state
            .in_flight
            .get(&bucket)
            .and_then(|map| map.get(&command_id))
            .map(|entry| (entry.ack.clone(), entry.request_identity.clone()))
            .or_else(|| {
                state
                    .live_inputs
                    .get(&bucket)
                    .and_then(|map| map.get(&command_id))
                    .map(|entry| (entry.ack.clone(), entry.request_identity.clone()))
            })
            .or_else(|| {
                state
                    .settled
                    .get(&bucket)
                    .and_then(|lru| lru.peek(&command_id))
                    .map(|entry| (entry.ack.clone(), entry.request_identity.clone()))
            });
        let (previous_ack, request_identity) = match previous {
            Some((ack, identity)) => (Some(ack), identity),
            None => (None, None),
        };
        let ack = ack.unwrap_or_else(|| {
            previous_ack.unwrap_or(CommandAck {
                memory_enabled: None,
                ttft_excluded: None,
                command_id: command_id.clone(),
                status: CommandAckStatus::Accepted,
                reason_code: None,
                message: None,
                revision_at_decision: 0,
                result: None,
            })
        });
        state.live_inputs.entry(bucket.clone()).or_default().insert(
            command_id.clone(),
            LiveInputEntry {
                intent,
                request_identity,
                ack,
            },
        );
        if let Some(lru) = state.settled.get_mut(&bucket) {
            lru.remove(&command_id);
        }
    }

    pub async fn release_live_input(&self, key: CommandKey, final_ack: Option<CommandAck>) {
        let bucket = InboxInner::bucket_key(key.session_id.as_deref());
        let mut state = self.inner.state.lock().await;
        let live = state
            .live_inputs
            .get_mut(&bucket)
            .and_then(|map| map.remove(&key.command_id));
        let Some((ack, identity)) = final_ack
            .map(|ack| {
                (
                    ack,
                    live.as_ref().and_then(|live| live.request_identity.clone()),
                )
            })
            .or_else(|| live.map(|live| (live.ack, live.request_identity)))
        else {
            return;
        };
        let lru = state.settled.entry(bucket).or_default();
        lru.insert(
            key.command_id,
            CommandEntry {
                ack,
                request_identity: identity,
            },
            limits::IDEMPOTENCY_TABLE_PER_SESSION,
        );
    }

    pub async fn has_pinned_session_state(&self, session_id: &str) -> bool {
        let bucket = InboxInner::bucket_key(Some(session_id));
        let state = self.inner.state.lock().await;
        state
            .in_flight
            .get(&bucket)
            .map(|map| !map.is_empty())
            .unwrap_or(false)
            || state
                .live_inputs
                .get(&bucket)
                .map(|map| !map.is_empty())
                .unwrap_or(false)
    }

    pub async fn clear_session(&self, session_id: &str) -> bool {
        if self.has_pinned_session_state(session_id).await {
            return false;
        }
        let bucket = InboxInner::bucket_key(Some(session_id));
        let mut state = self.inner.state.lock().await;
        state.in_flight.remove(&bucket);
        state.live_inputs.remove(&bucket);
        state.settled.remove(&bucket);
        state.admission_seq.remove(&bucket);
        true
    }

    pub async fn reset_released_session(&self, session_id: &str) {
        let bucket = InboxInner::bucket_key(Some(session_id));
        let receivers: Vec<watch::Receiver<Option<CommandAck>>> = {
            let state = self.inner.state.lock().await;
            state
                .in_flight
                .get(&bucket)
                .map(|map| {
                    map.values()
                        .map(|entry| entry.final_tx.subscribe())
                        .collect()
                })
                .unwrap_or_default()
        };
        for mut rx in receivers {
            while rx.borrow().is_none() {
                if rx.changed().await.is_err() {
                    break;
                }
            }
        }
        {
            let mut state = self.inner.state.lock().await;
            state.live_inputs.remove(&bucket);
        }
        self.clear_session(session_id).await;
    }

    pub async fn admission_seq(&self, session_id: &str) -> i64 {
        let bucket = InboxInner::bucket_key(Some(session_id));
        self.inner
            .state
            .lock()
            .await
            .admission_seq
            .get(&bucket)
            .copied()
            .unwrap_or(0)
    }

    pub async fn settled_len(&self, session_id: &str) -> usize {
        let bucket = InboxInner::bucket_key(Some(session_id));
        self.inner
            .state
            .lock()
            .await
            .settled
            .get(&bucket)
            .map(OrderedLru::len)
            .unwrap_or(0)
    }
}
