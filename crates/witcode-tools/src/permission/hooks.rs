//! Hook permission decision folding.
//! Ported from `core/src/tool/executor/hook-flow.ts`:
//! PreToolUse hooks may only tighten, and may never lift an `alwaysAsk` ask.

use crate::types::{
    CollaborationMode, PermissionBrokerResult, PermissionDecision, PermissionDecisionResult,
    PermissionOptionsPolicy, PermissionRuleBehavior, PermissionUpdate,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum HookPermissionBehavior {
    Allow,
    Ask,
    Deny,
}

#[derive(Debug, Clone, Default)]
pub struct PermissionRequestHookDecision {
    pub behavior: Option<HookPermissionBehavior>,
    pub message: Option<String>,
    pub updated_input: Option<Value>,
    pub permission_updates: Vec<PermissionUpdate>,
    pub updated_permissions: Vec<PermissionUpdate>,
}

/// Aggregated result of running hooks for a tool event.
#[derive(Debug, Clone, Default)]
pub struct HookRunResult {
    pub permission_behavior: Option<HookPermissionBehavior>,
    pub hook_permission_decision_reason: Option<String>,
    pub additional_contexts: Vec<String>,
    pub updated_input: Option<Value>,
    pub prevent_continuation: bool,
    pub stop_reason: Option<String>,
    pub permission_request_decision: Option<PermissionRequestHookDecision>,
}

/// Apply PreToolUse hook permission behavior on top of the static permission decision.
///
/// Direction is strictly one-way:
/// - deny decisions are immutable;
/// - hook `allow` can lift an ordinary `ask` (including mode/rule-derived asks), but
///   NEVER an `alwaysAsk` ask (that is a structural marker, not a ruleId string);
/// - hook `ask` can tighten an `allow`;
/// - `approvalMode: "user-once"` decisions must be handled by the caller (no hooks).
pub fn apply_pre_tool_permission_decision(
    mut permission_decision: PermissionDecisionResult,
    hook_result: &HookRunResult,
    mode: CollaborationMode,
) -> PermissionDecisionResult {
    if permission_decision.decision == PermissionRuleBehavior::Deny {
        return permission_decision;
    }
    if hook_result.permission_behavior == Some(HookPermissionBehavior::Allow)
        && permission_decision.decision == PermissionRuleBehavior::Ask
        && !permission_decision.always_ask
    {
        permission_decision.allowed = true;
        permission_decision.decision = PermissionRuleBehavior::Allow;
        permission_decision.escalated = false;
        permission_decision.mode = mode;
        permission_decision.reason = Some(
            hook_result
                .hook_permission_decision_reason
                .clone()
                .unwrap_or_else(|| "Tool was allowed by PreToolUse hook".to_string()),
        );
        permission_decision.rule_id = "hook.PreToolUse.allow".to_string();
        return permission_decision;
    }
    if hook_result.permission_behavior == Some(HookPermissionBehavior::Ask)
        && permission_decision.decision == PermissionRuleBehavior::Allow
    {
        permission_decision.allowed = false;
        permission_decision.decision = PermissionRuleBehavior::Ask;
        permission_decision.escalated = true;
        permission_decision.mode = mode;
        permission_decision.reason = Some(
            hook_result
                .hook_permission_decision_reason
                .clone()
                .unwrap_or_else(|| "Tool requires approval by PreToolUse hook".to_string()),
        );
        permission_decision.rule_id = "hook.PreToolUse.ask".to_string();
        return permission_decision;
    }
    permission_decision
}

/// Convert a PermissionRequest hook result into a broker result, mirroring
/// `runPermissionRequestHooks`. Returns `None` when hooks did not answer.
pub fn hook_result_to_broker_result(hook_result: &HookRunResult) -> Option<PermissionBrokerResult> {
    if hook_result.prevent_continuation {
        return Some(PermissionBrokerResult::deny(
            hook_result
                .stop_reason
                .clone()
                .unwrap_or_else(|| "Denied by PermissionRequest hook".to_string()),
        ));
    }
    if let Some(decision) = &hook_result.permission_request_decision {
        if decision.behavior == Some(HookPermissionBehavior::Deny) {
            return Some(PermissionBrokerResult::deny(
                decision
                    .message
                    .clone()
                    .unwrap_or_else(|| "Denied by PermissionRequest hook".to_string()),
            ));
        }
        let updates = if !decision.permission_updates.is_empty() {
            decision.permission_updates.clone()
        } else {
            decision.updated_permissions.clone()
        };
        let reason = if decision.updated_input.is_some() {
            "Allowed with modified input by PermissionRequest hook"
        } else {
            "Allowed by PermissionRequest hook"
        };
        return Some(PermissionBrokerResult {
            decision: if decision.updated_input.is_some() {
                PermissionDecision::Modify
            } else {
                PermissionDecision::Allow
            },
            reason: Some(reason.to_string()),
            preserve_reason_formatting: None,
            reason_source: None,
            modified_input: decision.updated_input.clone(),
            args_hash: None,
            permission_updates: updates,
            session_permission_updates: Vec::new(),
            input_adjustments: None,
            resolved_at: Some(chrono::Utc::now()),
        });
    }
    match hook_result.permission_behavior {
        Some(HookPermissionBehavior::Deny) => Some(PermissionBrokerResult::deny(
            hook_result
                .stop_reason
                .clone()
                .unwrap_or_else(|| "Denied by PermissionRequest hook".to_string()),
        )),
        Some(HookPermissionBehavior::Allow) => Some(PermissionBrokerResult {
            decision: PermissionDecision::Allow,
            reason: Some("Allowed by PermissionRequest hook".to_string()),
            ..PermissionBrokerResult::allow()
        }),
        _ => None,
    }
}

// keep PermissionOptionsPolicy import used for tests / future callers
#[allow(dead_code)]
fn _policy_type_anchor(_: Option<PermissionOptionsPolicy>) {}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{PermissionContext, PermissionToolCapability};

    fn ask_decision(always_ask: bool) -> PermissionDecisionResult {
        PermissionDecisionResult {
            approval_mode: None,
            options_policy: None,
            decision: PermissionRuleBehavior::Ask,
            allowed: false,
            reason: Some("needs approval".into()),
            modified_input: None,
            escalated: true,
            mode: CollaborationMode::Build,
            rule_id: if always_ask {
                "tool.alwaysAsk".into()
            } else {
                "mode.build.sideEffect".into()
            },
            risk_level: crate::types::RiskLevel::Low,
            side_effect_scope: None,
            always_ask,
        }
    }

    fn allow_decision() -> PermissionDecisionResult {
        PermissionDecisionResult {
            approval_mode: None,
            options_policy: None,
            decision: PermissionRuleBehavior::Allow,
            allowed: true,
            reason: Some("ok".into()),
            modified_input: None,
            escalated: false,
            mode: CollaborationMode::Build,
            rule_id: "mode.build.readOnly".into(),
            risk_level: crate::types::RiskLevel::Low,
            side_effect_scope: None,
            always_ask: false,
        }
    }

    fn hook_allow() -> HookRunResult {
        HookRunResult {
            permission_behavior: Some(HookPermissionBehavior::Allow),
            hook_permission_decision_reason: Some("hook says yes".into()),
            ..HookRunResult::default()
        }
    }

    #[test]
    fn pre_tool_hook_allow_lifts_ordinary_ask() {
        let decision = apply_pre_tool_permission_decision(
            ask_decision(false),
            &hook_allow(),
            CollaborationMode::Build,
        );
        assert_eq!(decision.decision, PermissionRuleBehavior::Allow);
        assert!(decision.allowed);
        assert_eq!(decision.rule_id, "hook.PreToolUse.allow");
    }

    #[test]
    fn pre_tool_hook_allow_never_lifts_always_ask() {
        let decision = apply_pre_tool_permission_decision(
            ask_decision(true),
            &hook_allow(),
            CollaborationMode::Yolo,
        );
        assert_eq!(decision.decision, PermissionRuleBehavior::Ask);
        assert_eq!(decision.rule_id, "tool.alwaysAsk");
        assert!(decision.always_ask);
        assert!(!decision.allowed);
    }

    #[test]
    fn pre_tool_hook_can_tighten_allow_to_ask() {
        let hook = HookRunResult {
            permission_behavior: Some(HookPermissionBehavior::Ask),
            hook_permission_decision_reason: Some("tighten".into()),
            ..HookRunResult::default()
        };
        let decision =
            apply_pre_tool_permission_decision(allow_decision(), &hook, CollaborationMode::Edit);
        assert_eq!(decision.decision, PermissionRuleBehavior::Ask);
        assert_eq!(decision.rule_id, "hook.PreToolUse.ask");
        assert!(!decision.allowed);
    }

    #[test]
    fn deny_is_immutable_under_hooks() {
        let mut deny = ask_decision(false);
        deny.decision = PermissionRuleBehavior::Deny;
        deny.allowed = false;
        deny.rule_id = "rule.disallowedTools".into();
        let decision =
            apply_pre_tool_permission_decision(deny, &hook_allow(), CollaborationMode::Yolo);
        assert_eq!(decision.decision, PermissionRuleBehavior::Deny);
        assert_eq!(decision.rule_id, "rule.disallowedTools");
    }

    #[test]
    fn hook_allow_does_not_widen_unrelated_allow() {
        let decision = apply_pre_tool_permission_decision(
            allow_decision(),
            &hook_allow(),
            CollaborationMode::Build,
        );
        assert_eq!(decision.rule_id, "mode.build.readOnly");
    }

    #[test]
    fn sanity_permission_context_construct() {
        let ctx = PermissionContext::new(
            "Read",
            serde_json::json!({}),
            CollaborationMode::Build,
            crate::types::RiskLevel::Low,
        );
        assert_eq!(ctx.tool_name, "Read");
        let _cap = PermissionToolCapability::default();
    }
}
