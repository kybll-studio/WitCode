//! Adapter from `witcode-agent`'s `ToolExecutor` trait to the real
//! `witcode-tools` registry/executor.
//!
//! `witcode_tools::ToolExecutor` binds its working context and cancellation token
//! at construction time, so the adapter constructs a per-call executor over the
//! shared registry/permission service while cloning the shared read-file state
//! and linking the agent cancellation token to the tools token.

use std::path::PathBuf;
use std::sync::Arc;

use serde_json::Value;
use tokio::task::JoinHandle;

use witcode_agent::cancel::CancelToken as AgentCancelToken;
use witcode_agent::error::{CoreError, CoreErrorType, ErrorPayload};
use witcode_agent::permission::{
    PermissionDecision as AgentPermissionDecision, PermissionHandoff as AgentPermissionHandoff,
    PermissionResult as AgentPermissionResult,
    PermissionRuleBehavior as AgentPermissionRuleBehavior,
    PermissionUpdate as AgentPermissionUpdate,
};
use witcode_agent::tool::{ToolCallContext, ToolExecutionOutput, ToolExecutor, ToolInvocation};
use witcode_agent::types::{MessageContent, ModelToolContract};
use witcode_agent::BoxFuture;
use witcode_tools::{
    canonical_args_hash, CollaborationMode as ToolsCollaborationMode,
    PermissionApprovalHandoff as ToolsPermissionHandoff,
    PermissionBrokerResult as ToolsPermissionBrokerResult,
    PermissionDecision as ToolsPermissionDecision,
    PermissionRuleBehavior as ToolsPermissionRuleBehavior,
    PermissionUpdate as ToolsPermissionUpdate, ToolCall, ToolContext, ToolExecutionResult,
    ToolExecutor as ToolsExecutor, ToolExecutorOptions,
};

use crate::tools_backend::ToolsBackend;

/// Adapts real built-in tools from `witcode-tools` to the agent runtime.
pub struct ToolsAdapter {
    backend: Arc<ToolsBackend>,
    base_context: ToolContext,
}

impl ToolsAdapter {
    pub fn new(
        backend: Arc<ToolsBackend>,
        working_directory: impl Into<PathBuf>,
        workspace_root: impl Into<PathBuf>,
        session_id: impl Into<String>,
        mode: ToolsCollaborationMode,
    ) -> Self {
        let base_context =
            ToolContext::new(working_directory, workspace_root, session_id).with_mode(mode);
        Self {
            backend,
            base_context,
        }
    }

    pub fn backend(&self) -> &Arc<ToolsBackend> {
        &self.backend
    }

    fn execute_inner<'a>(
        &'a self,
        invocation: ToolInvocation,
        ctx: ToolCallContext,
        permission_handoff: Option<ToolsPermissionHandoff>,
    ) -> BoxFuture<'a, Result<ToolExecutionOutput, CoreError>> {
        Box::pin(async move {
            if ctx.cancel.is_cancelled() {
                return Err(CoreError::turn_cancelled());
            }
            let tools_cancel = witcode_tools::CancelToken::new();
            let _bridge = CancelBridge::link(ctx.cancel, tools_cancel.clone());

            let mut call_context = self
                .base_context
                .clone_for_call(invocation.tool_call_id.clone(), tools_cancel);
            call_context.session_id = ctx.session_id;
            call_context.turn_id = Some(ctx.turn_id);
            call_context.trace_id = ctx.trace_id;

            let options = ToolExecutorOptions {
                base_context: call_context,
                permission_service: Some(self.backend.permission_service.clone()),
                permission_broker: Some(self.backend.broker.clone()),
                hook_runner: None,
                project_permission_store: None,
                permission_timeout_ms: self.backend.permission_timeout_ms,
                default_timeout_ms: 120_000,
            };
            let executor =
                ToolsExecutor::with_shared_registry(self.backend.registry.clone(), options);
            let call = ToolCall::new(invocation.tool_call_id, invocation.name, invocation.input);
            let result = executor
                .execute_with_permission(call, permission_handoff)
                .await;
            Ok(tool_result_to_output(result))
        })
    }
}

impl ToolExecutor for ToolsAdapter {
    fn tools(&self) -> Vec<ModelToolContract> {
        self.backend.tool_contracts()
    }

    fn execute<'a>(
        &'a self,
        invocation: ToolInvocation,
        ctx: ToolCallContext,
    ) -> BoxFuture<'a, Result<ToolExecutionOutput, CoreError>> {
        self.execute_inner(invocation, ctx, None)
    }

    fn execute_with_permission<'a>(
        &'a self,
        invocation: ToolInvocation,
        ctx: ToolCallContext,
        permission_handoff: Option<AgentPermissionHandoff>,
    ) -> BoxFuture<'a, Result<ToolExecutionOutput, CoreError>> {
        self.execute_inner(
            invocation,
            ctx,
            permission_handoff.map(convert_permission_handoff),
        )
    }
}

fn convert_permission_handoff(handoff: AgentPermissionHandoff) -> ToolsPermissionHandoff {
    let AgentPermissionHandoff {
        request_id,
        tool_call_id,
        tool_name,
        input,
        result,
    } = handoff;
    let AgentPermissionResult {
        decision,
        reason,
        modified_input,
        permission_updates,
        session_permission_updates,
        approval_mode: _,
        resolved_at,
    } = result;
    let args_hash = canonical_args_hash(&input);
    ToolsPermissionHandoff {
        request_id,
        tool_call_id,
        tool_name,
        input,
        result: ToolsPermissionBrokerResult {
            decision: convert_agent_decision(decision),
            reason,
            preserve_reason_formatting: None,
            reason_source: None,
            modified_input,
            args_hash: Some(args_hash),
            permission_updates: permission_updates
                .iter()
                .map(convert_agent_permission_update)
                .collect(),
            session_permission_updates: session_permission_updates
                .iter()
                .map(convert_agent_permission_update)
                .collect(),
            input_adjustments: None,
            resolved_at: Some(resolved_at),
        },
    }
}

fn convert_agent_decision(decision: AgentPermissionDecision) -> ToolsPermissionDecision {
    match decision {
        AgentPermissionDecision::Allow => ToolsPermissionDecision::Allow,
        AgentPermissionDecision::Deny => ToolsPermissionDecision::Deny,
        AgentPermissionDecision::Modify => ToolsPermissionDecision::Modify,
        // Escalate is treated as denial by the runtime; fail closed if it ever
        // reaches the handoff conversion.
        AgentPermissionDecision::Escalate => ToolsPermissionDecision::Deny,
    }
}

fn convert_agent_permission_update(update: &AgentPermissionUpdate) -> ToolsPermissionUpdate {
    match update {
        AgentPermissionUpdate::AddRules { behavior, rules } => ToolsPermissionUpdate::AddRules {
            behavior: match behavior {
                AgentPermissionRuleBehavior::Allow => ToolsPermissionRuleBehavior::Allow,
                AgentPermissionRuleBehavior::Deny => ToolsPermissionRuleBehavior::Deny,
                AgentPermissionRuleBehavior::Ask => ToolsPermissionRuleBehavior::Ask,
            },
            rules: rules
                .iter()
                .map(|rule| witcode_tools::PermissionRuleValue {
                    tool_name: rule.tool_name.clone(),
                    rule_content: rule.rule_content.clone(),
                })
                .collect(),
        },
    }
}

/// Bridges the agent runtime's cancellation token into the `witcode-tools` token
/// for the lifetime of one tool call. Dropping the bridge immediately cancels
/// the tools token so in-flight broker waits release pending approvals.
struct CancelBridge {
    handle: Option<JoinHandle<()>>,
    target: witcode_tools::CancelToken,
}

impl CancelBridge {
    fn link(from: AgentCancelToken, to: witcode_tools::CancelToken) -> Self {
        if from.is_cancelled() {
            to.cancel();
            return Self {
                handle: None,
                target: to,
            };
        }
        let bridge_target = to.clone();
        let handle = tokio::spawn(async move {
            from.cancelled().await;
            bridge_target.cancel();
        });
        Self {
            handle: Some(handle),
            target: to,
        }
    }
}

impl Drop for CancelBridge {
    fn drop(&mut self) {
        if let Some(handle) = self.handle.take() {
            handle.abort();
        }
        self.target.cancel();
    }
}

fn tool_result_to_output(result: ToolExecutionResult) -> ToolExecutionOutput {
    let output_snapshot = result.output.clone();
    let tool_name = result.tool_name.clone();
    let tool_call_id = result.tool_call_id.clone();
    let duration_ms = result.duration_ms;

    let metadata = serde_json::json!({
        "toolName": tool_name,
        "toolCallId": tool_call_id,
        "durationMs": duration_ms,
        "output": output_snapshot,
    });

    if result.success {
        let content = result
            .model_content
            .or_else(|| result.output.as_ref().map(output_to_text))
            .unwrap_or_default();
        ToolExecutionOutput {
            success: true,
            content: MessageContent::Text(content),
            error: None,
            metadata: Some(metadata),
        }
    } else {
        let (content, error) = match result.error {
            Some(tool_error) => {
                let content = result
                    .model_content
                    .unwrap_or_else(|| tool_error.message.clone());
                let payload = ErrorPayload {
                    code: tool_error.code,
                    detail: tool_error.detail,
                    underlying_error_message: None,
                    underlying_error_detail: None,
                    error_type: tool_error.error_type,
                    message: tool_error.message,
                    attribution: None,
                    retryable: Some(false),
                    stack: None,
                    data: tool_error.context,
                };
                (content, Some(payload))
            }
            None => (
                result
                    .model_content
                    .unwrap_or_else(|| "Tool execution failed".to_string()),
                None,
            ),
        };
        ToolExecutionOutput {
            success: false,
            content: MessageContent::Text(content),
            error,
            metadata: Some(metadata),
        }
    }
}

fn output_to_text(output: &Value) -> String {
    match output {
        Value::String(text) => text.clone(),
        other => other.to_string(),
    }
}

/// Map a `witcode_tools::CoreError` to the agent runtime's `CoreError`.
pub fn map_tools_error(error: witcode_tools::CoreError) -> CoreError {
    let error_type = match error.error_type.as_str() {
        "turn_cancelled" => CoreErrorType::TurnCancelled,
        "tool_cancelled" => CoreErrorType::ToolCancelled,
        "tool_timeout" => CoreErrorType::ToolTimeout,
        "tool_not_found" => CoreErrorType::ToolNotFound,
        "tool_execution_failed" => CoreErrorType::ToolExecutionFailed,
        "invalid_input" => CoreErrorType::InvalidInput,
        "permission_denied" => CoreErrorType::PermissionDenied,
        "permission_timeout" => CoreErrorType::PermissionTimeout,
        "configuration_error" => CoreErrorType::ConfigurationError,
        "storage_error" => CoreErrorType::StorageError,
        "cancelled" => CoreErrorType::Cancelled,
        _ => CoreErrorType::UnknownError,
    };
    let mut mapped = CoreError::new(error_type, error.message)
        .with_retryable(error.retryable)
        .with_recoverable(error.recoverable);
    let mut context = error
        .context
        .and_then(|value| value.as_object().cloned())
        .unwrap_or_default();
    if let Some(code) = error.code {
        context.insert("toolCode".to_string(), Value::String(code));
    }
    if !context.is_empty() {
        mapped = mapped.with_context(Value::Object(context));
    }
    mapped
}
