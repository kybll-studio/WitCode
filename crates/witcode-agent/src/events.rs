//! Session event model and payloads mirrored from
//! `contracts/src/events/session.events.ts` (camelCase wire fields, `type`
//! discriminator, append-only sequence numbers).

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::compact::{
    CompactBoundaryPayload, CompactPhase, CompactReason, CompactTimelineDisplay,
    CompactTimelinePayload, CompactTimelineStatus, CompactTrigger, MicrocompactBoundaryPayload,
};
use crate::error::ErrorPayload;
use crate::permission::{
    PermissionApprovalMode, PermissionDecision, PermissionOptionsPolicy, PermissionUpdate,
};
use crate::turn::{TurnAttachment, TurnResultType};
use crate::types::{
    create_event_id, EventId, ModelRole, ModelUsage, ModelUsageSummary, RiskLevel, SessionId,
    ToolSideEffectScope, TraceId, TurnId,
};

/// Upstream `SessionEventType` wire values.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionEventType {
    SessionCreated,
    SessionResumed,
    SessionForked,
    WorktreeCreated,
    SessionCompacted,
    SessionTitleUpdated,
    SessionModeChanged,
    SessionEnded,
    TurnStarted,
    TurnInputReceived,
    TurnSteerQueued,
    TurnSteerDeliveryChanged,
    TurnSteerDispatchChanged,
    TurnSteerEditLockChanged,
    TurnSteerDrained,
    TurnSteerRejected,
    TurnSteerDiscarded,
    SessionInputPromoted,
    TurnSteerReordered,
    QueueAutoDrainChanged,
    FollowupModeChanged,
    TurnComplete,
    TurnError,
    UserMessage,
    AssistantMessage,
    AssistantFeedbackUpdated,
    HighspeedMetricsUpdated,
    SystemMessage,
    ModelRequest,
    ModelSelected,
    TurnExecutionModelFallback,
    ModelStreaming,
    StreamingToolLedgerUpdated,
    StreamRecoveryAnchorCreated,
    StreamRecoveryStarted,
    StreamRecoveryAnchorSelected,
    StreamRecoveryTailDiscarded,
    StreamRecoveryRetryStarted,
    StreamRecoveryBlocked,
    ModelNetworkStatus,
    ModelAnomalyWarning,
    NetworkRequestStatus,
    ModelComplete,
    ModelError,
    ToolCallScheduled,
    ToolCallStarted,
    ToolCallProgress,
    ToolCallResult,
    ToolCallError,
    ToolBatchComplete,
    BackgroundTaskStarted,
    BackgroundTaskUpdated,
    BackgroundTaskCompleted,
    DynamicWorkflowRunProgress,
    PermissionRequested,
    PluginInstallRequested,
    PluginInstallResolved,
    PermissionResolved,
    PermissionDenied,
    PluginUiResourceUpdated,
    PluginUiResourceListChanged,
    PluginUiInstanceClosed,
    PluginUiAppToolCallRequested,
    UserInputAutoResolutionUpdated,
    WorkspaceHookReviewRequested,
    WorkspaceHookReviewSettled,
    WorkspaceHookReviewSuperseded,
    WorkspaceHookAdmissionUpdated,
    WorkspaceMcpAdmissionUpdated,
    HookRunStarted,
    HookRunProgress,
    HookRunCompleted,
    HookRunFailed,
    HookRunBlocked,
    CompactStarted,
    CompactCompleted,
    CompactFailed,
    CompactBoundary,
    MicrocompactBoundary,
    RewindTriggered,
    CheckpointCreated,
    WorkspaceFileChangeSummary,
    TargetChanged,
    TargetCompletionVerification,
    SubagentSpawned,
    SubagentMessage,
    SubagentStopped,
    Interrupt,
    Cancel,
    Resume,
    Error,
}

impl SessionEventType {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::SessionCreated => "session_created",
            Self::SessionResumed => "session_resumed",
            Self::SessionForked => "session_forked",
            Self::WorktreeCreated => "worktree_created",
            Self::SessionCompacted => "session_compacted",
            Self::SessionTitleUpdated => "session_title_updated",
            Self::SessionModeChanged => "session_mode_changed",
            Self::SessionEnded => "session_ended",
            Self::TurnStarted => "turn_started",
            Self::TurnInputReceived => "turn_input_received",
            Self::TurnSteerQueued => "turn_steer_queued",
            Self::TurnSteerDeliveryChanged => "turn_steer_delivery_changed",
            Self::TurnSteerDispatchChanged => "turn_steer_dispatch_changed",
            Self::TurnSteerEditLockChanged => "turn_steer_edit_lock_changed",
            Self::TurnSteerDrained => "turn_steer_drained",
            Self::TurnSteerRejected => "turn_steer_rejected",
            Self::TurnSteerDiscarded => "turn_steer_discarded",
            Self::SessionInputPromoted => "session_input_promoted",
            Self::TurnSteerReordered => "turn_steer_reordered",
            Self::QueueAutoDrainChanged => "queue_auto_drain_changed",
            Self::FollowupModeChanged => "followup_mode_changed",
            Self::TurnComplete => "turn_complete",
            Self::TurnError => "turn_error",
            Self::UserMessage => "user_message",
            Self::AssistantMessage => "assistant_message",
            Self::AssistantFeedbackUpdated => "assistant_feedback_updated",
            Self::HighspeedMetricsUpdated => "highspeed_metrics_updated",
            Self::SystemMessage => "system_message",
            Self::ModelRequest => "model_request",
            Self::ModelSelected => "model_selected",
            Self::TurnExecutionModelFallback => "turn_execution_model_fallback",
            Self::ModelStreaming => "model_streaming",
            Self::StreamingToolLedgerUpdated => "streaming_tool_ledger_updated",
            Self::StreamRecoveryAnchorCreated => "stream_recovery_anchor_created",
            Self::StreamRecoveryStarted => "stream_recovery_started",
            Self::StreamRecoveryAnchorSelected => "stream_recovery_anchor_selected",
            Self::StreamRecoveryTailDiscarded => "stream_recovery_tail_discarded",
            Self::StreamRecoveryRetryStarted => "stream_recovery_retry_started",
            Self::StreamRecoveryBlocked => "stream_recovery_blocked",
            Self::ModelNetworkStatus => "model_network_status",
            Self::ModelAnomalyWarning => "model_anomaly_warning",
            Self::NetworkRequestStatus => "network_request_status",
            Self::ModelComplete => "model_complete",
            Self::ModelError => "model_error",
            Self::ToolCallScheduled => "tool_call_scheduled",
            Self::ToolCallStarted => "tool_call_started",
            Self::ToolCallProgress => "tool_call_progress",
            Self::ToolCallResult => "tool_call_result",
            Self::ToolCallError => "tool_call_error",
            Self::ToolBatchComplete => "tool_batch_complete",
            Self::BackgroundTaskStarted => "background_task_started",
            Self::BackgroundTaskUpdated => "background_task_updated",
            Self::BackgroundTaskCompleted => "background_task_completed",
            Self::DynamicWorkflowRunProgress => "dynamic_workflow_run_progress",
            Self::PermissionRequested => "permission_requested",
            Self::PluginInstallRequested => "plugin_install_requested",
            Self::PluginInstallResolved => "plugin_install_resolved",
            Self::PermissionResolved => "permission_resolved",
            Self::PermissionDenied => "permission_denied",
            Self::PluginUiResourceUpdated => "plugin_ui_resource_updated",
            Self::PluginUiResourceListChanged => "plugin_ui_resource_list_changed",
            Self::PluginUiInstanceClosed => "plugin_ui_instance_closed",
            Self::PluginUiAppToolCallRequested => "plugin_ui_app_tool_call_requested",
            Self::UserInputAutoResolutionUpdated => "user_input_auto_resolution_updated",
            Self::WorkspaceHookReviewRequested => "workspace_hook_review_requested",
            Self::WorkspaceHookReviewSettled => "workspace_hook_review_settled",
            Self::WorkspaceHookReviewSuperseded => "workspace_hook_review_superseded",
            Self::WorkspaceHookAdmissionUpdated => "workspace_hook_admission_updated",
            Self::WorkspaceMcpAdmissionUpdated => "workspace_mcp_admission_updated",
            Self::HookRunStarted => "hook_run_started",
            Self::HookRunProgress => "hook_run_progress",
            Self::HookRunCompleted => "hook_run_completed",
            Self::HookRunFailed => "hook_run_failed",
            Self::HookRunBlocked => "hook_run_blocked",
            Self::CompactStarted => "compact_started",
            Self::CompactCompleted => "compact_completed",
            Self::CompactFailed => "compact_failed",
            Self::CompactBoundary => "compact_boundary",
            Self::MicrocompactBoundary => "microcompact_boundary",
            Self::RewindTriggered => "rewind_triggered",
            Self::CheckpointCreated => "checkpoint_created",
            Self::WorkspaceFileChangeSummary => "workspace_file_change_summary",
            Self::TargetChanged => "target_changed",
            Self::TargetCompletionVerification => "target_completion_verification",
            Self::SubagentSpawned => "subagent_spawned",
            Self::SubagentMessage => "subagent_message",
            Self::SubagentStopped => "subagent_stopped",
            Self::Interrupt => "interrupt",
            Self::Cancel => "cancel",
            Self::Resume => "resume",
            Self::Error => "error",
        }
    }
}

/// Upstream `SessionEvent`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionEvent {
    pub id: EventId,
    pub session_id: SessionId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_id: Option<TurnId>,
    #[serde(rename = "type")]
    pub event_type: SessionEventType,
    pub timestamp: DateTime<Utc>,
    pub trace_id: TraceId,
    pub sequence_number: u64,
    pub payload: Value,
}

impl SessionEvent {
    #[allow(clippy::too_many_arguments)]
    pub fn from_payload<T: Serialize>(
        session_id: impl Into<String>,
        turn_id: Option<String>,
        event_type: SessionEventType,
        trace_id: impl Into<String>,
        sequence_number: u64,
        timestamp: DateTime<Utc>,
        payload: &T,
    ) -> Self {
        let payload_value = serde_json::to_value(payload).unwrap_or_else(|error| {
            serde_json::json!({
                "serializationError": error.to_string(),
            })
        });
        Self {
            id: create_event_id(),
            session_id: session_id.into(),
            turn_id,
            event_type,
            timestamp,
            trace_id: trace_id.into(),
            sequence_number,
            payload: payload_value,
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn from_value(
        session_id: impl Into<String>,
        turn_id: Option<String>,
        event_type: SessionEventType,
        trace_id: impl Into<String>,
        sequence_number: u64,
        timestamp: DateTime<Utc>,
        payload: Value,
    ) -> Self {
        Self {
            id: create_event_id(),
            session_id: session_id.into(),
            turn_id,
            event_type,
            timestamp,
            trace_id: trace_id.into(),
            sequence_number,
            payload,
        }
    }

    pub fn typed_payload<T: serde::de::DeserializeOwned>(&self) -> Result<T, serde_json::Error> {
        serde_json::from_value(self.payload.clone())
    }
}

// -----------------------------------------------
// Turn / message payloads
// -----------------------------------------------

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TurnStartedPayload {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub is_first_message: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_origin: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub execution_started_at: Option<i64>,
    pub turn_number: u32,
    pub input: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub foreground_execution_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub query_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_source: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_visibility: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub execution_kind: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attachments: Option<Vec<TurnAttachment>>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TurnInputReceivedPayload {
    pub input: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attachments: Option<Vec<Value>>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TurnCompletePayload {
    pub response: String,
    pub token_count: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<ModelUsageSummary>,
    pub tool_call_count: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub history_round_count: Option<u64>,
    pub duration: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_id: Option<String>,
    pub result_type: TurnResultType,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub background_subagent_result_consumed: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workflow_result_consumed: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preserve_queue_auto_drain_on_cancel: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TurnErrorPayload {
    pub error: ErrorPayload,
    pub turn_phase: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UserMessagePayload {
    pub content: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attachments: Option<Vec<Value>>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolCallPayload {
    pub id: String,
    pub name: String,
    pub input: Value,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AssistantMessagePayload {
    pub content: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_calls: Option<Vec<ToolCallPayload>>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SystemMessagePayload {
    pub content: String,
}

// -----------------------------------------------
// Model payloads
// -----------------------------------------------

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelRequestMessage {
    pub role: ModelRole,
    pub content: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_calls: Option<Vec<ToolCallPayload>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelRequestPayload {
    pub messages: Vec<ModelRequestMessage>,
    pub provider_id: String,
    pub model_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub query_source: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub temperature: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_tokens: Option<u64>,
    /// Estimated context composition for this request (11 protocol
    /// categories + estimated token totals), computed from the assembled
    /// context sections, tool contracts, and request messages.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_composition: Option<Value>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelStreamingKind {
    Start,
    TextStart,
    TextDelta,
    TextEnd,
    ReasoningStart,
    ReasoningDelta,
    ReasoningEnd,
    ToolInputStart,
    ToolInputDelta,
    ToolInputEnd,
    ToolCall,
    Finish,
    Error,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelStreamingPayload {
    pub delta: String,
    pub done: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<ModelStreamingKind>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub assistant_message_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub part_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_executed: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelCompletePayload {
    pub content: String,
    pub stop_reason: String,
    pub usage: ModelUsage,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_call_count: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub query_source: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_window: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_hit: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_usage_breakdown: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file_changes: Option<Value>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelErrorPayload {
    pub error: ErrorPayload,
    /// Whether the model error itself is retryable according to the provider
    /// classification (same meaning as upstream `ErrorPayload.retryable`).
    /// This does not mean another attempt will be made: the runtime's retry
    /// budget (`attempt < max_attempts`) decides that separately.
    pub retryable: bool,
}

// -----------------------------------------------
// Tool payloads
// -----------------------------------------------

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolResultPayload {
    pub success: bool,
    pub content: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub perf: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<ErrorPayload>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub truncated: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub original_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub returned_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub budget_strategy: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub artifact_path: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolSchedulePayload {
    pub parallel_groups: Vec<Vec<String>>,
    pub execution_order: Vec<String>,
}

impl From<&crate::turn::ToolScheduleState> for ToolSchedulePayload {
    fn from(schedule: &crate::turn::ToolScheduleState) -> Self {
        Self {
            parallel_groups: schedule.parallel_groups.clone(),
            execution_order: schedule.execution_order.clone(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolCallScheduledPayload {
    pub tool_call_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub assistant_message_id: Option<String>,
    pub tool_name: String,
    pub input: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dependencies: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parallel_group_index: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub can_run_parallel: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display: Option<Value>,
    pub schedule: ToolSchedulePayload,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolCallStartedPayload {
    pub tool_call_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_name: Option<String>,
    pub started_at: DateTime<Utc>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub read_only: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub side_effect_scope: Option<ToolSideEffectScope>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolCallProgressPayload {
    pub tool_call_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub elapsed_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub progress: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolCallResultPayload {
    pub tool_call_id: String,
    pub result: ToolResultPayload,
    pub duration: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skill_metadata: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plugin_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolCallErrorPayload {
    pub tool_call_id: String,
    pub error: ErrorPayload,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skill_metadata: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plugin_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolBatchCompletePayload {
    pub tool_call_ids: Vec<String>,
    pub success_count: u64,
    pub error_count: u64,
}

// -----------------------------------------------
// Permission payloads
// -----------------------------------------------

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PermissionRequestedPayload {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approval_mode: Option<PermissionApprovalMode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_id: Option<String>,
    pub tool_call_id: String,
    pub tool_name: String,
    pub risk_level: RiskLevel,
    pub reason: String,
    pub input: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub suggested_permission_updates: Option<Vec<PermissionUpdate>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub options_policy: Option<PermissionOptionsPolicy>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub full_access_supported: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PermissionResolvedPayload {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_id: Option<String>,
    pub tool_call_id: String,
    pub decision: PermissionDecision,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub modified_input: Option<Value>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PermissionDeniedPayload {
    pub tool_call_id: String,
    pub tool_name: String,
    pub reason: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_summary: Option<Value>,
}

// -----------------------------------------------
// Compaction payloads
// -----------------------------------------------

pub type CompactLifecyclePayload = CompactTimelinePayload;
pub type MicrocompactBoundaryEventPayload = MicrocompactBoundaryPayload;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionCompactedPayload {
    pub compact_boundary: CompactBoundaryPayload,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preserved_event_count: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub removed_event_count: Option<u64>,
}

/// Helper constructors for compact lifecycle payloads (status defaults to
/// empty optional fields matching the upstream transform).
pub fn compact_timeline_payload(
    operation_id: impl Into<String>,
    message_id: impl Into<String>,
    status: CompactTimelineStatus,
    trigger: CompactTrigger,
) -> CompactTimelinePayload {
    CompactTimelinePayload {
        operation_id: operation_id.into(),
        message_id: message_id.into(),
        part_id: None,
        status,
        trigger,
        phase: None,
        compact_reason: None,
        display: CompactTimelineDisplay::Separator,
        replace: None,
        reason: None,
        boundary_id: None,
        summary_message_id: None,
        tail_start_message_id: None,
        source_command_id: None,
        pre_compact_token_count: None,
        post_compact_token_count: None,
        true_post_compact_token_count: None,
        attempt: None,
        max_attempts: None,
        started_at: None,
        ended_at: None,
    }
}

/// Convenience helper for callers building a compact boundary event.
pub fn compact_boundary_event_payload(boundary: CompactBoundaryPayload) -> CompactBoundaryPayload {
    boundary
}

/// Re-exported optional phase/reason types for callers constructing lifecycle
/// payloads.
pub fn with_phase_and_reason(
    mut payload: CompactTimelinePayload,
    phase: Option<CompactPhase>,
    compact_reason: Option<CompactReason>,
) -> CompactTimelinePayload {
    payload.phase = phase;
    payload.compact_reason = compact_reason;
    payload
}
