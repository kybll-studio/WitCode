//! ConversationSnapshot and state-section wire types (`snapshot.ts`, `session-config.ts`,
//! `input-intent.ts`, `workflow-runs.ts`, `workflow-hook-review.ts`, `pluginInstall.ts`).

use std::collections::BTreeMap;

use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;

use crate::constants::MAX_PERMISSION_FEEDBACK_CHARS;
use crate::model::{
    is_non_empty, is_sha256_hex, validate_conversation_quotes, BotGroupInputSource,
    ContextCacheUsage, ContextUsageBreakdownItem, ConversationInputSource, ConversationQuote,
    GenUiContextEntry, HighspeedMessageMeta, InputOrigin, InteractionRequestOrigin, ModelSelection,
    PermissionResponse, SessionConfigState, SessionModelTransition, SharedContextImportState,
    SharedContextRef, SubmissionMode, ValidationResult, WorkspaceHookReviewTrustState,
};
use crate::rows::TurnHeaderRow;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum SessionPhase {
    Draft,
    Prewarming,
    Running,
    CompletedSuccess,
    CompletedInterrupted,
    Error,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum StopTargetKind {
    Assistant,
    Tool,
    Subagent,
    Compact,
    GoalVerifier,
    GoalContinuation,
    TurnSteer,
    Mixed,
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ActiveWorkKind {
    PrimaryTurn,
    ForegroundSubagent,
    Compact,
    GoalVerifier,
    GoalContinuation,
    TurnSteer,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ActiveWorkSummary {
    pub kind: ActiveWorkKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub foreground_execution_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_command_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_id: Option<String>,
    pub started_at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ErrorAttribution {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<ErrorSource>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_phase: Option<ErrorPhase>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exception_kind: Option<ExceptionKind>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_kind: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transport: Option<ErrorTransport>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status_code: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_error_code: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retryable: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub highspeed_card_id: Option<Option<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub highspeed_fallback_unavailable: Option<bool>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ErrorSource {
    Provider,
    Runtime,
    Tool,
    Network,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ErrorPhase {
    Prepare,
    Configuration,
    Connect,
    Response,
    Stream,
    Parse,
    Validation,
    Unhandled,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExceptionKind {
    ApiCall,
    Generic,
    Protocol,
    ProviderBusiness,
    Transport,
    TypeError,
    Validation,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ErrorTransport {
    Http,
    Sse,
    Websocket,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionErrorInfo {
    pub code: String,
    pub message: String,
    pub recoverable: bool,
    pub at: i64,
    pub source: ErrorSource,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trace_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub underlying_error_message: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub underlying_error_detail: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attribution: Option<ErrorAttribution>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ApiRetryState {
    pub attempt: f64,
    pub max_attempts: f64,
    pub next_retry_at: i64,
    pub reason_code: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum StopState {
    Idle,
    Stoppable,
    Stopping,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionControl {
    pub phase: SessionPhase,
    pub session_ended: bool,
    pub can_stop: bool,
    pub stop_state: StopState,
    pub stop_target_kind: StopTargetKind,
    pub active_works: Vec<ActiveWorkSummary>,
    pub last_error: Option<SessionErrorInfo>,
    pub api_retry: Option<ApiRetryState>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ActionAvailability {
    pub allowed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason_code: Option<String>,
}

impl ActionAvailability {
    pub fn allowed() -> Self {
        Self {
            allowed: true,
            reason_code: None,
        }
    }

    pub fn denied(reason_code: impl Into<String>) -> Self {
        Self {
            allowed: false,
            reason_code: Some(reason_code.into()),
        }
    }

    pub fn validate(&self) -> ValidationResult {
        if self.allowed {
            if self.reason_code.is_some() {
                return Err("allowed availability must not carry reasonCode".to_string());
            }
        } else if self.reason_code.is_none() {
            return Err("denied availability requires reasonCode".to_string());
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionActionAvailability {
    pub fork: ActionAvailability,
    pub compact: ActionAvailability,
    pub switch_model_config: ActionAvailability,
    pub set_followup_mode: ActionAvailability,
    pub queue_edit: ActionAvailability,
    pub send_queued_now: ActionAvailability,
    pub pause_goal: ActionAvailability,
    pub resume_goal: ActionAvailability,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rewind_files: Option<ActionAvailability>,
}

impl SessionActionAvailability {
    pub fn validate(&self) -> ValidationResult {
        for item in [
            &self.fork,
            &self.compact,
            &self.switch_model_config,
            &self.set_followup_mode,
            &self.queue_edit,
            &self.send_queued_now,
            &self.pause_goal,
            &self.resume_goal,
        ] {
            item.validate()?;
        }
        if let Some(item) = &self.rewind_files {
            item.validate()?;
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum InputRoutingMode {
    StartNow,
    Enqueue,
    Guide,
    Reject,
    Choice,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InputRouting {
    pub mode: InputRoutingMode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason_code: Option<String>,
}

impl InputRouting {
    pub fn validate(&self) -> ValidationResult {
        if self.mode == InputRoutingMode::Reject && self.reason_code.is_none() {
            return Err("inputRouting.mode=reject requires reasonCode".to_string());
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TitleSource {
    Default,
    Generated,
    Custom,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionMetaState {
    pub title: String,
    pub title_source: TitleSource,
}

impl Default for SessionMetaState {
    fn default() -> Self {
        Self {
            title: String::new(),
            title_source: TitleSource::Default,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ContextWindowState {
    pub used_tokens: f64,
    pub max_tokens: f64,
    pub auto_compact_threshold_tokens: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache: Option<ContextCacheUsage>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub breakdown: Option<Vec<ContextUsageBreakdownItem>>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CumulativeUsage {
    pub input_tokens: f64,
    pub output_tokens: f64,
    pub cache_read_tokens: f64,
    pub cache_write_tokens: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionUsageState {
    pub context_window: Option<ContextWindowState>,
    pub cumulative: CumulativeUsage,
}

impl Default for SessionUsageState {
    fn default() -> Self {
        Self {
            context_window: None,
            cumulative: CumulativeUsage {
                input_tokens: 0.0,
                output_tokens: 0.0,
                cache_read_tokens: 0.0,
                cache_write_tokens: 0.0,
            },
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct QueueItemEditLock {
    pub editor_id: String,
    pub client_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_origin: Option<InputOrigin>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum InputRequestedDelivery {
    Auto,
    StartNow,
    Queue,
    Guide,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum InputAdmittedDelivery {
    StartNow,
    Queue,
    Guide,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ConversationInputDelivery {
    pub requested: InputRequestedDelivery,
    pub admitted: InputAdmittedDelivery,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fallback_reason_code: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ConversationInputOrder {
    pub admission_seq: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub queue_position: Option<i64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum SteerState {
    NotRequested,
    Submitting,
    Steering,
    Guided,
    FellBack,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ConversationInputSteer {
    pub state: SteerState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason_code: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DispatchState {
    Admitted,
    Queued,
    Reserved,
    Promoting,
    Drained,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ConversationInputDispatch {
    pub state: DispatchState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reservation_id: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum QueueDispatchState {
    Queued,
    Reserved,
    Promoting,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct QueueItemDispatch {
    pub state: QueueDispatchState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reservation_id: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum InputIntentKind {
    SendText,
    SendGoalCommand,
    Compact,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct InputProvenance {
    pub source_command_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub queue_item_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_id: Option<String>,
}

/// `conversationInputIntentSchema` (strict).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ConversationInputIntent {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_origin: Option<InputOrigin>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bot_group_source: Option<BotGroupInputSource>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conversation_quotes: Option<Vec<ConversationQuote>>,
    pub source_command_id: String,
    pub queue_item_id: String,
    pub client_id: String,
    pub kind: InputIntentKind,
    pub text: String,
    #[serde(default)]
    pub attachments: Vec<crate::model::AttachmentRef>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_selection: Option<ModelSelection>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<SubmissionMode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan_enabled: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gen_ui_context: Option<Vec<GenUiContextEntry>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shared_context_refs: Option<Vec<SharedContextRef>>,
    pub delivery: ConversationInputDelivery,
    pub order: ConversationInputOrder,
    pub steer: ConversationInputSteer,
    pub dispatch: ConversationInputDispatch,
    pub admitted_at: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub highspeed: Option<HighspeedMessageMeta>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provenance: Option<InputProvenance>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<ConversationInputSource>,
}

impl ConversationInputIntent {
    pub fn validate(&self) -> ValidationResult {
        for (name, value) in [
            ("sourceCommandId", &self.source_command_id),
            ("queueItemId", &self.queue_item_id),
            ("clientId", &self.client_id),
        ] {
            if value.is_empty() {
                return Err(format!("{name} must be non-empty"));
            }
        }
        if let Some(refs) = &self.shared_context_refs {
            if refs.len() > 1 {
                return Err("sharedContextRefs max 1".to_string());
            }
            for item in refs {
                item.validate()?;
            }
        }
        if let Some(quotes) = &self.conversation_quotes {
            validate_conversation_quotes(quotes)?;
        }
        if let Some(gen_ui) = &self.gen_ui_context {
            crate::model::validate_gen_ui_context(gen_ui)?;
        }
        if let Some(meta) = &self.highspeed {
            meta.validate()?;
        }
        if let Some(source) = &self.source {
            source.validate()?;
        }
        if let Some(bot) = &self.bot_group_source {
            bot.validate()?;
        }
        Ok(())
    }
}

/// `queueItemSchema` (extends intent; dispatch narrowed).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct QueueItem {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_origin: Option<InputOrigin>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bot_group_source: Option<BotGroupInputSource>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conversation_quotes: Option<Vec<ConversationQuote>>,
    pub source_command_id: String,
    pub queue_item_id: String,
    pub client_id: String,
    pub kind: InputIntentKind,
    pub text: String,
    #[serde(default)]
    pub attachments: Vec<crate::model::AttachmentRef>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_selection: Option<ModelSelection>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<SubmissionMode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan_enabled: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gen_ui_context: Option<Vec<GenUiContextEntry>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shared_context_refs: Option<Vec<SharedContextRef>>,
    pub delivery: ConversationInputDelivery,
    pub order: ConversationInputOrder,
    pub steer: ConversationInputSteer,
    pub dispatch: QueueItemDispatch,
    pub admitted_at: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub highspeed: Option<HighspeedMessageMeta>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provenance: Option<InputProvenance>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<ConversationInputSource>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub automation_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_disallowlist: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub edit_lock: Option<QueueItemEditLock>,
}

impl QueueItem {
    pub fn to_intent(&self) -> ConversationInputIntent {
        ConversationInputIntent {
            input_origin: self.input_origin,
            bot_group_source: self.bot_group_source.clone(),
            conversation_quotes: self.conversation_quotes.clone(),
            source_command_id: self.source_command_id.clone(),
            queue_item_id: self.queue_item_id.clone(),
            client_id: self.client_id.clone(),
            kind: self.kind,
            text: self.text.clone(),
            attachments: self.attachments.clone(),
            model_selection: self.model_selection.clone(),
            mode: self.mode,
            plan_enabled: self.plan_enabled,
            gen_ui_context: self.gen_ui_context.clone(),
            shared_context_refs: self.shared_context_refs.clone(),
            delivery: self.delivery.clone(),
            order: self.order.clone(),
            steer: self.steer.clone(),
            dispatch: ConversationInputDispatch {
                state: match self.dispatch.state {
                    QueueDispatchState::Queued => DispatchState::Queued,
                    QueueDispatchState::Reserved => DispatchState::Reserved,
                    QueueDispatchState::Promoting => DispatchState::Promoting,
                },
                reservation_id: self.dispatch.reservation_id.clone(),
            },
            admitted_at: self.admitted_at,
            highspeed: self.highspeed.clone(),
            provenance: self.provenance.clone(),
            source: self.source.clone(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum QueuePauseReason {
    Stopped,
    Manual,
    Error,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct QueueState {
    pub items: Vec<QueueItem>,
    pub auto_drain: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pause_reason: Option<QueuePauseReason>,
}

impl Default for QueueState {
    fn default() -> Self {
        Self {
            items: Vec::new(),
            auto_drain: true,
            pause_reason: None,
        }
    }
}

// ── pending interactions ──

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PermissionOption {
    pub option_id: String,
    pub label: String,
    pub kind: PermissionOptionKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub response: Option<PermissionResponse>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum PermissionOptionKind {
    AllowOnce,
    AllowAlways,
    Deny,
    Custom,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PermissionRequestPayload {
    pub kind: PermissionPayloadKind,
    pub tool_call_id: String,
    pub tool_name: String,
    pub summary: String,
    pub detail: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub free_text: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin: Option<InteractionRequestOrigin>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode_switch: Option<PermissionModeSwitch>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub full_access_option: Option<PermissionOption>,
    pub options: Vec<PermissionOption>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PermissionPayloadKind {
    Permission,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum PermissionModeSwitch {
    Choose,
    FullAccessOnly,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UserInputOptionPayload {
    pub value: String,
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preview: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UserInputQuestionPayload {
    pub question: String,
    pub header: String,
    pub options: Vec<UserInputOptionPayload>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub multi_select: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UserInputSimpleOption {
    pub option_id: String,
    pub label: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UserInputRequestPayload {
    pub kind: UserInputPayloadKind,
    pub prompt: String,
    pub free_text: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub options: Option<Vec<UserInputSimpleOption>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sensitive: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trace_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schema: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub questions: Option<Vec<UserInputQuestionPayload>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current_question_index: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub answer_drafts: Option<BTreeMap<String, Vec<String>>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin: Option<InteractionRequestOrigin>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum UserInputPayloadKind {
    #[serde(rename = "userInput")]
    UserInput,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct WorkspaceHookReviewSourceFile {
    pub path: String,
    pub display_path: String,
    pub editable: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct WorkspaceHookReviewSummary {
    pub event_count: i64,
    pub hook_count: i64,
    pub pending_count: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct WorkspaceHookReviewItem {
    pub review_item_id: String,
    pub event: HookReviewEvent,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub matcher: Option<String>,
    #[serde(rename = "type")]
    pub item_type: HookReviewItemType,
    pub display_name: String,
    pub display_command: String,
    pub source_path: String,
    pub resolved_timeout_ms: i64,
    pub resolved_max_output_bytes: i64,
    pub execution_mode: HookExecutionMode,
    pub configured_enabled: bool,
    pub editable: bool,
    pub trust_state: WorkspaceHookReviewTrustState,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum HookReviewEvent {
    SessionStart,
    UserPromptSubmit,
    PreToolUse,
    PermissionRequest,
    PostToolUse,
    PostToolUseFailure,
    Stop,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum HookReviewItemType {
    Command,
    Process,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum HookExecutionMode {
    Foreground,
    Background,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceHookReviewRequestPayload {
    pub kind: WorkspaceHookReviewPayloadKind,
    pub review_flow_id: String,
    pub generation: i64,
    pub interaction_id: String,
    pub session_id: String,
    pub task_id: String,
    pub run_id: String,
    pub workspace_identity: String,
    pub workspace_label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote_session_id: Option<String>,
    pub bundle_digest: String,
    pub created_at: i64,
    pub deadline_at: i64,
    pub source_files: Vec<WorkspaceHookReviewSourceFile>,
    pub summary: WorkspaceHookReviewSummary,
    pub items: Vec<WorkspaceHookReviewItem>,
    pub warning_code: WorkspaceHookWarningCode,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum WorkspaceHookReviewPayloadKind {
    WorkspaceHookReview,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkspaceHookWarningCode {
    WorkspaceHooksExecuteCode,
}

impl WorkspaceHookReviewRequestPayload {
    pub fn validate(&self) -> ValidationResult {
        for value in [
            &self.review_flow_id,
            &self.interaction_id,
            &self.session_id,
            &self.task_id,
            &self.run_id,
            &self.workspace_identity,
            &self.workspace_label,
        ] {
            if !is_non_empty(value) {
                return Err("workspaceHookReview string field must be non-empty".to_string());
            }
        }
        if let Some(remote) = &self.remote_session_id {
            if !is_non_empty(remote) {
                return Err("remoteSessionId must be non-empty".to_string());
            }
        }
        if !is_sha256_hex(&self.bundle_digest) {
            return Err("bundleDigest must be sha256".to_string());
        }
        if self.generation <= 0 {
            return Err("generation must be positive".to_string());
        }
        if self.deadline_at < self.created_at {
            return Err("deadlineAt must not precede createdAt".to_string());
        }
        if self.summary.hook_count != self.items.len() as i64 {
            return Err("summary.hookCount must match items".to_string());
        }
        let event_count = self
            .items
            .iter()
            .map(|item| item.event)
            .collect::<std::collections::HashSet<_>>()
            .len() as i64;
        if self.summary.event_count != event_count {
            return Err("summary.eventCount must match items".to_string());
        }
        let pending_count = self
            .items
            .iter()
            .filter(|item| {
                matches!(
                    item.trust_state,
                    WorkspaceHookReviewTrustState::PendingTrust
                        | WorkspaceHookReviewTrustState::Revoked
                        | WorkspaceHookReviewTrustState::StaleDigest
                )
            })
            .count() as i64;
        if self.summary.pending_count != pending_count {
            return Err("summary.pendingCount must match pending items".to_string());
        }
        let mut seen = std::collections::HashSet::new();
        for item in &self.items {
            if !seen.insert(item.review_item_id.as_str()) {
                return Err("reviewItemId must be unique".to_string());
            }
            for value in [
                &item.review_item_id,
                &item.display_name,
                &item.display_command,
                &item.source_path,
            ] {
                if !is_non_empty(value) {
                    return Err("workspaceHookReview item field must be non-empty".to_string());
                }
            }
            if item.resolved_timeout_ms <= 0 || item.resolved_max_output_bytes <= 0 {
                return Err("resolved timeout/output must be positive".to_string());
            }
        }
        for file in &self.source_files {
            if !is_non_empty(&file.path) || !is_non_empty(&file.display_path) {
                return Err("sourceFiles paths must be non-empty".to_string());
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PluginInstallRequestPayload {
    pub kind: PluginInstallPayloadKind,
    pub plugin_id: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name_i18n: Option<BTreeMap<String, String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description_i18n: Option<BTreeMap<String, String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icon: Option<String>,
    pub reason: String,
    pub action: PluginInstallAction,
    pub scope: PluginInstallScope,
    pub tool_call_id: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum PluginInstallPayloadKind {
    PluginInstall,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PluginInstallAction {
    Install,
    Enable,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PluginInstallScope {
    User,
    Workspace,
}

impl PluginInstallRequestPayload {
    pub fn validate(&self) -> ValidationResult {
        if self.plugin_id.is_empty() || self.plugin_id.len() > 256 {
            return Err("pluginId must be 1..=256 chars".to_string());
        }
        if self.name.len() > 256 {
            return Err("name must be <= 256 chars".to_string());
        }
        if let Some(value) = &self.display_name {
            if value.len() > 512 {
                return Err("displayName too long".to_string());
            }
        }
        if let Some(value) = &self.description {
            if value.chars().count() > 4000 {
                return Err("description too long".to_string());
            }
        }
        if let Some(value) = &self.icon {
            if value.len() > 2048 {
                return Err("icon too long".to_string());
            }
        }
        if !is_non_empty(&self.reason) || self.reason.chars().count() > 2000 {
            return Err("reason must be 1..=2000 chars".to_string());
        }
        validate_localized(&self.display_name_i18n)?;
        validate_localized(&self.description_i18n)?;
        Ok(())
    }
}

fn validate_localized(map: &Option<BTreeMap<String, String>>) -> ValidationResult {
    let Some(map) = map else {
        return Ok(());
    };
    if map.len() > 16 {
        return Err("localized map exceeds 16 entries".to_string());
    }
    for (key, value) in map {
        if key.is_empty() || key.len() > 64 || value.chars().count() > 4000 {
            return Err("localized entry out of bounds".to_string());
        }
    }
    if crate::model::utf8_json_byte_length(map) > 24 * 1024 {
        return Err("localized map exceeds byte budget".to_string());
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq)]
pub enum InteractionPayload {
    Permission(PermissionRequestPayload),
    UserInput(UserInputRequestPayload),
    WorkspaceHookReview(WorkspaceHookReviewRequestPayload),
    PluginInstall(PluginInstallRequestPayload),
}

/// Fix wire field naming for tagged payload variants: serde does not rename variant struct
/// fields from the enum tag; we provide exact camelCase field names via manual rename below.
///
/// To guarantee exact wire compatibility we serialize interaction payloads through a helper that
/// serializes the inner struct (which already uses camelCase/newtype `kind`) and merges the tag.
mod interaction_payload_wire {
    use super::*;

    #[derive(Serialize, Deserialize)]
    #[serde(tag = "kind")]
    enum Tagged {
        #[serde(rename = "permission")]
        Permission(PermissionRequestPayload),
        #[serde(rename = "userInput")]
        UserInput(UserInputRequestPayload),
        #[serde(rename = "workspaceHookReview")]
        WorkspaceHookReview(WorkspaceHookReviewRequestPayload),
        #[serde(rename = "pluginInstall")]
        PluginInstall(PluginInstallRequestPayload),
    }

    impl From<&InteractionPayload> for Tagged {
        fn from(value: &InteractionPayload) -> Self {
            match value {
                InteractionPayload::Permission(p) => Tagged::Permission(p.clone()),
                InteractionPayload::UserInput(p) => Tagged::UserInput(p.clone()),
                InteractionPayload::WorkspaceHookReview(p) => {
                    Tagged::WorkspaceHookReview(p.clone())
                }
                InteractionPayload::PluginInstall(p) => Tagged::PluginInstall(p.clone()),
            }
        }
    }

    // The inner payload structs carry their own `kind` field; for tagged newtype variants serde
    // expects the map without the tag field. To stay simple and exact we serialize the inner
    // struct directly on the wire (it already contains `kind`).
    pub fn serialize<S: serde::Serializer>(
        value: &InteractionPayload,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        match value {
            InteractionPayload::Permission(p) => p.serialize(serializer),
            InteractionPayload::UserInput(p) => p.serialize(serializer),
            InteractionPayload::WorkspaceHookReview(p) => p.serialize(serializer),
            InteractionPayload::PluginInstall(p) => p.serialize(serializer),
        }
    }

    pub fn deserialize<'de, D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> Result<InteractionPayload, D::Error> {
        let value = Value::deserialize(deserializer)?;
        let kind = value
            .get("kind")
            .and_then(Value::as_str)
            .ok_or_else(|| serde::de::Error::custom("interaction payload requires kind"))?;
        match kind {
            "permission" => serde_json::from_value::<PermissionRequestPayload>(value)
                .map(InteractionPayload::Permission)
                .map_err(serde::de::Error::custom),
            "userInput" => serde_json::from_value::<UserInputRequestPayload>(value)
                .map(InteractionPayload::UserInput)
                .map_err(serde::de::Error::custom),
            "workspaceHookReview" => {
                serde_json::from_value::<WorkspaceHookReviewRequestPayload>(value)
                    .map(InteractionPayload::WorkspaceHookReview)
                    .map_err(serde::de::Error::custom)
            }
            "pluginInstall" => serde_json::from_value::<PluginInstallRequestPayload>(value)
                .map(InteractionPayload::PluginInstall)
                .map_err(serde::de::Error::custom),
            other => Err(serde::de::Error::custom(format!(
                "unknown interaction payload kind `{other}`"
            ))),
        }
    }

    #[allow(dead_code)]
    fn _unused(_: Tagged) {}
}

impl Serialize for InteractionPayload {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        interaction_payload_wire::serialize(self, serializer)
    }
}

impl<'de> Deserialize<'de> for InteractionPayload {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        interaction_payload_wire::deserialize(deserializer)
    }
}

impl InteractionPayload {
    pub fn kind(&self) -> InteractionKind {
        match self {
            InteractionPayload::Permission(_) => InteractionKind::Permission,
            InteractionPayload::UserInput(_) => InteractionKind::UserInput,
            InteractionPayload::WorkspaceHookReview(_) => InteractionKind::WorkspaceHookReview,
            InteractionPayload::PluginInstall(_) => InteractionKind::PluginInstall,
        }
    }

    pub fn tool_call_id(&self) -> Option<&str> {
        match self {
            InteractionPayload::Permission(p) => Some(&p.tool_call_id),
            InteractionPayload::UserInput(p) => p.tool_call_id.as_deref(),
            InteractionPayload::WorkspaceHookReview(_) => None,
            InteractionPayload::PluginInstall(p) => Some(&p.tool_call_id),
        }
    }

    pub fn validate(&self) -> ValidationResult {
        match self {
            InteractionPayload::Permission(p) => {
                if p.option_mode_validate().is_err() {
                    return Err("invalid permission options".to_string());
                }
                if let Some(full) = &p.full_access_option {
                    if full.option_id != crate::constants::PERMISSION_FULL_ACCESS_OPTION_ID {
                        return Err("fullAccessOption.optionId must be fullAccess".to_string());
                    }
                    if full.kind != PermissionOptionKind::Custom {
                        return Err("fullAccessOption.kind must be custom".to_string());
                    }
                }
                Ok(())
            }
            InteractionPayload::UserInput(_) => Ok(()),
            InteractionPayload::WorkspaceHookReview(p) => p.validate(),
            InteractionPayload::PluginInstall(p) => p.validate(),
        }
    }
}

impl PermissionRequestPayload {
    fn option_mode_validate(&self) -> ValidationResult {
        for option in &self.options {
            if let Some(response) = &option.response {
                let _ = response;
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum InteractionKind {
    Permission,
    UserInput,
    WorkspaceHookReview,
    PluginInstall,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state")]
pub enum InteractionAutoResolution {
    #[serde(rename = "hiddenGrace")]
    HiddenGrace {
        #[serde(rename = "startedAt")]
        started_at: i64,
        #[serde(rename = "visibleAt")]
        visible_at: i64,
        #[serde(rename = "deadlineAt")]
        deadline_at: i64,
    },
    #[serde(rename = "visibleCountdown")]
    VisibleCountdown {
        #[serde(rename = "startedAt")]
        started_at: i64,
        #[serde(rename = "visibleAt")]
        visible_at: i64,
        #[serde(rename = "deadlineAt")]
        deadline_at: i64,
    },
    #[serde(rename = "snoozed")]
    Snoozed {
        #[serde(rename = "startedAt")]
        started_at: i64,
        #[serde(rename = "snoozedAt")]
        snoozed_at: i64,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PendingInteraction {
    pub interaction_id: String,
    pub kind: InteractionKind,
    pub anchor_row_id: Option<i64>,
    pub created_at: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_resolution: Option<InteractionAutoResolution>,
    pub payload: InteractionPayload,
}

impl PendingInteraction {
    pub fn validate(&self) -> ValidationResult {
        if self.kind != self.payload.kind() {
            return Err("pending interaction kind must match payload kind".to_string());
        }
        if matches!(
            self.kind,
            InteractionKind::WorkspaceHookReview | InteractionKind::PluginInstall
        ) && self.auto_resolution.is_some()
        {
            return Err("workspaceHookReview cannot use auto-resolution".to_string());
        }
        if let InteractionPayload::WorkspaceHookReview(payload) = &self.payload {
            if self.interaction_id != payload.interaction_id {
                return Err(
                    "workspaceHookReview interaction id must match its immutable payload"
                        .to_string(),
                );
            }
        }
        self.payload.validate()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CommandStateSummary {
    pub command_id: String,
    pub client_id: String,
    #[serde(rename = "type")]
    pub command_type: String,
    pub state: CommandSummaryState,
    pub at: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CommandSummaryState {
    Accepted,
    Executing,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BackgroundWorkSummary {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result_summary: Option<String>,
    pub work_id: String,
    pub kind: BackgroundWorkKind,
    pub title: String,
    pub status: BackgroundWorkStatus,
    pub started_at: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended_at: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cancellable: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blocked: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parked: Option<bool>,
    pub anchor_row_id: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub child_session_id: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum BackgroundWorkKind {
    Bash,
    Subagent,
    Workflow,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum BackgroundWorkStatus {
    Running,
    ResultPending,
    Failed,
    Cancelled,
}

impl BackgroundWorkSummary {
    pub fn validate(&self) -> ValidationResult {
        if let Some(summary) = &self.result_summary {
            if summary.chars().count() > 4096 {
                return Err("resultSummary must be <= 4096 chars".to_string());
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SubagentStopControl {
    pub task_id: String,
    pub execution_id: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RunningSubagentStatus {
    Running,
    Waiting,
    Blocked,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RunningSubagentSummary {
    pub child_session_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
    pub subagent_type: String,
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    pub status: RunningSubagentStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parked: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop_control: Option<SubagentStopControl>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_at: Option<i64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum EndedSubagentStatus {
    Success,
    Failed,
    Cancelled,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EndedSubagentSummary {
    pub child_session_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
    pub subagent_type: String,
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    pub status: EndedSubagentStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_at: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended_at: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SubagentProjectionState {
    pub revision: i64,
    pub child_session_ids: Vec<String>,
    pub running: Vec<RunningSubagentSummary>,
    pub ended_total: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended: Option<Vec<EndedSubagentSummary>>,
}

impl SubagentProjectionState {
    pub fn empty() -> Self {
        Self {
            revision: 0,
            child_session_ids: Vec::new(),
            running: Vec::new(),
            ended_total: 0,
            ended: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ActivitySummaryDismissed {
    pub at: i64,
    pub work_ids: Vec<String>,
    pub subagent_ids: Vec<String>,
    pub workflow_run_ids: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PlanItem {
    pub id: String,
    pub content: String,
    pub status: PlanItemStatus,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum PlanItemStatus {
    Pending,
    InProgress,
    Completed,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GoalIterationState {
    pub iteration: i64,
    pub items: Vec<PlanItem>,
    pub updated_at: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum GoalStatus {
    Active,
    Paused,
    Verifying,
    Verified,
    NotSatisfied,
    Failed,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GoalVerification {
    pub iteration: f64,
    pub outcome: GoalVerifyResult,
    pub at: i64,
    pub anchor_row_id: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_action: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum GoalVerifyResult {
    Pass,
    NotSatisfied,
    Failed,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GoalState {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary_hidden: Option<bool>,
    #[serde(default)]
    pub target_id: String,
    pub objective: String,
    #[serde(default)]
    pub summary_title: Option<String>,
    #[serde(default)]
    pub time_used_seconds: i64,
    #[serde(default)]
    pub active_run_started_at_ms: Option<i64>,
    pub status: GoalStatus,
    pub iteration: f64,
    pub verifications: Vec<GoalVerification>,
    #[serde(default)]
    pub iterations: Vec<GoalIterationState>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PlanState {
    pub items: Vec<PlanItem>,
    pub updated_at: i64,
}

// ── workflowRuns ──

pub mod workflow_runs {
    use super::*;

    pub const MAX_RUNS: usize = 8;
    pub const MAX_ACTORS: usize = 1024;
    pub const MAX_NODES: usize = 1024;
    pub const MAX_TOTAL_ENTRIES: usize = 6144;
    pub const MAX_REPORTS: usize = 64;
    pub const MAX_PENDING_QUESTIONS: usize = 32;
    pub const MAX_ARTIFACTS: usize = 32;
    pub const MAX_PHASES: usize = 32;
    pub const MAX_HOLES: usize = 32;
    pub const MAX_SUBAGENT_MODEL_LENGTH: usize = 256;

    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    #[serde(rename_all = "camelCase")]
    pub struct WorkflowRunUsage {
        pub spent_tokens: i64,
        pub nodes_used: i64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub nodes_unlisted: Option<i64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub nodes_unlisted_settled: Option<i64>,
    }

    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    #[serde(rename_all = "camelCase")]
    pub struct WorkflowRunPhase {
        pub name: String,
        pub rounds: i64,
    }

    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    #[serde(rename_all = "camelCase")]
    pub struct WorkflowRunUnlistedPhase {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub phase_name: Option<String>,
        pub actors: i64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub actors_settled: Option<i64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub actors_failed: Option<i64>,
        pub settled: i64,
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
    #[serde(rename_all = "lowercase")]
    pub enum WorkflowRunStatus {
        Pending,
        Running,
        Completed,
        Errored,
        Stopped,
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
    #[serde(rename_all = "lowercase")]
    pub enum WorkflowRunStopReason {
        User,
        Model,
        Provider,
        Interrupted,
        Superseded,
    }

    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    #[serde(rename_all = "camelCase")]
    pub struct WorkflowRunActor {
        pub site_id: String,
        pub ordinal: i64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub name: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub session_id: Option<String>,
        pub status: WorkflowRunActorStatus,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub phase_name: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub model: Option<String>,
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
    #[serde(rename_all = "lowercase")]
    pub enum WorkflowRunActorStatus {
        Waiting,
        Running,
        Completed,
    }

    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    #[serde(rename_all = "camelCase")]
    pub struct WorkflowRunNodeLastTool {
        pub name: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub target: Option<String>,
    }

    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    #[serde(rename_all = "camelCase")]
    pub struct WorkflowRunNode {
        pub site_id: String,
        pub ordinal: i64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub kind: Option<WorkflowRunNodeKind>,
        pub phase: WorkflowRunNodePhase,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub outcome: Option<WorkflowRunNodeOutcome>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub cached: Option<bool>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub actor_site_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub actor_ordinal: Option<i64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub phase_name: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub instructions_head: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub turn: Option<i64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub tool_calls: Option<i64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub last_tool: Option<WorkflowRunNodeLastTool>,
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
    #[serde(rename_all = "lowercase")]
    pub enum WorkflowRunNodeKind {
        Ask,
        #[serde(rename = "world-read")]
        WorldRead,
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
    #[serde(rename_all = "lowercase")]
    pub enum WorkflowRunNodePhase {
        Queued,
        Dispatched,
        Executing,
        Waiting,
        Repairing,
        Nudged,
        Settled,
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
    #[serde(rename_all = "lowercase")]
    pub enum WorkflowRunNodeOutcome {
        Ok,
        Failed,
        Cancelled,
    }

    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    #[serde(rename_all = "camelCase")]
    pub struct WorkflowRunConcurrency {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub key: Option<String>,
        pub cap: i64,
        pub ceiling: i64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub limit: Option<i64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub cooldown_ms: Option<i64>,
    }

    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    #[serde(rename_all = "camelCase")]
    pub struct WorkflowRunReport {
        pub site_id: String,
        pub ordinal: i64,
        pub preview: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub artifact_id: Option<String>,
    }

    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    #[serde(rename_all = "camelCase")]
    pub struct WorkflowRunPendingQuestion {
        pub qid: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub actor_site_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub actor_ordinal: Option<i64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub actor_name: Option<String>,
        pub question: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub context: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub asked_at: Option<i64>,
    }

    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    #[serde(rename_all = "camelCase")]
    pub struct WorkflowRunHole {
        pub site_id: String,
        pub ordinal: i64,
        pub name: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[serde(rename = "type")]
        pub hole_type: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub prompt: Option<String>,
        pub state: WorkflowRunHoleState,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub since: Option<i64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub filled_at: Option<i64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub filled_by: Option<String>,
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
    #[serde(rename_all = "lowercase")]
    pub enum WorkflowRunHoleState {
        Waiting,
        Filled,
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
    #[serde(rename_all = "lowercase")]
    pub enum WorkflowRunArtifactKind {
        File,
        Markdown,
        Chart,
        Table,
        Metrics,
        Board,
    }

    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    #[serde(rename_all = "camelCase")]
    pub struct WorkflowRunArtifactSummary {
        pub id: String,
        pub kind: WorkflowRunArtifactKind,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub title: Option<String>,
        pub version: i64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub content_type: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub bytes: Option<i64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub item_count: Option<i64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub primary: Option<bool>,
    }

    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    #[serde(rename_all = "camelCase")]
    pub struct WorkflowRunState {
        pub run_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub tool_call_id: Option<String>,
        pub status: WorkflowRunStatus,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub stop_reason: Option<WorkflowRunStopReason>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub resumed_from: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub superseded_by: Option<String>,
        pub usage: WorkflowRunUsage,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub error: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub resumable: Option<bool>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub result_preview: Option<String>,
        pub actors: Vec<WorkflowRunActor>,
        pub nodes: Vec<WorkflowRunNode>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub reports: Option<Vec<WorkflowRunReport>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub pending_questions: Option<Vec<WorkflowRunPendingQuestion>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub concurrency: Option<WorkflowRunConcurrency>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub concurrency_ceiling: Option<i64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub subagent_model: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub artifacts: Option<Vec<WorkflowRunArtifactSummary>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub phases: Option<Vec<WorkflowRunPhase>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub current_phase: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub phase_names: Option<Vec<String>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub phase_alongside: Option<Vec<Vec<i64>>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub phase_holes: Option<Vec<i64>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub holes: Option<Vec<WorkflowRunHole>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub unlisted_by_phase: Option<Vec<WorkflowRunUnlistedPhase>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub truncated: Option<bool>,
        pub last_event_sequence: i64,
    }

    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    #[serde(rename_all = "camelCase")]
    pub struct WorkflowRunsState {
        pub revision: i64,
        pub runs: Vec<WorkflowRunState>,
    }

    impl WorkflowRunsState {
        pub fn empty() -> Self {
            Self {
                revision: 0,
                runs: Vec::new(),
            }
        }
    }
}

use workflow_runs::WorkflowRunsState;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceHookAdmissionState {
    pub pending_count: i64,
    pub bundle_digest: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_identity: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceMcpAdmissionState {
    pub pending_count: i64,
    pub bundle_digest: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_identity: Option<String>,
}

impl WorkspaceMcpAdmissionState {
    pub fn validate(&self) -> ValidationResult {
        if !is_sha256_hex(&self.bundle_digest) {
            return Err("workspaceMcpAdmission.bundleDigest must be sha256".to_string());
        }
        if let Some(identity) = &self.workspace_identity {
            if identity.is_empty() {
                return Err("workspaceMcpAdmission.workspaceIdentity must be non-empty".to_string());
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RuntimeInitialization {
    Initializing {
        attempt_id: String,
    },
    Ready {
        attempt_id: String,
    },
    Failed {
        attempt_id: String,
        reason_code: String,
        message: String,
    },
}

// Fix camelCase field names for internally tagged enum variants.
impl RuntimeInitialization {
    pub fn attempt_id(&self) -> &str {
        match self {
            RuntimeInitialization::Initializing { attempt_id } => attempt_id,
            RuntimeInitialization::Ready { attempt_id } => attempt_id,
            RuntimeInitialization::Failed { attempt_id, .. } => attempt_id,
        }
    }
}

// Manual serde representation ensures exact `attemptId` / `reasonCode` wire names.
mod runtime_init_wire {
    use super::*;

    #[derive(Serialize, Deserialize)]
    #[serde(tag = "status")]
    enum Wire {
        #[serde(rename = "initializing")]
        Initializing {
            #[serde(rename = "attemptId")]
            attempt_id: String,
        },
        #[serde(rename = "ready")]
        Ready {
            #[serde(rename = "attemptId")]
            attempt_id: String,
        },
        #[serde(rename = "failed")]
        Failed {
            #[serde(rename = "attemptId")]
            attempt_id: String,
            #[serde(rename = "reasonCode")]
            reason_code: String,
            message: String,
        },
    }

    impl From<&RuntimeInitialization> for Wire {
        fn from(value: &RuntimeInitialization) -> Self {
            match value {
                RuntimeInitialization::Initializing { attempt_id } => Wire::Initializing {
                    attempt_id: attempt_id.clone(),
                },
                RuntimeInitialization::Ready { attempt_id } => Wire::Ready {
                    attempt_id: attempt_id.clone(),
                },
                RuntimeInitialization::Failed {
                    attempt_id,
                    reason_code,
                    message,
                } => Wire::Failed {
                    attempt_id: attempt_id.clone(),
                    reason_code: reason_code.clone(),
                    message: message.clone(),
                },
            }
        }
    }

    pub fn serialize<S: serde::Serializer>(
        value: &RuntimeInitialization,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        Wire::from(value).serialize(serializer)
    }

    pub fn deserialize<'de, D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> Result<RuntimeInitialization, D::Error> {
        match Wire::deserialize(deserializer)? {
            Wire::Initializing { attempt_id } => {
                Ok(RuntimeInitialization::Initializing { attempt_id })
            }
            Wire::Ready { attempt_id } => Ok(RuntimeInitialization::Ready { attempt_id }),
            Wire::Failed {
                attempt_id,
                reason_code,
                message,
            } => Ok(RuntimeInitialization::Failed {
                attempt_id,
                reason_code,
                message,
            }),
        }
    }
}

impl Serialize for RuntimeInitialization {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        runtime_init_wire::serialize(self, serializer)
    }
}

impl<'de> Deserialize<'de> for RuntimeInitialization {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        runtime_init_wire::deserialize(deserializer)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RowsWindow {
    pub window: Vec<crate::rows::ConversationRow>,
    pub total_count: f64,
    pub first_row_id: Option<f64>,
}

impl Default for RowsWindow {
    fn default() -> Self {
        Self {
            window: Vec::new(),
            total_count: 0.0,
            first_row_id: None,
        }
    }
}

/// `conversationSnapshotSchema`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConversationSnapshot {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runtime_initialization: Option<RuntimeInitialization>,
    pub protocol_version: u8,
    pub session_id: String,
    pub log_epoch: String,
    pub seq: i64,
    pub revision: i64,
    pub control: SessionControl,
    pub availability: SessionActionAvailability,
    pub input_routing: InputRouting,
    #[serde(default)]
    pub meta: SessionMetaState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shared_context_import: Option<SharedContextImportState>,
    pub config: SessionConfigState,
    #[serde(default)]
    pub model_transition: Option<SessionModelTransition>,
    pub usage: SessionUsageState,
    pub queue: QueueState,
    pub pending_interactions: Vec<PendingInteraction>,
    pub pending_commands: Vec<CommandStateSummary>,
    pub background_works: Vec<BackgroundWorkSummary>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub activity_summary_dismissed: Option<ActivitySummaryDismissed>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub activity_avatar_dismissed: Option<ActivitySummaryDismissed>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub completed_activity_count: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subagents: Option<SubagentProjectionState>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workflow_runs: Option<WorkflowRunsState>,
    pub goal: Option<GoalState>,
    pub plan: Option<PlanState>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latest_file_changes: Option<TurnHeaderRow>,
    #[serde(default)]
    pub workspace_hook_admission: Option<WorkspaceHookAdmissionState>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_mcp_admission: Option<WorkspaceMcpAdmissionState>,
    pub rows: RowsWindow,
}

impl ConversationSnapshot {
    pub fn validate(&self) -> ValidationResult {
        if self.protocol_version != 1 {
            return Err("snapshot.protocolVersion must be 1".to_string());
        }
        self.availability.validate()?;
        self.input_routing.validate()?;
        if let Some(init) = &self.runtime_initialization {
            if init.attempt_id().is_empty() {
                return Err("runtimeInitialization.attemptId must be non-empty".to_string());
            }
        }
        if let Some(shared) = &self.shared_context_import {
            shared.validate()?;
        }
        for interaction in &self.pending_interactions {
            interaction.validate()?;
        }
        for work in &self.background_works {
            work.validate()?;
        }
        for row in &self.rows.window {
            row.validate()?;
        }
        if let Some(admission) = &self.workspace_mcp_admission {
            admission.validate()?;
        }
        if let Some(goal) = &self.goal {
            if goal
                .active_run_started_at_ms
                .map(|v| v < 0)
                .unwrap_or(false)
                || goal.time_used_seconds < 0
            {
                return Err("goal timestamps must be non-negative".to_string());
            }
        }
        Ok(())
    }
}

fn double_option<'de, T, D>(deserializer: D) -> Result<Option<Option<T>>, D::Error>
where
    T: Deserialize<'de>,
    D: Deserializer<'de>,
{
    Option::<T>::deserialize(deserializer).map(Some)
}

/// `statePatchSchema`: key-level wholesale replacement. Nullable keys use `Option<Option<T>>`
/// to distinguish "absent" from explicit `null`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StatePatch {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runtime_initialization: Option<RuntimeInitialization>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub control: Option<SessionControl>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shared_context_import: Option<SharedContextImportState>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub availability: Option<SessionActionAvailability>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_routing: Option<InputRouting>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub meta: Option<SessionMetaState>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub config: Option<SessionConfigState>,
    #[serde(
        default,
        deserialize_with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub model_transition: Option<Option<SessionModelTransition>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<SessionUsageState>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub queue: Option<QueueState>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_interactions: Option<Vec<PendingInteraction>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_commands: Option<Vec<CommandStateSummary>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub background_works: Option<Vec<BackgroundWorkSummary>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub activity_summary_dismissed: Option<ActivitySummaryDismissed>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub activity_avatar_dismissed: Option<ActivitySummaryDismissed>,
    #[serde(
        default,
        deserialize_with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub completed_activity_count: Option<Option<u64>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subagents: Option<SubagentProjectionState>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workflow_runs: Option<WorkflowRunsState>,
    #[serde(
        default,
        deserialize_with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub goal: Option<Option<GoalState>>,
    #[serde(
        default,
        deserialize_with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub plan: Option<Option<PlanState>>,
    #[serde(
        default,
        deserialize_with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub latest_file_changes: Option<Option<TurnHeaderRow>>,
    #[serde(
        default,
        deserialize_with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub workspace_hook_admission: Option<Option<WorkspaceHookAdmissionState>>,
    #[serde(
        default,
        deserialize_with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub workspace_mcp_admission: Option<Option<WorkspaceMcpAdmissionState>>,
}

impl StatePatch {
    /// Key-level replacement (`Object.assign` semantics).
    pub fn apply_to(&self, snapshot: &mut ConversationSnapshot) {
        if let Some(value) = &self.runtime_initialization {
            snapshot.runtime_initialization = Some(value.clone());
        }
        if let Some(value) = &self.revision {
            snapshot.revision = *value as i64;
        }
        if let Some(value) = &self.control {
            snapshot.control = value.clone();
        }
        if let Some(value) = &self.shared_context_import {
            snapshot.shared_context_import = Some(value.clone());
        }
        if let Some(value) = &self.availability {
            snapshot.availability = value.clone();
        }
        if let Some(value) = &self.input_routing {
            snapshot.input_routing = value.clone();
        }
        if let Some(value) = &self.meta {
            snapshot.meta = value.clone();
        }
        if let Some(value) = &self.config {
            snapshot.config = value.clone();
        }
        if let Some(value) = &self.model_transition {
            snapshot.model_transition = value.clone();
        }
        if let Some(value) = &self.usage {
            snapshot.usage = value.clone();
        }
        if let Some(value) = &self.queue {
            snapshot.queue = value.clone();
        }
        if let Some(value) = &self.pending_interactions {
            snapshot.pending_interactions = value.clone();
        }
        if let Some(value) = &self.pending_commands {
            snapshot.pending_commands = value.clone();
        }
        if let Some(value) = &self.background_works {
            snapshot.background_works = value.clone();
        }
        if let Some(value) = &self.activity_summary_dismissed {
            snapshot.activity_summary_dismissed = Some(value.clone());
        }
        if let Some(value) = &self.activity_avatar_dismissed {
            snapshot.activity_avatar_dismissed = Some(value.clone());
        }
        if let Some(value) = &self.completed_activity_count {
            snapshot.completed_activity_count = *value;
        }
        if let Some(value) = &self.subagents {
            snapshot.subagents = Some(value.clone());
        }
        if let Some(value) = &self.workflow_runs {
            snapshot.workflow_runs = Some(value.clone());
        }
        if let Some(value) = &self.goal {
            snapshot.goal = value.clone();
        }
        if let Some(value) = &self.plan {
            snapshot.plan = value.clone();
        }
        if let Some(value) = &self.latest_file_changes {
            snapshot.latest_file_changes = value.clone();
        }
        if let Some(value) = &self.workspace_hook_admission {
            snapshot.workspace_hook_admission = value.clone();
        }
        if let Some(value) = &self.workspace_mcp_admission {
            snapshot.workspace_mcp_admission = value.clone();
        }
    }

    /// `deltaBumpsRevision`: structural rows and A-zone fields except usage/pendingCommands.
    pub fn bumps_revision(&self) -> bool {
        self.control.is_some()
            || self.availability.is_some()
            || self.input_routing.is_some()
            || self.meta.is_some()
            || self.config.is_some()
            || self.queue.is_some()
            || self.pending_interactions.is_some()
            || self.background_works.is_some()
            || self.activity_summary_dismissed.is_some()
            || self.subagents.is_some()
            || self.goal.is_some()
            || self.plan.is_some()
    }
}

/// Initial projection snapshot (`createInitialConversationSnapshot`).
pub fn create_initial_conversation_snapshot(
    session_id: &str,
    log_epoch: &str,
) -> ConversationSnapshot {
    use crate::model::SessionConfigState;
    let mut config = SessionConfigState {
        model_selection: None,
        provider: String::new(),
        model: String::new(),
        thought: String::new(),
        thought_levels: Vec::new(),
        followup_mode: crate::model::FollowupMode::Queue,
        mode: "build".to_string(),
        plan_enabled: None,
        permission_grant: None,
        plan_transition: None,
    };
    // silence unused mutable warning if modified later
    let _ = &mut config;
    let mut snapshot = ConversationSnapshot {
        runtime_initialization: None,
        protocol_version: 1,
        session_id: session_id.to_string(),
        log_epoch: log_epoch.to_string(),
        seq: 0,
        revision: 0,
        control: SessionControl {
            phase: SessionPhase::Draft,
            session_ended: false,
            can_stop: false,
            stop_state: StopState::Idle,
            stop_target_kind: StopTargetKind::Unknown,
            active_works: Vec::new(),
            last_error: None,
            api_retry: None,
        },
        availability: SessionActionAvailability {
            fork: ActionAvailability::denied("forkTargetNotStable"),
            compact: ActionAvailability::denied("idleCannotCompact"),
            switch_model_config: ActionAvailability::allowed(),
            set_followup_mode: ActionAvailability::allowed(),
            queue_edit: ActionAvailability::allowed(),
            send_queued_now: ActionAvailability::denied("sendQueuedNowRequiresRunning"),
            pause_goal: ActionAvailability::denied("noGoalToPause"),
            resume_goal: ActionAvailability::denied("noGoalToResume"),
            rewind_files: Some(ActionAvailability::allowed()),
        },
        input_routing: InputRouting {
            mode: InputRoutingMode::StartNow,
            reason_code: None,
        },
        meta: SessionMetaState::default(),
        shared_context_import: None,
        config,
        model_transition: None,
        usage: SessionUsageState::default(),
        queue: QueueState::default(),
        pending_interactions: Vec::new(),
        pending_commands: Vec::new(),
        background_works: Vec::new(),
        activity_summary_dismissed: None,
        activity_avatar_dismissed: None,
        completed_activity_count: None,
        subagents: Some(SubagentProjectionState::empty()),
        workflow_runs: None,
        goal: None,
        plan: None,
        latest_file_changes: None,
        workspace_hook_admission: None,
        workspace_mcp_admission: None,
        rows: RowsWindow::default(),
    };
    recompute_derived(&mut snapshot);
    snapshot
}

/// Recomputes availability and inputRouting from a snapshot (mirrors projection-state.ts).
pub fn recompute_derived(snapshot: &mut ConversationSnapshot) {
    let control = &snapshot.control;
    let phase = control.phase;
    let running = matches!(phase, SessionPhase::Running | SessionPhase::Prewarming);
    let compacting = control
        .active_works
        .iter()
        .any(|work| work.kind == ActiveWorkKind::Compact);
    let goal_verifying = control
        .active_works
        .iter()
        .any(|work| work.kind == ActiveWorkKind::GoalVerifier);
    let goal_status = snapshot.goal.as_ref().map(|goal| goal.status);
    let queue_len = snapshot.queue.items.len();
    let auto_drain = snapshot.queue.auto_drain;
    let queue_head_locked = snapshot
        .queue
        .items
        .first()
        .map(|item| item.edit_lock.is_some())
        .unwrap_or(false);
    let all_allowed = ActionAvailability::allowed();

    let compact = if compacting {
        ActionAvailability::denied("compactOperationLock")
    } else if phase == SessionPhase::Draft {
        ActionAvailability::denied("idleCannotCompact")
    } else {
        all_allowed.clone()
    };
    let fork = if compacting {
        ActionAvailability::denied("compactOperationLock")
    } else if phase == SessionPhase::Draft {
        ActionAvailability::denied("forkTargetNotStable")
    } else {
        all_allowed.clone()
    };
    let send_queued_now = if compacting {
        ActionAvailability::denied("compactOperationLock")
    } else if running {
        all_allowed.clone()
    } else {
        ActionAvailability::denied("sendQueuedNowRequiresRunning")
    };
    let pause_goal = match goal_status {
        Some(GoalStatus::Active) | Some(GoalStatus::Verifying) | Some(GoalStatus::NotSatisfied) => {
            all_allowed.clone()
        }
        Some(_) => ActionAvailability::denied("goalNotActive"),
        None => ActionAvailability::denied("noGoalToPause"),
    };
    let resume_goal = match goal_status {
        Some(GoalStatus::Paused) => all_allowed.clone(),
        Some(_) => ActionAvailability::denied("goalNotPaused"),
        None => ActionAvailability::denied("noGoalToResume"),
    };
    let rewind_files = if compacting {
        ActionAvailability::denied("compactOperationLock")
    } else if !control.active_works.is_empty() || !snapshot.pending_interactions.is_empty() {
        ActionAvailability::denied("fileRewindUnavailable")
    } else {
        ActionAvailability::allowed()
    };
    snapshot.availability = SessionActionAvailability {
        fork,
        compact,
        switch_model_config: all_allowed.clone(),
        set_followup_mode: all_allowed.clone(),
        queue_edit: all_allowed.clone(),
        send_queued_now,
        pause_goal,
        resume_goal,
        rewind_files: Some(rewind_files),
    };

    let followup = snapshot.config.followup_mode;
    let routing = if compacting {
        InputRouting {
            mode: InputRoutingMode::Enqueue,
            reason_code: Some("compactingAcceptsFutureInput".to_string()),
        }
    } else if goal_verifying {
        InputRouting {
            mode: InputRoutingMode::Enqueue,
            reason_code: Some("goalVerifierAcceptsFutureInput".to_string()),
        }
    } else if running {
        InputRouting {
            mode: if followup == crate::model::FollowupMode::Guide {
                InputRoutingMode::Guide
            } else {
                InputRoutingMode::Enqueue
            },
            reason_code: None,
        }
    } else if queue_head_locked && queue_len > 0 && auto_drain {
        InputRouting {
            mode: InputRoutingMode::Enqueue,
            reason_code: Some("queueHeadEditLocked".to_string()),
        }
    } else {
        let completed = matches!(
            phase,
            SessionPhase::CompletedSuccess | SessionPhase::CompletedInterrupted
        );
        if completed && queue_len > 0 && !auto_drain {
            InputRouting {
                mode: InputRoutingMode::Choice,
                reason_code: Some("heldQueueInputRequiresChoice".to_string()),
            }
        } else {
            InputRouting {
                mode: InputRoutingMode::StartNow,
                reason_code: None,
            }
        }
    };
    snapshot.input_routing = routing;
}

// Keep unused imports referenced without affecting wire shape.
#[allow(dead_code)]
fn _type_anchors(_: Option<(&SessionConfigState, &SharedContextRef, &InputOrigin)>) {
    let _ = MAX_PERMISSION_FEEDBACK_CHARS;
}
