//! Agent runtime loop: context assembly -> model request (with retry and
//! streaming delta forwarding) -> tool scheduling / approval / execution ->
//! tool-result round -> termination (final message, step budget, tool-call
//! budget, token budget, cancellation, errors).
//!
//! External concerns are injected through traits: `ModelProvider`,
//! `ToolExecutor`, `ApprovalGate`, `ContextStore`, `EventSink` and the
//! optional `ContextCompactor` hook.

use chrono::Utc;
use serde::Serialize;
use serde_json::Value;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicU8, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::cancel::CancelToken;
use crate::compact::{
    build_default_microcompact_threshold, create_compact_boundary_id, estimate_message_tokens,
    get_auto_compact_threshold, has_enough_messages_to_compact, maybe_local_microcompact_messages,
    should_auto_compact, AutoCompactDecision, AutoCompactInput, AutoCompactPolicyConfig,
    AutoCompactTokenOverride, AutoCompactTokenSource, CompactBoundaryPayload, CompactPhase,
    CompactReason, CompactTimelineStatus, CompactTrigger, LocalMicrocompactDecisionReason,
    LocalMicrocompactInput, LocalMicrocompactPolicyConfig, MAX_CONSECUTIVE_AUTOCOMPACT_FAILURES,
};
use crate::context::{
    build_reply_language_reminder, estimate_tokens, format_total_tokens_reminder,
    ContextBuildResult, ContextBuilder, ContextBuilderConfig, ContextInjectionTarget,
    ContextSource, ModelIdentity, TOTAL_TOKENS_BUDGET,
};
use crate::error::{CoreError, CoreErrorType, CoreResult, ErrorPayload};
use crate::events::{
    compact_timeline_payload, AssistantMessagePayload, ModelCompletePayload, ModelErrorPayload,
    ModelRequestMessage, ModelRequestPayload, ModelStreamingKind, ModelStreamingPayload,
    PermissionDeniedPayload, PermissionRequestedPayload, PermissionResolvedPayload, SessionEvent,
    SessionEventType, ToolBatchCompletePayload, ToolCallErrorPayload, ToolCallPayload,
    ToolCallResultPayload, ToolCallScheduledPayload, ToolCallStartedPayload, ToolResultPayload,
    ToolSchedulePayload, TurnCompletePayload, TurnErrorPayload, TurnStartedPayload,
    UserMessagePayload,
};
use crate::permission::{
    ApprovalGate, PermissionCapability, PermissionDecision, PermissionHandoff, PermissionRequest,
};
use crate::provider::{ModelProvider, ModelRequest, ModelStreamEvent, ProviderCallContext};
use crate::system_reminder::{
    build_prompt_attachment_reminder_bodies, wrap_system_reminder_for_source, PromptAttachmentKind,
    PromptAttachmentReminderInput, SystemReminderSource,
};
use crate::tool::{
    build_tool_schedule, find_tool_contract, ToolCallContext, ToolExecutor, ToolInvocation,
};
use crate::turn::{
    PendingTurnInput, PermissionRequestState, ToolResultState, TurnAttachment,
    TurnAttachmentSourceKind, TurnAttachmentType, TurnMachine, TurnPhase, TurnResultType,
};
use crate::types::{
    create_message_id, create_trace_id, create_turn_id, ContentBlock, MessageContent,
    ModelInputMessage, ModelTextResult, ModelToolCall, ModelToolContract, ModelUsage,
    ModelUsageSummary, SessionId,
};

/// Builds the `<total_tokens>` reminder body for an explicit
/// session used-token total. `None` once the budget is exhausted.
///
/// The used-token total is supplied explicitly by the host (per session); the
/// agent runtime never accumulates a process-wide counter, so concurrent
/// sessions cannot consume each other's remaining budget.
pub fn total_tokens_reminder_body_for_used(used: u64) -> Option<String> {
    let remaining = TOTAL_TOKENS_BUDGET.saturating_sub(used);
    (remaining > 0).then(|| format_total_tokens_reminder(remaining))
}

/// Local-only display payload for a successful `browser_screenshot` call.
const BROWSER_SCREENSHOT_DISPLAY_KIND: &str = "browser_screenshot";
const BROWSER_SCREENSHOT_MIME_TYPE: &str = "image/png";
/// Matches `witcode_tools::tool::handlers::browser::MAX_SCREENSHOT_MODEL_BASE64_CHARS`.
const MAX_BROWSER_SCREENSHOT_BASE64_CHARS: usize = 1_572_864;

fn browser_screenshot_display(content: &MessageContent) -> Option<Value> {
    let mut image_data: Option<&str> = None;
    if let MessageContent::Blocks(blocks) = content {
        for block in blocks {
            if let ContentBlock::Image {
                media_type,
                data_url,
                ..
            } = block
            {
                if media_type != BROWSER_SCREENSHOT_MIME_TYPE {
                    continue;
                }
                let (prefix, encoded) = data_url.split_once(',')?;
                if !prefix.eq_ignore_ascii_case("data:image/png;base64") {
                    continue;
                }
                if encoded.is_empty()
                    || encoded.len() > MAX_BROWSER_SCREENSHOT_BASE64_CHARS
                    || encoded.len() % 4 != 0
                    || encoded
                        .strip_suffix("==")
                        .or_else(|| encoded.strip_suffix('='))
                        .unwrap_or(encoded)
                        .bytes()
                        .any(|byte| !byte.is_ascii_alphanumeric() && byte != b'+' && byte != b'/')
                {
                    continue;
                }
                image_data = Some(encoded);
                break;
            }
        }
    }
    image_data.map(|encoded| {
        serde_json::json!({
            "kind": BROWSER_SCREENSHOT_DISPLAY_KIND,
            "imageBase64": encoded,
            "mimeType": BROWSER_SCREENSHOT_MIME_TYPE,
        })
    })
}

/// Bounded wait for a cancelled approval gate to resolve so cooperative
/// cleanup (broker pending removal, etc.) can run before the turn returns.
const PERMISSION_CANCEL_GRACE: Duration = Duration::from_millis(500);

// -----------------------------------------------
// Runtime activity gate
// -----------------------------------------------

/// One `AgentRuntime` instance serves exactly one session; a turn and a
/// standalone (manual) compaction must never overlap: a manual compaction is
/// only valid while the session is idle, and a turn must not observe a
/// half-replaced history. The atomic gate mirrors upstream's per-session
/// operation lock (a second `compact` is rejected rather than queued).
const ACTIVITY_IDLE: u8 = 0;
const ACTIVITY_TURN: u8 = 1;
const ACTIVITY_COMPACT: u8 = 2;

/// Releases the activity slot when the owning turn / compaction future is
/// dropped, including on early-return and cancellation.
struct ActivityGuard<'a> {
    activity: &'a AtomicU8,
}

impl Drop for ActivityGuard<'_> {
    fn drop(&mut self) {
        self.activity.store(ACTIVITY_IDLE, Ordering::SeqCst);
    }
}

// -----------------------------------------------
// Injection traits and hooks
// -----------------------------------------------

/// Append-only session event sink. Implementations persist/forward events.
pub trait EventSink: Send + Sync {
    fn emit(&self, event: SessionEvent);
}

/// Context persistence injection point (maps to upstream session store
/// message/part persistence). Later implemented by `witcode-storage`.
pub trait ContextStore: Send + Sync {
    fn load_messages<'a>(
        &'a self,
        session_id: &'a str,
    ) -> crate::BoxFuture<'a, CoreResult<Vec<ModelInputMessage>>>;

    fn append_message<'a>(
        &'a self,
        session_id: &'a str,
        message: ModelInputMessage,
    ) -> crate::BoxFuture<'a, CoreResult<()>>;

    fn replace_messages<'a>(
        &'a self,
        session_id: &'a str,
        messages: Vec<ModelInputMessage>,
    ) -> crate::BoxFuture<'a, CoreResult<()>>;
}

/// Request passed to the optional compaction hook.
#[derive(Debug, Clone)]
pub struct CompactionRequest {
    pub session_id: String,
    pub turn_id: String,
    pub trace_id: String,
    pub messages: Vec<ModelInputMessage>,
    pub pre_compact_token_count: u64,
    pub trigger: CompactTrigger,
    pub custom_instructions: Option<String>,
}

/// Replacement history produced by a compaction hook.
#[derive(Debug, Clone)]
pub struct CompactionOutcome {
    pub messages: Vec<ModelInputMessage>,
    pub summary: Option<String>,
    pub boundary: CompactBoundaryPayload,
}

/// Compaction hook / insertion point. A real implementation invokes a summary
/// model request built from `build_compact_prompt` and persists the boundary.
pub trait ContextCompactor: Send + Sync {
    fn compact<'a>(
        &'a self,
        request: CompactionRequest,
        cancel: CancelToken,
    ) -> crate::BoxFuture<'a, CoreResult<CompactionOutcome>>;
}

// -----------------------------------------------
// Configuration / requests / outcomes
// -----------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelRetryPolicy {
    pub max_attempts: u32,
    pub initial_delay_ms: u64,
    pub max_delay_ms: u64,
}

impl Default for ModelRetryPolicy {
    fn default() -> Self {
        Self {
            max_attempts: 3,
            initial_delay_ms: 500,
            max_delay_ms: 8_000,
        }
    }
}

impl ModelRetryPolicy {
    pub fn delay_for_attempt(&self, attempt: u32) -> u64 {
        if self.initial_delay_ms == 0 {
            return 0;
        }
        let exponent = attempt.saturating_sub(1).min(16);
        let delay = self.initial_delay_ms.saturating_mul(1u64 << exponent);
        delay.min(self.max_delay_ms)
    }
}

/// Runtime configuration (`AgentConfig` subset relevant to the turn loop).
#[derive(Debug, Clone)]
pub struct AgentConfig {
    pub session_id: SessionId,
    pub provider_id: String,
    pub model_id: String,
    /// Maximum model<->tool steps per turn. Default 50.
    pub max_steps: u32,
    /// Optional cap on executed/scheduled tool calls per turn.
    pub max_tool_calls: Option<u32>,
    /// Optional token budget for the turn (`error_max_budget` when exceeded).
    pub max_total_tokens: Option<u64>,
    pub temperature: Option<f64>,
    pub max_tokens: Option<u64>,
    pub model_retry: ModelRetryPolicy,
    pub context: ContextBuilderConfig,
    pub compact: AutoCompactPolicyConfig,
    pub microcompact: LocalMicrocompactPolicyConfig,
    pub permission_mode: crate::types::CollaborationMode,
    pub plan_enabled: Option<bool>,
    pub max_tool_concurrency: usize,
    /// Initial messages used when no `ContextStore` is injected.
    pub initial_messages: Vec<ModelInputMessage>,
    /// Whether to announce context sections (context_prefix / session_context
    /// / environment / model / date) into history on the first turn.
    pub announce_context: bool,
    /// Whether to inject the per-turn `<total_tokens>{remaining} tokens
    /// left</total_tokens>` advisory reminder (session snapshot of
    /// `totalTokensReminderEnabled`). The reminder is request-scoped (sent
    /// with every model call of the turn, never persisted), only reminds and
    /// never blocks the turn.
    pub total_tokens_reminder: bool,
    /// This session's already-consumed model tokens before the turn starts.
    /// Supplied by the host (per-session accounting); `None` = 0. Tokens used
    /// by this turn are added from its own usage list for later requests.
    pub total_tokens_used: Option<u64>,
}

impl Default for AgentConfig {
    fn default() -> Self {
        Self {
            session_id: crate::types::create_session_id(),
            provider_id: "witcode".to_string(),
            model_id: "default".to_string(),
            max_steps: 50,
            max_tool_calls: None,
            max_total_tokens: None,
            temperature: None,
            max_tokens: None,
            model_retry: ModelRetryPolicy::default(),
            context: ContextBuilderConfig::default(),
            compact: AutoCompactPolicyConfig::default(),
            microcompact: LocalMicrocompactPolicyConfig::default(),
            permission_mode: crate::types::CollaborationMode::Build,
            plan_enabled: None,
            max_tool_concurrency: 4,
            initial_messages: Vec::new(),
            announce_context: true,
            total_tokens_reminder: false,
            total_tokens_used: None,
        }
    }
}

/// Request to run one turn.
#[derive(Debug, Clone)]
pub struct TurnRequest {
    pub input: String,
    pub attachments: Vec<TurnAttachment>,
    pub cancel: CancelToken,
}

impl TurnRequest {
    pub fn new(input: impl Into<String>) -> Self {
        Self {
            input: input.into(),
            attachments: Vec::new(),
            cancel: CancelToken::new(),
        }
    }

    pub fn with_attachments(mut self, attachments: Vec<TurnAttachment>) -> Self {
        self.attachments = attachments;
        self
    }

    pub fn with_cancel(mut self, cancel: CancelToken) -> Self {
        self.cancel = cancel;
        self
    }
}

/// Normalized result of one turn.
#[derive(Debug, Clone)]
pub struct TurnOutcome {
    pub turn_id: String,
    pub trace_id: String,
    pub response: String,
    pub result_type: TurnResultType,
    pub usage: Option<ModelUsageSummary>,
    pub usage_total_tokens: u64,
    pub tool_call_count: u32,
    pub steps: u32,
    pub duration_ms: u64,
    pub error: Option<ErrorPayload>,
}

/// Injected runtime dependencies.
pub struct AgentRuntimeDeps {
    pub provider: Arc<dyn ModelProvider>,
    pub tools: Arc<dyn ToolExecutor>,
    pub approval: Arc<dyn ApprovalGate>,
    pub event_sink: Arc<dyn EventSink>,
    pub store: Option<Arc<dyn ContextStore>>,
    pub compactor: Option<Arc<dyn ContextCompactor>>,
}

/// Native Rust agent runtime core for Phase 1B.
pub struct AgentRuntime {
    deps: AgentRuntimeDeps,
    config: AgentConfig,
    event_sequence: AtomicU64,
    turn_number: AtomicU32,
    context_announced: AtomicBool,
    history: Mutex<Vec<ModelInputMessage>>,
    last_context_tokens: Mutex<Option<u64>>,
    last_assistant_completed_at_ms: Mutex<Option<i64>>,
    activity: AtomicU8,
}

impl AgentRuntime {
    pub fn new(deps: AgentRuntimeDeps, config: AgentConfig) -> Self {
        let history = config.initial_messages.clone();
        Self {
            deps,
            config,
            event_sequence: AtomicU64::new(0),
            turn_number: AtomicU32::new(0),
            context_announced: AtomicBool::new(false),
            history: Mutex::new(history),
            last_context_tokens: Mutex::new(None),
            last_assistant_completed_at_ms: Mutex::new(None),
            activity: AtomicU8::new(ACTIVITY_IDLE),
        }
    }

    pub fn config(&self) -> &AgentConfig {
        &self.config
    }

    pub fn deps(&self) -> &AgentRuntimeDeps {
        &self.deps
    }

    pub fn history_snapshot(&self) -> Vec<ModelInputMessage> {
        self.history
            .lock()
            .map(|history| history.clone())
            .unwrap_or_default()
    }

    /// Queue an additional input for the active turn (state machine input
    /// queue helper; drained by host integrations).
    pub fn queue_pending_input(machine: &mut TurnMachine, input: PendingTurnInput) {
        machine.queue_pending_input(input);
    }

    fn next_sequence(&self) -> u64 {
        self.event_sequence.fetch_add(1, Ordering::SeqCst)
    }

    /// Claims the runtime activity slot. Returns a busy error (never blocks)
    /// when the session is already running a turn or a compaction.
    fn begin_activity(&self, activity: u8, action: &str) -> CoreResult<ActivityGuard<'_>> {
        self.activity
            .compare_exchange(ACTIVITY_IDLE, activity, Ordering::SeqCst, Ordering::SeqCst)
            .map(|_| ActivityGuard {
                activity: &self.activity,
            })
            .map_err(|current| {
                let running = if current == ACTIVITY_COMPACT {
                    "a context compaction"
                } else {
                    "a turn"
                };
                CoreError::new(
                    CoreErrorType::TurnInProgress,
                    format!("Cannot {action}: the agent runtime is already running {running}."),
                )
                .with_recoverable(true)
            })
    }

    fn emit_payload<T: Serialize>(
        &self,
        turn_id: Option<&str>,
        trace_id: &str,
        event_type: SessionEventType,
        payload: &T,
    ) {
        let event = SessionEvent::from_payload(
            self.config.session_id.clone(),
            turn_id.map(str::to_string),
            event_type,
            trace_id,
            self.next_sequence(),
            Utc::now(),
            payload,
        );
        self.deps.event_sink.emit(event);
    }

    fn emit_stream_event(
        &self,
        assistant_message_id: &str,
        turn_id: &str,
        trace_id: &str,
        event: ModelStreamEvent,
    ) {
        let mut part_id = None;
        let mut tool_call_id = None;
        let mut tool_name = None;
        let mut input = None;
        let mut provider_executed = None;
        let (kind, delta, done): (ModelStreamingKind, String, bool) = match event {
            ModelStreamEvent::Start => (ModelStreamingKind::Start, String::new(), false),
            ModelStreamEvent::TextStart { id, .. } => {
                part_id = Some(id);
                (ModelStreamingKind::TextStart, String::new(), false)
            }
            ModelStreamEvent::TextDelta { id, text, .. } => {
                part_id = id;
                (ModelStreamingKind::TextDelta, text, false)
            }
            ModelStreamEvent::TextEnd { id, .. } => {
                part_id = Some(id);
                (ModelStreamingKind::TextEnd, String::new(), false)
            }
            ModelStreamEvent::ReasoningStart { id, .. } => {
                part_id = Some(id);
                (ModelStreamingKind::ReasoningStart, String::new(), false)
            }
            ModelStreamEvent::ReasoningDelta { id, text, .. } => {
                part_id = id;
                (ModelStreamingKind::ReasoningDelta, text, false)
            }
            ModelStreamEvent::ReasoningEnd { id, .. } => {
                part_id = Some(id);
                (ModelStreamingKind::ReasoningEnd, String::new(), false)
            }
            ModelStreamEvent::ToolInputStart {
                id,
                tool_name: name,
                provider_executed: executed,
            } => {
                tool_call_id = Some(id);
                tool_name = Some(name);
                provider_executed = executed;
                (ModelStreamingKind::ToolInputStart, String::new(), false)
            }
            ModelStreamEvent::ToolInputDelta { id, delta } => {
                tool_call_id = Some(id);
                (ModelStreamingKind::ToolInputDelta, delta, false)
            }
            ModelStreamEvent::ToolInputEnd { id } => {
                tool_call_id = Some(id);
                (ModelStreamingKind::ToolInputEnd, String::new(), false)
            }
            ModelStreamEvent::ToolCall { tool_call } => {
                tool_call_id = Some(tool_call.id);
                tool_name = Some(tool_call.name);
                input = Some(tool_call.input);
                provider_executed = tool_call.provider_executed;
                (ModelStreamingKind::ToolCall, String::new(), false)
            }
            ModelStreamEvent::ProviderToolResult { .. } => return,
            ModelStreamEvent::Finish { .. } => (ModelStreamingKind::Finish, String::new(), true),
            ModelStreamEvent::Error { .. } => (ModelStreamingKind::Error, String::new(), true),
        };
        let payload = ModelStreamingPayload {
            delta,
            done,
            kind: Some(kind),
            assistant_message_id: Some(assistant_message_id.to_string()),
            part_id,
            tool_call_id,
            tool_name,
            input,
            provider_executed,
        };
        self.emit_payload(
            Some(turn_id),
            trace_id,
            SessionEventType::ModelStreaming,
            &payload,
        );
    }

    async fn append_history(
        &self,
        messages: &mut Vec<ModelInputMessage>,
        message: ModelInputMessage,
    ) -> CoreResult<()> {
        if let Some(store) = &self.deps.store {
            store
                .append_message(&self.config.session_id, message.clone())
                .await?;
        }
        messages.push(message);
        Ok(())
    }

    async fn replace_history(
        &self,
        messages: &mut Vec<ModelInputMessage>,
        next: Vec<ModelInputMessage>,
    ) -> CoreResult<()> {
        if let Some(store) = &self.deps.store {
            store
                .replace_messages(&self.config.session_id, next.clone())
                .await?;
        }
        // Keep the runtime's in-memory history in sync with the applied
        // replacement whether or not a persistent store is configured, so
        // store-less turns and `history_snapshot` observe the replaced
        // messages. A failed store write returns above before anything is
        // updated here (fail-closed).
        {
            let mut history = self
                .history
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            *history = next.clone();
        }
        *messages = next;
        Ok(())
    }

    fn fail_turn(
        &self,
        machine: &mut TurnMachine,
        turn_id: &str,
        trace_id: &str,
        error: CoreError,
    ) -> CoreError {
        let turn_phase = machine.state.phase.as_str().to_string();
        let error_payload = error.to_payload();
        machine.fail(crate::turn::TurnErrorState {
            error_type: error.error_type.as_str().to_string(),
            message: error.message.clone(),
            recoverable: error.recoverable,
        });
        self.emit_payload(
            Some(turn_id),
            trace_id,
            SessionEventType::TurnError,
            &TurnErrorPayload {
                error: error_payload,
                turn_phase,
                input_id: None,
            },
        );
        error
    }

    #[allow(clippy::too_many_arguments)]
    fn finish_turn_outcome(
        &self,
        machine: &mut TurnMachine,
        turn_id: &str,
        trace_id: &str,
        response: String,
        result_type: TurnResultType,
        usage_list: &[ModelUsage],
        tool_call_count: u32,
        steps: u32,
        assistant_rounds: u64,
        started: Instant,
    ) -> TurnOutcome {
        let final_response = if result_type == TurnResultType::Cancelled {
            String::new()
        } else {
            response
        };
        if machine
            .complete(final_response.clone(), result_type)
            .is_err()
        {
            machine.state.phase = TurnPhase::Completing;
            machine.state.final_response = Some(final_response.clone());
            machine.state.result_type = result_type;
            machine.state.completed_at = Some(Utc::now());
        }
        let usage = crate::types::create_model_usage_summary(usage_list);
        let usage_total_tokens: u64 = usage_list.iter().map(ModelUsage::total_tokens_value).sum();
        let duration_ms = started.elapsed().as_millis() as u64;
        self.emit_payload(
            Some(turn_id),
            trace_id,
            SessionEventType::TurnComplete,
            &TurnCompletePayload {
                response: final_response.clone(),
                token_count: usage_total_tokens,
                usage: usage.clone(),
                tool_call_count: u64::from(tool_call_count),
                history_round_count: Some(assistant_rounds),
                duration: duration_ms,
                input_id: None,
                result_type,
                background_subagent_result_consumed: None,
                workflow_result_consumed: None,
                preserve_queue_auto_drain_on_cancel: None,
            },
        );
        TurnOutcome {
            turn_id: turn_id.to_string(),
            trace_id: trace_id.to_string(),
            response: final_response,
            result_type,
            usage,
            usage_total_tokens,
            tool_call_count,
            steps,
            duration_ms,
            error: None,
        }
    }

    /// Run a single turn end-to-end.
    pub async fn run_turn(&self, request: TurnRequest) -> Result<TurnOutcome, CoreError> {
        let _activity = self.begin_activity(ACTIVITY_TURN, "start a turn")?;
        let turn_id = create_turn_id();
        let trace_id = create_trace_id();
        let turn_number = self.turn_number.fetch_add(1, Ordering::SeqCst) + 1;

        let mut messages = match &self.deps.store {
            Some(store) => match store.load_messages(&self.config.session_id).await {
                Ok(loaded) => loaded,
                Err(error) => {
                    let payload = TurnErrorPayload {
                        error: error.to_payload(),
                        turn_phase: "idle".to_string(),
                        input_id: None,
                    };
                    self.emit_payload(
                        Some(&turn_id),
                        &trace_id,
                        SessionEventType::TurnError,
                        &payload,
                    );
                    return Err(error);
                }
            },
            None => self
                .history
                .lock()
                .map(|history| history.clone())
                .unwrap_or_default(),
        };

        let mut machine = TurnMachine::create(
            self.config.session_id.clone(),
            turn_number,
            request.input.clone(),
            Some(trace_id.clone()),
            Some(turn_id.clone()),
        );
        machine.state.attachments =
            (!request.attachments.is_empty()).then(|| request.attachments.clone());

        let attachments_payload: Option<Vec<Value>> = if request.attachments.is_empty() {
            None
        } else {
            Some(
                request
                    .attachments
                    .iter()
                    .map(|attachment| serde_json::to_value(attachment).unwrap_or(Value::Null))
                    .collect(),
            )
        };
        self.emit_payload(
            Some(&turn_id),
            &trace_id,
            SessionEventType::TurnStarted,
            &TurnStartedPayload {
                is_first_message: Some(turn_number == 1),
                input_origin: None,
                execution_started_at: Some(Utc::now().timestamp_millis()),
                turn_number,
                input: request.input.clone(),
                message_id: Some(create_message_id()),
                input_id: None,
                foreground_execution_id: None,
                query_id: None,
                input_source: None,
                input_visibility: None,
                execution_kind: None,
                attachments: (!request.attachments.is_empty()).then(|| request.attachments.clone()),
            },
        );

        let result = async {
            if let Err(error) = machine.start() {
                return Err(self.fail_turn(&mut machine, &turn_id, &trace_id, error));
            }
            self.execute_turn(
                request,
                &turn_id,
                &trace_id,
                &mut machine,
                &mut messages,
                attachments_payload,
            )
            .await
        }
        .await;

        if self.deps.store.is_none() {
            if let Ok(mut history) = self.history.lock() {
                *history = messages;
            }
        }
        result
    }

    async fn execute_turn(
        &self,
        request: TurnRequest,
        turn_id: &str,
        trace_id: &str,
        machine: &mut TurnMachine,
        messages: &mut Vec<ModelInputMessage>,
        attachments_payload: Option<Vec<Value>>,
    ) -> CoreResult<TurnOutcome> {
        let started = Instant::now();
        let cancel = request.cancel.clone();
        let mut usage_list: Vec<ModelUsage> = Vec::new();
        let mut tool_call_count: u32 = 0;
        let mut steps: u32 = 0;
        let mut assistant_rounds: u64 = 0;
        let mut consecutive_auto_compact_failures: u32 = 0;

        // Build context (system messages + ordered sections).
        let mut context_config = self.config.context.clone();
        if context_config.model.is_none() {
            context_config.model = Some(ModelIdentity::new(
                self.config.provider_id.clone(),
                self.config.model_id.clone(),
            ));
        }
        let context_result = match ContextBuilder::new(context_config).build() {
            Ok(result) => result,
            Err(error) => {
                return Err(self.fail_turn(machine, turn_id, trace_id, error));
            }
        };

        if cancel.is_cancelled() {
            return Ok(self.finish_turn_outcome(
                machine,
                turn_id,
                trace_id,
                String::new(),
                TurnResultType::Cancelled,
                &usage_list,
                tool_call_count,
                steps,
                assistant_rounds,
                started,
            ));
        }

        // First turn: announce context sections into history.
        if self.config.announce_context && !self.context_announced.swap(true, Ordering::SeqCst) {
            let reminders = build_context_reminder_entries(&context_result);
            for (source, body) in reminders {
                let wrapped = match wrap_system_reminder_for_source(source, &body) {
                    Ok(wrapped) => wrapped,
                    Err(error) => {
                        return Err(self.fail_turn(machine, turn_id, trace_id, error));
                    }
                };
                let message = ModelInputMessage::user(wrapped);
                if let Err(error) = self.append_history(messages, message).await {
                    return Err(self.fail_turn(machine, turn_id, trace_id, error));
                }
            }
        }

        // Persist and emit the user input.
        if !request.input.is_empty() || request.attachments.is_empty() {
            if let Err(error) = self
                .append_history(messages, ModelInputMessage::user(request.input.clone()))
                .await
            {
                return Err(self.fail_turn(machine, turn_id, trace_id, error));
            }
        }
        self.emit_payload(
            Some(turn_id),
            trace_id,
            SessionEventType::UserMessage,
            &UserMessagePayload {
                content: request.input.clone(),
                attachments: attachments_payload,
            },
        );

        // Prompt attachments are appended after the user message as wrapped
        // `<system-reminder>` bodies (matching prompt_attachment source).
        for attachment in &request.attachments {
            let input = prompt_attachment_input_from_turn_attachment(attachment);
            let bodies = build_prompt_attachment_reminder_bodies(&input);
            for body in bodies {
                let wrapped = match wrap_system_reminder_for_source(
                    SystemReminderSource::PromptAttachment,
                    &body,
                ) {
                    Ok(wrapped) => wrapped,
                    Err(error) => {
                        return Err(self.fail_turn(machine, turn_id, trace_id, error));
                    }
                };
                if let Err(error) = self
                    .append_history(messages, ModelInputMessage::user(wrapped))
                    .await
                {
                    return Err(self.fail_turn(machine, turn_id, trace_id, error));
                }
            }
        }

        // Per-session `<total_tokens>` advisory reminder (preference snapshot).
        // The host supplies this session's already-used tokens; tokens used
        // by earlier requests of this same turn are added from `usage_list`.
        // It is request-scoped (injected into each model call, never
        // persisted), only reminds and never limits the turn.
        let session_tokens_used_before_turn = self.config.total_tokens_used.unwrap_or(0);

        let max_steps = self.config.max_steps.max(1);
        let model_name = format!("{}/{}", self.config.provider_id, self.config.model_id);

        for step_index in 0..max_steps {
            if cancel.is_cancelled() {
                return Ok(self.finish_turn_outcome(
                    machine,
                    turn_id,
                    trace_id,
                    String::new(),
                    TurnResultType::Cancelled,
                    &usage_list,
                    tool_call_count,
                    steps,
                    assistant_rounds,
                    started,
                ));
            }

            // ---- Pre-request compaction (microcompact + auto compact hook) ----
            if let Err(error) = self
                .run_pre_request_compaction(
                    turn_id,
                    trace_id,
                    messages,
                    &mut consecutive_auto_compact_failures,
                    &cancel,
                )
                .await
            {
                if error.is_cancellation() || cancel.is_cancelled() {
                    return Ok(self.finish_turn_outcome(
                        machine,
                        turn_id,
                        trace_id,
                        String::new(),
                        TurnResultType::Cancelled,
                        &usage_list,
                        tool_call_count,
                        steps,
                        assistant_rounds,
                        started,
                    ));
                }
                return Err(self.fail_turn(machine, turn_id, trace_id, error));
            }

            // ---- Build request messages + tools ----
            let mut request_messages = context_result.system_messages.clone();
            request_messages.extend(messages.iter().cloned());
            if self.config.total_tokens_reminder {
                // Per-session usage: what the host reported before this turn
                // plus what this turn has already consumed in prior requests.
                let used = session_tokens_used_before_turn.saturating_add(
                    usage_list
                        .iter()
                        .map(ModelUsage::total_tokens_value)
                        .sum::<u64>(),
                );
                if let Some(body) = total_tokens_reminder_body_for_used(used) {
                    match wrap_system_reminder_for_source(
                        SystemReminderSource::TotalTokensReminder,
                        &body,
                    ) {
                        Ok(wrapped) => request_messages.push(ModelInputMessage::user(wrapped)),
                        Err(error) => {
                            return Err(self.fail_turn(machine, turn_id, trace_id, error));
                        }
                    }
                }
            }
            // Per-request reply-language reminder: re-anchors the preferred
            // language at the end of the prompt on every model call, including
            // after English tool output. Request-scoped (never persisted), so
            // changing the setting takes effect on the next turn.
            if let Some(reply_language) = self.config.context.reply_language.as_deref() {
                if let Some(body) = build_reply_language_reminder(reply_language) {
                    match wrap_system_reminder_for_source(SystemReminderSource::Language, &body) {
                        Ok(wrapped) => request_messages.push(ModelInputMessage::user(wrapped)),
                        Err(error) => {
                            return Err(self.fail_turn(machine, turn_id, trace_id, error));
                        }
                    }
                }
            }
            let tool_contracts = self.deps.tools.tools();

            let request_messages_payload: Vec<ModelRequestMessage> = request_messages
                .iter()
                .map(|message| ModelRequestMessage {
                    role: message.role,
                    content: message.text(),
                    tool_calls: message.tool_calls.as_ref().map(|calls| {
                        calls
                            .iter()
                            .map(|call| ToolCallPayload {
                                id: call.id.clone(),
                                name: call.name.clone(),
                                input: call.input.clone(),
                            })
                            .collect()
                    }),
                    tool_call_id: message.tool_call_id.clone(),
                })
                .collect();
            let context_composition =
                compute_context_composition(&context_result, &request_messages, &tool_contracts);
            self.emit_payload(
                Some(turn_id),
                trace_id,
                SessionEventType::ModelRequest,
                &ModelRequestPayload {
                    messages: request_messages_payload,
                    provider_id: self.config.provider_id.clone(),
                    model_id: self.config.model_id.clone(),
                    query_source: Some("main_turn".to_string()),
                    temperature: self.config.temperature,
                    max_tokens: self.config.max_tokens,
                    context_composition: Some(context_composition),
                },
            );

            if let Err(error) =
                machine.start_model_request(model_name.clone(), request_messages.clone())
            {
                return Err(self.fail_turn(machine, turn_id, trace_id, error));
            }

            let model_request = ModelRequest {
                provider_id: self.config.provider_id.clone(),
                model_id: self.config.model_id.clone(),
                messages: request_messages,
                tools: tool_contracts.clone(),
                temperature: self.config.temperature,
                max_tokens: self.config.max_tokens,
                response_json_schema: None,
                metadata: None,
            };

            // ---- Provider invocation with retry ----
            let assistant_message_id = create_message_id();
            let response = self
                .call_provider_with_retry(
                    model_request,
                    &assistant_message_id,
                    turn_id,
                    trace_id,
                    &cancel,
                )
                .await;
            let response = match response {
                Ok(response) => response,
                Err(error) => {
                    if error.is_cancellation() || cancel.is_cancelled() {
                        return Ok(self.finish_turn_outcome(
                            machine,
                            turn_id,
                            trace_id,
                            String::new(),
                            TurnResultType::Cancelled,
                            &usage_list,
                            tool_call_count,
                            steps,
                            assistant_rounds,
                            started,
                        ));
                    }
                    return Err(self.fail_turn(machine, turn_id, trace_id, error));
                }
            };

            if let Err(error) = machine.receive_model_response(&response.text) {
                return Err(self.fail_turn(machine, turn_id, trace_id, error));
            }
            if let Some(context_tokens) = response.usage.context_tokens() {
                if let Ok(mut last) = self.last_context_tokens.lock() {
                    *last = Some(context_tokens);
                }
            }

            let all_tool_calls = response.tool_calls.clone().unwrap_or_default();
            self.emit_payload(
                Some(turn_id),
                trace_id,
                SessionEventType::ModelComplete,
                &ModelCompletePayload {
                    content: response.text.clone(),
                    stop_reason: response.finish_reason.clone(),
                    usage: response.usage.clone(),
                    tool_call_count: Some(all_tool_calls.len() as u64),
                    query_source: Some("main_turn".to_string()),
                    context_window: None,
                    cache_hit: None,
                    context_usage_breakdown: None,
                    file_changes: None,
                },
            );

            usage_list.push(response.usage.clone());
            steps = step_index + 1;

            if cancel.is_cancelled() {
                return Ok(self.finish_turn_outcome(
                    machine,
                    turn_id,
                    trace_id,
                    String::new(),
                    TurnResultType::Cancelled,
                    &usage_list,
                    tool_call_count,
                    steps,
                    assistant_rounds,
                    started,
                ));
            }

            // Token budget check.
            if let Some(max_total) = self.config.max_total_tokens {
                let used: u64 = usage_list.iter().map(ModelUsage::total_tokens_value).sum();
                if used > max_total {
                    return Ok(self.finish_turn_outcome(
                        machine,
                        turn_id,
                        trace_id,
                        response.text.clone(),
                        TurnResultType::ErrorMaxBudget,
                        &usage_list,
                        tool_call_count,
                        steps,
                        assistant_rounds,
                        started,
                    ));
                }
            }

            // Local (non-provider-executed) tool calls only.
            let local_tool_calls: Vec<ModelToolCall> = all_tool_calls
                .iter()
                .filter(|call| call.provider_executed != Some(true))
                .cloned()
                .collect();

            if local_tool_calls.is_empty() {
                // ---- Final assistant response ----
                let assistant_message = ModelInputMessage::assistant(response.text.clone());
                if let Err(error) = self.append_history(messages, assistant_message).await {
                    return Err(self.fail_turn(machine, turn_id, trace_id, error));
                }
                assistant_rounds += 1;
                if let Ok(mut last_completed) = self.last_assistant_completed_at_ms.lock() {
                    *last_completed = Some(Utc::now().timestamp_millis());
                }
                self.emit_payload(
                    Some(turn_id),
                    trace_id,
                    SessionEventType::AssistantMessage,
                    &AssistantMessagePayload {
                        content: response.text.clone(),
                        tool_calls: None,
                    },
                );
                return Ok(self.finish_turn_outcome(
                    machine,
                    turn_id,
                    trace_id,
                    response.text.clone(),
                    TurnResultType::Success,
                    &usage_list,
                    tool_call_count,
                    steps,
                    assistant_rounds,
                    started,
                ));
            }

            // Tool-call budget check before scheduling any call.
            if let Some(max_calls) = self.config.max_tool_calls {
                if tool_call_count.saturating_add(local_tool_calls.len() as u32) > max_calls {
                    return Ok(self.finish_turn_outcome(
                        machine,
                        turn_id,
                        trace_id,
                        response.text.clone(),
                        TurnResultType::ErrorMaxToolCalls,
                        &usage_list,
                        tool_call_count,
                        steps,
                        assistant_rounds,
                        started,
                    ));
                }
            }

            let schedule = build_tool_schedule(&local_tool_calls, &tool_contracts);
            if let Err(error) = machine.schedule_tools(&local_tool_calls, schedule.clone()) {
                return Err(self.fail_turn(machine, turn_id, trace_id, error));
            }

            // Persist the assistant tool-call message before executing tools.
            let assistant_message = ModelInputMessage::assistant_with_tool_calls(
                response.text.clone(),
                local_tool_calls.clone(),
            );
            if let Err(error) = self.append_history(messages, assistant_message).await {
                return Err(self.fail_turn(machine, turn_id, trace_id, error));
            }
            assistant_rounds += 1;

            self.emit_payload(
                Some(turn_id),
                trace_id,
                SessionEventType::AssistantMessage,
                &AssistantMessagePayload {
                    content: response.text.clone(),
                    tool_calls: Some(
                        local_tool_calls
                            .iter()
                            .map(|call| ToolCallPayload {
                                id: call.id.clone(),
                                name: call.name.clone(),
                                input: call.input.clone(),
                            })
                            .collect(),
                    ),
                },
            );

            // Schedule events.
            let schedule_payload = ToolSchedulePayload::from(&schedule);
            let mut group_index_by_call: HashMap<&str, usize> = HashMap::new();
            for (group_index, group) in schedule.parallel_groups.iter().enumerate() {
                for call_id in group {
                    group_index_by_call.insert(call_id.as_str(), group_index);
                }
            }
            for call in &local_tool_calls {
                let item = schedule
                    .items
                    .iter()
                    .find(|item| item.tool_call_id == call.id);
                let payload = ToolCallScheduledPayload {
                    tool_call_id: call.id.clone(),
                    assistant_message_id: Some(assistant_message_id.clone()),
                    tool_name: call.name.clone(),
                    input: call.input.clone(),
                    dependencies: item.map(|item| item.dependencies.clone()),
                    parallel_group_index: group_index_by_call.get(call.id.as_str()).copied(),
                    can_run_parallel: item.map(|item| item.can_run_parallel),
                    display: None,
                    schedule: schedule_payload.clone(),
                };
                self.emit_payload(
                    Some(turn_id),
                    trace_id,
                    SessionEventType::ToolCallScheduled,
                    &payload,
                );
            }

            if let Err(error) = machine.start_tool_execution() {
                return Err(self.fail_turn(machine, turn_id, trace_id, error));
            }
            tool_call_count = tool_call_count.saturating_add(local_tool_calls.len() as u32);

            // ---- Approval + execution per tool call ----
            let mut success_count: u64 = 0;
            let mut error_count: u64 = 0;
            for call in &local_tool_calls {
                if cancel.is_cancelled() {
                    return Ok(self.finish_turn_outcome(
                        machine,
                        turn_id,
                        trace_id,
                        String::new(),
                        TurnResultType::Cancelled,
                        &usage_list,
                        tool_call_count,
                        steps,
                        assistant_rounds,
                        started,
                    ));
                }
                let contract = find_tool_contract(&tool_contracts, &call.name).cloned();
                let capability = contract
                    .as_ref()
                    .map(PermissionCapability::from_tool_contract)
                    .unwrap_or_default();
                let mut permission_request = PermissionRequest::new(
                    self.config.session_id.clone(),
                    trace_id,
                    call.id.clone(),
                    call.name.clone(),
                    call.input.clone(),
                    self.config.permission_mode,
                    capability,
                )
                .with_turn_id(turn_id.to_string());
                permission_request.plan_enabled = self.config.plan_enabled;
                if !self.config.context.working_directory.is_empty() {
                    permission_request.working_directory =
                        Some(self.config.context.working_directory.clone());
                }

                let check = self.deps.approval.check_permission(&permission_request);
                let mut effective_input = call.input.clone();
                let mut denied_reason: Option<String> = None;
                let mut permission_handoff: Option<PermissionHandoff> = None;

                match check.decision {
                    crate::permission::PermissionBehavior::Allow => {}
                    crate::permission::PermissionBehavior::Deny => {
                        let reason = check.reason.clone().unwrap_or_else(|| {
                            format!("Permission to use {} has been denied.", call.name)
                        });
                        self.emit_payload(
                            Some(turn_id),
                            trace_id,
                            SessionEventType::PermissionDenied,
                            &PermissionDeniedPayload {
                                tool_call_id: call.id.clone(),
                                tool_name: call.name.clone(),
                                reason: reason.clone(),
                                input_summary: Some(call.input.clone()),
                            },
                        );
                        machine.resolve_permission_with_reason(
                            &call.id,
                            PermissionDecision::Deny,
                            None,
                            Some(reason.clone()),
                        );
                        denied_reason = Some(reason);
                    }
                    crate::permission::PermissionBehavior::Ask => {
                        let request_id = permission_request.request_id.clone();
                        let approved_input = permission_request.input.clone();
                        let request_state = PermissionRequestState {
                            tool_call_id: call.id.clone(),
                            tool_name: call.name.clone(),
                            risk_level: check.risk_level.as_str().to_string(),
                            requested_at: Utc::now(),
                        };
                        if let Err(error) = machine.request_permission(request_state) {
                            return Err(self.fail_turn(machine, turn_id, trace_id, error));
                        }
                        self.emit_payload(
                            Some(turn_id),
                            trace_id,
                            SessionEventType::PermissionRequested,
                            &PermissionRequestedPayload {
                                approval_mode: check.approval_mode,
                                request_id: Some(request_id.clone()),
                                tool_call_id: call.id.clone(),
                                tool_name: call.name.clone(),
                                risk_level: check.risk_level,
                                reason: check.reason.clone().unwrap_or_else(|| {
                                    format!("Tool {} requires approval", call.name)
                                }),
                                input: call.input.clone(),
                                suggested_permission_updates: None,
                                options_policy: check.options_policy,
                                full_access_supported: None,
                            },
                        );
                        let approval = self.deps.approval.clone();
                        let permission_future = approval
                            .request_permission_with_cancel(permission_request, cancel.clone());
                        tokio::pin!(permission_future);
                        let permission_result = tokio::select! {
                            biased;
                            _ = cancel.cancelled() => {
                                // Let the cancellable approval flow observe the
                                // token and release broker pending state instead
                                // of dropping its future in place.
                                match tokio::time::timeout(
                                    PERMISSION_CANCEL_GRACE,
                                    &mut permission_future,
                                )
                                .await
                                {
                                    Ok(result) => result,
                                    Err(_) => Err(CoreError::turn_cancelled()),
                                }
                            }
                            result = &mut permission_future => result,
                        };
                        if cancel.is_cancelled() {
                            return Ok(self.finish_turn_outcome(
                                machine,
                                turn_id,
                                trace_id,
                                String::new(),
                                TurnResultType::Cancelled,
                                &usage_list,
                                tool_call_count,
                                steps,
                                assistant_rounds,
                                started,
                            ));
                        }
                        match permission_result {
                            Ok(result) => {
                                self.emit_payload(
                                    Some(turn_id),
                                    trace_id,
                                    SessionEventType::PermissionResolved,
                                    &PermissionResolvedPayload {
                                        request_id: Some(request_id.clone()),
                                        tool_call_id: call.id.clone(),
                                        decision: result.decision,
                                        reason: result.reason.clone(),
                                        modified_input: result.modified_input.clone(),
                                    },
                                );
                                machine.resolve_permission_with_reason(
                                    &call.id,
                                    result.decision,
                                    result.modified_input.clone(),
                                    result.reason.clone(),
                                );
                                match result.decision {
                                    PermissionDecision::Allow => {
                                        permission_handoff = Some(PermissionHandoff {
                                            request_id,
                                            tool_call_id: call.id.clone(),
                                            tool_name: call.name.clone(),
                                            input: approved_input,
                                            result: result.clone(),
                                        });
                                    }
                                    PermissionDecision::Modify => {
                                        if let Some(modified) = result.modified_input.clone() {
                                            effective_input = modified.clone();
                                            permission_handoff = Some(PermissionHandoff {
                                                request_id,
                                                tool_call_id: call.id.clone(),
                                                tool_name: call.name.clone(),
                                                input: modified,
                                                result: result.clone(),
                                            });
                                        }
                                    }
                                    PermissionDecision::Deny | PermissionDecision::Escalate => {
                                        denied_reason = Some(result.reason.unwrap_or_else(|| {
                                            format!(
                                                "Permission to use {} has been denied.",
                                                call.name
                                            )
                                        }));
                                    }
                                }
                            }
                            Err(error) => {
                                if error.is_cancellation() || cancel.is_cancelled() {
                                    return Ok(self.finish_turn_outcome(
                                        machine,
                                        turn_id,
                                        trace_id,
                                        String::new(),
                                        TurnResultType::Cancelled,
                                        &usage_list,
                                        tool_call_count,
                                        steps,
                                        assistant_rounds,
                                        started,
                                    ));
                                }
                                let reason = error.message.clone();
                                self.emit_payload(
                                    Some(turn_id),
                                    trace_id,
                                    SessionEventType::PermissionDenied,
                                    &PermissionDeniedPayload {
                                        tool_call_id: call.id.clone(),
                                        tool_name: call.name.clone(),
                                        reason: reason.clone(),
                                        input_summary: Some(call.input.clone()),
                                    },
                                );
                                machine.resolve_permission_with_reason(
                                    &call.id,
                                    PermissionDecision::Deny,
                                    None,
                                    Some(reason.clone()),
                                );
                                denied_reason = Some(reason);
                            }
                        }
                        if machine.state.phase == TurnPhase::AwaitingPermission {
                            if let Err(error) = machine.start_tool_execution() {
                                return Err(self.fail_turn(machine, turn_id, trace_id, error));
                            }
                        }
                    }
                }

                if let Some(reason) = denied_reason {
                    let content = MessageContent::Text(reason.clone());
                    let error_payload = ErrorPayload {
                        code: Some("PERMISSION_DENIED".to_string()),
                        detail: None,
                        underlying_error_message: None,
                        underlying_error_detail: None,
                        error_type: "permission_denied".to_string(),
                        message: reason.clone(),
                        attribution: None,
                        retryable: Some(false),
                        stack: None,
                        data: None,
                    };
                    self.emit_payload(
                        Some(turn_id),
                        trace_id,
                        SessionEventType::ToolCallResult,
                        &ToolCallResultPayload {
                            tool_call_id: call.id.clone(),
                            result: ToolResultPayload {
                                success: false,
                                content: reason.clone(),
                                display: None,
                                perf: None,
                                error: Some(error_payload),
                                truncated: None,
                                original_bytes: None,
                                returned_bytes: None,
                                budget_strategy: None,
                                artifact_path: None,
                            },
                            duration: 0,
                            skill_metadata: None,
                            plugin_id: None,
                        },
                    );
                    if let Err(error) = machine.complete_tool(
                        &call.id,
                        ToolResultState {
                            success: false,
                            content: content.clone(),
                            error: None,
                        },
                    ) {
                        return Err(self.fail_turn(machine, turn_id, trace_id, error));
                    }
                    error_count += 1;
                    let tool_message =
                        ModelInputMessage::tool(content, call.id.clone(), call.name.clone())
                            .with_is_error(true);
                    if let Err(error) = self.append_history(messages, tool_message).await {
                        return Err(self.fail_turn(machine, turn_id, trace_id, error));
                    }
                    continue;
                }

                // Allowed: notify start then execute.
                self.emit_payload(
                    Some(turn_id),
                    trace_id,
                    SessionEventType::ToolCallStarted,
                    &ToolCallStartedPayload {
                        tool_call_id: call.id.clone(),
                        tool_name: Some(call.name.clone()),
                        started_at: Utc::now(),
                        display: None,
                        read_only: contract.as_ref().and_then(|contract| contract.read_only),
                        side_effect_scope: contract
                            .as_ref()
                            .and_then(|contract| contract.side_effect_scope),
                    },
                );
                let invocation = ToolInvocation {
                    tool_call_id: call.id.clone(),
                    name: call.name.clone(),
                    input: effective_input.clone(),
                };
                let tool_ctx = ToolCallContext {
                    session_id: self.config.session_id.clone(),
                    turn_id: turn_id.to_string(),
                    trace_id: trace_id.to_string(),
                    cancel: cancel.clone(),
                };
                let tool_started = Instant::now();
                let tools = self.deps.tools.clone();
                let tool_result = tokio::select! {
                    biased;
                    _ = cancel.cancelled() => {
                        return Ok(self.finish_turn_outcome(
                            machine,
                            turn_id,
                            trace_id,
                            String::new(),
                            TurnResultType::Cancelled,
                            &usage_list,
                            tool_call_count,
                            steps,
                            assistant_rounds,
                            started,
                        ));
                    }
                    result = tools.execute_with_permission(invocation, tool_ctx, permission_handoff) => result,
                };
                let duration_ms = tool_started.elapsed().as_millis() as u64;
                if cancel.is_cancelled() {
                    return Ok(self.finish_turn_outcome(
                        machine,
                        turn_id,
                        trace_id,
                        String::new(),
                        TurnResultType::Cancelled,
                        &usage_list,
                        tool_call_count,
                        steps,
                        assistant_rounds,
                        started,
                    ));
                }

                match tool_result {
                    Ok(output) => {
                        let content_text =
                            crate::types::model_message_content_to_text(&output.content);
                        let success = output.success;
                        let display = if success {
                            browser_screenshot_display(&output.content)
                        } else {
                            None
                        };
                        self.emit_payload(
                            Some(turn_id),
                            trace_id,
                            SessionEventType::ToolCallResult,
                            &ToolCallResultPayload {
                                tool_call_id: call.id.clone(),
                                result: ToolResultPayload {
                                    success,
                                    content: content_text.clone(),
                                    display,
                                    perf: None,
                                    error: output.error.clone(),
                                    truncated: None,
                                    original_bytes: None,
                                    returned_bytes: None,
                                    budget_strategy: None,
                                    artifact_path: None,
                                },
                                duration: duration_ms,
                                skill_metadata: None,
                                plugin_id: None,
                            },
                        );
                        if let Err(error) = machine.complete_tool(
                            &call.id,
                            ToolResultState {
                                success,
                                content: output.content.clone(),
                                error: None,
                            },
                        ) {
                            return Err(self.fail_turn(machine, turn_id, trace_id, error));
                        }
                        if success {
                            success_count += 1;
                        } else {
                            error_count += 1;
                        }
                        let history_content = if !success && content_text.is_empty() {
                            MessageContent::Text("Tool execution failed".to_string())
                        } else {
                            output.content.clone()
                        };
                        let mut tool_message = ModelInputMessage::tool(
                            history_content,
                            call.id.clone(),
                            call.name.clone(),
                        );
                        if !success {
                            tool_message = tool_message.with_is_error(true);
                        }
                        if let Err(error) = self.append_history(messages, tool_message).await {
                            return Err(self.fail_turn(machine, turn_id, trace_id, error));
                        }
                    }
                    Err(error) => {
                        if error.is_cancellation() || cancel.is_cancelled() {
                            return Ok(self.finish_turn_outcome(
                                machine,
                                turn_id,
                                trace_id,
                                String::new(),
                                TurnResultType::Cancelled,
                                &usage_list,
                                tool_call_count,
                                steps,
                                assistant_rounds,
                                started,
                            ));
                        }
                        self.emit_payload(
                            Some(turn_id),
                            trace_id,
                            SessionEventType::ToolCallError,
                            &ToolCallErrorPayload {
                                tool_call_id: call.id.clone(),
                                error: error.to_payload(),
                                skill_metadata: None,
                                plugin_id: None,
                            },
                        );
                        let reason =
                            format!("Tool execution failed: {}: {}", call.name, error.message);
                        let content = MessageContent::Text(reason);
                        if let Err(error) = machine.complete_tool(
                            &call.id,
                            ToolResultState {
                                success: false,
                                content: content.clone(),
                                error: None,
                            },
                        ) {
                            return Err(self.fail_turn(machine, turn_id, trace_id, error));
                        }
                        error_count += 1;
                        let tool_message =
                            ModelInputMessage::tool(content, call.id.clone(), call.name.clone())
                                .with_is_error(true);
                        if let Err(error) = self.append_history(messages, tool_message).await {
                            return Err(self.fail_turn(machine, turn_id, trace_id, error));
                        }
                    }
                }
            }

            if machine.state.phase == TurnPhase::AwaitingPermission {
                if let Err(error) = machine.start_tool_execution() {
                    return Err(self.fail_turn(machine, turn_id, trace_id, error));
                }
            }
            if let Err(error) = machine.aggregate_results() {
                return Err(self.fail_turn(machine, turn_id, trace_id, error));
            }
            self.emit_payload(
                Some(turn_id),
                trace_id,
                SessionEventType::ToolBatchComplete,
                &ToolBatchCompletePayload {
                    tool_call_ids: local_tool_calls
                        .iter()
                        .map(|call| call.id.clone())
                        .collect(),
                    success_count,
                    error_count,
                },
            );
        }

        // Step budget exhausted.
        Ok(self.finish_turn_outcome(
            machine,
            turn_id,
            trace_id,
            machine.state.streaming_content.clone(),
            TurnResultType::ErrorMaxTurns,
            &usage_list,
            tool_call_count,
            max_steps,
            assistant_rounds,
            started,
        ))
    }

    async fn call_provider_with_retry(
        &self,
        request: ModelRequest,
        assistant_message_id: &str,
        turn_id: &str,
        trace_id: &str,
        cancel: &CancelToken,
    ) -> CoreResult<ModelTextResult> {
        let max_attempts = self.config.model_retry.max_attempts.max(1);
        let mut attempt = 0u32;
        loop {
            attempt += 1;
            if cancel.is_cancelled() {
                return Err(CoreError::turn_cancelled());
            }
            let on_event = |event: ModelStreamEvent| {
                self.emit_stream_event(assistant_message_id, turn_id, trace_id, event);
            };
            let call_context = ProviderCallContext {
                session_id: &self.config.session_id,
                turn_id,
                trace_id,
                cancel,
                on_event: &on_event,
            };
            match self
                .deps
                .provider
                .stream_text(request.clone(), call_context)
                .await
            {
                Ok(response) => return Ok(response),
                Err(error) => {
                    if cancel.is_cancelled() || error.is_cancellation() {
                        return Err(CoreError::turn_cancelled());
                    }
                    // The event payload reports whether the error itself is
                    // retryable (upstream model adapter classification);
                    // `will_retry` is this attempt's retry-budget decision.
                    let will_retry = error.retryable && attempt < max_attempts;
                    self.emit_payload(
                        Some(turn_id),
                        trace_id,
                        SessionEventType::ModelError,
                        &ModelErrorPayload {
                            error: error.to_payload(),
                            retryable: error.retryable,
                        },
                    );
                    if !will_retry {
                        return Err(error);
                    }
                    let delay_ms = self.config.model_retry.delay_for_attempt(attempt);
                    if delay_ms > 0 {
                        tokio::select! {
                            biased;
                            _ = cancel.cancelled() => return Err(CoreError::turn_cancelled()),
                            _ = tokio::time::sleep(Duration::from_millis(delay_ms)) => {}
                        }
                    }
                }
            }
        }
    }

    /// Emits the `compact_completed` timeline event shared by the automatic
    /// and manual compaction paths.
    #[allow(clippy::too_many_arguments)]
    fn emit_compact_completed(
        &self,
        event_turn_id: Option<&str>,
        trace_id: &str,
        operation_id: String,
        timeline_message_id: String,
        trigger: CompactTrigger,
        phase: CompactPhase,
        compact_reason: CompactReason,
        boundary: &CompactBoundaryPayload,
        post_compact_tokens: u64,
        started_at: i64,
    ) {
        let mut completed_payload = compact_timeline_payload(
            operation_id,
            timeline_message_id,
            CompactTimelineStatus::Completed,
            trigger,
        );
        completed_payload.phase = Some(phase);
        completed_payload.compact_reason = Some(compact_reason);
        completed_payload.boundary_id = Some(boundary.boundary_id.clone());
        completed_payload.pre_compact_token_count = Some(boundary.pre_compact_token_count);
        completed_payload.post_compact_token_count = Some(post_compact_tokens);
        completed_payload.started_at = Some(started_at);
        completed_payload.ended_at = Some(Utc::now().timestamp_millis());
        self.emit_payload(
            event_turn_id,
            trace_id,
            SessionEventType::CompactCompleted,
            &completed_payload,
        );
    }

    /// Emits the `compact_failed` timeline event shared by the automatic and
    /// manual compaction paths. `status` distinguishes a genuine failure from
    /// an interruption (`CompactTimelineStatus::Interrupted`).
    #[allow(clippy::too_many_arguments)]
    fn emit_compact_failed(
        &self,
        event_turn_id: Option<&str>,
        trace_id: &str,
        operation_id: String,
        timeline_message_id: String,
        status: CompactTimelineStatus,
        trigger: CompactTrigger,
        phase: CompactPhase,
        compact_reason: CompactReason,
        reason: String,
        pre_compact_token_count: u64,
        started_at: i64,
    ) {
        let mut failed_payload =
            compact_timeline_payload(operation_id, timeline_message_id, status, trigger);
        failed_payload.phase = Some(phase);
        failed_payload.compact_reason = Some(compact_reason);
        failed_payload.reason = Some(reason);
        failed_payload.pre_compact_token_count = Some(pre_compact_token_count);
        failed_payload.started_at = Some(started_at);
        failed_payload.ended_at = Some(Utc::now().timestamp_millis());
        self.emit_payload(
            event_turn_id,
            trace_id,
            SessionEventType::CompactFailed,
            &failed_payload,
        );
    }

    /// Run one standalone (manual, `/compact`) compaction while the session is
    /// idle.
    ///
    /// Success replaces the persisted history and emits
    /// `compact_started` -> `compact_boundary` -> `compact_completed`. A
    /// compactor error, cancellation or history-store write failure emits
    /// `compact_failed` (`status = failed` / `interrupted`) and leaves the
    /// history untouched.
    /// A concurrent turn or compaction is rejected up front with no lifecycle
    /// events (fail-closed; this runtime has no operation queue).
    pub async fn compact_now(
        &self,
        custom_instructions: Option<String>,
        cancel: CancelToken,
    ) -> CoreResult<CompactionOutcome> {
        let _activity = self.begin_activity(ACTIVITY_COMPACT, "compact the conversation")?;
        if cancel.is_cancelled() {
            return Err(CoreError::cancelled());
        }
        let Some(compactor) = self.deps.compactor.clone() else {
            return Err(CoreError::configuration(
                "No ContextCompactor is configured for this runtime.",
            ));
        };

        let turn_id = create_turn_id();
        let trace_id = create_trace_id();
        let operation_id = create_compact_boundary_id();
        let timeline_message_id = create_message_id();
        let started_at = Utc::now().timestamp_millis();

        let mut messages = match &self.deps.store {
            Some(store) => store.load_messages(&self.config.session_id).await?,
            None => self.history_snapshot(),
        };
        let pre_compact_token_count = estimate_message_tokens(&messages);

        let mut started_payload = compact_timeline_payload(
            operation_id.clone(),
            timeline_message_id.clone(),
            CompactTimelineStatus::Started,
            CompactTrigger::Manual,
        );
        started_payload.phase = Some(CompactPhase::StandaloneTurn);
        started_payload.compact_reason = Some(CompactReason::UserRequested);
        started_payload.pre_compact_token_count = Some(pre_compact_token_count);
        started_payload.attempt = Some(1);
        started_payload.max_attempts = Some(1);
        started_payload.started_at = Some(started_at);
        self.emit_payload(
            None,
            &trace_id,
            SessionEventType::CompactStarted,
            &started_payload,
        );

        if !has_enough_messages_to_compact(&messages) {
            let error = CoreError::invalid_input("Not enough conversation history to compact.");
            self.emit_compact_failed(
                None,
                &trace_id,
                operation_id,
                timeline_message_id,
                CompactTimelineStatus::Failed,
                CompactTrigger::Manual,
                CompactPhase::StandaloneTurn,
                CompactReason::UserRequested,
                error.message.clone(),
                pre_compact_token_count,
                started_at,
            );
            return Err(error);
        }

        let request = CompactionRequest {
            session_id: self.config.session_id.clone(),
            turn_id: turn_id.clone(),
            trace_id: trace_id.clone(),
            messages: messages.clone(),
            pre_compact_token_count,
            trigger: CompactTrigger::Manual,
            custom_instructions,
        };
        let compact_result = tokio::select! {
            biased;
            _ = cancel.cancelled() => Err(CoreError::cancelled()),
            result = compactor.compact(request, cancel.clone()) => result,
        };

        match compact_result {
            Ok(outcome) if outcome.messages.is_empty() => {
                let error = CoreError::model_error(
                    "Compaction produced an empty conversation history.",
                    false,
                );
                self.emit_compact_failed(
                    None,
                    &trace_id,
                    operation_id,
                    timeline_message_id,
                    CompactTimelineStatus::Failed,
                    CompactTrigger::Manual,
                    CompactPhase::StandaloneTurn,
                    CompactReason::UserRequested,
                    error.message.clone(),
                    pre_compact_token_count,
                    started_at,
                );
                Err(error)
            }
            Ok(_outcome) if cancel.is_cancelled() => {
                self.emit_compact_failed(
                    None,
                    &trace_id,
                    operation_id,
                    timeline_message_id,
                    CompactTimelineStatus::Interrupted,
                    CompactTrigger::Manual,
                    CompactPhase::StandaloneTurn,
                    CompactReason::UserRequested,
                    "Compaction was cancelled before its result was applied.".to_string(),
                    pre_compact_token_count,
                    started_at,
                );
                Err(CoreError::cancelled())
            }
            Ok(outcome) => {
                let post_compact_tokens = estimate_message_tokens(&outcome.messages);
                // `replace_history` only assigns the in-memory history after the
                // store write succeeds, and the SQLite store commits inside a
                // transaction, so a failure here leaves the pre-compaction
                // history intact. Report it on the compact timeline instead of
                // leaving the sequence stuck at `compact_started`.
                if let Err(error) = self
                    .replace_history(&mut messages, outcome.messages.clone())
                    .await
                {
                    self.emit_compact_failed(
                        None,
                        &trace_id,
                        operation_id,
                        timeline_message_id,
                        CompactTimelineStatus::Failed,
                        CompactTrigger::Manual,
                        CompactPhase::StandaloneTurn,
                        CompactReason::UserRequested,
                        error.message.clone(),
                        pre_compact_token_count,
                        started_at,
                    );
                    return Err(error);
                }
                if let Ok(mut last_tokens) = self.last_context_tokens.lock() {
                    *last_tokens = Some(post_compact_tokens);
                }
                self.emit_payload(
                    None,
                    &trace_id,
                    SessionEventType::CompactBoundary,
                    &outcome.boundary,
                );
                self.emit_compact_completed(
                    None,
                    &trace_id,
                    operation_id,
                    timeline_message_id,
                    CompactTrigger::Manual,
                    CompactPhase::StandaloneTurn,
                    CompactReason::UserRequested,
                    &outcome.boundary,
                    post_compact_tokens,
                    started_at,
                );
                Ok(outcome)
            }
            Err(error) => {
                let cancelled = error.is_cancellation() || cancel.is_cancelled();
                let (status, reason, returned) = if cancelled {
                    (
                        CompactTimelineStatus::Interrupted,
                        "Compaction was cancelled.".to_string(),
                        CoreError::cancelled(),
                    )
                } else {
                    (CompactTimelineStatus::Failed, error.message.clone(), error)
                };
                self.emit_compact_failed(
                    None,
                    &trace_id,
                    operation_id,
                    timeline_message_id,
                    status,
                    CompactTrigger::Manual,
                    CompactPhase::StandaloneTurn,
                    CompactReason::UserRequested,
                    reason,
                    pre_compact_token_count,
                    started_at,
                );
                Err(returned)
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn run_pre_request_compaction(
        &self,
        turn_id: &str,
        trace_id: &str,
        messages: &mut Vec<ModelInputMessage>,
        consecutive_auto_compact_failures: &mut u32,
        cancel: &CancelToken,
    ) -> CoreResult<()> {
        // 1. Local microcompaction (clears old compactable tool results).
        let auto_compact_threshold = get_auto_compact_threshold(&self.config.compact);
        let mut micro_config = self.config.microcompact.clone();
        let effective_threshold = micro_config
            .threshold_tokens
            .unwrap_or_else(|| build_default_microcompact_threshold(auto_compact_threshold));
        micro_config.threshold_tokens = Some(effective_threshold);
        let now_ms = Utc::now().timestamp_millis();
        let last_completed = self
            .last_assistant_completed_at_ms
            .lock()
            .ok()
            .and_then(|value| *value);
        let micro_input = LocalMicrocompactInput {
            config: &micro_config,
            last_assistant_completed_at_ms: last_completed,
            messages,
            resolve_tool_result_name: None,
            now_ms: Some(now_ms),
        };
        let micro_result = maybe_local_microcompact_messages(micro_input);
        if micro_result.decision.reason == LocalMicrocompactDecisionReason::Applied {
            if let Some(payload) = micro_result.payload {
                let full_payload =
                    payload.with_trace(trace_id.to_string(), Some(turn_id.to_string()));
                self.replace_history(messages, micro_result.messages)
                    .await?;
                self.emit_payload(
                    Some(turn_id),
                    trace_id,
                    SessionEventType::MicrocompactBoundary,
                    &full_payload,
                );
            }
        }

        // 2. Auto-compaction policy + optional hook.
        let token_override = self
            .last_context_tokens
            .lock()
            .ok()
            .and_then(|value| *value)
            .filter(|tokens| *tokens > 0)
            .map(|tokens| AutoCompactTokenOverride {
                base_token_count: Some(tokens),
                cache_read_tokens: None,
                cache_write_tokens: None,
                context_usage_token_count: Some(tokens),
                incremental_token_count: None,
                output_tokens: None,
                source: AutoCompactTokenSource::ProviderUsage,
                token_count: tokens,
            });
        let decision = should_auto_compact(AutoCompactInput {
            messages,
            config: &self.config.compact,
            consecutive_failures: *consecutive_auto_compact_failures,
            token_override: token_override.as_ref(),
            has_enough_history: None,
        });
        if !decision.should_compact {
            return Ok(());
        }
        let Some(compactor) = self.deps.compactor.clone() else {
            tracing::debug!(
                session_id = %self.config.session_id,
                "auto-compaction threshold reached but no ContextCompactor is configured"
            );
            return Ok(());
        };

        let operation_id = create_compact_boundary_id();
        let timeline_message_id = create_message_id();
        let started_at = Utc::now().timestamp_millis();
        let mut started_payload = compact_timeline_payload(
            operation_id.clone(),
            timeline_message_id.clone(),
            CompactTimelineStatus::Started,
            CompactTrigger::Auto,
        );
        started_payload.phase = Some(CompactPhase::PreRequest);
        started_payload.compact_reason = Some(CompactReason::ContextLimit);
        started_payload.pre_compact_token_count = Some(decision.token_count);
        started_payload.attempt = Some(1);
        started_payload.max_attempts = Some(1);
        started_payload.started_at = Some(started_at);
        self.emit_payload(
            Some(turn_id),
            trace_id,
            SessionEventType::CompactStarted,
            &started_payload,
        );

        let request = CompactionRequest {
            session_id: self.config.session_id.clone(),
            turn_id: turn_id.to_string(),
            trace_id: trace_id.to_string(),
            messages: messages.clone(),
            pre_compact_token_count: decision.token_count,
            trigger: CompactTrigger::Auto,
            custom_instructions: None,
        };
        let compact_future = compactor.compact(request, cancel.clone());
        let compact_result = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(CoreError::turn_cancelled()),
            result = compact_future => result,
        };
        match compact_result {
            Ok(outcome) if outcome.messages.is_empty() => {
                *consecutive_auto_compact_failures += 1;
                tracing::warn!(
                    session_id = %self.config.session_id,
                    consecutive_failures = *consecutive_auto_compact_failures,
                    "auto-compaction produced an empty replacement history"
                );
                self.emit_compact_failed(
                    Some(turn_id),
                    trace_id,
                    operation_id,
                    timeline_message_id,
                    CompactTimelineStatus::Failed,
                    CompactTrigger::Auto,
                    CompactPhase::PreRequest,
                    CompactReason::ContextLimit,
                    "Compaction produced an empty conversation history.".to_string(),
                    decision.token_count,
                    started_at,
                );
                Ok(())
            }
            Ok(outcome) => {
                let post_compact_tokens = estimate_message_tokens(&outcome.messages);
                if let Err(error) = self.replace_history(messages, outcome.messages).await {
                    *consecutive_auto_compact_failures += 1;
                    tracing::warn!(
                        session_id = %self.config.session_id,
                        error = %error,
                        consecutive_failures = *consecutive_auto_compact_failures,
                        max_failures = MAX_CONSECUTIVE_AUTOCOMPACT_FAILURES,
                        "auto-compaction failed to replace history"
                    );
                    self.emit_compact_failed(
                        Some(turn_id),
                        trace_id,
                        operation_id,
                        timeline_message_id,
                        CompactTimelineStatus::Failed,
                        CompactTrigger::Auto,
                        CompactPhase::PreRequest,
                        CompactReason::ContextLimit,
                        error.message.clone(),
                        decision.token_count,
                        started_at,
                    );
                    return Ok(());
                }
                *consecutive_auto_compact_failures = 0;
                self.emit_payload(
                    Some(turn_id),
                    trace_id,
                    SessionEventType::CompactBoundary,
                    &outcome.boundary,
                );
                self.emit_compact_completed(
                    Some(turn_id),
                    trace_id,
                    operation_id,
                    timeline_message_id,
                    CompactTrigger::Auto,
                    CompactPhase::PreRequest,
                    CompactReason::ContextLimit,
                    &outcome.boundary,
                    post_compact_tokens,
                    started_at,
                );
                Ok(())
            }
            Err(error) => {
                if error.is_cancellation() || cancel.is_cancelled() {
                    return Err(CoreError::turn_cancelled());
                }
                *consecutive_auto_compact_failures += 1;
                tracing::warn!(
                    session_id = %self.config.session_id,
                    error = %error,
                    consecutive_failures = *consecutive_auto_compact_failures,
                    max_failures = MAX_CONSECUTIVE_AUTOCOMPACT_FAILURES,
                    "auto-compaction failed"
                );
                self.emit_compact_failed(
                    Some(turn_id),
                    trace_id,
                    operation_id,
                    timeline_message_id,
                    CompactTimelineStatus::Failed,
                    CompactTrigger::Auto,
                    CompactPhase::PreRequest,
                    CompactReason::ContextLimit,
                    error.message.clone(),
                    decision.token_count,
                    started_at,
                );
                Ok(())
            }
        }
    }
}

const COMPOSITION_CATEGORY_IDS: [&str; 11] = [
    "system_prompt",
    "meta_user_context",
    "skills",
    "tool_prompt",
    "system_tool_schemas",
    "mcp_tool_schemas",
    "app_tool_schemas",
    "deferred_tool_schemas",
    "reminders",
    "compact_summary",
    "messages",
];

struct CompositionCategory {
    id: &'static str,
    chars: u64,
    tokens: u64,
    items: Vec<(String, u64)>,
}

impl CompositionCategory {
    fn add_item(&mut self, name: &str, tokens: u64) {
        let truncated: String = name.chars().take(200).collect();
        self.items.push((truncated, tokens));
    }

    fn into_json(mut self) -> Value {
        self.items
            .sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        self.items.truncate(50);
        let mut object = serde_json::Map::new();
        object.insert("id".to_string(), Value::String(self.id.to_string()));
        object.insert("tokens".to_string(), Value::from(self.tokens));
        object.insert("chars".to_string(), Value::from(self.chars));
        if !self.items.is_empty() {
            let items = self
                .items
                .into_iter()
                .map(|(name, tokens)| serde_json::json!({ "name": name, "tokens": tokens }))
                .collect::<Vec<_>>();
            object.insert("items".to_string(), Value::Array(items));
        }
        Value::Object(object)
    }
}

fn classify_context_section(section: &crate::context::ContextSection) -> usize {
    if section.source == ContextSource::Tools {
        return 3;
    }
    if section.injection_target == ContextInjectionTarget::MetaUser {
        return 1;
    }
    if matches!(
        section.source,
        ContextSource::RequestUserContext
            | ContextSource::Memory
            | ContextSource::MemoryNotes
            | ContextSource::SubagentNotes
    ) {
        return 1;
    }
    0
}

/// Compute the 11-category context composition (chars + estimated tokens +
/// per-item attribution) for a single model request. Categories stay in the
/// fixed protocol order regardless of whether they contain data.
fn compute_context_composition(
    context_result: &ContextBuildResult,
    request_messages: &[ModelInputMessage],
    tool_contracts: &[ModelToolContract],
) -> Value {
    let mut categories: Vec<CompositionCategory> = COMPOSITION_CATEGORY_IDS
        .iter()
        .map(|id| CompositionCategory {
            id,
            chars: 0,
            tokens: 0,
            items: Vec::new(),
        })
        .collect();

    // Context sections -> system_prompt / meta_user_context / tool_prompt.
    for section in &context_result.sections {
        let index = classify_context_section(section);
        let chars = section.chars as u64;
        let tokens = section.tokens as u64;
        let category = &mut categories[index];
        category.chars = category.chars.saturating_add(chars);
        category.tokens = category.tokens.saturating_add(tokens);
        category.add_item(&section.name, tokens);
    }

    // Tool contracts -> system / mcp / app / deferred tool schemas.
    for tool in tool_contracts {
        let serialized = serde_json::json!({
            "name": tool.name,
            "description": tool.description,
            "inputSchema": tool.input_schema,
        })
        .to_string();
        let chars = serialized.chars().count() as u64;
        let tokens = estimate_tokens(&serialized) as u64;
        let index = if tool.defer_loading == Some(true) {
            7
        } else if tool.name.starts_with("mcp__") {
            5
        } else if tool.name.starts_with("app__") {
            6
        } else {
            4
        };
        let category = &mut categories[index];
        category.chars = category.chars.saturating_add(chars);
        category.tokens = category.tokens.saturating_add(tokens);
        category.add_item(&tool.name, tokens);
    }

    // Request messages (system messages + history) -> messages; an optional
    // compact boundary message is attributed to compact_summary instead.
    for (index, message) in request_messages.iter().enumerate() {
        let text = message.text();
        let mut chars = text.chars().count() as u64;
        let mut tokens = estimate_tokens(&text) as u64;
        if let Some(calls) = message.tool_calls.as_ref() {
            for call in calls {
                let serialized = serde_json::json!({
                    "name": call.name,
                    "input": call.input,
                })
                .to_string();
                chars = chars.saturating_add(serialized.chars().count() as u64);
                tokens = tokens.saturating_add(estimate_tokens(&serialized) as u64);
            }
        }
        let is_compact_summary =
            text.contains("compact_boundary") || text.contains("<compact_summary>");
        let category_index = if is_compact_summary { 9 } else { 10 };
        let item_name = format!("messages[{}] {}", index, message.role.as_str());
        let category = &mut categories[category_index];
        category.chars = category.chars.saturating_add(chars);
        category.tokens = category.tokens.saturating_add(tokens);
        category.add_item(&item_name, tokens);
    }

    let estimated_tokens: u64 = categories.iter().map(|category| category.tokens).sum();
    let categories_json = categories
        .into_iter()
        .map(CompositionCategory::into_json)
        .collect::<Vec<_>>();
    serde_json::json!({
        "tokenMethod": "estimated",
        "estimatedTokens": estimated_tokens,
        "categories": categories_json,
    })
}

/// Build ordered context reminder entries from a context build result:
/// context_prefix / session_context first, then environment (env info merged
/// with desktop context), model, date.
pub fn build_context_reminder_entries(
    result: &ContextBuildResult,
) -> Vec<(SystemReminderSource, String)> {
    let mut entries: Vec<(SystemReminderSource, String)> = Vec::new();
    for attachment in &result.meta_user_attachments {
        let source = match attachment.source {
            crate::context::ContextMetaUserAttachmentSource::ContextPrefix => {
                SystemReminderSource::ContextPrefix
            }
            crate::context::ContextMetaUserAttachmentSource::SessionContext => {
                SystemReminderSource::SessionContext
            }
        };
        entries.push((source, attachment.content.clone()));
    }
    let env_content = result
        .sections
        .iter()
        .find(|section| section.source == ContextSource::EnvInfo)
        .map(|section| section.content.clone());
    let desktop_content = result
        .sections
        .iter()
        .find(|section| section.source == ContextSource::DesktopContext)
        .map(|section| section.content.clone());
    match (env_content, desktop_content) {
        (Some(env), Some(desktop)) => {
            entries.push((
                SystemReminderSource::Environment,
                format!("{env}\n\n{desktop}"),
            ));
        }
        (Some(env), None) => entries.push((SystemReminderSource::Environment, env)),
        (None, Some(desktop)) => entries.push((SystemReminderSource::Environment, desktop)),
        (None, None) => {}
    }
    if let Some(model) = result
        .sections
        .iter()
        .find(|section| section.source == ContextSource::Model)
    {
        entries.push((SystemReminderSource::Model, model.content.clone()));
    }
    if let Some(date) = result
        .sections
        .iter()
        .find(|section| section.source == ContextSource::CurrentDate)
    {
        entries.push((SystemReminderSource::Date, date.content.clone()));
    }
    entries
}

fn prompt_attachment_input_from_turn_attachment(
    attachment: &TurnAttachment,
) -> PromptAttachmentReminderInput {
    let label = attachment
        .filename
        .clone()
        .or_else(|| attachment.path.clone())
        .or_else(|| attachment.mime_type.clone());
    let is_inline = attachment.source_kind == Some(TurnAttachmentSourceKind::ClipboardText)
        || !matches!(attachment.attachment_type, TurnAttachmentType::File);
    let kind = if is_inline {
        PromptAttachmentKind::InlineText
    } else {
        PromptAttachmentKind::File
    };
    let content = attachment.content.clone();
    if content.is_some() {
        PromptAttachmentReminderInput {
            content,
            kind: Some(kind),
            label,
            ..PromptAttachmentReminderInput::default()
        }
    } else {
        PromptAttachmentReminderInput {
            content: None,
            kind: Some(PromptAttachmentKind::Attachment),
            label,
            ..PromptAttachmentReminderInput::default()
        }
    }
}

// Re-export helper for callers that only need the compact decision type name.
pub type AutoCompactDecisionAlias = AutoCompactDecision;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn total_tokens_reminder_body_tracks_remaining_advisory_budget() {
        assert_eq!(
            total_tokens_reminder_body_for_used(0).as_deref(),
            Some("<total_tokens>15000000 tokens left</total_tokens>")
        );
        assert_eq!(
            total_tokens_reminder_body_for_used(12_345).as_deref(),
            Some("<total_tokens>14987655 tokens left</total_tokens>")
        );
        assert_eq!(
            total_tokens_reminder_body_for_used(TOTAL_TOKENS_BUDGET),
            None
        );
        assert_eq!(total_tokens_reminder_body_for_used(u64::MAX), None);
    }

    #[test]
    fn agent_config_defaults_to_reminder_disabled() {
        let config = AgentConfig::default();
        assert!(!config.total_tokens_reminder);
        assert_eq!(config.total_tokens_used, None);
    }
}
