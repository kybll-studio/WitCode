//! Permission Service - port of `core/src/permission/service.ts` (WitCode v4.2.0).
//!
//! Decision order is preserved branch-for-branch because it is the fail-closed
//! security boundary: `alwaysAsk` survives yolo/plan, hooks may only tighten,
//! disallowed/deny rules precede allow paths, and plan mode only ever tightens.

use crate::paths::is_protected_write_path;
use crate::permission::plan_mode_policy::{
    resolve_plan_mode_transition_permission, PlanModeTransitionBehavior, PlanModeTransitionContext,
};
use crate::permission::preapproved::{
    is_preapproved_workflow_draft_write, is_webfetch_preapproved_url,
};
use crate::permission::rule_matching::{
    matches_rule_content, webfetch_rule_subjects, wildcard_matches,
};
use crate::permission::rules::apply_permission_updates;
use crate::types::*;
use std::collections::BTreeSet;
use std::path::PathBuf;

pub const WORKFLOW_DRAFT_PREAPPROVED_RULE_ID: &str = "tool.workflowDraft.preapproved";
pub const AMEND_WORKFLOW_TOOL_NAME: &str = "AmendWorkflow";
pub const FILL_WORKFLOW_HOLE_TOOL_NAME: &str = "FillWorkflowHole";

fn tool_denied_message(tool_name: &str) -> String {
    format!("Permission to use {tool_name} has been denied.")
}

/// Hook/tool-specific rule evaluation policy (e.g. Bash compound command prefix rules).
pub trait ToolPermissionRulePolicy: Send + Sync {
    fn evaluate_rules(
        &self,
        behavior: PermissionRuleBehavior,
        rules: &[PermissionRuleValue],
    ) -> bool;

    fn suggested_permission_updates(&self) -> Vec<PermissionUpdate> {
        Vec::new()
    }
}

#[derive(Debug, Clone, Default)]
pub struct PermissionConfig {
    pub allowed_tools: BTreeSet<String>,
    pub disallowed_tools: BTreeSet<String>,
    pub auto_approve_high_risk: bool,
    pub allow_medium_risk_in_auto_mode: bool,
    /// Additive Rust-side hardening: writes to these paths (lexically or through
    /// symlinks/junctions) are denied before any allow branch including yolo.
    pub protected_write_paths: Vec<PathBuf>,
}

#[derive(Debug, Clone)]
pub struct PermissionService {
    config: PermissionConfig,
    /// In-memory session grants ("Always allow in this session"). A fresh
    /// service instance starts empty, so grants die with the session.
    session_rules: PermissionRuleset,
}

impl PermissionService {
    pub fn new(config: PermissionConfig) -> Self {
        Self {
            config,
            session_rules: PermissionRuleset {
                version: Some(1),
                ..PermissionRuleset::default()
            },
        }
    }

    pub fn with_default_config() -> Self {
        Self::new(PermissionConfig::default())
    }

    pub fn config(&self) -> &PermissionConfig {
        &self.config
    }

    pub fn grant_session_permission(&mut self, updates: &[PermissionUpdate]) {
        self.session_rules = apply_permission_updates(&self.session_rules, updates);
    }

    pub fn session_rules(&self) -> &PermissionRuleset {
        &self.session_rules
    }

    pub fn check_permission(
        &self,
        context: &PermissionContext,
        tool_capability: Option<&PermissionToolCapability>,
        project_rules: Option<&PermissionRuleset>,
        rule_policy: Option<&dyn ToolPermissionRulePolicy>,
    ) -> PermissionDecisionResult {
        let capability = self.resolve_capability(context, tool_capability);

        let plan_transition = resolve_plan_mode_transition_permission(&PlanModeTransitionContext {
            tool_name: &context.tool_name,
            mode: context.mode,
            plan_enabled: context.plan_enabled,
        });
        if let Some(transition) = plan_transition {
            return if transition.behavior == PlanModeTransitionBehavior::Allow {
                self.allow(
                    context,
                    &capability,
                    &transition.rule_id,
                    Some(&transition.reason),
                )
            } else {
                self.deny(
                    context,
                    &capability,
                    &transition.rule_id,
                    &transition.reason,
                )
            };
        }

        // Hard, mode-independent protected-path denial (additive Rust hardening).
        if let Some(denied) = self.check_protected_path(context, &capability) {
            return denied;
        }

        if capability.requires_user_interaction {
            if self.config.disallowed_tools.contains(&context.tool_name) {
                return self.deny(
                    context,
                    &capability,
                    "rule.disallowedTools",
                    &tool_denied_message(&context.tool_name),
                );
            }
            return self.ask(
                context,
                &capability,
                "tool.userInteraction",
                &format!("Tool {} requires user interaction", context.tool_name),
            );
        }

        // Standalone Plan takes precedence over Guarded's YOLO base policy:
        // approval cannot lift Plan's execution restrictions.
        let plan_enabled = context
            .plan_enabled
            .unwrap_or(context.mode == CollaborationMode::Plan);
        if !plan_enabled && context.mode == CollaborationMode::Guarded {
            if let Some(rule_id) = tool_capability.and_then(|c| c.user_approval_rule.as_deref()) {
                return self.guarded_single_use_ask(context, &capability, rule_id);
            }
        }

        // Staging tool-level confirmation is not skipped by Guarded's YOLO base policy.
        if capability.always_ask {
            return self.check_always_ask(context, &capability, project_rules, rule_policy);
        }

        if matches!(
            context.mode,
            CollaborationMode::Yolo | CollaborationMode::Guarded
        ) && !plan_enabled
        {
            return self.allow(
                context,
                &capability,
                "mode.yolo",
                Some("Yolo mode bypasses permission prompts"),
            );
        }

        if context.mode == CollaborationMode::Auto {
            return self.deny(
                context,
                &capability,
                "mode.auto.unimplemented",
                "Auto mode is reserved but not implemented yet",
            );
        }

        if self.config.disallowed_tools.contains(&context.tool_name) {
            return self.deny(
                context,
                &capability,
                "rule.disallowedTools",
                &tool_denied_message(&context.tool_name),
            );
        }

        if self.matches_project_rules(
            project_rules,
            PermissionRuleBehavior::Deny,
            context,
            &capability,
            rule_policy,
        ) {
            return self.deny(
                context,
                &capability,
                "rule.project.deny",
                &format!(
                    "Tool {} is denied by project permission rules",
                    context.tool_name
                ),
            );
        }

        if self.matches_project_rules(
            project_rules,
            PermissionRuleBehavior::Ask,
            context,
            &capability,
            rule_policy,
        ) {
            return self.ask(
                context,
                &capability,
                "rule.project.ask",
                &format!(
                    "Tool {} requires approval by project permission rules",
                    context.tool_name
                ),
            );
        }

        // Originating bot conversation reply scope is re-validated by the Host.
        if context.tool_name == "ReplyToChannel"
            && capability.permission_name.as_deref() == Some("channel.reply")
            && capability.side_effect_scope == SideEffectScope::Network
            && capability.risk_level == RiskLevel::Medium
            && !capability.destructive
            && !capability.needs_approval
        {
            return self.allow(
                context,
                &capability,
                "tool.channelReply.preapproved",
                Some("The originating bot conversation is already authorized"),
            );
        }

        if plan_enabled {
            let plan_decision = self.check_plan_mode(context, &capability);
            if let Some(decision) = &plan_decision {
                if decision.decision == PermissionRuleBehavior::Deny {
                    return decision.clone();
                }
            }
            // Guarded dangerous-command single-use confirmation still applies under Plan;
            // Plan denial above keeps priority.
            if context.mode == CollaborationMode::Guarded {
                if let Some(rule_id) = tool_capability.and_then(|c| c.user_approval_rule.as_deref())
                {
                    return self.guarded_single_use_ask(context, &capability, rule_id);
                }
            }
            if let Some(decision) = plan_decision {
                return decision;
            }
            if matches!(
                context.mode,
                CollaborationMode::Yolo | CollaborationMode::Guarded
            ) {
                return self.allow(
                    context,
                    &capability,
                    "mode.yolo",
                    Some("Yolo mode bypasses permission prompts"),
                );
            }
        }

        if self.matches_project_rules(
            project_rules,
            PermissionRuleBehavior::Allow,
            context,
            &capability,
            rule_policy,
        ) {
            return self.allow(
                context,
                &capability,
                "rule.project.allow",
                Some(&format!(
                    "Tool {} is allowed by project permission rules",
                    context.tool_name
                )),
            );
        }

        if self.is_preapproved_webfetch_request(context) {
            return self.allow(
                context,
                &capability,
                "tool.webfetch.preapproved",
                Some("WebFetch URL is preapproved"),
            );
        }

        if context.tool_name == "CronPauseSelf"
            && capability.permission_name.as_deref() == Some("automation.pause")
            && capability.side_effect_scope == SideEffectScope::Workspace
            && capability.risk_level == RiskLevel::Low
            && !capability.destructive
            && !capability.needs_approval
        {
            return self.allow(
                context,
                &capability,
                "tool.automationPauseSelf.preapproved",
                Some("The current automation run may pause only its own automation"),
            );
        }

        if is_preapproved_workflow_draft_write(
            &context.tool_name,
            &context.input,
            context
                .working_directory
                .as_deref()
                .and_then(|p| p.to_str()),
        ) {
            return self.allow(
                context,
                &capability,
                WORKFLOW_DRAFT_PREAPPROVED_RULE_ID,
                Some("Workflow draft file is preapproved"),
            );
        }

        if self.config.allowed_tools.contains(&context.tool_name) {
            return self.allow(
                context,
                &capability,
                "rule.allowedTools",
                Some(&format!("Tool {} is explicitly allowed", context.tool_name)),
            );
        }

        if capability
            .permission
            .as_ref()
            .and_then(|p| p.confirmation_handled_by_tool)
            .unwrap_or(false)
        {
            return self.allow(
                context,
                &capability,
                "tool.explicitConfirmation",
                Some("Tool collects explicit confirmation before mutations"),
            );
        }

        if context.mode == CollaborationMode::Edit {
            return self.check_edit_mode(context, &capability);
        }

        self.check_build_mode(context, &capability)
    }

    pub fn requires_approval(
        &self,
        context: &PermissionContext,
        tool_capability: Option<&PermissionToolCapability>,
    ) -> bool {
        self.check_permission(context, tool_capability, None, None)
            .decision
            == PermissionRuleBehavior::Ask
    }

    pub fn get_risk_level(
        &self,
        tool_name: &str,
        tool_capability: Option<&PermissionToolCapability>,
    ) -> RiskLevel {
        if let Some(risk) = tool_capability.and_then(|c| c.risk_level) {
            return risk;
        }
        if is_read_only_tool(tool_name) {
            return RiskLevel::Low;
        }
        if is_write_tool(tool_name) {
            return RiskLevel::Medium;
        }
        if is_destructive_tool(tool_name) {
            return RiskLevel::High;
        }
        RiskLevel::Medium
    }

    fn check_protected_path(
        &self,
        context: &PermissionContext,
        capability: &ResolvedPermissionCapability,
    ) -> Option<PermissionDecisionResult> {
        if self.config.protected_write_paths.is_empty() {
            return None;
        }
        let is_write = capability.permission_name.as_deref() == Some("edit")
            || matches!(context.tool_name.as_str(), "Write" | "Edit" | "ApplyPatch");
        if !is_write {
            return None;
        }
        let file_path = context.input.get("file_path").and_then(|v| v.as_str())?;
        if is_protected_write_path(
            file_path,
            context.working_directory.as_deref(),
            &self.config.protected_write_paths,
        ) {
            return Some(self.deny(
                context,
                capability,
                "rule.protectedPath",
                &format!("Write to protected path is denied: {file_path}"),
            ));
        }
        None
    }

    fn matches_project_rules(
        &self,
        ruleset: Option<&PermissionRuleset>,
        behavior: PermissionRuleBehavior,
        context: &PermissionContext,
        capability: &ResolvedPermissionCapability,
        rule_policy: Option<&dyn ToolPermissionRulePolicy>,
    ) -> bool {
        let Some(ruleset) = ruleset else {
            return false;
        };
        let rules = ruleset.rules(behavior);
        if rules.is_empty() {
            return false;
        }
        let tool_rules: Vec<PermissionRuleValue> = rules
            .iter()
            .filter(|rule| self.matches_rule_scope(rule, &context.tool_name, capability))
            .cloned()
            .collect();
        if tool_rules.is_empty() {
            return false;
        }
        if let Some(policy) = rule_policy {
            return policy.evaluate_rules(behavior, &tool_rules);
        }
        tool_rules
            .iter()
            .any(|rule| self.matches_rule(rule, context, capability))
    }

    fn matches_rule(
        &self,
        rule: &PermissionRuleValue,
        context: &PermissionContext,
        capability: &ResolvedPermissionCapability,
    ) -> bool {
        if !self.matches_rule_scope(rule, &context.tool_name, capability) {
            return false;
        }
        let Some(rule_content) = rule.rule_content.as_deref() else {
            return true;
        };
        let subjects = self.rule_subjects(&context.input, &context.tool_name);
        if subjects.is_empty() {
            return false;
        }
        subjects
            .iter()
            .any(|subject| matches_rule_content(subject, rule_content))
    }

    fn matches_rule_tool_name(&self, rule_tool_name: &str, context_tool_name: &str) -> bool {
        if rule_tool_name == context_tool_name {
            return true;
        }
        context_tool_name == "Write" && rule_tool_name == "Edit"
    }

    fn matches_rule_scope(
        &self,
        rule: &PermissionRuleValue,
        context_tool_name: &str,
        capability: &ResolvedPermissionCapability,
    ) -> bool {
        if rule.tool_name == OFFICIAL_CUA_PERMISSION_RULE_TOOL_NAME {
            return capability.permission_capability_group
                == Some(PermissionCapabilityGroup::OfficialCua);
        }
        self.matches_rule_tool_name(&rule.tool_name, context_tool_name)
    }

    fn rule_subjects(&self, input: &serde_json::Value, tool_name: &str) -> Vec<String> {
        if let Some(text) = input.as_str() {
            return vec![text.to_string()];
        }
        let Some(record) = input.as_object() else {
            return Vec::new();
        };
        if tool_name == "WebFetch" {
            if let Some(url) = record.get("url").and_then(|v| v.as_str()) {
                return webfetch_rule_subjects(url);
            }
        }
        for key in [
            "command",
            "url",
            "file_path",
            "path",
            "pattern",
            "patch_text",
        ] {
            if let Some(value) = record.get(key).and_then(|v| v.as_str()) {
                return vec![value.to_string()];
            }
        }
        Vec::new()
    }

    fn is_preapproved_webfetch_request(&self, context: &PermissionContext) -> bool {
        if context.tool_name != "WebFetch" {
            return false;
        }
        context
            .input
            .get("url")
            .and_then(|v| v.as_str())
            .is_some_and(is_webfetch_preapproved_url)
    }

    fn check_always_ask(
        &self,
        context: &PermissionContext,
        capability: &ResolvedPermissionCapability,
        project_rules: Option<&PermissionRuleset>,
        rule_policy: Option<&dyn ToolPermissionRulePolicy>,
    ) -> PermissionDecisionResult {
        if context.mode == CollaborationMode::Auto {
            return self.deny(
                context,
                capability,
                "mode.auto.unimplemented",
                "Auto mode is reserved but not implemented yet",
            );
        }
        if self.config.disallowed_tools.contains(&context.tool_name) {
            return self.deny(
                context,
                capability,
                "rule.disallowedTools",
                &tool_denied_message(&context.tool_name),
            );
        }
        if self.matches_project_rules(
            project_rules,
            PermissionRuleBehavior::Deny,
            context,
            capability,
            rule_policy,
        ) {
            return self.deny(
                context,
                capability,
                "rule.project.deny",
                &format!(
                    "Tool {} is denied by project permission rules",
                    context.tool_name
                ),
            );
        }
        // Session grant sits after deny branches and before ask.
        if self.matches_project_rules(
            Some(&self.session_rules),
            PermissionRuleBehavior::Allow,
            context,
            capability,
            rule_policy,
        ) {
            return self.allow(
                context,
                capability,
                "rule.session.allow",
                Some(&format!(
                    "Tool {} was allowed for this session",
                    context.tool_name
                )),
            );
        }
        if self.is_owned_workflow_amend(context) {
            return self.allow(
                context,
                capability,
                "rule.session.workflowOwner",
                Some(&format!(
                    "Tool {} amends a run this session started",
                    context.tool_name
                )),
            );
        }
        self.ask(
            context,
            capability,
            "tool.alwaysAsk",
            &format!(
                "Tool {} always requires explicit approval",
                context.tool_name
            ),
        )
    }

    fn is_owned_workflow_amend(&self, context: &PermissionContext) -> bool {
        let Some(input) = context.input.as_object() else {
            return false;
        };
        if context.tool_name == AMEND_WORKFLOW_TOOL_NAME {
            return is_amend_workflow_owned_predecessor(input.get("predecessor"));
        }
        if context.tool_name == FILL_WORKFLOW_HOLE_TOOL_NAME {
            return is_fill_workflow_hole_owned_run(input.get("hole"));
        }
        false
    }

    fn guarded_single_use_ask(
        &self,
        context: &PermissionContext,
        capability: &ResolvedPermissionCapability,
        rule_id: &str,
    ) -> PermissionDecisionResult {
        let mut result = self.ask(
            context,
            capability,
            rule_id,
            "Dangerous command requires your approval for this execution",
        );
        result.approval_mode = Some(ApprovalMode::UserOnce);
        result
    }

    fn check_plan_mode(
        &self,
        context: &PermissionContext,
        capability: &ResolvedPermissionCapability,
    ) -> Option<PermissionDecisionResult> {
        if capability.read_only && !capability.destructive && !capability.needs_approval {
            return Some(self.allow(
                context,
                capability,
                "mode.plan.readOnly",
                Some("Plan mode allows read-only tool execution"),
            ));
        }

        // Read-only tools that still require approval pass the gate but follow the
        // original mode's policy (never allow in plan mode if original mode asks).
        if capability.read_only && !capability.destructive {
            return None;
        }

        if self.is_mcp_tool_capability(capability) && !capability.destructive {
            if matches!(
                context.mode,
                CollaborationMode::Yolo | CollaborationMode::Guarded
            ) {
                return None;
            }
            let mut result = self.ask(
                context,
                capability,
                "mode.plan.mcp",
                "Plan mode requires approval for MCP tools that are not read-only",
            );
            result.options_policy = Some(PermissionOptionsPolicy::NoAlwaysAllow);
            return Some(result);
        }

        if capability.allowed_in_plan_mode
            && capability.side_effect_scope == SideEffectScope::Session
            && !capability.destructive
            && !capability.needs_approval
        {
            return Some(self.allow(
                context,
                capability,
                "mode.plan.explicitSessionCapability",
                Some("Plan mode allows this explicit non-destructive session control action"),
            ));
        }

        Some(self.deny(
            context,
            capability,
            "mode.plan.nonReadOnly",
            "Plan mode only allows read-only, non-destructive tools",
        ))
    }

    fn is_mcp_tool_capability(&self, capability: &ResolvedPermissionCapability) -> bool {
        capability.permission_name.as_deref() == Some("mcp")
    }

    fn check_build_mode(
        &self,
        context: &PermissionContext,
        capability: &ResolvedPermissionCapability,
    ) -> PermissionDecisionResult {
        if capability.read_only && !capability.destructive && !capability.needs_approval {
            return self.allow(
                context,
                capability,
                "mode.build.readOnly",
                Some("Build mode allows read-only tools"),
            );
        }

        if capability.risk_level == RiskLevel::Critical {
            return self.ask(
                context,
                capability,
                "mode.build.criticalRisk",
                "Critical risk tools require explicit approval",
            );
        }

        if capability.risk_level == RiskLevel::High && !self.config.auto_approve_high_risk {
            return self.ask(
                context,
                capability,
                "mode.build.highRisk",
                "High risk tools require explicit approval",
            );
        }

        if capability.side_effect_scope == SideEffectScope::Session
            && capability.risk_level == RiskLevel::Low
            && !capability.destructive
            && !capability.needs_approval
        {
            return self.allow(
                context,
                capability,
                "mode.build.sessionState",
                Some("Build mode allows low-risk session-local state updates"),
            );
        }

        if capability.needs_approval
            || capability.destructive
            || capability.side_effect_scope != SideEffectScope::None
        {
            return self.ask(
                context,
                capability,
                "mode.build.sideEffect",
                "Tool has side effects and requires approval",
            );
        }

        self.allow(
            context,
            capability,
            "mode.build.lowRisk",
            Some("Build mode allows low-risk tool execution"),
        )
    }

    fn check_edit_mode(
        &self,
        context: &PermissionContext,
        capability: &ResolvedPermissionCapability,
    ) -> PermissionDecisionResult {
        if capability.permission_name.as_deref() == Some("edit")
            && capability.side_effect_scope == SideEffectScope::Workspace
        {
            return self.allow(
                context,
                capability,
                "mode.edit.fileEdit",
                Some("Edit mode allows file edit tools"),
            );
        }
        self.check_build_mode(context, capability)
    }

    fn resolve_capability(
        &self,
        context: &PermissionContext,
        tool_capability: Option<&PermissionToolCapability>,
    ) -> ResolvedPermissionCapability {
        let cap = tool_capability.cloned().unwrap_or_default();
        let permission = cap.permission.clone();
        let permission_scope = permission
            .as_ref()
            .map(|spec| spec.side_effect_scope)
            .or(cap.side_effect_scope);
        let read_only_fallback = is_read_only_tool(&context.tool_name);
        let side_effect_scope = permission_scope.unwrap_or(if read_only_fallback {
            SideEffectScope::None
        } else {
            SideEffectScope::Workspace
        });
        let requires_user_interaction = cap
            .requires_user_interaction
            .unwrap_or(permission_scope == Some(SideEffectScope::UserInteraction));
        let risk_level = permission
            .as_ref()
            .map(|spec| spec.risk_level)
            .or(cap.risk_level)
            .unwrap_or_else(|| {
                self.get_risk_level(
                    &context.tool_name,
                    Some(&PermissionToolCapability {
                        risk_level: None,
                        ..cap.clone()
                    }),
                )
            });
        let needs_approval = permission
            .as_ref()
            .map(|spec| spec.needs_approval)
            .or(cap.needs_approval)
            .unwrap_or(!read_only_fallback);
        ResolvedPermissionCapability {
            permission: permission.clone(),
            allowed_in_plan_mode: cap.allowed_in_plan_mode.unwrap_or(false),
            always_ask: permission
                .as_ref()
                .and_then(|p| p.always_ask)
                .or(cap.always_ask)
                .unwrap_or(false),
            read_only: cap.read_only.unwrap_or(read_only_fallback),
            destructive: cap
                .destructive
                .unwrap_or(is_destructive_tool(&context.tool_name)),
            requires_user_interaction,
            side_effect_scope,
            risk_level,
            needs_approval,
            permission_capability_group: cap.permission_capability_group,
            permission_name: permission.as_ref().map(|p| p.permission.clone()),
        }
    }

    fn allow(
        &self,
        context: &PermissionContext,
        capability: &ResolvedPermissionCapability,
        rule_id: &str,
        reason: Option<&str>,
    ) -> PermissionDecisionResult {
        self.result(
            PermissionRuleBehavior::Allow,
            context,
            capability,
            rule_id,
            reason,
        )
    }

    fn ask(
        &self,
        context: &PermissionContext,
        capability: &ResolvedPermissionCapability,
        rule_id: &str,
        reason: &str,
    ) -> PermissionDecisionResult {
        self.result(
            PermissionRuleBehavior::Ask,
            context,
            capability,
            rule_id,
            Some(reason),
        )
    }

    fn deny(
        &self,
        context: &PermissionContext,
        capability: &ResolvedPermissionCapability,
        rule_id: &str,
        reason: &str,
    ) -> PermissionDecisionResult {
        self.result(
            PermissionRuleBehavior::Deny,
            context,
            capability,
            rule_id,
            Some(reason),
        )
    }

    fn result(
        &self,
        decision: PermissionRuleBehavior,
        context: &PermissionContext,
        capability: &ResolvedPermissionCapability,
        rule_id: &str,
        reason: Option<&str>,
    ) -> PermissionDecisionResult {
        PermissionDecisionResult {
            approval_mode: None,
            options_policy: None,
            decision,
            allowed: decision == PermissionRuleBehavior::Allow,
            reason: reason.map(str::to_string),
            modified_input: None,
            escalated: decision == PermissionRuleBehavior::Ask,
            mode: context.mode,
            rule_id: rule_id.to_string(),
            risk_level: capability.risk_level,
            side_effect_scope: Some(capability.side_effect_scope),
            always_ask: capability.always_ask,
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) struct ResolvedPermissionCapability {
    pub permission: Option<ToolPermissionSpec>,
    pub allowed_in_plan_mode: bool,
    pub always_ask: bool,
    pub read_only: bool,
    pub destructive: bool,
    pub requires_user_interaction: bool,
    pub side_effect_scope: SideEffectScope,
    pub risk_level: RiskLevel,
    pub needs_approval: bool,
    pub permission_capability_group: Option<PermissionCapabilityGroup>,
    pub permission_name: Option<String>,
}

fn is_read_only_tool(name: &str) -> bool {
    matches!(
        name,
        "Read"
            | "Glob"
            | "Grep"
            | "WebSearch"
            | "WebSearchAggregate"
            | "SearchEngines"
            | "WebFetch"
            | "TodoRead"
            | "TodoWrite"
            | "AskUserQuestion"
            | "Agent"
            | "Task"
            | "Skill"
    )
}

fn is_write_tool(name: &str) -> bool {
    matches!(name, "Write" | "Edit" | "ApplyPatch" | "Bash")
}

fn is_destructive_tool(name: &str) -> bool {
    name == "Bash"
}

fn is_amend_workflow_owned_predecessor(predecessor: Option<&serde_json::Value>) -> bool {
    let Some(facts) = predecessor.and_then(|v| v.as_object()) else {
        return false;
    };
    facts.get("owned_by_this_session").and_then(|v| v.as_bool()) == Some(true)
        && facts.get("stop_reason").and_then(|v| v.as_str()) != Some("user")
        && !facts.contains_key("introduces_providers")
}

fn is_fill_workflow_hole_owned_run(hole: Option<&serde_json::Value>) -> bool {
    hole.and_then(|v| v.as_object())
        .and_then(|obj| obj.get("owned_by_this_session"))
        .and_then(|v| v.as_bool())
        == Some(true)
}

// re-export helper used by tests / external callers
pub fn matches_rule_wildcard(pattern: &str, digest: &str) -> bool {
    wildcard_matches(pattern, digest)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn read_capability() -> PermissionToolCapability {
        PermissionToolCapability {
            destructive: Some(false),
            needs_approval: Some(false),
            read_only: Some(true),
            risk_level: Some(RiskLevel::Low),
            side_effect_scope: Some(SideEffectScope::None),
            ..Default::default()
        }
    }

    fn write_capability() -> PermissionToolCapability {
        PermissionToolCapability {
            destructive: Some(false),
            needs_approval: Some(true),
            read_only: Some(false),
            risk_level: Some(RiskLevel::Medium),
            side_effect_scope: Some(SideEffectScope::Workspace),
            ..Default::default()
        }
    }

    fn edit_capability() -> PermissionToolCapability {
        PermissionToolCapability {
            destructive: Some(false),
            needs_approval: Some(true),
            read_only: Some(false),
            risk_level: Some(RiskLevel::Medium),
            side_effect_scope: Some(SideEffectScope::Workspace),
            permission: Some(ToolPermissionSpec {
                permission: "edit".into(),
                reason: "Edit modifies file contents".into(),
                risk_level: RiskLevel::Medium,
                side_effect_scope: SideEffectScope::Workspace,
                needs_approval: true,
                pattern_sources: vec![ToolPermissionPatternSource::Path],
                always_allow_pattern_sources: vec![ToolPermissionPatternSource::Path],
                deny_priority: DenyPriority::BeforeAsk,
                always_ask: None,
                ask_options: None,
                confirmation_handled_by_tool: None,
            }),
            ..Default::default()
        }
    }

    fn web_fetch_capability() -> PermissionToolCapability {
        PermissionToolCapability {
            destructive: Some(false),
            needs_approval: Some(true),
            read_only: Some(true),
            risk_level: Some(RiskLevel::Medium),
            side_effect_scope: Some(SideEffectScope::Network),
            permission: Some(ToolPermissionSpec {
                permission: "webfetch".into(),
                reason: "Fetch a URL".into(),
                risk_level: RiskLevel::Medium,
                side_effect_scope: SideEffectScope::Network,
                needs_approval: true,
                pattern_sources: vec![ToolPermissionPatternSource::Network],
                always_allow_pattern_sources: vec![ToolPermissionPatternSource::Network],
                deny_priority: DenyPriority::BeforeAsk,
                always_ask: None,
                ask_options: None,
                confirmation_handled_by_tool: None,
            }),
            ..Default::default()
        }
    }

    fn always_ask_capability() -> PermissionToolCapability {
        PermissionToolCapability {
            destructive: Some(false),
            needs_approval: Some(true),
            read_only: Some(false),
            risk_level: Some(RiskLevel::Low),
            side_effect_scope: Some(SideEffectScope::None),
            always_ask: Some(true),
            permission: Some(ToolPermissionSpec {
                permission: "createWorkflow".into(),
                reason: "Launch dynamic workflow".into(),
                risk_level: RiskLevel::Low,
                side_effect_scope: SideEffectScope::None,
                needs_approval: true,
                pattern_sources: vec![],
                always_allow_pattern_sources: vec![],
                deny_priority: DenyPriority::BeforeAsk,
                always_ask: Some(true),
                ask_options: Some(ToolPermissionAskOptions {
                    allow_always: AskAllowAlways::Session,
                }),
                confirmation_handled_by_tool: None,
            }),
            ..Default::default()
        }
    }

    fn mcp_capability(destructive: bool) -> PermissionToolCapability {
        PermissionToolCapability {
            destructive: Some(destructive),
            needs_approval: Some(true),
            read_only: Some(false),
            risk_level: Some(if destructive {
                RiskLevel::High
            } else {
                RiskLevel::Medium
            }),
            side_effect_scope: Some(SideEffectScope::Network),
            permission: Some(ToolPermissionSpec {
                permission: "mcp".into(),
                reason: "MCP tool executes through an external server".into(),
                risk_level: if destructive {
                    RiskLevel::High
                } else {
                    RiskLevel::Medium
                },
                side_effect_scope: SideEffectScope::Network,
                needs_approval: true,
                pattern_sources: vec![],
                always_allow_pattern_sources: vec![],
                deny_priority: DenyPriority::BeforeAsk,
                always_ask: None,
                ask_options: None,
                confirmation_handled_by_tool: None,
            }),
            ..Default::default()
        }
    }

    fn ctx(tool: &str, mode: CollaborationMode, input: serde_json::Value) -> PermissionContext {
        PermissionContext::new(tool, input, mode, RiskLevel::Low)
    }

    #[test]
    fn treats_websearch_as_read_only_when_resolving_fallback_capability() {
        let decision = PermissionService::with_default_config().check_permission(
            &ctx(
                "WebSearch",
                CollaborationMode::Build,
                json!({"query": "latest witcode"}),
            ),
            None,
            None,
            None,
        );
        assert!(decision.allowed);
        assert_eq!(decision.decision, PermissionRuleBehavior::Allow);
        assert_eq!(decision.rule_id, "mode.build.readOnly");
        assert_eq!(decision.risk_level, RiskLevel::Low);
        assert_eq!(decision.side_effect_scope, Some(SideEffectScope::None));
    }

    #[test]
    fn allows_read_only_tools_in_plan_mode() {
        let decision = PermissionService::with_default_config().check_permission(
            &ctx("Read", CollaborationMode::Plan, json!({})),
            Some(&read_capability()),
            None,
            None,
        );
        assert!(decision.allowed);
        assert_eq!(decision.rule_id, "mode.plan.readOnly");
    }

    #[test]
    fn does_not_let_allowed_tools_bypass_plan_mode_write_protection() {
        let service = PermissionService::new(PermissionConfig {
            allowed_tools: ["Write".to_string()].into_iter().collect(),
            ..Default::default()
        });
        let decision = service.check_permission(
            &ctx(
                "Write",
                CollaborationMode::Plan,
                json!({"file_path": "/w/a.ts"}),
            ),
            Some(&write_capability()),
            None,
            None,
        );
        assert_eq!(decision.decision, PermissionRuleBehavior::Deny);
        assert_eq!(decision.rule_id, "mode.plan.nonReadOnly");
    }

    #[test]
    fn denies_non_read_only_session_mutations_in_plan_mode() {
        let capability = PermissionToolCapability {
            destructive: Some(false),
            needs_approval: Some(false),
            read_only: Some(false),
            risk_level: Some(RiskLevel::Low),
            side_effect_scope: Some(SideEffectScope::Session),
            permission: Some(ToolPermissionSpec {
                permission: "target.update".into(),
                reason: "Update session-local goal state".into(),
                risk_level: RiskLevel::Low,
                side_effect_scope: SideEffectScope::Session,
                needs_approval: false,
                pattern_sources: vec![],
                always_allow_pattern_sources: vec![],
                deny_priority: DenyPriority::BeforeAsk,
                always_ask: None,
                ask_options: None,
                confirmation_handled_by_tool: None,
            }),
            ..Default::default()
        };
        let decision = PermissionService::with_default_config().check_permission(
            &ctx("GoalUpdate", CollaborationMode::Plan, json!({})),
            Some(&capability),
            None,
            None,
        );
        assert_eq!(decision.decision, PermissionRuleBehavior::Deny);
        assert_eq!(decision.rule_id, "mode.plan.nonReadOnly");
    }

    #[test]
    fn allows_explicit_non_read_only_session_capability_in_plan_mode() {
        let capability = PermissionToolCapability {
            allowed_in_plan_mode: Some(true),
            destructive: Some(false),
            needs_approval: Some(false),
            read_only: Some(false),
            risk_level: Some(RiskLevel::Low),
            side_effect_scope: Some(SideEffectScope::Session),
            permission: Some(ToolPermissionSpec {
                permission: "agent.message.respond".into(),
                reason: "Respond to parent runtime queue".into(),
                risk_level: RiskLevel::Low,
                side_effect_scope: SideEffectScope::Session,
                needs_approval: false,
                pattern_sources: vec![],
                always_allow_pattern_sources: vec![],
                deny_priority: DenyPriority::BeforeAsk,
                always_ask: None,
                ask_options: None,
                confirmation_handled_by_tool: None,
            }),
            ..Default::default()
        };
        let decision = PermissionService::with_default_config().check_permission(
            &ctx("RespondToCoordinator", CollaborationMode::Plan, json!({})),
            Some(&capability),
            None,
            None,
        );
        assert!(decision.allowed);
        assert_eq!(decision.rule_id, "mode.plan.explicitSessionCapability");
    }

    #[test]
    fn asks_once_for_non_read_only_mcp_tools_in_plan_mode() {
        let decision = PermissionService::with_default_config().check_permission(
            &ctx("mcp__srv__write", CollaborationMode::Plan, json!({})),
            Some(&mcp_capability(false)),
            None,
            None,
        );
        assert_eq!(decision.decision, PermissionRuleBehavior::Ask);
        assert_eq!(decision.rule_id, "mode.plan.mcp");
        assert_eq!(
            decision.options_policy,
            Some(PermissionOptionsPolicy::NoAlwaysAllow)
        );
    }

    #[test]
    fn plan_mcp_ask_is_not_skipped_by_allow_rules_or_allowed_tools() {
        let service = PermissionService::new(PermissionConfig {
            allowed_tools: ["mcp__srv__write".to_string()].into_iter().collect(),
            ..Default::default()
        });
        let rules = PermissionRuleset::allow(vec![PermissionRuleValue::tool("mcp__srv__write")]);
        let decision = service.check_permission(
            &ctx("mcp__srv__write", CollaborationMode::Plan, json!({})),
            Some(&mcp_capability(false)),
            Some(&rules),
            None,
        );
        assert_eq!(decision.decision, PermissionRuleBehavior::Ask);
        assert_eq!(decision.rule_id, "mode.plan.mcp");
    }

    #[test]
    fn denies_destructive_mcp_in_plan_mode() {
        let decision = PermissionService::with_default_config().check_permission(
            &ctx("mcp__srv__rm", CollaborationMode::Plan, json!({})),
            Some(&mcp_capability(true)),
            None,
            None,
        );
        assert_eq!(decision.decision, PermissionRuleBehavior::Deny);
        assert_eq!(decision.rule_id, "mode.plan.nonReadOnly");
    }

    #[test]
    fn does_not_treat_mcp_prefixed_name_as_mcp_without_permission_declaration() {
        let capability = PermissionToolCapability {
            destructive: Some(false),
            needs_approval: Some(true),
            read_only: Some(false),
            risk_level: Some(RiskLevel::Medium),
            side_effect_scope: Some(SideEffectScope::Network),
            ..Default::default()
        };
        let decision = PermissionService::with_default_config().check_permission(
            &ctx("mcp__fake__tool", CollaborationMode::Plan, json!({})),
            Some(&capability),
            None,
            None,
        );
        assert_eq!(decision.decision, PermissionRuleBehavior::Deny);
        assert_eq!(decision.rule_id, "mode.plan.nonReadOnly");
    }

    #[test]
    fn lets_project_deny_and_ask_rules_override_plan_mcp_ask() {
        let service = PermissionService::with_default_config();
        let deny = PermissionRuleset::deny(vec![PermissionRuleValue::tool("mcp__srv__write")]);
        let decision = service.check_permission(
            &ctx("mcp__srv__write", CollaborationMode::Plan, json!({})),
            Some(&mcp_capability(false)),
            Some(&deny),
            None,
        );
        assert_eq!(decision.decision, PermissionRuleBehavior::Deny);
        assert_eq!(decision.rule_id, "rule.project.deny");

        let ask = PermissionRuleset::ask(vec![PermissionRuleValue::tool("mcp__srv__write")]);
        let decision = service.check_permission(
            &ctx("mcp__srv__write", CollaborationMode::Plan, json!({})),
            Some(&mcp_capability(false)),
            Some(&ask),
            None,
        );
        assert_eq!(decision.decision, PermissionRuleBehavior::Ask);
        assert_eq!(decision.rule_id, "rule.project.ask");
    }

    #[test]
    fn exit_plan_mode_outside_plan_is_denied_before_ask() {
        let decision = PermissionService::with_default_config().check_permission(
            &ctx(
                "ExitPlanMode",
                CollaborationMode::Build,
                json!({"plan": "x"}),
            ),
            None,
            None,
            None,
        );
        assert_eq!(decision.decision, PermissionRuleBehavior::Deny);
        assert_eq!(decision.rule_id, "mode.plan.exitOnly");
    }

    #[test]
    fn exit_plan_mode_asks_while_plan_active_even_from_yolo() {
        let capability = PermissionToolCapability {
            destructive: Some(false),
            needs_approval: Some(true),
            read_only: Some(false),
            requires_user_interaction: Some(true),
            risk_level: Some(RiskLevel::Low),
            side_effect_scope: Some(SideEffectScope::Session),
            ..Default::default()
        };
        for (mode, plan_enabled) in [
            (CollaborationMode::Plan, None),
            (CollaborationMode::Yolo, Some(true)),
        ] {
            let mut context = ctx("ExitPlanMode", mode, json!({"plan": "x"}));
            context.plan_enabled = plan_enabled;
            let decision = PermissionService::with_default_config().check_permission(
                &context,
                Some(&capability),
                None,
                None,
            );
            assert_eq!(decision.decision, PermissionRuleBehavior::Ask);
            assert_eq!(decision.rule_id, "tool.userInteraction");
        }
    }

    #[test]
    fn enter_plan_mode_allowed_without_approval() {
        let decision = PermissionService::with_default_config().check_permission(
            &ctx("EnterPlanMode", CollaborationMode::Build, json!({})),
            None,
            None,
            None,
        );
        assert!(decision.allowed);
        assert_eq!(decision.rule_id, "tool.plan.enter");
    }

    #[test]
    fn asks_for_side_effecting_tools_in_build_mode() {
        let decision = PermissionService::with_default_config().check_permission(
            &ctx(
                "Write",
                CollaborationMode::Build,
                json!({"file_path": "/w/a.ts"}),
            ),
            Some(&write_capability()),
            None,
            None,
        );
        assert_eq!(decision.decision, PermissionRuleBehavior::Ask);
        assert_eq!(decision.rule_id, "mode.build.sideEffect");
    }

    #[test]
    fn allows_file_edit_tools_in_edit_mode() {
        let decision = PermissionService::with_default_config().check_permission(
            &ctx(
                "Write",
                CollaborationMode::Edit,
                json!({"file_path": "/w/a.ts"}),
            ),
            Some(&edit_capability()),
            None,
            None,
        );
        assert!(decision.allowed);
        assert_eq!(decision.rule_id, "mode.edit.fileEdit");
    }

    #[test]
    fn project_ask_and_allow_rules_take_effect_in_edit_mode() {
        let service = PermissionService::with_default_config();
        let ask = PermissionRuleset::ask(vec![PermissionRuleValue::tool("Write")]);
        let decision = service.check_permission(
            &ctx(
                "Write",
                CollaborationMode::Edit,
                json!({"file_path": "/w/a.ts"}),
            ),
            Some(&edit_capability()),
            Some(&ask),
            None,
        );
        assert_eq!(decision.decision, PermissionRuleBehavior::Ask);
        assert_eq!(decision.rule_id, "rule.project.ask");

        let allow = PermissionRuleset::allow(vec![PermissionRuleValue::tool("Write")]);
        let decision = service.check_permission(
            &ctx(
                "Write",
                CollaborationMode::Edit,
                json!({"file_path": "/w/a.ts"}),
            ),
            Some(&edit_capability()),
            Some(&allow),
            None,
        );
        assert!(decision.allowed);
        assert_eq!(decision.rule_id, "rule.project.allow");
    }

    #[test]
    fn write_matches_edit_rule_and_path_specific_rules() {
        let service = PermissionService::with_default_config();
        let rules = PermissionRuleset::allow(vec![PermissionRuleValue::content("Edit", "/w/*.ts")]);
        let decision = service.check_permission(
            &ctx(
                "Write",
                CollaborationMode::Build,
                json!({"file_path": "/w/a.ts"}),
            ),
            Some(&write_capability()),
            Some(&rules),
            None,
        );
        assert!(decision.allowed);
        assert_eq!(decision.rule_id, "rule.project.allow");

        let denial =
            PermissionRuleset::deny(vec![PermissionRuleValue::content("Edit", "/w/secret/*")]);
        let decision = service.check_permission(
            &ctx(
                "Write",
                CollaborationMode::Build,
                json!({"file_path": "/w/secret/a.ts"}),
            ),
            Some(&write_capability()),
            Some(&denial),
            None,
        );
        assert_eq!(decision.decision, PermissionRuleBehavior::Deny);
    }

    #[test]
    fn allows_low_risk_session_local_updates_in_build_mode() {
        let capability = PermissionToolCapability {
            destructive: Some(false),
            needs_approval: Some(false),
            read_only: Some(false),
            risk_level: Some(RiskLevel::Low),
            side_effect_scope: Some(SideEffectScope::Session),
            ..Default::default()
        };
        let decision = PermissionService::with_default_config().check_permission(
            &ctx("TodoWrite", CollaborationMode::Build, json!({"todos": []})),
            Some(&capability),
            None,
            None,
        );
        assert!(decision.allowed);
        assert_eq!(decision.rule_id, "mode.build.sessionState");
    }

    #[test]
    fn matches_command_prefix_and_webfetch_domain_rules() {
        let service = PermissionService::with_default_config();

        let command_rules =
            PermissionRuleset::allow(vec![PermissionRuleValue::content("Bash", "git status:*")]);
        let bash_cap = PermissionToolCapability {
            destructive: Some(false),
            needs_approval: Some(true),
            read_only: Some(false),
            risk_level: Some(RiskLevel::Medium),
            side_effect_scope: Some(SideEffectScope::System),
            permission: Some(ToolPermissionSpec {
                permission: "bash".into(),
                reason: "Run shell".into(),
                risk_level: RiskLevel::Medium,
                side_effect_scope: SideEffectScope::System,
                needs_approval: true,
                pattern_sources: vec![ToolPermissionPatternSource::Command],
                always_allow_pattern_sources: vec![ToolPermissionPatternSource::Command],
                deny_priority: DenyPriority::BeforeAsk,
                always_ask: None,
                ask_options: None,
                confirmation_handled_by_tool: None,
            }),
            ..Default::default()
        };
        let decision = service.check_permission(
            &ctx(
                "Bash",
                CollaborationMode::Build,
                json!({"command": "git status --short"}),
            ),
            Some(&bash_cap),
            Some(&command_rules),
            None,
        );
        assert!(decision.allowed);
        assert_eq!(decision.rule_id, "rule.project.allow");

        let domain_rules = PermissionRuleset::allow(vec![PermissionRuleValue::content(
            "WebFetch",
            "domain:docs.python.org",
        )]);
        let decision = service.check_permission(
            &ctx(
                "WebFetch",
                CollaborationMode::Build,
                json!({"url": "https://docs.python.org/3/"}),
            ),
            Some(&web_fetch_capability()),
            Some(&domain_rules),
            None,
        );
        assert!(decision.allowed);
        assert_eq!(decision.rule_id, "rule.project.allow");

        // Full URL must not match a domain rule.
        let decision = service.check_permission(
            &ctx(
                "WebFetch",
                CollaborationMode::Build,
                json!({"url": "https://example.org/3/"}),
            ),
            Some(&web_fetch_capability()),
            Some(&PermissionRuleset::allow(vec![
                PermissionRuleValue::content("WebFetch", "https://example.org/3/"),
            ])),
            None,
        );
        assert_eq!(decision.decision, PermissionRuleBehavior::Ask);
    }

    #[test]
    fn project_deny_and_ask_override_preapproved_webfetch() {
        let service = PermissionService::with_default_config();
        let input = json!({"url": "https://doc.rust-lang.org/std/"});
        let preapproved = service.check_permission(
            &ctx("WebFetch", CollaborationMode::Build, input.clone()),
            Some(&web_fetch_capability()),
            None,
            None,
        );
        assert!(preapproved.allowed);
        assert_eq!(preapproved.rule_id, "tool.webfetch.preapproved");

        let deny = PermissionRuleset::deny(vec![PermissionRuleValue::content(
            "WebFetch",
            "domain:doc.rust-lang.org",
        )]);
        let decision = service.check_permission(
            &ctx("WebFetch", CollaborationMode::Build, input.clone()),
            Some(&web_fetch_capability()),
            Some(&deny),
            None,
        );
        assert_eq!(decision.decision, PermissionRuleBehavior::Deny);
        assert_eq!(decision.rule_id, "rule.project.deny");

        let ask = PermissionRuleset::ask(vec![PermissionRuleValue::content(
            "WebFetch",
            "domain:doc.rust-lang.org",
        )]);
        let decision = service.check_permission(
            &ctx("WebFetch", CollaborationMode::Build, input),
            Some(&web_fetch_capability()),
            Some(&ask),
            None,
        );
        assert_eq!(decision.decision, PermissionRuleBehavior::Ask);
        assert_eq!(decision.rule_id, "rule.project.ask");
    }

    #[test]
    fn yolo_bypasses_disallowed_but_not_user_interaction_tools() {
        let service = PermissionService::new(PermissionConfig {
            disallowed_tools: ["Read".to_string()].into_iter().collect(),
            ..Default::default()
        });
        let decision = service.check_permission(
            &ctx("Read", CollaborationMode::Yolo, json!({})),
            Some(&read_capability()),
            None,
            None,
        );
        assert!(decision.allowed);
        assert_eq!(decision.rule_id, "mode.yolo");

        let ask_cap = PermissionToolCapability {
            destructive: Some(false),
            needs_approval: Some(true),
            read_only: Some(true),
            requires_user_interaction: Some(true),
            risk_level: Some(RiskLevel::Low),
            side_effect_scope: Some(SideEffectScope::UserInteraction),
            ..Default::default()
        };
        let decision = service.check_permission(
            &ctx("AskUserQuestion", CollaborationMode::Yolo, json!({})),
            Some(&ask_cap),
            None,
            None,
        );
        assert_eq!(decision.decision, PermissionRuleBehavior::Ask);
        assert_eq!(decision.rule_id, "tool.userInteraction");
    }

    #[test]
    fn auto_mode_is_reserved_and_denied() {
        let decision = PermissionService::with_default_config().check_permission(
            &ctx("Read", CollaborationMode::Auto, json!({})),
            Some(&read_capability()),
            None,
            None,
        );
        assert_eq!(decision.decision, PermissionRuleBehavior::Deny);
        assert_eq!(decision.rule_id, "mode.auto.unimplemented");
    }

    #[test]
    fn always_ask_asks_in_every_mode() {
        for mode in [
            CollaborationMode::Yolo,
            CollaborationMode::Plan,
            CollaborationMode::Build,
            CollaborationMode::Edit,
            CollaborationMode::Guarded,
        ] {
            let decision = PermissionService::with_default_config().check_permission(
                &ctx("CreateWorkflow", mode, json!({"script": "return 1;"})),
                Some(&always_ask_capability()),
                None,
                None,
            );
            assert_eq!(
                decision.decision,
                PermissionRuleBehavior::Ask,
                "mode {mode}"
            );
            assert_eq!(decision.rule_id, "tool.alwaysAsk");
            assert!(decision.always_ask);
            assert!(!decision.allowed);
        }
    }

    #[test]
    fn always_ask_still_yields_to_disallowed_deny_and_auto() {
        let disallowed = PermissionService::new(PermissionConfig {
            disallowed_tools: ["CreateWorkflow".to_string()].into_iter().collect(),
            ..Default::default()
        });
        let decision = disallowed.check_permission(
            &ctx(
                "CreateWorkflow",
                CollaborationMode::Yolo,
                json!({"script": "return 1;"}),
            ),
            Some(&always_ask_capability()),
            None,
            None,
        );
        assert_eq!(decision.decision, PermissionRuleBehavior::Deny);
        assert_eq!(decision.rule_id, "rule.disallowedTools");
        assert_eq!(
            decision.reason.as_deref(),
            Some("Permission to use CreateWorkflow has been denied.")
        );

        let deny = PermissionRuleset::deny(vec![PermissionRuleValue::tool("CreateWorkflow")]);
        let decision = PermissionService::with_default_config().check_permission(
            &ctx(
                "CreateWorkflow",
                CollaborationMode::Yolo,
                json!({"script": "return 1;"}),
            ),
            Some(&always_ask_capability()),
            Some(&deny),
            None,
        );
        assert_eq!(decision.decision, PermissionRuleBehavior::Deny);
        assert_eq!(decision.rule_id, "rule.project.deny");

        let decision = PermissionService::with_default_config().check_permission(
            &ctx(
                "CreateWorkflow",
                CollaborationMode::Auto,
                json!({"script": "return 1;"}),
            ),
            Some(&always_ask_capability()),
            None,
            None,
        );
        assert_eq!(decision.decision, PermissionRuleBehavior::Deny);
        assert_eq!(decision.rule_id, "mode.auto.unimplemented");
    }

    #[test]
    fn always_ask_session_grant_lifts_gate_only_for_granted_tool() {
        let mut service = PermissionService::with_default_config();
        let grant = vec![PermissionUpdate::add_rules(
            PermissionRuleBehavior::Allow,
            vec![PermissionRuleValue::tool("CreateWorkflow")],
        )];

        let before = service.check_permission(
            &ctx(
                "CreateWorkflow",
                CollaborationMode::Build,
                json!({"script": "return 2;"}),
            ),
            Some(&always_ask_capability()),
            None,
            None,
        );
        assert_eq!(before.decision, PermissionRuleBehavior::Ask);

        service.grant_session_permission(&grant);
        for mode in [
            CollaborationMode::Yolo,
            CollaborationMode::Plan,
            CollaborationMode::Build,
            CollaborationMode::Edit,
        ] {
            let decision = service.check_permission(
                &ctx("CreateWorkflow", mode, json!({"script": "return 2;"})),
                Some(&always_ask_capability()),
                None,
                None,
            );
            assert!(decision.allowed, "mode {mode}");
            assert_eq!(decision.rule_id, "rule.session.allow");
        }

        // Scoped to the granted tool.
        let other = service.check_permission(
            &ctx("SaveWorkflow", CollaborationMode::Build, json!({})),
            Some(&always_ask_capability()),
            None,
            None,
        );
        assert_eq!(other.decision, PermissionRuleBehavior::Ask);
        assert_eq!(other.rule_id, "tool.alwaysAsk");

        // Fresh instance loses session grants.
        let fresh = PermissionService::with_default_config();
        let decision = fresh.check_permission(
            &ctx(
                "CreateWorkflow",
                CollaborationMode::Build,
                json!({"script": "return 2;"}),
            ),
            Some(&always_ask_capability()),
            None,
            None,
        );
        assert_eq!(decision.decision, PermissionRuleBehavior::Ask);
    }

    #[test]
    fn session_grant_still_yields_to_disallowed_and_deny() {
        let mut service = PermissionService::new(PermissionConfig {
            disallowed_tools: ["CreateWorkflow".to_string()].into_iter().collect(),
            ..Default::default()
        });
        service.grant_session_permission(&[PermissionUpdate::add_rules(
            PermissionRuleBehavior::Allow,
            vec![PermissionRuleValue::tool("CreateWorkflow")],
        )]);
        let decision = service.check_permission(
            &ctx("CreateWorkflow", CollaborationMode::Yolo, json!({})),
            Some(&always_ask_capability()),
            None,
            None,
        );
        assert_eq!(decision.decision, PermissionRuleBehavior::Deny);
        assert_eq!(decision.rule_id, "rule.disallowedTools");

        let mut service = PermissionService::with_default_config();
        service.grant_session_permission(&[PermissionUpdate::add_rules(
            PermissionRuleBehavior::Allow,
            vec![PermissionRuleValue::tool("CreateWorkflow")],
        )]);
        let deny = PermissionRuleset::deny(vec![PermissionRuleValue::tool("CreateWorkflow")]);
        let decision = service.check_permission(
            &ctx("CreateWorkflow", CollaborationMode::Yolo, json!({})),
            Some(&always_ask_capability()),
            Some(&deny),
            None,
        );
        assert_eq!(decision.decision, PermissionRuleBehavior::Deny);
        assert_eq!(decision.rule_id, "rule.project.deny");
    }

    #[test]
    fn session_grants_do_not_affect_tools_without_always_ask() {
        let mut service = PermissionService::with_default_config();
        service.grant_session_permission(&[PermissionUpdate::add_rules(
            PermissionRuleBehavior::Allow,
            vec![PermissionRuleValue::tool("Write")],
        )]);
        let decision = service.check_permission(
            &ctx(
                "Write",
                CollaborationMode::Plan,
                json!({"file_path": "/w/a.ts"}),
            ),
            Some(&write_capability()),
            None,
            None,
        );
        assert_ne!(decision.decision, PermissionRuleBehavior::Allow);
    }

    #[test]
    fn owned_workflow_amend_is_preapproved_but_other_sessions_are_not() {
        let owned =
            json!({"predecessor": {"owned_by_this_session": true, "stop_reason": "completed"}});
        let decision = PermissionService::with_default_config().check_permission(
            &ctx("AmendWorkflow", CollaborationMode::Yolo, owned),
            Some(&always_ask_capability()),
            None,
            None,
        );
        assert!(decision.allowed);
        assert_eq!(decision.rule_id, "rule.session.workflowOwner");

        for bad in [
            json!({"predecessor": {"owned_by_this_session": false}}),
            json!({"predecessor": {"owned_by_this_session": true, "stop_reason": "user"}}),
            json!({"predecessor": {"owned_by_this_session": true, "introduces_providers": ["x"]}}),
            json!({}),
        ] {
            let decision = PermissionService::with_default_config().check_permission(
                &ctx("AmendWorkflow", CollaborationMode::Yolo, bad),
                Some(&always_ask_capability()),
                None,
                None,
            );
            assert_eq!(decision.decision, PermissionRuleBehavior::Ask);
            assert_eq!(decision.rule_id, "tool.alwaysAsk");
        }
    }

    #[test]
    fn guarded_single_use_ask_has_approval_mode_user_once() {
        let capability = PermissionToolCapability {
            user_approval_rule: Some("guarded.dangerous:rm".into()),
            destructive: Some(true),
            needs_approval: Some(true),
            read_only: Some(false),
            risk_level: Some(RiskLevel::High),
            side_effect_scope: Some(SideEffectScope::System),
            ..Default::default()
        };
        let decision = PermissionService::with_default_config().check_permission(
            &ctx(
                "Bash",
                CollaborationMode::Guarded,
                json!({"command": "rm -rf x"}),
            ),
            Some(&capability),
            None,
            None,
        );
        assert_eq!(decision.decision, PermissionRuleBehavior::Ask);
        assert_eq!(decision.rule_id, "guarded.dangerous:rm");
        assert_eq!(decision.approval_mode, Some(ApprovalMode::UserOnce));

        // Plan mode still denies dangerous non-read-only command first.
        let plan = PermissionService::with_default_config().check_permission(
            &ctx(
                "Bash",
                CollaborationMode::Guarded,
                json!({"command": "rm -rf x"}),
            )
            .plan_enabled(true),
            Some(&capability),
            None,
            None,
        );
        assert_eq!(plan.decision, PermissionRuleBehavior::Deny);
        assert_eq!(plan.rule_id, "mode.plan.nonReadOnly");
    }

    #[test]
    fn protected_paths_deny_even_in_yolo_and_resolve_traversal() {
        let protected = if cfg!(windows) {
            PathBuf::from(r"C:\ws\secret")
        } else {
            PathBuf::from("/ws/secret")
        };
        let service = PermissionService::new(PermissionConfig {
            protected_write_paths: vec![protected],
            ..Default::default()
        });
        let cwd = if cfg!(windows) { r"C:\ws" } else { "/ws" };
        for mode in [
            CollaborationMode::Yolo,
            CollaborationMode::Edit,
            CollaborationMode::Build,
            CollaborationMode::Plan,
        ] {
            let mut context = ctx("Write", mode, json!({"file_path": "secret/a.txt"}));
            context.working_directory = Some(PathBuf::from(cwd));
            let decision = service.check_permission(&context, Some(&edit_capability()), None, None);
            assert_eq!(
                decision.decision,
                PermissionRuleBehavior::Deny,
                "mode {mode}"
            );
            assert_eq!(decision.rule_id, "rule.protectedPath");
        }

        // Traversal from within workspace to the protected path is normalized first.
        let mut context = ctx(
            "Edit",
            CollaborationMode::Yolo,
            json!({"file_path": "src/../secret/x"}),
        );
        context.working_directory = Some(PathBuf::from(cwd));
        let decision = service.check_permission(&context, Some(&edit_capability()), None, None);
        assert_eq!(decision.rule_id, "rule.protectedPath");

        // Reads are unaffected.
        let mut read_context = ctx(
            "Read",
            CollaborationMode::Plan,
            json!({"file_path": "secret/a.txt"}),
        );
        read_context.working_directory = Some(PathBuf::from(cwd));
        let decision =
            service.check_permission(&read_context, Some(&read_capability()), None, None);
        assert!(decision.allowed);
    }

    #[test]
    fn official_cua_rule_only_matches_verified_capability_group() {
        let service = PermissionService::with_default_config();
        let rules = PermissionRuleset::allow(vec![PermissionRuleValue::tool(
            OFFICIAL_CUA_PERMISSION_RULE_TOOL_NAME,
        )]);
        let verified = PermissionToolCapability {
            permission_capability_group: Some(PermissionCapabilityGroup::OfficialCua),
            read_only: Some(false),
            destructive: Some(true),
            needs_approval: Some(true),
            risk_level: Some(RiskLevel::High),
            side_effect_scope: Some(SideEffectScope::System),
            ..Default::default()
        };
        let decision = service.check_permission(
            &ctx("mcp__official__click", CollaborationMode::Build, json!({})),
            Some(&verified),
            Some(&rules),
            None,
        );
        assert_eq!(decision.rule_id, "rule.project.allow");

        let impostor = PermissionToolCapability {
            permission_capability_group: None,
            ..verified.clone()
        };
        let decision = service.check_permission(
            &ctx("mcp__official__click", CollaborationMode::Build, json!({})),
            Some(&impostor),
            Some(&rules),
            None,
        );
        assert_ne!(decision.rule_id, "rule.project.allow");
        assert_eq!(decision.decision, PermissionRuleBehavior::Ask);
    }

    #[test]
    fn risk_fallback_and_default_fail_closed_for_unknown_tools() {
        let service = PermissionService::with_default_config();
        assert_eq!(service.get_risk_level("Read", None), RiskLevel::Low);
        assert_eq!(service.get_risk_level("Write", None), RiskLevel::Medium);
        // Upstream isWriteTool precedes isDestructiveTool, so Bash falls back to medium.
        assert_eq!(service.get_risk_level("Bash", None), RiskLevel::Medium);
        assert_eq!(
            service.get_risk_level("UnknownTool", None),
            RiskLevel::Medium
        );

        let decision = service.check_permission(
            &ctx("UnknownTool", CollaborationMode::Build, json!({})),
            None,
            None,
            None,
        );
        assert_eq!(decision.decision, PermissionRuleBehavior::Ask);
        assert_eq!(decision.rule_id, "mode.build.sideEffect");
    }

    #[test]
    fn plan_mode_never_more_permissive_than_original_mode_for_webfetch() {
        let service = PermissionService::with_default_config();
        for mode in [
            CollaborationMode::Build,
            CollaborationMode::Edit,
            CollaborationMode::Yolo,
            CollaborationMode::Guarded,
        ] {
            let decision = service.check_permission(
                &ctx("WebFetch", mode, json!({"url": "https://example.com/data"}))
                    .plan_enabled(true),
                Some(&web_fetch_capability()),
                None,
                None,
            );
            match mode {
                CollaborationMode::Build | CollaborationMode::Edit => {
                    assert_eq!(
                        decision.decision,
                        PermissionRuleBehavior::Ask,
                        "mode {mode}"
                    );
                    assert_eq!(decision.rule_id, "mode.build.sideEffect");
                }
                CollaborationMode::Yolo | CollaborationMode::Guarded => {
                    assert_eq!(
                        decision.decision,
                        PermissionRuleBehavior::Allow,
                        "mode {mode}"
                    );
                    assert_eq!(decision.rule_id, "mode.yolo");
                }
                CollaborationMode::Plan | CollaborationMode::Auto => {
                    panic!("unexpected mode in yolo/guarded set: {mode}")
                }
            }
        }
    }

    #[test]
    fn full_access_yolo_allows_write_and_edit_with_mode_yolo_rule() {
        let service = PermissionService::with_default_config();
        for tool in ["Write", "Edit"] {
            let mut context = ctx(
                tool,
                CollaborationMode::Yolo,
                json!({"file_path": "/w/full-access.txt"}),
            );
            context.plan_enabled = Some(false);
            let decision = service.check_permission(&context, Some(&edit_capability()), None, None);
            assert_eq!(
                decision.decision,
                PermissionRuleBehavior::Allow,
                "tool {tool}"
            );
            assert!(decision.allowed, "tool {tool}");
            assert_eq!(decision.rule_id, "mode.yolo", "tool {tool}");
        }

        // Build keeps asking before changes and Plan keeps denying writes.
        let build = service.check_permission(
            &ctx(
                "Write",
                CollaborationMode::Build,
                json!({"file_path": "/w/full-access.txt"}),
            ),
            Some(&edit_capability()),
            None,
            None,
        );
        assert_eq!(build.decision, PermissionRuleBehavior::Ask);
        assert_eq!(build.rule_id, "mode.build.sideEffect");

        let plan = service.check_permission(
            &ctx(
                "Write",
                CollaborationMode::Plan,
                json!({"file_path": "/w/full-access.txt"}),
            ),
            Some(&edit_capability()),
            None,
            None,
        );
        assert_eq!(plan.decision, PermissionRuleBehavior::Deny);
    }
}
