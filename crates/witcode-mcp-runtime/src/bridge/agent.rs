//! `witcode-agent` adapter: implements [`ToolExecutor`] for [`McpToolBridge`].

use std::time::Duration;

use serde_json::{json, Map, Value};
use witcode_agent::error::{CoreError, CoreErrorType, ErrorPayload};
use witcode_agent::tool::{ToolCallContext, ToolExecutionOutput, ToolExecutor, ToolInvocation};
use witcode_agent::types::{
    MessageContent, ModelToolContract, RiskLevel, ToolPermissionDenyPriority,
    ToolPermissionPatternSource, ToolPermissionSpec, ToolSideEffectScope,
};
use witcode_agent::BoxFuture;
use witcode_mcp::McpToolDescriptor;

use super::{
    mcp_tool_output_schema, model_content_from_result, normalize_mcp_input_schema, tool_flags,
    McpCancelBridge, McpToolBridge,
};
use crate::error::McpRuntimeError;
use crate::runtime::McpCallOptions;

const CANCEL_DRAIN_TIMEOUT: Duration = Duration::from_millis(500);

impl McpToolBridge {
    /// Model-facing contracts for all connected model-visible MCP tools.
    pub fn model_tool_contracts(&self) -> Vec<ModelToolContract> {
        self.model_descriptors()
            .iter()
            .map(|descriptor| self.contract_for(descriptor))
            .collect()
    }

    /// Convert one `witcode-mcp` tool descriptor into a `witcode-agent` tool contract.
    pub fn contract_for(&self, descriptor: &McpToolDescriptor) -> ModelToolContract {
        let flags = tool_flags(descriptor);
        let risk_level = if flags.destructive {
            RiskLevel::High
        } else if flags.read_only {
            RiskLevel::Low
        } else {
            RiskLevel::Medium
        };
        let side_effect_scope = ToolSideEffectScope::Network;
        let mut permission = ToolPermissionSpec::simple(
            "mcp",
            flags.permission_reason,
            risk_level,
            side_effect_scope,
            true,
        );
        permission.pattern_sources = vec![
            ToolPermissionPatternSource::ToolName,
            ToolPermissionPatternSource::Input,
            ToolPermissionPatternSource::Network,
        ];
        permission.deny_priority = Some(ToolPermissionDenyPriority::BeforeAsk);
        ModelToolContract {
            name: descriptor.name.clone(),
            description: descriptor.description.clone(),
            input_schema: normalize_mcp_input_schema(&descriptor.input_schema),
            output_schema: Some(mcp_tool_output_schema()),
            capability: Some(flags.capability),
            execution_mode: None,
            provider_native: None,
            defer_loading: Some(!descriptor.always_load),
            strict: None,
            read_only: Some(flags.read_only),
            destructive: Some(flags.destructive),
            concurrent_safe: Some(flags.concurrent_safe),
            requires_user_interaction: None,
            max_output_bytes: None,
            timeout_ms: Some(flags.timeout_ms),
            needs_approval: Some(true),
            side_effect_scope: Some(side_effect_scope),
            permission: Some(permission),
        }
    }

    async fn execute_invocation(
        &self,
        invocation: ToolInvocation,
        ctx: ToolCallContext,
    ) -> Result<ToolExecutionOutput, CoreError> {
        if ctx.cancel.is_cancelled() {
            return Err(cancelled_error(&invocation));
        }
        let descriptor = self.runtime.find_tool(&invocation.name);
        let cancel_bridge = McpCancelBridge::from_agent(&ctx.cancel);
        let options = McpCallOptions {
            cancel: Some(cancel_bridge.token()),
            ..McpCallOptions::default()
        };
        let call = self.runtime.call_tool_with_options(
            &invocation.name,
            invocation.input.clone(),
            options,
        );
        tokio::pin!(call);
        let result = tokio::select! {
            biased;
            result = &mut call => result,
            _ = ctx.cancel.cancelled() => {
                cancel_bridge.cancel(Some("cancelled by caller".to_string()));
                match tokio::time::timeout(CANCEL_DRAIN_TIMEOUT, &mut call).await {
                    Ok(result) => result,
                    Err(_) => Err(McpRuntimeError::Cancelled {
                        tool: invocation.name.clone(),
                        reason: Some("cancelled by caller".to_string()),
                    }),
                }
            }
        };
        match result {
            Ok(result) => {
                let mut metadata = base_metadata(&invocation, descriptor.as_ref());
                metadata.insert("isError".to_string(), Value::Bool(result.is_error()));
                metadata.insert(
                    "output".to_string(),
                    serde_json::to_value(&result).unwrap_or(Value::Null),
                );
                Ok(ToolExecutionOutput {
                    success: true,
                    content: model_content_from_result(&result),
                    error: None,
                    metadata: Some(Value::Object(metadata)),
                })
            }
            Err(error) => {
                if ctx.cancel.is_cancelled() || error.is_cancelled() {
                    return Err(cancelled_error(&invocation));
                }
                Ok(failure_output(&invocation, descriptor.as_ref(), &error))
            }
        }
    }
}

impl ToolExecutor for McpToolBridge {
    fn tools(&self) -> Vec<ModelToolContract> {
        self.model_tool_contracts()
    }

    fn execute<'a>(
        &'a self,
        invocation: ToolInvocation,
        ctx: ToolCallContext,
    ) -> BoxFuture<'a, Result<ToolExecutionOutput, CoreError>> {
        Box::pin(async move { self.execute_invocation(invocation, ctx).await })
    }
}

fn cancelled_error(invocation: &ToolInvocation) -> CoreError {
    CoreError::new(
        CoreErrorType::ToolCancelled,
        format!("MCP tool `{}` was cancelled", invocation.name),
    )
    .with_recoverable(true)
    .with_retryable(false)
    .with_context(json!({
        "toolName": invocation.name,
        "toolCallId": invocation.tool_call_id,
    }))
}

fn base_metadata(
    invocation: &ToolInvocation,
    descriptor: Option<&McpToolDescriptor>,
) -> Map<String, Value> {
    let mut metadata = Map::new();
    metadata.insert("toolName".to_string(), json!(invocation.name));
    metadata.insert("toolCallId".to_string(), json!(invocation.tool_call_id));
    if let Some(descriptor) = descriptor {
        metadata.insert("serverName".to_string(), json!(descriptor.server_name));
        metadata.insert("mcpToolName".to_string(), json!(descriptor.tool_name));
    }
    metadata
}

fn failure_output(
    invocation: &ToolInvocation,
    descriptor: Option<&McpToolDescriptor>,
    error: &McpRuntimeError,
) -> ToolExecutionOutput {
    let (error_type, retryable) = match error {
        McpRuntimeError::Timeout { .. } => ("tool_timeout", Some(true)),
        McpRuntimeError::ToolNotFound(_) | McpRuntimeError::InvalidToolName(_) => {
            ("tool_not_found", Some(false))
        }
        McpRuntimeError::InvalidArguments { .. } => ("invalid_input", Some(false)),
        _ => ("tool_execution_failed", Some(false)),
    };
    let message = error.to_string();
    let mut metadata = base_metadata(invocation, descriptor);
    metadata.insert("success".to_string(), Value::Bool(false));
    metadata.insert("error".to_string(), json!(message));
    let payload = ErrorPayload {
        code: Some(error.error_code().unwrap_or_else(|| error_type.to_string())),
        detail: None,
        underlying_error_message: None,
        underlying_error_detail: None,
        error_type: error_type.to_string(),
        message: message.clone(),
        attribution: None,
        retryable,
        stack: None,
        data: Some(json!({
            "toolName": invocation.name,
            "toolCallId": invocation.tool_call_id,
        })),
    };
    ToolExecutionOutput {
        success: false,
        content: MessageContent::Text(format!("<tool_use_error>{message}</tool_use_error>")),
        error: Some(payload),
        metadata: Some(Value::Object(metadata)),
    }
}
