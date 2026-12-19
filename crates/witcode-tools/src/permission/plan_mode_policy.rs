//! Port of `core/src/permission/plan-mode-policy.ts`.

use crate::types::CollaborationMode;

pub const ENTER_PLAN_MODE_TOOL_NAME: &str = "EnterPlanMode";
pub const EXIT_PLAN_MODE_TOOL_NAME: &str = "ExitPlanMode";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlanModeTransitionPermission {
    pub behavior: PlanModeTransitionBehavior,
    pub reason: String,
    pub rule_id: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlanModeTransitionBehavior {
    Allow,
    Deny,
}

pub struct PlanModeTransitionContext<'a> {
    pub tool_name: &'a str,
    pub mode: CollaborationMode,
    pub plan_enabled: Option<bool>,
}

pub fn resolve_plan_mode_transition_permission(
    context: &PlanModeTransitionContext<'_>,
) -> Option<PlanModeTransitionPermission> {
    if context.tool_name == ENTER_PLAN_MODE_TOOL_NAME {
        return Some(PlanModeTransitionPermission {
            behavior: PlanModeTransitionBehavior::Allow,
            reason: "EnterPlanMode switches to plan mode without a permission prompt".into(),
            rule_id: "tool.plan.enter".into(),
        });
    }

    let plan_active = context
        .plan_enabled
        .unwrap_or(context.mode == CollaborationMode::Plan);
    if context.tool_name == EXIT_PLAN_MODE_TOOL_NAME && !plan_active {
        return Some(PlanModeTransitionPermission {
            behavior: PlanModeTransitionBehavior::Deny,
            reason: "ExitPlanMode can only be used while plan mode is active".into(),
            rule_id: "mode.plan.exitOnly".into(),
        });
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn enter_plan_mode_always_allowed() {
        let permission = resolve_plan_mode_transition_permission(&PlanModeTransitionContext {
            tool_name: ENTER_PLAN_MODE_TOOL_NAME,
            mode: CollaborationMode::Build,
            plan_enabled: None,
        })
        .unwrap();
        assert_eq!(permission.behavior, PlanModeTransitionBehavior::Allow);
        assert_eq!(permission.rule_id, "tool.plan.enter");
    }

    #[test]
    fn exit_plan_mode_denied_outside_plan() {
        let permission = resolve_plan_mode_transition_permission(&PlanModeTransitionContext {
            tool_name: EXIT_PLAN_MODE_TOOL_NAME,
            mode: CollaborationMode::Yolo,
            plan_enabled: Some(false),
        })
        .unwrap();
        assert_eq!(permission.behavior, PlanModeTransitionBehavior::Deny);
        assert_eq!(permission.rule_id, "mode.plan.exitOnly");

        let allowed = resolve_plan_mode_transition_permission(&PlanModeTransitionContext {
            tool_name: EXIT_PLAN_MODE_TOOL_NAME,
            mode: CollaborationMode::Build,
            plan_enabled: Some(true),
        });
        assert!(allowed.is_none());
    }
}
