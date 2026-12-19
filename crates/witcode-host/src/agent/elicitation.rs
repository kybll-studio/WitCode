//! Host-side broker for `AskUserQuestion` (elicitation) interactions.
//!
//! The agent runtime pauses an `AskUserQuestion` tool call twice:
//!
//! 1. The `requires_user_interaction` contract forces the permission gate to
//!    `Ask`, so the tool only starts after the renderer approves the
//!    interaction (`resolveInteraction` / `respondPermission`).
//! 2. The tool handler needs the actual answers and calls the injected
//!    [`AskUserQuestionPort`].
//!
//! This broker is the single host-side place where those answers live. The
//! permission stage is resolved through the regular
//! `ManualPermissionBroker`; the answers are written here by
//! `resolveInteraction` / `respondElicitation` and consumed exactly once by
//! the tool call with the same `toolCallId`.
//!
//! Security posture:
//!
//! - Answers are only ever stored after an explicit user resolution
//!   (accept + content). There is no default/synthesized answer.
//! - `ask` fails closed and immediately when no explicit resolution exists:
//!   it never fabricates an empty answers map or silently succeeds.
//! - Pending entries are keyed by both the permission `requestId` and the
//!   `toolCallId`, are session-scoped, and are removed on resolution,
//!   cancellation, session teardown, timeout, or broker drop.
//! - A late `ask` after the user answered (the normal ordering, because the
//!   permission gate resolves before the tool executes) reads the one-shot
//!   answers cache under the same `toolCallId`.

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use serde_json::{json, Map, Value};
use tokio::sync::oneshot;
use tokio::time::Instant;

use witcode_tools::{AskUserQuestionPort, CoreError, CoreErrorType, ToolContext};

/// Canonical `AskUserQuestion` tool name (projection + handlers compare exactly).
pub const ASK_USER_QUESTION_TOOL_NAME: &str = "AskUserQuestion";

/// Default time `AskUserQuestionPort::ask` waits for the user's resolution.
/// Aligned with the tool's own 30s timeout.
pub const DEFAULT_ELICITATION_WAIT_TIMEOUT: Duration = Duration::from_secs(30);

pub fn is_ask_user_question_tool(tool_name: &str) -> bool {
    tool_name == ASK_USER_QUESTION_TOOL_NAME
}

/// Snapshot of one unresolved elicitation (task snapshots / diagnostics).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingElicitation {
    pub session_id: String,
    pub request_id: String,
    pub tool_call_id: String,
    pub questions: Value,
}

/// Resolution delivered to a waiting `ask`.
enum ElicitationResolution {
    Answers(Value),
    Cancelled(String),
}

struct PendingSlot {
    session_id: String,
    request_id: String,
    tool_call_id: String,
    questions: Value,
    created_at: Instant,
    sender: Mutex<Option<oneshot::Sender<ElicitationResolution>>>,
    receiver: Mutex<Option<oneshot::Receiver<ElicitationResolution>>>,
}

struct CachedAnswers {
    session_id: String,
    answers: Value,
    created_at: Instant,
}

#[derive(Default)]
struct BrokerState {
    /// Keyed by permission request id (the V4 `interactionId` for
    /// `AskUserQuestion` interactions).
    by_request: HashMap<String, Arc<PendingSlot>>,
    /// Keyed by tool call id (the id the tool context carries).
    by_tool_call: HashMap<String, Arc<PendingSlot>>,
    /// One-shot answers resolved before the tool started running.
    answers: HashMap<String, CachedAnswers>,
}

/// Per-session elicitation registry shared by the host agent runtime, the
/// `resolveInteraction` bridge and the `witcode-task` `respondElicitation`
/// method.
pub struct ElicitationBroker {
    wait_timeout: Duration,
    state: Mutex<BrokerState>,
}

fn lock_unpoisoned<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

impl ElicitationBroker {
    pub fn new(wait_timeout: Duration) -> Arc<Self> {
        Arc::new(Self {
            wait_timeout,
            state: Mutex::new(BrokerState::default()),
        })
    }

    pub fn wait_timeout(&self) -> Duration {
        self.wait_timeout
    }

    /// Upper bound for stale pending/cached state. Must comfortably exceed the
    /// wait timeout so a legitimately waiting tool never loses its entry.
    fn entry_ttl(&self) -> Duration {
        self.wait_timeout.saturating_mul(2)
    }

    fn prune_locked(&self, state: &mut BrokerState, now: Instant) {
        let ttl = self.entry_ttl();
        let expired: Vec<String> = state
            .by_tool_call
            .iter()
            .filter(|(_, slot)| now.duration_since(slot.created_at) >= ttl)
            .map(|(key, _)| key.clone())
            .collect();
        for tool_call_id in expired {
            remove_slot_locked(state, &tool_call_id);
        }
        state
            .answers
            .retain(|_, cached| now.duration_since(cached.created_at) < ttl);
    }

    /// Registers a pending elicitation observed on a `permission.requested`
    /// event for `AskUserQuestion`. Idempotent per `toolCallId`.
    pub fn register_pending(
        &self,
        session_id: &str,
        request_id: &str,
        tool_call_id: &str,
        questions: &Value,
    ) -> bool {
        let session_id = session_id.trim();
        let tool_call_id = tool_call_id.trim();
        if session_id.is_empty() || tool_call_id.is_empty() {
            return false;
        }
        let request_id = request_id.trim();
        let request_id = if request_id.is_empty() {
            tool_call_id
        } else {
            request_id
        };
        let questions = normalize_ask_user_questions(questions);
        let mut state = lock_unpoisoned(&self.state);
        self.prune_locked(&mut state, Instant::now());
        if state.by_tool_call.contains_key(tool_call_id) {
            return false;
        }
        let (sender, receiver) = oneshot::channel();
        let slot = Arc::new(PendingSlot {
            session_id: session_id.to_string(),
            request_id: request_id.to_string(),
            tool_call_id: tool_call_id.to_string(),
            questions,
            created_at: Instant::now(),
            sender: Mutex::new(Some(sender)),
            receiver: Mutex::new(Some(receiver)),
        });
        state
            .by_tool_call
            .insert(tool_call_id.to_string(), Arc::clone(&slot));
        state
            .by_request
            .entry(request_id.to_string())
            .or_insert(slot);
        true
    }

    /// Records explicit user answers for one elicitation and wakes a waiting
    /// tool call. `request_id` is optional; the `toolCallId` is authoritative.
    ///
    /// Returns `false` (fail closed) when the arguments are unusable, when a
    /// pending entry belongs to a different session, or when the request /
    /// tool call binding mismatches.
    pub fn resolve_answers(
        &self,
        session_id: &str,
        request_id: Option<&str>,
        tool_call_id: &str,
        answers: Value,
    ) -> bool {
        let session_id = session_id.trim();
        let tool_call_id = tool_call_id.trim();
        if session_id.is_empty() || tool_call_id.is_empty() {
            return false;
        }
        let Value::Object(answers) = answers else {
            return false;
        };
        let answers = Value::Object(answers);
        let request_id = request_id.map(str::trim).filter(|value| !value.is_empty());
        let mut state = lock_unpoisoned(&self.state);
        self.prune_locked(&mut state, Instant::now());

        let slot = request_id
            .and_then(|id| state.by_request.get(id).cloned())
            .or_else(|| state.by_tool_call.get(tool_call_id).cloned());
        if let Some(slot) = slot {
            if slot.session_id != session_id {
                return false;
            }
            if slot.tool_call_id != tool_call_id {
                // The permission request id resolved here belongs to a
                // different tool call: refuse to mix answers across calls.
                return false;
            }
            remove_slot_locked(&mut state, &slot.tool_call_id);
            state.answers.insert(
                slot.tool_call_id.clone(),
                CachedAnswers {
                    session_id: session_id.to_string(),
                    answers: answers.clone(),
                    created_at: Instant::now(),
                },
            );
            if let Some(sender) = take_sender(&slot) {
                let _ = sender.send(ElicitationResolution::Answers(answers));
            }
            return true;
        }

        // No pending entry (the tool may simply not have started yet, or the
        // pending was already consumed by a previous resolve): cache the
        // answers so the tool call can still collect them.
        state.answers.insert(
            tool_call_id.to_string(),
            CachedAnswers {
                session_id: session_id.to_string(),
                answers,
                created_at: Instant::now(),
            },
        );
        true
    }

    /// Cancels/declines one elicitation. Wakes a waiting tool with a
    /// permission-denied error; no answers are cached.
    pub fn cancel(
        &self,
        session_id: &str,
        request_id: Option<&str>,
        tool_call_id: Option<&str>,
        reason: impl Into<String>,
    ) -> bool {
        let session_id = session_id.trim();
        if session_id.is_empty() {
            return false;
        }
        let request_id = request_id.map(str::trim).filter(|value| !value.is_empty());
        let tool_call_id = tool_call_id
            .map(str::trim)
            .filter(|value| !value.is_empty());
        if request_id.is_none() && tool_call_id.is_none() {
            return false;
        }
        let reason = reason.into();
        let mut state = lock_unpoisoned(&self.state);
        self.prune_locked(&mut state, Instant::now());
        let slot = request_id
            .and_then(|id| state.by_request.get(id).cloned())
            .or_else(|| tool_call_id.and_then(|id| state.by_tool_call.get(id).cloned()));
        let Some(slot) = slot else {
            return false;
        };
        if slot.session_id != session_id {
            return false;
        }
        if let Some(tool_call_id) = tool_call_id {
            if slot.tool_call_id != tool_call_id {
                return false;
            }
        }
        remove_slot_locked(&mut state, &slot.tool_call_id);
        state.answers.remove(&slot.tool_call_id);
        if let Some(sender) = take_sender(&slot) {
            let _ = sender.send(ElicitationResolution::Cancelled(reason));
        }
        true
    }

    /// Removes cached answers and any pending entry for `tool_call_id` without
    /// producing a resolution. Used when an answer was written but the
    /// associated permission could not be resolved (fail closed).
    pub fn discard(&self, tool_call_id: &str) -> bool {
        let tool_call_id = tool_call_id.trim();
        if tool_call_id.is_empty() {
            return false;
        }
        let mut state = lock_unpoisoned(&self.state);
        let removed_cached = state.answers.remove(tool_call_id).is_some();
        let slot = state.by_tool_call.get(tool_call_id).cloned();
        let had_pending = slot.is_some();
        if let Some(slot) = slot {
            remove_slot_locked(&mut state, tool_call_id);
            if let Some(sender) = take_sender(&slot) {
                let _ = sender.send(ElicitationResolution::Cancelled(
                    "elicitation resolution was rejected".to_string(),
                ));
            }
        }
        removed_cached || had_pending
    }

    /// Drops every pending/cached elicitation for one session (turn finished,
    /// session released, or cancellation).
    pub fn cancel_session(&self, session_id: &str) -> usize {
        let session_id = session_id.trim();
        if session_id.is_empty() {
            return 0;
        }
        let mut state = lock_unpoisoned(&self.state);
        let tool_call_ids: Vec<String> = state
            .by_tool_call
            .iter()
            .filter(|(_, slot)| slot.session_id == session_id)
            .map(|(key, _)| key.clone())
            .collect();
        for tool_call_id in &tool_call_ids {
            if let Some(slot) = state.by_tool_call.get(tool_call_id).cloned() {
                remove_slot_locked(&mut state, tool_call_id);
                if let Some(sender) = take_sender(&slot) {
                    let _ = sender.send(ElicitationResolution::Cancelled(
                        "session ended before the user answered".to_string(),
                    ));
                }
            }
        }
        state
            .answers
            .retain(|_, cached| cached.session_id != session_id);
        tool_call_ids.len()
    }

    /// Drops every pending/cached elicitation whose tool call id starts with
    /// `tool_call_id_prefix` for `session_id`. Used by subagent turns to clean
    /// up mirrored root-session slots (`tool_subagent_<agentId>_*`) when the
    /// child turn ends before the user answered. Wake waiting tools with a
    /// cancellation and returns the number of removed pending + cached entries.
    pub fn cancel_tool_call_prefix(&self, session_id: &str, tool_call_id_prefix: &str) -> usize {
        let session_id = session_id.trim();
        let prefix = tool_call_id_prefix.trim();
        if session_id.is_empty() || prefix.is_empty() {
            return 0;
        }
        let mut state = lock_unpoisoned(&self.state);
        self.prune_locked(&mut state, Instant::now());
        let tool_call_ids: Vec<String> = state
            .by_tool_call
            .iter()
            .filter(|(_, slot)| {
                slot.session_id == session_id && slot.tool_call_id.starts_with(prefix)
            })
            .map(|(key, _)| key.clone())
            .collect();
        let mut removed = 0usize;
        for tool_call_id in &tool_call_ids {
            if let Some(slot) = state.by_tool_call.get(tool_call_id).cloned() {
                remove_slot_locked(&mut state, tool_call_id);
                removed += 1;
                if let Some(sender) = take_sender(&slot) {
                    let _ = sender.send(ElicitationResolution::Cancelled(
                        "session ended before the user answered".to_string(),
                    ));
                }
            }
        }
        let before = state.answers.len();
        state
            .answers
            .retain(|key, cached| !(cached.session_id == session_id && key.starts_with(prefix)));
        removed += before.saturating_sub(state.answers.len());
        removed
    }

    /// Unresolved elicitations for one session (used by task snapshots).
    /// Entries are deduplicated by `toolCallId` and sorted for stable output.
    pub fn pending_for_session(&self, session_id: &str) -> Vec<PendingElicitation> {
        let session_id = session_id.trim();
        if session_id.is_empty() {
            return Vec::new();
        }
        let mut state = lock_unpoisoned(&self.state);
        self.prune_locked(&mut state, Instant::now());
        let mut pending: Vec<PendingElicitation> = state
            .by_tool_call
            .values()
            .filter(|slot| slot.session_id == session_id)
            .map(|slot| PendingElicitation {
                session_id: slot.session_id.clone(),
                request_id: slot.request_id.clone(),
                tool_call_id: slot.tool_call_id.clone(),
                questions: slot.questions.clone(),
            })
            .collect();
        pending.sort_by(|left, right| left.tool_call_id.cmp(&right.tool_call_id));
        pending.dedup_by(|left, right| left.tool_call_id == right.tool_call_id);
        pending
    }

    /// Looks up one pending elicitation by permission request id or tool call
    /// id. Session ownership is checked by the caller.
    pub fn get_pending(&self, key: &str) -> Option<PendingElicitation> {
        let key = key.trim();
        if key.is_empty() {
            return None;
        }
        let mut state = lock_unpoisoned(&self.state);
        self.prune_locked(&mut state, Instant::now());
        let slot = state
            .by_request
            .get(key)
            .or_else(|| state.by_tool_call.get(key))
            .cloned()?;
        Some(PendingElicitation {
            session_id: slot.session_id.clone(),
            request_id: slot.request_id.clone(),
            tool_call_id: slot.tool_call_id.clone(),
            questions: slot.questions.clone(),
        })
    }

    fn take_cached(&self, session_id: &str, tool_call_id: &str) -> Option<Value> {
        let mut state = lock_unpoisoned(&self.state);
        let cached = state.answers.get(tool_call_id)?;
        if cached.session_id != session_id.trim() {
            return None;
        }
        state
            .answers
            .remove(tool_call_id)
            .map(|cached| cached.answers)
    }

    fn claim_waiter(
        &self,
        session_id: &str,
        tool_call_id: &str,
    ) -> Result<oneshot::Receiver<ElicitationResolution>, CoreError> {
        let mut state = lock_unpoisoned(&self.state);
        self.prune_locked(&mut state, Instant::now());
        let Some(slot) = state.by_tool_call.get(tool_call_id).cloned() else {
            return Err(no_pending_error(session_id, tool_call_id));
        };
        if slot.session_id != session_id.trim() {
            return Err(no_pending_error(session_id, tool_call_id));
        }
        let receiver = lock_unpoisoned(&slot.receiver).take();
        receiver.ok_or_else(|| {
            CoreError::invalid_state(format!(
                "AskUserQuestion request for tool call `{tool_call_id}` was already claimed"
            ))
            .context(json!({
                "toolCallId": tool_call_id,
                "toolName": ASK_USER_QUESTION_TOOL_NAME,
                "sessionId": session_id,
            }))
        })
    }
}

impl AskUserQuestionPort for ElicitationBroker {
    // Manual expansion of the `async_trait` signature used by
    // `witcode_tools::AskUserQuestionPort` (this crate intentionally has no
    // `async-trait` dependency).
    fn ask<'life0, 'life1, 'life2, 'async_trait>(
        &'life0 self,
        _questions: &'life1 Value,
        context: &'life2 ToolContext,
    ) -> Pin<Box<dyn Future<Output = Result<Value, CoreError>> + Send + 'async_trait>>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        'life2: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async move {
            if context.cancel.is_cancelled() {
                return Err(CoreError::cancelled(
                    "AskUserQuestion was cancelled before the user answered",
                ));
            }
            // Normal ordering: the interaction was resolved (permission gate)
            // before the tool started running.
            if let Some(answers) = self.take_cached(&context.session_id, &context.tool_call_id) {
                return Ok(json!({ "answers": answers }));
            }
            // Secondary ordering (task/bot flows): the permission was approved
            // separately and the tool is already waiting for the answers.
            let receiver = self.claim_waiter(&context.session_id, &context.tool_call_id)?;
            let wait_timeout = self.wait_timeout;
            let result = tokio::select! {
                biased;
                _ = context.cancel.cancelled() => {
                    self.discard(&context.tool_call_id);
                    return Err(CoreError::cancelled(
                        "AskUserQuestion was cancelled while waiting for the user's answers",
                    ));
                }
                result = tokio::time::timeout(wait_timeout, receiver) => result,
            };
            match result {
                Ok(Ok(ElicitationResolution::Answers(answers))) => {
                    Ok(json!({ "answers": answers }))
                }
                Ok(Ok(ElicitationResolution::Cancelled(reason))) => Err(
                    CoreError::permission_denied(format!("AskUserQuestion was declined: {reason}"))
                        .context(json!({
                            "toolCallId": context.tool_call_id,
                            "toolName": ASK_USER_QUESTION_TOOL_NAME,
                            "sessionId": context.session_id,
                        })),
                ),
                Ok(Err(_)) => {
                    self.discard(&context.tool_call_id);
                    Err(CoreError::invalid_state(
                        "AskUserQuestion pending request was released before the user answered",
                    )
                    .context(json!({
                        "toolCallId": context.tool_call_id,
                        "toolName": ASK_USER_QUESTION_TOOL_NAME,
                        "sessionId": context.session_id,
                    })))
                }
                Err(_) => {
                    // The UI interaction is stale once the tool gave up; drop
                    // the pending entry so a late answer cannot resurrect it.
                    self.discard(&context.tool_call_id);
                    Err(CoreError::new(
                        CoreErrorType::ToolTimeout,
                        format!(
                            "Timed out waiting for the user's answers after {} ms",
                            wait_timeout.as_millis()
                        ),
                    )
                    .recoverable(true)
                    .context(json!({
                        "toolCallId": context.tool_call_id,
                        "toolName": ASK_USER_QUESTION_TOOL_NAME,
                        "sessionId": context.session_id,
                    })))
                }
            }
        })
    }
}

fn no_pending_error(session_id: &str, tool_call_id: &str) -> CoreError {
    CoreError::new(
        CoreErrorType::ToolExecutionFailed,
        "AskUserQuestion has no pending user interaction; answers can only come from an explicit resolveInteraction/respondElicitation decision (fail-closed)",
    )
    .recoverable(true)
    .context(json!({
        "issues": [{
            "message": "No pending elicitation was registered for this tool call",
            "path": ["answers"],
        }],
        "toolCallId": tool_call_id,
        "toolName": ASK_USER_QUESTION_TOOL_NAME,
        "sessionId": session_id,
    }))
}

fn remove_slot_locked(state: &mut BrokerState, tool_call_id: &str) {
    let Some(slot) = state.by_tool_call.remove(tool_call_id) else {
        return;
    };
    if state
        .by_request
        .get(&slot.request_id)
        .is_some_and(|existing| Arc::ptr_eq(existing, &slot))
    {
        state.by_request.remove(&slot.request_id);
    }
}

fn take_sender(slot: &PendingSlot) -> Option<oneshot::Sender<ElicitationResolution>> {
    lock_unpoisoned(&slot.sender).take()
}

/// Adds the missing `value` field (mirroring `label`) to every
/// `AskUserQuestion` option.
///
/// The model-facing tool schema only defines `label`/`description`/`preview`,
/// while the V4 `UserInputOptionPayload` requires a `value`. Normalizing at
/// the host bridge keeps the projection's `questions` parseable so the
/// renderer can show the structured elicitation dialog (option selection,
/// previews, multi-select) instead of degrading to a free-text prompt.
pub fn normalize_ask_user_questions(questions: &Value) -> Value {
    let Value::Array(items) = questions else {
        return questions.clone();
    };
    let normalized: Vec<Value> = items
        .iter()
        .map(|item| {
            let Some(object) = item.as_object() else {
                return item.clone();
            };
            let Some(options) = object.get("options").and_then(Value::as_array) else {
                return item.clone();
            };
            let mut next = object.clone();
            let options: Vec<Value> = options
                .iter()
                .map(|option| {
                    let Some(option_object) = option.as_object() else {
                        return option.clone();
                    };
                    let label = option_object
                        .get("label")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .trim()
                        .to_string();
                    let has_value = option_object
                        .get("value")
                        .and_then(Value::as_str)
                        .map(|value| !value.trim().is_empty())
                        .unwrap_or(false);
                    if has_value || label.is_empty() {
                        return option.clone();
                    }
                    let mut option_object = option_object.clone();
                    option_object.insert("value".to_string(), Value::String(label));
                    Value::Object(option_object)
                })
                .collect();
            next.insert("options".to_string(), Value::Array(options));
            Value::Object(next)
        })
        .collect();
    Value::Array(normalized)
}

/// Normalizes the `questions` field of an `AskUserQuestion` permission input
/// (event payload / task snapshot input).
pub fn normalize_ask_user_question_input(input: &Value) -> Value {
    let Some(object) = input.as_object() else {
        return input.clone();
    };
    let Some(questions) = object.get("questions") else {
        return input.clone();
    };
    let mut next = object.clone();
    next.insert(
        "questions".to_string(),
        normalize_ask_user_questions(questions),
    );
    Value::Object(next)
}

/// Builds the `answers` object (`question text -> answer string`) from an
/// explicit elicitation response content.
///
/// Accepted shapes, in priority order:
///
/// 1. `{ "answers": { "<question>": "<answer>" } }` (desktop + bot contract).
/// 2. `{ "answer": "<text>" }` / `{ "answer_0": "<text>" }` (legacy single
///    question shortcuts; mapped onto the first/known question text).
/// 3. `{ "freeText": "<text>" }` / `{ "optionId": "<value>" }` (plain V4
///    user-input dialogs).
///
/// Blank values are dropped: a missing key means "skipped", never an empty
/// preference. Returns `None` for non-object content.
pub fn build_elicitation_answers(questions: Option<&Value>, content: &Value) -> Option<Value> {
    let content = content.as_object()?;
    let question_texts: Vec<String> = questions
        .and_then(Value::as_array)
        .map(|questions| {
            questions
                .iter()
                .filter_map(|question| {
                    question
                        .get("question")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|text| !text.is_empty())
                        .map(str::to_string)
                })
                .collect()
        })
        .unwrap_or_default();
    let first_question = question_texts.first().cloned();

    if let Some(Value::Object(answers)) = content.get("answers") {
        let mut mapped = Map::new();
        for (question, answer) in answers {
            if let Some(answer) = answer_text(answer) {
                mapped.insert(question.clone(), Value::String(answer));
            }
        }
        return Some(Value::Object(mapped));
    }

    let mut mapped = Map::new();
    let mut any_legacy = false;
    if let Some(answer) = content.get("answer").and_then(answer_text) {
        any_legacy = true;
        let key = first_question
            .clone()
            .unwrap_or_else(|| "answer".to_string());
        mapped.insert(key, Value::String(answer));
    }
    for (index, question) in question_texts.iter().enumerate() {
        let key = format!("answer_{index}");
        if let Some(answer) = content.get(&key).and_then(answer_text) {
            any_legacy = true;
            mapped.insert(question.clone(), Value::String(answer));
        }
    }
    if !any_legacy {
        for key in ["freeText", "optionId"] {
            if let Some(answer) = content.get(key).and_then(answer_text) {
                let target = first_question
                    .clone()
                    .unwrap_or_else(|| "answer".to_string());
                mapped.insert(target, Value::String(answer));
                break;
            }
        }
    }
    // An `accept` with no selected answers is an explicit "skip all" decision
    // and maps to an empty answers object; the tool reports that the user did
    // not provide answers and continues.
    Some(Value::Object(mapped))
}

fn answer_text(value: &Value) -> Option<String> {
    match value {
        Value::String(text) => {
            let text = text.trim();
            (!text.is_empty()).then(|| text.to_string())
        }
        Value::Array(items) => {
            let joined = items
                .iter()
                .filter_map(Value::as_str)
                .map(str::trim)
                .filter(|text| !text.is_empty())
                .collect::<Vec<_>>()
                .join(", ");
            (!joined.is_empty()).then_some(joined)
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn context(session_id: &str, tool_call_id: &str) -> ToolContext {
        let dir = std::env::temp_dir();
        ToolContext::new(dir.clone(), dir, session_id)
            .clone_for_call(tool_call_id, witcode_tools::CancelToken::new())
    }

    #[tokio::test]
    async fn register_then_resolve_wakes_waiter() {
        let broker = ElicitationBroker::new(Duration::from_secs(5));
        assert!(broker.register_pending(
            "session-1",
            "req-1",
            "call-1",
            &json!([{
                "question": "Which library?",
                "header": "Library",
                "options": [
                    {"label": "Rust", "description": "Use Rust"},
                    {"label": "Go", "description": "Use Go"}
                ]
            }]),
        ));
        let port = Arc::clone(&broker);
        let ctx = context("session-1", "call-1");
        let waiter = tokio::spawn(async move { port.ask(&json!([]), &ctx).await });
        tokio::time::sleep(Duration::from_millis(10)).await;
        assert!(broker.resolve_answers(
            "session-1",
            Some("req-1"),
            "call-1",
            json!({"Which library?": "Rust"}),
        ));
        let output = waiter.await.expect("join").expect("answers");
        assert_eq!(output["answers"]["Which library?"], "Rust");
        assert!(broker.pending_for_session("session-1").is_empty());
    }

    #[tokio::test]
    async fn resolve_before_ask_uses_one_shot_cache() {
        let broker = ElicitationBroker::new(Duration::from_secs(5));
        assert!(broker.register_pending("session-1", "req-1", "call-1", &Value::Null));
        assert!(broker.resolve_answers(
            "session-1",
            Some("req-1"),
            "call-1",
            json!({"Pick?": "A"}),
        ));
        let ctx = context("session-1", "call-1");
        let output = broker.ask(&Value::Null, &ctx).await.expect("cache hit");
        assert_eq!(output["answers"]["Pick?"], "A");
        // One-shot: the second ask has nothing left and fails closed.
        let error = broker.ask(&Value::Null, &ctx).await.expect_err("consumed");
        assert_eq!(error.error_type, CoreErrorType::ToolExecutionFailed);
        assert!(error.message.contains("fail-closed"));
    }

    #[tokio::test]
    async fn ask_without_pending_fails_closed() {
        let broker = ElicitationBroker::new(Duration::from_secs(1));
        let ctx = context("session-1", "call-missing");
        let error = broker
            .ask(&Value::Null, &ctx)
            .await
            .expect_err("no pending");
        assert_eq!(error.error_type, CoreErrorType::ToolExecutionFailed);
        assert!(error.message.contains("no pending user interaction"));
        assert!(!error.retryable);
    }

    #[tokio::test]
    async fn session_mismatch_never_resolves() {
        let broker = ElicitationBroker::new(Duration::from_secs(5));
        broker.register_pending("session-other", "req-1", "call-1", &Value::Null);
        assert!(!broker.resolve_answers("session-1", Some("req-1"), "call-1", json!({"Q": "A"}),));
        assert!(broker.get_pending("req-1").is_some());
    }

    #[tokio::test]
    async fn request_and_tool_call_binding_must_match() {
        let broker = ElicitationBroker::new(Duration::from_secs(5));
        broker.register_pending("session-1", "req-1", "call-1", &Value::Null);
        assert!(!broker.resolve_answers("session-1", Some("req-1"), "call-2", json!({"Q": "A"}),));
        assert!(broker.get_pending("req-1").is_some());
    }

    #[tokio::test]
    async fn cancel_wakes_waiter_with_denial() {
        let broker = ElicitationBroker::new(Duration::from_secs(5));
        broker.register_pending("session-1", "req-1", "call-1", &Value::Null);
        let port = Arc::clone(&broker);
        let ctx = context("session-1", "call-1");
        let waiter = tokio::spawn(async move { port.ask(&Value::Null, &ctx).await });
        tokio::time::sleep(Duration::from_millis(10)).await;
        assert!(broker.cancel("session-1", Some("req-1"), Some("call-1"), "user declined"));
        let error = waiter.await.expect("join").expect_err("declined");
        assert_eq!(error.error_type, CoreErrorType::PermissionDenied);
        assert!(error.message.contains("declined"));
    }

    #[tokio::test]
    async fn cancel_session_clears_pending_and_cache() {
        let broker = ElicitationBroker::new(Duration::from_secs(5));
        broker.register_pending("session-1", "req-1", "call-1", &Value::Null);
        broker.register_pending("session-2", "req-2", "call-2", &Value::Null);
        assert!(broker.resolve_answers("session-1", Some("req-1"), "call-1", json!({"Q": "A"}),));
        assert_eq!(broker.cancel_session("session-1"), 0);
        // The resolved cache is also session-scoped and dropped.
        let ctx = context("session-1", "call-1");
        assert!(broker.ask(&Value::Null, &ctx).await.is_err());
        assert_eq!(broker.pending_for_session("session-2").len(), 1);
    }

    #[tokio::test]
    async fn timeout_clears_pending() {
        let broker = ElicitationBroker::new(Duration::from_millis(20));
        broker.register_pending("session-1", "req-1", "call-1", &Value::Null);
        let ctx = context("session-1", "call-1");
        let error = broker.ask(&Value::Null, &ctx).await.expect_err("timeout");
        assert_eq!(error.error_type, CoreErrorType::ToolTimeout);
        assert!(broker.get_pending("req-1").is_none());
    }

    #[tokio::test]
    async fn cancel_tool_call_prefix_cleans_matching_session_slots_and_cached_answers() {
        let broker = ElicitationBroker::new(Duration::from_secs(5));
        let namespaced = "tool_subagent_agent_a_call1";
        assert!(broker.register_pending("root", "req-p1", namespaced, &Value::Null));
        assert!(broker.register_pending(
            "root",
            "req-p2",
            "tool_subagent_agent_a_call2",
            &Value::Null
        ));
        assert!(broker.register_pending(
            "root",
            "req-other-agent",
            "tool_subagent_agent_b_call1",
            &Value::Null
        ));
        assert!(broker.register_pending(
            "other-session",
            "req-other-session",
            "tool_subagent_agent_a_call3",
            &Value::Null
        ));
        // Clear the one-shot cache under a matching prefix too.
        assert!(broker.resolve_answers(
            "root",
            Some("req-p2"),
            "tool_subagent_agent_a_call2",
            json!({ "Q": "A" }),
        ));

        let port = Arc::clone(&broker);
        let ctx = context("root", namespaced);
        let waiter = tokio::spawn(async move { port.ask(&Value::Null, &ctx).await });
        tokio::time::sleep(Duration::from_millis(10)).await;
        assert_eq!(
            broker.cancel_tool_call_prefix("root", "tool_subagent_agent_a_"),
            2,
            "one pending waiter + one cached answer must be removed"
        );
        let error = waiter.await.expect("join").expect_err("cancelled waiter");
        assert_eq!(error.error_type, CoreErrorType::PermissionDenied);
        assert!(error.message.contains("declined"));
        assert!(broker.get_pending("req-p1").is_none());
        assert!(broker.get_pending("req-p2").is_none());
        assert!(broker.get_pending("req-other-agent").is_some());
        assert!(broker.get_pending("req-other-session").is_some());
        assert_eq!(
            broker.cancel_tool_call_prefix("wrong-session", "tool_subagent_agent_a_"),
            0
        );
        assert!(broker.get_pending("req-other-session").is_some());
        // The cached answer was dropped; a late ask fails closed.
        let cached_ctx = context("root", "tool_subagent_agent_a_call2");
        assert!(broker.ask(&Value::Null, &cached_ctx).await.is_err());
    }

    #[test]
    fn normalize_questions_adds_value_from_label() {
        let normalized = normalize_ask_user_questions(&json!([{
            "question": "Pick?",
            "header": "Pick",
            "options": [
                {"label": "A", "description": "a"},
                {"label": "B", "description": "b", "value": "custom"}
            ]
        }]));
        assert_eq!(normalized[0]["options"][0]["value"], "A");
        assert_eq!(normalized[0]["options"][1]["value"], "custom");
        assert_eq!(normalized[0]["question"], "Pick?");
    }

    #[test]
    fn build_answers_prefers_answers_map_and_drops_blanks() {
        let questions =
            json!([{"question": "Q1", "header": "h"}, {"question": "Q2", "header": "h"}]);
        let answers = build_elicitation_answers(
            Some(&questions),
            &json!({"answers": {"Q1": "A", "Q2": "  "}}),
        )
        .expect("object");
        assert_eq!(answers, json!({"Q1": "A"}));

        let legacy =
            build_elicitation_answers(Some(&questions), &json!({"answer": "B"})).expect("object");
        assert_eq!(legacy, json!({"Q1": "B"}));

        let indexed = build_elicitation_answers(
            Some(&questions),
            &json!({"answer_0": ["A", "B"], "answer_1": "C"}),
        )
        .expect("object");
        assert_eq!(indexed, json!({"Q1": "A, B", "Q2": "C"}));

        let free = build_elicitation_answers(None, &json!({"freeText": "custom"})).expect("object");
        assert_eq!(free, json!({"answer": "custom"}));

        let empty = build_elicitation_answers(Some(&questions), &json!({})).expect("object");
        assert_eq!(empty, json!({}));
    }
}
