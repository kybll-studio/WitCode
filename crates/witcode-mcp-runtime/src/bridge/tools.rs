//! `witcode-tools` adapter: exposes MCP tools as `ToolSpec`s with the normal permission and
//! approval metadata.

use std::sync::Arc;
use std::time::Duration;

use serde_json::Value;
use witcode_mcp::McpToolDescriptor;
use witcode_tools::{
    CoreError, CoreErrorType, DenyPriority, RiskLevel, SideEffectScope, ToolCancellationPolicy,
    ToolContext, ToolError, ToolHandler, ToolMetadata, ToolPermissionPatternSource,
    ToolPermissionSpec, ToolRegistry, ToolSpec, ToolTimeoutPolicy,
};

use super::{
    format_mcp_output_value, mcp_tool_output_schema, normalize_mcp_input_schema, tool_flags,
    McpCancelBridge, McpToolBridge,
};
use crate::error::McpRuntimeError;
use crate::runtime::{McpCallOptions, McpRuntime};

const CANCEL_DRAIN_TIMEOUT: Duration = Duration::from_millis(500);
const TOOL_INTERNAL_ERROR_CODE: i64 = -32603;

/// `witcode-tools` handler forwarding one qualified MCP tool call to [`McpRuntime`].
pub struct McpToolHandler {
    runtime: McpRuntime,
    qualified_name: String,
}

impl McpToolHandler {
    pub fn new(runtime: McpRuntime, qualified_name: impl Into<String>) -> Self {
        Self {
            runtime,
            qualified_name: qualified_name.into(),
        }
    }

    pub fn qualified_name(&self) -> &str {
        &self.qualified_name
    }
}

#[async_trait::async_trait]
impl ToolHandler for McpToolHandler {
    async fn handle(&self, input: Value, context: &ToolContext) -> Result<Value, ToolError> {
        if context.cancel.is_cancelled() {
            return Err(cancelled_error(&self.qualified_name));
        }
        let cancel_bridge = McpCancelBridge::from_tools(&context.cancel);
        let options = McpCallOptions {
            cancel: Some(cancel_bridge.token()),
            ..McpCallOptions::default()
        };
        let call = self
            .runtime
            .call_tool_with_options(&self.qualified_name, input, options);
        tokio::pin!(call);
        let result = tokio::select! {
            biased;
            result = &mut call => result,
            _ = context.cancel.cancelled() => {
                cancel_bridge.cancel(Some("cancelled by caller".to_string()));
                match tokio::time::timeout(CANCEL_DRAIN_TIMEOUT, &mut call).await {
                    Ok(result) => result,
                    Err(_) => Err(McpRuntimeError::Cancelled {
                        tool: self.qualified_name.clone(),
                        reason: Some("cancelled by caller".to_string()),
                    }),
                }
            }
        };
        match result {
            Ok(result) => serde_json::to_value(&result).map_err(|error| {
                ToolError::handler_failure(
                    TOOL_INTERNAL_ERROR_CODE,
                    format!("failed to serialize MCP tool result: {error}"),
                )
            }),
            Err(error) if context.cancel.is_cancelled() || error.is_cancelled() => {
                Err(cancelled_error(&self.qualified_name))
            }
            Err(error) => Err(map_tool_error(&self.qualified_name, error)),
        }
    }
}

fn cancelled_error(qualified_name: &str) -> ToolError {
    ToolError::Core(
        CoreError::new(
            CoreErrorType::ToolCancelled,
            format!("MCP tool `{qualified_name}` was cancelled"),
        )
        .recoverable(true)
        .context(serde_json::json!({ "toolName": qualified_name })),
    )
}

fn map_tool_error(qualified_name: &str, error: McpRuntimeError) -> ToolError {
    match error {
        McpRuntimeError::Timeout { timeout_ms, .. } => ToolError::Core(
            CoreError::new(
                CoreErrorType::ToolTimeout,
                format!("MCP tool `{qualified_name}` timed out after {timeout_ms}ms"),
            )
            .recoverable(true)
            .context(serde_json::json!({
                "toolName": qualified_name,
                "timeoutMs": timeout_ms,
            })),
        ),
        McpRuntimeError::ToolNotFound(_) | McpRuntimeError::InvalidToolName(_) => ToolError::Core(
            CoreError::new(CoreErrorType::ToolNotFound, error.to_string()).recoverable(true),
        ),
        McpRuntimeError::InvalidArguments { .. } => ToolError::Core(
            CoreError::new(CoreErrorType::InvalidInput, error.to_string()).recoverable(true),
        ),
        other => ToolError::handler_failure(TOOL_INTERNAL_ERROR_CODE, other.to_string()),
    }
}

impl McpToolBridge {
    /// Build `witcode-tools` specs for all connected tools (model-visible and app-only; app-only
    /// tools are marked `provider_visible = Some(false)` so `ToolRegistry::to_contracts` hides
    /// them from providers while still allowing app callbacks).
    pub fn tool_specs(&self) -> Vec<ToolSpec> {
        self.descriptors()
            .iter()
            .map(|descriptor| self.tool_spec_for(descriptor))
            .collect()
    }

    /// Convert one MCP tool descriptor into a `witcode-tools` spec.
    pub fn tool_spec_for(&self, descriptor: &McpToolDescriptor) -> ToolSpec {
        let flags = tool_flags(descriptor);
        let risk_level = if flags.destructive {
            RiskLevel::High
        } else if flags.read_only {
            RiskLevel::Low
        } else {
            RiskLevel::Medium
        };
        let side_effect_scope = SideEffectScope::Network;
        let mut metadata = ToolMetadata::new(
            descriptor.name.clone(),
            flags.read_only,
            flags.destructive,
            flags.concurrent_safe,
            side_effect_scope,
            risk_level,
            true,
        )
        .timeout_ms(flags.timeout_ms)
        .should_defer(!descriptor.always_load);
        if let Some(description) = &descriptor.description {
            metadata = metadata.description(description.clone());
        }
        metadata.search_hint = descriptor.search_hint.clone();
        if !flags.provider_visible {
            metadata.provider_visible = Some(false);
        }
        let permission = ToolPermissionSpec {
            permission: "mcp".to_string(),
            reason: flags.permission_reason,
            risk_level,
            side_effect_scope,
            needs_approval: true,
            pattern_sources: vec![
                ToolPermissionPatternSource::ToolName,
                ToolPermissionPatternSource::Input,
                ToolPermissionPatternSource::Network,
            ],
            always_allow_pattern_sources: Vec::new(),
            deny_priority: DenyPriority::BeforeAsk,
            always_ask: None,
            ask_options: None,
            confirmation_handled_by_tool: None,
        };
        let handler: Arc<dyn ToolHandler> = Arc::new(McpToolHandler::new(
            self.runtime.clone(),
            descriptor.name.clone(),
        ));
        let mut spec = ToolSpec::new(
            metadata,
            flags.capability,
            permission,
            handler,
            normalize_mcp_input_schema(&descriptor.input_schema),
        );
        spec.output_schema = Some(mcp_tool_output_schema());
        spec.timeout = ToolTimeoutPolicy::Timed {
            default_ms: flags.timeout_ms,
            max_ms: None,
            allow_call_override: false,
            cleanup_grace_ms: None,
        };
        spec.cancellation = ToolCancellationPolicy {
            supported: true,
            cleanup: "bestEffort".to_string(),
            user_visible_message: format!("MCP tool {} was cancelled", descriptor.name),
        };
        spec.format_model_content = Some(Arc::new(format_mcp_output_value));
        spec
    }

    /// Register all currently connected MCP tools into a `ToolRegistry`, returning the names
    /// added. Re-registering after server status changes overwrites by canonical name.
    pub fn register_tools(&self, registry: &mut ToolRegistry) -> Vec<String> {
        let mut names = Vec::new();
        for descriptor in self.descriptors() {
            names.push(descriptor.name.clone());
            registry.register(Arc::new(self.tool_spec_for(&descriptor)));
        }
        names
    }
}
