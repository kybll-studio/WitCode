//! Session event → ConversationDelta projection (`product-projection.ts` core reducers).
//!
//! This is a real reducer over typed session events: streaming text/reasoning/tool input,
//! tool lifecycle, permission interactions, queue/followup/mode state, subagents, compact
//! markers and turn lifecycle, plus revision attachment and derived availability/routing.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::constants::{limits, StreamablePath};
use crate::delta::{apply_conversation_deltas, ConversationDelta, PluginUiResourceSubscriber};
use crate::model::{
    validate_conversation_quotes, AttachmentRef, AttachmentSourceKind, BotGroupInputSource,
    ConversationInputSource, ConversationQuote, ConversationRowTarget, HighspeedMessageMeta,
    InputOrigin, InteractionOriginKind, ModelRef, ModelSelection, RegistryFallbackOrigin,
    SelectionFallbackReason, SessionModelTransition, SubmissionMode,
};
use crate::rows::{
    AssistantTextRow, AssistantTextState, CompactMarkerStatus, CompactOrigin, ConversationRow,
    ExecutionKind, ExecutionOutputPreview, Feedback, FileChangesState, FileChangesSummary,
    GoalVerifyOutcome, HookEventName, HookExecutionProjection, HookInvocationLane,
    HookInvocationRow, HookOutcome, HookRunState, HookSourceKind, ReasoningRow, ReasoningState,
    RowBase, SubagentRow, SubagentStatus, TimelineMarkerLane, TimelineMarkerPayload,
    TimelineMarkerRow, ToolCallError, ToolCallRow, ToolCallStatus, ToolOutput, ToolOutputTruncated,
    ToolProgress, TurnHeaderOrigin, TurnHeaderRow, TurnHeaderState, UserInputKind, UserInputOrigin,
    UserInputRow,
};
use crate::snapshot::workflow_runs::{
    WorkflowRunActor, WorkflowRunActorStatus, WorkflowRunArtifactKind, WorkflowRunArtifactSummary,
    WorkflowRunConcurrency, WorkflowRunHole, WorkflowRunHoleState, WorkflowRunNode,
    WorkflowRunNodeKind, WorkflowRunNodeOutcome, WorkflowRunNodePhase, WorkflowRunPendingQuestion,
    WorkflowRunPhase, WorkflowRunReport, WorkflowRunState, WorkflowRunStatus,
    WorkflowRunStopReason, WorkflowRunUnlistedPhase, WorkflowRunUsage, WorkflowRunsState,
};
use crate::snapshot::GoalVerifyResult;
use crate::snapshot::{
    recompute_derived, ActionAvailability, ActiveWorkKind, ActiveWorkSummary, ApiRetryState,
    BackgroundWorkKind, BackgroundWorkStatus, BackgroundWorkSummary, CommandStateSummary,
    ContextWindowState, ConversationInputDelivery, ConversationInputOrder, ConversationInputSteer,
    ConversationSnapshot, CumulativeUsage, EndedSubagentStatus, EndedSubagentSummary,
    ErrorAttribution, ErrorSource, GoalState, GoalStatus, InputAdmittedDelivery, InputIntentKind,
    InputRequestedDelivery, InputRouting, InteractionAutoResolution, InteractionKind,
    InteractionPayload, PendingInteraction, PermissionOption, PermissionOptionKind,
    PermissionPayloadKind, PermissionRequestPayload, PluginInstallPayloadKind,
    PluginInstallRequestPayload, QueueDispatchState, QueueItem, QueueItemDispatch,
    QueuePauseReason, QueueState, RunningSubagentStatus, RunningSubagentSummary, SessionControl,
    SessionErrorInfo, SessionPhase, SessionUsageState, StatePatch, SteerState, StopState,
    StopTargetKind, SubagentProjectionState, UserInputPayloadKind, UserInputRequestPayload,
    WorkspaceHookAdmissionState, WorkspaceHookReviewRequestPayload, WorkspaceMcpAdmissionState,
};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionEvent {
    pub id: String,
    pub session_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_id: Option<String>,
    #[serde(rename = "type")]
    pub event_type: String,
    pub timestamp: i64,
    #[serde(default)]
    pub trace_id: String,
    pub sequence_number: i64,
    pub payload: Value,
}

impl SessionEvent {
    pub fn new(
        id: impl Into<String>,
        session_id: impl Into<String>,
        turn_id: Option<String>,
        event_type: impl Into<String>,
        timestamp: i64,
        sequence_number: i64,
        payload: Value,
    ) -> Self {
        Self {
            id: id.into(),
            session_id: session_id.into(),
            turn_id,
            event_type: event_type.into(),
            timestamp,
            trace_id: String::new(),
            sequence_number,
            payload,
        }
    }
}

fn field<'a>(payload: &'a Value, key: &str) -> Option<&'a Value> {
    payload.get(key).filter(|value| !value.is_null())
}

fn string_field(payload: &Value, key: &str) -> Option<String> {
    field(payload, key)
        .and_then(Value::as_str)
        .map(str::to_string)
}

fn bool_field(payload: &Value, key: &str) -> Option<bool> {
    field(payload, key).and_then(Value::as_bool)
}

fn number_field(payload: &Value, key: &str) -> Option<f64> {
    field(payload, key).and_then(Value::as_f64)
}

fn positive_integer(value: Option<f64>) -> Option<f64> {
    value.filter(|value| value.is_finite() && *value > 0.0 && value.fract() == 0.0)
}

fn non_negative_integer(value: Option<f64>) -> Option<f64> {
    value.filter(|value| value.is_finite() && *value >= 0.0 && value.fract() == 0.0)
}

fn model_usage_input_window_tokens(usage: &Value) -> Option<f64> {
    if let Some(input_tokens) = positive_integer(number_field(usage, "inputTokens")) {
        return Some(input_tokens);
    }
    if let Some(total_tokens) = positive_integer(number_field(usage, "totalTokens")) {
        let output_tokens =
            non_negative_integer(number_field(usage, "outputTokens")).unwrap_or(0.0);
        return Some((total_tokens - output_tokens).max(0.0));
    }
    let cache_tokens = non_negative_integer(number_field(usage, "cacheReadTokens")).unwrap_or(0.0)
        + non_negative_integer(number_field(usage, "cacheWriteTokens")).unwrap_or(0.0);
    if cache_tokens > 0.0 {
        Some(cache_tokens)
    } else {
        None
    }
}

/// Mirrors upstream `getModelUsageContextTokens`: input window tokens plus
/// this response's output tokens, falling back to total tokens.
fn model_usage_context_tokens(usage: &Value) -> Option<f64> {
    if usage.is_null() {
        return None;
    }
    let input_tokens = model_usage_input_window_tokens(usage);
    let output_tokens = non_negative_integer(number_field(usage, "outputTokens")).unwrap_or(0.0);
    let context_tokens = input_tokens.unwrap_or(0.0) + output_tokens;
    if context_tokens > 0.0 {
        return Some(context_tokens);
    }
    positive_integer(number_field(usage, "totalTokens"))
}

fn str_at(value: &Value, key: &str) -> Option<String> {
    value.get(key).and_then(Value::as_str).map(str::to_string)
}

pub fn stringify_tool_input(input: &Value) -> String {
    serde_json::to_string(input).unwrap_or_else(|_| "null".to_string())
}

/// `buildToolOutput` (head/tail 32KiB truncation with `tool-output/<toolCallId>` ref).
pub fn build_tool_output(content: &str, display: Option<Value>, tool_call_id: &str) -> ToolOutput {
    let head_bytes = limits::TOOL_OUTPUT_FINAL_HEAD_BYTES;
    let tail_bytes = limits::TOOL_OUTPUT_FINAL_TAIL_BYTES;
    let bytes = content.as_bytes();
    let total_bytes = bytes.len();
    if total_bytes <= head_bytes + tail_bytes {
        return ToolOutput {
            text: content.to_string(),
            display,
            truncated: None,
        };
    }
    let head = String::from_utf8_lossy(&bytes[..head_bytes]);
    let tail = String::from_utf8_lossy(&bytes[total_bytes - tail_bytes..]);
    ToolOutput {
        text: format!("{head}\n…\n{tail}"),
        display,
        truncated: Some(ToolOutputTruncated {
            total_bytes: total_bytes as f64,
            reference: format!("tool-output/{tool_call_id}"),
        }),
    }
}

fn attach_revision(snapshot: &ConversationSnapshot, deltas: &mut Vec<ConversationDelta>) {
    if !deltas.iter().any(ConversationDelta::bumps_revision) {
        return;
    }
    let revision = (snapshot.revision + 1) as f64;
    if let Some(ConversationDelta::StateUpdated { patch }) = deltas.last_mut() {
        let mut merged = patch.clone();
        merged.revision = Some(revision);
        *patch = merged;
        return;
    }
    deltas.push(ConversationDelta::StateUpdated {
        patch: StatePatch {
            revision: Some(revision),
            ..StatePatch::default()
        },
    });
}

fn state_patch(patch: StatePatch) -> ConversationDelta {
    ConversationDelta::StateUpdated { patch }
}

fn non_empty_str(value: Option<&Value>) -> Option<String> {
    value
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
}

/// `userInputOrigin` from `event-normalizer.ts`.
fn user_input_origin_from_source(source: Option<&str>) -> UserInputOrigin {
    match source {
        Some("background_task") | Some("backgroundResult") | Some("background_result") => {
            UserInputOrigin::BackgroundResult
        }
        Some("goal-continuation") | Some("goal_continuation") | Some("goalContinuation") => {
            UserInputOrigin::GoalContinuation
        }
        Some("subagent") | Some("subagent_message") | Some("mailbox") => UserInputOrigin::Mailbox,
        Some("fork")
        | Some("plugin_reference")
        | Some("rewind")
        | Some("todo_reminder")
        | Some("synthetic") => UserInputOrigin::Synthetic,
        Some("workflow_launch") | Some("workflowLaunch") => UserInputOrigin::WorkflowLaunch,
        _ => UserInputOrigin::RealUser,
    }
}

/// `turnHeaderOrigin` from `event-normalizer.ts`.
fn turn_header_origin_from_source(source: Option<&str>) -> TurnHeaderOrigin {
    match source {
        Some("background_task") | Some("backgroundResult") | Some("background_result") => {
            TurnHeaderOrigin::BackgroundResult
        }
        Some("goal-continuation") | Some("goal_continuation") | Some("goalContinuation") => {
            TurnHeaderOrigin::GoalContinuation
        }
        Some("rewind") => TurnHeaderOrigin::EditRerun,
        Some("workflow_launch") | Some("workflowLaunch") => TurnHeaderOrigin::WorkflowLaunch,
        _ => TurnHeaderOrigin::UserInput,
    }
}

fn parse_attachment_ref(value: &Value, row_id: i64, index: usize) -> Option<AttachmentRef> {
    let object = value.as_object()?;
    let get_string = |keys: &[&str]| -> Option<String> {
        for key in keys {
            if let Some(text) = object.get(*key).and_then(Value::as_str) {
                if !text.is_empty() {
                    return Some(text.to_string());
                }
            }
        }
        None
    };
    let explicit_name = get_string(&["fileName", "filename"]);
    let explicit_ref = get_string(&["ref", "path"]);
    let explicit_type = get_string(&["type"]);
    // Upstream TurnAttachmentMeta carries `fileName`; agent TurnAttachment carries
    // `filename`/`path`/`type`/`content`. Reject unrelated JSON values instead of
    // fabricating rows.
    if explicit_name.is_none()
        && explicit_ref.is_none()
        && explicit_type.is_none()
        && !object.contains_key("content")
    {
        return None;
    }
    let reference = explicit_ref
        .clone()
        .unwrap_or_else(|| format!("turn-attachment/{row_id}/{index}"));
    let file_name = explicit_name.unwrap_or_else(|| {
        explicit_ref
            .as_ref()
            .and_then(|reference| reference.rsplit(['/', '\\']).next())
            .filter(|name| !name.is_empty())
            .map(str::to_string)
            .or_else(|| {
                explicit_type
                    .as_ref()
                    .map(|kind| format!("attachment-{kind}"))
            })
            .unwrap_or_else(|| "attachment".to_string())
    });
    let mime = get_string(&["mime", "mimeType"]).unwrap_or_else(|| {
        match object.get("type").and_then(Value::as_str) {
            Some("image") => "image/*",
            Some("video") => "video/*",
            Some("pdf") => "application/pdf",
            Some("url") => "text/uri-list",
            _ => "application/octet-stream",
        }
        .to_string()
    });
    let raw_bytes = object
        .get("bytes")
        .and_then(Value::as_f64)
        .or_else(|| object.get("sizeBytes").and_then(Value::as_f64))
        .or_else(|| {
            object
                .get("content")
                .and_then(Value::as_str)
                .map(|content| content.len() as f64)
        })
        .unwrap_or(0.0);
    let bytes = if raw_bytes.is_finite() && raw_bytes >= 0.0 {
        raw_bytes
    } else {
        0.0
    };
    let source_kind = match object.get("sourceKind").and_then(Value::as_str) {
        Some("clipboard-text") => Some(AttachmentSourceKind::ClipboardText),
        Some("topic-history") => Some(AttachmentSourceKind::TopicHistory),
        _ => None,
    };
    let message_count = object
        .get("messageCount")
        .and_then(Value::as_i64)
        .filter(|count| *count >= 0);
    let preview_ref = get_string(&["previewRef"]);
    let attachment = AttachmentRef {
        reference,
        file_name,
        mime,
        bytes,
        source_kind,
        message_count,
        preview_ref,
    };
    if attachment.validate().is_err() {
        return None;
    }
    Some(attachment)
}

/// `intent.attachmentRefs ?? payload.attachments.map(normalizeAttachment)` with a
/// `turn-attachment/<rowId>/<index>` fallback ref for entries without a stable ref.
fn parse_turn_attachments(
    payload: &Value,
    intent: Option<&Value>,
    row_id: i64,
) -> Option<Vec<AttachmentRef>> {
    if let Some(items) = intent
        .and_then(|intent| intent.get("attachmentRefs"))
        .and_then(Value::as_array)
    {
        if !items.is_empty() {
            let parsed: Vec<AttachmentRef> = items
                .iter()
                .enumerate()
                .filter_map(|(index, item)| parse_attachment_ref(item, row_id, index))
                .collect();
            if !parsed.is_empty() {
                return Some(parsed);
            }
        }
    }
    let items = payload.get("attachments").and_then(Value::as_array)?;
    let parsed: Vec<AttachmentRef> = items
        .iter()
        .enumerate()
        .filter_map(|(index, item)| parse_attachment_ref(item, row_id, index))
        .collect();
    if parsed.is_empty() {
        None
    } else {
        Some(parsed)
    }
}

/// Incremental merge used by `highspeed_metrics_updated`: existing metadata fields are
/// preserved and the payload overlay is applied field-by-field (spec §5 additive merge).
fn merge_highspeed_meta(
    existing: &HighspeedMessageMeta,
    patch: &Value,
) -> Option<HighspeedMessageMeta> {
    let patch_object = patch.as_object()?;
    let mut merged = serde_json::to_value(existing).ok()?.as_object()?.clone();
    for (key, value) in patch_object {
        if !value.is_null() {
            merged.insert(key.clone(), value.clone());
        }
    }
    let next: HighspeedMessageMeta = serde_json::from_value(Value::Object(merged)).ok()?;
    if next.validate().is_err() {
        return None;
    }
    Some(next)
}

fn positive_integer_f64(value: Option<f64>, fallback: f64) -> f64 {
    value
        .filter(|value| value.is_finite() && *value > 0.0)
        .map(|value| value.floor())
        .unwrap_or(fallback)
}

fn non_negative_integer_f64(value: Option<f64>, fallback: f64) -> f64 {
    value
        .filter(|value| value.is_finite() && *value >= 0.0)
        .map(|value| value.floor())
        .unwrap_or(fallback)
}

/// `modelRetryReasonCode` from `product-projection.ts`.
fn model_retry_reason_code(reason: Option<&str>, error_code: Option<&str>) -> String {
    if error_code == Some("request_verification_config_network") {
        return "request_verification_config_network".to_string();
    }
    match reason {
        Some("rate_limited") | Some("offpeak_queued") => "fault.provider.rateLimited".to_string(),
        Some("provider_overloaded") | Some("server_error") => {
            "fault.provider.serverError".to_string()
        }
        Some("timeout") => "fault.network.timeout".to_string(),
        Some("stream_idle_timeout") => "fault.network.sseStalled".to_string(),
        Some("stale_connection") => "fault.network.sseDisconnected".to_string(),
        Some("network_error") => "fault.network.unreachable".to_string(),
        Some("auth_refresh") | Some("reasoning_signature_repair") => {
            "fault.provider.requestFailed".to_string()
        }
        _ => "fault.provider.requestFailed".to_string(),
    }
}

/// `streamRecoveryReasonCode` from `product-projection.ts`.
fn stream_recovery_reason_code(failure_kind: Option<&str>) -> String {
    match failure_kind {
        Some("provider_timeout") => "fault.network.timeout".to_string(),
        Some("provider_network_error") => "fault.network.unreachable".to_string(),
        Some("provider_stream_error") => "fault.network.sseDisconnected".to_string(),
        Some("provider_turn_failed") | Some("unknown") => {
            "fault.provider.requestFailed".to_string()
        }
        _ => "fault.provider.requestFailed".to_string(),
    }
}

/// `isWitCodeModelRetryRecoveryProgressPayload` from `@witcode/shared`.
fn model_retry_recovery_progress(kind: &str, delta: &str, tool_call_id: Option<&str>) -> bool {
    if kind == "text_delta" || kind == "reasoning_delta" {
        return !delta.is_empty();
    }
    let Some(_) = tool_call_id else {
        return false;
    };
    match kind {
        "tool_input_start" | "tool_input_end" | "tool_call" => true,
        "tool_input_delta" => !delta.is_empty(),
        _ => false,
    }
}

fn parse_requested_delivery(value: &str) -> Option<InputRequestedDelivery> {
    match value {
        "auto" => Some(InputRequestedDelivery::Auto),
        "startNow" => Some(InputRequestedDelivery::StartNow),
        "queue" => Some(InputRequestedDelivery::Queue),
        "guide" => Some(InputRequestedDelivery::Guide),
        _ => None,
    }
}

fn parse_admitted_delivery(value: &str) -> Option<InputAdmittedDelivery> {
    match value {
        "startNow" => Some(InputAdmittedDelivery::StartNow),
        "queue" => Some(InputAdmittedDelivery::Queue),
        "guide" => Some(InputAdmittedDelivery::Guide),
        _ => None,
    }
}

fn interaction_tool_call_id(interaction: &PendingInteraction) -> Option<&str> {
    match &interaction.payload {
        InteractionPayload::Permission(payload) => Some(payload.tool_call_id.as_str()),
        InteractionPayload::UserInput(payload) => payload.tool_call_id.as_deref(),
        InteractionPayload::PluginInstall(payload) => Some(payload.tool_call_id.as_str()),
        InteractionPayload::WorkspaceHookReview(_) => None,
    }
}

fn interaction_is_tool_scoped(interaction: &PendingInteraction) -> bool {
    matches!(
        interaction.payload,
        InteractionPayload::Permission(_)
            | InteractionPayload::UserInput(_)
            | InteractionPayload::PluginInstall(_)
    )
}

/// `isMirroredSubagentToolEvent`: child tool lifecycle mirrored to the parent runtime is not a
/// parent-session tool fact, so it must not materialize a `ToolCallRow` on the parent timeline.
fn is_mirrored_subagent_tool_event(event: &SessionEvent) -> bool {
    string_field(&event.payload, "source").as_deref() == Some("subagent")
}

/// Subagent child session id carried by a mirrored interaction origin
/// (`product-projection.ts` `waitingSubagentChildIds`). Only `Permission` / `UserInput`
/// payloads carry an `origin`; hook review and plugin install are never child waits.
fn interaction_subagent_child_id(interaction: &PendingInteraction) -> Option<&str> {
    let origin = match &interaction.payload {
        InteractionPayload::Permission(payload) => payload.origin.as_ref(),
        InteractionPayload::UserInput(payload) => payload.origin.as_ref(),
        InteractionPayload::WorkspaceHookReview(_) | InteractionPayload::PluginInstall(_) => None,
    }?;
    if origin.kind != InteractionOriginKind::Subagent {
        return None;
    }
    let child_session_id = origin.child_session_id.as_str();
    (!child_session_id.is_empty()).then_some(child_session_id)
}

/// `waitingSubagentChildIds`: child session ids with a pending interaction mirrored from
/// the child (`origin.kind === "subagent"`).
fn waiting_subagent_child_ids(interactions: &[PendingInteraction]) -> BTreeSet<String> {
    interactions
        .iter()
        .filter_map(interaction_subagent_child_id)
        .map(str::to_string)
        .collect()
}

/// `blockedSubagentChildIds` / `parkedSubagentChildIds`: running background subagent works
/// whose child session id carries the requested flag.
fn flagged_subagent_child_ids(
    works: &[BackgroundWorkSummary],
    flag: fn(&BackgroundWorkSummary) -> Option<bool>,
) -> BTreeSet<String> {
    works
        .iter()
        .filter(|work| {
            work.kind == BackgroundWorkKind::Subagent
                && work.status == BackgroundWorkStatus::Running
                && flag(work) == Some(true)
        })
        .filter_map(|work| work.child_session_id.as_deref())
        .filter(|child_session_id| !child_session_id.is_empty())
        .map(str::to_string)
        .collect()
}

fn blocked_subagent_child_ids(works: &[BackgroundWorkSummary]) -> BTreeSet<String> {
    flagged_subagent_child_ids(works, |work| work.blocked)
}

fn parked_subagent_child_ids(works: &[BackgroundWorkSummary]) -> BTreeSet<String> {
    flagged_subagent_child_ids(works, |work| work.parked)
}

/// Recomputes `subagents.running[].status` and `parked` from the transaction's pending
/// interactions and background works (`product-projection.ts` `materializeSubagentProjection`):
/// waiting > blocked > running, and `parked` is only set on running entries. Returns a patch
/// only when a running entry actually changes so no-op transactions stay delta-free.
fn reconcile_running_subagent_statuses(
    snapshot: &mut ConversationSnapshot,
) -> Option<ConversationDelta> {
    if snapshot
        .subagents
        .as_ref()
        .is_none_or(|subagents| subagents.running.is_empty())
    {
        return None;
    }
    let waiting = waiting_subagent_child_ids(&snapshot.pending_interactions);
    let blocked = blocked_subagent_child_ids(&snapshot.background_works);
    let parked = parked_subagent_child_ids(&snapshot.background_works);
    let subagents = snapshot.subagents.as_mut()?;
    let mut changed = false;
    for entry in &mut subagents.running {
        let status = if waiting.contains(&entry.child_session_id) {
            RunningSubagentStatus::Waiting
        } else if blocked.contains(&entry.child_session_id) {
            RunningSubagentStatus::Blocked
        } else {
            RunningSubagentStatus::Running
        };
        let parked_value = if status == RunningSubagentStatus::Running
            && parked.contains(&entry.child_session_id)
        {
            Some(true)
        } else {
            None
        };
        if entry.status != status || entry.parked != parked_value {
            entry.status = status;
            entry.parked = parked_value;
            changed = true;
        }
    }
    if !changed {
        return None;
    }
    subagents.revision += 1;
    Some(state_patch(StatePatch {
        subagents: Some(subagents.clone()),
        ..StatePatch::default()
    }))
}

#[derive(Debug, Clone)]
enum LastTurnModel {
    SilentInitial,
    SourceLess,
    Known { provider: String, model: String },
}

#[derive(Debug, Clone)]
pub struct ConversationProjection {
    pub snapshot: ConversationSnapshot,
    pub current_turn_id: Option<String>,
    pub context_window: Option<f64>,
    pub dropped_content_stream_event_count: u64,
    pub unhandled_event_types: BTreeSet<String>,
    next_row_id: i64,
    next_admission_seq: i64,
    current_text_row_id: Option<i64>,
    current_reasoning_row_id: Option<i64>,
    streaming_tool_inputs: HashMap<String, (i64, String)>,
    tool_row_by_call_id: HashMap<String, i64>,
    subagent_row_by_agent_id: HashMap<String, i64>,
    compact_row_by_operation_id: HashMap<String, i64>,
    turn_header_row_id_by_turn_id: HashMap<String, i64>,
    message_id_by_row_id: BTreeMap<i64, String>,
    pending_worktree_created: Option<PendingWorktreeCreated>,
    current_turn_started_model_only: bool,
    hook_row_id_by_invocation_id: HashMap<String, i64>,
    pending_session_hook_invocations: HashMap<String, PendingSessionHookInvocation>,
    rewound_hook_invocation_ids: BTreeSet<String>,
    workflow_outcome_by_run_id: HashMap<String, WorkflowOutcome>,
    workflow_child_session_ids: BTreeSet<String>,
    last_turn_outcome: Option<crate::sessions_index::SessionLastOutcome>,
    last_turn_model: LastTurnModel,
}

#[derive(Debug, Clone)]
struct PendingWorktreeCreated {
    event: SessionEvent,
    payload: WorktreeCreatedPayload,
}

#[derive(Debug, Clone)]
struct WorktreeCreatedPayload {
    path: String,
    sha: String,
    reference: Option<String>,
    output: String,
}

#[derive(Debug, Clone)]
struct PendingSessionHookInvocation {
    first_event: SessionEvent,
    content: HookInvocationContent,
}

#[derive(Debug, Clone)]
struct HookInvocationContent {
    hook_event_name: HookEventName,
    hook_count: i64,
    state: HookRunState,
    started_at: i64,
    ended_at: Option<i64>,
    duration_ms: Option<f64>,
    lane: HookInvocationLane,
    anchor_tool_call_id: Option<String>,
    executions: Vec<HookExecutionProjection>,
}

#[derive(Debug, Clone)]
struct WorkflowOutcome {
    status: WorkflowRunStatus,
    sequence: i64,
    replayed_sequence: Option<i64>,
}

// Upstream `DEFERRED_TOOL_CALL_NAME` (`@witcode/tools` workflow_actor): a wrapper tool row is
// materialized before the wiring settles, then completed by the streaming ledger identity.
const DEFERRED_TOOL_CALL_NAME: &str = "DeferredToolCall";
const USER_PROMPT_HOOK_BLOCK_ERROR_TYPE: &str = "hooks_prompt_block";
const HOOK_SCRIPT_RUNNERS: &[&str] = &[
    "bash",
    "bun",
    "deno",
    "node",
    "node.exe",
    "powershell",
    "pwsh",
    "python",
    "python3",
    "ruby",
    "sh",
    "zsh",
];

#[derive(Debug, Clone)]
struct HookDescriptor {
    client_visible: bool,
    source_kind: Option<HookSourceKind>,
    plugin_name: Option<String>,
    status_message: Option<String>,
    command_display: String,
}

#[derive(Debug, Clone)]
struct HookRunLifecyclePayload {
    hook_invocation_id: String,
    hook_run_id: String,
    hook_count: i64,
    hook_index: i64,
    hook_event_name: HookEventName,
    descriptor: Option<HookDescriptor>,
    started_at: Option<f64>,
    duration_ms: Option<f64>,
    outcome: Option<HookOutcome>,
    block_reason: Option<String>,
    tool_name: Option<String>,
    tool_call_id: Option<String>,
    stderr_preview: Option<String>,
    error_message: Option<String>,
    stdout_preview: Option<String>,
}

fn integer_field(payload: &Value, key: &str) -> Option<i64> {
    number_field(payload, key)
        .filter(|value| value.is_finite() && value.fract() == 0.0)
        .map(|value| value as i64)
}

fn finite_number_field(payload: &Value, key: &str) -> Option<f64> {
    number_field(payload, key).filter(|value| value.is_finite())
}

fn parse_worktree_created_payload(payload: &Value) -> Option<WorktreeCreatedPayload> {
    let path = non_empty_str(payload.get("path"))?;
    let sha = payload.get("sha").and_then(Value::as_str)?.to_string();
    let reference = match payload.get("ref") {
        None | Some(Value::Null) => None,
        Some(Value::String(value)) => Some(value.clone()),
        Some(_) => return None,
    };
    let output = payload.get("output").and_then(Value::as_str)?.to_string();
    Some(WorktreeCreatedPayload {
        path,
        sha,
        reference,
        output,
    })
}

fn parse_hook_event_name(value: &str) -> Option<HookEventName> {
    match value {
        "SessionStart" => Some(HookEventName::SessionStart),
        "UserPromptSubmit" => Some(HookEventName::UserPromptSubmit),
        "PreToolUse" => Some(HookEventName::PreToolUse),
        "PermissionRequest" => Some(HookEventName::PermissionRequest),
        "PostToolUse" => Some(HookEventName::PostToolUse),
        "PostToolUseFailure" => Some(HookEventName::PostToolUseFailure),
        "Stop" => Some(HookEventName::Stop),
        _ => None,
    }
}

fn parse_hook_source_kind(value: &str) -> Option<HookSourceKind> {
    match value {
        "user" => Some(HookSourceKind::User),
        "plugin" => Some(HookSourceKind::Plugin),
        "project" => Some(HookSourceKind::Project),
        _ => None,
    }
}

fn parse_hook_outcome(value: &str) -> Option<HookOutcome> {
    match value {
        "success" => Some(HookOutcome::Success),
        "blocked" => Some(HookOutcome::Blocked),
        "failed" => Some(HookOutcome::Failed),
        "cancelled" => Some(HookOutcome::Cancelled),
        "timed_out" => Some(HookOutcome::TimedOut),
        _ => None,
    }
}

fn parse_hook_run_lifecycle_payload(payload: &Value) -> Option<HookRunLifecyclePayload> {
    let hook_invocation_id = non_empty_str(payload.get("hookInvocationId"))?;
    let hook_run_id = non_empty_str(payload.get("hookRunId"))?;
    let hook_count = integer_field(payload, "hookCount").filter(|value| *value > 0)?;
    let hook_index = integer_field(payload, "hookIndex").filter(|value| *value >= 0)?;
    let hook_event_name = payload
        .get("hookEventName")
        .and_then(Value::as_str)
        .and_then(parse_hook_event_name)?;
    let descriptor = payload
        .get("descriptor")
        .filter(|value| value.is_object())
        .map(|value| HookDescriptor {
            client_visible: value.get("clientVisible").and_then(Value::as_bool) == Some(true),
            source_kind: value
                .get("sourceKind")
                .and_then(Value::as_str)
                .and_then(parse_hook_source_kind),
            plugin_name: non_empty_str(value.get("pluginName")),
            status_message: string_field(value, "statusMessage"),
            command_display: value
                .get("commandDisplay")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
        });
    Some(HookRunLifecyclePayload {
        hook_invocation_id,
        hook_run_id,
        hook_count,
        hook_index,
        hook_event_name,
        descriptor,
        started_at: finite_number_field(payload, "startedAt"),
        duration_ms: finite_number_field(payload, "durationMs"),
        outcome: payload
            .get("outcome")
            .and_then(Value::as_str)
            .and_then(parse_hook_outcome),
        block_reason: non_empty_str(payload.get("blockReason")),
        tool_name: non_empty_str(payload.get("toolName")),
        tool_call_id: non_empty_str(payload.get("toolCallId")),
        stderr_preview: string_field(payload, "stderrPreview"),
        error_message: string_field(payload, "errorMessage"),
        stdout_preview: string_field(payload, "stdoutPreview"),
    })
}

fn hook_execution_state(event_type: &str) -> HookRunState {
    match event_type {
        "hook_run_failed" => HookRunState::Failed,
        "hook_run_completed" | "hook_run_blocked" => HookRunState::Completed,
        _ => HookRunState::Running,
    }
}

fn hook_invocation_lane(event_name: HookEventName) -> HookInvocationLane {
    match event_name {
        HookEventName::PreToolUse | HookEventName::PermissionRequest => {
            HookInvocationLane::ToolBefore
        }
        HookEventName::PostToolUse | HookEventName::PostToolUseFailure => {
            HookInvocationLane::ToolAfter
        }
        _ => HookInvocationLane::AssistantWork,
    }
}

/// `unquoteHookDisplayToken` from product-projection.ts:214.
fn unquote_hook_display_token(token: &str) -> String {
    if token.starts_with('"') && token.ends_with('"') && token.len() >= 2 {
        if let Ok(value) = serde_json::from_str::<String>(token) {
            return value;
        }
        return token[1..token.len() - 1].to_string();
    }
    if token.starts_with('\'') && token.ends_with('\'') && token.len() >= 2 {
        return token[1..token.len() - 1].to_string();
    }
    token.to_string()
}

/// Tokenizes a hook command line the same way as `/"(?:\\.|[^"])*"|'[^']*'|\S+/gu`.
fn hook_command_tokens(command: &str) -> Vec<String> {
    let chars: Vec<char> = command.chars().collect();
    let mut tokens = Vec::new();
    let mut index = 0usize;
    while index < chars.len() {
        if chars[index].is_whitespace() {
            index += 1;
            continue;
        }
        if chars[index] == '"' {
            let start = index;
            let mut cursor = index + 1;
            let mut closed = false;
            while cursor < chars.len() {
                match chars[cursor] {
                    '\\' => cursor += 2,
                    '"' => {
                        cursor += 1;
                        closed = true;
                        break;
                    }
                    _ => cursor += 1,
                }
            }
            if closed {
                tokens.push(chars[start..cursor].iter().collect());
                index = cursor;
                continue;
            }
            // Unterminated quote: fall through to the non-whitespace alternative.
        } else if chars[index] == '\'' {
            let start = index;
            let mut cursor = index + 1;
            while cursor < chars.len() && chars[cursor] != '\'' {
                cursor += 1;
            }
            if cursor < chars.len() {
                cursor += 1;
                tokens.push(chars[start..cursor].iter().collect());
                index = cursor;
                continue;
            }
        }
        let start = index;
        while index < chars.len() && !chars[index].is_whitespace() {
            index += 1;
        }
        tokens.push(chars[start..index].iter().collect());
    }
    tokens
}

fn hook_basename(token: &str) -> Option<String> {
    let name = token.rsplit(['\\', '/']).next().unwrap_or_default();
    if name.is_empty() {
        None
    } else {
        Some(name.to_string())
    }
}

/// product-projection.ts:226 `hookCommandLabel`.
fn hook_command_label(command_display: &str) -> Option<String> {
    let tokens = hook_command_tokens(command_display);
    let executable_token = tokens.first()?;
    let executable = hook_basename(&unquote_hook_display_token(executable_token))?;
    let script_token = tokens.get(1);
    let executable_lower = executable.to_lowercase();
    if !HOOK_SCRIPT_RUNNERS.contains(&executable_lower.as_str()) || script_token.is_none() {
        return Some(executable);
    }
    let script = unquote_hook_display_token(script_token?);
    if script.is_empty() || script.starts_with('-') {
        return Some(executable);
    }
    match hook_basename(&script) {
        Some(script_name) => Some(format!("{executable} · {script_name}")),
        None => Some(executable),
    }
}

/// product-projection.ts:240 `hookExecutionDisplayName`.
fn hook_execution_display_name(descriptor: &HookDescriptor, hook_index: i64) -> String {
    let executable = hook_command_label(&descriptor.command_display);
    let status_message = descriptor
        .status_message
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty());
    if let Some(status_message) = status_message {
        return status_message.to_string();
    }
    let plugin_name = descriptor
        .plugin_name
        .as_deref()
        .filter(|value| !value.is_empty());
    let label = match (plugin_name, executable) {
        (Some(plugin), Some(executable)) => Some(format!("{plugin} · {executable}")),
        (None, executable) => executable.or_else(|| plugin_name.map(str::to_string)),
        (Some(plugin), None) => Some(plugin.to_string()),
    };
    label.unwrap_or_else(|| format!("Hook #{}", hook_index + 1))
}

fn hook_invocation_row(
    hook_invocation_id: String,
    base: RowBase,
    content: &HookInvocationContent,
) -> HookInvocationRow {
    HookInvocationRow {
        base,
        hook_invocation_id,
        hook_event_name: content.hook_event_name,
        hook_count: content.hook_count,
        state: content.state,
        started_at: content.started_at,
        ended_at: content.ended_at,
        duration_ms: content.duration_ms,
        lane: content.lane,
        anchor_tool_call_id: content.anchor_tool_call_id.clone(),
        executions: content.executions.clone(),
    }
}

impl ConversationProjection {
    pub fn new(snapshot: ConversationSnapshot) -> Self {
        let initial_context_window = snapshot.usage.context_window.clone();
        Self {
            snapshot,
            current_turn_id: None,
            context_window: initial_context_window
                .as_ref()
                .map(|window| window.max_tokens),
            dropped_content_stream_event_count: 0,
            unhandled_event_types: BTreeSet::new(),
            next_row_id: 1,
            next_admission_seq: 1,
            current_text_row_id: None,
            current_reasoning_row_id: None,
            streaming_tool_inputs: HashMap::new(),
            tool_row_by_call_id: HashMap::new(),
            subagent_row_by_agent_id: HashMap::new(),
            compact_row_by_operation_id: HashMap::new(),
            turn_header_row_id_by_turn_id: HashMap::new(),
            message_id_by_row_id: BTreeMap::new(),
            pending_worktree_created: None,
            current_turn_started_model_only: false,
            hook_row_id_by_invocation_id: HashMap::new(),
            pending_session_hook_invocations: HashMap::new(),
            rewound_hook_invocation_ids: BTreeSet::new(),
            workflow_outcome_by_run_id: HashMap::new(),
            workflow_child_session_ids: BTreeSet::new(),
            last_turn_outcome: None,
            last_turn_model: LastTurnModel::SilentInitial,
        }
    }

    pub fn for_session(session_id: &str, log_epoch: &str) -> Self {
        Self::new(crate::snapshot::create_initial_conversation_snapshot(
            session_id, log_epoch,
        ))
    }

    /// Rebuild indexes from a hydrated snapshot.
    pub fn reindex(&mut self) {
        self.next_row_id = 1;
        self.tool_row_by_call_id.clear();
        self.subagent_row_by_agent_id.clear();
        self.turn_header_row_id_by_turn_id.clear();
        self.message_id_by_row_id.clear();
        self.hook_row_id_by_invocation_id.clear();
        for row in &self.snapshot.rows.window {
            self.next_row_id = self.next_row_id.max(row.row_id() + 1);
            match row {
                ConversationRow::ToolCall(tool) => {
                    self.tool_row_by_call_id
                        .insert(tool.tool_call_id.clone(), tool.base.row_id);
                }
                ConversationRow::Subagent(subagent) => {
                    if let Some(entity_id) = &subagent.base.entity_id {
                        self.subagent_row_by_agent_id
                            .insert(entity_id.clone(), subagent.base.row_id);
                    }
                }
                ConversationRow::TurnHeader(header) => {
                    self.turn_header_row_id_by_turn_id
                        .insert(header.base.turn_id.clone(), header.base.row_id);
                }
                ConversationRow::UserInput(user) => {
                    if let Some(entity_id) = &user.base.entity_id {
                        if !entity_id.starts_with("legacy:") {
                            self.message_id_by_row_id
                                .insert(user.base.row_id, entity_id.clone());
                        }
                    }
                }
                ConversationRow::AssistantText(text) => {
                    if let Some(message_id) = &text.assistant_response_id {
                        self.message_id_by_row_id
                            .insert(text.base.row_id, message_id.clone());
                    }
                }
                ConversationRow::HookInvocation(hook) => {
                    self.hook_row_id_by_invocation_id
                        .insert(hook.hook_invocation_id.clone(), hook.base.row_id);
                }
                _ => {}
            }
        }
        self.next_admission_seq = self
            .snapshot
            .queue
            .items
            .iter()
            .map(|item| item.order.admission_seq)
            .max()
            .unwrap_or(0)
            + 1;
        if let Some(window) = &self.snapshot.usage.context_window {
            if self.context_window.is_none() {
                self.context_window = Some(window.max_tokens);
            }
        }
    }

    fn alloc_row_id(&mut self) -> i64 {
        let row_id = self.next_row_id;
        self.next_row_id += 1;
        row_id
    }

    fn alloc_admission_seq(&mut self) -> i64 {
        let seq = self.next_admission_seq;
        self.next_admission_seq += 1;
        seq
    }

    fn row_base(
        &mut self,
        event: &SessionEvent,
        turn_id: &str,
        entity_id: Option<&str>,
    ) -> RowBase {
        RowBase {
            row_id: self.alloc_row_id(),
            turn_id: turn_id.to_string(),
            entity_id: entity_id.map(str::to_string),
            product_turn_id: None,
            visibility: None,
            created_at: event.timestamp,
            created_at_seq: event.sequence_number,
            actions: None,
        }
    }

    fn turn_id_of(&self, event: &SessionEvent) -> String {
        event
            .turn_id
            .clone()
            .or_else(|| self.current_turn_id.clone())
            .unwrap_or_else(|| format!("turn-{}", event.sequence_number))
    }

    fn is_running(&self) -> bool {
        matches!(
            self.snapshot.control.phase,
            SessionPhase::Running | SessionPhase::Prewarming
        )
    }

    /// `acceptsActiveModelEvent` from `product-projection.ts`: late model progress from an
    /// old turn must not overwrite the current input bar.
    fn accepts_active_model_event(&self, event: &SessionEvent) -> bool {
        if !self.is_running() {
            return false;
        }
        match (&self.current_turn_id, &event.turn_id) {
            (Some(current), Some(event_turn)) => current == event_turn,
            _ => true,
        }
    }

    fn set_api_retry(&self, api_retry: Option<ApiRetryState>) -> Vec<ConversationDelta> {
        if self.snapshot.control.api_retry == api_retry {
            return Vec::new();
        }
        let mut control = self.snapshot.control.clone();
        control.api_retry = api_retry;
        vec![state_patch(StatePatch {
            control: Some(control),
            ..StatePatch::default()
        })]
    }

    fn find_row(&self, row_id: i64) -> Option<&ConversationRow> {
        self.snapshot
            .rows
            .window
            .iter()
            .find(|row| row.row_id() == row_id)
    }

    fn find_tool_row(&self, tool_call_id: &str) -> Option<&ToolCallRow> {
        let row_id = *self.tool_row_by_call_id.get(tool_call_id)?;
        match self.find_row(row_id) {
            Some(ConversationRow::ToolCall(row)) => Some(row),
            _ => None,
        }
    }

    fn find_turn_header(&self, turn_id: &str) -> Option<&TurnHeaderRow> {
        self.snapshot
            .rows
            .window
            .iter()
            .rev()
            .find_map(|row| match row {
                ConversationRow::TurnHeader(header) if header.base.turn_id == turn_id => {
                    Some(header)
                }
                _ => None,
            })
    }

    fn close_text_stream(&mut self, state: AssistantTextState) -> Vec<ConversationDelta> {
        let Some(row_id) = self.current_text_row_id.take() else {
            return Vec::new();
        };
        let Some(ConversationRow::AssistantText(mut row)) = self.find_row(row_id).cloned() else {
            return Vec::new();
        };
        row.state = state;
        vec![ConversationDelta::RowUpserted {
            row: ConversationRow::AssistantText(row),
        }]
    }

    fn close_reasoning_stream(&mut self, state: ReasoningState) -> Vec<ConversationDelta> {
        let Some(row_id) = self.current_reasoning_row_id.take() else {
            return Vec::new();
        };
        let Some(ConversationRow::Reasoning(mut row)) = self.find_row(row_id).cloned() else {
            return Vec::new();
        };
        row.state = state;
        vec![ConversationDelta::RowUpserted {
            row: ConversationRow::Reasoning(row),
        }]
    }

    fn close_open_tool_rows(
        &self,
        event: &SessionEvent,
        status: ToolCallStatus,
        only_input_streaming: bool,
    ) -> Vec<ConversationDelta> {
        let mut deltas = Vec::new();
        let mut closed_tool_call_ids: Vec<String> = Vec::new();
        for row in &self.snapshot.rows.window {
            if let ConversationRow::ToolCall(tool) = row {
                if tool.backgrounded == Some(true) {
                    continue;
                }
                if matches!(
                    tool.status,
                    ToolCallStatus::InputStreaming
                        | ToolCallStatus::PendingApproval
                        | ToolCallStatus::Running
                ) {
                    if only_input_streaming && tool.status != ToolCallStatus::InputStreaming {
                        continue;
                    }
                    // Only close rows of the current turn when turn id is known.
                    if event.turn_id.is_none()
                        || Some(tool.base.turn_id.as_str()) == event.turn_id.as_deref()
                    {
                        let mut next = tool.clone();
                        next.status = status;
                        next.ended_at = Some(event.timestamp);
                        next.approval_interaction_id = None;
                        next.output_preview = None;
                        if status == ToolCallStatus::Error {
                            next.error = Some(ToolCallError {
                                code: "fault.runtime.toolLifecycleIncomplete".to_string(),
                                message: "Tool call ended without a terminal event.".to_string(),
                            });
                        } else {
                            next.error = None;
                        }
                        closed_tool_call_ids.push(next.tool_call_id.clone());
                        deltas.push(ConversationDelta::RowUpserted {
                            row: ConversationRow::ToolCall(next),
                        });
                    }
                }
            }
        }
        if !closed_tool_call_ids.is_empty() {
            let pending: Vec<PendingInteraction> = self
                .snapshot
                .pending_interactions
                .iter()
                .filter(|interaction| {
                    let matches_closed = interaction_is_tool_scoped(interaction)
                        && interaction_tool_call_id(interaction)
                            .map(|id| closed_tool_call_ids.iter().any(|closed| closed == id))
                            .unwrap_or(false);
                    !matches_closed
                })
                .cloned()
                .collect();
            if pending.len() != self.snapshot.pending_interactions.len() {
                deltas.push(state_patch(StatePatch {
                    pending_interactions: Some(pending),
                    ..StatePatch::default()
                }));
            }
        }
        deltas
    }

    /// Reduce one session event into deltas, apply them to `self.snapshot`, and bump revision.
    pub fn project_event(&mut self, event: &SessionEvent) -> Vec<ConversationDelta> {
        let mut deltas = self.reduce(event);
        let mut snapshot = self.snapshot.clone();
        if !deltas.is_empty() {
            snapshot = apply_conversation_deltas(snapshot, &deltas);
        }
        snapshot.seq = event.sequence_number;
        let before_availability = snapshot.availability.clone();
        let before_routing = snapshot.input_routing.clone();
        recompute_derived(&mut snapshot);
        if snapshot.availability != before_availability || snapshot.input_routing != before_routing
        {
            let patch = StatePatch {
                availability: if snapshot.availability != before_availability {
                    Some(snapshot.availability.clone())
                } else {
                    None
                },
                input_routing: if snapshot.input_routing != before_routing {
                    Some(snapshot.input_routing.clone())
                } else {
                    None
                },
                ..StatePatch::default()
            };
            deltas.push(state_patch(patch));
        }
        // product-projection.ts:1660 `applyEventInternal` — `latestFileChanges` belongs to
        // the complete projection, not the client-side tail window.
        let latest_before = self.snapshot.latest_file_changes.clone();
        let mut latest = latest_before.clone();
        if deltas
            .iter()
            .any(|delta| matches!(delta, ConversationDelta::RowRemoved { .. }))
        {
            latest = snapshot.rows.window.iter().rev().find_map(|row| match row {
                ConversationRow::TurnHeader(header)
                    if header
                        .file_changes
                        .as_ref()
                        .is_some_and(|changes| changes.files > 0.0) =>
                {
                    Some(header.clone())
                }
                _ => None,
            });
        } else {
            for delta in &deltas {
                let row = match delta {
                    ConversationDelta::RowAppended { row }
                    | ConversationDelta::RowUpserted { row } => row,
                    _ => continue,
                };
                if let ConversationRow::TurnHeader(header) = row {
                    if header
                        .file_changes
                        .as_ref()
                        .is_some_and(|changes| changes.files > 0.0)
                        && latest
                            .as_ref()
                            .is_none_or(|current| header.base.row_id >= current.base.row_id)
                    {
                        latest = Some(header.clone());
                    }
                }
            }
        }
        if latest != latest_before {
            // Keep the authoritative snapshot in sync with the patch appended below;
            // `snapshot` was applied before this derived patch existed.
            snapshot.latest_file_changes = latest.clone();
            deltas.push(state_patch(StatePatch {
                latest_file_changes: Some(latest),
                ..StatePatch::default()
            }));
        }
        if let Some(patch) = reconcile_running_subagent_statuses(&mut snapshot) {
            deltas.push(patch);
        }
        attach_revision(&snapshot, &mut deltas);
        if snapshot.revision == self.snapshot.revision
            && deltas.iter().any(ConversationDelta::bumps_revision)
        {
            snapshot.revision += 1;
        }
        self.snapshot = snapshot;
        // Index maintenance after applied deltas (`updateToolIndexesAfterDeltas`, product-projection.ts:3785).
        let mut removed_rows = false;
        for delta in &deltas {
            match delta {
                ConversationDelta::RowAppended { row } | ConversationDelta::RowUpserted { row } => {
                    if let ConversationRow::ToolCall(tool) = row {
                        self.tool_row_by_call_id
                            .insert(tool.tool_call_id.clone(), tool.base.row_id);
                    }
                }
                ConversationDelta::RowRemoved { from_row_id } => {
                    removed_rows = true;
                    self.tool_row_by_call_id
                        .retain(|_, row_id| *row_id < *from_row_id);
                    self.streaming_tool_inputs
                        .retain(|_, (row_id, _)| *row_id < *from_row_id);
                }
                _ => {}
            }
        }
        if removed_rows {
            // Subagent indexes are pruned by the authoritative snapshot: only rows that
            // still exist keep their alias.
            let stale_agents: Vec<String> = self
                .subagent_row_by_agent_id
                .iter()
                .filter(|(_, row_id)| {
                    !matches!(self.find_row(**row_id), Some(ConversationRow::Subagent(_)))
                })
                .map(|(agent_id, _)| agent_id.clone())
                .collect();
            for agent_id in stale_agents {
                self.subagent_row_by_agent_id.remove(&agent_id);
            }
        }
        deltas
    }

    /// Apply a pre-normalized event payload without a full SessionEvent envelope.
    pub fn apply_event_deltas(&mut self, deltas: &[ConversationDelta]) {
        let snapshot = std::mem::replace(
            &mut self.snapshot,
            crate::snapshot::create_initial_conversation_snapshot("", ""),
        );
        self.snapshot = apply_conversation_deltas(snapshot, deltas);
        self.reindex();
        recompute_derived(&mut self.snapshot);
    }

    fn reduce(&mut self, event: &SessionEvent) -> Vec<ConversationDelta> {
        match event.event_type.as_str() {
            "session_created" => {
                self.context_window = number_field(&event.payload, "contextWindow");
                self.last_turn_outcome = Some(crate::sessions_index::SessionLastOutcome::Completed);
                Vec::new()
            }
            "session_resumed" => self.on_session_resumed(event),
            "session_forked" => self.on_session_forked(event),
            "session_title_updated" => self.on_session_title_updated(event),
            "session_mode_changed" => self.on_session_mode_changed(event),
            "turn_started" => self.on_turn_started(event),
            "model_streaming" => self.on_model_streaming(event),
            "model_complete" => self.on_model_complete(event),
            "model_selected" => self.on_model_selected(event),
            "model_network_status" => self.on_model_network_status(event),
            "stream_recovery_started" => self.on_stream_recovery_started(event),
            "stream_recovery_tail_discarded" => self.on_stream_recovery_tail_discarded(event),
            "stream_recovery_retry_started" => self.on_stream_recovery_retry_started(event),
            "stream_recovery_anchor_created"
            | "stream_recovery_anchor_selected"
            | "stream_recovery_blocked" => Vec::new(),
            "assistant_feedback_updated" => self.on_assistant_feedback_updated(event),
            "highspeed_metrics_updated" => self.on_highspeed_metrics_updated(event),
            "turn_execution_model_fallback" => self.on_turn_execution_model_fallback(event),
            "tool_call_scheduled" => self.on_tool_call_scheduled(event),
            "tool_call_started" => self.on_tool_call_started(event),
            "tool_call_progress" => self.on_tool_call_progress(event),
            "tool_call_result" => self.on_tool_call_result(event),
            "tool_call_error" => self.on_tool_call_error(event),
            "turn_complete" => self.on_turn_complete(event),
            "turn_error" => self.on_turn_error(event),
            "permission_requested" => self.on_permission_requested(event),
            "permission_resolved" | "permission_denied" => self.on_permission_resolved(event),
            "plugin_install_requested" => self.on_plugin_install_requested(event),
            "plugin_install_resolved" => self.on_plugin_install_resolved(event),
            "plugin_ui_resource_updated"
            | "plugin_ui_resource_list_changed"
            | "plugin_ui_instance_closed"
            | "plugin_ui_app_tool_call_requested" => self.on_plugin_ui_event(event),
            "user_input_auto_resolution_updated" => {
                self.on_user_input_auto_resolution_updated(event)
            }
            "workspace_hook_review_requested" => self.on_workspace_hook_review_requested(event),
            "workspace_hook_review_settled" | "workspace_hook_review_superseded" => {
                self.on_workspace_hook_review_removed(event)
            }
            "workspace_hook_admission_updated" => self.on_workspace_hook_admission_updated(event),
            "workspace_mcp_admission_updated" => self.on_workspace_mcp_admission_updated(event),
            "turn_steer_queued" => self.on_turn_steer_queued(event),
            "turn_steer_delivery_changed" => self.on_turn_steer_delivery_changed(event),
            "turn_steer_discarded" => self.on_turn_steer_discarded(event),
            "turn_steer_drained" => self.on_turn_steer_drained(event),
            "turn_steer_reordered" => self.on_turn_steer_reordered(event),
            "turn_steer_edit_lock_changed" => self.on_turn_steer_edit_lock_changed(event),
            "turn_steer_dispatch_changed" => self.on_turn_steer_dispatch_changed(event),
            "session_input_promoted" => self.on_session_input_promoted(event),
            "queue_auto_drain_changed" => self.on_queue_auto_drain_changed(event),
            "followup_mode_changed" => self.on_followup_mode_changed(event),
            "subagent_spawned" => self.on_subagent_spawned(event),
            "subagent_message" => self.on_subagent_message(event),
            "subagent_stopped" => self.on_subagent_stopped(event),
            "compact_started" | "compact_completed" | "compact_failed" | "compact_boundary" => {
                self.on_compact_lifecycle(event)
            }
            "target_changed" => self.on_target_changed(event),
            "target_completion_verification" => self.on_target_verification(event),
            "background_task_started" | "background_task_updated" | "background_task_completed" => {
                self.on_background_task_lifecycle(event)
            }
            "worktree_created" => self.on_worktree_created(event),
            "checkpoint_created" | "workspace_file_change_summary" => self.on_file_changes(event),
            "rewind_triggered" => self.on_rewind_triggered(event),
            "streaming_tool_ledger_updated" => self.on_streaming_tool_identity(event),
            "dynamic_workflow_run_progress" => self.on_dynamic_workflow_run_progress(event),
            "hook_run_started" | "hook_run_progress" | "hook_run_completed" | "hook_run_failed"
            | "hook_run_blocked" => self.on_hook_run_lifecycle(event),
            // Upstream V4 ProductProjection (`product-projection.ts` `reduce` switch) has
            // no reducer case for these session events: they fall through to `default: []`.
            // - `user_message`/`assistant_message`/`system_message`/`model_request`/
            //   `model_error`/`tool_batch_complete` are legacy/telemetry/raw transcript
            //   events emitted by the Rust agent runtime. Visible product state comes from
            //   `turn_started` (user input row), `model_streaming` + `model_complete`
            //   (assistant text/reasoning rows) and `tool_call_*` (tool rows); the legacy
            //   `event-reducer.ts`/`session-mapper.ts` mappings (`message.upserted`,
            //   `tool.updated kind=batch`, `activeToolCalls` pruning, telemetry facts) do
            //   not apply to the V4 product snapshot.
            // - `microcompact_boundary`, `turn_input_received`, `session_compacted`,
            //   `session_ended`, `turn_steer_rejected`, `model_anomaly_warning`,
            //   `network_request_status` are likewise ignored by upstream V4.
            // - `interrupt`/`cancel`/`resume`/`error` are legacy Rust session control
            //   event names with no upstream V4 projection semantics.
            "user_message"
            | "assistant_message"
            | "system_message"
            | "model_request"
            | "model_error"
            | "tool_batch_complete"
            | "microcompact_boundary"
            | "turn_input_received"
            | "session_compacted"
            | "session_ended"
            | "turn_steer_rejected"
            | "model_anomaly_warning"
            | "network_request_status"
            | "interrupt"
            | "cancel"
            | "resume"
            | "error" => Vec::new(),
            // Events this reducer has no projection for (unknown or future session event
            // types) are recorded so callers can observe drift, and produce no deltas.
            other => {
                self.unhandled_event_types.insert(other.to_string());
                Vec::new()
            }
        }
    }

    fn on_session_title_updated(&mut self, event: &SessionEvent) -> Vec<ConversationDelta> {
        let title = string_field(&event.payload, "title").unwrap_or_default();
        let source = match string_field(&event.payload, "source").as_deref() {
            Some("custom") => crate::snapshot::TitleSource::Custom,
            Some("default") => crate::snapshot::TitleSource::Default,
            _ => crate::snapshot::TitleSource::Generated,
        };
        let prev = &self.snapshot.meta;
        if prev.title_source == crate::snapshot::TitleSource::Custom
            && source == crate::snapshot::TitleSource::Generated
        {
            return Vec::new();
        }
        if prev.title == title && prev.title_source == source {
            return Vec::new();
        }
        vec![state_patch(StatePatch {
            meta: Some(crate::snapshot::SessionMetaState {
                title,
                title_source: source,
            }),
            ..StatePatch::default()
        })]
    }

    fn on_session_mode_changed(&mut self, event: &SessionEvent) -> Vec<ConversationDelta> {
        let raw_mode = string_field(&event.payload, "mode").unwrap_or_default();
        if raw_mode.is_empty() {
            return Vec::new();
        }
        let mode = crate::constants::normalize_collaboration_mode_alias(&raw_mode)
            .map(str::to_string)
            .unwrap_or(raw_mode);
        let plan_enabled = bool_field(&event.payload, "planEnabled").unwrap_or(mode == "plan");
        let source = string_field(&event.payload, "source");
        let tool_call_id = string_field(&event.payload, "toolCallId");
        let plan_transition = if source.as_deref() == Some("tool") && tool_call_id.is_some() {
            Some(crate::model::PlanTransition {
                tool_call_id: tool_call_id.unwrap_or_default(),
                plan_enabled,
            })
        } else {
            self.snapshot.config.plan_transition.clone()
        };
        let permission_grant = event.payload.get("permissionGrant").and_then(|grant| {
            Some((
                str_at(grant, "interactionId")?,
                grant
                    .get("queueItemIds")
                    .and_then(Value::as_array)
                    .map(|ids| {
                        ids.iter()
                            .filter_map(Value::as_str)
                            .map(str::to_string)
                            .collect::<Vec<_>>()
                    })
                    .unwrap_or_default(),
            ))
        });
        let mut config = self.snapshot.config.clone();
        config.mode = mode.clone();
        config.plan_enabled = Some(plan_enabled);
        config.plan_transition = plan_transition.clone();
        if let Some((interaction_id, _)) = &permission_grant {
            config.permission_grant = Some(crate::model::PermissionGrant {
                interaction_id: interaction_id.clone(),
            });
        }
        let mut queue_patch = None;
        if let Some((_, queue_item_ids)) = &permission_grant {
            if mode == "guarded" || mode == "yolo" {
                let mut queue = self.snapshot.queue.clone();
                for item in &mut queue.items {
                    if queue_item_ids.contains(&item.queue_item_id) {
                        item.mode = Some(match mode.as_str() {
                            "guarded" => SubmissionMode::Guarded,
                            "yolo" => SubmissionMode::Yolo,
                            _ => SubmissionMode::Build,
                        });
                    }
                }
                queue_patch = Some(queue);
            }
        }
        vec![state_patch(StatePatch {
            config: Some(config),
            queue: queue_patch,
            ..StatePatch::default()
        })]
    }

    fn on_turn_started(&mut self, event: &SessionEvent) -> Vec<ConversationDelta> {
        let payload = &event.payload;
        let intent = payload.get("intent").filter(|value| value.is_object());
        let turn_id = event
            .turn_id
            .clone()
            .unwrap_or_else(|| format!("turn-{}", event.sequence_number));
        let visibility = string_field(payload, "inputVisibility");
        let model_only = matches!(
            visibility.as_deref(),
            Some("model-only") | Some("modelOnly")
        );
        // product-projection.ts:2837 `onTurnStarted` — a model-only turn must not be the
        // collection target for pending SessionStart hook invocations.
        self.current_turn_started_model_only = model_only;
        self.current_turn_id = Some(turn_id.clone());
        self.current_text_row_id = None;
        self.current_reasoning_row_id = None;
        let mut deltas = Vec::new();

        // Config updates from intent/mode fields. Upstream reads `intent.mode` /
        // `intent.planEnabled`; Rust runtime sessions also synthesize legacy top-level
        // `mode`/`planEnabled`, so accept both with intent taking precedence.
        let config_mode = intent
            .and_then(|intent| non_empty_str(intent.get("mode")))
            .or_else(|| non_empty_str(payload.get("mode")))
            .and_then(|mode| {
                let normalized = crate::constants::normalize_collaboration_mode_alias(&mode)?;
                // V4 `submissionModeSchema`/`SubmissionMode` excludes the reserved
                // `auto` placeholder; keep it out of the projected submission mode.
                (normalized != "auto").then_some(normalized)
            });
        let config_plan = intent
            .and_then(|intent| intent.get("planEnabled").and_then(Value::as_bool))
            .or_else(|| payload.get("planEnabled").and_then(Value::as_bool));
        if config_mode.is_some() || config_plan.is_some() {
            let mut config = self.snapshot.config.clone();
            if let Some(mode) = config_mode {
                config.mode = mode.to_string();
            }
            if let Some(plan) = config_plan {
                config.plan_enabled = Some(plan);
            }
            if config != self.snapshot.config {
                deltas.push(state_patch(StatePatch {
                    config: Some(config),
                    ..StatePatch::default()
                }));
            }
        }

        let input_source = string_field(payload, "inputSource");
        let origin = user_input_origin_from_source(input_source.as_deref());
        let header_origin = turn_header_origin_from_source(input_source.as_deref());
        let execution_kind = match string_field(payload, "executionKind").as_deref() {
            Some("controlOnly") | Some("control_only") => ExecutionKind::ControlOnly,
            _ => ExecutionKind::Agent,
        };
        // `intent.sourceCommandId ?? payload.inputId` (normalizeTurnStarted), with the
        // legacy top-level `sourceCommandId` kept as a fallback for Rust-synthesized events.
        let source_command_id = intent
            .and_then(|intent| non_empty_str(intent.get("sourceCommandId")))
            .or_else(|| non_empty_str(payload.get("sourceCommandId")))
            .or_else(|| non_empty_str(payload.get("inputId")));
        let client_id = intent
            .and_then(|intent| non_empty_str(intent.get("clientId")))
            .or_else(|| non_empty_str(payload.get("clientId")));
        let input_origin = intent
            .and_then(|intent| non_empty_str(intent.get("inputOrigin")))
            .or_else(|| non_empty_str(payload.get("inputOrigin")))
            .and_then(|value| match value.as_str() {
                "desktop" => Some(InputOrigin::Desktop),
                "mobile" => Some(InputOrigin::Mobile),
                _ => None,
            });
        let provenance = intent
            .and_then(|intent| intent.get("provenance"))
            .or_else(|| payload.get("provenance"));
        let root_source_command_id = provenance
            .and_then(|provenance| non_empty_str(provenance.get("sourceCommandId")))
            .or_else(|| source_command_id.clone());
        let origin_meta = field(payload, "originMeta").cloned();
        let workflow_launch = field(payload, "workflowLaunch").cloned();

        // product-projection.ts:2880 — a WorktreeCreated that arrived before the first
        // TurnStarted is staged and lands at this turn's top as a light boundary marker.
        if let Some(pending) = self.pending_worktree_created.take() {
            let row = self.worktree_created_row(
                &pending.event,
                &turn_id,
                &pending.payload,
                TimelineMarkerLane::LightBoundary,
            );
            deltas.push(ConversationDelta::RowAppended { row });
        }

        // modelChange marker: only when this turn's actual provider/model identity
        // differs from the previous turn's baseline (see upstream onTurnStarted).
        let model_provider = self.snapshot.config.provider.clone();
        let model_name = self.snapshot.config.model.clone();
        let model_thought = self.snapshot.config.thought.clone();
        if !model_provider.is_empty() && !model_name.is_empty() {
            match self.last_turn_model.clone() {
                LastTurnModel::SourceLess => {
                    let entity_id =
                        format!("model-initial:{turn_id}:{model_provider}/{model_name}");
                    let base = self.row_base(event, &turn_id, Some(&entity_id));
                    deltas.push(ConversationDelta::RowAppended {
                        row: ConversationRow::TimelineMarker(TimelineMarkerRow {
                            base,
                            source_command_id: None,
                            lane: Some(TimelineMarkerLane::LightBoundary),
                            marker: TimelineMarkerPayload::ModelChange {
                                from_provider: None,
                                from_model: None,
                                to_provider: model_provider.clone(),
                                to_model: model_name.clone(),
                                to_thought: model_thought.clone(),
                            },
                        }),
                    });
                }
                LastTurnModel::Known {
                    provider: from_provider,
                    model: from_model,
                    ..
                } if from_provider != model_provider || from_model != model_name => {
                    let entity_id = format!(
                        "model-change:{turn_id}:{from_provider}/{from_model}->{model_provider}/{model_name}"
                    );
                    let base = self.row_base(event, &turn_id, Some(&entity_id));
                    deltas.push(ConversationDelta::RowAppended {
                        row: ConversationRow::TimelineMarker(TimelineMarkerRow {
                            base,
                            source_command_id: None,
                            lane: Some(TimelineMarkerLane::LightBoundary),
                            marker: TimelineMarkerPayload::ModelChange {
                                from_provider: Some(from_provider),
                                from_model: Some(from_model),
                                to_provider: model_provider.clone(),
                                to_model: model_name.clone(),
                                to_thought: model_thought.clone(),
                            },
                        }),
                    });
                }
                _ => {}
            }
            self.last_turn_model = LastTurnModel::Known {
                provider: model_provider,
                model: model_name,
            };
        }

        let header_base = self.row_base(event, &turn_id, Some(&turn_id));
        let header_row_id = header_base.row_id;
        let header = TurnHeaderRow {
            base: header_base,
            origin: header_origin,
            execution_kind: Some(execution_kind),
            source_command_id: source_command_id.clone(),
            history_round_count: None,
            state: TurnHeaderState::Running,
            result_type: None,
            started_at: event.timestamp,
            ended_at: None,
            active_ms: None,
            output_tokens: None,
            model_duration_ms: None,
            tool_duration_ms: None,
            other_duration_ms: None,
            work_segments: None,
            origin_meta: origin_meta.clone(),
            workflow_launch: workflow_launch.clone(),
            file_changes: None,
        };
        deltas.push(ConversationDelta::RowAppended {
            row: ConversationRow::TurnHeader(header),
        });
        // product-projection.ts:3038 — file-change summaries and rewinds address a turn
        // through its header row.
        self.turn_header_row_id_by_turn_id
            .insert(turn_id.clone(), header_row_id);

        if !model_only {
            // Upstream entityId = transcript messageId ?? legacy fallback; the messageId
            // is also what `assistant_feedback_updated` / `highspeed_metrics_updated`
            // address by entityId, and what checkpoints/rewinds use as the stable anchor.
            let message_id = non_empty_str(payload.get("messageId"));
            let entity_id = message_id.clone().unwrap_or_else(|| {
                format!("legacy:user:{}:{}:{}", event.session_id, turn_id, event.id)
            });
            let base = self.row_base(event, &turn_id, Some(&entity_id));
            let row_id = base.row_id;
            let input_kind = match intent.and_then(|intent| non_empty_str(intent.get("kind"))) {
                Some(kind) => {
                    if kind == "sendGoalCommand" {
                        Some(UserInputKind::SendGoalCommand)
                    } else {
                        None
                    }
                }
                None => match string_field(payload, "inputKind").as_deref() {
                    Some("sendGoalCommand") => Some(UserInputKind::SendGoalCommand),
                    _ => None,
                },
            };
            let conversation_quotes = intent
                .and_then(|intent| intent.get("conversationQuotes"))
                .filter(|value| !value.is_null())
                .and_then(|value| {
                    serde_json::from_value::<Vec<ConversationQuote>>(value.clone()).ok()
                })
                .filter(|quotes| validate_conversation_quotes(quotes).is_ok());
            let bot_group_source = intent
                .and_then(|intent| intent.get("botGroupSource"))
                .filter(|value| !value.is_null())
                .and_then(|value| serde_json::from_value::<BotGroupInputSource>(value.clone()).ok())
                .filter(|source| source.validate().is_ok());
            let model_selection = intent
                .and_then(|intent| intent.get("modelSelection"))
                .filter(|value| !value.is_null())
                .and_then(|value| serde_json::from_value::<ModelSelection>(value.clone()).ok())
                .filter(|selection| selection.validate().is_ok());
            let mode = intent
                .and_then(|intent| intent.get("mode"))
                .filter(|value| !value.is_null())
                .and_then(|value| serde_json::from_value::<SubmissionMode>(value.clone()).ok());
            let plan_enabled =
                intent.and_then(|intent| intent.get("planEnabled").and_then(Value::as_bool));
            let highspeed = intent
                .and_then(|intent| intent.get("highspeed"))
                .filter(|value| !value.is_null())
                .and_then(|value| {
                    serde_json::from_value::<HighspeedMessageMeta>(value.clone()).ok()
                })
                .filter(|meta| meta.validate().is_ok());
            let source = intent
                .and_then(|intent| intent.get("source"))
                .filter(|value| !value.is_null())
                .and_then(|value| {
                    serde_json::from_value::<ConversationInputSource>(value.clone()).ok()
                })
                .filter(|source| source.validate().is_ok());
            let text = if conversation_quotes.is_some() || bot_group_source.is_some() {
                intent
                    .and_then(|intent| non_empty_str(intent.get("text")))
                    .or_else(|| string_field(payload, "input"))
                    .unwrap_or_default()
            } else {
                string_field(payload, "input").unwrap_or_default()
            };
            let attachments = parse_turn_attachments(payload, intent, row_id);
            let row = UserInputRow {
                base,
                input_kind,
                input_origin,
                bot_group_source,
                conversation_quotes,
                model_selection,
                mode,
                plan_enabled,
                text,
                epilogue_start: payload.get("epilogueStart").and_then(Value::as_i64),
                origin,
                origin_meta,
                workflow_launch,
                guided: None,
                source_command_id: source_command_id.clone(),
                root_source_command_id,
                client_id: client_id.clone(),
                highspeed,
                attachments,
                source,
            };
            deltas.push(ConversationDelta::RowAppended {
                row: ConversationRow::UserInput(row),
            });
            if let Some(message_id) = message_id {
                self.message_id_by_row_id.insert(row_id, message_id);
            }
        }

        // Upstream only advances session control for `executionKind === "agent"`;
        // `controlOnly` turns (e.g. goal query handshakes) only add timeline rows.
        if execution_kind == ExecutionKind::Agent {
            let active_kind = if origin == UserInputOrigin::GoalContinuation {
                ActiveWorkKind::GoalContinuation
            } else {
                ActiveWorkKind::PrimaryTurn
            };
            let mut control = self.snapshot.control.clone();
            control.phase = SessionPhase::Running;
            control.session_ended = false;
            control.can_stop = true;
            control.stop_state = StopState::Stoppable;
            control.stop_target_kind = StopTargetKind::Assistant;
            control.active_works = vec![ActiveWorkSummary {
                kind: active_kind,
                foreground_execution_id: string_field(payload, "foregroundExecutionId"),
                source_command_id: source_command_id.clone(),
                client_id: if active_kind == ActiveWorkKind::PrimaryTurn {
                    client_id.clone()
                } else {
                    None
                },
                started_at: event.timestamp,
            }];
            control.last_error = None;
            control.api_retry = None;
            deltas.push(state_patch(StatePatch {
                control: Some(control),
                ..StatePatch::default()
            }));
        }
        self.last_turn_outcome = None;
        // product-projection.ts:3060 reduce switch — startup SessionStart hooks collected
        // before the first turn attach to the first user-visible turn.
        if !self.current_turn_started_model_only {
            deltas.extend(self.flush_pending_session_hook_invocations(&turn_id));
        }
        deltas
    }

    fn on_model_complete(&mut self, event: &SessionEvent) -> Vec<ConversationDelta> {
        let payload = &event.payload;
        // `ModelComplete` is the success fallback when network completed events are
        // missing; it settles any pending apiRetry state for the active model turn.
        let retry_clear = if self.accepts_active_model_event(event) {
            self.set_api_retry(None)
        } else {
            Vec::new()
        };
        // Upstream only lets main-turn round trips settle the session usage
        // watermark; subagent/internal completions never overwrite it.
        let is_main_turn = match string_field(payload, "querySource").as_deref() {
            Some(source) => source == "main_turn",
            None => string_field(payload, "stopReason").as_deref() != Some("tool_internal"),
        };
        if !is_main_turn {
            return retry_clear;
        }
        let usage = payload.get("usage").cloned().unwrap_or(Value::Null);
        let input_tokens = non_negative_integer(number_field(&usage, "inputTokens")).unwrap_or(0.0);
        let output_tokens =
            non_negative_integer(number_field(&usage, "outputTokens")).unwrap_or(0.0);
        let cache_read_tokens =
            non_negative_integer(number_field(&usage, "cacheReadTokens")).unwrap_or(0.0);
        let cache_write_tokens =
            non_negative_integer(number_field(&usage, "cacheWriteTokens")).unwrap_or(0.0);
        let used_tokens = model_usage_context_tokens(&usage).unwrap_or(0.0);

        let previous_usage = self.snapshot.usage.clone();
        let previous_context_window = previous_usage.context_window.clone();
        let max_tokens = number_field(payload, "contextWindow").or(self.context_window);
        let context_window = max_tokens.map(|max_tokens| ContextWindowState {
            used_tokens,
            max_tokens,
            auto_compact_threshold_tokens: previous_context_window
                .as_ref()
                .and_then(|window| window.auto_compact_threshold_tokens),
            cache: payload
                .get("cacheHit")
                .filter(|value| !value.is_null())
                .and_then(|value| serde_json::from_value(value.clone()).ok()),
            breakdown: payload
                .get("contextUsageBreakdown")
                .and_then(Value::as_array)
                .filter(|items| !items.is_empty())
                .and_then(|items| serde_json::from_value(Value::Array(items.clone())).ok()),
        });
        let usage_state = SessionUsageState {
            context_window,
            cumulative: CumulativeUsage {
                input_tokens: previous_usage.cumulative.input_tokens + input_tokens,
                output_tokens: previous_usage.cumulative.output_tokens + output_tokens,
                cache_read_tokens: previous_usage.cumulative.cache_read_tokens + cache_read_tokens,
                cache_write_tokens: previous_usage.cumulative.cache_write_tokens
                    + cache_write_tokens,
            },
        };
        let mut deltas = vec![state_patch(StatePatch {
            usage: Some(usage_state),
            ..StatePatch::default()
        })];

        // Upstream accumulates each main model round trip's output tokens on
        // the turn header.
        let turn_id = self.turn_id_of(event);
        if let Some(existing) = self.find_turn_header(&turn_id).cloned() {
            let mut header = existing;
            header.output_tokens =
                Some(header.output_tokens.unwrap_or(0) + output_tokens.round() as i64);
            deltas.push(ConversationDelta::RowUpserted {
                row: ConversationRow::TurnHeader(header),
            });
        }
        deltas.extend(retry_clear);
        deltas
    }

    fn on_tool_call_started(&mut self, event: &SessionEvent) -> Vec<ConversationDelta> {
        if is_mirrored_subagent_tool_event(event) || !self.is_running() {
            return Vec::new();
        }
        let payload = &event.payload;
        let tool_call_id = string_field(payload, "toolCallId").unwrap_or_default();
        if tool_call_id.is_empty() {
            return Vec::new();
        }
        let Some(existing) = self.find_tool_row(&tool_call_id).cloned() else {
            return Vec::new();
        };
        let mut row = existing;
        row.status = ToolCallStatus::Running;
        row.started_at = Some(event.timestamp);
        if let Some(display) = field(payload, "display")
            .filter(|display| display.get("kind").and_then(Value::as_str) == Some("mcp_tool"))
        {
            row.display = Some(display.clone());
        }
        vec![ConversationDelta::RowUpserted {
            row: ConversationRow::ToolCall(row),
        }]
    }

    fn on_model_streaming(&mut self, event: &SessionEvent) -> Vec<ConversationDelta> {
        let payload = &event.payload;
        let kind = string_field(payload, "kind").unwrap_or_default();
        let delta_text = string_field(payload, "delta").unwrap_or_default();
        let tool_call_id = non_empty_str(payload.get("toolCallId"));
        let should_clear_api_retry = self.is_running()
            && self.accepts_active_model_event(event)
            && model_retry_recovery_progress(&kind, &delta_text, tool_call_id.as_deref())
            && self.snapshot.control.api_retry.is_some();
        let mut deltas = self.reduce_model_streaming(event);
        if should_clear_api_retry {
            deltas.extend(self.set_api_retry(None));
        }
        deltas
    }

    fn open_text_row(
        &mut self,
        event: &SessionEvent,
        assistant_response_id: Option<String>,
        part_id: Option<String>,
    ) -> Vec<ConversationDelta> {
        let mut deltas = self.close_text_stream(AssistantTextState::Complete);
        let turn_id = self.turn_id_of(event);
        let message_id = assistant_response_id.clone();
        let entity_id = assistant_response_id
            .clone()
            .or(part_id)
            .unwrap_or_else(|| {
                format!(
                    "legacy:assistant:{}:{}:{}",
                    event.session_id, turn_id, event.id
                )
            });
        let base = self.row_base(event, &turn_id, Some(&entity_id));
        let row_id = base.row_id;
        let row = AssistantTextRow {
            base,
            assistant_response_id,
            text: String::new(),
            state: AssistantTextState::Streaming,
            model: None,
            feedback: None,
        };
        self.current_text_row_id = Some(row_id);
        deltas.push(ConversationDelta::RowAppended {
            row: ConversationRow::AssistantText(row),
        });
        if let Some(message_id) = message_id {
            self.message_id_by_row_id.insert(row_id, message_id);
        }
        deltas
    }

    fn open_reasoning_row(
        &mut self,
        event: &SessionEvent,
        assistant_response_id: Option<String>,
        part_id: Option<String>,
    ) -> Vec<ConversationDelta> {
        let mut deltas = self.close_reasoning_stream(ReasoningState::Complete);
        let turn_id = self.turn_id_of(event);
        let entity_id = assistant_response_id
            .clone()
            .or(part_id)
            .unwrap_or_else(|| {
                format!(
                    "legacy:assistant:{}:{}:{}",
                    event.session_id, turn_id, event.id
                )
            });
        let base = self.row_base(event, &turn_id, Some(&entity_id));
        let row_id = base.row_id;
        let row = ReasoningRow {
            base,
            assistant_response_id,
            text: String::new(),
            state: ReasoningState::Streaming,
            duration_ms: None,
        };
        self.current_reasoning_row_id = Some(row_id);
        deltas.push(ConversationDelta::RowAppended {
            row: ConversationRow::Reasoning(row),
        });
        deltas
    }

    fn reduce_model_streaming(&mut self, event: &SessionEvent) -> Vec<ConversationDelta> {
        let payload = &event.payload;
        let kind = string_field(payload, "kind").unwrap_or_default();
        if !self.is_running() {
            if matches!(
                kind.as_str(),
                "text_start" | "text_delta" | "reasoning_start" | "reasoning_delta"
            ) {
                self.dropped_content_stream_event_count += 1;
            }
            return Vec::new();
        }
        let delta_text = string_field(payload, "delta").unwrap_or_default();
        let assistant_response_id = non_empty_str(payload.get("assistantMessageId"));
        let part_id = non_empty_str(payload.get("partId"));
        match kind.as_str() {
            "text_start" => self.open_text_row(event, assistant_response_id, part_id),
            "text_delta" => {
                let mut deltas = if self.current_text_row_id.is_none() {
                    self.open_text_row(event, assistant_response_id.clone(), part_id.clone())
                } else {
                    Vec::new()
                };
                if let Some(row_id) = self.current_text_row_id {
                    deltas.push(ConversationDelta::RowDelta {
                        row_id,
                        path: StreamablePath::Text,
                        append: delta_text,
                    });
                }
                deltas
            }
            "text_end" => self.close_text_stream(AssistantTextState::Complete),
            "reasoning_start" => self.open_reasoning_row(event, assistant_response_id, part_id),
            "reasoning_delta" => {
                let mut deltas = if self.current_reasoning_row_id.is_none() {
                    self.open_reasoning_row(event, assistant_response_id.clone(), part_id.clone())
                } else {
                    Vec::new()
                };
                if let Some(row_id) = self.current_reasoning_row_id {
                    deltas.push(ConversationDelta::RowDelta {
                        row_id,
                        path: StreamablePath::Text,
                        append: delta_text,
                    });
                }
                deltas
            }
            "reasoning_end" => self.close_reasoning_stream(ReasoningState::Complete),
            "tool_input_start" => {
                let tool_call_id = string_field(payload, "toolCallId").unwrap_or_default();
                let tool_name = string_field(payload, "toolName").unwrap_or_default();
                if let Some(existing) = self.find_tool_row(&tool_call_id) {
                    let row = existing.clone();
                    self.streaming_tool_inputs
                        .insert(tool_call_id, (row.base.row_id, row.input_text.clone()));
                    return vec![ConversationDelta::RowUpserted {
                        row: ConversationRow::ToolCall(row),
                    }];
                }
                let turn_id = self.turn_id_of(event);
                let base = self.row_base(event, &turn_id, Some(&tool_call_id));
                let row_id = base.row_id;
                let row = ToolCallRow {
                    base,
                    assistant_response_id,
                    tool_call_id: tool_call_id.clone(),
                    tool_name,
                    status: ToolCallStatus::InputStreaming,
                    input_text: String::new(),
                    input: None,
                    cua_app: None,
                    output: None,
                    display: None,
                    error: None,
                    progress: None,
                    output_preview: None,
                    approval_interaction_id: None,
                    backgrounded: None,
                    work_id: None,
                    started_at: None,
                    ended_at: None,
                };
                self.tool_row_by_call_id
                    .insert(tool_call_id.clone(), row_id);
                self.streaming_tool_inputs
                    .insert(tool_call_id, (row_id, String::new()));
                vec![ConversationDelta::RowAppended {
                    row: ConversationRow::ToolCall(row),
                }]
            }
            "tool_input_delta" => {
                let tool_call_id = string_field(payload, "toolCallId").unwrap_or_default();
                let Some((row_id, _)) = self.streaming_tool_inputs.get(&tool_call_id).cloned()
                else {
                    return Vec::new();
                };
                if let Some((_, buffer)) = self.streaming_tool_inputs.get_mut(&tool_call_id) {
                    buffer.push_str(&delta_text);
                }
                vec![ConversationDelta::RowDelta {
                    row_id,
                    path: StreamablePath::InputText,
                    append: delta_text,
                }]
            }
            "tool_input_end" => {
                let tool_call_id = string_field(payload, "toolCallId").unwrap_or_default();
                let Some((row_id, buffer)) = self.streaming_tool_inputs.remove(&tool_call_id)
                else {
                    return Vec::new();
                };
                let Some(ConversationRow::ToolCall(mut row)) = self.find_row(row_id).cloned()
                else {
                    return Vec::new();
                };
                row.input_text = buffer;
                vec![ConversationDelta::RowUpserted {
                    row: ConversationRow::ToolCall(row),
                }]
            }
            "tool_call" => {
                let tool_call_id = string_field(payload, "toolCallId").unwrap_or_default();
                if tool_call_id.is_empty() {
                    return Vec::new();
                }
                self.streaming_tool_inputs.remove(&tool_call_id);
                let input = field(payload, "input").cloned();
                let input_text = input.as_ref().map(stringify_tool_input).unwrap_or_default();
                let tool_name = string_field(payload, "toolName");
                let display = field(payload, "display")
                    .filter(|display| {
                        display.get("kind").and_then(Value::as_str) == Some("mcp_tool")
                    })
                    .cloned();
                if let Some(existing) = self.find_tool_row(&tool_call_id).cloned() {
                    let mut row = existing;
                    if let Some(tool_name) = tool_name {
                        row.tool_name = tool_name;
                    }
                    row.input_text = input_text;
                    row.input = input;
                    if display.is_some() {
                        row.display = display;
                    }
                    if row.assistant_response_id.is_none() {
                        row.assistant_response_id = assistant_response_id;
                    }
                    return vec![ConversationDelta::RowUpserted {
                        row: ConversationRow::ToolCall(row),
                    }];
                }
                let turn_id = self.turn_id_of(event);
                let base = self.row_base(event, &turn_id, Some(&tool_call_id));
                let row_id = base.row_id;
                let row = ToolCallRow {
                    base,
                    assistant_response_id,
                    tool_call_id: tool_call_id.clone(),
                    tool_name: tool_name.unwrap_or_default(),
                    status: ToolCallStatus::InputStreaming,
                    input_text,
                    input,
                    cua_app: None,
                    output: None,
                    display,
                    error: None,
                    progress: None,
                    output_preview: None,
                    approval_interaction_id: None,
                    backgrounded: None,
                    work_id: None,
                    started_at: None,
                    ended_at: None,
                };
                self.tool_row_by_call_id.insert(tool_call_id, row_id);
                vec![ConversationDelta::RowAppended {
                    row: ConversationRow::ToolCall(row),
                }]
            }
            _ => Vec::new(),
        }
    }

    fn on_tool_call_scheduled(&mut self, event: &SessionEvent) -> Vec<ConversationDelta> {
        if is_mirrored_subagent_tool_event(event) || !self.is_running() {
            return Vec::new();
        }
        let payload = &event.payload;
        let tool_call_id = string_field(payload, "toolCallId").unwrap_or_default();
        if tool_call_id.is_empty() {
            return Vec::new();
        }
        let tool_name = string_field(payload, "toolName").unwrap_or_default();
        let input = field(payload, "input").cloned();
        let input_text = input.as_ref().map(stringify_tool_input).unwrap_or_default();
        let display = field(payload, "display")
            .filter(|display| display.get("kind").and_then(Value::as_str) == Some("mcp_tool"))
            .cloned();
        let assistant_response_id = string_field(payload, "assistantMessageId");
        if let Some(existing) = self.find_tool_row(&tool_call_id).cloned() {
            let mut row = existing;
            row.tool_name = tool_name;
            if assistant_response_id.is_some() {
                row.assistant_response_id = assistant_response_id;
            }
            row.input_text = input_text;
            row.input = input;
            if display.is_some() {
                row.display = display;
            }
            return vec![ConversationDelta::RowUpserted {
                row: ConversationRow::ToolCall(row),
            }];
        }
        let turn_id = self.turn_id_of(event);
        let base = self.row_base(event, &turn_id, Some(&tool_call_id));
        let row_id = base.row_id;
        let row = ToolCallRow {
            base,
            assistant_response_id,
            tool_call_id: tool_call_id.clone(),
            tool_name,
            status: ToolCallStatus::InputStreaming,
            input_text,
            input,
            cua_app: None,
            output: None,
            display,
            error: None,
            progress: None,
            output_preview: None,
            approval_interaction_id: None,
            backgrounded: None,
            work_id: None,
            started_at: None,
            ended_at: None,
        };
        self.tool_row_by_call_id.insert(tool_call_id, row_id);
        vec![ConversationDelta::RowAppended {
            row: ConversationRow::ToolCall(row),
        }]
    }

    fn on_tool_call_result(&mut self, event: &SessionEvent) -> Vec<ConversationDelta> {
        if is_mirrored_subagent_tool_event(event) || !self.is_running() {
            return Vec::new();
        }
        let payload = &event.payload;
        let tool_call_id = string_field(payload, "toolCallId").unwrap_or_default();
        let Some(existing) = self.find_tool_row(&tool_call_id).cloned() else {
            return Vec::new();
        };
        let result = payload.get("result").cloned().unwrap_or(Value::Null);
        let success = bool_field(&result, "success").unwrap_or(false);
        let content = string_field(&result, "content").unwrap_or_default();
        // node_repl_images is a terminal-round marker consumed outside tool outputs.
        // browser_screenshot is a local display payload (the model-facing text only
        // carries a placeholder), so keep it in the tool row output.
        let display = result
            .get("display")
            .filter(|display| {
                display.get("kind").and_then(Value::as_str) != Some("node_repl_images")
            })
            .cloned();
        let output = build_tool_output(&content, display, &tool_call_id);
        let mut row = existing;
        row.status = if success {
            ToolCallStatus::Success
        } else {
            ToolCallStatus::Error
        };
        row.progress = None;
        row.output_preview = None;
        row.output = Some(output);
        row.ended_at = Some(event.timestamp);
        if !success {
            let error = result.get("error").cloned().unwrap_or(Value::Null);
            row.error = Some(ToolCallError {
                code: str_at(&error, "type")
                    .or_else(|| str_at(&error, "code"))
                    .unwrap_or_else(|| "fault.runtime.toolFailed".to_string()),
                message: str_at(&error, "message")
                    .unwrap_or_else(|| "Tool execution failed.".to_string()),
            });
        }
        vec![ConversationDelta::RowUpserted {
            row: ConversationRow::ToolCall(row),
        }]
    }

    fn on_tool_call_error(&mut self, event: &SessionEvent) -> Vec<ConversationDelta> {
        if is_mirrored_subagent_tool_event(event) || !self.is_running() {
            return Vec::new();
        }
        let payload = &event.payload;
        let tool_call_id = string_field(payload, "toolCallId").unwrap_or_default();
        let Some(existing) = self.find_tool_row(&tool_call_id).cloned() else {
            return Vec::new();
        };
        let error = payload.get("error").cloned().unwrap_or(Value::Null);
        let mut row = existing;
        row.status = ToolCallStatus::Error;
        row.progress = None;
        row.output_preview = None;
        row.ended_at = Some(event.timestamp);
        row.error = Some(ToolCallError {
            code: str_at(&error, "type")
                .or_else(|| str_at(&error, "code"))
                .unwrap_or_else(|| "fault.runtime.toolFailed".to_string()),
            message: str_at(&error, "message")
                .unwrap_or_else(|| "Tool execution failed.".to_string()),
        });
        vec![ConversationDelta::RowUpserted {
            row: ConversationRow::ToolCall(row),
        }]
    }

    fn upsert_turn_header_terminal(
        &mut self,
        event: &SessionEvent,
        state: TurnHeaderState,
        result_type: Option<String>,
        active_ms: Option<f64>,
        history_round_count: Option<i64>,
        output_tokens: Option<i64>,
    ) -> Vec<ConversationDelta> {
        let turn_id = self.turn_id_of(event);
        let Some(existing) = self.find_turn_header(&turn_id).cloned() else {
            return Vec::new();
        };
        let mut header = existing;
        header.state = state;
        if let Some(result_type) = result_type {
            header.result_type = Some(result_type);
        }
        header.ended_at = Some(event.timestamp);
        if let Some(active_ms) = active_ms {
            header.active_ms = Some(active_ms);
        }
        if let Some(count) = history_round_count {
            header.history_round_count = Some(count);
        }
        if let Some(tokens) = output_tokens {
            header.output_tokens = Some(tokens);
        }
        vec![ConversationDelta::RowUpserted {
            row: ConversationRow::TurnHeader(header),
        }]
    }

    fn on_turn_complete(&mut self, event: &SessionEvent) -> Vec<ConversationDelta> {
        // product-projection.ts:3095 — only TurnStarted establishes the flag; both
        // terminal turn events clear it.
        self.current_turn_started_model_only = false;
        let payload = &event.payload;
        let result_type =
            string_field(payload, "resultType").unwrap_or_else(|| "success".to_string());
        let success = result_type == "success";
        let cancelled = result_type == "cancelled";
        let header_state = if success {
            TurnHeaderState::CompletedSuccess
        } else if cancelled {
            TurnHeaderState::CompletedInterrupted
        } else {
            TurnHeaderState::Failed
        };
        let duration = number_field(payload, "duration");
        let history_round_count = field(payload, "historyRoundCount").and_then(Value::as_i64);
        let output_tokens = payload
            .get("usage")
            .and_then(|usage| usage.get("outputTokens"))
            .and_then(Value::as_i64);
        let turn_id = self.turn_id_of(event);
        let control_only = self
            .find_turn_header(&turn_id)
            .map(|header| header.execution_kind == Some(ExecutionKind::ControlOnly))
            .unwrap_or(false);
        if control_only {
            // controlOnly 没有 Agent 工时/control 变更；只在仍是 draft 时推进 phase。
            let mut deltas = self.upsert_turn_header_terminal(
                event,
                header_state,
                Some(result_type.clone()),
                None,
                history_round_count,
                None,
            );
            if self.snapshot.control.phase == SessionPhase::Draft {
                let mut control = self.snapshot.control.clone();
                control.phase = if success {
                    SessionPhase::CompletedSuccess
                } else if cancelled {
                    SessionPhase::CompletedInterrupted
                } else {
                    SessionPhase::Error
                };
                control.session_ended = control.phase != SessionPhase::Error;
                control.can_stop = false;
                control.stop_state = StopState::Idle;
                control.stop_target_kind = StopTargetKind::Unknown;
                control.active_works.clear();
                deltas.push(state_patch(StatePatch {
                    control: Some(control),
                    ..StatePatch::default()
                }));
            }
            self.current_turn_id = None;
            self.last_turn_outcome = Some(if success {
                crate::sessions_index::SessionLastOutcome::Completed
            } else if cancelled {
                crate::sessions_index::SessionLastOutcome::Interrupted
            } else {
                crate::sessions_index::SessionLastOutcome::Error
            });
            return deltas;
        }
        let mut deltas = self.close_text_stream(if success {
            AssistantTextState::Complete
        } else {
            AssistantTextState::Interrupted
        });
        deltas.extend(self.close_reasoning_stream(if success {
            ReasoningState::Complete
        } else {
            ReasoningState::Interrupted
        }));
        deltas.extend(self.close_open_tool_rows(
            event,
            if cancelled {
                ToolCallStatus::Cancelled
            } else {
                ToolCallStatus::Error
            },
            false,
        ));
        deltas.extend(self.upsert_turn_header_terminal(
            event,
            header_state,
            Some(result_type.clone()),
            duration,
            history_round_count,
            output_tokens,
        ));
        let phase = if success {
            SessionPhase::CompletedSuccess
        } else if cancelled {
            SessionPhase::CompletedInterrupted
        } else {
            SessionPhase::Error
        };
        let mut control = self.snapshot.control.clone();
        control.phase = phase;
        control.session_ended = phase != SessionPhase::Error;
        control.can_stop = false;
        control.stop_state = StopState::Idle;
        control.stop_target_kind = StopTargetKind::Unknown;
        control.active_works.clear();
        control.last_error = None;
        control.api_retry = None;
        deltas.push(state_patch(StatePatch {
            control: Some(control),
            ..StatePatch::default()
        }));
        if cancelled {
            let mut goal_patch: Option<Option<GoalState>> = None;
            if let Some(goal) = &self.snapshot.goal {
                if matches!(goal.status, GoalStatus::Active | GoalStatus::Verifying) {
                    let mut paused = goal.clone();
                    paused.status = GoalStatus::Paused;
                    goal_patch = Some(Some(paused));
                }
            }
            let preserve = bool_field(payload, "preserveQueueAutoDrainOnCancel") == Some(true);
            let held_queue = if !preserve
                && !self.snapshot.queue.items.is_empty()
                && (self.snapshot.queue.auto_drain
                    || self.snapshot.queue.pause_reason != Some(QueuePauseReason::Stopped))
            {
                let mut queue = self.snapshot.queue.clone();
                queue.auto_drain = false;
                queue.pause_reason = Some(QueuePauseReason::Stopped);
                Some(queue)
            } else {
                None
            };
            if goal_patch.is_some() || held_queue.is_some() {
                deltas.push(state_patch(StatePatch {
                    goal: goal_patch,
                    queue: held_queue,
                    ..StatePatch::default()
                }));
            }
        }
        self.current_turn_id = None;
        self.last_turn_outcome = Some(if success {
            crate::sessions_index::SessionLastOutcome::Completed
        } else if cancelled {
            crate::sessions_index::SessionLastOutcome::Interrupted
        } else {
            crate::sessions_index::SessionLastOutcome::Error
        });
        deltas
    }

    fn on_turn_error(&mut self, event: &SessionEvent) -> Vec<ConversationDelta> {
        self.current_turn_started_model_only = false;
        let turn_id = self.turn_id_of(event);
        // `turn.failed` payloads don't carry `resultType` today; keep a stable
        // value so the UI can tell a runtime failure from a budget/step stop.
        let result_type = string_field(&event.payload, "resultType")
            .unwrap_or_else(|| "error_during_execution".to_string());
        let control_only = self
            .find_turn_header(&turn_id)
            .map(|header| header.execution_kind == Some(ExecutionKind::ControlOnly))
            .unwrap_or(false);
        if control_only {
            let mut deltas = self.upsert_turn_header_terminal(
                event,
                TurnHeaderState::Failed,
                Some(result_type),
                None,
                None,
                None,
            );
            if self.snapshot.control.phase == SessionPhase::Draft {
                let mut control = self.snapshot.control.clone();
                control.phase = SessionPhase::Error;
                control.session_ended = false;
                control.can_stop = false;
                control.stop_state = StopState::Idle;
                control.stop_target_kind = StopTargetKind::Unknown;
                control.active_works.clear();
                deltas.push(state_patch(StatePatch {
                    control: Some(control),
                    ..StatePatch::default()
                }));
            }
            self.current_turn_id = None;
            self.last_turn_outcome = Some(crate::sessions_index::SessionLastOutcome::Error);
            return deltas;
        }
        let mut deltas = self.close_text_stream(AssistantTextState::Interrupted);
        deltas.extend(self.close_reasoning_stream(ReasoningState::Interrupted));
        deltas.extend(self.close_open_tool_rows(event, ToolCallStatus::Error, false));
        deltas.extend(self.upsert_turn_header_terminal(
            event,
            TurnHeaderState::Failed,
            Some(result_type),
            None,
            None,
            None,
        ));
        let error = event.payload.get("error").cloned().unwrap_or(Value::Null);
        let last_error = SessionErrorInfo {
            code: str_at(&error, "code")
                .or_else(|| str_at(&error, "type"))
                .unwrap_or_else(|| "fault.runtime.turnFailed".to_string()),
            message: str_at(&error, "message").unwrap_or_else(|| "Turn failed.".to_string()),
            recoverable: error
                .get("recoverable")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            at: event.timestamp,
            source: ErrorSource::Runtime,
            trace_id: if event.trace_id.is_empty() {
                None
            } else {
                Some(event.trace_id.clone())
            },
            detail: str_at(&error, "detail"),
            underlying_error_message: None,
            underlying_error_detail: None,
            attribution: None,
        };
        let mut control = self.snapshot.control.clone();
        control.phase = SessionPhase::Error;
        control.session_ended = false;
        control.can_stop = false;
        control.stop_state = StopState::Idle;
        control.stop_target_kind = StopTargetKind::Unknown;
        control.active_works.clear();
        control.last_error = Some(last_error);
        control.api_retry = None;
        let held_queue = if !self.snapshot.queue.items.is_empty() {
            let mut queue = self.snapshot.queue.clone();
            queue.auto_drain = false;
            queue.pause_reason = Some(QueuePauseReason::Error);
            Some(queue)
        } else {
            None
        };
        deltas.push(state_patch(StatePatch {
            control: Some(control),
            queue: held_queue,
            ..StatePatch::default()
        }));
        self.current_turn_id = None;
        self.last_turn_outcome = Some(crate::sessions_index::SessionLastOutcome::Error);
        deltas
    }

    // ── remaining V4 lifecycle reducers ─────────────────────────────────────────────
    // `session_resumed`, `worktree_created`, file-change summaries, rewind, streaming
    // tool identity, dynamic workflow progress and hook lifecycles. Each reducer carries
    // the upstream source location it mirrors.

    /// product-projection.ts:2365 `onSessionResumed` — a persisted started-only hook cannot
    /// still be running after a real runtime resume, and stale admission/review state must
    /// not survive the runtime epoch boundary.
    fn on_session_resumed(&mut self, event: &SessionEvent) -> Vec<ConversationDelta> {
        let ended_at = event.timestamp;
        let mut deltas = Vec::new();
        // Pending session hooks belong to the previous runtime epoch.
        self.pending_session_hook_invocations.clear();
        for row in &self.snapshot.rows.window {
            let ConversationRow::HookInvocation(row) = row else {
                continue;
            };
            if row.state != HookRunState::Running {
                continue;
            }
            let executions: Vec<HookExecutionProjection> = row
                .executions
                .iter()
                .map(|execution| {
                    if execution.state != HookRunState::Running {
                        return execution.clone();
                    }
                    let mut next = execution.clone();
                    next.state = HookRunState::Failed;
                    next.outcome = Some(HookOutcome::Cancelled);
                    next.ended_at = Some(ended_at);
                    next.duration_ms = Some((ended_at - execution.started_at).max(0) as f64);
                    next
                })
                .collect();
            let mut next = row.clone();
            next.state = HookRunState::Failed;
            next.executions = executions;
            next.ended_at = Some(ended_at);
            next.duration_ms = Some((ended_at - row.started_at).max(0) as f64);
            deltas.push(ConversationDelta::RowUpserted {
                row: ConversationRow::HookInvocation(next),
            });
        }
        let pending_interactions: Vec<PendingInteraction> = self
            .snapshot
            .pending_interactions
            .iter()
            .filter(|interaction| {
                !matches!(
                    interaction.payload,
                    InteractionPayload::WorkspaceHookReview(_)
                        | InteractionPayload::PluginInstall(_)
                )
            })
            .cloned()
            .collect();
        if pending_interactions.len() != self.snapshot.pending_interactions.len() {
            deltas.push(state_patch(StatePatch {
                pending_interactions: Some(pending_interactions),
                ..StatePatch::default()
            }));
        }
        if self.snapshot.workspace_hook_admission.is_some() {
            deltas.push(state_patch(StatePatch {
                workspace_hook_admission: Some(None),
                ..StatePatch::default()
            }));
        }
        if self.snapshot.workspace_mcp_admission.is_some() {
            deltas.push(state_patch(StatePatch {
                workspace_mcp_admission: Some(None),
                ..StatePatch::default()
            }));
        }
        deltas
    }

    /// product-projection.ts:6665 `onSessionForked` — the parent timeline never shows a fork
    /// marker; the child session gets a `forkNotice` at its head (turnTailBoundary, rowId 0
    /// placeholder until the transport layer resolves the anchor).
    fn on_session_forked(&mut self, event: &SessionEvent) -> Vec<ConversationDelta> {
        let Some(original_session_id) = event
            .payload
            .get("originalSessionId")
            .and_then(Value::as_str)
        else {
            return Vec::new();
        };
        if original_session_id == self.snapshot.session_id {
            return Vec::new();
        }
        let target_message_id = event
            .payload
            .get("targetMessageId")
            .and_then(Value::as_str)
            .unwrap_or("unknown");
        let entity_id = format!("fork:{original_session_id}:{target_message_id}");
        let turn_id = self.turn_id_of(event);
        let base = self.row_base(event, &turn_id, Some(&entity_id));
        let row = TimelineMarkerRow {
            base,
            source_command_id: None,
            lane: Some(TimelineMarkerLane::TurnTailBoundary),
            marker: TimelineMarkerPayload::ForkNotice {
                parent_session_id: original_session_id.to_string(),
                parent_row_id: 0.0,
            },
        };
        vec![ConversationDelta::RowAppended {
            row: ConversationRow::TimelineMarker(row),
        }]
    }

    /// product-projection.ts:6695 `onWorktreeCreated` — before the first turn starts there
    /// is no header table yet, so the marker is staged and lands at the first turn's top.
    fn on_worktree_created(&mut self, event: &SessionEvent) -> Vec<ConversationDelta> {
        let Some(payload) = parse_worktree_created_payload(&event.payload) else {
            return Vec::new();
        };
        if self.turn_header_row_id_by_turn_id.is_empty() {
            self.pending_worktree_created = Some(PendingWorktreeCreated {
                event: event.clone(),
                payload,
            });
            return Vec::new();
        }
        let turn_id = self.turn_id_of(event);
        let row = self.worktree_created_row(
            event,
            &turn_id,
            &payload,
            TimelineMarkerLane::TurnTailBoundary,
        );
        vec![ConversationDelta::RowAppended { row }]
    }

    fn worktree_created_row(
        &mut self,
        event: &SessionEvent,
        turn_id: &str,
        payload: &WorktreeCreatedPayload,
        lane: TimelineMarkerLane,
    ) -> ConversationRow {
        let entity_id = format!("worktree-created:{}", payload.path);
        let base = self.row_base(event, turn_id, Some(&entity_id));
        ConversationRow::TimelineMarker(TimelineMarkerRow {
            base,
            source_command_id: None,
            lane: Some(lane),
            marker: TimelineMarkerPayload::WorktreeCreated {
                path: payload.path.clone(),
                sha: payload.sha.clone(),
                reference: payload.reference.clone(),
                output: payload.output.clone(),
            },
        })
    }

    /// product-projection.ts:1494 `onFileChanges` — checkpoint/summary file changes are
    /// attributed through the stable messageId → rowId → turnId → turnHeader chain, and
    /// only move forward in version order for the header's turn.
    fn on_file_changes(&mut self, event: &SessionEvent) -> Vec<ConversationDelta> {
        if event.session_id != self.snapshot.session_id {
            return Vec::new();
        }
        let checkpoint = event.event_type == "checkpoint_created";
        let payload = &event.payload;
        let (summary, message_id) = if checkpoint {
            let Some(file_changes) = payload.get("fileChanges").filter(|value| value.is_object())
            else {
                return Vec::new();
            };
            let message_id = string_field(payload, "targetMessageId")
                .or_else(|| string_field(payload, "messageId"));
            (file_changes, message_id)
        } else {
            if !payload.is_object() {
                return Vec::new();
            }
            (payload, string_field(payload, "messageId"))
        };
        let Some(files) = non_negative_integer(number_field(summary, "files")) else {
            return Vec::new();
        };
        if files == 0.0 {
            return Vec::new();
        }
        let Some(additions) = non_negative_integer(number_field(summary, "additions")) else {
            return Vec::new();
        };
        let Some(deletions) = non_negative_integer(number_field(summary, "deletions")) else {
            return Vec::new();
        };
        let version = match summary.get("version").filter(|value| !value.is_null()) {
            Some(_) => {
                let Some(version) = non_negative_integer(number_field(summary, "version")) else {
                    return Vec::new();
                };
                Some(version as i64)
            }
            None => None,
        };
        let Some(message_id) = message_id else {
            return Vec::new();
        };
        let Some(target_row_id) = self.row_id_for_message_id(&message_id) else {
            return Vec::new();
        };
        let Some(target_row) = self.find_row(target_row_id) else {
            return Vec::new();
        };
        let turn_id = target_row.turn_id().to_string();
        let Some(header_row_id) = self.turn_header_row_id_by_turn_id.get(&turn_id).copied() else {
            return Vec::new();
        };
        let Some(ConversationRow::TurnHeader(mut header)) = self.find_row(header_row_id).cloned()
        else {
            return Vec::new();
        };
        if header
            .file_changes
            .as_ref()
            .and_then(|changes| changes.version)
            .unwrap_or(0)
            >= version.unwrap_or(0)
        {
            return Vec::new();
        }
        let previous_state = header
            .file_changes
            .as_ref()
            .and_then(|changes| changes.state);
        let discontinuous = bool_field(summary, "discontinuous") == Some(true);
        header.file_changes = Some(FileChangesSummary {
            version,
            discontinuous: if discontinuous { Some(true) } else { None },
            additions,
            deletions,
            files,
            // A reverted header stays reverted; a late summary never reopens it.
            state: Some(previous_state.unwrap_or(FileChangesState::Active)),
        });
        vec![ConversationDelta::RowUpserted {
            row: ConversationRow::TurnHeader(header),
        }]
    }

    /// product-projection.ts:2686 `onRewindTriggered` — workspace scope only tombstones the
    /// header's file changes; conversation scope truncates rows from the target turn's
    /// header and clears the message/hook indexes for the removed suffix.
    fn on_rewind_triggered(&mut self, event: &SessionEvent) -> Vec<ConversationDelta> {
        let payload = &event.payload;
        let scope = string_field(payload, "scope");
        let reason = string_field(payload, "reason");
        if scope.as_deref() == Some("workspace") && reason.as_deref() == Some("file_summary_rewind")
        {
            let Some(target_message_id) = non_empty_str(payload.get("targetMessageId")) else {
                return Vec::new();
            };
            let Some(target_row_id) = self.row_id_for_message_id(&target_message_id) else {
                return Vec::new();
            };
            let Some(target_row) = self.find_row(target_row_id) else {
                return Vec::new();
            };
            let turn_id = target_row.turn_id().to_string();
            let Some(header_row_id) = self.turn_header_row_id_by_turn_id.get(&turn_id).copied()
            else {
                return Vec::new();
            };
            let Some(ConversationRow::TurnHeader(mut header)) =
                self.find_row(header_row_id).cloned()
            else {
                return Vec::new();
            };
            let Some(mut file_changes) = header.file_changes.clone() else {
                return Vec::new();
            };
            file_changes.state = Some(FileChangesState::Reverted);
            header.file_changes = Some(file_changes);
            return vec![ConversationDelta::RowUpserted {
                row: ConversationRow::TurnHeader(header),
            }];
        }
        let applied = (payload.get("branchGeneration").is_some()
            && payload.get("branchCutAfterMessageId").is_some())
            || payload.get("createdMessageId").is_some();
        if !matches!(scope.as_deref(), Some("conversation") | Some("both")) || !applied {
            return Vec::new();
        }
        let Some(target_message_id) = non_empty_str(payload.get("targetMessageId")) else {
            return Vec::new();
        };
        let Some(target_row_id) = self.row_id_for_message_id(&target_message_id) else {
            return Vec::new();
        };
        let Some(target_row) = self.find_row(target_row_id) else {
            return Vec::new();
        };
        let turn_id = target_row.turn_id().to_string();
        let turn_header_row_id = self
            .turn_header_row_id_by_turn_id
            .get(&turn_id)
            .copied()
            .unwrap_or(target_row_id);
        let from_row_id = turn_header_row_id.min(target_row_id);
        self.message_id_by_row_id
            .retain(|row_id, _| *row_id < from_row_id);
        let rewound_hooks: Vec<String> = self
            .hook_row_id_by_invocation_id
            .iter()
            .filter(|(_, row_id)| **row_id >= from_row_id)
            .map(|(invocation_id, _)| invocation_id.clone())
            .collect();
        for invocation_id in rewound_hooks {
            self.hook_row_id_by_invocation_id.remove(&invocation_id);
            self.rewound_hook_invocation_ids.insert(invocation_id);
        }
        vec![ConversationDelta::RowRemoved { from_row_id }]
    }

    fn row_id_for_message_id(&self, message_id: &str) -> Option<i64> {
        self.message_id_by_row_id
            .iter()
            .find(|(_, candidate)| candidate.as_str() == message_id)
            .map(|(row_id, _)| *row_id)
    }

    /// product-projection.ts:3937 `onStreamingToolIdentity` — completes a deferred tool
    /// row's identity from the closed streaming ledger without resetting its state/error.
    fn on_streaming_tool_identity(&mut self, event: &SessionEvent) -> Vec<ConversationDelta> {
        let payload = &event.payload;
        if string_field(payload, "source").as_deref() == Some("subagent") {
            return Vec::new();
        }
        if !self.accepts_active_model_event(event) {
            return Vec::new();
        }
        if string_field(payload, "status").as_deref() != Some("tool_call_closed") {
            return Vec::new();
        }
        let Some(input) = payload.get("input") else {
            return Vec::new();
        };
        let Some(tool_name) = string_field(payload, "toolName") else {
            return Vec::new();
        };
        if tool_name == DEFERRED_TOOL_CALL_NAME || tool_name.trim().is_empty() {
            return Vec::new();
        }
        let tool_call_id = string_field(payload, "toolCallId").unwrap_or_default();
        if tool_call_id.is_empty() {
            return Vec::new();
        }
        let Some(row) = self.find_tool_row(&tool_call_id).cloned() else {
            return Vec::new();
        };
        if row.tool_name != DEFERRED_TOOL_CALL_NAME {
            return Vec::new();
        }
        let mut next = row;
        next.tool_name = tool_name;
        next.input = Some(input.clone());
        next.input_text = stringify_tool_input(input);
        vec![ConversationDelta::RowUpserted {
            row: ConversationRow::ToolCall(next),
        }]
    }

    /// product-projection.ts:2419 `onHookRunLifecycle` — one state machine for all five
    /// hook lifecycle events, with session-start invocations staged until a real turn.
    fn on_hook_run_lifecycle(&mut self, event: &SessionEvent) -> Vec<ConversationDelta> {
        let Some(payload) = parse_hook_run_lifecycle_payload(&event.payload) else {
            return Vec::new();
        };
        let hook_invocation_id = payload.hook_invocation_id.clone();
        if self
            .rewound_hook_invocation_ids
            .contains(&hook_invocation_id)
        {
            return Vec::new();
        }
        let existing = self
            .hook_row_id_by_invocation_id
            .get(&hook_invocation_id)
            .copied()
            .and_then(|row_id| match self.find_row(row_id) {
                Some(ConversationRow::HookInvocation(row)) => Some(row.clone()),
                _ => None,
            });
        let pending = self
            .pending_session_hook_invocations
            .get(&hook_invocation_id)
            .cloned();
        let previous_executions: Vec<HookExecutionProjection> = existing
            .as_ref()
            .map(|row| row.executions.clone())
            .or_else(|| {
                pending
                    .as_ref()
                    .map(|entry| entry.content.executions.clone())
            })
            .unwrap_or_default();
        let previous_execution = previous_executions
            .iter()
            .find(|execution| execution.hook_run_id == payload.hook_run_id)
            .cloned();
        if previous_execution.is_none() {
            let descriptor_ok = payload.descriptor.as_ref().is_some_and(|descriptor| {
                descriptor.client_visible && descriptor.source_kind.is_some()
            });
            if !descriptor_ok {
                return Vec::new();
            }
        }
        let state = hook_execution_state(&event.event_type);
        let started_at = payload
            .started_at
            .map(|value| value as i64)
            .or_else(|| {
                previous_execution
                    .as_ref()
                    .map(|execution| execution.started_at)
            })
            .unwrap_or(event.timestamp);
        let ended_at = if state == HookRunState::Running {
            None
        } else {
            Some(event.timestamp)
        };
        let duration_ms = payload
            .duration_ms
            .map(|value| value.max(0.0))
            .or_else(|| ended_at.map(|end| (end - started_at).max(0) as f64));
        let outcome = payload.outcome.or(match event.event_type.as_str() {
            "hook_run_completed" => Some(HookOutcome::Success),
            "hook_run_blocked" => Some(HookOutcome::Blocked),
            "hook_run_failed" => Some(HookOutcome::Failed),
            _ => None,
        });
        let did_execute = previous_execution
            .as_ref()
            .is_some_and(|execution| execution.did_execute)
            || event.event_type == "hook_run_started";
        let source_kind = previous_execution
            .as_ref()
            .map(|execution| execution.source_kind)
            .or_else(|| {
                payload
                    .descriptor
                    .as_ref()
                    .and_then(|descriptor| descriptor.source_kind)
            });
        let Some(source_kind) = source_kind else {
            return Vec::new();
        };
        let block_reason = payload.block_reason.clone().or_else(|| {
            previous_execution
                .as_ref()
                .and_then(|execution| execution.block_reason.clone())
        });
        let display_name = previous_execution
            .as_ref()
            .map(|execution| execution.display_name.clone())
            .unwrap_or_else(|| match &payload.descriptor {
                Some(descriptor) => hook_execution_display_name(descriptor, payload.hook_index),
                None => format!("Hook #{}", payload.hook_index + 1),
            });
        let plugin_name = previous_execution
            .as_ref()
            .and_then(|execution| execution.plugin_name.clone())
            .or_else(|| {
                payload
                    .descriptor
                    .as_ref()
                    .and_then(|descriptor| descriptor.plugin_name.clone())
            });
        let tool_name = payload.tool_name.clone().or_else(|| {
            previous_execution
                .as_ref()
                .and_then(|execution| execution.tool_name.clone())
        });
        let execution = HookExecutionProjection {
            hook_run_id: payload.hook_run_id.clone(),
            hook_index: payload.hook_index,
            did_execute,
            state,
            outcome,
            block_reason: block_reason.clone(),
            started_at,
            ended_at,
            duration_ms,
            display_name,
            source_kind,
            plugin_name,
            tool_name,
        };
        let mut executions = previous_executions;
        if let Some(index) = executions
            .iter()
            .position(|candidate| candidate.hook_run_id == execution.hook_run_id)
        {
            executions[index] = execution;
        } else {
            executions.push(execution);
        }
        executions.sort_by_key(|candidate| candidate.hook_index);
        let row_state = if executions.len() < payload.hook_count as usize
            || executions
                .iter()
                .any(|candidate| candidate.state == HookRunState::Running)
        {
            HookRunState::Running
        } else if executions
            .iter()
            .any(|candidate| candidate.state == HookRunState::Failed)
        {
            HookRunState::Failed
        } else {
            HookRunState::Completed
        };
        let invocation_started_at = executions
            .iter()
            .map(|candidate| candidate.started_at)
            .min()
            .unwrap_or(event.timestamp);
        let invocation_ended_at = if row_state == HookRunState::Running {
            None
        } else {
            executions
                .iter()
                .map(|candidate| candidate.ended_at.unwrap_or(candidate.started_at))
                .max()
        };
        let content = HookInvocationContent {
            hook_event_name: payload.hook_event_name,
            hook_count: payload.hook_count,
            state: row_state,
            started_at: invocation_started_at,
            ended_at: invocation_ended_at,
            duration_ms: invocation_ended_at.map(|end| (end - invocation_started_at).max(0) as f64),
            lane: hook_invocation_lane(payload.hook_event_name),
            anchor_tool_call_id: payload.tool_call_id.clone(),
            executions,
        };
        if let Some(existing) = existing {
            let row = hook_invocation_row(hook_invocation_id, existing.base.clone(), &content);
            let mut deltas = vec![ConversationDelta::RowUpserted {
                row: ConversationRow::HookInvocation(row),
            }];
            if let Some(block) =
                self.hook_block_error_delta(event, &payload, did_execute, block_reason.as_deref())
            {
                deltas.push(block);
            }
            return deltas;
        }
        if pending.is_some()
            || event.turn_id.is_none()
            || (payload.hook_event_name == HookEventName::SessionStart
                && (self.current_turn_id.is_none() || self.current_turn_started_model_only))
        {
            let first_event = pending
                .map(|entry| entry.first_event)
                .unwrap_or_else(|| event.clone());
            self.pending_session_hook_invocations.insert(
                hook_invocation_id,
                PendingSessionHookInvocation {
                    first_event,
                    content,
                },
            );
            return Vec::new();
        }
        let turn_id = self.turn_id_of(event);
        let base = self.row_base(event, &turn_id, Some(&hook_invocation_id));
        let row_id = base.row_id;
        let row = hook_invocation_row(hook_invocation_id.clone(), base, &content);
        self.hook_row_id_by_invocation_id
            .insert(hook_invocation_id, row_id);
        let mut deltas = vec![ConversationDelta::RowAppended {
            row: ConversationRow::HookInvocation(row),
        }];
        if let Some(block) =
            self.hook_block_error_delta(event, &payload, did_execute, block_reason.as_deref())
        {
            deltas.push(block);
        }
        deltas
    }

    /// product-projection.ts:2574 `hookBlockErrorDelta` — a UserPromptSubmit block that
    /// actually executed is the current input's visible error, not a task failure.
    fn hook_block_error_delta(
        &self,
        event: &SessionEvent,
        payload: &HookRunLifecyclePayload,
        did_execute: bool,
        block_reason: Option<&str>,
    ) -> Option<ConversationDelta> {
        if event.event_type != "hook_run_blocked"
            || payload.hook_event_name != HookEventName::UserPromptSubmit
            || !did_execute
        {
            return None;
        }
        let block_reason = block_reason?;
        let diagnostic = [
            payload.stderr_preview.as_deref(),
            payload.error_message.as_deref(),
            payload.stdout_preview.as_deref(),
        ]
        .into_iter()
        .flatten()
        .map(str::trim)
        .find(|value| !value.is_empty() && *value != block_reason);
        let display_reason = diagnostic.unwrap_or(block_reason);
        let message = if display_reason == USER_PROMPT_HOOK_BLOCK_ERROR_TYPE {
            USER_PROMPT_HOOK_BLOCK_ERROR_TYPE.to_string()
        } else {
            format!("{USER_PROMPT_HOOK_BLOCK_ERROR_TYPE}: {display_reason}")
        };
        let detail = match diagnostic {
            Some(diagnostic) => {
                format!("Hook block reason: {block_reason}\nHook error: {diagnostic}")
            }
            None => format!("Hook block reason: {block_reason}"),
        };
        let mut control = self.snapshot.control.clone();
        control.last_error = Some(SessionErrorInfo {
            code: "fault.runtime.hookBlocked".to_string(),
            message,
            recoverable: false,
            at: event.timestamp,
            source: ErrorSource::Runtime,
            trace_id: if event.trace_id.is_empty() {
                None
            } else {
                Some(event.trace_id.clone())
            },
            detail: Some(detail),
            underlying_error_message: None,
            underlying_error_detail: None,
            attribution: Some(ErrorAttribution {
                source: Some(ErrorSource::Runtime),
                reason: Some("hook_blocked".to_string()),
                error_phase: None,
                exception_kind: None,
                provider_id: None,
                model_id: None,
                provider_kind: None,
                transport: None,
                status_code: None,
                provider_error_code: None,
                retryable: None,
                highspeed_card_id: None,
                highspeed_fallback_unavailable: None,
            }),
        });
        Some(state_patch(StatePatch {
            control: Some(control),
            ..StatePatch::default()
        }))
    }

    /// product-projection.ts:2620 `flushPendingSessionHookInvocations`.
    fn flush_pending_session_hook_invocations(&mut self, turn_id: &str) -> Vec<ConversationDelta> {
        if self.pending_session_hook_invocations.is_empty() {
            return Vec::new();
        }
        let mut pending: Vec<(String, PendingSessionHookInvocation)> =
            self.pending_session_hook_invocations.drain().collect();
        // Upstream stores pending invocations in an insertion-ordered Map; event
        // sequences are strictly increasing, so sorting by them restores that order.
        pending.sort_by(|left, right| {
            left.1
                .first_event
                .sequence_number
                .cmp(&right.1.first_event.sequence_number)
                .then_with(|| left.0.cmp(&right.0))
        });
        let mut deltas = Vec::new();
        for (hook_invocation_id, entry) in pending {
            let base = self.row_base(&entry.first_event, turn_id, Some(&hook_invocation_id));
            let row_id = base.row_id;
            let row = hook_invocation_row(hook_invocation_id.clone(), base, &entry.content);
            self.hook_row_id_by_invocation_id
                .insert(hook_invocation_id, row_id);
            deltas.push(ConversationDelta::RowAppended {
                row: ConversationRow::HookInvocation(row),
            });
        }
        deltas
    }

    /// product-projection.ts:5904 `onDynamicWorkflowRunProgress` — reduce the engine event
    /// into the workflowRuns state key, diff the prior/next states into key-level deltas,
    /// and track per-run outcome watermarks.
    fn on_dynamic_workflow_run_progress(&mut self, event: &SessionEvent) -> Vec<ConversationDelta> {
        let payload = &event.payload;
        let synthetic = bool_field(payload, "syntheticSettlement") == Some(true);
        let envelope = workflow_runs_reducer::WorkflowProgressEnvelope {
            run_id: string_field(payload, "runId"),
            tool_call_id: string_field(payload, "toolCallId"),
            sequence: number_field(payload, "sequence"),
            event_type: string_field(payload, "eventType"),
            payload: payload
                .get("payload")
                .filter(|value| value.is_object())
                .cloned(),
            actor_session_id: string_field(payload, "actorSessionId"),
        };
        let sequence = envelope
            .sequence
            .map(|value| if value.is_finite() { value as i64 } else { 0 })
            .unwrap_or(0);
        let known = envelope
            .run_id
            .as_ref()
            .and_then(|run_id| self.workflow_outcome_by_run_id.get(run_id))
            .cloned();
        if let Some(replayed_sequence) =
            known.as_ref().and_then(|outcome| outcome.replayed_sequence)
        {
            let replayed = if synthetic {
                sequence < replayed_sequence
            } else {
                sequence <= replayed_sequence
            };
            if replayed {
                return Vec::new();
            }
        }
        let prior = self.snapshot.workflow_runs.clone();
        let Some(next_state) =
            workflow_runs_reducer::reduce_workflow_runs_state(prior.as_ref(), &envelope)
        else {
            return Vec::new();
        };
        let mut deltas =
            workflow_runs_reducer::diff_workflow_runs_state(prior.as_ref(), &next_state);
        let dismissed = self.snapshot.activity_summary_dismissed.clone();
        let run = envelope
            .run_id
            .as_ref()
            .and_then(|run_id| next_state.runs.iter().find(|run| &run.run_id == run_id))
            .cloned();
        if let Some(run) = &run {
            let advances_outcome = match &known {
                None => true,
                Some(outcome) => {
                    sequence > outcome.sequence || (synthetic && sequence == outcome.sequence)
                }
            };
            let lifecycle_event = matches!(
                envelope.event_type.as_deref(),
                Some("run-started") | Some("run-settled")
            );
            let status = if advances_outcome && (known.is_none() || lifecycle_event) {
                run.status
            } else {
                known
                    .as_ref()
                    .map(|outcome| outcome.status)
                    .unwrap_or(run.status)
            };
            let outcome = WorkflowOutcome {
                status,
                sequence: if synthetic {
                    known.as_ref().map(|known| known.sequence).unwrap_or(-1)
                } else {
                    known
                        .as_ref()
                        .map(|known| known.sequence)
                        .unwrap_or(-1)
                        .max(sequence)
                },
                replayed_sequence: if synthetic {
                    known.as_ref().and_then(|known| known.replayed_sequence)
                } else {
                    Some(sequence)
                },
            };
            self.workflow_outcome_by_run_id
                .insert(run.run_id.clone(), outcome);
            for actor in &run.actors {
                if let Some(session_id) = &actor.session_id {
                    self.mark_workflow_child(session_id);
                }
            }
            if let Some(actor_session_id) = &envelope.actor_session_id {
                self.mark_workflow_child(actor_session_id);
            }
            if matches!(
                run.status,
                WorkflowRunStatus::Running | WorkflowRunStatus::Pending
            ) {
                if let Some(dismissed) = &dismissed {
                    if dismissed
                        .workflow_run_ids
                        .iter()
                        .any(|id| id == &run.run_id)
                    {
                        let mut next = dismissed.clone();
                        next.workflow_run_ids.retain(|id| id != &run.run_id);
                        deltas.push(state_patch(StatePatch {
                            activity_summary_dismissed: Some(next),
                            ..StatePatch::default()
                        }));
                    }
                }
            }
        }
        deltas
    }

    fn mark_workflow_child(&mut self, child_id: &str) {
        if self.workflow_child_session_ids.contains(child_id) {
            return;
        }
        self.workflow_child_session_ids.insert(child_id.to_string());
    }

    fn on_permission_requested(&mut self, event: &SessionEvent) -> Vec<ConversationDelta> {
        let payload = &event.payload;
        let tool_call_id = string_field(payload, "toolCallId").unwrap_or_default();
        let tool_name = string_field(payload, "toolName").unwrap_or_default();
        let request_id = string_field(payload, "requestId");
        let interaction_id = request_id.unwrap_or_else(|| format!("perm-{tool_call_id}"));
        let anchor_row_id = self.tool_row_by_call_id.get(&tool_call_id).copied();
        let reason = string_field(payload, "reason").unwrap_or_default();
        let input = payload.get("input").cloned();
        let origin = payload
            .get("origin")
            .cloned()
            .and_then(|value| serde_json::from_value(value).ok());
        let interaction = if tool_name == "AskUserQuestion" {
            let questions: Option<Vec<crate::snapshot::UserInputQuestionPayload>> = input
                .as_ref()
                .and_then(|input| input.get("questions"))
                .cloned()
                .and_then(|value| serde_json::from_value(value).ok());
            PendingInteraction {
                interaction_id: interaction_id.clone(),
                kind: InteractionKind::UserInput,
                anchor_row_id,
                created_at: event.timestamp,
                auto_resolution: None,
                payload: crate::snapshot::InteractionPayload::UserInput(UserInputRequestPayload {
                    kind: UserInputPayloadKind::UserInput,
                    prompt: reason,
                    free_text: true,
                    options: None,
                    sensitive: None,
                    tool_name: Some(tool_name.clone()),
                    tool_call_id: Some(tool_call_id.clone()),
                    trace_id: if event.trace_id.is_empty() {
                        None
                    } else {
                        Some(event.trace_id.clone())
                    },
                    input: input.clone(),
                    schema: Some(serde_json::json!({ "toolName": tool_name })),
                    questions,
                    current_question_index: None,
                    answer_drafts: None,
                    origin,
                }),
            }
        } else {
            PendingInteraction {
                interaction_id: interaction_id.clone(),
                kind: InteractionKind::Permission,
                anchor_row_id,
                created_at: event.timestamp,
                auto_resolution: None,
                payload: crate::snapshot::InteractionPayload::Permission(
                    PermissionRequestPayload {
                        kind: PermissionPayloadKind::Permission,
                        tool_call_id: tool_call_id.clone(),
                        tool_name,
                        summary: reason,
                        detail: input.unwrap_or(Value::Null),
                        free_text: None,
                        origin,
                        display: field(payload, "display").cloned(),
                        mode_switch: None,
                        full_access_option: None,
                        options: vec![
                            PermissionOption {
                                option_id: "allow".to_string(),
                                label: "Allow".to_string(),
                                kind: PermissionOptionKind::AllowOnce,
                                response: None,
                            },
                            PermissionOption {
                                option_id: "deny".to_string(),
                                label: "Deny".to_string(),
                                kind: PermissionOptionKind::Deny,
                                response: None,
                            },
                        ],
                    },
                ),
            }
        };
        let mut deltas = Vec::new();
        if let Some(tool) = self.find_tool_row(&tool_call_id).cloned() {
            let mut next = tool;
            next.status = ToolCallStatus::PendingApproval;
            next.approval_interaction_id = Some(interaction_id);
            deltas.push(ConversationDelta::RowUpserted {
                row: ConversationRow::ToolCall(next),
            });
        }
        let mut pending = self.snapshot.pending_interactions.clone();
        pending.push(interaction);
        deltas.push(state_patch(StatePatch {
            pending_interactions: Some(pending),
            ..StatePatch::default()
        }));
        deltas
    }

    fn on_permission_resolved(&mut self, event: &SessionEvent) -> Vec<ConversationDelta> {
        let payload = &event.payload;
        let tool_call_id = string_field(payload, "toolCallId").unwrap_or_default();
        let decision = string_field(payload, "decision");
        // Fail-closed: `escalate` is not an allow decision — the agent runtime
        // treats it as denied, so the projected tool row must not resume.
        let cancel = event.event_type == "permission_denied"
            || matches!(decision.as_deref(), Some("deny") | Some("escalate"));
        let interaction_id = self
            .find_tool_row(&tool_call_id)
            .and_then(|row| row.approval_interaction_id.clone())
            .unwrap_or_else(|| format!("perm-{tool_call_id}"));
        let mut deltas = Vec::new();
        let pending: Vec<PendingInteraction> = self
            .snapshot
            .pending_interactions
            .iter()
            .filter(|interaction| {
                if interaction.interaction_id == interaction_id {
                    return false;
                }
                let same_tool = !tool_call_id.is_empty()
                    && interaction_is_tool_scoped(interaction)
                    && interaction_tool_call_id(interaction) == Some(tool_call_id.as_str());
                !same_tool
            })
            .cloned()
            .collect();
        if pending.len() != self.snapshot.pending_interactions.len() {
            deltas.push(state_patch(StatePatch {
                pending_interactions: Some(pending),
                ..StatePatch::default()
            }));
        }
        if let Some(tool) = self.find_tool_row(&tool_call_id).cloned() {
            let mut next = tool;
            next.approval_interaction_id = None;
            next.status = if cancel {
                ToolCallStatus::Cancelled
            } else {
                ToolCallStatus::Running
            };
            if cancel {
                next.ended_at = Some(event.timestamp);
            }
            deltas.push(ConversationDelta::RowUpserted {
                row: ConversationRow::ToolCall(next),
            });
        }
        deltas
    }

    fn queue_patch(&self, queue: QueueState) -> ConversationDelta {
        state_patch(StatePatch {
            queue: Some(queue),
            ..StatePatch::default()
        })
    }

    fn on_turn_steer_queued(&mut self, event: &SessionEvent) -> Vec<ConversationDelta> {
        let payload = &event.payload;
        let pending_input_id = string_field(payload, "pendingInputId")
            .unwrap_or_else(|| format!("queue-{}", event.sequence_number));
        let intent = payload.get("intent").cloned().unwrap_or(Value::Null);
        let text = string_field(payload, "input")
            .or_else(|| str_at(&intent, "text"))
            .unwrap_or_default();
        let kind = match str_at(&intent, "kind").as_deref() {
            Some("sendGoalCommand") => InputIntentKind::SendGoalCommand,
            Some("compact") => InputIntentKind::Compact,
            _ => InputIntentKind::SendText,
        };
        let requested = match string_field(payload, "delivery").as_deref() {
            Some("guide") => InputRequestedDelivery::Guide,
            Some("startNow") => InputRequestedDelivery::StartNow,
            Some("queue") => InputRequestedDelivery::Queue,
            _ => match str_at(&intent, "delivery").and_then(|delivery| {
                serde_json::from_value::<InputRequestedDelivery>(Value::String(delivery)).ok()
            }) {
                Some(value) => value,
                None => InputRequestedDelivery::Auto,
            },
        };
        let admitted = match requested {
            InputRequestedDelivery::Guide => InputAdmittedDelivery::Guide,
            _ => InputAdmittedDelivery::Queue,
        };
        let admission_seq = self.alloc_admission_seq();
        let queue_position = self.snapshot.queue.items.len() as i64;
        let source_command_id = intent
            .get("provenance")
            .and_then(|provenance| str_at(provenance, "sourceCommandId"))
            .or_else(|| str_at(&intent, "sourceCommandId"))
            .unwrap_or_else(|| pending_input_id.clone());
        let client_id = str_at(&intent, "clientId").unwrap_or_default();
        let attachments = intent
            .get("attachments")
            .cloned()
            .and_then(|value| serde_json::from_value(value).ok())
            .unwrap_or_default();
        let item = QueueItem {
            input_origin: intent
                .get("inputOrigin")
                .cloned()
                .and_then(|value| serde_json::from_value(value).ok()),
            bot_group_source: None,
            conversation_quotes: intent
                .get("conversationQuotes")
                .cloned()
                .and_then(|value| serde_json::from_value(value).ok()),
            source_command_id,
            queue_item_id: pending_input_id,
            client_id,
            kind,
            text,
            attachments,
            model_selection: intent
                .get("modelSelection")
                .cloned()
                .and_then(|value| serde_json::from_value(value).ok()),
            mode: intent
                .get("mode")
                .cloned()
                .and_then(|value| serde_json::from_value(value).ok()),
            plan_enabled: intent.get("planEnabled").and_then(Value::as_bool),
            gen_ui_context: None,
            shared_context_refs: None,
            delivery: ConversationInputDelivery {
                requested,
                admitted,
                fallback_reason_code: None,
            },
            order: ConversationInputOrder {
                admission_seq,
                queue_position: Some(queue_position),
            },
            steer: ConversationInputSteer {
                state: SteerState::NotRequested,
                reason_code: None,
            },
            dispatch: QueueItemDispatch {
                state: QueueDispatchState::Queued,
                reservation_id: None,
            },
            admitted_at: event.timestamp,
            highspeed: None,
            provenance: intent
                .get("provenance")
                .cloned()
                .and_then(|value| serde_json::from_value(value).ok()),
            source: intent
                .get("source")
                .cloned()
                .and_then(|value| serde_json::from_value(value).ok()),
            automation_id: string_field(payload, "automationId"),
            tool_disallowlist: payload
                .get("toolDisallowlist")
                .and_then(Value::as_array)
                .map(|items| {
                    items
                        .iter()
                        .filter_map(Value::as_str)
                        .map(str::to_string)
                        .collect()
                }),
            edit_lock: None,
        };
        let mut queue = self.snapshot.queue.clone();
        let new_queue_item_id = item.queue_item_id.clone();
        if !queue
            .items
            .iter()
            .any(|existing| existing.queue_item_id == new_queue_item_id)
        {
            queue.items.push(item);
        }
        vec![self.queue_patch(queue)]
    }

    fn on_turn_steer_discarded(&mut self, event: &SessionEvent) -> Vec<ConversationDelta> {
        let payload = &event.payload;
        let ids: Vec<String> = payload
            .get("pendingInputIds")
            .and_then(Value::as_array)
            .map(|ids| {
                ids.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect()
            })
            .or_else(|| string_field(payload, "pendingInputId").map(|id| vec![id]))
            .unwrap_or_default();
        let mut queue = self.snapshot.queue.clone();
        let before = queue.items.len();
        queue
            .items
            .retain(|item| !ids.contains(&item.queue_item_id));
        if queue.items.len() == before {
            return Vec::new();
        }
        vec![self.queue_patch(queue)]
    }

    fn on_turn_steer_drained(&mut self, event: &SessionEvent) -> Vec<ConversationDelta> {
        self.on_turn_steer_discarded(event)
    }

    fn on_turn_steer_reordered(&mut self, event: &SessionEvent) -> Vec<ConversationDelta> {
        let Some(order) = event
            .payload
            .get("orderedPendingInputIds")
            .and_then(Value::as_array)
        else {
            return Vec::new();
        };
        let ordered: Vec<String> = order
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_string)
            .collect();
        let mut queue = self.snapshot.queue.clone();
        let mut next = Vec::with_capacity(queue.items.len());
        for id in &ordered {
            if let Some(index) = queue
                .items
                .iter()
                .position(|item| &item.queue_item_id == id)
            {
                let mut item = queue.items.remove(index);
                item.order.queue_position = Some(next.len() as i64);
                next.push(item);
            }
        }
        for mut item in queue.items {
            item.order.queue_position = Some(next.len() as i64);
            next.push(item);
        }
        queue.items = next;
        vec![self.queue_patch(queue)]
    }

    fn on_turn_steer_edit_lock_changed(&mut self, event: &SessionEvent) -> Vec<ConversationDelta> {
        let payload = &event.payload;
        let Some(pending_input_id) = string_field(payload, "pendingInputId") else {
            return Vec::new();
        };
        let edit_lock = payload
            .get("editLock")
            .filter(|value| !value.is_null())
            .cloned();
        let mut queue = self.snapshot.queue.clone();
        let Some(item) = queue
            .items
            .iter_mut()
            .find(|item| item.queue_item_id == pending_input_id)
        else {
            return Vec::new();
        };
        let next = edit_lock.map(|lock| crate::snapshot::QueueItemEditLock {
            editor_id: str_at(&lock, "editorId").unwrap_or_default(),
            client_id: str_at(&lock, "clientId").unwrap_or_default(),
            input_origin: lock
                .get("inputOrigin")
                .cloned()
                .and_then(|value| serde_json::from_value(value).ok()),
        });
        if item.edit_lock == next {
            return Vec::new();
        }
        item.edit_lock = next;
        vec![self.queue_patch(queue)]
    }

    fn on_turn_steer_dispatch_changed(&mut self, event: &SessionEvent) -> Vec<ConversationDelta> {
        let payload = &event.payload;
        let Some(pending_input_id) = string_field(payload, "pendingInputId") else {
            return Vec::new();
        };
        let state = match string_field(payload, "state").as_deref() {
            Some("reserved") => QueueDispatchState::Reserved,
            Some("promoting") => QueueDispatchState::Promoting,
            _ => QueueDispatchState::Queued,
        };
        let reservation_id = string_field(payload, "reservationId");
        let mut queue = self.snapshot.queue.clone();
        let Some(item) = queue
            .items
            .iter_mut()
            .find(|item| item.queue_item_id == pending_input_id)
        else {
            return Vec::new();
        };
        if item.dispatch.state == state && item.dispatch.reservation_id == reservation_id {
            return Vec::new();
        }
        item.dispatch = QueueItemDispatch {
            state,
            reservation_id,
        };
        vec![self.queue_patch(queue)]
    }

    fn on_queue_auto_drain_changed(&mut self, event: &SessionEvent) -> Vec<ConversationDelta> {
        let auto_drain = bool_field(&event.payload, "autoDrain").unwrap_or(true);
        if self.snapshot.queue.auto_drain == auto_drain
            && (auto_drain || self.snapshot.queue.pause_reason == Some(QueuePauseReason::Manual))
        {
            return Vec::new();
        }
        let mut queue = self.snapshot.queue.clone();
        queue.auto_drain = auto_drain;
        queue.pause_reason = if auto_drain {
            None
        } else {
            Some(QueuePauseReason::Manual)
        };
        vec![self.queue_patch(queue)]
    }

    fn on_followup_mode_changed(&mut self, event: &SessionEvent) -> Vec<ConversationDelta> {
        let mode = match string_field(&event.payload, "mode").as_deref() {
            Some("guide") => crate::model::FollowupMode::Guide,
            _ => crate::model::FollowupMode::Queue,
        };
        if self.snapshot.config.followup_mode == mode {
            return Vec::new();
        }
        let mut config = self.snapshot.config.clone();
        config.followup_mode = mode;
        vec![state_patch(StatePatch {
            config: Some(config),
            ..StatePatch::default()
        })]
    }

    fn subagent_projection_with(
        &self,
        update: impl FnOnce(&mut SubagentProjectionState),
    ) -> SubagentProjectionState {
        let mut projection = self
            .snapshot
            .subagents
            .clone()
            .unwrap_or_else(SubagentProjectionState::empty);
        update(&mut projection);
        projection.revision += 1;
        projection
    }

    fn on_subagent_spawned(&mut self, event: &SessionEvent) -> Vec<ConversationDelta> {
        let payload = &event.payload;
        let agent_id = string_field(payload, "agentId")
            .or_else(|| string_field(payload, "taskId"))
            .unwrap_or_else(|| format!("subagent-{}", event.sequence_number));
        let child_session_id = string_field(payload, "childSessionId");
        let task_id = string_field(payload, "taskId");
        let execution_id = string_field(payload, "executionId");
        let parent_tool_call_id = string_field(payload, "parentToolCallId");
        let description = string_field(payload, "description")
            .or_else(|| string_field(payload, "prompt"))
            .or_else(|| string_field(payload, "summaryText"))
            .unwrap_or_default();
        let agent_type =
            string_field(payload, "agentType").unwrap_or_else(|| "subagent".to_string());
        let background = bool_field(payload, "background") == Some(true);
        let mut deltas = Vec::new();
        if let Some(existing_id) = self.subagent_row_by_agent_id.get(&agent_id).copied() {
            if let Some(ConversationRow::Subagent(existing)) = self.find_row(existing_id).cloned() {
                if existing.status == SubagentStatus::Running
                    && existing.child_session_id == child_session_id
                {
                    return deltas;
                }
                let mut row = existing;
                row.status = SubagentStatus::Running;
                if !description.is_empty() {
                    row.summary_text = description.clone();
                }
                if row.parent_tool_call_id.is_none() && parent_tool_call_id.is_some() {
                    row.parent_tool_call_id = parent_tool_call_id.clone();
                }
                if child_session_id.is_some() {
                    row.child_session_id = child_session_id.clone();
                }
                if background {
                    row.backgrounded = Some(true);
                    row.work_id = Some(agent_id.clone());
                }
                row.started_at = Some(event.timestamp);
                row.ended_at = None;
                deltas.push(ConversationDelta::RowUpserted {
                    row: ConversationRow::Subagent(row),
                });
            }
        } else {
            let turn_id = self.turn_id_of(event);
            let base = self.row_base(event, &turn_id, Some(&agent_id));
            let row_id = base.row_id;
            let row = SubagentRow {
                base,
                parent_tool_call_id: parent_tool_call_id.clone(),
                subagent_type: agent_type.clone(),
                status: SubagentStatus::Running,
                summary_text: description.clone(),
                child_session_id: child_session_id.clone(),
                backgrounded: if background { Some(true) } else { None },
                work_id: if background {
                    Some(agent_id.clone())
                } else {
                    None
                },
                started_at: Some(event.timestamp),
                ended_at: None,
            };
            self.subagent_row_by_agent_id
                .insert(agent_id.clone(), row_id);
            deltas.push(ConversationDelta::RowAppended {
                row: ConversationRow::Subagent(row),
            });
        }
        let projection = self.subagent_projection_with(|projection| {
            if let Some(child) = &child_session_id {
                if !projection.child_session_ids.contains(child) {
                    projection.child_session_ids.push(child.clone());
                }
                projection
                    .running
                    .retain(|entry| &entry.child_session_id != child);
                projection.running.push(RunningSubagentSummary {
                    child_session_id: child.clone(),
                    agent_id: Some(agent_id.clone()),
                    tool_call_id: parent_tool_call_id.clone(),
                    subagent_type: agent_type.clone(),
                    title: description.clone(),
                    summary: if description.is_empty() {
                        None
                    } else {
                        Some(description.clone())
                    },
                    status: RunningSubagentStatus::Running,
                    parked: None,
                    stop_control: if task_id.is_some() && execution_id.is_some() {
                        Some(crate::snapshot::SubagentStopControl {
                            task_id: task_id.clone().unwrap_or_default(),
                            execution_id: execution_id.clone().unwrap_or_default(),
                        })
                    } else {
                        None
                    },
                    started_at: Some(event.timestamp),
                });
            }
        });
        deltas.push(state_patch(StatePatch {
            subagents: Some(projection),
            ..StatePatch::default()
        }));
        deltas
    }

    fn on_subagent_stopped(&mut self, event: &SessionEvent) -> Vec<ConversationDelta> {
        let payload = &event.payload;
        let agent_id = string_field(payload, "agentId")
            .or_else(|| string_field(payload, "taskId"))
            .or_else(|| string_field(payload, "childSessionId"));
        let child_session_id = string_field(payload, "childSessionId");
        let status = match string_field(payload, "status").as_deref() {
            Some("completed") | Some("success") => SubagentStatus::Success,
            Some("killed") | Some("cancelled") => SubagentStatus::Cancelled,
            _ => SubagentStatus::Failed,
        };
        let ended = match status {
            SubagentStatus::Success => EndedSubagentStatus::Success,
            SubagentStatus::Cancelled => EndedSubagentStatus::Cancelled,
            _ => EndedSubagentStatus::Failed,
        };
        let mut deltas = Vec::new();
        'outer: for row in &self.snapshot.rows.window {
            if let ConversationRow::Subagent(subagent) = row {
                let matches_agent = agent_id
                    .as_ref()
                    .map(|id| subagent.base.entity_id.as_deref() == Some(id.as_str()))
                    .unwrap_or(false);
                let matches_child = child_session_id
                    .as_ref()
                    .map(|id| subagent.child_session_id.as_deref() == Some(id.as_str()))
                    .unwrap_or(false);
                if matches_agent || matches_child {
                    let mut next = subagent.clone();
                    next.status = status;
                    next.ended_at = Some(event.timestamp);
                    deltas.push(ConversationDelta::RowUpserted {
                        row: ConversationRow::Subagent(next),
                    });
                    break 'outer;
                }
            }
        }
        let summary = string_field(payload, "summary");
        let projection = self.subagent_projection_with(|projection| {
            let target_child = child_session_id.clone().or_else(|| {
                projection
                    .running
                    .iter()
                    .find(|entry| entry.agent_id == agent_id)
                    .map(|entry| entry.child_session_id.clone())
            });
            let Some(child) = target_child else { return };
            if let Some(index) = projection
                .running
                .iter()
                .position(|entry| entry.child_session_id == child)
            {
                let running = projection.running.remove(index);
                projection.ended_total += 1;
                let ended_list = projection.ended.get_or_insert_with(Vec::new);
                if ended_list.len() >= 200 {
                    ended_list.remove(0);
                }
                ended_list.push(EndedSubagentSummary {
                    child_session_id: child,
                    agent_id: running.agent_id,
                    tool_call_id: running.tool_call_id,
                    subagent_type: running.subagent_type,
                    title: running.title,
                    summary: summary.or(running.summary),
                    status: ended,
                    started_at: running.started_at,
                    ended_at: Some(event.timestamp),
                });
            }
        });
        deltas.push(state_patch(StatePatch {
            subagents: Some(projection),
            ..StatePatch::default()
        }));
        deltas
    }

    fn on_compact_lifecycle(&mut self, event: &SessionEvent) -> Vec<ConversationDelta> {
        if event.event_type == "compact_boundary" {
            return Vec::new();
        }
        let payload = &event.payload;
        let operation_id = string_field(payload, "operationId")
            .or_else(|| string_field(payload, "boundaryId"))
            .unwrap_or_else(|| format!("compact-{}", event.sequence_number));
        let trigger = string_field(payload, "trigger");
        let status_str = string_field(payload, "status");
        let status = match event.event_type.as_str() {
            "compact_completed" => CompactMarkerStatus::Success,
            "compact_failed" => {
                if status_str.as_deref() == Some("interrupted") {
                    CompactMarkerStatus::Cancelled
                } else if status_str.as_deref() == Some("skipped") {
                    CompactMarkerStatus::Noop
                } else {
                    CompactMarkerStatus::Failed
                }
            }
            _ => match status_str.as_deref() {
                Some("completed") => CompactMarkerStatus::Success,
                Some("skipped") => CompactMarkerStatus::Noop,
                Some("interrupted") => CompactMarkerStatus::Cancelled,
                Some("failed") => CompactMarkerStatus::Failed,
                _ => CompactMarkerStatus::Running,
            },
        };
        let origin = match trigger.as_deref() {
            Some("manual") => CompactOrigin::Manual,
            _ => CompactOrigin::Auto,
        };
        let tokens_before = payload.get("preCompactTokenCount").and_then(Value::as_f64);
        let tokens_after = payload
            .get("truePostCompactTokenCount")
            .or_else(|| payload.get("postCompactTokenCount"))
            .and_then(Value::as_f64);
        let summary_ref = string_field(payload, "summaryMessageId");
        if let Some(row_id) = self.compact_row_by_operation_id.get(&operation_id).copied() {
            if let Some(ConversationRow::TimelineMarker(mut row)) = self.find_row(row_id).cloned() {
                if let TimelineMarkerPayload::Compact {
                    status: marker_status,
                    tokens_before: marker_tokens_before,
                    tokens_after: marker_tokens_after,
                    summary_ref: marker_summary_ref,
                    ..
                } = &mut row.marker
                {
                    *marker_status = status;
                    if tokens_before.is_some() {
                        *marker_tokens_before = tokens_before;
                    }
                    if tokens_after.is_some() {
                        *marker_tokens_after = tokens_after;
                    }
                    if summary_ref.is_some() {
                        *marker_summary_ref = summary_ref;
                    }
                }
                return vec![ConversationDelta::RowUpserted {
                    row: ConversationRow::TimelineMarker(row),
                }];
            }
        }
        let turn_id = self.turn_id_of(event);
        let base = self.row_base(event, &turn_id, Some(&operation_id));
        let row_id = base.row_id;
        let row = TimelineMarkerRow {
            base,
            source_command_id: string_field(payload, "sourceCommandId"),
            lane: Some(TimelineMarkerLane::AssistantWork),
            marker: TimelineMarkerPayload::Compact {
                origin,
                status,
                tokens_before,
                tokens_after,
                summary_ref,
            },
        };
        self.compact_row_by_operation_id
            .insert(operation_id, row_id);
        vec![ConversationDelta::RowAppended {
            row: ConversationRow::TimelineMarker(row),
        }]
    }

    fn on_target_changed(&mut self, event: &SessionEvent) -> Vec<ConversationDelta> {
        let payload = &event.payload;
        let target = payload.get("target").filter(|value| !value.is_null());
        let Some(target) = target else {
            if self.snapshot.goal.is_none() {
                return Vec::new();
            }
            return vec![state_patch(StatePatch {
                goal: Some(None),
                ..StatePatch::default()
            })];
        };
        let objective = str_at(target, "objective")
            .or_else(|| str_at(target, "text"))
            .unwrap_or_default();
        let target_id = str_at(target, "targetId")
            .or_else(|| str_at(target, "id"))
            .unwrap_or_default();
        let status = match str_at(target, "status").as_deref() {
            Some("active") => GoalStatus::Active,
            Some("verifying") => GoalStatus::Verifying,
            Some("verified") | Some("complete") => GoalStatus::Verified,
            Some("notSatisfied") | Some("not_satisfied") => GoalStatus::NotSatisfied,
            Some("failed") => GoalStatus::Failed,
            _ => GoalStatus::Paused,
        };
        let existing = self.snapshot.goal.clone();
        let goal = GoalState {
            summary_hidden: existing.as_ref().and_then(|goal| goal.summary_hidden),
            target_id: if target_id.is_empty() {
                existing
                    .as_ref()
                    .map(|goal| goal.target_id.clone())
                    .unwrap_or_default()
            } else {
                target_id
            },
            objective,
            summary_title: str_at(target, "summaryTitle").or_else(|| str_at(target, "title")),
            time_used_seconds: existing
                .as_ref()
                .map(|goal| goal.time_used_seconds)
                .unwrap_or(0),
            active_run_started_at_ms: existing
                .as_ref()
                .and_then(|goal| goal.active_run_started_at_ms),
            status,
            iteration: existing.as_ref().map(|goal| goal.iteration).unwrap_or(0.0),
            verifications: existing
                .as_ref()
                .map(|goal| goal.verifications.clone())
                .unwrap_or_default(),
            iterations: existing
                .as_ref()
                .map(|goal| goal.iterations.clone())
                .unwrap_or_default(),
        };
        vec![state_patch(StatePatch {
            goal: Some(Some(goal)),
            ..StatePatch::default()
        })]
    }

    fn on_target_verification(&mut self, event: &SessionEvent) -> Vec<ConversationDelta> {
        let payload = &event.payload;
        let Some(mut goal) = self.snapshot.goal.clone() else {
            return Vec::new();
        };
        let status = string_field(payload, "status").unwrap_or_default();
        let iteration = payload
            .get("goalIteration")
            .and_then(Value::as_f64)
            .unwrap_or(goal.iteration + 1.0);
        match status.as_str() {
            "started" => {
                goal.status = GoalStatus::Verifying;
                goal.iteration = iteration;
            }
            "completed" => {
                let passed = payload.get("verification").and_then(|verification| {
                    verification
                        .get("passed")
                        .or_else(|| verification.get("satisfied"))
                        .and_then(Value::as_bool)
                });
                let result = if passed == Some(true) {
                    GoalVerifyResult::Pass
                } else {
                    GoalVerifyResult::NotSatisfied
                };
                goal.status = if passed == Some(true) {
                    GoalStatus::Verified
                } else {
                    GoalStatus::NotSatisfied
                };
                goal.verifications.push(crate::snapshot::GoalVerification {
                    iteration,
                    outcome: result,
                    at: event.timestamp,
                    anchor_row_id: None,
                    reason: string_field(payload, "reason"),
                    next_action: None,
                });
                if goal.verifications.len() > limits::GOAL_VERIFICATIONS_RETAINED {
                    let excess = goal.verifications.len() - limits::GOAL_VERIFICATIONS_RETAINED;
                    goal.verifications.drain(0..excess);
                }
            }
            "failed_closed" | "cancelled" => {
                if status == "failed_closed" {
                    goal.status = GoalStatus::Failed;
                } else if goal.status == GoalStatus::Verifying {
                    goal.status = GoalStatus::Paused;
                }
            }
            _ => {}
        }
        // Update or append matching timeline goalVerify marker for the iteration.
        let mut deltas = vec![state_patch(StatePatch {
            goal: Some(Some(goal)),
            ..StatePatch::default()
        })];
        let marker_outcome = match status.as_str() {
            "started" => Some(GoalVerifyOutcome::Running),
            "completed" => Some(GoalVerifyOutcome::Pass),
            "failed_closed" => Some(GoalVerifyOutcome::Failed),
            _ => None,
        };
        if let Some(outcome) = marker_outcome {
            let turn_id = self.turn_id_of(event);
            let base = self.row_base(event, &turn_id, Some(&format!("goal-verify-{iteration}")));
            let row = TimelineMarkerRow {
                base,
                source_command_id: None,
                lane: Some(TimelineMarkerLane::AssistantWork),
                marker: TimelineMarkerPayload::GoalVerify {
                    iteration,
                    outcome,
                    detail: string_field(payload, "reason"),
                },
            };
            deltas.push(ConversationDelta::RowAppended {
                row: ConversationRow::TimelineMarker(row),
            });
        }
        deltas
    }

    fn on_background_task_lifecycle(&mut self, event: &SessionEvent) -> Vec<ConversationDelta> {
        let payload = &event.payload;
        let Some(work_id) = string_field(payload, "taskId") else {
            return Vec::new();
        };
        let kind = match string_field(payload, "taskKind").as_deref() {
            Some("subagent") => crate::snapshot::BackgroundWorkKind::Subagent,
            Some("workflow") => crate::snapshot::BackgroundWorkKind::Workflow,
            _ => crate::snapshot::BackgroundWorkKind::Bash,
        };
        let status = match event.event_type.as_str() {
            "background_task_started" => crate::snapshot::BackgroundWorkStatus::Running,
            _ => match string_field(payload, "status").as_deref() {
                Some("running") => crate::snapshot::BackgroundWorkStatus::Running,
                Some("completed") => crate::snapshot::BackgroundWorkStatus::ResultPending,
                Some("cancelled") => crate::snapshot::BackgroundWorkStatus::Cancelled,
                _ => crate::snapshot::BackgroundWorkStatus::Failed,
            },
        };
        let title = string_field(payload, "description")
            .or_else(|| string_field(payload, "command"))
            .or_else(|| string_field(payload, "toolName"))
            .unwrap_or_else(|| work_id.clone());
        let mut works = self.snapshot.background_works.clone();
        if let Some(existing) = works.iter_mut().find(|work| work.work_id == work_id) {
            existing.status = status;
            existing.title = title;
            if status != crate::snapshot::BackgroundWorkStatus::Running {
                existing.ended_at = Some(event.timestamp);
            }
            existing.blocked = bool_field(payload, "blocked");
            existing.parked = bool_field(payload, "parked");
        } else {
            if works.len() >= 64 {
                works.remove(0);
            }
            works.push(BackgroundWorkSummary {
                result_summary: None,
                work_id,
                kind,
                title,
                status,
                started_at: event.timestamp,
                ended_at: if status == crate::snapshot::BackgroundWorkStatus::Running {
                    None
                } else {
                    Some(event.timestamp)
                },
                cancellable: bool_field(payload, "cancellable"),
                blocked: bool_field(payload, "blocked"),
                parked: bool_field(payload, "parked"),
                anchor_row_id: payload.get("toolCallId").and_then(|value| {
                    value
                        .as_str()
                        .and_then(|id| self.tool_row_by_call_id.get(id).copied())
                }),
                child_session_id: string_field(payload, "childSessionId"),
            });
        }
        vec![state_patch(StatePatch {
            background_works: Some(works),
            ..StatePatch::default()
        })]
    }

    fn on_assistant_feedback_updated(&mut self, event: &SessionEvent) -> Vec<ConversationDelta> {
        let payload = &event.payload;
        let Some(entity_id) = non_empty_str(payload.get("entityId")) else {
            return Vec::new();
        };
        let Some(feedback_value) = payload.get("feedback") else {
            return Vec::new();
        };
        // A message with multiple text blocks is stored one row per block; feedback is
        // read from the last text row of the entity (upstream onAssistantFeedbackUpdated).
        let row = self
            .snapshot
            .rows
            .window
            .iter()
            .rev()
            .find_map(|row| match row {
                ConversationRow::AssistantText(text)
                    if text.base.entity_id.as_deref() == Some(entity_id.as_str()) =>
                {
                    Some(text.clone())
                }
                _ => None,
            });
        let Some(row) = row else {
            return Vec::new();
        };
        let next = if feedback_value.is_null() {
            None
        } else {
            match feedback_value.as_str() {
                Some("like") => Some(Feedback::Like),
                Some("dislike") => Some(Feedback::Dislike),
                _ => return Vec::new(),
            }
        };
        if row.feedback == next {
            return Vec::new();
        }
        let mut updated = row;
        updated.feedback = next;
        vec![ConversationDelta::RowUpserted {
            row: ConversationRow::AssistantText(updated),
        }]
    }

    fn on_highspeed_metrics_updated(&mut self, event: &SessionEvent) -> Vec<ConversationDelta> {
        let payload = &event.payload;
        let Some(entity_id) = non_empty_str(payload.get("entityId")) else {
            return Vec::new();
        };
        let Some(patch) = payload.get("highspeed").filter(|value| !value.is_null()) else {
            return Vec::new();
        };
        let row = self.snapshot.rows.window.iter().find_map(|row| match row {
            ConversationRow::UserInput(input)
                if input.base.entity_id.as_deref() == Some(entity_id.as_str()) =>
            {
                Some(input.clone())
            }
            _ => None,
        });
        let Some(row) = row else {
            return Vec::new();
        };
        let Some(existing) = row.highspeed.as_ref() else {
            return Vec::new();
        };
        let Some(next) = merge_highspeed_meta(existing, patch) else {
            return Vec::new();
        };
        let mut updated = row;
        updated.highspeed = Some(next);
        vec![ConversationDelta::RowUpserted {
            row: ConversationRow::UserInput(updated),
        }]
    }

    fn on_turn_execution_model_fallback(&mut self, event: &SessionEvent) -> Vec<ConversationDelta> {
        let payload = &event.payload;
        let mut deltas = Vec::new();
        // Fallback invalidates the current assistant attempt: settle in-flight text,
        // reasoning and uncommitted (inputStreaming) tool rows as interrupted/cancelled.
        if self.accepts_active_model_event(event) {
            deltas.extend(self.close_text_stream(AssistantTextState::Interrupted));
            deltas.extend(self.close_reasoning_stream(ReasoningState::Interrupted));
            deltas.extend(self.close_open_tool_rows(event, ToolCallStatus::Cancelled, true));
        }
        let turn_id = self.turn_id_of(event);
        let input_id = non_empty_str(payload.get("inputId"));
        let row = self.snapshot.rows.window.iter().find_map(|row| match row {
            ConversationRow::UserInput(input)
                if input.highspeed.is_some()
                    && (input.base.turn_id == turn_id
                        || (input_id.is_some() && input.source_command_id == input_id)) =>
            {
                Some(input.clone())
            }
            _ => None,
        });
        let Some(row) = row else {
            return deltas;
        };
        let Some(mut meta) = row.highspeed.clone() else {
            return deltas;
        };
        meta.fallback_at = Some(event.timestamp.max(0));
        if let Some(reason) = string_field(payload, "reason").and_then(|reason| {
            serde_json::from_value::<SelectionFallbackReason>(Value::String(reason)).ok()
        }) {
            meta.fallback_reason = Some(reason);
        }
        if meta.validate().is_err() {
            return deltas;
        }
        let mut updated = row;
        updated.highspeed = Some(meta);
        deltas.push(ConversationDelta::RowUpserted {
            row: ConversationRow::UserInput(updated),
        });
        deltas
    }

    fn on_model_selected(&mut self, event: &SessionEvent) -> Vec<ConversationDelta> {
        let payload = &event.payload;
        let Some(selection_value) = payload
            .get("modelSelection")
            .filter(|value| !value.is_null())
        else {
            return Vec::new();
        };
        let Ok(model_selection) = serde_json::from_value::<ModelSelection>(selection_value.clone())
        else {
            return Vec::new();
        };
        if model_selection.validate().is_err() {
            return Vec::new();
        }
        // Explicit null previousModelSelection records an ∅→X baseline boundary.
        if payload
            .get("previousModelSelection")
            .map(Value::is_null)
            .unwrap_or(false)
        {
            self.last_turn_model = LastTurnModel::SourceLess;
        }
        let prev = self.snapshot.config.clone();
        let provider = model_selection.provider_id.clone();
        let model = model_selection.model_id.clone();
        let thought = non_empty_str(payload.get("effectiveReasoningLevel"))
            .or_else(|| {
                model_selection
                    .options
                    .as_ref()
                    .and_then(|options| options.reasoning_level.clone())
            })
            .unwrap_or_default();
        let thought_levels = payload
            .get("supportedThoughtLevels")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect::<Vec<_>>()
            })
            .unwrap_or_else(|| prev.thought_levels.clone());
        // Missing contextWindow = keep; explicit null = clear; positive integer = apply.
        let context_window: Option<Option<f64>> = match payload.get("contextWindow") {
            None => None,
            Some(Value::Null) => Some(None),
            Some(value) => value
                .as_f64()
                .filter(|value| value.is_finite() && *value > 0.0)
                .map(|value| Some(value.floor())),
        };
        let previous_context_window = self.snapshot.usage.context_window.clone();
        let context_window_changed = match &context_window {
            None => false,
            Some(None) => previous_context_window.is_some(),
            Some(Some(max_tokens)) => previous_context_window
                .as_ref()
                .map(|window| window.max_tokens != *max_tokens)
                .unwrap_or(true),
        };
        if let Some(value) = &context_window {
            self.context_window = *value;
        }
        let config_changed = prev.provider != provider
            || prev.model != model
            || prev.model_selection.as_ref() != Some(&model_selection)
            || prev.thought != thought
            || prev.thought_levels != thought_levels;
        let model_transition =
            if string_field(payload, "origin").as_deref() == Some("registryFallback") {
                match payload.get("previousModelSelection") {
                    Some(value) if !value.is_null() => {
                        serde_json::from_value::<ModelSelection>(value.clone())
                            .ok()
                            .filter(|previous| previous.validate().is_ok())
                            .and_then(|previous| {
                                if previous.provider_id != provider || previous.model_id != model {
                                    Some(Some(SessionModelTransition {
                                        event_id: event.id.clone(),
                                        origin: RegistryFallbackOrigin::RegistryFallback,
                                        from: ModelRef {
                                            provider: previous.provider_id,
                                            model: previous.model_id,
                                        },
                                        to: ModelRef {
                                            provider: provider.clone(),
                                            model: model.clone(),
                                        },
                                    }))
                                } else {
                                    None
                                }
                            })
                    }
                    _ => None,
                }
            } else {
                None
            };
        if !config_changed && !context_window_changed && model_transition.is_none() {
            return Vec::new();
        }
        let config = if config_changed {
            let mut next = prev;
            next.model_selection = Some(model_selection);
            next.provider = provider;
            next.model = model;
            next.thought = thought;
            next.thought_levels = thought_levels;
            Some(next)
        } else {
            None
        };
        let usage = if context_window_changed {
            let mut usage = self.snapshot.usage.clone();
            usage.context_window = match &context_window {
                Some(None) => None,
                Some(Some(max_tokens)) => Some(ContextWindowState {
                    used_tokens: previous_context_window
                        .as_ref()
                        .map(|window| window.used_tokens)
                        .unwrap_or(0.0),
                    max_tokens: *max_tokens,
                    auto_compact_threshold_tokens: previous_context_window
                        .as_ref()
                        .and_then(|window| window.auto_compact_threshold_tokens),
                    cache: previous_context_window
                        .as_ref()
                        .and_then(|window| window.cache.clone()),
                    breakdown: previous_context_window
                        .as_ref()
                        .and_then(|window| window.breakdown.clone()),
                }),
                None => usage.context_window,
            };
            Some(usage)
        } else {
            None
        };
        vec![state_patch(StatePatch {
            config,
            model_transition,
            usage,
            ..StatePatch::default()
        })]
    }

    fn on_model_network_status(&mut self, event: &SessionEvent) -> Vec<ConversationDelta> {
        if !self.accepts_active_model_event(event) {
            return Vec::new();
        }
        let payload = &event.payload;
        let status_type = string_field(payload, "type").unwrap_or_default();
        match status_type.as_str() {
            "model_retry_scheduled" => {
                let attempt = positive_integer_f64(number_field(payload, "attempt"), 1.0);
                let max_attempts_input =
                    positive_integer_f64(number_field(payload, "maxAttempts"), attempt + 1.0);
                let max_attempts = max_attempts_input.max(attempt + 1.0);
                let delay = non_negative_integer_f64(number_field(payload, "delayMs"), 0.0);
                let reason_code = model_retry_reason_code(
                    string_field(payload, "reason").as_deref(),
                    string_field(payload, "errorCode").as_deref(),
                );
                self.set_api_retry(Some(ApiRetryState {
                    attempt,
                    max_attempts,
                    next_retry_at: event.timestamp + delay as i64,
                    reason_code,
                }))
            }
            "model_request_started" => {
                if let Some(recovery) = payload
                    .get("streamRecovery")
                    .filter(|value| value.is_object())
                {
                    let attempt = positive_integer_f64(number_field(recovery, "retryNumber"), 1.0);
                    let max_retries =
                        positive_integer_f64(number_field(recovery, "maxRetries"), attempt)
                            .max(attempt);
                    let reason_code = self
                        .snapshot
                        .control
                        .api_retry
                        .as_ref()
                        .map(|state| state.reason_code.clone())
                        .unwrap_or_else(|| "fault.network.sseDisconnected".to_string());
                    return self.set_api_retry(Some(ApiRetryState {
                        attempt,
                        max_attempts: max_retries + 1.0,
                        next_retry_at: event.timestamp,
                        reason_code,
                    }));
                }
                let attempt = positive_integer_f64(number_field(payload, "attempt"), 1.0);
                if attempt <= 1.0 {
                    self.set_api_retry(None)
                } else {
                    Vec::new()
                }
            }
            "model_request_completed" => self.set_api_retry(None),
            "model_request_failed" => {
                if bool_field(payload, "retryable") == Some(true) {
                    Vec::new()
                } else {
                    self.set_api_retry(None)
                }
            }
            _ => Vec::new(),
        }
    }

    fn on_stream_recovery_started(&mut self, event: &SessionEvent) -> Vec<ConversationDelta> {
        if !self.accepts_active_model_event(event) {
            return Vec::new();
        }
        let payload = &event.payload;
        let attempt = positive_integer_f64(number_field(payload, "retryNumber"), 1.0);
        let max_retries =
            positive_integer_f64(number_field(payload, "maxRetries"), attempt).max(attempt);
        let reason_code =
            stream_recovery_reason_code(string_field(payload, "failureKind").as_deref());
        self.set_api_retry(Some(ApiRetryState {
            attempt,
            max_attempts: max_retries + 1.0,
            next_retry_at: event.timestamp,
            reason_code,
        }))
    }

    fn on_stream_recovery_tail_discarded(
        &mut self,
        event: &SessionEvent,
    ) -> Vec<ConversationDelta> {
        if !self.accepts_active_model_event(event) {
            return Vec::new();
        }
        let mut deltas = self.close_text_stream(AssistantTextState::Interrupted);
        deltas.extend(self.close_reasoning_stream(ReasoningState::Interrupted));
        deltas.extend(self.close_open_tool_rows(event, ToolCallStatus::Cancelled, true));
        deltas
    }

    fn on_stream_recovery_retry_started(&mut self, event: &SessionEvent) -> Vec<ConversationDelta> {
        if !self.accepts_active_model_event(event) {
            return Vec::new();
        }
        let payload = &event.payload;
        let attempt = positive_integer_f64(number_field(payload, "retryNumber"), 1.0);
        let max_retries =
            positive_integer_f64(number_field(payload, "maxRetries"), attempt).max(attempt);
        let reason_code = self
            .snapshot
            .control
            .api_retry
            .as_ref()
            .map(|state| state.reason_code.clone())
            .unwrap_or_else(|| "fault.network.sseDisconnected".to_string());
        self.set_api_retry(Some(ApiRetryState {
            attempt,
            max_attempts: max_retries + 1.0,
            next_retry_at: event.timestamp,
            reason_code,
        }))
    }

    fn on_tool_call_progress(&mut self, event: &SessionEvent) -> Vec<ConversationDelta> {
        if is_mirrored_subagent_tool_event(event) || !self.is_running() {
            return Vec::new();
        }
        let payload = &event.payload;
        let tool_call_id = string_field(payload, "toolCallId").unwrap_or_default();
        let Some(row) = self.find_tool_row(&tool_call_id).cloned() else {
            return Vec::new();
        };
        if row.status != ToolCallStatus::Running {
            return Vec::new();
        }
        if row.tool_name == "Bash" {
            if row.backgrounded == Some(true) {
                return Vec::new();
            }
            let Some(preview_value) = payload.get("outputPreview") else {
                return Vec::new();
            };
            let Ok(preview) =
                serde_json::from_value::<ExecutionOutputPreview>(preview_value.clone())
            else {
                return Vec::new();
            };
            if preview.validate().is_err() {
                return Vec::new();
            }
            let mut next = row;
            next.output_preview = Some(preview);
            return vec![ConversationDelta::RowUpserted {
                row: ConversationRow::ToolCall(next),
            }];
        }
        let total =
            number_field(payload, "total").filter(|value| value.is_finite() && *value > 0.0);
        let progress_value = number_field(payload, "progress");
        let fraction = match (total, progress_value) {
            (Some(total), Some(progress)) if progress.is_finite() => {
                Some((progress / total).clamp(0.0, 1.0))
            }
            _ => None,
        };
        let message = string_field(payload, "message")
            .map(|message| message.trim().to_string())
            .filter(|message| !message.is_empty())
            .map(|message| message.chars().take(200).collect::<String>());
        if fraction.is_none() && message.is_none() && total.is_none() {
            return Vec::new();
        }
        let mut next = row;
        next.progress = Some(ToolProgress {
            bytes: None,
            preview_line: None,
            fraction,
            total,
            message,
            updated_at: event.timestamp,
        });
        if let Some(progress) = &next.progress {
            if progress.validate().is_err() {
                return Vec::new();
            }
        }
        vec![ConversationDelta::RowUpserted {
            row: ConversationRow::ToolCall(next),
        }]
    }

    fn on_turn_steer_delivery_changed(&mut self, event: &SessionEvent) -> Vec<ConversationDelta> {
        let payload = &event.payload;
        let Some(pending_input_id) = non_empty_str(payload.get("pendingInputId")) else {
            return Vec::new();
        };
        let queue_item_id = payload
            .get("intent")
            .and_then(|intent| non_empty_str(intent.get("queueItemId")))
            .unwrap_or_else(|| pending_input_id.clone());
        let mut queue = self.snapshot.queue.clone();
        let Some(item) = queue
            .items
            .iter_mut()
            .find(|item| item.queue_item_id == queue_item_id)
        else {
            return Vec::new();
        };
        let fallback_reason = non_empty_str(payload.get("fallbackReasonCode"));
        let requested = string_field(payload, "requestedDelivery")
            .as_deref()
            .and_then(parse_requested_delivery)
            .unwrap_or(item.delivery.requested);
        let admitted = string_field(payload, "admittedDelivery")
            .as_deref()
            .and_then(parse_admitted_delivery)
            .unwrap_or(item.delivery.admitted);
        item.delivery = ConversationInputDelivery {
            requested,
            admitted,
            fallback_reason_code: fallback_reason.clone(),
        };
        item.steer = ConversationInputSteer {
            state: SteerState::FellBack,
            reason_code: fallback_reason,
        };
        vec![self.queue_patch(queue)]
    }

    fn on_session_input_promoted(&mut self, event: &SessionEvent) -> Vec<ConversationDelta> {
        let Some(pending_input_id) = non_empty_str(event.payload.get("pendingInputId")) else {
            return Vec::new();
        };
        let mut queue = self.snapshot.queue.clone();
        let before = queue.items.len();
        queue
            .items
            .retain(|item| item.queue_item_id != pending_input_id);
        if queue.items.len() == before {
            return Vec::new();
        }
        vec![self.queue_patch(queue)]
    }

    fn on_subagent_message(&mut self, event: &SessionEvent) -> Vec<ConversationDelta> {
        let payload = &event.payload;
        let agent_id = non_empty_str(payload.get("agentId"))
            .or_else(|| non_empty_str(payload.get("childSessionId")))
            .or_else(|| non_empty_str(payload.get("parentToolCallId")))
            .unwrap_or_else(|| format!("subagent-{}", event.sequence_number));
        let append = non_empty_str(payload.get("summaryText"))
            .or_else(|| non_empty_str(payload.get("text")))
            .or_else(|| non_empty_str(payload.get("message")));
        let Some(append) = append else {
            return Vec::new();
        };
        let row = self
            .subagent_row_by_agent_id
            .get(&agent_id)
            .copied()
            .and_then(|row_id| match self.find_row(row_id) {
                Some(ConversationRow::Subagent(row)) => Some(row.clone()),
                _ => None,
            })
            .or_else(|| {
                self.snapshot
                    .rows
                    .window
                    .iter()
                    .rev()
                    .find_map(|row| match row {
                        ConversationRow::Subagent(subagent)
                            if subagent.base.entity_id.as_deref() == Some(agent_id.as_str()) =>
                        {
                            Some(subagent.clone())
                        }
                        _ => None,
                    })
            });
        let Some(row) = row else {
            return Vec::new();
        };
        vec![ConversationDelta::RowDelta {
            row_id: row.base.row_id,
            path: StreamablePath::SummaryText,
            append,
        }]
    }

    fn on_plugin_install_requested(&mut self, event: &SessionEvent) -> Vec<ConversationDelta> {
        if !self.accepts_active_model_event(event) {
            return Vec::new();
        }
        let payload = &event.payload;
        let Some(interaction_id) = non_empty_str(payload.get("interactionId")) else {
            return Vec::new();
        };
        let Some(request_value) = payload.get("request").filter(|value| value.is_object()) else {
            return Vec::new();
        };
        let Ok(request) =
            serde_json::from_value::<PluginInstallRequestPayload>(request_value.clone())
        else {
            return Vec::new();
        };
        if request.kind != PluginInstallPayloadKind::PluginInstall || request.validate().is_err() {
            return Vec::new();
        }
        let anchor_row_id = self.tool_row_by_call_id.get(&request.tool_call_id).copied();
        let mut deltas = Vec::new();
        if let Some(row_id) = self.tool_row_by_call_id.get(&request.tool_call_id).copied() {
            if let Some(ConversationRow::ToolCall(row)) = self.find_row(row_id).cloned() {
                let mut next = row;
                next.status = ToolCallStatus::PendingApproval;
                next.approval_interaction_id = Some(interaction_id.clone());
                deltas.push(ConversationDelta::RowUpserted {
                    row: ConversationRow::ToolCall(next),
                });
            }
        }
        let mut pending: Vec<PendingInteraction> = self
            .snapshot
            .pending_interactions
            .iter()
            .filter(|interaction| interaction.interaction_id != interaction_id)
            .cloned()
            .collect();
        pending.push(PendingInteraction {
            interaction_id,
            kind: InteractionKind::PluginInstall,
            anchor_row_id,
            created_at: event.timestamp,
            auto_resolution: None,
            payload: InteractionPayload::PluginInstall(request),
        });
        deltas.push(state_patch(StatePatch {
            pending_interactions: Some(pending),
            ..StatePatch::default()
        }));
        deltas
    }

    fn on_plugin_install_resolved(&mut self, event: &SessionEvent) -> Vec<ConversationDelta> {
        if !self.accepts_active_model_event(event) {
            return Vec::new();
        }
        let Some(tool_call_id) = non_empty_str(event.payload.get("toolCallId")) else {
            return Vec::new();
        };
        self.settle_tool_permission(&tool_call_id, ToolCallStatus::Running, None)
    }

    fn settle_tool_permission(
        &mut self,
        tool_call_id: &str,
        status: ToolCallStatus,
        ended_at: Option<i64>,
    ) -> Vec<ConversationDelta> {
        let mut deltas = Vec::new();
        let pending: Vec<PendingInteraction> = self
            .snapshot
            .pending_interactions
            .iter()
            .filter(|interaction| {
                !(interaction_is_tool_scoped(interaction)
                    && interaction_tool_call_id(interaction) == Some(tool_call_id))
            })
            .cloned()
            .collect();
        if pending.len() != self.snapshot.pending_interactions.len() {
            deltas.push(state_patch(StatePatch {
                pending_interactions: Some(pending),
                ..StatePatch::default()
            }));
        }
        if let Some(tool) = self.find_tool_row(tool_call_id).cloned() {
            let mut next = tool;
            next.approval_interaction_id = None;
            next.status = status;
            if let Some(ended_at) = ended_at {
                next.ended_at = Some(ended_at);
            }
            deltas.push(ConversationDelta::RowUpserted {
                row: ConversationRow::ToolCall(next),
            });
        }
        deltas
    }

    fn on_plugin_ui_event(&mut self, event: &SessionEvent) -> Vec<ConversationDelta> {
        let payload = &event.payload;
        let Some(plugin_id) = non_empty_str(payload.get("pluginId")) else {
            return Vec::new();
        };
        let Some(server_name) = non_empty_str(payload.get("serverName")) else {
            return Vec::new();
        };
        let subscribers_value = payload
            .get("subscribers")
            .cloned()
            .unwrap_or_else(|| Value::Array(Vec::new()));
        let Ok(subscribers) =
            serde_json::from_value::<Vec<PluginUiResourceSubscriber>>(subscribers_value)
        else {
            return Vec::new();
        };
        if subscribers
            .iter()
            .any(|subscriber| subscriber.validate().is_err())
        {
            return Vec::new();
        }
        match event.event_type.as_str() {
            "plugin_ui_resource_updated" => {
                let Some(uri) = non_empty_str(payload.get("uri")) else {
                    return Vec::new();
                };
                vec![ConversationDelta::PluginUiResourceUpdated {
                    plugin_id,
                    server_name,
                    uri,
                    subscribers,
                }]
            }
            "plugin_ui_resource_list_changed" => {
                vec![ConversationDelta::PluginUiResourceListChanged {
                    plugin_id,
                    server_name,
                    subscribers,
                }]
            }
            "plugin_ui_instance_closed" => vec![ConversationDelta::PluginUiInstanceClosed {
                plugin_id,
                server_name,
                subscribers,
            }],
            "plugin_ui_app_tool_call_requested" => {
                let Some(call_id) = non_empty_str(payload.get("callId")) else {
                    return Vec::new();
                };
                let Some(tool_name) = non_empty_str(payload.get("toolName")) else {
                    return Vec::new();
                };
                let Some(arguments) = payload.get("arguments").and_then(Value::as_object).cloned()
                else {
                    return Vec::new();
                };
                vec![ConversationDelta::PluginUiAppToolCall {
                    activity: bool_field(payload, "activity"),
                    cancelled: bool_field(payload, "cancelled"),
                    plugin_id,
                    server_name,
                    subscribers,
                    call_id,
                    tool_name,
                    arguments,
                }]
            }
            _ => Vec::new(),
        }
    }

    fn on_user_input_auto_resolution_updated(
        &mut self,
        event: &SessionEvent,
    ) -> Vec<ConversationDelta> {
        let payload = &event.payload;
        let Some(interaction_id) = non_empty_str(payload.get("interactionId")) else {
            return Vec::new();
        };
        let Some(auto_value) = payload.get("autoResolution") else {
            return Vec::new();
        };
        let auto = if auto_value.is_null() {
            None
        } else {
            let Ok(parsed) =
                serde_json::from_value::<InteractionAutoResolution>(auto_value.clone())
            else {
                return Vec::new();
            };
            Some(parsed)
        };
        let mut changed = false;
        let pending: Vec<PendingInteraction> = self
            .snapshot
            .pending_interactions
            .iter()
            .map(|interaction| {
                if interaction.interaction_id == interaction_id
                    && interaction.kind == InteractionKind::UserInput
                {
                    changed = true;
                    let mut next = interaction.clone();
                    next.auto_resolution = auto.clone();
                    next
                } else {
                    interaction.clone()
                }
            })
            .collect();
        if !changed {
            return Vec::new();
        }
        vec![state_patch(StatePatch {
            pending_interactions: Some(pending),
            ..StatePatch::default()
        })]
    }

    fn on_workspace_hook_review_requested(
        &mut self,
        event: &SessionEvent,
    ) -> Vec<ConversationDelta> {
        let Some(request_value) = event
            .payload
            .get("request")
            .filter(|value| value.is_object())
        else {
            return Vec::new();
        };
        let Ok(request) =
            serde_json::from_value::<WorkspaceHookReviewRequestPayload>(request_value.clone())
        else {
            return Vec::new();
        };
        if request.validate().is_err() {
            return Vec::new();
        }
        if let Some(current) = self
            .snapshot
            .pending_interactions
            .iter()
            .find(|interaction| {
                matches!(
                    interaction.payload,
                    InteractionPayload::WorkspaceHookReview(_)
                )
            })
        {
            if let InteractionPayload::WorkspaceHookReview(current_request) = &current.payload {
                let advances = request.review_flow_id == current_request.review_flow_id
                    && request.generation > current_request.generation;
                if !advances {
                    return Vec::new();
                }
            }
        }
        let interaction = PendingInteraction {
            interaction_id: request.interaction_id.clone(),
            kind: InteractionKind::WorkspaceHookReview,
            anchor_row_id: None,
            created_at: request.created_at,
            auto_resolution: None,
            payload: InteractionPayload::WorkspaceHookReview(request),
        };
        let mut pending: Vec<PendingInteraction> = self
            .snapshot
            .pending_interactions
            .iter()
            .filter(|interaction| {
                !matches!(
                    interaction.payload,
                    InteractionPayload::WorkspaceHookReview(_)
                )
            })
            .cloned()
            .collect();
        pending.push(interaction);
        vec![state_patch(StatePatch {
            pending_interactions: Some(pending),
            ..StatePatch::default()
        })]
    }

    fn on_workspace_hook_review_removed(&mut self, event: &SessionEvent) -> Vec<ConversationDelta> {
        let Some(interaction_id) = non_empty_str(event.payload.get("interactionId")) else {
            return Vec::new();
        };
        let pending: Vec<PendingInteraction> = self
            .snapshot
            .pending_interactions
            .iter()
            .filter(|interaction| {
                !(matches!(
                    interaction.payload,
                    InteractionPayload::WorkspaceHookReview(_)
                ) && interaction.interaction_id == interaction_id)
            })
            .cloned()
            .collect();
        if pending.len() == self.snapshot.pending_interactions.len() {
            return Vec::new();
        }
        vec![state_patch(StatePatch {
            pending_interactions: Some(pending),
            ..StatePatch::default()
        })]
    }

    fn on_workspace_hook_admission_updated(
        &mut self,
        event: &SessionEvent,
    ) -> Vec<ConversationDelta> {
        let payload = &event.payload;
        let Some(count_value) = payload.get("pendingCount").and_then(Value::as_f64) else {
            return Vec::new();
        };
        if !count_value.is_finite() || count_value.fract() != 0.0 || count_value < 0.0 {
            return Vec::new();
        }
        let pending_count = count_value as i64;
        let state = if pending_count == 0 {
            None
        } else {
            let Some(bundle_digest) = non_empty_str(payload.get("bundleDigest")) else {
                return Vec::new();
            };
            Some(WorkspaceHookAdmissionState {
                pending_count,
                bundle_digest,
                workspace_identity: non_empty_str(payload.get("workspaceIdentity")),
            })
        };
        vec![state_patch(StatePatch {
            workspace_hook_admission: Some(state),
            ..StatePatch::default()
        })]
    }

    fn on_workspace_mcp_admission_updated(
        &mut self,
        event: &SessionEvent,
    ) -> Vec<ConversationDelta> {
        let payload = &event.payload;
        let Some(count_value) = payload.get("pendingCount").and_then(Value::as_f64) else {
            return Vec::new();
        };
        if !count_value.is_finite() || count_value.fract() != 0.0 || count_value < 0.0 {
            return Vec::new();
        }
        let pending_count = count_value as i64;
        let state = if pending_count == 0 {
            None
        } else {
            let Some(bundle_digest) = non_empty_str(payload.get("bundleDigest")) else {
                return Vec::new();
            };
            let admission = WorkspaceMcpAdmissionState {
                pending_count,
                bundle_digest,
                workspace_identity: non_empty_str(payload.get("workspaceIdentity")),
            };
            if admission.validate().is_err() {
                return Vec::new();
            }
            Some(admission)
        };
        vec![state_patch(StatePatch {
            workspace_mcp_admission: Some(state),
            ..StatePatch::default()
        })]
    }

    pub fn last_outcome(&self) -> Option<crate::sessions_index::SessionLastOutcome> {
        self.last_turn_outcome
    }

    pub fn schema_valid_snapshot(&self) -> bool {
        self.snapshot.validate().is_ok()
    }
}

impl ConversationProjection {
    /// Convenience accessors used by runtime/tests.
    pub fn snapshot(&self) -> &ConversationSnapshot {
        &self.snapshot
    }

    pub fn control(&self) -> &SessionControl {
        &self.snapshot.control
    }

    pub fn input_routing(&self) -> &InputRouting {
        &self.snapshot.input_routing
    }

    pub fn availability(&self) -> Option<&ActionAvailability> {
        Some(&self.snapshot.availability.fork)
    }

    #[allow(dead_code)]
    fn _anchors(&self) {
        let _ = (
            CommandStateSummary {
                command_id: String::new(),
                client_id: String::new(),
                command_type: String::new(),
                state: crate::snapshot::CommandSummaryState::Accepted,
                at: 0,
            },
            ConversationRowTarget {
                row_id: 0,
                entity_id: String::new(),
            },
        );
    }
}

/// Port of `@witcode/shared`'s `workflow-runs-*` pure reducer family
/// (`workflow-runs-reducer.ts`, `-started.ts`, `-eviction.ts`, `-caps.ts`,
/// `-unlisted.ts`, `-actor-status.ts`, `-actor-session.ts`, `-entries.ts`,
/// `-tables.ts`, `-node-progress.ts`, `-phases.ts`, `-holes.ts`, `-artifacts.ts`,
/// `-concurrency.ts`, `-lineage.ts`, `-delta.ts` and `workflow-artifact.ts`).
/// Upstream entry points: `reduceWorkflowRunsState` (`workflow-runs-reducer.ts:120`),
/// `applyWorkflowRunEvent` (`workflow-runs-reducer.ts:177`),
/// `diffWorkflowRunsState`/`diffWorkflowRun` (`workflow-runs-delta.ts:145`/`:174`),
/// `applyWorkflowRunUpdated`/`applyWorkflowRunRemoved` (`workflow-runs-delta.ts:309`/`:351`),
/// `reduceRunStarted` (`workflow-runs-started.ts:50`), `reduceConcurrencyChanged`
/// (`workflow-runs-concurrency.ts:30`), `reduceRunCapsChanged`
/// (`workflow-runs-concurrency.ts:115`), `seatWorkflowNode`/`withRoomForActor`
/// (`workflow-runs-eviction.ts:139`/`:122`), `reduceNodeProgress`
/// (`workflow-runs-node-progress.ts:76`), `reduceRunLaunched`/`reducePhaseEntered`
/// (`workflow-runs-phases.ts:26`/`:83`), `reduceHoleReached`/`reduceHoleFilled`
/// (`workflow-runs-holes.ts:75`/`:124`), `countUnlistedInstance`/`evictForEntryBudget`
/// (`workflow-runs-caps.ts:43`/`:92`), `upsertBoundedByInstance`/`upsertBoundedByQid`
/// (`workflow-runs-tables.ts:27`/`:54`), `workflowArtifactSummary`/`upsertBoundedByArtifactId`
/// (`workflow-runs-artifacts.ts:47`/`:79`), `addToUnlistedBucket`/`withUnlistedBuckets`
/// (`workflow-runs-unlisted.ts:49`/`:100`), `withDerivedWorkflowActorStatuses`
/// (`workflow-runs-actor-status.ts:34`), `actorsWithTranscriptSession`
/// (`workflow-runs-actor-session.ts:34`), `workflowReportPreview`
/// (`workflow-runs-reducer.ts:634`) and the artifact helpers.
///
/// Rust's typed `WorkflowRunState` serializes in schema order and cannot carry unknown
/// keys, so `canonicalWorkflowRun` collapses to identity: keys are born in schema order
/// and absent optional values stay absent.
mod workflow_runs_reducer {
    use std::collections::{HashMap, HashSet};

    use serde::Serialize;
    use serde_json::{Map, Value};

    use super::*;
    use crate::delta::WorkflowRunEntryRef;
    use crate::snapshot::workflow_runs::{
        WorkflowRunNodeLastTool, MAX_ACTORS, MAX_ARTIFACTS, MAX_HOLES, MAX_NODES,
        MAX_PENDING_QUESTIONS, MAX_PHASES, MAX_REPORTS, MAX_RUNS, MAX_TOTAL_ENTRIES,
    };

    const MAX_REPORT_PREVIEW_LENGTH: usize = 2_048;
    const MAX_ERROR_LENGTH: usize = 2_048;
    const MAX_QUESTION_LENGTH: usize = 2_048;
    const MAX_CONCURRENCY_KEY_LENGTH: usize = 256;
    const MAX_SESSION_ID_LENGTH: usize = 256;
    const MAX_CONCURRENCY_CEILING: i64 = 1_024;
    const MAX_ACTOR_NAME_LENGTH: usize = 128;
    const MAX_PHASE_NAME_LENGTH: usize = 128;
    const MAX_HOLE_TYPE_LENGTH: usize = 128;
    const MAX_HOLE_PROMPT_LENGTH: usize = 500;
    const MAX_INSTRUCTIONS_HEAD_LENGTH: usize = 240;
    const MAX_LAST_TOOL_NAME_LENGTH: usize = 64;
    const MAX_LAST_TOOL_TARGET_LENGTH: usize = 120;
    const MAX_ARTIFACT_ID_LENGTH: usize = 64;
    const MAX_ARTIFACT_TITLE_LENGTH: usize = 120;
    const MAX_ARTIFACT_VERSIONS: i64 = 16;
    const MAX_SUBAGENT_MODEL_LENGTH: usize = 256;
    const CONCURRENCY_IDLE_RESET_REASON: &str = "idle_reset";

    const WORKFLOW_RUN_HEADER_KEYS: [&str; 25] = [
        "runId",
        "toolCallId",
        "status",
        "stopReason",
        "resumedFrom",
        "supersededBy",
        "usage",
        "error",
        "resumable",
        "resultPreview",
        "reports",
        "pendingQuestions",
        "concurrency",
        "concurrencyCeiling",
        "subagentModel",
        "artifacts",
        "phases",
        "currentPhase",
        "phaseNames",
        "phaseAlongside",
        "phaseHoles",
        "holes",
        "unlistedByPhase",
        "truncated",
        "lastEventSequence",
    ];

    /// Structured input mirroring `WorkflowRunProgressEnvelope`. Every field is optional;
    /// missing `runId` / `eventType` invalidates the whole event.
    #[derive(Debug, Clone, Default)]
    pub(super) struct WorkflowProgressEnvelope {
        pub run_id: Option<String>,
        pub tool_call_id: Option<String>,
        pub sequence: Option<f64>,
        pub event_type: Option<String>,
        pub payload: Option<Value>,
        pub actor_session_id: Option<String>,
    }

    struct AppliedDerived {
        actor_session_id: Option<String>,
        tool_call_id: Option<String>,
        sequence: i64,
        advances_water_mark: bool,
    }

    fn char_len(value: &str) -> usize {
        value.chars().count()
    }

    fn bounded(value: &str, limit: usize) -> String {
        value.chars().take(limit).collect()
    }

    fn truncate_with_ellipsis(value: &str, limit: usize) -> String {
        if char_len(value) <= limit {
            value.to_string()
        } else {
            let mut out: String = value.chars().take(limit.saturating_sub(1)).collect();
            out.push('…');
            out
        }
    }

    fn payload_field<'a>(payload: &'a Map<String, Value>, key: &str) -> Option<&'a Value> {
        payload.get(key).filter(|value| !value.is_null())
    }

    fn payload_string(payload: &Map<String, Value>, key: &str) -> Option<String> {
        payload
            .get(key)
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .map(str::to_string)
    }

    fn payload_number(payload: &Map<String, Value>, key: &str) -> Option<f64> {
        payload_field(payload, key).and_then(Value::as_f64)
    }

    fn payload_bool(payload: &Map<String, Value>, key: &str) -> Option<bool> {
        payload_field(payload, key).and_then(Value::as_bool)
    }

    fn positive_integer(value: Option<f64>) -> Option<i64> {
        value
            .filter(|value| value.is_finite() && *value > 0.0 && value.fract() == 0.0)
            .map(|value| value as i64)
    }

    fn non_negative_integer(value: Option<f64>) -> Option<i64> {
        value
            .filter(|value| value.is_finite() && *value >= 0.0 && value.fract() == 0.0)
            .map(|value| value as i64)
    }

    fn plain_record(value: Option<&Value>) -> Option<&Map<String, Value>> {
        value.and_then(Value::as_object)
    }

    #[derive(Debug, Clone, PartialEq, Eq)]
    struct InstanceRef {
        site_id: String,
        ordinal: i64,
    }

    fn same_instance(site_id: &str, ordinal: i64, reference: &InstanceRef) -> bool {
        site_id == reference.site_id && ordinal == reference.ordinal
    }

    fn workflow_instance_ref(value: Option<&Value>) -> Option<InstanceRef> {
        let record = plain_record(value)?;
        let site_id = non_empty_str(record.get("siteId"))?;
        let ordinal = record.get("ordinal").and_then(Value::as_f64)?;
        if !ordinal.is_finite() {
            return None;
        }
        Some(InstanceRef {
            site_id,
            ordinal: ordinal as i64,
        })
    }

    fn bounded_actor_name(name: Option<String>) -> Option<String> {
        name.map(|value| bounded(&value, MAX_ACTOR_NAME_LENGTH))
    }

    fn bounded_phase_name(name: Option<String>) -> Option<String> {
        name.map(|value| bounded(&value, MAX_PHASE_NAME_LENGTH))
    }

    fn bounded_actor_model(model: Option<String>) -> Option<String> {
        model.filter(|value| char_len(value) <= MAX_SUBAGENT_MODEL_LENGTH)
    }

    fn bounded_session_text(value: Option<&str>) -> Option<String> {
        value
            .filter(|value| !value.is_empty() && char_len(value) <= MAX_SESSION_ID_LENGTH)
            .map(str::to_string)
    }

    fn bounded_session_value(value: Option<&Value>) -> Option<String> {
        bounded_session_text(value.and_then(Value::as_str))
    }

    fn workflow_actor_entry(
        reference: &InstanceRef,
        name: Option<String>,
        phase_name: Option<String>,
        session_id: Option<String>,
        model: Option<String>,
    ) -> WorkflowRunActor {
        WorkflowRunActor {
            site_id: reference.site_id.clone(),
            ordinal: reference.ordinal,
            name: bounded_actor_name(name),
            session_id: session_id.filter(|value| !value.is_empty()),
            status: WorkflowRunActorStatus::Waiting,
            phase_name,
            model: bounded_actor_model(model),
        }
    }

    fn empty_run(run_id: String, tool_call_id: Option<String>, sequence: i64) -> WorkflowRunState {
        WorkflowRunState {
            run_id,
            tool_call_id,
            status: WorkflowRunStatus::Pending,
            stop_reason: None,
            resumed_from: None,
            superseded_by: None,
            usage: WorkflowRunUsage {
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
            last_event_sequence: sequence,
        }
    }

    pub(super) fn reduce_workflow_runs_state(
        previous: Option<&WorkflowRunsState>,
        envelope: &WorkflowProgressEnvelope,
    ) -> Option<WorkflowRunsState> {
        let run_id = envelope
            .run_id
            .as_deref()
            .filter(|value| !value.is_empty())?;
        let event_type = envelope.event_type.as_deref()?;
        let sequence = envelope
            .sequence
            .map(|value| if value.is_finite() { value as i64 } else { 0 })
            .unwrap_or(0);
        let empty_payload = Map::new();
        let payload = plain_record(envelope.payload.as_ref()).unwrap_or(&empty_payload);
        let prior = previous.cloned().unwrap_or_else(WorkflowRunsState::empty);
        let existing = prior.runs.iter().find(|run| run.run_id == run_id).cloned();
        let base = match &existing {
            Some(run) => run.clone(),
            None => empty_run(
                run_id.to_string(),
                envelope
                    .tool_call_id
                    .as_deref()
                    .filter(|value| !value.is_empty())
                    .map(str::to_string),
                sequence,
            ),
        };
        let derived = AppliedDerived {
            actor_session_id: envelope
                .actor_session_id
                .clone()
                .filter(|value| !value.is_empty()),
            tool_call_id: envelope
                .tool_call_id
                .clone()
                .filter(|value| !value.is_empty()),
            // Monotonic: a late/replayed event never drags the watermark back.
            sequence: base.last_event_sequence.max(sequence),
            // Rejected-instance counters are additive with no dedupable identity, so only
            // events that advance the pre-event watermark may count.
            advances_water_mark: sequence > base.last_event_sequence,
        };
        let next = apply_workflow_run_event(base, event_type, payload, &derived);
        if let Some(existing) = &existing {
            // Idempotent replay: semantic no-op produces no delta and no revision bump.
            if existing == &next {
                return None;
            }
        }
        let mut runs: Vec<WorkflowRunState> = if existing.is_some() {
            prior
                .runs
                .iter()
                .map(|run| {
                    if run.run_id == run_id {
                        next.clone()
                    } else {
                        run.clone()
                    }
                })
                .collect()
        } else {
            let mut runs = prior.runs.clone();
            runs.push(next);
            runs
        };
        if runs.len() > MAX_RUNS {
            runs = runs.split_off(runs.len() - MAX_RUNS);
        }
        let runs = evict_for_entry_budget(runs, run_id);
        Some(WorkflowRunsState {
            revision: prior.revision + 1,
            runs,
        })
    }

    fn apply_workflow_run_event(
        mut run: WorkflowRunState,
        event_type: &str,
        payload: &Map<String, Value>,
        derived: &AppliedDerived,
    ) -> WorkflowRunState {
        if let Some(tool_call_id) = &derived.tool_call_id {
            if run.tool_call_id.is_none() {
                run.tool_call_id = Some(tool_call_id.clone());
            }
        }
        run.last_event_sequence = derived.sequence;
        match event_type {
            "run-started" => reduce_run_started(run, payload),
            "actor-created" => {
                let Some(reference) = workflow_instance_ref(payload.get("actor")) else {
                    return run;
                };
                let phase_name = bounded_phase_name(payload_string(payload, "phaseName"));
                let actor = workflow_actor_entry(
                    &reference,
                    payload_string(payload, "name"),
                    phase_name.clone(),
                    derived.actor_session_id.clone(),
                    payload_string(payload, "model"),
                );
                let seated = if derived.advances_water_mark {
                    with_room_for_actor(&run, &reference)
                } else {
                    run.clone()
                };
                let upserted = upsert_bounded_by_instance(
                    &seated.actors,
                    actor,
                    MAX_ACTORS,
                    admits_new_entry(&run, derived.advances_water_mark),
                );
                let absorbed = if upserted.truncated && derived.advances_water_mark {
                    absorb_refused_actor(&seated, phase_name.as_deref())
                } else {
                    seated.clone()
                };
                let mut next = absorbed;
                next.actors = upserted.list;
                if upserted.truncated || seated.truncated == Some(true) {
                    next.truncated = Some(true);
                }
                with_derived_workflow_actor_statuses(next)
            }
            "node-queued" | "node-dispatched" | "node-executing" | "node-waiting"
            | "node-repairing" | "node-nudged" | "node-settled" => {
                let Some(reference) = workflow_instance_ref(payload.get("instance")) else {
                    return run;
                };
                let Some(phase) = node_event_phase(event_type) else {
                    return run;
                };
                let born = event_type == "node-queued"
                    || (event_type == "node-settled"
                        && payload_bool(payload, "cached") == Some(true));
                let actor_ref = workflow_instance_ref(payload.get("actor"));
                let dispatch_actor = if event_type == "node-dispatched" {
                    actor_ref.as_ref().map(|actor_ref| {
                        workflow_actor_entry(
                            actor_ref,
                            payload_string(payload, "actorName"),
                            bounded_phase_name(payload_string(payload, "actorPhaseName")),
                            derived.actor_session_id.clone(),
                            payload_string(payload, "actorModel"),
                        )
                    })
                } else {
                    None
                };
                let seating = seat_workflow_node(
                    &run,
                    NodeSeat {
                        event_type,
                        reference: &reference,
                        actor_ref: actor_ref.as_ref(),
                        actor: dispatch_actor,
                        born,
                        advances_water_mark: derived.advances_water_mark,
                    },
                );
                let seated = seating.run;
                let previous_node = seated
                    .nodes
                    .iter()
                    .find(|node| {
                        node.site_id == reference.site_id && node.ordinal == reference.ordinal
                    })
                    .cloned();
                let kind = match payload.get("kind").and_then(Value::as_str) {
                    Some("ask") => Some(WorkflowRunNodeKind::Ask),
                    Some("world-read") => Some(WorkflowRunNodeKind::WorldRead),
                    _ => previous_node.as_ref().and_then(|node| node.kind),
                };
                let phase_name =
                    bounded_phase_name(payload_string(payload, "phaseName")).or_else(|| {
                        previous_node
                            .as_ref()
                            .and_then(|node| node.phase_name.clone())
                    });
                let outcome = match payload.get("outcome").and_then(Value::as_str) {
                    Some("ok") => Some(WorkflowRunNodeOutcome::Ok),
                    Some("failed") => Some(WorkflowRunNodeOutcome::Failed),
                    Some("cancelled") => Some(WorkflowRunNodeOutcome::Cancelled),
                    _ => None,
                };
                let (actor_site_id, actor_ordinal) = if let Some(actor_ref) = &actor_ref {
                    (Some(actor_ref.site_id.clone()), Some(actor_ref.ordinal))
                } else if let Some(previous) = &previous_node {
                    if previous.actor_site_id.is_some() {
                        (previous.actor_site_id.clone(), previous.actor_ordinal)
                    } else {
                        (None, None)
                    }
                } else {
                    (None, None)
                };
                let progress = carry_node_progress(event_type, payload, previous_node.as_ref());
                let node = WorkflowRunNode {
                    site_id: reference.site_id.clone(),
                    ordinal: reference.ordinal,
                    kind,
                    phase,
                    outcome,
                    cached: if payload_bool(payload, "cached") == Some(true) {
                        Some(true)
                    } else {
                        None
                    },
                    actor_site_id,
                    actor_ordinal,
                    phase_name,
                    instructions_head: progress.instructions_head,
                    turn: progress.turn,
                    tool_calls: progress.tool_calls,
                    last_tool: progress.last_tool,
                };
                let upserted_nodes = upsert_bounded_by_instance(
                    &seated.nodes,
                    node.clone(),
                    MAX_NODES,
                    seating.admit_new,
                );
                let first_dispatch = event_type == "node-dispatched"
                    && admits_new_entry(&run, derived.advances_water_mark)
                    && (previous_node.is_none()
                        || previous_node.as_ref().map(|node| node.phase)
                            == Some(WorkflowRunNodePhase::Queued));
                let mut restored_usage = if seating.activated {
                    discount_unlisted_instance(&seated.usage)
                } else {
                    seated.usage.clone()
                };
                if first_dispatch {
                    restored_usage.nodes_used += 1;
                }
                let usage = count_unlisted_instance(
                    &restored_usage,
                    UnlistedInstanceEvent {
                        rejected: upserted_nodes.truncated,
                        advances_water_mark: derived.advances_water_mark,
                        event_type,
                        cached: payload_bool(payload, "cached") == Some(true),
                    },
                );
                let absorbed = if upserted_nodes.truncated
                    && derived.advances_water_mark
                    && born
                    && phase == WorkflowRunNodePhase::Settled
                {
                    absorb_refused_settled_node(&seated, &node)
                } else {
                    seated.clone()
                };
                let actors = actors_with_transcript_session(
                    &absorbed.actors,
                    event_type,
                    payload,
                    actor_ref.as_ref(),
                    derived.actor_session_id.as_deref(),
                );
                let mut next = absorbed;
                next.actors = actors;
                if usage != seated.usage {
                    next.usage = usage;
                }
                next.nodes = upserted_nodes.list;
                if upserted_nodes.truncated || seated.truncated == Some(true) {
                    next.truncated = Some(true);
                }
                with_derived_workflow_actor_statuses(next)
            }
            "node-progress" => {
                let Some(reference) = workflow_instance_ref(payload.get("instance")) else {
                    return run;
                };
                reduce_node_progress(run, &reference, payload)
            }
            "report" => {
                let Some(reference) = workflow_instance_ref(payload.get("instance")) else {
                    return run;
                };
                let artifact_id = payload_string(payload, "artifactId");
                let report = WorkflowRunReport {
                    site_id: reference.site_id.clone(),
                    ordinal: reference.ordinal,
                    preview: workflow_report_preview(payload.get("item")),
                    artifact_id: artifact_id.clone(),
                };
                let existing_reports = run.reports.clone().unwrap_or_default();
                let first_sighting = !existing_reports.iter().any(|item| {
                    item.site_id == reference.site_id && item.ordinal == reference.ordinal
                });
                let upserted =
                    upsert_bounded_by_instance(&existing_reports, report, MAX_REPORTS, true);
                let mut next = run;
                next.reports = Some(upserted.list);
                if let (Some(artifact_id), true) = (artifact_id.as_deref(), first_sighting) {
                    if let Some(artifacts) = next.artifacts.as_mut() {
                        if let Some(index) =
                            artifacts.iter().position(|item| item.id == artifact_id)
                        {
                            let current = artifacts[index].item_count.unwrap_or(0);
                            artifacts[index].item_count = Some(current + 1);
                        }
                    }
                }
                if upserted.truncated || next.truncated == Some(true) {
                    next.truncated = Some(true);
                }
                next
            }
            "artifact-published" => {
                let Some(summary) = workflow_artifact_summary(payload.get("artifact")) else {
                    return run;
                };
                let existing = run.artifacts.clone().unwrap_or_default();
                let upserted = upsert_bounded_by_artifact_id(&existing, summary, MAX_ARTIFACTS);
                let mut next = run;
                next.artifacts = Some(upserted.list);
                if upserted.truncated || next.truncated == Some(true) {
                    next.truncated = Some(true);
                }
                next
            }
            "artifact-failed" => run,
            "usage-updated" => {
                let Some(spent_tokens) = payload_number(payload, "spentTokens") else {
                    return run;
                };
                if !spent_tokens.is_finite() {
                    return run;
                }
                run.usage.spent_tokens = spent_tokens as i64;
                run
            }
            "escalation-raised" => {
                let Some(qid) = payload_string(payload, "qid") else {
                    return run;
                };
                let Some(question) = payload_string(payload, "question") else {
                    return run;
                };
                let actor_ref = workflow_instance_ref(payload.get("actor"));
                let actor_name = bounded_actor_name(payload_string(payload, "actorName"));
                let context = payload_string(payload, "context");
                let asked_at = payload_number(payload, "askedAt")
                    .filter(|value| value.is_finite())
                    .map(|value| value as i64);
                let pending = WorkflowRunPendingQuestion {
                    qid,
                    actor_site_id: actor_ref
                        .as_ref()
                        .map(|reference| reference.site_id.clone()),
                    actor_ordinal: actor_ref.as_ref().map(|reference| reference.ordinal),
                    actor_name,
                    question: bounded_question_text(&question),
                    context: context.as_deref().map(bounded_question_text),
                    asked_at,
                };
                let existing = run.pending_questions.clone().unwrap_or_default();
                let upserted = upsert_bounded_by_qid(&existing, pending, MAX_PENDING_QUESTIONS);
                let mut next = run;
                next.pending_questions = Some(upserted.list);
                if upserted.truncated || next.truncated == Some(true) {
                    next.truncated = Some(true);
                }
                next
            }
            "escalation-resolved" => {
                let Some(qid) = payload_string(payload, "qid") else {
                    return run;
                };
                without_pending_questions(run, |pending| pending.qid != qid)
            }
            "concurrency-changed" => reduce_concurrency_changed(run, payload),
            "run-caps-changed" => reduce_run_caps_changed(run, payload),
            "phase-entered" => reduce_phase_entered(run, payload),
            "run-launched" => reduce_run_launched(run, payload),
            "hole-reached" => reduce_hole_reached(run, payload),
            "hole-filled" => reduce_hole_filled(run, payload),
            "run-settled" => {
                let status_value = payload.get("status");
                let status = status_value.and_then(Value::as_str);
                let error = plain_record(payload.get("error"));
                let message = error
                    .and_then(|error| error.get("message"))
                    .and_then(Value::as_str)
                    .map(str::to_string);
                let cleared =
                    without_waiting_holes(without_cooldown(without_pending_questions(run, |_| {
                        false
                    })));
                let carried_stop_reason = if status == Some("stopped") {
                    read_workflow_run_stop_reason(payload.get("stopReason"))
                } else {
                    None
                };
                let superseded_by =
                    if carried_stop_reason == Some(WorkflowRunStopReason::Superseded) {
                        read_run_id_field(payload.get("supersededBy"))
                    } else {
                        None
                    };
                let terminal = matches!(
                    status,
                    Some("completed") | Some("errored") | Some("stopped")
                );
                let settled_message = if terminal {
                    message
                } else {
                    message.or_else(|| {
                        Some(format!(
                            "run settled with an unrecognized status: {}",
                            js_string(status_value)
                        ))
                    })
                };
                let mut next = cleared;
                next.status = match status {
                    Some("completed") => WorkflowRunStatus::Completed,
                    Some("errored") => WorkflowRunStatus::Errored,
                    Some("stopped") => WorkflowRunStatus::Stopped,
                    _ => WorkflowRunStatus::Errored,
                };
                if let Some(stop_reason) = carried_stop_reason {
                    next.stop_reason = Some(stop_reason);
                }
                if let Some(superseded_by) = superseded_by {
                    next.superseded_by = Some(superseded_by);
                }
                if let Some(message) = settled_message {
                    next.error = Some(bounded(&message, MAX_ERROR_LENGTH));
                }
                if payload_bool(payload, "resumable") == Some(true) {
                    next.resumable = Some(true);
                }
                with_derived_workflow_actor_statuses(next)
            }
            // `log` / `compaction` and anything unknown are not steps and have no site id:
            // they only advance the watermark.
            _ => run,
        }
    }

    fn node_event_phase(event_type: &str) -> Option<WorkflowRunNodePhase> {
        match event_type {
            "node-queued" => Some(WorkflowRunNodePhase::Queued),
            "node-dispatched" => Some(WorkflowRunNodePhase::Dispatched),
            "node-executing" => Some(WorkflowRunNodePhase::Executing),
            "node-waiting" => Some(WorkflowRunNodePhase::Waiting),
            "node-repairing" => Some(WorkflowRunNodePhase::Repairing),
            "node-nudged" => Some(WorkflowRunNodePhase::Nudged),
            "node-settled" => Some(WorkflowRunNodePhase::Settled),
            _ => None,
        }
    }

    fn read_run_id_field(value: Option<&Value>) -> Option<String> {
        value
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .map(str::to_string)
    }

    fn read_workflow_run_stop_reason(value: Option<&Value>) -> Option<WorkflowRunStopReason> {
        match value.and_then(Value::as_str) {
            Some("user") => Some(WorkflowRunStopReason::User),
            Some("model") => Some(WorkflowRunStopReason::Model),
            Some("provider") => Some(WorkflowRunStopReason::Provider),
            Some("interrupted") => Some(WorkflowRunStopReason::Interrupted),
            Some("superseded") => Some(WorkflowRunStopReason::Superseded),
            _ => None,
        }
    }

    fn read_subagent_model(value: Option<&Value>) -> Option<String> {
        let text = value.and_then(Value::as_str)?.trim();
        if text.is_empty() || char_len(text) > MAX_SUBAGENT_MODEL_LENGTH {
            None
        } else {
            Some(text.to_string())
        }
    }

    fn js_string(value: Option<&Value>) -> String {
        match value {
            None => "undefined".to_string(),
            Some(Value::Null) => "null".to_string(),
            Some(Value::Bool(value)) => value.to_string(),
            Some(Value::Number(value)) => value.to_string(),
            Some(Value::String(value)) => value.clone(),
            Some(Value::Array(_)) | Some(Value::Object(_)) => "[object Object]".to_string(),
        }
    }

    // ── run-started / concurrency ───────────────────────────────────────────────

    fn reduce_run_started(
        mut run: WorkflowRunState,
        payload: &Map<String, Value>,
    ) -> WorkflowRunState {
        run.error = None;
        run.result_preview = None;
        run.pending_questions = None;
        run.resumable = None;
        run.stop_reason = None;
        run.unlisted_by_phase = None;
        let resumed_from =
            read_run_id_field(payload.get("resumedFrom")).or_else(|| run.resumed_from.clone());
        let subagent_model = read_subagent_model(payload.get("subagentModel"))
            .or_else(|| run.subagent_model.clone());
        run = without_waiting_holes(run);
        if let Some(resumed_from) = resumed_from {
            run.resumed_from = Some(resumed_from);
        }
        if let Some(subagent_model) = subagent_model {
            run.subagent_model = Some(subagent_model);
        }
        run.status = WorkflowRunStatus::Running;
        run.usage = WorkflowRunUsage {
            spent_tokens: 0,
            nodes_used: 0,
            nodes_unlisted: None,
            nodes_unlisted_settled: None,
        };
        // A truncated run reopens with empty tables so this life's prefix is either listed
        // or counted exactly once.
        if run.truncated == Some(true) {
            run.actors.clear();
            run.nodes.clear();
        }
        reduce_run_started_concurrency(run, payload)
    }

    fn reduce_run_started_concurrency(
        mut run: WorkflowRunState,
        payload: &Map<String, Value>,
    ) -> WorkflowRunState {
        let limit = positive_integer(
            plain_record(payload.get("caps"))
                .and_then(|caps| payload_number(caps, "maxConcurrency")),
        );
        let read_ceiling = positive_integer(payload_number(payload, "concurrencyCeiling"));
        let ceiling = read_ceiling.filter(|ceiling| *ceiling <= MAX_CONCURRENCY_CEILING);
        if let Some(ceiling) = ceiling {
            if run.concurrency_ceiling != Some(ceiling) {
                run.concurrency_ceiling = Some(ceiling);
            }
        }
        let Some(ceiling) = ceiling else {
            return run;
        };
        let Some(limit) = limit else {
            return run;
        };
        if limit == ceiling {
            return run;
        }
        let mut concurrency = run.concurrency.clone().unwrap_or(WorkflowRunConcurrency {
            key: None,
            cap: ceiling,
            ceiling,
            limit: None,
            cooldown_ms: None,
        });
        concurrency.ceiling = ceiling;
        concurrency.limit = Some(limit);
        run.concurrency = Some(concurrency);
        run
    }

    fn reduce_concurrency_changed(
        mut run: WorkflowRunState,
        payload: &Map<String, Value>,
    ) -> WorkflowRunState {
        let Some(next) = positive_integer(payload_number(payload, "next")) else {
            return run;
        };
        let previous = positive_integer(payload_number(payload, "previous")).unwrap_or(next);
        let ceiling = run.concurrency_ceiling.unwrap_or_else(|| {
            run.concurrency
                .as_ref()
                .map(|concurrency| concurrency.ceiling)
                .unwrap_or(0)
                .max(previous)
                .max(next)
        });
        let key = payload_string(payload, "key")
            .filter(|key| char_len(key) <= MAX_CONCURRENCY_KEY_LENGTH);
        let limit = run
            .concurrency
            .as_ref()
            .and_then(|concurrency| concurrency.limit);
        let cooldown_ms = if payload.get("reason").and_then(Value::as_str)
            == Some(CONCURRENCY_IDLE_RESET_REASON)
        {
            None
        } else {
            non_negative_integer(payload_number(payload, "cooldownMs"))
        };
        run.concurrency = Some(WorkflowRunConcurrency {
            key,
            cap: next,
            ceiling,
            limit,
            cooldown_ms,
        });
        run
    }

    fn reduce_run_caps_changed(
        mut run: WorkflowRunState,
        payload: &Map<String, Value>,
    ) -> WorkflowRunState {
        let max_concurrency = positive_integer(
            plain_record(payload.get("caps"))
                .and_then(|caps| payload_number(caps, "maxConcurrency")),
        );
        let read_ceiling = positive_integer(payload_number(payload, "concurrencyCeiling"));
        let payload_ceiling = read_ceiling.filter(|ceiling| *ceiling <= MAX_CONCURRENCY_CEILING);
        if let Some(ceiling) = payload_ceiling {
            if run.concurrency_ceiling != Some(ceiling) {
                run.concurrency_ceiling = Some(ceiling);
            }
        }
        let Some(ceiling) = payload_ceiling.or(run.concurrency_ceiling) else {
            return run;
        };
        let Some(max_concurrency) = max_concurrency else {
            return run;
        };
        let existing = run.concurrency.clone();
        if max_concurrency != ceiling {
            let mut concurrency = existing.unwrap_or(WorkflowRunConcurrency {
                key: None,
                cap: ceiling,
                ceiling,
                limit: None,
                cooldown_ms: None,
            });
            concurrency.ceiling = ceiling;
            concurrency.limit = Some(max_concurrency);
            run.concurrency = Some(concurrency);
            return run;
        }
        let Some(mut shared) = existing else {
            return run;
        };
        if shared.limit.is_none() {
            return run;
        }
        shared.limit = None;
        shared.ceiling = ceiling;
        if shared.cooldown_ms.is_none() && shared.cap >= shared.ceiling {
            run.concurrency = None;
        } else {
            run.concurrency = Some(shared);
        }
        run
    }

    fn without_cooldown(mut run: WorkflowRunState) -> WorkflowRunState {
        if let Some(concurrency) = run.concurrency.as_mut() {
            if concurrency.cooldown_ms.is_some() {
                concurrency.cooldown_ms = None;
            }
        }
        run
    }

    // ── entries ─────────────────────────────────────────────────────────────────

    fn read_positive_int(value: Option<&Value>) -> Option<i64> {
        value
            .and_then(Value::as_f64)
            .filter(|value| value.is_finite() && value.fract() == 0.0 && *value > 0.0)
            .map(|value| value as i64)
    }

    fn read_non_negative_int(value: Option<&Value>) -> Option<i64> {
        value
            .and_then(Value::as_f64)
            .filter(|value| value.is_finite() && value.fract() == 0.0 && *value >= 0.0)
            .map(|value| value as i64)
    }

    fn bounded_text(value: Option<&Value>, limit: usize) -> Option<String> {
        let text = value.and_then(Value::as_str)?;
        let text = bounded(text, limit);
        if text.is_empty() {
            None
        } else {
            Some(text)
        }
    }

    fn read_last_tool(value: Option<&Value>) -> Option<WorkflowRunNodeLastTool> {
        let record = plain_record(value)?;
        let name = bounded_text(record.get("name"), MAX_LAST_TOOL_NAME_LENGTH)?;
        let target = bounded_text(record.get("target"), MAX_LAST_TOOL_TARGET_LENGTH);
        Some(WorkflowRunNodeLastTool { name, target })
    }

    struct NodeProgressFields {
        instructions_head: Option<String>,
        turn: Option<i64>,
        tool_calls: Option<i64>,
        last_tool: Option<WorkflowRunNodeLastTool>,
    }

    fn carry_node_progress(
        event_type: &str,
        payload: &Map<String, Value>,
        previous: Option<&WorkflowRunNode>,
    ) -> NodeProgressFields {
        let requeued = event_type == "node-queued";
        let born = requeued
            || (event_type == "node-settled" && payload_bool(payload, "cached") == Some(true));
        let carried = if born { None } else { previous };
        let head = bounded_text(
            payload.get("instructionsHead"),
            MAX_INSTRUCTIONS_HEAD_LENGTH,
        );
        NodeProgressFields {
            instructions_head: if requeued {
                head
            } else {
                head.or_else(|| previous.and_then(|node| node.instructions_head.clone()))
            },
            turn: carried.and_then(|node| node.turn),
            tool_calls: carried.and_then(|node| node.tool_calls),
            last_tool: carried.and_then(|node| node.last_tool.clone()),
        }
    }

    fn reduce_node_progress(
        mut run: WorkflowRunState,
        reference: &InstanceRef,
        payload: &Map<String, Value>,
    ) -> WorkflowRunState {
        let Some(index) = run.nodes.iter().position(|node| {
            node.site_id == reference.site_id && node.ordinal == reference.ordinal
        }) else {
            return run;
        };
        let node = run.nodes[index].clone();
        let turn = read_positive_int(payload.get("turn")).or(node.turn);
        let tool_calls = read_non_negative_int(payload.get("toolCalls")).or(node.tool_calls);
        let last_tool = read_last_tool(payload.get("lastTool")).or(node.last_tool);
        run.nodes[index].turn = turn;
        run.nodes[index].tool_calls = tool_calls;
        run.nodes[index].last_tool = last_tool;
        run
    }

    // ── bounded tables ──────────────────────────────────────────────────────────

    struct BoundedUpsert<T> {
        list: Vec<T>,
        truncated: bool,
    }

    trait WorkflowEntry: Clone {
        fn site_id(&self) -> &str;
        fn ordinal(&self) -> i64;
    }

    impl WorkflowEntry for WorkflowRunActor {
        fn site_id(&self) -> &str {
            &self.site_id
        }
        fn ordinal(&self) -> i64 {
            self.ordinal
        }
    }

    impl WorkflowEntry for WorkflowRunNode {
        fn site_id(&self) -> &str {
            &self.site_id
        }
        fn ordinal(&self) -> i64 {
            self.ordinal
        }
    }

    impl WorkflowEntry for WorkflowRunReport {
        fn site_id(&self) -> &str {
            &self.site_id
        }
        fn ordinal(&self) -> i64 {
            self.ordinal
        }
    }

    fn upsert_bounded_by_instance<T: WorkflowEntry>(
        list: &[T],
        entry: T,
        limit: usize,
        admit_new: bool,
    ) -> BoundedUpsert<T> {
        if let Some(index) = list
            .iter()
            .position(|item| item.site_id() == entry.site_id() && item.ordinal() == entry.ordinal())
        {
            let mut next = list.to_vec();
            next[index] = entry;
            return BoundedUpsert {
                list: next,
                truncated: false,
            };
        }
        if !admit_new || list.len() >= limit {
            return BoundedUpsert {
                list: list.to_vec(),
                truncated: true,
            };
        }
        let mut next = list.to_vec();
        next.push(entry);
        BoundedUpsert {
            list: next,
            truncated: false,
        }
    }

    fn upsert_bounded_by_qid(
        list: &[WorkflowRunPendingQuestion],
        entry: WorkflowRunPendingQuestion,
        limit: usize,
    ) -> BoundedUpsert<WorkflowRunPendingQuestion> {
        if let Some(index) = list.iter().position(|item| item.qid == entry.qid) {
            let mut next = list.to_vec();
            next[index] = entry;
            return BoundedUpsert {
                list: next,
                truncated: false,
            };
        }
        if list.len() >= limit {
            return BoundedUpsert {
                list: list.to_vec(),
                truncated: true,
            };
        }
        let mut next = list.to_vec();
        next.push(entry);
        BoundedUpsert {
            list: next,
            truncated: false,
        }
    }

    fn upsert_bounded_by_artifact_id(
        list: &[WorkflowRunArtifactSummary],
        entry: WorkflowRunArtifactSummary,
        limit: usize,
    ) -> BoundedUpsert<WorkflowRunArtifactSummary> {
        if let Some(index) = list.iter().position(|item| item.id == entry.id) {
            let previous = &list[index];
            let mut next = list.to_vec();
            let mut item = entry;
            // A new version record never carries `itemCount`: keep the tagged-report count.
            item.item_count = previous.item_count;
            next[index] = item;
            return BoundedUpsert {
                list: next,
                truncated: false,
            };
        }
        if list.len() >= limit {
            return BoundedUpsert {
                list: list.to_vec(),
                truncated: true,
            };
        }
        let mut next = list.to_vec();
        next.push(entry);
        BoundedUpsert {
            list: next,
            truncated: false,
        }
    }

    fn without_pending_questions(
        mut run: WorkflowRunState,
        keep: impl Fn(&WorkflowRunPendingQuestion) -> bool,
    ) -> WorkflowRunState {
        let Some(current) = run.pending_questions.as_ref() else {
            return run;
        };
        let remaining: Vec<WorkflowRunPendingQuestion> =
            current.iter().filter(|item| keep(item)).cloned().collect();
        if remaining.len() == current.len() {
            return run;
        }
        run.pending_questions = if remaining.is_empty() {
            None
        } else {
            Some(remaining)
        };
        run
    }

    fn bounded_question_text(text: &str) -> String {
        truncate_with_ellipsis(text, MAX_QUESTION_LENGTH)
    }

    // ── caps ────────────────────────────────────────────────────────────────────

    struct UnlistedInstanceEvent<'a> {
        rejected: bool,
        advances_water_mark: bool,
        event_type: &'a str,
        cached: bool,
    }

    fn count_unlisted_instance(
        usage: &WorkflowRunUsage,
        event: UnlistedInstanceEvent<'_>,
    ) -> WorkflowRunUsage {
        if !event.rejected || !event.advances_water_mark {
            return usage.clone();
        }
        let settled = event.event_type == "node-settled";
        let born = event.event_type == "node-queued" || (settled && event.cached);
        if !born && !settled {
            return usage.clone();
        }
        let nodes_unlisted = usage.nodes_unlisted.unwrap_or(0) + if born { 1 } else { 0 };
        let nodes_unlisted_settled =
            usage.nodes_unlisted_settled.unwrap_or(0) + if settled { 1 } else { 0 };
        WorkflowRunUsage {
            spent_tokens: usage.spent_tokens,
            nodes_used: usage.nodes_used,
            nodes_unlisted: if nodes_unlisted > 0 {
                Some(nodes_unlisted)
            } else {
                None
            },
            nodes_unlisted_settled: if nodes_unlisted_settled > 0 {
                Some(nodes_unlisted_settled)
            } else {
                None
            },
        }
    }

    fn discount_unlisted_instance(usage: &WorkflowRunUsage) -> WorkflowRunUsage {
        let current = usage.nodes_unlisted.unwrap_or(0);
        if current == 0 {
            return usage.clone();
        }
        WorkflowRunUsage {
            spent_tokens: usage.spent_tokens,
            nodes_used: usage.nodes_used,
            nodes_unlisted: if current > 1 { Some(current - 1) } else { None },
            nodes_unlisted_settled: usage.nodes_unlisted_settled,
        }
    }

    fn evict_for_entry_budget(
        runs: Vec<WorkflowRunState>,
        event_run_id: &str,
    ) -> Vec<WorkflowRunState> {
        let mut total: usize = runs
            .iter()
            .map(|run| run.nodes.len() + run.actors.len())
            .sum();
        if total <= MAX_TOTAL_ENTRIES {
            return runs;
        }
        let mut remaining = runs;
        while total > MAX_TOTAL_ENTRIES {
            let Some(index) = remaining.iter().position(|run| {
                run.run_id != event_run_id
                    && !matches!(
                        run.status,
                        WorkflowRunStatus::Pending | WorkflowRunStatus::Running
                    )
            }) else {
                break;
            };
            let removed = remaining.remove(index);
            total = total.saturating_sub(removed.nodes.len() + removed.actors.len());
        }
        remaining
    }

    // ── unlisted buckets ────────────────────────────────────────────────────────

    #[derive(Default, Clone, Copy)]
    struct UnlistedDelta {
        actors: i64,
        actors_settled: i64,
        actors_failed: i64,
        settled: i64,
    }

    fn add_to_unlisted_bucket(
        buckets: Option<&[WorkflowRunUnlistedPhase]>,
        phase_name: Option<&str>,
        delta: UnlistedDelta,
        max_phases: usize,
    ) -> Option<Vec<WorkflowRunUnlistedPhase>> {
        let current: &[WorkflowRunUnlistedPhase] = buckets.unwrap_or(&[]);
        let index = current
            .iter()
            .position(|bucket| bucket.phase_name.as_deref() == phase_name);
        if index.is_none() && current.len() > max_phases {
            return buckets.map(|values| values.to_vec());
        }
        let base = index.and_then(|index| current.get(index));
        let actors = at_least_zero(base.map(|bucket| bucket.actors).unwrap_or(0) + delta.actors);
        let actors_settled = at_least_zero(
            base.and_then(|bucket| bucket.actors_settled).unwrap_or(0) + delta.actors_settled,
        )
        .min(actors);
        let actors_failed = at_least_zero(
            base.and_then(|bucket| bucket.actors_failed).unwrap_or(0) + delta.actors_failed,
        )
        .min(actors_settled);
        let settled = at_least_zero(base.map(|bucket| bucket.settled).unwrap_or(0) + delta.settled);
        if actors == 0 && actors_settled == 0 && actors_failed == 0 && settled == 0 {
            if let Some(index) = index {
                let remaining: Vec<WorkflowRunUnlistedPhase> = current
                    .iter()
                    .enumerate()
                    .filter(|(position, _)| *position != index)
                    .map(|(_, bucket)| bucket.clone())
                    .collect();
                return if remaining.is_empty() {
                    None
                } else {
                    Some(remaining)
                };
            }
            return buckets.map(|values| values.to_vec());
        }
        let merged = WorkflowRunUnlistedPhase {
            phase_name: phase_name.map(str::to_string),
            actors,
            actors_settled: if actors_settled > 0 {
                Some(actors_settled)
            } else {
                None
            },
            actors_failed: if actors_failed > 0 {
                Some(actors_failed)
            } else {
                None
            },
            settled,
        };
        match index {
            None => {
                let mut next = current.to_vec();
                next.push(merged);
                Some(next)
            }
            Some(index) => {
                let mut next = current.to_vec();
                next[index] = merged;
                Some(next)
            }
        }
    }

    fn at_least_zero(value: i64) -> i64 {
        value.max(0)
    }

    fn with_unlisted_buckets(
        mut run: WorkflowRunState,
        buckets: Option<Vec<WorkflowRunUnlistedPhase>>,
    ) -> WorkflowRunState {
        run.unlisted_by_phase = buckets.filter(|buckets| !buckets.is_empty());
        run
    }

    // ── actor status / transcript session ───────────────────────────────────────

    fn instance_key(site_id: &str, ordinal: i64) -> String {
        format!("{site_id}\u{0}{ordinal}")
    }

    fn with_derived_workflow_actor_statuses(mut run: WorkflowRunState) -> WorkflowRunState {
        let mut executing = HashSet::new();
        let mut live = HashSet::new();
        let mut owned = HashSet::new();
        for node in &run.nodes {
            let (Some(site_id), Some(ordinal)) = (&node.actor_site_id, node.actor_ordinal) else {
                continue;
            };
            let key = instance_key(site_id, ordinal);
            owned.insert(key.clone());
            match node.phase {
                WorkflowRunNodePhase::Executing
                | WorkflowRunNodePhase::Repairing
                | WorkflowRunNodePhase::Nudged => {
                    executing.insert(key);
                }
                WorkflowRunNodePhase::Queued
                | WorkflowRunNodePhase::Dispatched
                | WorkflowRunNodePhase::Waiting => {
                    live.insert(key);
                }
                WorkflowRunNodePhase::Settled => {}
            }
        }
        let run_live = matches!(
            run.status,
            WorkflowRunStatus::Pending | WorkflowRunStatus::Running
        );
        for actor in &mut run.actors {
            let key = instance_key(&actor.site_id, actor.ordinal);
            let status = if !run_live {
                WorkflowRunActorStatus::Completed
            } else if executing.contains(&key) {
                WorkflowRunActorStatus::Running
            } else if live.contains(&key) || !owned.contains(&key) {
                WorkflowRunActorStatus::Waiting
            } else {
                WorkflowRunActorStatus::Completed
            };
            if actor.status != status {
                actor.status = status;
            }
        }
        run
    }

    fn actors_with_transcript_session(
        actors: &[WorkflowRunActor],
        event_type: &str,
        payload: &Map<String, Value>,
        actor_ref: Option<&InstanceRef>,
        envelope_session_id: Option<&str>,
    ) -> Vec<WorkflowRunActor> {
        let Some(actor_ref) = actor_ref else {
            return actors.to_vec();
        };
        let session_id =
            if event_type == "node-settled" && payload_bool(payload, "cached") == Some(true) {
                bounded_session_value(payload.get("sourceSessionId"))
                    .or_else(|| bounded_session_text(envelope_session_id))
            } else if event_type == "node-dispatched" {
                bounded_session_text(envelope_session_id)
            } else {
                None
            };
        let Some(session_id) = session_id else {
            return actors.to_vec();
        };
        let Some(index) = actors
            .iter()
            .position(|actor| same_instance(&actor.site_id, actor.ordinal, actor_ref))
        else {
            return actors.to_vec();
        };
        if actors[index].session_id.as_deref() == Some(session_id.as_str()) {
            return actors.to_vec();
        }
        let mut next = actors.to_vec();
        next[index].session_id = Some(session_id);
        next
    }

    // ── eviction ────────────────────────────────────────────────────────────────

    fn admits_new_entry(run: &WorkflowRunState, live: bool) -> bool {
        run.truncated != Some(true) || live
    }

    #[derive(Debug, Clone)]
    struct Candidate {
        index: usize,
        phase_name: Option<String>,
        failed: bool,
    }

    #[derive(Debug, Clone)]
    struct Group {
        index: usize,
        phase_name: Option<String>,
        failed: bool,
        node_indexes: Vec<usize>,
        finished: bool,
        idle: bool,
        zero_node: bool,
    }

    fn node_is_failed(node: &WorkflowRunNode) -> bool {
        matches!(
            node.outcome,
            Some(WorkflowRunNodeOutcome::Failed) | Some(WorkflowRunNodeOutcome::Cancelled)
        )
    }

    fn with_room_for_actor(run: &WorkflowRunState, reference: &InstanceRef) -> WorkflowRunState {
        if run.actors.len() < MAX_ACTORS {
            return run.clone();
        }
        if run
            .actors
            .iter()
            .any(|actor| same_instance(&actor.site_id, actor.ordinal, reference))
        {
            return run.clone();
        }
        let groups: Vec<Group> = listed_groups(run)
            .into_iter()
            .filter(|group| group.finished)
            .collect();
        match pick_victim_group(&groups) {
            Some(victim) => evict_group(run, &victim),
            None => run.clone(),
        }
    }

    struct NodeSeat<'a> {
        event_type: &'a str,
        reference: &'a InstanceRef,
        actor_ref: Option<&'a InstanceRef>,
        actor: Option<WorkflowRunActor>,
        born: bool,
        advances_water_mark: bool,
    }

    struct NodeSeating {
        run: WorkflowRunState,
        admit_new: bool,
        activated: bool,
    }

    fn seat_workflow_node(run: &WorkflowRunState, seat: NodeSeat<'_>) -> NodeSeating {
        let by_birth = admits_new_entry(run, seat.born && seat.advances_water_mark);
        if !seat.advances_water_mark {
            return NodeSeating {
                run: run.clone(),
                admit_new: by_birth,
                activated: false,
            };
        }
        if seat.event_type == "node-dispatched" && run.truncated == Some(true) {
            if let Some(actor) = seat.actor.as_ref() {
                return activate_instance(run, seat.reference, actor);
            }
        }
        if seat.born
            && run.truncated == Some(true)
            && seat.actor_ref.is_some_and(|actor_ref| {
                !run.actors
                    .iter()
                    .any(|actor| same_instance(&actor.site_id, actor.ordinal, actor_ref))
            })
        {
            return NodeSeating {
                run: run.clone(),
                admit_new: false,
                activated: false,
            };
        }
        if seat.event_type != "node-queued" {
            return NodeSeating {
                run: run.clone(),
                admit_new: by_birth,
                activated: false,
            };
        }
        NodeSeating {
            run: with_room_for_node(run, seat.reference, seat.actor_ref),
            admit_new: by_birth,
            activated: false,
        }
    }

    fn with_room_for_node(
        run: &WorkflowRunState,
        reference: &InstanceRef,
        owner: Option<&InstanceRef>,
    ) -> WorkflowRunState {
        if run.nodes.len() < MAX_NODES {
            return run.clone();
        }
        if run
            .nodes
            .iter()
            .any(|node| same_instance(&node.site_id, node.ordinal, reference))
        {
            return run.clone();
        }
        let loose: Vec<Candidate> = loose_settled_nodes(run);
        if let Some(position) = pick_victim_index(&loose) {
            return evict_single_node(run, loose[position].index);
        }
        let groups: Vec<Group> = spare_groups(run, owner)
            .into_iter()
            .filter(|group| group.finished)
            .collect();
        match pick_victim_group(&groups) {
            Some(victim) => evict_group(run, &victim),
            None => run.clone(),
        }
    }

    fn activate_instance(
        run: &WorkflowRunState,
        reference: &InstanceRef,
        actor: &WorkflowRunActor,
    ) -> NodeSeating {
        let node_listed = run
            .nodes
            .iter()
            .any(|node| same_instance(&node.site_id, node.ordinal, reference));
        let actor_listed = run
            .actors
            .iter()
            .any(|listed| listed.site_id == actor.site_id && listed.ordinal == actor.ordinal);
        if node_listed && actor_listed {
            return NodeSeating {
                run: run.clone(),
                admit_new: true,
                activated: false,
            };
        }
        let mut next = run.clone();
        if !actor_listed && next.actors.len() >= MAX_ACTORS {
            let Some(victim) = pick_group_victim(&next, None, true) else {
                return NodeSeating {
                    run: run.clone(),
                    admit_new: false,
                    activated: false,
                };
            };
            next = evict_group(&next, &victim);
        }
        if !node_listed && next.nodes.len() >= MAX_NODES {
            let own = own_settled_nodes(&next, actor);
            if let Some(candidate) = own.first() {
                next = evict_single_node(&next, candidate.index);
            } else {
                let loose = loose_settled_nodes(&next);
                if let Some(position) = pick_victim_index(&loose) {
                    next = evict_single_node(&next, loose[position].index);
                } else {
                    let Some(victim) = pick_group_victim(&next, Some(actor), false) else {
                        return NodeSeating {
                            run: run.clone(),
                            admit_new: false,
                            activated: false,
                        };
                    };
                    next = evict_group(&next, &victim);
                }
            }
        }
        if !actor_listed {
            next.actors.push(actor.clone());
            let buckets = add_to_unlisted_bucket(
                next.unlisted_by_phase.as_deref(),
                actor.phase_name.as_deref(),
                UnlistedDelta {
                    actors: -1,
                    ..UnlistedDelta::default()
                },
                MAX_PHASES,
            );
            next = with_unlisted_buckets(next, buckets);
        }
        NodeSeating {
            run: next,
            admit_new: true,
            activated: !node_listed,
        }
    }

    fn absorb_refused_actor(run: &WorkflowRunState, phase_name: Option<&str>) -> WorkflowRunState {
        let buckets = add_to_unlisted_bucket(
            run.unlisted_by_phase.as_deref(),
            phase_name,
            UnlistedDelta {
                actors: 1,
                ..UnlistedDelta::default()
            },
            MAX_PHASES,
        );
        with_unlisted_buckets(run.clone(), buckets)
    }

    fn absorb_refused_settled_node(
        run: &WorkflowRunState,
        node: &WorkflowRunNode,
    ) -> WorkflowRunState {
        let mut buckets = add_to_unlisted_bucket(
            run.unlisted_by_phase.as_deref(),
            node.phase_name.as_deref(),
            UnlistedDelta {
                settled: 1,
                ..UnlistedDelta::default()
            },
            MAX_PHASES,
        );
        let owner = match (&node.actor_site_id, node.actor_ordinal) {
            (Some(site_id), Some(ordinal)) => Some(InstanceRef {
                site_id: site_id.clone(),
                ordinal,
            }),
            _ => None,
        };
        let index = owner.as_ref().and_then(|owner| {
            run.actors
                .iter()
                .position(|actor| same_instance(&actor.site_id, actor.ordinal, owner))
        });
        let actor = index.and_then(|index| run.actors.get(index)).cloned();
        let orphan = actor
            .as_ref()
            .is_some_and(|actor| !owns_listed_node(run, actor));
        if orphan {
            if let Some(actor) = &actor {
                buckets = add_to_unlisted_bucket(
                    buckets.as_deref(),
                    actor.phase_name.as_deref(),
                    UnlistedDelta {
                        actors: 1,
                        actors_settled: 1,
                        actors_failed: if node_is_failed(node) { 1 } else { 0 },
                        settled: 0,
                    },
                    MAX_PHASES,
                );
            }
        }
        let mut next = run.clone();
        if orphan {
            if let Some(index) = index {
                next.actors.remove(index);
            }
        }
        with_unlisted_buckets(next, buckets)
    }

    fn pick_group_victim(
        run: &WorkflowRunState,
        owner: Option<&WorkflowRunActor>,
        allow_zero_node: bool,
    ) -> Option<Group> {
        let groups = spare_groups(
            run,
            owner
                .map(|owner| InstanceRef {
                    site_id: owner.site_id.clone(),
                    ordinal: owner.ordinal,
                })
                .as_ref(),
        );
        let finished: Vec<Group> = groups
            .iter()
            .filter(|group| group.finished)
            .cloned()
            .collect();
        if let Some(victim) = pick_victim_group(&finished) {
            return Some(victim);
        }
        if let Some(victim) = groups.iter().rev().find(|group| group.idle) {
            return Some(victim.clone());
        }
        if allow_zero_node {
            return groups.iter().rev().find(|group| group.zero_node).cloned();
        }
        None
    }

    fn spare_groups(run: &WorkflowRunState, owner: Option<&InstanceRef>) -> Vec<Group> {
        let groups = listed_groups(run);
        match owner {
            None => groups,
            Some(owner) => groups
                .into_iter()
                .filter(|group| {
                    run.actors
                        .get(group.index)
                        .is_none_or(|actor| !same_instance(&actor.site_id, actor.ordinal, owner))
                })
                .collect(),
        }
    }

    fn listed_groups(run: &WorkflowRunState) -> Vec<Group> {
        struct OwnedBucket {
            node_indexes: Vec<usize>,
            live: bool,
            queued: bool,
            failed: bool,
        }
        let mut owned: HashMap<String, OwnedBucket> = HashMap::new();
        for (index, node) in run.nodes.iter().enumerate() {
            let (Some(site_id), Some(ordinal)) = (&node.actor_site_id, node.actor_ordinal) else {
                continue;
            };
            let key = instance_key(site_id, ordinal);
            let bucket = owned.entry(key).or_insert_with(|| OwnedBucket {
                node_indexes: Vec::new(),
                live: false,
                queued: false,
                failed: false,
            });
            bucket.node_indexes.push(index);
            match node.phase {
                WorkflowRunNodePhase::Queued => bucket.queued = true,
                WorkflowRunNodePhase::Settled => {}
                _ => bucket.live = true,
            }
            if node_is_failed(node) {
                bucket.failed = true;
            }
        }
        let mut groups = Vec::new();
        for (index, actor) in run.actors.iter().enumerate() {
            let bucket = owned.get(&instance_key(&actor.site_id, actor.ordinal));
            if bucket.is_some_and(|bucket| bucket.live) {
                continue;
            }
            groups.push(Group {
                index,
                phase_name: actor.phase_name.clone(),
                failed: bucket.is_some_and(|bucket| bucket.failed),
                node_indexes: bucket
                    .map(|bucket| bucket.node_indexes.clone())
                    .unwrap_or_default(),
                finished: bucket.is_some_and(|bucket| !bucket.queued),
                idle: bucket.is_some_and(|bucket| bucket.queued),
                zero_node: bucket.is_none(),
            });
        }
        groups
    }

    fn loose_settled_nodes(run: &WorkflowRunState) -> Vec<Candidate> {
        let mut candidates = Vec::new();
        for (index, node) in run.nodes.iter().enumerate() {
            if node.actor_site_id.is_some() || node.phase != WorkflowRunNodePhase::Settled {
                continue;
            }
            candidates.push(Candidate {
                index,
                phase_name: node.phase_name.clone(),
                failed: node_is_failed(node),
            });
        }
        candidates
    }

    fn own_settled_nodes(run: &WorkflowRunState, owner: &WorkflowRunActor) -> Vec<Candidate> {
        let mut candidates = Vec::new();
        for (index, node) in run.nodes.iter().enumerate() {
            if node.actor_site_id.as_deref() != Some(owner.site_id.as_str())
                || node.actor_ordinal != Some(owner.ordinal)
                || node.phase != WorkflowRunNodePhase::Settled
            {
                continue;
            }
            candidates.push(Candidate {
                index,
                phase_name: node.phase_name.clone(),
                failed: node_is_failed(node),
            });
        }
        candidates
    }

    fn owns_listed_node(run: &WorkflowRunState, actor: &WorkflowRunActor) -> bool {
        run.nodes.iter().any(|node| {
            node.actor_site_id.as_deref() == Some(actor.site_id.as_str())
                && node.actor_ordinal == Some(actor.ordinal)
        })
    }

    fn pick_victim_index(candidates: &[Candidate]) -> Option<usize> {
        if candidates.is_empty() {
            return None;
        }
        let unfailed: Vec<usize> = candidates
            .iter()
            .enumerate()
            .filter(|(_, candidate)| !candidate.failed)
            .map(|(index, _)| index)
            .collect();
        let pool: Vec<usize> = if unfailed.is_empty() {
            (0..candidates.len()).collect()
        } else {
            unfailed
        };
        let mut crowd: HashMap<String, usize> = HashMap::new();
        for index in &pool {
            let key = candidates[*index].phase_name.clone().unwrap_or_default();
            *crowd.entry(key).or_insert(0) += 1;
        }
        let mut best = pool[0];
        let mut best_crowd = *crowd
            .get(&candidates[best].phase_name.clone().unwrap_or_default())
            .unwrap_or(&0);
        for index in pool {
            let size = *crowd
                .get(&candidates[index].phase_name.clone().unwrap_or_default())
                .unwrap_or(&0);
            // Only a strictly more crowded phase displaces the current pick, so ties keep
            // the earliest table position.
            if size > best_crowd {
                best = index;
                best_crowd = size;
            }
        }
        Some(best)
    }

    fn pick_victim_group(groups: &[Group]) -> Option<Group> {
        if groups.is_empty() {
            return None;
        }
        let candidates: Vec<Candidate> = groups
            .iter()
            .map(|group| Candidate {
                index: group.index,
                phase_name: group.phase_name.clone(),
                failed: group.failed,
            })
            .collect();
        let position = pick_victim_index(&candidates)?;
        groups.get(position).cloned()
    }

    fn evict_group(run: &WorkflowRunState, group: &Group) -> WorkflowRunState {
        let Some(actor) = run.actors.get(group.index) else {
            return run.clone();
        };
        let evicted: Vec<WorkflowRunNode> = group
            .node_indexes
            .iter()
            .filter_map(|index| run.nodes.get(*index).cloned())
            .collect();
        let mut next = with_unlisted_evictions(
            run,
            &evicted,
            Some(UnlistedDelta {
                actors: 1,
                actors_settled: if group.finished { 1 } else { 0 },
                actors_failed: if group.finished && group.failed { 1 } else { 0 },
                settled: 0,
            }),
            actor.phase_name.as_deref(),
        );
        next.actors.remove(group.index);
        let dropped: HashSet<usize> = group.node_indexes.iter().copied().collect();
        next.nodes = run
            .nodes
            .iter()
            .enumerate()
            .filter(|(index, _)| !dropped.contains(index))
            .map(|(_, node)| node.clone())
            .collect();
        next.truncated = Some(true);
        next
    }

    fn evict_single_node(run: &WorkflowRunState, index: usize) -> WorkflowRunState {
        let Some(node) = run.nodes.get(index).cloned() else {
            return run.clone();
        };
        let mut next = with_unlisted_evictions(run, &[node], None, None);
        next.nodes.remove(index);
        next.truncated = Some(true);
        next
    }

    fn with_unlisted_evictions(
        run: &WorkflowRunState,
        nodes: &[WorkflowRunNode],
        agent: Option<UnlistedDelta>,
        agent_phase_name: Option<&str>,
    ) -> WorkflowRunState {
        let mut buckets = run.unlisted_by_phase.clone();
        if let Some(agent) = agent {
            buckets =
                add_to_unlisted_bucket(buckets.as_deref(), agent_phase_name, agent, MAX_PHASES);
        }
        let mut settled_count = 0usize;
        for node in nodes {
            if node.phase != WorkflowRunNodePhase::Settled {
                continue;
            }
            settled_count += 1;
            buckets = add_to_unlisted_bucket(
                buckets.as_deref(),
                node.phase_name.as_deref(),
                UnlistedDelta {
                    settled: 1,
                    ..UnlistedDelta::default()
                },
                MAX_PHASES,
            );
        }
        let settled_total = run.usage.nodes_unlisted_settled.unwrap_or(0) + settled_count as i64;
        let mut next = run.clone();
        next.usage.nodes_unlisted =
            Some(run.usage.nodes_unlisted.unwrap_or(0) + nodes.len() as i64);
        next.usage.nodes_unlisted_settled = if settled_total > 0 {
            Some(settled_total)
        } else {
            None
        };
        with_unlisted_buckets(next, buckets)
    }

    // ── node progress / phases / holes ──────────────────────────────────────────

    fn reduce_run_launched(
        mut run: WorkflowRunState,
        payload: &Map<String, Value>,
    ) -> WorkflowRunState {
        let Some(raw_names) = payload.get("phaseNames").and_then(Value::as_array) else {
            return run;
        };
        let mut phase_names: Vec<String> = Vec::new();
        for raw in raw_names {
            let Some(name) = raw.as_str() else {
                continue;
            };
            let name = bounded(name, MAX_PHASE_NAME_LENGTH);
            if name.is_empty() {
                continue;
            }
            phase_names.push(name);
            if phase_names.len() >= MAX_PHASES {
                break;
            }
        }
        if phase_names.is_empty() {
            return run;
        }
        let phase_alongside =
            read_phase_alongside(payload.get("phaseAlongside"), phase_names.len());
        let phase_holes = read_phase_holes(payload.get("holes"), phase_names.len());
        run.phase_names = Some(phase_names);
        if let Some(phase_alongside) = phase_alongside {
            run.phase_alongside = Some(phase_alongside);
        }
        if let Some(phase_holes) = phase_holes {
            run.phase_holes = Some(phase_holes);
        }
        run
    }

    fn read_phase_alongside(raw: Option<&Value>, count: usize) -> Option<Vec<Vec<i64>>> {
        let raw = raw.and_then(Value::as_array)?;
        let mut out: Vec<Vec<i64>> = Vec::new();
        let mut any = false;
        for index in 0..count {
            let mut indexes: Vec<i64> = Vec::new();
            if let Some(entry) = raw.get(index).and_then(Value::as_array) {
                for value in entry {
                    let Some(value) = value
                        .as_f64()
                        .filter(|value| value.is_finite() && value.fract() == 0.0)
                    else {
                        continue;
                    };
                    let value = value as i64;
                    if value < 0 || value >= count as i64 || value == index as i64 {
                        continue;
                    }
                    if indexes.contains(&value) {
                        continue;
                    }
                    indexes.push(value);
                    if indexes.len() >= MAX_PHASES {
                        break;
                    }
                }
            }
            if !indexes.is_empty() {
                any = true;
            }
            out.push(indexes);
        }
        if any {
            Some(out)
        } else {
            None
        }
    }

    fn read_phase_holes(raw: Option<&Value>, count: usize) -> Option<Vec<i64>> {
        let raw = raw.and_then(Value::as_array)?;
        let mut out: Vec<i64> = Vec::new();
        for value in raw {
            let Some(value) = value
                .as_f64()
                .filter(|value| value.is_finite() && value.fract() == 0.0)
            else {
                continue;
            };
            let value = value as i64;
            if value < 0 || value >= count as i64 || out.contains(&value) {
                continue;
            }
            out.push(value);
            if out.len() >= MAX_PHASES {
                break;
            }
        }
        if out.is_empty() {
            None
        } else {
            Some(out)
        }
    }

    fn read_phase_names(raw: Option<&Value>) -> Option<Vec<String>> {
        let raw = raw.and_then(Value::as_array)?;
        let mut names: Vec<String> = Vec::new();
        for value in raw {
            let Some(name) = value.as_str() else {
                continue;
            };
            let name = bounded(name, MAX_PHASE_NAME_LENGTH);
            if name.is_empty() {
                continue;
            }
            names.push(name);
            if names.len() >= MAX_PHASES {
                break;
            }
        }
        if names.is_empty() {
            None
        } else {
            Some(names)
        }
    }

    fn reduce_phase_entered(
        mut run: WorkflowRunState,
        payload: &Map<String, Value>,
    ) -> WorkflowRunState {
        let Some(raw) = payload.get("name").and_then(Value::as_str) else {
            return run;
        };
        let name = bounded(raw, MAX_PHASE_NAME_LENGTH);
        if name.is_empty() {
            return run;
        }
        let ordinal = positive_integer(payload_number(payload, "ordinal")).unwrap_or(1);
        let existing = run.phases.clone().unwrap_or_default();
        let mut truncated = run.truncated == Some(true);
        let phases = if let Some(index) = existing.iter().position(|phase| phase.name == name) {
            let current = &existing[index];
            if current.rounds >= ordinal {
                existing.clone()
            } else {
                let mut next = existing.clone();
                next[index] = WorkflowRunPhase {
                    name: name.clone(),
                    rounds: ordinal,
                };
                next
            }
        } else if existing.len() >= MAX_PHASES {
            truncated = true;
            existing.clone()
        } else {
            let mut next = existing.clone();
            next.push(WorkflowRunPhase {
                name: name.clone(),
                rounds: ordinal,
            });
            next
        };
        run.phases = Some(phases);
        run.current_phase = Some(name);
        if truncated {
            run.truncated = Some(true);
        }
        run
    }

    fn read_epoch(value: Option<&Value>) -> Option<i64> {
        value
            .and_then(Value::as_f64)
            .filter(|value| value.is_finite() && *value >= 0.0)
            .map(|value| value.floor() as i64)
    }

    fn bounded_hole_prompt(raw: Option<String>) -> Option<String> {
        raw.map(|value| truncate_with_ellipsis(&value, MAX_HOLE_PROMPT_LENGTH))
    }

    fn reduce_hole_reached(
        mut run: WorkflowRunState,
        payload: &Map<String, Value>,
    ) -> WorkflowRunState {
        let instance = payload.get("instance").and_then(Value::as_object);
        let Some(instance) = instance else {
            return run;
        };
        let site_id = non_empty_str(instance.get("siteId"));
        let ordinal = instance
            .get("ordinal")
            .and_then(Value::as_f64)
            .filter(|value| value.is_finite() && value.fract() == 0.0)
            .map(|value| value as i64)
            .unwrap_or(0);
        let name = bounded_phase_name(payload_string(payload, "name"));
        let (Some(site_id), Some(name)) = (site_id, name) else {
            return run;
        };
        let hole_type =
            payload_string(payload, "type").map(|value| bounded(&value, MAX_HOLE_TYPE_LENGTH));
        let prompt = bounded_hole_prompt(payload_string(payload, "prompt"));
        let since =
            read_epoch(payload.get("reachedAt")).or_else(|| read_epoch(payload.get("since")));
        let entry = WorkflowRunHole {
            site_id: site_id.clone(),
            ordinal,
            name,
            hole_type: hole_type.clone(),
            prompt: prompt.clone(),
            state: WorkflowRunHoleState::Waiting,
            since,
            filled_at: None,
            filled_by: None,
        };
        let existing = run.holes.clone().unwrap_or_default();
        if let Some(index) = existing.iter().position(|hole| hole.site_id == site_id) {
            let previous = &existing[index];
            let merged = WorkflowRunHole {
                hole_type: if hole_type.is_none() {
                    previous.hole_type.clone()
                } else {
                    hole_type
                },
                prompt: if prompt.is_none() {
                    previous.prompt.clone()
                } else {
                    prompt
                },
                ..entry
            };
            let mut next = existing;
            next[index] = merged;
            run.holes = Some(next);
            return run;
        }
        if existing.len() >= MAX_HOLES {
            run.truncated = Some(true);
            return run;
        }
        let mut next = existing;
        next.push(entry);
        run.holes = Some(next);
        run
    }

    fn reduce_hole_filled(
        mut run: WorkflowRunState,
        payload: &Map<String, Value>,
    ) -> WorkflowRunState {
        let Some(site_id) = payload_string(payload, "siteId") else {
            return run;
        };
        let filled_at = read_epoch(payload.get("filledAt"));
        let filled_by = payload_string(payload, "filledBy").map(|value| bounded(&value, 128));
        let existing = run.holes.clone().unwrap_or_default();
        if let Some(index) = existing.iter().position(|hole| hole.site_id == site_id) {
            let reached = &existing[index];
            let filled = WorkflowRunHole {
                site_id: reached.site_id.clone(),
                ordinal: reached.ordinal,
                name: reached.name.clone(),
                hole_type: reached.hole_type.clone(),
                // The prompt exists only for the waiting body; a filled hole drops it.
                prompt: None,
                state: WorkflowRunHoleState::Filled,
                since: reached.since,
                filled_at: filled_at.or(reached.filled_at),
                filled_by: filled_by.or_else(|| reached.filled_by.clone()),
            };
            let mut next = existing;
            next[index] = filled;
            run.holes = Some(next);
        }
        let Some(phase_names) = read_phase_names(payload.get("phaseNames")) else {
            return run;
        };
        let phase_holes = read_phase_holes(payload.get("holes"), phase_names.len());
        let phase_alongside = shift_phase_alongside(&run, &phase_names);
        run.phase_names = Some(phase_names);
        run.phase_alongside = phase_alongside;
        run.phase_holes = phase_holes;
        run
    }

    fn shift_phase_alongside(run: &WorkflowRunState, names: &[String]) -> Option<Vec<Vec<i64>>> {
        let old = run.phase_names.as_ref()?;
        let alongside = run.phase_alongside.as_ref()?;
        let inserted = names.len() as i64 - old.len() as i64;
        if inserted < 0 {
            return None;
        }
        let mut h: i64 = -1;
        for index in 0..old.len() {
            if old[index] != names[index] {
                break;
            }
            h = index as i64;
        }
        if h < 0 {
            return None;
        }
        for index in (h + 1) as usize..old.len() {
            if old[index] != names[index + inserted as usize] {
                return None;
            }
        }
        let shift = |index: i64| if index <= h { index } else { index + inserted };
        let mut out: Vec<Vec<i64>> = Vec::new();
        for index in 0..names.len() {
            let source = if index as i64 <= h {
                index
            } else {
                (index as i64 - inserted) as usize
            };
            let entry = if index as i64 > h && (index as i64) <= h + inserted {
                Vec::new()
            } else {
                alongside.get(source).cloned().unwrap_or_default()
            };
            out.push(entry.into_iter().map(shift).collect());
        }
        if out.iter().any(|entry| !entry.is_empty()) {
            Some(out)
        } else {
            None
        }
    }

    fn without_waiting_holes(mut run: WorkflowRunState) -> WorkflowRunState {
        let Some(holes) = run.holes.as_ref() else {
            return run;
        };
        let kept: Vec<WorkflowRunHole> = holes
            .iter()
            .filter(|hole| hole.state == WorkflowRunHoleState::Filled)
            .cloned()
            .collect();
        if kept.len() == holes.len() {
            return run;
        }
        run.holes = if kept.is_empty() { None } else { Some(kept) };
        run
    }

    // ── artifacts / report previews ─────────────────────────────────────────────

    fn workflow_artifact_summary(value: Option<&Value>) -> Option<WorkflowRunArtifactSummary> {
        let record = plain_record(value)?;
        let id = non_empty_str(record.get("id"))?;
        let kind = match record.get("kind").and_then(Value::as_str)? {
            "file" => WorkflowRunArtifactKind::File,
            "markdown" => WorkflowRunArtifactKind::Markdown,
            "chart" => WorkflowRunArtifactKind::Chart,
            "table" => WorkflowRunArtifactKind::Table,
            "metrics" => WorkflowRunArtifactKind::Metrics,
            "board" => WorkflowRunArtifactKind::Board,
            _ => return None,
        };
        let version = record
            .get("version")
            .and_then(Value::as_f64)
            .filter(|value| value.is_finite() && value.fract() == 0.0 && *value >= 1.0)?;
        let title = non_empty_str(record.get("title"))
            .map(|value| bounded(&value, MAX_ARTIFACT_TITLE_LENGTH));
        let content_type =
            non_empty_str(record.get("contentType")).map(|value| bounded(&value, 128));
        let bytes = record
            .get("bytes")
            .and_then(Value::as_f64)
            .filter(|value| value.is_finite() && value.fract() == 0.0 && *value >= 0.0)
            .map(|value| value as i64);
        Some(WorkflowRunArtifactSummary {
            id: bounded(&id, MAX_ARTIFACT_ID_LENGTH),
            kind,
            title,
            version: (version as i64).min(MAX_ARTIFACT_VERSIONS),
            content_type,
            bytes,
            item_count: None,
            primary: if record.get("primary").and_then(Value::as_bool) == Some(true) {
                Some(true)
            } else {
                None
            },
        })
    }

    /// `serializeWorkflowArtifact`: strings stay as-is, everything else is pretty JSON.
    /// (serde_json without `preserve_order` emits object keys sorted rather than in
    /// insertion order; values are otherwise identical.)
    fn serialize_workflow_artifact(value: Option<&Value>) -> Option<String> {
        let value = value?;
        if let Some(text) = value.as_str() {
            return Some(text.to_string());
        }
        match serde_json::to_string_pretty(value) {
            Ok(text) => Some(text),
            Err(_) => Some(value.to_string()),
        }
    }

    fn workflow_report_preview(item: Option<&Value>) -> String {
        let text = serialize_workflow_artifact(item).unwrap_or_default();
        truncate_with_ellipsis(&text, MAX_REPORT_PREVIEW_LENGTH)
    }

    // ── diff ────────────────────────────────────────────────────────────────────

    pub(super) fn diff_workflow_runs_state(
        prior: Option<&WorkflowRunsState>,
        next: &WorkflowRunsState,
    ) -> Vec<ConversationDelta> {
        let prior_runs: &[WorkflowRunState] =
            prior.map(|state| state.runs.as_slice()).unwrap_or(&[]);
        let next_ids: HashSet<&str> = next.runs.iter().map(|run| run.run_id.as_str()).collect();
        let mut ops: Vec<ConversationDelta> = Vec::new();
        // Evictions first, in prior order: the client drops departed runs before applying
        // the increments that target the surviving table.
        for run in prior_runs {
            if next_ids.contains(run.run_id.as_str()) {
                continue;
            }
            ops.push(ConversationDelta::WorkflowRunRemoved {
                run_id: run.run_id.clone(),
                revision: next.revision as f64,
            });
        }
        for run in &next.runs {
            let before = prior_runs
                .iter()
                .find(|candidate| candidate.run_id == run.run_id);
            if before == Some(run) {
                continue;
            }
            match diff_workflow_run(before, run, next.revision as f64) {
                WorkflowRunDiff::Unchanged => {}
                WorkflowRunDiff::Delta(delta) => ops.push(*delta),
                WorkflowRunDiff::Resync => return whole_state_patch(next),
            }
        }
        if ops.is_empty() && prior.map(|state| state.revision).unwrap_or(-1) != next.revision {
            return whole_state_patch(next);
        }
        ops
    }

    fn whole_state_patch(next: &WorkflowRunsState) -> Vec<ConversationDelta> {
        vec![ConversationDelta::StateUpdated {
            patch: StatePatch {
                workflow_runs: Some(next.clone()),
                ..StatePatch::default()
            },
        }]
    }

    enum WorkflowRunDiff {
        Unchanged,
        Delta(Box<ConversationDelta>),
        Resync,
    }

    fn opt_json<T: Serialize>(value: Option<&T>) -> Option<Value> {
        value.and_then(|value| serde_json::to_value(value).ok())
    }

    fn header_value(run: &WorkflowRunState, key: &str) -> Option<Value> {
        match key {
            "runId" => Some(Value::String(run.run_id.clone())),
            "toolCallId" => opt_json(run.tool_call_id.as_ref()),
            "status" => serde_json::to_value(run.status).ok(),
            "stopReason" => opt_json(run.stop_reason.as_ref()),
            "resumedFrom" => opt_json(run.resumed_from.as_ref()),
            "supersededBy" => opt_json(run.superseded_by.as_ref()),
            "usage" => serde_json::to_value(&run.usage).ok(),
            "error" => opt_json(run.error.as_ref()),
            "resumable" => run.resumable.map(Value::Bool),
            "resultPreview" => opt_json(run.result_preview.as_ref()),
            "reports" => opt_json(run.reports.as_ref()),
            "pendingQuestions" => opt_json(run.pending_questions.as_ref()),
            "concurrency" => opt_json(run.concurrency.as_ref()),
            "concurrencyCeiling" => run.concurrency_ceiling.map(Value::from),
            "subagentModel" => opt_json(run.subagent_model.as_ref()),
            "artifacts" => opt_json(run.artifacts.as_ref()),
            "phases" => opt_json(run.phases.as_ref()),
            "currentPhase" => opt_json(run.current_phase.as_ref()),
            "phaseNames" => opt_json(run.phase_names.as_ref()),
            "phaseAlongside" => opt_json(run.phase_alongside.as_ref()),
            "phaseHoles" => opt_json(run.phase_holes.as_ref()),
            "holes" => opt_json(run.holes.as_ref()),
            "unlistedByPhase" => opt_json(run.unlisted_by_phase.as_ref()),
            "truncated" => run.truncated.map(Value::Bool),
            "lastEventSequence" => Some(Value::from(run.last_event_sequence)),
            _ => None,
        }
    }

    fn diff_workflow_run(
        before: Option<&WorkflowRunState>,
        run: &WorkflowRunState,
        revision: f64,
    ) -> WorkflowRunDiff {
        let mut patch = Map::new();
        let mut cleared: Vec<String> = Vec::new();
        let Some(before) = before else {
            // Birth: the full header (including runId, which lets the client decide that
            // this op may create the table) plus the entries.
            for key in WORKFLOW_RUN_HEADER_KEYS {
                if let Some(value) = header_value(run, key) {
                    patch.insert(key.to_string(), value);
                }
            }
            return WorkflowRunDiff::Delta(Box::new(ConversationDelta::WorkflowRunUpdated {
                run_id: run.run_id.clone(),
                revision,
                run: Some(Value::Object(patch)),
                cleared: None,
                removed_actors: None,
                removed_nodes: None,
                actors: if run.actors.is_empty() {
                    None
                } else {
                    Some(run.actors.clone())
                },
                nodes: if run.nodes.is_empty() {
                    None
                } else {
                    Some(run.nodes.clone())
                },
            }));
        };
        for key in WORKFLOW_RUN_HEADER_KEYS {
            let left = header_value(before, key);
            let right = header_value(run, key);
            if left == right {
                continue;
            }
            match right {
                None => cleared.push(key.to_string()),
                Some(value) => {
                    patch.insert(key.to_string(), value);
                }
            }
        }
        let actors = diff_workflow_run_entries(&before.actors, &run.actors);
        let nodes = diff_workflow_run_entries(&before.nodes, &run.nodes);
        let (removed_actors, changed_actors) = match actors {
            EntryDiff::Resync => return WorkflowRunDiff::Resync,
            EntryDiff::Unchanged => (Vec::new(), Vec::new()),
            EntryDiff::Changed { removed, changed } => (removed, changed),
        };
        let (removed_nodes, changed_nodes) = match nodes {
            EntryDiff::Resync => return WorkflowRunDiff::Resync,
            EntryDiff::Unchanged => (Vec::new(), Vec::new()),
            EntryDiff::Changed { removed, changed } => (removed, changed),
        };
        let changed_header = !patch.is_empty() || !cleared.is_empty();
        if !changed_header
            && removed_actors.is_empty()
            && changed_actors.is_empty()
            && removed_nodes.is_empty()
            && changed_nodes.is_empty()
        {
            return WorkflowRunDiff::Unchanged;
        }
        WorkflowRunDiff::Delta(Box::new(ConversationDelta::WorkflowRunUpdated {
            run_id: run.run_id.clone(),
            revision,
            run: if patch.is_empty() {
                None
            } else {
                Some(Value::Object(patch))
            },
            cleared: if cleared.is_empty() {
                None
            } else {
                Some(cleared)
            },
            removed_actors: if removed_actors.is_empty() {
                None
            } else {
                Some(removed_actors)
            },
            removed_nodes: if removed_nodes.is_empty() {
                None
            } else {
                Some(removed_nodes)
            },
            actors: if changed_actors.is_empty() {
                None
            } else {
                Some(changed_actors)
            },
            nodes: if changed_nodes.is_empty() {
                None
            } else {
                Some(changed_nodes)
            },
        }))
    }

    enum EntryDiff<T> {
        Unchanged,
        Changed {
            removed: Vec<WorkflowRunEntryRef>,
            changed: Vec<T>,
        },
        Resync,
    }

    fn diff_workflow_run_entries<T: WorkflowEntry + PartialEq>(
        before: &[T],
        after: &[T],
    ) -> EntryDiff<T> {
        if before == after {
            return EntryDiff::Unchanged;
        }
        if before.len() <= after.len() {
            let mut changed: Vec<T> = Vec::new();
            let mut aligned = true;
            for (index, entry) in after.iter().enumerate() {
                let Some(previous) = before.get(index) else {
                    changed.push(entry.clone());
                    continue;
                };
                if previous == entry {
                    continue;
                }
                if previous.site_id() != entry.site_id() || previous.ordinal() != entry.ordinal() {
                    aligned = false;
                    break;
                }
                changed.push(entry.clone());
            }
            if aligned {
                return if changed.is_empty() {
                    EntryDiff::Unchanged
                } else {
                    EntryDiff::Changed {
                        removed: Vec::new(),
                        changed,
                    }
                };
            }
        }
        diff_workflow_run_entries_by_key(before, after)
    }

    fn diff_workflow_run_entries_by_key<T: WorkflowEntry + PartialEq>(
        before: &[T],
        after: &[T],
    ) -> EntryDiff<T> {
        let survives: HashSet<String> = after
            .iter()
            .map(|entry| instance_key(entry.site_id(), entry.ordinal()))
            .collect();
        let mut removed: Vec<WorkflowRunEntryRef> = Vec::new();
        let mut survivors: Vec<T> = Vec::new();
        for entry in before {
            if survives.contains(&instance_key(entry.site_id(), entry.ordinal())) {
                survivors.push(entry.clone());
            } else {
                removed.push(WorkflowRunEntryRef {
                    site_id: entry.site_id().to_string(),
                    ordinal: entry.ordinal(),
                });
            }
        }
        if survivors.len() > after.len() {
            return EntryDiff::Resync;
        }
        let mut changed: Vec<T> = Vec::new();
        for (index, entry) in after.iter().enumerate() {
            let Some(previous) = survivors.get(index) else {
                changed.push(entry.clone());
                continue;
            };
            // Survivors must still sit on the next table's prefix; anything else is a
            // reorder, which the wire cannot express.
            if previous.site_id() != entry.site_id() || previous.ordinal() != entry.ordinal() {
                return EntryDiff::Resync;
            }
            if previous == entry {
                continue;
            }
            changed.push(entry.clone());
        }
        if removed.is_empty() && changed.is_empty() {
            EntryDiff::Unchanged
        } else {
            EntryDiff::Changed { removed, changed }
        }
    }
}
