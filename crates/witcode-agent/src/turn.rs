//! Turn state machine ported from `core/src/agent/turn-state.ts` and
//! `core/src/agent/turn-machine.ts`.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::error::{CoreError, CoreErrorType};
use crate::permission::PermissionDecision;
use crate::types::{
    create_trace_id, create_turn_id, model_message_content_to_text, MessageContent,
    ModelInputMessage, ModelToolCall, RuntimeInputPresentation, SessionId, ToolCallId, TraceId,
    TurnId,
};

/// Upstream `TurnPhase`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TurnPhase {
    Idle,
    ProcessingInput,
    AwaitingModelResponse,
    Streaming,
    SchedulingTools,
    ExecutingTools,
    AggregatingResults,
    AwaitingPermission,
    Completing,
    Error,
}

impl TurnPhase {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::ProcessingInput => "processing_input",
            Self::AwaitingModelResponse => "awaiting_model_response",
            Self::Streaming => "streaming",
            Self::SchedulingTools => "scheduling_tools",
            Self::ExecutingTools => "executing_tools",
            Self::AggregatingResults => "aggregating_results",
            Self::AwaitingPermission => "awaiting_permission",
            Self::Completing => "completing",
            Self::Error => "error",
        }
    }
}

/// Upstream `TurnAttachment`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TurnAttachment {
    #[serde(rename = "type")]
    pub attachment_type: TurnAttachmentType,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub content: Option<String>,
    /// `clipboard-text` -> temporary attachment generated from a long paste.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_kind: Option<TurnAttachmentSourceKind>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message_count: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub filename: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mime_type: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub size_bytes: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TurnAttachmentType {
    File,
    Image,
    Video,
    Pdf,
    Url,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum TurnAttachmentSourceKind {
    ClipboardText,
    TopicHistory,
}

/// Upstream `ModelRequestState`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelRequestState {
    pub model: String,
    pub messages: Vec<ModelInputMessage>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub temperature: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stop_reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub usage: Option<TokenUsageState>,
}

/// Upstream `TokenUsageState`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TokenUsageState {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub total_tokens: u64,
}

/// Upstream `TurnResultType`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum TurnResultType {
    #[default]
    Success,
    /// User cancellation is a normal TurnComplete outcome, not TurnError.
    Cancelled,
    ErrorMaxTurns,
    ErrorMaxBudget,
    ErrorDuringExecution,
    ErrorMaxToolCalls,
}

impl TurnResultType {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Success => "success",
            Self::Cancelled => "cancelled",
            Self::ErrorMaxTurns => "error_max_turns",
            Self::ErrorMaxBudget => "error_max_budget",
            Self::ErrorDuringExecution => "error_during_execution",
            Self::ErrorMaxToolCalls => "error_max_tool_calls",
        }
    }
}

/// Upstream `TurnErrorState`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TurnErrorState {
    #[serde(rename = "type")]
    pub error_type: String,
    pub message: String,
    pub recoverable: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolCallStateStatus {
    Scheduled,
    WaitingPermission,
    PermissionDenied,
    Running,
    Completed,
    Failed,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolResultState {
    pub success: bool,
    pub content: MessageContent,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<TurnErrorState>,
}

/// Upstream `ToolCallState`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolCallState {
    pub id: ToolCallId,
    pub name: String,
    pub input: Value,
    pub status: ToolCallStateStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scheduled_at: Option<DateTime<Utc>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub started_at: Option<DateTime<Utc>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub completed_at: Option<DateTime<Utc>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<ToolResultState>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct ToolScheduleItem {
    pub tool_call_id: ToolCallId,
    pub dependencies: Vec<ToolCallId>,
    pub can_run_parallel: bool,
}

/// Upstream `ToolScheduleState`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct ToolScheduleState {
    pub items: Vec<ToolScheduleItem>,
    pub parallel_groups: Vec<Vec<ToolCallId>>,
    pub execution_order: Vec<ToolCallId>,
}

/// Upstream `PermissionRequestState`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PermissionRequestState {
    pub tool_call_id: ToolCallId,
    pub tool_name: String,
    pub risk_level: String,
    pub requested_at: DateTime<Utc>,
}

/// Upstream `PermissionResultState`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PermissionResultState {
    pub tool_call_id: ToolCallId,
    pub decision: PermissionDecision,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub modified_input: Option<Value>,
    pub resolved_at: DateTime<Utc>,
}

/// Upstream `PendingTurnInput`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PendingTurnInput {
    pub id: String,
    pub input: String,
    pub queued_at: DateTime<Utc>,
    pub trace_id: TraceId,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub query_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub input_presentation: Option<RuntimeInputPresentation>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub attachments: Option<Vec<TurnAttachment>>,
    pub turn_id: TurnId,
}

/// Upstream `TurnState`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TurnState {
    pub id: TurnId,
    pub session_id: SessionId,
    pub turn_number: u32,
    pub phase: TurnPhase,
    pub trace_id: TraceId,
    pub input: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub attachments: Option<Vec<TurnAttachment>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model_request: Option<ModelRequestState>,
    pub streaming_content: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub final_response: Option<String>,
    pub tool_calls: Vec<ToolCallState>,
    pub tool_results: Vec<ToolResultState>,
    pub scheduled_tools: ToolScheduleState,
    pub pending_inputs: Vec<PendingTurnInput>,
    pub accepts_pending_input: bool,
    pub pending_permissions: Vec<PermissionRequestState>,
    pub resolved_permissions: Vec<PermissionResultState>,
    pub result_type: TurnResultType,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<TurnErrorState>,
    pub started_at: DateTime<Utc>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub completed_at: Option<DateTime<Utc>>,
}

/// Upstream `createTurnState`.
pub fn create_turn_state(
    id: TurnId,
    session_id: SessionId,
    turn_number: u32,
    trace_id: TraceId,
    input: String,
    attachments: Option<Vec<TurnAttachment>>,
) -> TurnState {
    TurnState {
        id,
        session_id,
        turn_number,
        phase: TurnPhase::Idle,
        trace_id,
        input,
        attachments,
        model_request: None,
        streaming_content: String::new(),
        final_response: None,
        tool_calls: Vec::new(),
        tool_results: Vec::new(),
        scheduled_tools: ToolScheduleState::default(),
        pending_inputs: Vec::new(),
        accepts_pending_input: true,
        pending_permissions: Vec::new(),
        resolved_permissions: Vec::new(),
        result_type: TurnResultType::Success,
        error: None,
        started_at: Utc::now(),
        completed_at: None,
    }
}

/// Upstream `isTerminalPhase`.
pub fn is_terminal_phase(phase: TurnPhase) -> bool {
    matches!(phase, TurnPhase::Completing | TurnPhase::Error)
}

/// Upstream `isWaitingPhase`.
pub fn is_waiting_phase(phase: TurnPhase) -> bool {
    matches!(
        phase,
        TurnPhase::AwaitingModelResponse
            | TurnPhase::AwaitingPermission
            | TurnPhase::ExecutingTools
    )
}

/// Upstream `canTransitionTo` transition table.
pub fn can_transition_to(current: TurnPhase, next: TurnPhase) -> bool {
    use TurnPhase::*;
    let valid: &[TurnPhase] = match current {
        Idle => &[ProcessingInput],
        ProcessingInput => &[AwaitingModelResponse, Completing],
        AwaitingModelResponse => &[Streaming, Completing, Error],
        Streaming => &[SchedulingTools, AggregatingResults, Completing, Error],
        SchedulingTools => &[ExecutingTools, AwaitingPermission, Error],
        ExecutingTools => &[AggregatingResults, AwaitingPermission, Error],
        AggregatingResults => &[AwaitingModelResponse, SchedulingTools, Completing, Error],
        AwaitingPermission => &[ExecutingTools, Error],
        Completing => &[Idle],
        Error => &[Idle],
    };
    valid.contains(&next)
}

/// Turn state machine (`TurnMachineImpl` upstream).
#[derive(Debug, Clone)]
pub struct TurnMachine {
    pub state: TurnState,
}

impl TurnMachine {
    pub fn new(state: TurnState) -> Self {
        Self { state }
    }

    /// Upstream `TurnMachineImpl.create`.
    pub fn create(
        session_id: SessionId,
        turn_number: u32,
        input: String,
        trace_id: Option<TraceId>,
        turn_id: Option<TurnId>,
    ) -> Self {
        Self {
            state: create_turn_state(
                turn_id.unwrap_or_else(create_turn_id),
                session_id,
                turn_number,
                trace_id.unwrap_or_else(create_trace_id),
                input,
                None,
            ),
        }
    }

    fn transition(&mut self, phase: TurnPhase) -> Result<(), CoreError> {
        let current = self.state.phase;
        if !can_transition_to(current, phase) {
            return Err(CoreError::new(
                CoreErrorType::InvalidTurnPhase,
                format!(
                    "Cannot transition from {} to {}",
                    current.as_str(),
                    phase.as_str()
                ),
            )
            .with_context(serde_json::json!({
                "current": current.as_str(),
                "target": phase.as_str(),
            }))
            .with_recoverable(true));
        }
        self.state.phase = phase;
        Ok(())
    }

    pub fn start(&mut self) -> Result<(), CoreError> {
        self.transition(TurnPhase::ProcessingInput)
    }

    pub fn start_model_request(
        &mut self,
        model: impl Into<String>,
        messages: Vec<ModelInputMessage>,
    ) -> Result<(), CoreError> {
        let current = self.state.phase;
        if current != TurnPhase::ProcessingInput && current != TurnPhase::AggregatingResults {
            return Err(CoreError::new(
                CoreErrorType::InvalidTurnPhase,
                "Must be in ProcessingInput or AggregatingResults phase",
            )
            .with_context(serde_json::json!({ "current": current.as_str() }))
            .with_recoverable(true));
        }
        self.transition(TurnPhase::AwaitingModelResponse)?;
        self.state.model_request = Some(ModelRequestState {
            model: model.into(),
            messages,
            temperature: None,
            max_tokens: None,
            stop_reason: None,
            usage: None,
        });
        Ok(())
    }

    pub fn receive_model_response(&mut self, content: &str) -> Result<(), CoreError> {
        self.transition(TurnPhase::Streaming)?;
        self.state.streaming_content.push_str(content);
        Ok(())
    }

    pub fn add_streaming_content(&mut self, content: &str) -> Result<(), CoreError> {
        self.transition(TurnPhase::Streaming)?;
        self.state.streaming_content.push_str(content);
        Ok(())
    }

    pub fn schedule_tools(
        &mut self,
        tool_calls: &[ModelToolCall],
        schedule: ToolScheduleState,
    ) -> Result<(), CoreError> {
        self.transition(TurnPhase::SchedulingTools)?;
        let now = Utc::now();
        self.state.tool_calls = tool_calls
            .iter()
            .map(|tool_call| ToolCallState {
                id: tool_call.id.clone(),
                name: tool_call.name.clone(),
                input: tool_call.input.clone(),
                status: ToolCallStateStatus::Scheduled,
                scheduled_at: Some(now),
                started_at: None,
                completed_at: None,
                result: None,
            })
            .collect();
        self.state.scheduled_tools = schedule;
        Ok(())
    }

    pub fn start_tool_execution(&mut self) -> Result<(), CoreError> {
        let needs_permission = self
            .state
            .tool_calls
            .iter()
            .any(|tc| tc.status == ToolCallStateStatus::WaitingPermission);
        let next_phase = if needs_permission {
            TurnPhase::AwaitingPermission
        } else {
            TurnPhase::ExecutingTools
        };
        self.transition(next_phase)?;
        let now = Utc::now();
        for tool_call in &mut self.state.tool_calls {
            match tool_call.status {
                ToolCallStateStatus::WaitingPermission
                | ToolCallStateStatus::PermissionDenied
                | ToolCallStateStatus::Completed
                | ToolCallStateStatus::Failed => {}
                ToolCallStateStatus::Scheduled | ToolCallStateStatus::Running => {
                    tool_call.status = ToolCallStateStatus::Running;
                    if tool_call.started_at.is_none() {
                        tool_call.started_at = Some(now);
                    }
                }
            }
        }
        Ok(())
    }

    pub fn complete_tool(
        &mut self,
        tool_call_id: &str,
        result: ToolResultState,
    ) -> Result<(), CoreError> {
        let now = Utc::now();
        let failed = !result.success;
        if let Some(tool_call) = self
            .state
            .tool_calls
            .iter_mut()
            .find(|tc| tc.id == tool_call_id)
        {
            // A denied call keeps its `permission_denied` status even after
            // its synthetic failure result is recorded.
            if !(failed && tool_call.status == ToolCallStateStatus::PermissionDenied) {
                tool_call.status = if failed {
                    ToolCallStateStatus::Failed
                } else {
                    ToolCallStateStatus::Completed
                };
            }
            tool_call.completed_at = Some(now);
            tool_call.result = Some(ToolResultState {
                success: result.success,
                content: result.content.clone(),
                error: None,
            });
        }
        let error = if failed {
            let message = model_message_content_to_text(&result.content);
            Some(TurnErrorState {
                error_type: "tool_error".to_string(),
                message,
                recoverable: true,
            })
        } else {
            None
        };
        self.state.tool_results.push(ToolResultState {
            success: result.success,
            content: result.content,
            error,
        });
        Ok(())
    }

    pub fn queue_pending_input(&mut self, input: PendingTurnInput) {
        self.state.pending_inputs.push(input);
    }

    /// Upstream `drainPendingInputs` returns `{ inputs, state }`.
    pub fn drain_pending_inputs(&mut self) -> Vec<PendingTurnInput> {
        std::mem::take(&mut self.state.pending_inputs)
    }

    pub fn request_permission(&mut self, request: PermissionRequestState) -> Result<(), CoreError> {
        // Upstream transitions into AwaitingPermission; multiple pending
        // permission requests may coexist in `pendingPermissions`, so an
        // already-awaiting machine stays in the same phase.
        if self.state.phase != TurnPhase::AwaitingPermission {
            self.transition(TurnPhase::AwaitingPermission)?;
        }
        if let Some(tool_call) = self
            .state
            .tool_calls
            .iter_mut()
            .find(|tc| tc.id == request.tool_call_id)
        {
            tool_call.status = ToolCallStateStatus::WaitingPermission;
        }
        self.state.pending_permissions.push(request);
        Ok(())
    }

    pub fn resolve_permission(
        &mut self,
        tool_call_id: &str,
        decision: PermissionDecision,
        modified_input: Option<Value>,
    ) {
        self.resolve_permission_with_reason(tool_call_id, decision, modified_input, None);
    }

    pub fn resolve_permission_with_reason(
        &mut self,
        tool_call_id: &str,
        decision: PermissionDecision,
        modified_input: Option<Value>,
        reason: Option<String>,
    ) {
        for tool_call in &mut self.state.tool_calls {
            if tool_call.id == tool_call_id {
                if matches!(
                    decision,
                    PermissionDecision::Deny | PermissionDecision::Escalate
                ) {
                    tool_call.status = ToolCallStateStatus::PermissionDenied;
                } else if tool_call.status == ToolCallStateStatus::WaitingPermission {
                    // Allowed / modified calls resume as running once the
                    // permission round-trip finishes.
                    tool_call.status = ToolCallStateStatus::Running;
                }
                if let Some(modified) = &modified_input {
                    tool_call.input = modified.clone();
                }
            }
        }
        self.state
            .pending_permissions
            .retain(|permission| permission.tool_call_id != tool_call_id);
        self.state.resolved_permissions.push(PermissionResultState {
            tool_call_id: tool_call_id.to_string(),
            decision,
            reason,
            modified_input,
            resolved_at: Utc::now(),
        });
    }

    pub fn aggregate_results(&mut self) -> Result<(), CoreError> {
        self.transition(TurnPhase::AggregatingResults)
    }

    pub fn complete(
        &mut self,
        response: impl Into<String>,
        result_type: TurnResultType,
    ) -> Result<(), CoreError> {
        self.transition(TurnPhase::Completing)?;
        self.state.final_response = Some(response.into());
        self.state.result_type = result_type;
        self.state.completed_at = Some(Utc::now());
        Ok(())
    }

    /// Upstream `complete` default argument is `"success"`.
    pub fn complete_success(&mut self, response: impl Into<String>) -> Result<(), CoreError> {
        self.complete(response, TurnResultType::Success)
    }

    pub fn fail(&mut self, error: TurnErrorState) {
        self.state.phase = TurnPhase::Error;
        self.state.error = Some(error);
        self.state.completed_at = Some(Utc::now());
    }

    pub fn get_next_phase(&self) -> TurnPhase {
        let TurnState {
            phase,
            tool_calls,
            streaming_content,
            ..
        } = &self.state;
        if *phase == TurnPhase::Streaming && !tool_calls.is_empty() {
            return TurnPhase::SchedulingTools;
        }
        if *phase == TurnPhase::Streaming && tool_calls.is_empty() && !streaming_content.is_empty()
        {
            return TurnPhase::Completing;
        }
        if *phase == TurnPhase::ExecutingTools {
            let pending_tools = tool_calls.iter().any(|tc| {
                matches!(
                    tc.status,
                    ToolCallStateStatus::Running | ToolCallStateStatus::WaitingPermission
                )
            });
            if !pending_tools {
                return TurnPhase::AggregatingResults;
            }
        }
        if *phase == TurnPhase::AggregatingResults {
            let failed_tools = tool_calls.iter().any(|tc| {
                matches!(
                    tc.status,
                    ToolCallStateStatus::Failed | ToolCallStateStatus::PermissionDenied
                )
            });
            if failed_tools {
                return TurnPhase::Completing;
            }
            return TurnPhase::AwaitingModelResponse;
        }
        *phase
    }

    pub fn is_complete(&self) -> bool {
        is_terminal_phase(self.state.phase)
    }
}
