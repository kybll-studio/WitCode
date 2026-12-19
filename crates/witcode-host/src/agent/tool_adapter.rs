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
use witcode_agent::types::{ContentBlock, MessageContent, ModelToolContract};
use witcode_agent::BoxFuture;
use witcode_tools::tool::executor::ToolModelContentBlock;
use witcode_tools::{
    canonical_args_hash, CollaborationMode as ToolsCollaborationMode,
    PermissionApprovalHandoff as ToolsPermissionHandoff,
    PermissionBrokerResult as ToolsPermissionBrokerResult,
    PermissionDecision as ToolsPermissionDecision,
    PermissionRuleBehavior as ToolsPermissionRuleBehavior,
    PermissionUpdate as ToolsPermissionUpdate, ToolCall, ToolContext, ToolExecutionResult,
    ToolExecutor as ToolsExecutor, ToolExecutorOptions,
};

use crate::agent::tools::ToolsBackend;

/// Adapts real built-in tools from `witcode-tools` to the agent runtime.
pub struct ToolsAdapter {
    backend: Arc<ToolsBackend>,
    base_context: ToolContext,
    session_id: String,
}

impl ToolsAdapter {
    pub fn new(
        backend: Arc<ToolsBackend>,
        working_directory: impl Into<PathBuf>,
        workspace_root: impl Into<PathBuf>,
        session_id: impl Into<String>,
        mode: ToolsCollaborationMode,
    ) -> Self {
        let session_id = session_id.into();
        let mut base_context =
            ToolContext::new(working_directory, workspace_root, session_id.clone())
                .with_mode(mode)
                .with_ports(backend.tool_ports.clone())
                .with_preinstalled_environment(Arc::clone(&backend.preinstalled_environment));
        if let Some(store) = backend.session_store() {
            base_context = base_context.with_session_store(Arc::clone(store));
        }
        if let Some(mode_port) = backend.session_mode_port() {
            base_context = base_context.with_session_mode_port(Arc::clone(mode_port));
        }
        base_context.runtime_scope = backend.runtime_scope;
        base_context.automation_id = backend.automation_id.clone();
        base_context.automation_turn = backend.automation_turn;
        base_context.off_peak_turn = backend.off_peak_turn;
        // Session snapshot of `nativeSearchEnhancementsEnabled`; `Grep`
        // degrades to literal search when the host turned enhancements off.
        base_context.native_search_enhancements = backend.native_search_enhancements;
        // G8 Q5-1b: host-trusted browser route identity; never model input.
        // `ToolContext::clone_for_call` preserves these fields for every call.
        let browser_route = backend.browser_route();
        base_context.browser_workspace_key = browser_route.workspace_key.clone();
        base_context.browser_remote_session_id = browser_route.remote_session_id.clone();
        base_context.browser_trusted_window_label = browser_route.trusted_window_label.clone();
        Self {
            backend,
            base_context,
            session_id,
        }
    }

    pub fn session_id(&self) -> &str {
        &self.session_id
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
            // Scope intercept runs before dynamic registry resolution and the
            // tools executor (and therefore before any approval handoff):
            // a tool outside the active scope is reported exactly like an
            // unknown tool and can never execute or prompt the user.
            if !self.backend.tool_scope().allows(&invocation.name) {
                return Err(CoreError::tool_not_found(&invocation.name));
            }
            let tools_cancel = witcode_tools::CancelToken::new();
            let _bridge = CancelBridge::link(ctx.cancel, tools_cancel.clone());

            let mut call_context = self
                .base_context
                .clone_for_call(invocation.tool_call_id.clone(), tools_cancel);
            call_context.session_id = ctx.session_id;
            call_context.turn_id = Some(ctx.turn_id);
            call_context.trace_id = ctx.trace_id;

            // 本 turn 内新连接的 MCP 工具 / 暴露的 App-Provided Tools 不在启动时的
            // registry 快照里：按会话动态解析工具规格，但仍通过同一个 permission
            // service / broker / handoff 执行，绝不绕过审批管线。
            let registry = self
                .backend
                .dynamic_tool_registry_for(&invocation.name, &call_context.session_id)
                .unwrap_or_else(|| self.backend.registry.clone());
            let options = ToolExecutorOptions {
                base_context: call_context,
                permission_service: Some(self.backend.permission_service.clone()),
                permission_broker: Some(self.backend.broker.clone()),
                hook_runner: None,
                project_permission_store: None,
                permission_timeout_ms: self.backend.permission_timeout_ms,
                default_timeout_ms: 120_000,
            };
            let executor = ToolsExecutor::with_shared_registry(registry, options);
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
        self.backend.tool_contracts_for(&self.session_id)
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

/// Validate a model-facing image media type from a tool block. Only safe
/// `image/...` MIME tokens are accepted so `data:` URLs cannot be injected.
fn safe_image_media_type(raw: &str) -> Option<String> {
    let media_type = raw.trim().to_ascii_lowercase();
    if media_type.is_empty() || media_type.len() > 64 || !media_type.starts_with("image/") {
        return None;
    }
    if !media_type.bytes().all(|byte| {
        byte.is_ascii_lowercase()
            || byte.is_ascii_digit()
            || matches!(byte, b'/' | b'+' | b'-' | b'.')
    }) {
        return None;
    }
    Some(media_type)
}

fn is_safe_base64_payload(data: &str) -> bool {
    !data.is_empty()
        && data.len() % 4 != 1
        && data
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'+' | b'/' | b'='))
}

fn safe_image_detail(detail: Option<&str>) -> Option<String> {
    let detail = detail?.trim();
    if detail.is_empty()
        || detail.len() > 16
        || !detail
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || matches!(byte, b'_' | b'-'))
    {
        return None;
    }
    Some(detail.to_string())
}

/// Convert `witcode-tools` model content blocks into the agent's
/// `MessageContent::Blocks` form. Images become data URLs
/// (`data:{media_type};base64,{data_base64}`) and never expose host paths.
/// Returns `None` when there is nothing valid to attach so callers fall back
/// to the legacy text-only `model_content`.
fn model_content_from_blocks(blocks: &[ToolModelContentBlock]) -> Option<MessageContent> {
    if blocks.is_empty() {
        return None;
    }
    let mut converted = Vec::with_capacity(blocks.len());
    for block in blocks {
        match block {
            ToolModelContentBlock::Text { text } => {
                converted.push(ContentBlock::text(text.clone()));
            }
            ToolModelContentBlock::Image {
                media_type,
                data_base64,
                detail,
            } => {
                let Some(media_type) = safe_image_media_type(media_type) else {
                    continue;
                };
                if !is_safe_base64_payload(data_base64) {
                    continue;
                }
                let data_url = format!("data:{media_type};base64,{data_base64}");
                converted.push(ContentBlock::Image {
                    media_type,
                    data_url,
                    detail: safe_image_detail(detail.as_deref()),
                    source: None,
                });
            }
        }
    }
    if converted.is_empty() {
        None
    } else {
        Some(MessageContent::Blocks(converted))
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
        let model_blocks = model_content_from_blocks(&result.model_content_blocks);
        let content = match model_blocks {
            Some(content) => content,
            None => {
                let text = result
                    .model_content
                    .or_else(|| result.output.as_ref().map(output_to_text))
                    .unwrap_or_default();
                MessageContent::Text(text)
            }
        };
        ToolExecutionOutput {
            success: true,
            content,
            error: None,
            metadata: Some(metadata),
        }
    } else {
        // Failure paths always stay plain text and never attach model blocks.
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

#[cfg(test)]
mod tests {
    use super::*;
    use witcode_tools::ToolExecutionError;
    use witcode_tools::ToolExecutionResult;

    fn base_result(success: bool, blocks: Vec<ToolModelContentBlock>) -> ToolExecutionResult {
        ToolExecutionResult {
            tool_call_id: "call-1".to_string(),
            tool_name: "browser_screenshot".to_string(),
            success,
            output: Some(serde_json::json!({"ok": true, "imageIncluded": true})),
            error: None,
            model_content: Some("{\"ok\":true}".to_string()),
            model_content_blocks: blocks,
            hook_additional_contexts: Vec::new(),
            duration_ms: 12,
        }
    }

    #[test]
    fn tool_result_with_blocks_maps_to_message_content_blocks_in_order() {
        let result = base_result(
            true,
            vec![
                ToolModelContentBlock::text("{\"ok\":true,\"imageIncluded\":true}"),
                ToolModelContentBlock::image("image/png", "QUJDRA==", None),
            ],
        );
        let output = tool_result_to_output(result);
        assert!(output.success);
        assert_eq!(
            output.content,
            MessageContent::Blocks(vec![
                ContentBlock::text("{\"ok\":true,\"imageIncluded\":true}"),
                ContentBlock::Image {
                    media_type: "image/png".to_string(),
                    data_url: "data:image/png;base64,QUJDRA==".to_string(),
                    detail: None,
                    source: None,
                },
            ])
        );
        let metadata = output.metadata.expect("metadata");
        assert_eq!(metadata["output"]["ok"], true);
        assert!(
            !metadata.to_string().contains("QUJDRA=="),
            "metadata output must not duplicate image bytes"
        );
    }

    #[test]
    fn tool_result_without_blocks_keeps_text_fallback() {
        let mut result = base_result(true, Vec::new());
        result.model_content = Some("plain text summary".to_string());
        let output = tool_result_to_output(result);
        assert_eq!(
            output.content,
            MessageContent::Text("plain text summary".to_string())
        );
    }

    #[test]
    fn failed_tool_result_never_attaches_blocks() {
        let mut result = base_result(
            false,
            vec![ToolModelContentBlock::image("image/png", "QUJDRA==", None)],
        );
        result.error = Some(ToolExecutionError {
            error_type: "tool_execution_failed".to_string(),
            message: "failed".to_string(),
            code: None,
            detail: None,
            reason_source: None,
            context: None,
        });
        result.model_content = Some("error text".to_string());
        let output = tool_result_to_output(result);
        assert!(!output.success);
        assert_eq!(
            output.content,
            MessageContent::Text("error text".to_string())
        );
        assert!(!format!("{:?}", output.content).contains("QUJDRA=="));
    }

    #[test]
    fn invalid_image_blocks_are_filtered_from_conversion() {
        let result = base_result(
            true,
            vec![
                ToolModelContentBlock::image("image/png;inject", "QUJDRA==", None),
                ToolModelContentBlock::image("image/png", "not base64!", None),
            ],
        );
        let output = tool_result_to_output(result);
        // No valid blocks remain, so the legacy text content is used.
        assert_eq!(
            output.content,
            MessageContent::Text("{\"ok\":true}".to_string())
        );
    }

    #[test]
    fn image_detail_is_normalized_and_unsafe_values_are_dropped() {
        let result = base_result(
            true,
            vec![
                ToolModelContentBlock::image("IMAGE/PNG", "QUJDRA==", Some("high".to_string())),
                ToolModelContentBlock::image("image/png", "QUJDRA==", Some("bad detail!".into())),
            ],
        );
        let output = tool_result_to_output(result);
        match output.content {
            MessageContent::Blocks(blocks) => {
                assert_eq!(blocks.len(), 2);
                match &blocks[0] {
                    ContentBlock::Image {
                        media_type,
                        data_url,
                        detail,
                        ..
                    } => {
                        assert_eq!(media_type, "image/png");
                        assert_eq!(data_url, "data:image/png;base64,QUJDRA==");
                        assert_eq!(detail.as_deref(), Some("high"));
                    }
                    other => panic!("expected image block, got {other:?}"),
                }
                match &blocks[1] {
                    ContentBlock::Image { detail, .. } => assert_eq!(detail, &None),
                    other => panic!("expected image block, got {other:?}"),
                }
            }
            other => panic!("expected blocks, got {other:?}"),
        }
    }
}
