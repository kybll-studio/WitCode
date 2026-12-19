//! EnterPlanMode / ExitPlanMode tools backed by `SessionModePort`.

use std::sync::Arc;

use async_trait::async_trait;
use serde_json::{json, Value};

use crate::error::{CoreError, CoreErrorType, ToolError, ToolHandlerFailure};
use crate::permission::plan_mode_policy::{ENTER_PLAN_MODE_TOOL_NAME, EXIT_PLAN_MODE_TOOL_NAME};
use crate::tool::context::{SessionModeTransitionInput, ToolContext};
use crate::tool::spec::{ToolHandler, ToolSpec};
use crate::types::{
    CollaborationMode, DenyPriority, RiskLevel, SideEffectScope, ToolMetadata,
    ToolPermissionPatternSource, ToolPermissionSpec,
};

pub const PLAN_MODE_MAX_PLAN_CHARS: usize = 20_000;

#[derive(Debug, Clone, PartialEq, Eq)]
struct AllowedPrompt {
    tool: String,
    prompt: String,
}

fn parse_enter_input(input: &Value) -> Result<(), String> {
    match input.as_object() {
        Some(object) if object.is_empty() => Ok(()),
        Some(_) => Err("EnterPlanMode does not accept any input fields".to_string()),
        None => Err("EnterPlanMode input must be an object".to_string()),
    }
}

fn parse_exit_input(input: &Value) -> Result<(String, Option<Vec<AllowedPrompt>>), String> {
    let Some(object) = input.as_object() else {
        return Err("ExitPlanMode input must be an object".to_string());
    };
    let Some(plan) = object.get("plan").and_then(Value::as_str) else {
        return Err("`plan` must be a string".to_string());
    };
    if plan.is_empty() || plan.trim().is_empty() {
        return Err("String must contain at least 1 character(s)".to_string());
    }
    if plan.chars().count() > PLAN_MODE_MAX_PLAN_CHARS {
        return Err(format!(
            "String must contain at most {PLAN_MODE_MAX_PLAN_CHARS} character(s)"
        ));
    }
    let allowed_prompts = match object.get("allowedPrompts") {
        None | Some(Value::Null) => None,
        Some(Value::Array(items)) => {
            let mut parsed = Vec::with_capacity(items.len());
            for item in items {
                let Some(prompt_object) = item.as_object() else {
                    return Err("Each allowed prompt must be an object".to_string());
                };
                for key in prompt_object.keys() {
                    if !matches!(key.as_str(), "tool" | "prompt") {
                        return Err(format!("Unknown allowed prompt field: {key}"));
                    }
                }
                let tool = prompt_object
                    .get("tool")
                    .and_then(Value::as_str)
                    .ok_or_else(|| "`tool` must be a string".to_string())?;
                if tool != "Bash" {
                    return Err("`tool` must be Bash".to_string());
                }
                let prompt = prompt_object
                    .get("prompt")
                    .and_then(Value::as_str)
                    .ok_or_else(|| "`prompt` must be a string".to_string())?;
                parsed.push(AllowedPrompt {
                    tool: tool.to_string(),
                    prompt: prompt.to_string(),
                });
            }
            Some(parsed)
        }
        Some(_) => return Err("`allowedPrompts` must be an array".to_string()),
    };
    Ok((plan.to_string(), allowed_prompts))
}

fn transition_input(context: &ToolContext) -> SessionModeTransitionInput {
    SessionModeTransitionInput {
        tool_call_id: Some(context.tool_call_id.clone()),
        trace_id: Some(context.trace_id.clone()),
        turn_id: context.turn_id.clone(),
    }
}

pub struct EnterPlanModeHandler;

#[async_trait]
impl ToolHandler for EnterPlanModeHandler {
    async fn handle(&self, input: Value, context: &ToolContext) -> Result<Value, ToolError> {
        parse_enter_input(&input)
            .map_err(|message| ToolError::HandlerFailure(ToolHandlerFailure::new(1, message)))?;
        let port = context.session_mode_port.clone().ok_or_else(|| {
            ToolError::Core(CoreError::new(
                CoreErrorType::ConfigurationError,
                format!("SessionModePort is not configured for {ENTER_PLAN_MODE_TOOL_NAME}"),
            ))
        })?;
        let transition = port.enter_plan_mode(Some(&transition_input(context)))?;
        Ok(json!({
            "message": "Entered plan mode. You should now focus on exploring the codebase and designing an implementation approach.",
            "mode": transition.mode,
            "previousMode": transition.previous_mode,
            "planEnabled": transition.plan_enabled,
            "previousPlanEnabled": transition.previous_plan_enabled
        }))
    }
}

pub struct ExitPlanModeHandler;

#[async_trait]
impl ToolHandler for ExitPlanModeHandler {
    async fn handle(&self, input: Value, context: &ToolContext) -> Result<Value, ToolError> {
        let (plan, allowed_prompts) = parse_exit_input(&input)
            .map_err(|message| ToolError::HandlerFailure(ToolHandlerFailure::new(1, message)))?;
        let port = context.session_mode_port.clone().ok_or_else(|| {
            ToolError::Core(CoreError::new(
                CoreErrorType::ConfigurationError,
                format!("SessionModePort is not configured for {EXIT_PLAN_MODE_TOOL_NAME}"),
            ))
        })?;
        let plan_active = port
            .is_plan_enabled()
            .unwrap_or(port.get_mode() == CollaborationMode::Plan);
        if !plan_active {
            return Err(ToolError::Core(
                CoreError::new(
                    CoreErrorType::InvalidStateTransition,
                    "You are not in plan mode. This tool is only for exiting plan mode after writing a plan. If your plan was already approved, continue with implementation.",
                )
                .recoverable(true)
                .context(json!({
                    "toolCallId": context.tool_call_id,
                    "toolName": EXIT_PLAN_MODE_TOOL_NAME
                })),
            ));
        }
        let transition = port.exit_plan_mode(Some(&transition_input(context)))?;
        let mut output = json!({
            "approved": true,
            "plan": plan,
            "planEnabled": transition.plan_enabled,
            "previousPlanEnabled": transition.previous_plan_enabled,
            "mode": transition.mode,
            "previousMode": transition.previous_mode
        });
        if let Some(allowed_prompts) = allowed_prompts {
            output["allowedPrompts"] = json!(allowed_prompts
                .iter()
                .map(|item| json!({"tool": item.tool, "prompt": item.prompt}))
                .collect::<Vec<_>>());
        }
        Ok(output)
    }
}

fn validate_enter_input(input: &Value) -> Result<(), ToolHandlerFailure> {
    parse_enter_input(input).map_err(|message| ToolHandlerFailure::new(1, message))
}

fn validate_exit_input(input: &Value) -> Result<(), ToolHandlerFailure> {
    parse_exit_input(input)
        .map(|_| ())
        .map_err(|message| ToolHandlerFailure::new(1, message))
}

fn plan_permission(permission: &str, reason: &str, needs_approval: bool) -> ToolPermissionSpec {
    ToolPermissionSpec {
        permission: permission.to_string(),
        reason: reason.to_string(),
        risk_level: RiskLevel::Low,
        side_effect_scope: SideEffectScope::Session,
        needs_approval,
        pattern_sources: vec![ToolPermissionPatternSource::ToolName],
        always_allow_pattern_sources: vec![ToolPermissionPatternSource::ToolName],
        deny_priority: DenyPriority::BeforeAsk,
        always_ask: None,
        ask_options: None,
        confirmation_handled_by_tool: None,
    }
}

pub fn create_enter_plan_mode_tool_spec() -> ToolSpec {
    let mut metadata = ToolMetadata::new(
        ENTER_PLAN_MODE_TOOL_NAME,
        false,
        false,
        false,
        SideEffectScope::Session,
        RiskLevel::Low,
        false,
    )
    .description("Enter read-only planning mode before implementation.")
    .timeout_ms(30_000)
    .max_output_bytes(100_000);
    metadata.requires_user_interaction = Some(false);
    metadata.allowed_in_plan_mode = None;
    let mut spec = ToolSpec::new(
        metadata,
        "Enter read-only planning mode before implementation",
        plan_permission(
            "plan.enter",
            "EnterPlanMode changes session mode to plan",
            false,
        ),
        Arc::new(EnterPlanModeHandler),
        json!({"type": "object", "properties": {}, "additionalProperties": false}),
    );
    spec.validate_input = Some(Arc::new(|input, _ctx| validate_enter_input(input)));
    spec
}

pub fn create_exit_plan_mode_tool_spec() -> ToolSpec {
    let mut metadata = ToolMetadata::new(
        EXIT_PLAN_MODE_TOOL_NAME,
        false,
        false,
        false,
        SideEffectScope::Session,
        RiskLevel::Low,
        true,
    )
    .description("Request user approval for the plan and exit planning mode before coding.")
    .timeout_ms(30_000)
    .max_output_bytes(100_000);
    metadata.requires_user_interaction = Some(true);
    let mut spec = ToolSpec::new(
        metadata,
        "Request user approval for the plan and exit planning mode before coding",
        plan_permission(
            "plan.exit",
            "ExitPlanMode changes session mode after user plan approval",
            true,
        ),
        Arc::new(ExitPlanModeHandler),
        json!({
            "type": "object",
            "properties": {
                "plan": {"type": "string", "minLength": 1, "maxLength": PLAN_MODE_MAX_PLAN_CHARS},
                "allowedPrompts": {
                    "type": "array",
                    "items": {
                        "type": "object",
                        "properties": {
                            "tool": {"type": "string", "enum": ["Bash"]},
                            "prompt": {"type": "string"}
                        },
                        "required": ["tool", "prompt"],
                        "additionalProperties": false
                    }
                }
            },
            "required": ["plan"]
        }),
    );
    spec.validate_input = Some(Arc::new(|input, _ctx| validate_exit_input(input)));
    spec
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tool::context::{InMemorySessionState, SessionModePort};

    #[tokio::test]
    async fn enter_and_exit_plan_mode_transitions() {
        let dir = tempfile::tempdir().unwrap();
        let state = Arc::new(InMemorySessionState::new(CollaborationMode::Build));
        let ctx = Arc::new(
            ToolContext::new(dir.path(), dir.path(), "session-plan")
                .with_session_mode_port(state.clone()),
        );
        // Exiting outside plan mode fails.
        let error = ExitPlanModeHandler
            .handle(json!({"plan": "do it"}), &ctx)
            .await
            .unwrap_err();
        match error {
            ToolError::Core(core) => {
                assert_eq!(core.error_type, CoreErrorType::InvalidStateTransition);
                assert!(core.recoverable);
            }
            other => panic!("unexpected {other:?}"),
        }

        let entered = EnterPlanModeHandler.handle(json!({}), &ctx).await.unwrap();
        assert_eq!(entered["mode"], "plan");
        assert_eq!(entered["previousMode"], "build");
        assert_eq!(entered["planEnabled"], true);
        assert!(entered["message"]
            .as_str()
            .unwrap()
            .contains("Entered plan mode"));
        assert_eq!(state.get_mode(), CollaborationMode::Plan);

        let exited = ExitPlanModeHandler
            .handle(
                json!({
                    "plan": "1. Do the thing",
                    "allowedPrompts": [{"tool": "Bash", "prompt": "run tests"}]
                }),
                &ctx,
            )
            .await
            .unwrap();
        assert_eq!(exited["approved"], true);
        assert_eq!(exited["mode"], "build");
        assert_eq!(exited["previousMode"], "plan");
        assert_eq!(exited["plan"], "1. Do the thing");
        assert_eq!(exited["allowedPrompts"][0]["prompt"], "run tests");
        assert_eq!(state.get_mode(), CollaborationMode::Build);
    }

    #[tokio::test]
    async fn plan_validation_rejects_blank_and_oversized_plans() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = ToolContext::new(dir.path(), dir.path(), "session-plan");
        assert!(EnterPlanModeHandler
            .handle(json!({"x": 1}), &ctx)
            .await
            .is_err());
        assert!(ExitPlanModeHandler
            .handle(json!({"plan": "   "}), &ctx)
            .await
            .is_err());
        let huge = "x".repeat(PLAN_MODE_MAX_PLAN_CHARS + 1);
        assert!(ExitPlanModeHandler
            .handle(json!({"plan": huge}), &ctx)
            .await
            .is_err());
        let wrong_tool = ExitPlanModeHandler
            .handle(
                json!({"plan": "ok", "allowedPrompts": [{"tool": "Write", "prompt": "x"}]}),
                &ctx,
            )
            .await
            .unwrap_err();
        assert!(matches!(wrong_tool, ToolError::HandlerFailure(ref f) if f.error_code == 1));
        // Missing port -> configuration error.
        let missing = EnterPlanModeHandler
            .handle(json!({}), &ctx)
            .await
            .unwrap_err();
        assert!(matches!(
            missing,
            ToolError::Core(ref core) if core.error_type == CoreErrorType::ConfigurationError
        ));
    }
}
