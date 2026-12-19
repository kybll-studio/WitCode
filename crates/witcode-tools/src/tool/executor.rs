//! Tool executor - port of `core/src/tool/executor/{call-runner,permission-flow,hook-flow,
//! permission-response,approval-gate,permission-rules-persistence}.ts` (WitCode v4.2.0).
//!
//! The ordering and fail-closed guarantees mirror upstream:
//! 1. registry lookup, top-level JSON normalization, inputSchema validation,
//!    tool-specific `validateInput`, `resolveInput` normalization;
//! 2. PreToolUse hooks (deny short-circuits; updatedInput re-validated and re-checked);
//! 3. static permission evaluation through `PermissionService`, then PreToolUse hook
//!    folding (hooks can only tighten, never lift `alwaysAsk`, never run for `user-once`);
//! 4. tool `prepareApproval` gate (only narrows an existing ask to proceed);
//! 5. PermissionRequest hook races against the broker (hooks disabled for `user-once`);
//!    broker request carries canonical `args_hash`, responses are validated against it;
//!    hook rewrites loop through full static re-evaluation; broker-modified input is
//!    still checked for hard denials;
//! 6. granted permission updates are persisted (project) / granted (session);
//! 7. handler invocation with timeout + cancellation;
//! 8. handler failures normalized to `<tool_use_error>...</tool_use_error>`;
//! 9. output schema validation, model content formatting, PostToolUse hooks.

use crate::error::{CoreError, CoreErrorType, ToolError};
use crate::permission::broker::{validate_broker_result, DenyPermissionBroker, PermissionBroker};
use crate::permission::hooks::{
    apply_pre_tool_permission_decision, hook_result_to_broker_result, HookPermissionBehavior,
    HookRunResult,
};
use crate::permission::rules::apply_permission_updates;
use crate::permission::service::PermissionService;
use crate::tool::cancel::{CancelToken, LinkedCancel};
use crate::tool::context::{
    ToolContext, ToolResolutionContext, ToolRuntimeContext, ToolValidationContext,
};
use crate::tool::registry::ToolRegistry;
use crate::tool::schema::validate_json_schema_value;
use crate::tool::spec::{ToolHandlerOutput, ToolSpec, ToolTimeoutPolicy};
use crate::tool::types::ToolApprovalGate;
use crate::types::*;
use async_trait::async_trait;
use chrono::Utc;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use uuid::Uuid;

// -----------------------------------------------
// Public value types
// -----------------------------------------------

/// A single tool invocation requested by the model.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    pub input: Value,
}

impl ToolCall {
    pub fn new(id: impl Into<String>, name: impl Into<String>, input: Value) -> Self {
        Self {
            id: id.into(),
            name: name.into(),
            input,
        }
    }
}

/// Approval already resolved by an outer approval gate for one concrete tool
/// call. The executor accepts it only when the tool call id, tool name and
/// canonical `args_hash` all match the current invocation; static permission
/// checks, hooks and `validate_broker_result` still run. Mismatched or stale
/// handoffs are ignored and fall back to the normal broker flow.
#[derive(Debug, Clone)]
pub struct PermissionApprovalHandoff {
    pub request_id: String,
    pub tool_call_id: String,
    pub tool_name: String,
    pub input: Value,
    pub result: PermissionBrokerResult,
}

impl PermissionApprovalHandoff {
    fn matches(&self, tool_call: &ToolCall, canonical_name: &str, args_hash: &str) -> bool {
        !self.request_id.is_empty()
            && self.tool_call_id == tool_call.id
            && self.tool_name == canonical_name
            && canonical_args_hash(&self.input) == args_hash
    }
}

/// Normalized error attached to a `ToolExecutionResult`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolExecutionError {
    #[serde(rename = "type")]
    pub error_type: String,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason_source: Option<PermissionBrokerReasonSource>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context: Option<Value>,
}

impl ToolExecutionError {
    pub fn from_core_error(error: &CoreError) -> Self {
        let code = error
            .tool_handler_failure
            .as_ref()
            .map(|failure| failure.error_code.to_string())
            .or_else(|| error.code.clone());
        let reason_source = error
            .context
            .as_ref()
            .and_then(|context| context.get("reasonSource"))
            .and_then(|value| value.as_str())
            .and_then(|value| match value {
                "plan_approval_feedback" => {
                    Some(PermissionBrokerReasonSource::PlanApprovalFeedback)
                }
                "workflow_refine_feedback" => {
                    Some(PermissionBrokerReasonSource::WorkflowRefineFeedback)
                }
                _ => None,
            });
        Self {
            error_type: error.error_type.as_str().to_string(),
            message: error.message.clone(),
            code,
            detail: None,
            reason_source,
            context: error.context.clone(),
        }
    }
}

/// Structured model-facing content block emitted by a tool handler.
///
/// Defined in `witcode-tools` (not `witcode-agent`) so the tool crate stays
/// independent; `witcode-host` adapts these blocks into the agent's
/// `ContentBlock`/`MessageContent::Blocks`. Serialization is camelCase:
/// `{"type":"text","text":"..."}` and
/// `{"type":"image","mediaType":"image/png","dataBase64":"...","detail":"..."}`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "type",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum ToolModelContentBlock {
    Text {
        text: String,
    },
    Image {
        media_type: String,
        data_base64: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        detail: Option<String>,
    },
}

impl ToolModelContentBlock {
    pub fn text(text: impl Into<String>) -> Self {
        Self::Text { text: text.into() }
    }

    pub fn image(
        media_type: impl Into<String>,
        data_base64: impl Into<String>,
        detail: Option<String>,
    ) -> Self {
        Self::Image {
            media_type: media_type.into(),
            data_base64: data_base64.into(),
            detail,
        }
    }
}

/// Outcome of one tool call execution.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolExecutionResult {
    pub tool_call_id: String,
    pub tool_name: String,
    pub success: bool,
    pub output: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<ToolExecutionError>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_content: Option<String>,
    /// Optional multimodal blocks (text summary / image) attached to a
    /// successful result. Empty for text-only tools and every failure path.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub model_content_blocks: Vec<ToolModelContentBlock>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub hook_additional_contexts: Vec<String>,
    pub duration_ms: u64,
}

impl ToolExecutionResult {
    pub fn error_type(&self) -> Option<&str> {
        self.error.as_ref().map(|error| error.error_type.as_str())
    }

    pub fn error_code(&self) -> Option<&str> {
        self.error.as_ref().and_then(|error| error.code.as_deref())
    }
}

// -----------------------------------------------
// Hook runner port
// -----------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum HookEventName {
    PreToolUse,
    PermissionRequest,
    PostToolUse,
    PostToolUseFailure,
}

impl HookEventName {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::PreToolUse => "PreToolUse",
            Self::PermissionRequest => "PermissionRequest",
            Self::PostToolUse => "PostToolUse",
            Self::PostToolUseFailure => "PostToolUseFailure",
        }
    }
}

/// Everything a hook runner needs for one hook event.
#[derive(Debug, Clone)]
pub struct HookInvocation {
    pub event: HookEventName,
    pub cwd: PathBuf,
    pub mode: CollaborationMode,
    pub session_id: String,
    pub turn_id: Option<String>,
    pub trace_id: String,
    pub tool_call_id: String,
    pub tool_name: String,
    pub tool_input: Value,
    pub risk_level: RiskLevel,
    pub side_effect_scope: Option<SideEffectScope>,
    pub reason: Option<String>,
    pub request_id: Option<String>,
    pub tool_output: Option<Value>,
    pub error_message: Option<String>,
}

/// Hook execution port. Implementations may only tighten permissions:
/// PreToolUse `allow` can lift an ordinary `ask` but never an `alwaysAsk` decision,
/// and `user-once` approvals never run PermissionRequest hooks.
#[async_trait]
pub trait HookRunner: Send + Sync {
    async fn run(&self, _invocation: HookInvocation) -> Result<HookRunResult, CoreError> {
        Ok(HookRunResult::default())
    }
}

/// Default no-op hook runner.
#[derive(Debug, Default, Clone)]
pub struct DefaultHookRunner;

#[async_trait]
impl HookRunner for DefaultHookRunner {}

// -----------------------------------------------
// Project permission rule persistence port
// -----------------------------------------------

pub trait ProjectPermissionStore: Send + Sync {
    fn load_project_permission(&self) -> Result<Option<PermissionRuleset>, CoreError>;
    fn save_project_permission(&self, permission: &PermissionRuleset) -> Result<(), CoreError>;
}

/// In-memory project permission store (reference implementation and tests).
#[derive(Debug, Default)]
pub struct InMemoryProjectPermissionStore {
    rules: Mutex<Option<PermissionRuleset>>,
}

impl InMemoryProjectPermissionStore {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn snapshot(&self) -> Option<PermissionRuleset> {
        self.rules
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }
}

impl ProjectPermissionStore for InMemoryProjectPermissionStore {
    fn load_project_permission(&self) -> Result<Option<PermissionRuleset>, CoreError> {
        Ok(self.snapshot())
    }

    fn save_project_permission(&self, permission: &PermissionRuleset) -> Result<(), CoreError> {
        let mut guard = self
            .rules
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *guard = Some(permission.clone());
        Ok(())
    }
}

// -----------------------------------------------
// Default permission suggestions (port of permission-suggestions.ts)
// -----------------------------------------------

const PROJECT_RULE_INPUT_KEYS: [&str; 5] = ["command", "url", "file_path", "path", "pattern"];

fn rule_content_from_input(input: &Value) -> Option<String> {
    if let Some(text) = input.as_str() {
        return if text.trim().is_empty() {
            None
        } else {
            Some(text.to_string())
        };
    }
    let record = input.as_object()?;
    for key in PROJECT_RULE_INPUT_KEYS {
        if let Some(value) = record.get(key).and_then(Value::as_str) {
            if !value.trim().is_empty() {
                return Some(value.to_string());
            }
        }
    }
    None
}

/// Mirrors `buildDefaultPermissionUpdates`: one allow rule scoped to the tool name
/// and the most specific input subject (command/url/file_path/path/pattern).
pub fn build_default_permission_updates(
    tool_name: &str,
    input: &Value,
    capability_group: Option<PermissionCapabilityGroup>,
) -> Vec<PermissionUpdate> {
    if let Some(group) = capability_group {
        match group {
            PermissionCapabilityGroup::OfficialCua => {
                return vec![PermissionUpdate::AddRules {
                    behavior: PermissionRuleBehavior::Allow,
                    rules: vec![PermissionRuleValue::tool(
                        OFFICIAL_CUA_PERMISSION_RULE_TOOL_NAME,
                    )],
                }];
            }
        }
    }
    let rule_content = rule_content_from_input(input);
    vec![PermissionUpdate::AddRules {
        behavior: PermissionRuleBehavior::Allow,
        rules: vec![PermissionRuleValue {
            tool_name: tool_name.to_string(),
            rule_content,
        }],
    }]
}

// -----------------------------------------------
// Executor options and executor
// -----------------------------------------------

/// Constructor options for [`ToolExecutor`]. `base_context` supplies the workspace,
/// session, mode, shell selection, read-file state and cancellation token.
pub struct ToolExecutorOptions {
    pub base_context: ToolContext,
    pub permission_service: Option<Arc<Mutex<PermissionService>>>,
    pub permission_broker: Option<Arc<dyn PermissionBroker>>,
    pub hook_runner: Option<Arc<dyn HookRunner>>,
    pub project_permission_store: Option<Arc<dyn ProjectPermissionStore>>,
    pub permission_timeout_ms: Option<u64>,
    pub default_timeout_ms: u64,
}

impl ToolExecutorOptions {
    pub fn new(base_context: ToolContext) -> Self {
        Self {
            base_context,
            permission_service: None,
            permission_broker: None,
            hook_runner: None,
            project_permission_store: None,
            permission_timeout_ms: None,
            default_timeout_ms: 120_000,
        }
    }

    pub fn with_permission_service(mut self, service: Arc<Mutex<PermissionService>>) -> Self {
        self.permission_service = Some(service);
        self
    }

    pub fn with_permission_broker(mut self, broker: Arc<dyn PermissionBroker>) -> Self {
        self.permission_broker = Some(broker);
        self
    }

    pub fn with_hook_runner(mut self, hook_runner: Arc<dyn HookRunner>) -> Self {
        self.hook_runner = Some(hook_runner);
        self
    }

    pub fn with_project_permission_store(mut self, store: Arc<dyn ProjectPermissionStore>) -> Self {
        self.project_permission_store = Some(store);
        self
    }

    pub fn with_permission_timeout_ms(mut self, timeout_ms: u64) -> Self {
        self.permission_timeout_ms = Some(timeout_ms);
        self
    }

    pub fn with_default_timeout_ms(mut self, timeout_ms: u64) -> Self {
        self.default_timeout_ms = timeout_ms;
        self
    }
}

#[allow(clippy::large_enum_variant)]
enum PermissionFlowOutcome {
    Allowed {
        execution_input: Value,
        permission_wait_ms: u64,
        input_adjustments: Option<BTreeMap<String, Value>>,
    },
    Denied(ToolExecutionResult),
}

#[allow(clippy::large_enum_variant)]
enum HandlerOutcome {
    Completed(Result<ToolHandlerOutput, ToolError>),
    Cancelled,
    TimedOut,
}

pub struct ToolExecutor {
    registry: Arc<ToolRegistry>,
    options: ToolExecutorOptions,
    permission_service: Arc<Mutex<PermissionService>>,
    permission_broker: Arc<dyn PermissionBroker>,
}

impl ToolExecutor {
    pub fn new(registry: ToolRegistry, options: ToolExecutorOptions) -> Self {
        Self::with_shared_registry(Arc::new(registry), options)
    }

    pub fn with_shared_registry(registry: Arc<ToolRegistry>, options: ToolExecutorOptions) -> Self {
        let permission_service = options
            .permission_service
            .clone()
            .unwrap_or_else(|| Arc::new(Mutex::new(PermissionService::with_default_config())));
        let permission_broker = options
            .permission_broker
            .clone()
            .unwrap_or_else(|| Arc::new(DenyPermissionBroker));
        Self {
            registry,
            options,
            permission_service,
            permission_broker,
        }
    }

    pub fn registry(&self) -> &Arc<ToolRegistry> {
        &self.registry
    }

    pub fn permission_service(&self) -> &Arc<Mutex<PermissionService>> {
        &self.permission_service
    }

    pub fn options(&self) -> &ToolExecutorOptions {
        &self.options
    }

    pub async fn execute(&self, tool_call: ToolCall) -> ToolExecutionResult {
        self.execute_with_permission(tool_call, None).await
    }

    /// Execute a tool call with an optional approval handoff resolved by an
    /// outer approval gate. The handoff is single-use and bound to the exact
    /// call/input; it only replaces the broker round-trip for the matching
    /// ask decision, never static policy, hooks or response validation.
    pub async fn execute_with_permission(
        &self,
        tool_call: ToolCall,
        approval_handoff: Option<PermissionApprovalHandoff>,
    ) -> ToolExecutionResult {
        let started = Instant::now();
        let Some(entry) = self.registry.get(&tool_call.name) else {
            let message = if tool_call.name.trim().is_empty() {
                "Model returned an invalid tool call: tool name is empty.".to_string()
            } else {
                format!("Tool not found: {}", tool_call.name)
            };
            let error =
                CoreError::new(CoreErrorType::ToolNotFound, message).context(serde_json::json!({
                    "toolCallId": tool_call.id,
                    "toolName": tool_call.name,
                }));
            let model_content = format!(
                "<tool_use_error>Error: No such tool available: {}</tool_use_error>",
                tool_call.name
            );
            return self.error_result(
                &tool_call.id,
                &tool_call.name,
                error,
                Some(model_content),
                started.elapsed(),
                Vec::new(),
            );
        };
        let canonical_name = entry.metadata.name.clone();
        let base = &self.options.base_context;
        let cancel = base.cancel.clone();
        let mode = base
            .session_mode_port
            .as_ref()
            .map(|port| port.get_mode())
            .unwrap_or(base.mode);
        let mut plan_enabled = base
            .session_mode_port
            .as_ref()
            .and_then(|port| port.is_plan_enabled())
            .or(base.plan_enabled);
        if plan_enabled.is_none() && mode == CollaborationMode::Plan {
            plan_enabled = Some(true);
        }
        let pre_plan_mode = base
            .session_mode_port
            .as_ref()
            .and_then(|port| port.get_pre_plan_mode());

        if cancel.is_cancelled() {
            let error = CoreError::new(CoreErrorType::ToolCancelled, "Tool execution cancelled")
                .recoverable(true);
            return self.error_result(
                &tool_call.id,
                &canonical_name,
                error,
                None,
                started.elapsed(),
                Vec::new(),
            );
        }

        let mut context = base.clone_for_call(tool_call.id.clone(), cancel.clone());
        context.mode = mode;
        context.plan_enabled = plan_enabled;

        // 1. Top-level JSON string normalization + initial schema validation.
        let mut execution_input = normalize_top_level_json_string(tool_call.input.clone());
        let initial_validation =
            validate_json_schema_value(&execution_input, Some(&entry.input_schema));
        if !initial_validation.valid {
            let errors = initial_validation.errors;
            let message = "Tool input failed inputSchema validation".to_string();
            let error = CoreError::new(CoreErrorType::ToolExecutionFailed, message)
                .recoverable(true)
                .context(serde_json::json!({
                    "errors": errors.iter().take(20).collect::<Vec<_>>(),
                    "toolName": canonical_name,
                }));
            let model_content = format!(
                "<tool_use_error>InputValidationError: {}: {}</tool_use_error>",
                canonical_name,
                errors.join("; ")
            );
            return self.error_result(
                &tool_call.id,
                &canonical_name,
                error,
                Some(model_content),
                started.elapsed(),
                Vec::new(),
            );
        }

        // 2. Tool-specific semantic validation happens before hooks and permissions.
        let validation_context = ToolValidationContext {
            bash_shell_selection: Some(context.shell_selection.clone()),
            working_directory: Some(context.working_directory.clone()),
            allow_background_bash: context.ports.background_tasks.is_some(),
        };
        if let Err(failure) = entry.validate_input(&execution_input, &validation_context) {
            let model_content = Some(format!(
                "<tool_use_error>{}</tool_use_error>",
                failure.message
            ));
            let error = CoreError::from_handler_failure(failure, &canonical_name, &tool_call.id);
            return self.error_result(
                &tool_call.id,
                &canonical_name,
                error,
                model_content,
                started.elapsed(),
                Vec::new(),
            );
        }

        // 3. Input normalization (resolveInput) runs before hooks/permission so policy,
        //    approval payload and handler all see the same execution facts.
        let resolution_context = ToolResolutionContext {
            working_directory: Some(context.working_directory.clone()),
            session_id: Some(context.session_id.clone()),
        };
        match entry.resolve_input(execution_input.clone(), &resolution_context) {
            Ok(resolved) => execution_input = resolved,
            Err(failure) => {
                let model_content = Some(format!(
                    "<tool_use_error>{}</tool_use_error>",
                    failure.message
                ));
                let error =
                    CoreError::from_handler_failure(failure, &canonical_name, &tool_call.id);
                return self.error_result(
                    &tool_call.id,
                    &canonical_name,
                    error,
                    model_content,
                    started.elapsed(),
                    Vec::new(),
                );
            }
        }

        // 4. PreToolUse hooks.
        let pre_hook = self
            .run_pre_tool_use_hook(
                &context,
                &tool_call.id,
                &canonical_name,
                &execution_input,
                mode,
                &entry,
            )
            .await;
        let pre_hook_contexts = format_hook_contexts(
            HookEventName::PreToolUse,
            &canonical_name,
            &pre_hook.additional_contexts,
        );
        if pre_hook.permission_behavior == Some(HookPermissionBehavior::Deny)
            || pre_hook.prevent_continuation
        {
            let reason = pre_hook
                .hook_permission_decision_reason
                .clone()
                .or_else(|| pre_hook.stop_reason.clone())
                .unwrap_or_else(|| format!("Hook PreToolUse:{} denied this tool", canonical_name));
            let error = CoreError::permission_denied(reason).context(serde_json::json!({
                "decision": "deny",
                "mode": mode,
                "ruleId": "hook.PreToolUse",
                "source": "hook.PreToolUse",
                "toolName": canonical_name,
            }));
            return self.error_result(
                &tool_call.id,
                &canonical_name,
                error,
                None,
                started.elapsed(),
                pre_hook_contexts,
            );
        }
        if let Some(updated_input) = pre_hook.updated_input.clone() {
            let normalized = normalize_top_level_json_string(updated_input);
            let validation = validate_json_schema_value(&normalized, Some(&entry.input_schema));
            if !validation.valid {
                let errors = validation.errors;
                let message = format!(
                    "PreToolUse hook for {canonical_name} returned updatedInput that failed schema validation: {}\nThe tool input from the model was valid; the hook's rewrite of it was not.",
                    errors.join("; ")
                );
                let error = CoreError::new(CoreErrorType::ToolExecutionFailed, message)
                    .recoverable(true)
                    .context(serde_json::json!({
                        "errors": errors.iter().take(20).collect::<Vec<_>>(),
                        "toolName": canonical_name,
                    }));
                return self.error_result(
                    &tool_call.id,
                    &canonical_name,
                    error,
                    None,
                    started.elapsed(),
                    pre_hook_contexts,
                );
            }
            execution_input = normalized;
        }

        // 5. Permission flow (static check + hook folding + approval + broker race).
        let permission_outcome = self
            .resolve_tool_permission(
                &tool_call,
                &canonical_name,
                &entry,
                execution_input.clone(),
                &pre_hook,
                mode,
                plan_enabled,
                pre_plan_mode,
                &context,
                &cancel,
                started,
                &pre_hook_contexts,
                approval_handoff,
            )
            .await;
        let (execution_input, _permission_wait_ms, input_adjustments) = match permission_outcome {
            PermissionFlowOutcome::Allowed {
                execution_input,
                permission_wait_ms,
                input_adjustments,
            } => (execution_input, permission_wait_ms, input_adjustments),
            PermissionFlowOutcome::Denied(result) => return result,
        };
        if let Some(adjustments) = input_adjustments {
            if !adjustments.is_empty() {
                context.input_adjustments = Some(adjustments);
            }
        }

        if cancel.is_cancelled() {
            let error = CoreError::new(CoreErrorType::ToolCancelled, "Tool execution cancelled")
                .recoverable(true);
            let contexts = self
                .run_post_tool_hook(
                    HookEventName::PostToolUseFailure,
                    &context,
                    &tool_call.id,
                    &canonical_name,
                    &execution_input,
                    mode,
                    entry.metadata.risk_level,
                    None,
                    Some(error.message.clone()),
                )
                .await;
            let mut all = pre_hook_contexts;
            all.extend(contexts);
            return self.error_result(
                &tool_call.id,
                &canonical_name,
                error,
                None,
                started.elapsed(),
                all,
            );
        }

        // 6. Handler invocation with timeout and cancellation.
        let timeout =
            resolve_execution_timeout(&entry, &execution_input, self.options.default_timeout_ms);
        let handler_future = entry
            .handler
            .handle_with_content(execution_input.clone(), &context);
        tokio::pin!(handler_future);
        let handler_outcome = match timeout {
            Some((timeout_ms, grace_ms)) => {
                let deadline = timeout_ms.saturating_add(grace_ms);
                tokio::select! {
                    biased;
                    result = &mut handler_future => HandlerOutcome::Completed(result),
                    _ = cancel.cancelled() => HandlerOutcome::Cancelled,
                    _ = tokio::time::sleep(Duration::from_millis(deadline)) => {
                        let _ = timeout_ms;
                        HandlerOutcome::TimedOut
                    }
                }
            }
            None => {
                tokio::select! {
                    biased;
                    result = &mut handler_future => HandlerOutcome::Completed(result),
                    _ = cancel.cancelled() => HandlerOutcome::Cancelled,
                }
            }
        };

        match handler_outcome {
            HandlerOutcome::Cancelled => {
                let message = if entry.cancellation.user_visible_message.trim().is_empty() {
                    "Tool execution cancelled".to_string()
                } else {
                    entry.cancellation.user_visible_message.clone()
                };
                let error = CoreError::new(CoreErrorType::ToolCancelled, message)
                    .recoverable(true)
                    .context(serde_json::json!({
                        "toolCallId": tool_call.id,
                        "toolName": canonical_name,
                    }));
                let contexts = self
                    .run_post_tool_hook(
                        HookEventName::PostToolUseFailure,
                        &context,
                        &tool_call.id,
                        &canonical_name,
                        &execution_input,
                        mode,
                        entry.metadata.risk_level,
                        None,
                        Some(error.message.clone()),
                    )
                    .await;
                let mut all = pre_hook_contexts;
                all.extend(contexts);
                self.error_result(
                    &tool_call.id,
                    &canonical_name,
                    error,
                    None,
                    started.elapsed(),
                    all,
                )
            }
            HandlerOutcome::TimedOut => {
                // Propagate the timeout into the per-call cancellation token so detached
                // work started by the handler (e.g. a browser port `spawn_blocking` task
                // sharing `context.cancel`) observes cancellation and cleans up instead of
                // running until its own inner deadline after the executor already returned.
                cancel.cancel();
                let timeout_ms = timeout.map(|(ms, _)| ms).unwrap_or(0);
                let message = format!("Tool execution timed out after {timeout_ms}ms");
                let error = CoreError::new(CoreErrorType::ToolTimeout, message)
                    .recoverable(true)
                    .context(serde_json::json!({
                        "timeoutMs": timeout_ms,
                        "toolCallId": tool_call.id,
                        "toolName": canonical_name,
                    }));
                let contexts = self
                    .run_post_tool_hook(
                        HookEventName::PostToolUseFailure,
                        &context,
                        &tool_call.id,
                        &canonical_name,
                        &execution_input,
                        mode,
                        entry.metadata.risk_level,
                        None,
                        Some(error.message.clone()),
                    )
                    .await;
                let mut all = pre_hook_contexts;
                all.extend(contexts);
                self.error_result(
                    &tool_call.id,
                    &canonical_name,
                    error,
                    None,
                    started.elapsed(),
                    all,
                )
            }
            HandlerOutcome::Completed(Err(tool_error)) => {
                let (error, model_content) =
                    normalize_tool_error(tool_error, &canonical_name, &tool_call.id);
                let contexts = self
                    .run_post_tool_hook(
                        HookEventName::PostToolUseFailure,
                        &context,
                        &tool_call.id,
                        &canonical_name,
                        &execution_input,
                        mode,
                        entry.metadata.risk_level,
                        None,
                        Some(error.message.clone()),
                    )
                    .await;
                let mut all = pre_hook_contexts;
                all.extend(contexts);
                self.error_result(
                    &tool_call.id,
                    &canonical_name,
                    error,
                    model_content,
                    started.elapsed(),
                    all,
                )
            }
            HandlerOutcome::Completed(Ok(handler_output)) => {
                let ToolHandlerOutput {
                    output,
                    model_content_blocks,
                } = handler_output;
                if let Some(output_schema) = entry.output_schema.as_ref() {
                    let validation = validate_json_schema_value(&output, Some(output_schema));
                    if !validation.valid {
                        let error = CoreError::new(
                            CoreErrorType::ToolExecutionFailed,
                            "Tool output failed outputSchema validation",
                        )
                        .context(serde_json::json!({
                            "errors": validation.errors.iter().take(20).collect::<Vec<_>>(),
                            "toolName": canonical_name,
                        }));
                        let contexts = self
                            .run_post_tool_hook(
                                HookEventName::PostToolUseFailure,
                                &context,
                                &tool_call.id,
                                &canonical_name,
                                &execution_input,
                                mode,
                                entry.metadata.risk_level,
                                None,
                                Some(error.message.clone()),
                            )
                            .await;
                        let mut all = pre_hook_contexts;
                        all.extend(contexts);
                        return self.error_result(
                            &tool_call.id,
                            &canonical_name,
                            error,
                            None,
                            started.elapsed(),
                            all,
                        );
                    }
                }
                let formatted = entry
                    .format_model_content(&output)
                    .unwrap_or_else(|| default_model_content(&output));
                let model_content = if formatted.is_empty() {
                    format!("({canonical_name} completed with no output)")
                } else {
                    formatted
                };
                let post_contexts = self
                    .run_post_tool_hook(
                        HookEventName::PostToolUse,
                        &context,
                        &tool_call.id,
                        &canonical_name,
                        &execution_input,
                        mode,
                        entry.metadata.risk_level,
                        Some(output.clone()),
                        None,
                    )
                    .await;
                let mut all = pre_hook_contexts;
                all.extend(post_contexts);
                ToolExecutionResult {
                    tool_call_id: tool_call.id,
                    tool_name: canonical_name,
                    success: true,
                    output: Some(output),
                    error: None,
                    model_content: Some(model_content),
                    model_content_blocks,
                    hook_additional_contexts: all,
                    duration_ms: started.elapsed().as_millis() as u64,
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn resolve_tool_permission(
        &self,
        tool_call: &ToolCall,
        canonical_name: &str,
        entry: &Arc<ToolSpec>,
        initial_input: Value,
        pre_hook: &HookRunResult,
        mode: CollaborationMode,
        plan_enabled: Option<bool>,
        pre_plan_mode: Option<CollaborationMode>,
        context: &ToolContext,
        cancel: &CancelToken,
        started: Instant,
        pre_hook_contexts: &[String],
        approval_handoff: Option<PermissionApprovalHandoff>,
    ) -> PermissionFlowOutcome {
        let mut execution_input = initial_input;
        let mut pending_handoff = approval_handoff;
        let mut first_input = true;
        let mut hooks_available = true;
        let mut permission_wait_ms: u64 = 0;
        let runtime_ctx: ToolRuntimeContext = context.runtime_context();

        loop {
            if cancel.is_cancelled() {
                let error =
                    CoreError::new(CoreErrorType::ToolCancelled, "Tool execution cancelled")
                        .recoverable(true);
                return PermissionFlowOutcome::Denied(self.error_result(
                    &tool_call.id,
                    canonical_name,
                    error,
                    None,
                    started.elapsed(),
                    pre_hook_contexts.to_vec(),
                ));
            }

            // Project rules are reloaded each iteration so a persisted grant is visible
            // to a hook-rewrite re-evaluation.
            let project_rules = match &self.options.project_permission_store {
                Some(store) => match store.load_project_permission() {
                    Ok(rules) => rules,
                    Err(cause) => {
                        let error = CoreError::new(
                            CoreErrorType::StorageError,
                            "Failed to load project permission rules",
                        )
                        .recoverable(true)
                        .context(serde_json::json!({ "cause": cause.message }));
                        return PermissionFlowOutcome::Denied(self.error_result(
                            &tool_call.id,
                            canonical_name,
                            error,
                            None,
                            started.elapsed(),
                            pre_hook_contexts.to_vec(),
                        ));
                    }
                },
                None => None,
            };

            let mut permission_context = PermissionContext::new(
                canonical_name.to_string(),
                execution_input.clone(),
                mode,
                entry.metadata.risk_level,
            );
            permission_context.plan_enabled = plan_enabled;
            permission_context.pre_plan_mode = pre_plan_mode;
            permission_context.working_directory = Some(context.working_directory.clone());
            let capability = entry.permission_capability(&execution_input, &runtime_ctx);
            let rule_policy = entry.resolve_rule_policy(&execution_input, &runtime_ctx);
            let static_decision = {
                let service = self
                    .permission_service
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                service.check_permission(
                    &permission_context,
                    Some(&capability),
                    project_rules.as_ref(),
                    rule_policy.as_deref(),
                )
            };
            let mut decision = static_decision;
            if first_input && decision.approval_mode != Some(ApprovalMode::UserOnce) {
                decision = apply_pre_tool_permission_decision(decision, pre_hook, mode);
            }
            first_input = false;

            if decision.allowed {
                return PermissionFlowOutcome::Allowed {
                    execution_input,
                    permission_wait_ms,
                    input_adjustments: None,
                };
            }
            if decision.decision == PermissionRuleBehavior::Deny {
                let reason = decision
                    .reason
                    .clone()
                    .unwrap_or_else(|| format!("Permission denied for {canonical_name}"));
                let error = CoreError::permission_denied(reason).context(serde_json::json!({
                    "mode": mode,
                    "ruleId": decision.rule_id,
                    "toolName": canonical_name,
                }));
                return PermissionFlowOutcome::Denied(self.error_result(
                    &tool_call.id,
                    canonical_name,
                    error,
                    None,
                    started.elapsed(),
                    pre_hook_contexts.to_vec(),
                ));
            }

            // Tool approval gate can only narrow an existing ask into proceed.
            let once = decision.approval_mode == Some(ApprovalMode::UserOnce);
            let (gate_proceed, gate_options_policy) = if once {
                (false, None)
            } else {
                let options_policy = match entry
                    .permission
                    .as_ref()
                    .and_then(|permission| permission.ask_options.as_ref())
                    .map(|ask_options| ask_options.allow_always)
                {
                    Some(AskAllowAlways::False) => Some(PermissionOptionsPolicy::NoAlwaysAllow),
                    Some(AskAllowAlways::Session) => {
                        Some(PermissionOptionsPolicy::SessionAlwaysAllow)
                    }
                    None => None,
                };
                match entry.gate_for(&execution_input) {
                    ToolApprovalGate::Proceed => (true, None),
                    ToolApprovalGate::Ask { display: _ } => (false, options_policy),
                }
            };
            let options_policy = if !gate_proceed {
                decision.options_policy.or(gate_options_policy)
            } else {
                None
            };
            if gate_proceed {
                return PermissionFlowOutcome::Allowed {
                    execution_input,
                    permission_wait_ms,
                    input_adjustments: None,
                };
            }

            let suggested_permission_updates = if once {
                Vec::new()
            } else if let Some(policy) = rule_policy.as_ref() {
                let suggested = policy.suggested_permission_updates();
                if suggested.is_empty() {
                    build_default_permission_updates(
                        canonical_name,
                        &execution_input,
                        entry.permission_capability_group,
                    )
                } else {
                    suggested
                }
            } else {
                build_default_permission_updates(
                    canonical_name,
                    &execution_input,
                    entry.permission_capability_group,
                )
            };

            let args_hash = canonical_args_hash(&execution_input);
            let matched_handoff = pending_handoff
                .take()
                .filter(|handoff| handoff.matches(tool_call, canonical_name, &args_hash));
            let request_id = matched_handoff
                .as_ref()
                .map(|handoff| handoff.request_id.clone())
                .unwrap_or_else(|| format!("perm_{}", Uuid::new_v4()));
            let request = PermissionBrokerRequest {
                approval_mode: decision.approval_mode,
                approval_scope: Some(if once {
                    ApprovalScope::Once
                } else {
                    ApprovalScope::Project
                }),
                args_hash,
                request_id: request_id.clone(),
                session_id: context.session_id.clone(),
                turn_id: context.turn_id.clone(),
                trace_id: context.trace_id.clone(),
                tool_call_id: tool_call.id.clone(),
                tool_name: canonical_name.to_string(),
                input: execution_input.clone(),
                mode,
                rule_id: decision.rule_id.clone(),
                reason: decision
                    .reason
                    .clone()
                    .unwrap_or_else(|| format!("Tool {canonical_name} requires approval")),
                risk_level: decision.risk_level,
                side_effect_scope: decision
                    .side_effect_scope
                    .or(capability.side_effect_scope)
                    .or(Some(entry.metadata.side_effect_scope)),
                suggested_permission_updates,
                options_policy,
                requested_at: Utc::now(),
                origin: None,
            };

            let run_hooks = hooks_available && !once && self.options.hook_runner.is_some();
            hooks_available = false;
            let hook_invocation = if run_hooks {
                Some(HookInvocation {
                    event: HookEventName::PermissionRequest,
                    cwd: context.working_directory.clone(),
                    mode,
                    session_id: context.session_id.clone(),
                    turn_id: context.turn_id.clone(),
                    trace_id: context.trace_id.clone(),
                    tool_call_id: tool_call.id.clone(),
                    tool_name: canonical_name.to_string(),
                    tool_input: execution_input.clone(),
                    risk_level: decision.risk_level,
                    side_effect_scope: decision.side_effect_scope,
                    reason: Some(request.reason.clone()),
                    request_id: Some(request_id.clone()),
                    tool_output: None,
                    error_message: None,
                })
            } else {
                None
            };
            let wait_started = Instant::now();
            let (response_result, response_source) = if let Some(handoff) = matched_handoff {
                let (response, source) = if handoff.result.decision == PermissionDecision::Deny {
                    (handoff.result, "handoff")
                } else if let Some(invocation) = hook_invocation {
                    let runner = self
                        .options
                        .hook_runner
                        .clone()
                        .expect("hook runner presence checked above");
                    match runner.run(invocation).await {
                        Ok(hook_run) => match hook_result_to_broker_result(&hook_run) {
                            Some(hook_response)
                                if hook_response.decision != PermissionDecision::Allow =>
                            {
                                (hook_response, "hook")
                            }
                            _ => (handoff.result, "handoff"),
                        },
                        Err(_) => (handoff.result, "handoff"),
                    }
                } else {
                    (handoff.result, "handoff")
                };
                (Ok(response), source)
            } else {
                let linked = LinkedCancel::link(Some(cancel));
                let broker_signal = linked.token();
                let broker = self.permission_broker.clone();
                let broker_request = request.clone();
                let broker_options = PermissionBrokerRequestOptions {
                    claim_response: None,
                    signal: Some(broker_signal.clone()),
                    timeout_ms: self.options.permission_timeout_ms,
                };
                let mut broker_handle = tokio::spawn(async move {
                    broker
                        .request_permission(broker_request, broker_options)
                        .await
                });
                let outcome = if let Some(invocation) = hook_invocation {
                    let runner = self
                        .options
                        .hook_runner
                        .clone()
                        .expect("hook runner presence checked above");
                    race_permission_responders(
                        runner,
                        invocation,
                        &mut broker_handle,
                        &broker_signal,
                    )
                    .await
                } else {
                    let result = broker_handle.await.unwrap_or_else(|join_error| {
                        Err(CoreError::new(
                            CoreErrorType::UnknownError,
                            format!("Permission broker task failed: {join_error}"),
                        )
                        .recoverable(true))
                    });
                    (result, "broker")
                };
                drop(linked);
                outcome
            };
            permission_wait_ms =
                permission_wait_ms.saturating_add(wait_started.elapsed().as_millis() as u64);

            let mut response = match response_result {
                Ok(response) => response,
                Err(error) => {
                    return PermissionFlowOutcome::Denied(self.error_result(
                        &tool_call.id,
                        canonical_name,
                        error,
                        None,
                        started.elapsed(),
                        pre_hook_contexts.to_vec(),
                    ));
                }
            };
            if let Err(error) = validate_broker_result(&request, &mut response) {
                return PermissionFlowOutcome::Denied(self.error_result(
                    &tool_call.id,
                    canonical_name,
                    error,
                    None,
                    started.elapsed(),
                    pre_hook_contexts.to_vec(),
                ));
            }
            if response.decision == PermissionDecision::Modify && response.modified_input.is_none()
            {
                let error = CoreError::new(
                    CoreErrorType::InvalidInput,
                    "Invalid permission response; single-use requests cannot persist project rules",
                )
                .recoverable(true);
                return PermissionFlowOutcome::Denied(self.error_result(
                    &tool_call.id,
                    canonical_name,
                    error,
                    None,
                    started.elapsed(),
                    pre_hook_contexts.to_vec(),
                ));
            }

            match response.decision {
                PermissionDecision::Deny => {
                    let reason = response
                        .reason
                        .clone()
                        .unwrap_or_else(|| format!("Permission denied for {canonical_name}"));
                    let error = CoreError::permission_denied(reason).context(serde_json::json!({
                        "mode": mode,
                        "requestId": request_id,
                        "ruleId": decision.rule_id,
                        "toolName": canonical_name,
                        "reasonSource": response.reason_source,
                    }));
                    return PermissionFlowOutcome::Denied(self.error_result(
                        &tool_call.id,
                        canonical_name,
                        error,
                        None,
                        started.elapsed(),
                        pre_hook_contexts.to_vec(),
                    ));
                }
                PermissionDecision::Allow => {
                    if let Some(result) = self
                        .apply_granted_permission_updates(
                            &response,
                            &request_id,
                            &tool_call.id,
                            canonical_name,
                            started,
                            pre_hook_contexts,
                        )
                        .await
                    {
                        return PermissionFlowOutcome::Denied(result);
                    }
                    return PermissionFlowOutcome::Allowed {
                        execution_input,
                        permission_wait_ms,
                        input_adjustments: None,
                    };
                }
                PermissionDecision::Modify => {
                    let raw_modified = response
                        .modified_input
                        .clone()
                        .unwrap_or_else(|| execution_input.clone());
                    let normalized = normalize_top_level_json_string(raw_modified);
                    let validation =
                        validate_json_schema_value(&normalized, Some(&entry.input_schema));
                    if !validation.valid {
                        let error = CoreError::new(
                            CoreErrorType::ToolExecutionFailed,
                            "Tool input failed inputSchema validation",
                        )
                        .recoverable(true)
                        .context(serde_json::json!({
                            "errors": validation.errors.iter().take(20).collect::<Vec<_>>(),
                            "toolName": canonical_name,
                        }));
                        return PermissionFlowOutcome::Denied(self.error_result(
                            &tool_call.id,
                            canonical_name,
                            error,
                            None,
                            started.elapsed(),
                            pre_hook_contexts.to_vec(),
                        ));
                    }
                    if response_source == "hook" {
                        // Hook rewrites are untrusted: loop and re-run the full static
                        // permission check (hooks stay disabled, firstInput is false).
                        execution_input = normalized;
                        continue;
                    }
                    // Broker/user-adjusted input: hard denials (protected paths,
                    // disallowed tools, deny rules) still apply to the modified input.
                    let mut recheck_context = PermissionContext::new(
                        canonical_name.to_string(),
                        normalized.clone(),
                        mode,
                        entry.metadata.risk_level,
                    );
                    recheck_context.plan_enabled = plan_enabled;
                    recheck_context.pre_plan_mode = pre_plan_mode;
                    recheck_context.working_directory = Some(context.working_directory.clone());
                    let recheck_capability = entry.permission_capability(&normalized, &runtime_ctx);
                    let recheck_policy = entry.resolve_rule_policy(&normalized, &runtime_ctx);
                    let recheck_decision = {
                        let service = self
                            .permission_service
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner());
                        service.check_permission(
                            &recheck_context,
                            Some(&recheck_capability),
                            project_rules.as_ref(),
                            recheck_policy.as_deref(),
                        )
                    };
                    if recheck_decision.decision == PermissionRuleBehavior::Deny {
                        let reason = recheck_decision
                            .reason
                            .clone()
                            .unwrap_or_else(|| format!("Permission denied for {canonical_name}"));
                        let error =
                            CoreError::permission_denied(reason).context(serde_json::json!({
                                "mode": mode,
                                "requestId": request_id,
                                "ruleId": recheck_decision.rule_id,
                                "toolName": canonical_name,
                            }));
                        return PermissionFlowOutcome::Denied(self.error_result(
                            &tool_call.id,
                            canonical_name,
                            error,
                            None,
                            started.elapsed(),
                            pre_hook_contexts.to_vec(),
                        ));
                    }
                    execution_input = normalized;
                    if let Some(result) = self
                        .apply_granted_permission_updates(
                            &response,
                            &request_id,
                            &tool_call.id,
                            canonical_name,
                            started,
                            pre_hook_contexts,
                        )
                        .await
                    {
                        return PermissionFlowOutcome::Denied(result);
                    }
                    return PermissionFlowOutcome::Allowed {
                        execution_input,
                        permission_wait_ms,
                        input_adjustments: None,
                    };
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn apply_granted_permission_updates(
        &self,
        response: &PermissionBrokerResult,
        request_id: &str,
        tool_call_id: &str,
        canonical_name: &str,
        started: Instant,
        pre_hook_contexts: &[String],
    ) -> Option<ToolExecutionResult> {
        if !response.permission_updates.is_empty() {
            if let Some(store) = &self.options.project_permission_store {
                let current = match store.load_project_permission() {
                    Ok(Some(rules)) => rules,
                    Ok(None) => PermissionRuleset::empty(),
                    Err(cause) => {
                        let error = CoreError::new(
                            CoreErrorType::StorageError,
                            "Failed to persist project permission update",
                        )
                        .recoverable(true)
                        .context(serde_json::json!({
                            "cause": cause.message,
                            "requestId": request_id,
                            "sessionId": self.options.base_context.session_id,
                            "toolCallId": tool_call_id,
                            "toolName": canonical_name,
                        }));
                        return Some(self.error_result(
                            tool_call_id,
                            canonical_name,
                            error,
                            None,
                            started.elapsed(),
                            pre_hook_contexts.to_vec(),
                        ));
                    }
                };
                let next = apply_permission_updates(&current, &response.permission_updates);
                if let Err(cause) = store.save_project_permission(&next) {
                    let error = CoreError::new(
                        CoreErrorType::StorageError,
                        "Failed to persist project permission update",
                    )
                    .recoverable(true)
                    .context(serde_json::json!({
                        "cause": cause.message,
                        "requestId": request_id,
                        "sessionId": self.options.base_context.session_id,
                        "toolCallId": tool_call_id,
                        "toolName": canonical_name,
                    }));
                    return Some(self.error_result(
                        tool_call_id,
                        canonical_name,
                        error,
                        None,
                        started.elapsed(),
                        pre_hook_contexts.to_vec(),
                    ));
                }
            }
        }
        if !response.session_permission_updates.is_empty() {
            let mut service = self
                .permission_service
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            service.grant_session_permission(&response.session_permission_updates);
        }
        None
    }

    async fn run_pre_tool_use_hook(
        &self,
        context: &ToolContext,
        tool_call_id: &str,
        tool_name: &str,
        input: &Value,
        mode: CollaborationMode,
        entry: &ToolSpec,
    ) -> HookRunResult {
        let Some(runner) = self.options.hook_runner.as_ref() else {
            return HookRunResult::default();
        };
        let invocation = HookInvocation {
            event: HookEventName::PreToolUse,
            cwd: context.working_directory.clone(),
            mode,
            session_id: context.session_id.clone(),
            turn_id: context.turn_id.clone(),
            trace_id: context.trace_id.clone(),
            tool_call_id: tool_call_id.to_string(),
            tool_name: tool_name.to_string(),
            tool_input: input.clone(),
            risk_level: entry.metadata.risk_level,
            side_effect_scope: Some(entry.metadata.side_effect_scope),
            reason: None,
            request_id: None,
            tool_output: None,
            error_message: None,
        };
        runner.run(invocation).await.unwrap_or_default()
    }

    #[allow(clippy::too_many_arguments)]
    async fn run_post_tool_hook(
        &self,
        event: HookEventName,
        context: &ToolContext,
        tool_call_id: &str,
        tool_name: &str,
        input: &Value,
        mode: CollaborationMode,
        risk_level: RiskLevel,
        output: Option<Value>,
        error_message: Option<String>,
    ) -> Vec<String> {
        let Some(runner) = self.options.hook_runner.as_ref() else {
            return Vec::new();
        };
        let invocation = HookInvocation {
            event,
            cwd: context.working_directory.clone(),
            mode,
            session_id: context.session_id.clone(),
            turn_id: context.turn_id.clone(),
            trace_id: context.trace_id.clone(),
            tool_call_id: tool_call_id.to_string(),
            tool_name: tool_name.to_string(),
            tool_input: input.clone(),
            risk_level,
            side_effect_scope: None,
            reason: None,
            request_id: None,
            tool_output: output,
            error_message,
        };
        match runner.run(invocation).await {
            Ok(result) => format_hook_contexts(event, tool_name, &result.additional_contexts),
            Err(_) => Vec::new(),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn error_result(
        &self,
        tool_call_id: &str,
        tool_name: &str,
        error: CoreError,
        model_content: Option<String>,
        elapsed: Duration,
        hook_contexts: Vec<String>,
    ) -> ToolExecutionResult {
        ToolExecutionResult {
            tool_call_id: tool_call_id.to_string(),
            tool_name: tool_name.to_string(),
            success: false,
            output: None,
            error: Some(ToolExecutionError::from_core_error(&error)),
            model_content,
            model_content_blocks: Vec::new(),
            hook_additional_contexts: hook_contexts,
            duration_ms: elapsed.as_millis() as u64,
        }
    }
}

// -----------------------------------------------
// Helpers
// -----------------------------------------------

fn normalize_top_level_json_string(input: Value) -> Value {
    match input {
        Value::String(text) => serde_json::from_str::<Value>(&text).unwrap_or(Value::String(text)),
        other => other,
    }
}

fn normalize_tool_error(
    error: ToolError,
    canonical_name: &str,
    call_id: &str,
) -> (CoreError, Option<String>) {
    match error {
        ToolError::HandlerFailure(failure) => {
            let model_content = Some(format!(
                "<tool_use_error>{}</tool_use_error>",
                failure.message
            ));
            let core = CoreError::from_handler_failure(failure, canonical_name, call_id);
            (core, model_content)
        }
        ToolError::Core(core) => {
            let model_content = core
                .tool_handler_failure
                .as_ref()
                .map(|failure| format!("<tool_use_error>{}</tool_use_error>", failure.message));
            (core, model_content)
        }
    }
}

fn default_model_content(output: &Value) -> String {
    match output {
        Value::String(text) => text.clone(),
        other => serde_json::to_string(other).unwrap_or_default(),
    }
}

fn format_hook_contexts(event: HookEventName, tool_name: &str, contexts: &[String]) -> Vec<String> {
    contexts
        .iter()
        .map(|context| {
            format!(
                "{}:{} hook additional context: {}",
                event.as_str(),
                tool_name,
                context
            )
        })
        .collect()
}

fn resolve_execution_timeout(
    entry: &ToolSpec,
    input: &Value,
    default_timeout_ms: u64,
) -> Option<(u64, u64)> {
    match &entry.timeout {
        ToolTimeoutPolicy::None => None,
        ToolTimeoutPolicy::Timed {
            default_ms,
            max_ms,
            allow_call_override,
            cleanup_grace_ms,
        } => {
            let mut timeout = if *default_ms == 0 {
                default_timeout_ms
            } else {
                *default_ms
            };
            if *allow_call_override {
                // Tools such as `js` expose `timeout_ms`; others (e.g. Bash) use
                // `timeout`. Honor a numerically valid `timeout_ms` first, then
                // fall back to a numerically valid `timeout` (so e.g.
                // `"timeout_ms": null` or `"timeout_ms": "60000"` does not
                // suppress a valid `timeout` field).
                let valid_positive = |value: &Value| {
                    value
                        .as_f64()
                        .filter(|requested| requested.is_finite() && *requested > 0.0)
                };
                let requested = input
                    .get("timeout_ms")
                    .and_then(valid_positive)
                    .or_else(|| input.get("timeout").and_then(valid_positive));
                if let Some(requested) = requested {
                    let mut ms = requested.floor() as u64;
                    if ms == 0 {
                        ms = 1;
                    }
                    if let Some(max) = max_ms {
                        ms = ms.min(*max);
                    }
                    timeout = ms;
                }
            }
            Some((timeout.max(1), cleanup_grace_ms.unwrap_or(0)))
        }
    }
}

/// Race the PermissionRequest hook chain against the broker. Whichever answers first wins;
/// the hook forfeits on error or when it returns no decision. When the hook wins, the
/// broker's cancellation token is cancelled so pending approvals are cleaned up.
async fn race_permission_responders(
    runner: Arc<dyn HookRunner>,
    invocation: HookInvocation,
    broker_handle: &mut tokio::task::JoinHandle<Result<PermissionBrokerResult, CoreError>>,
    broker_signal: &CancelToken,
) -> (Result<PermissionBrokerResult, CoreError>, &'static str) {
    let hook_future = runner.run(invocation);
    tokio::pin!(hook_future);
    let mut hook_settled = false;
    loop {
        tokio::select! {
            biased;
            joined = &mut *broker_handle => {
                let result = joined.unwrap_or_else(|join_error| {
                    Err(CoreError::new(
                        CoreErrorType::UnknownError,
                        format!("Permission broker task failed: {join_error}"),
                    )
                    .recoverable(true))
                });
                return (result, "broker");
            }
            hook_result = &mut hook_future, if !hook_settled => {
                hook_settled = true;
                if let Ok(hook_run) = hook_result {
                    if let Some(broker_result) = hook_result_to_broker_result(&hook_run) {
                        broker_signal.cancel();
                        return (Ok(broker_result), "hook");
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tool::handlers::{create_bash_tool_spec, create_js_tool_spec};
    use serde_json::json;

    #[test]
    fn resolve_execution_timeout_honors_timeout_ms_override() {
        let js = create_js_tool_spec();
        assert_eq!(
            resolve_execution_timeout(&js, &json!({"code": "1", "title": "default"}), 120_000),
            Some((30_000, 2_000))
        );
        assert_eq!(
            resolve_execution_timeout(
                &js,
                &json!({"code": "1", "title": "long", "timeout_ms": 60_000}),
                120_000
            ),
            Some((60_000, 2_000))
        );
        assert_eq!(
            resolve_execution_timeout(
                &js,
                &json!({"code": "1", "title": "clamped", "timeout_ms": 999_999}),
                120_000
            ),
            Some((120_000, 2_000))
        );
        // `timeout_ms` wins when both fields are present.
        assert_eq!(
            resolve_execution_timeout(
                &js,
                &json!({"code": "1", "title": "both", "timeout_ms": 45_000, "timeout": 5_000}),
                120_000
            ),
            Some((45_000, 2_000))
        );
    }

    #[test]
    fn resolve_execution_timeout_keeps_timeout_field_behavior() {
        let bash = create_bash_tool_spec();
        assert_eq!(
            resolve_execution_timeout(&bash, &json!({"command": "echo hi"}), 120_000),
            Some((120_000, 1_000))
        );
        assert_eq!(
            resolve_execution_timeout(
                &bash,
                &json!({"command": "echo hi", "timeout": 5_000}),
                120_000
            ),
            Some((5_000, 1_000))
        );
        assert_eq!(
            resolve_execution_timeout(
                &bash,
                &json!({"command": "echo hi", "timeout": 9_999_999}),
                120_000
            ),
            Some((600_000, 1_000))
        );
        assert_eq!(
            resolve_execution_timeout(&bash, &json!({"command": "echo hi", "timeout": 0}), 120_000),
            Some((120_000, 1_000))
        );
    }

    #[test]
    fn resolve_execution_timeout_falls_back_on_invalid_timeout_ms() {
        let js = create_js_tool_spec();
        // Non-numeric / null `timeout_ms` must not suppress a valid `timeout`.
        for timeout_ms in [
            json!(null),
            json!("60000"),
            json!(false),
            json!(-5),
            json!(0),
        ] {
            assert_eq!(
                resolve_execution_timeout(
                    &js,
                    &json!({"code": "1", "title": "t", "timeout_ms": timeout_ms, "timeout": 5_000}),
                    120_000
                ),
                Some((5_000, 2_000)),
                "timeout_ms = {timeout_ms}"
            );
        }
        // Valid `timeout_ms` still wins over `timeout`.
        assert_eq!(
            resolve_execution_timeout(
                &js,
                &json!({"code": "1", "title": "t", "timeout_ms": 12_345, "timeout": 5_000}),
                120_000
            ),
            Some((12_345, 2_000))
        );
        // Fractional positive values floor and clamp to at least 1 ms.
        assert_eq!(
            resolve_execution_timeout(
                &js,
                &json!({"code": "1", "title": "t", "timeout_ms": 0.5}),
                120_000
            ),
            Some((1, 2_000))
        );
        assert_eq!(
            resolve_execution_timeout(
                &js,
                &json!({"code": "1", "title": "t", "timeout_ms": 1.9}),
                120_000
            ),
            Some((1, 2_000))
        );
        // Invalid `timeout_ms` with invalid `timeout` falls back to the default.
        assert_eq!(
            resolve_execution_timeout(
                &js,
                &json!({"code": "1", "title": "t", "timeout_ms": "60000", "timeout": -1}),
                120_000
            ),
            Some((30_000, 2_000))
        );
    }

    struct TimeoutCancelHandler {
        cancelled: Arc<std::sync::atomic::AtomicBool>,
    }

    #[async_trait]
    impl crate::tool::spec::ToolHandler for TimeoutCancelHandler {
        async fn handle(&self, _input: Value, context: &ToolContext) -> Result<Value, ToolError> {
            let cancel = context.cancel.clone();
            let cancelled = self.cancelled.clone();
            // Simulates detached work (for example a `spawn_blocking` browser port call)
            // that is no longer polled by the executor once the handler future is dropped.
            tokio::spawn(async move {
                cancel.cancelled().await;
                cancelled.store(true, std::sync::atomic::Ordering::SeqCst);
            });
            tokio::time::sleep(Duration::from_secs(5)).await;
            Ok(json!({"done": true}))
        }
    }

    #[tokio::test]
    async fn handler_timeout_cancels_the_call_token_for_detached_work() {
        use crate::types::{ToolMetadata, ToolPermissionSpec};
        use std::sync::atomic::{AtomicBool, Ordering};

        let cancelled = Arc::new(AtomicBool::new(false));
        let metadata = ToolMetadata::new(
            "TimeoutCancelTool",
            true,
            false,
            true,
            SideEffectScope::None,
            RiskLevel::Low,
            true,
        )
        .description("test timeout cancellation");
        let permission = ToolPermissionSpec {
            permission: "read".to_string(),
            reason: "test".to_string(),
            risk_level: RiskLevel::Low,
            side_effect_scope: SideEffectScope::None,
            needs_approval: false,
            pattern_sources: Vec::new(),
            always_allow_pattern_sources: Vec::new(),
            deny_priority: DenyPriority::BeforeAsk,
            always_ask: None,
            ask_options: None,
            confirmation_handled_by_tool: None,
        };
        let mut spec = ToolSpec::new(
            metadata,
            "read",
            permission,
            Arc::new(TimeoutCancelHandler {
                cancelled: cancelled.clone(),
            }),
            json!({
                "type": "object",
                "properties": {},
                "additionalProperties": false
            }),
        );
        spec.timeout = ToolTimeoutPolicy::Timed {
            default_ms: 40,
            max_ms: None,
            allow_call_override: false,
            cleanup_grace_ms: None,
        };
        let mut registry = ToolRegistry::new();
        registry.register(Arc::new(spec));
        let context = ToolContext::new(".", ".", "session-timeout-cancel")
            .with_mode(CollaborationMode::Build);
        let executor = ToolExecutor::new(registry, ToolExecutorOptions::new(context));
        let result = executor
            .execute(ToolCall::new(
                "call-timeout-cancel",
                "TimeoutCancelTool",
                json!({}),
            ))
            .await;
        assert!(!result.success);
        assert_eq!(result.error_type(), Some("tool_timeout"));
        assert!(result
            .error
            .as_ref()
            .unwrap()
            .message
            .contains("timed out after 40ms"));
        assert!(result.model_content.is_none());
        let deadline = Instant::now() + Duration::from_secs(1);
        while !cancelled.load(Ordering::SeqCst) && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(
            cancelled.load(Ordering::SeqCst),
            "timeout must cancel the handler's context.cancel token"
        );
    }
}
