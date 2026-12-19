pub mod broker;
pub mod hooks;
pub mod plan_mode_policy;
pub mod preapproved;
pub mod rule_matching;
pub mod rules;
pub mod service;

pub use broker::{
    validate_broker_result, DenyPermissionBroker, ManualPermissionBroker,
    ManualPermissionBrokerOptions, OnPermissionRequest, PermissionBroker,
};
pub use hooks::{
    apply_pre_tool_permission_decision, hook_result_to_broker_result, HookPermissionBehavior,
    HookRunResult, PermissionRequestHookDecision,
};
pub use plan_mode_policy::{
    resolve_plan_mode_transition_permission, PlanModeTransitionBehavior, PlanModeTransitionContext,
    PlanModeTransitionPermission, ENTER_PLAN_MODE_TOOL_NAME, EXIT_PLAN_MODE_TOOL_NAME,
};
pub use preapproved::{
    is_preapproved_workflow_draft_write, is_webfetch_preapproved_url, is_workflow_draft_path,
    WORKFLOW_DRAFTS_DIR,
};
pub use rule_matching::{
    domain_rule_subject, matches_rule_content, webfetch_rule_subjects, wildcard_matches,
    wildcard_to_regex_pattern,
};
pub use rules::{apply_permission_updates, dedupe_permission_rules};
pub use service::{
    PermissionConfig, PermissionService, ToolPermissionRulePolicy, AMEND_WORKFLOW_TOOL_NAME,
    FILL_WORKFLOW_HOLE_TOOL_NAME, WORKFLOW_DRAFT_PREAPPROVED_RULE_ID,
};
