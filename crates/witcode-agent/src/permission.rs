//! Permission engine, approval gate trait and permission broker port ported
//! from WitCode v4.2.0 `core/src/permission/**` and
//! `contracts/src/interfaces/permission.port.ts`.
//!
//! The security semantics follow upstream: `alwaysAsk` cannot be waived by
//! permissive modes or plan read-only pass-through, `auto` mode is rejected,
//! plan mode only allows read-only tools, and PreToolUse-style hooks can only
//! tighten decisions (outside this module).

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashSet;
use std::sync::Mutex;
use std::time::Duration;

use crate::cancel::CancelToken;
use crate::error::{CoreError, CoreErrorType};
use crate::types::{
    CollaborationMode, ModelToolContract, RiskLevel, ToolPermissionSpec, ToolSideEffectScope,
};
use crate::BoxFuture;

pub const ENTER_PLAN_MODE_TOOL_NAME: &str = "EnterPlanMode";
pub const EXIT_PLAN_MODE_TOOL_NAME: &str = "ExitPlanMode";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PermissionBehavior {
    Allow,
    Ask,
    Deny,
}

/// Upstream `PermissionDecision` (`allow | deny | escalate | modify`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PermissionDecision {
    Allow,
    Deny,
    Escalate,
    Modify,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PermissionRuleBehavior {
    Allow,
    Deny,
    Ask,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum PermissionOptionsPolicy {
    NoAlwaysAllow,
    SessionAlwaysAllow,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum PermissionApprovalMode {
    UserOnce,
}

/// Upstream `PermissionRuleValue`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PermissionRuleValue {
    pub tool_name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rule_content: Option<String>,
}

impl PermissionRuleValue {
    pub fn tool(tool_name: impl Into<String>) -> Self {
        Self {
            tool_name: tool_name.into(),
            rule_content: None,
        }
    }

    pub fn with_content(tool_name: impl Into<String>, rule_content: impl Into<String>) -> Self {
        Self {
            tool_name: tool_name.into(),
            rule_content: Some(rule_content.into()),
        }
    }
}

/// Upstream `PermissionRuleset`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PermissionRuleset {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allow: Option<Vec<PermissionRuleValue>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deny: Option<Vec<PermissionRuleValue>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ask: Option<Vec<PermissionRuleValue>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<CollaborationMode>,
}

/// Upstream `PermissionUpdate`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum PermissionUpdate {
    AddRules {
        behavior: PermissionRuleBehavior,
        rules: Vec<PermissionRuleValue>,
    },
}

/// Tool capability metadata used by permission checks.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PermissionCapability {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub permission_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub risk_level: Option<RiskLevel>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub side_effect_scope: Option<ToolSideEffectScope>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub read_only: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub destructive: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub requires_user_interaction: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub needs_approval: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub always_ask: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allowed_in_plan_mode: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub confirmation_handled_by_tool: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user_approval_rule: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub permission: Option<ToolPermissionSpec>,
}

impl PermissionCapability {
    /// Build capability metadata from a `ModelToolContract`.
    pub fn from_tool_contract(contract: &ModelToolContract) -> Self {
        let spec = contract.permission.as_ref();
        Self {
            permission_name: spec.map(|value| value.permission.clone()),
            reason: spec.map(|value| value.reason.clone()),
            risk_level: spec.map(|value| value.risk_level),
            side_effect_scope: contract
                .side_effect_scope
                .or_else(|| spec.map(|value| value.side_effect_scope)),
            read_only: contract.read_only,
            destructive: contract.destructive,
            requires_user_interaction: contract.requires_user_interaction,
            needs_approval: contract
                .needs_approval
                .or_else(|| spec.map(|v| v.needs_approval)),
            always_ask: spec.and_then(|value| value.always_ask),
            allowed_in_plan_mode: (contract.capability.as_deref() == Some("session"))
                .then_some(true),
            confirmation_handled_by_tool: spec.and_then(|value| value.confirmation_handled_by_tool),
            user_approval_rule: None,
            permission: contract.permission.clone(),
        }
    }
}

/// Upstream `PermissionContext` plus capability metadata.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PermissionRequest {
    pub request_id: String,
    pub session_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub turn_id: Option<String>,
    pub trace_id: String,
    pub tool_call_id: String,
    pub tool_name: String,
    pub input: Value,
    pub mode: CollaborationMode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan_enabled: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pre_plan_mode: Option<CollaborationMode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub working_directory: Option<String>,
    #[serde(default)]
    pub capability: PermissionCapability,
    pub requested_at: DateTime<Utc>,
}

impl PermissionRequest {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        session_id: impl Into<String>,
        trace_id: impl Into<String>,
        tool_call_id: impl Into<String>,
        tool_name: impl Into<String>,
        input: Value,
        mode: CollaborationMode,
        capability: PermissionCapability,
    ) -> Self {
        Self {
            request_id: crate::types::create_request_id(),
            session_id: session_id.into(),
            turn_id: None,
            trace_id: trace_id.into(),
            tool_call_id: tool_call_id.into(),
            tool_name: tool_name.into(),
            input,
            mode,
            plan_enabled: None,
            pre_plan_mode: None,
            working_directory: None,
            capability,
            requested_at: Utc::now(),
        }
    }

    pub fn with_turn_id(mut self, turn_id: impl Into<String>) -> Self {
        self.turn_id = Some(turn_id.into());
        self
    }
}

/// Upstream `PermissionDecisionResult` / `PermissionCheck`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PermissionCheck {
    pub decision: PermissionBehavior,
    pub allowed: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub modified_input: Option<Value>,
    pub escalated: bool,
    pub mode: CollaborationMode,
    pub rule_id: String,
    pub risk_level: RiskLevel,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub side_effect_scope: Option<ToolSideEffectScope>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub always_ask: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub approval_mode: Option<PermissionApprovalMode>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub options_policy: Option<PermissionOptionsPolicy>,
}

/// Result of an `ApprovalGate::request_permission` call.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PermissionResult {
    pub decision: PermissionDecision,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub modified_input: Option<Value>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub permission_updates: Vec<PermissionUpdate>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub session_permission_updates: Vec<PermissionUpdate>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub approval_mode: Option<PermissionApprovalMode>,
    pub resolved_at: DateTime<Utc>,
}

impl PermissionResult {
    pub fn allow() -> Self {
        Self {
            decision: PermissionDecision::Allow,
            reason: None,
            modified_input: None,
            permission_updates: Vec::new(),
            session_permission_updates: Vec::new(),
            approval_mode: None,
            resolved_at: Utc::now(),
        }
    }

    pub fn deny(reason: impl Into<String>) -> Self {
        Self {
            decision: PermissionDecision::Deny,
            reason: Some(reason.into()),
            modified_input: None,
            permission_updates: Vec::new(),
            session_permission_updates: Vec::new(),
            approval_mode: None,
            resolved_at: Utc::now(),
        }
    }
}

/// Approval already resolved by the runtime's [`ApprovalGate`] for one
/// concrete tool call, handed to a [`crate::tool::ToolExecutor`] so the tool
/// layer can reuse the decision without asking the broker a second time.
///
/// The handoff is bound to the exact tool call id, tool name and input the
/// executor will receive (for a `modify` decision this is the modified
/// input). Tool executors must still run their own static policy checks
/// (deny rules, plan mode, `always_ask`, hooks) and re-validate the approval
/// against the canonical `args_hash`; a mismatched or stale handoff falls back
/// to the normal fail-closed permission flow.
#[derive(Debug, Clone)]
pub struct PermissionHandoff {
    pub request_id: String,
    pub tool_call_id: String,
    pub tool_name: String,
    pub input: Value,
    pub result: PermissionResult,
}

/// Upstream `PermissionBrokerRequest`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PermissionBrokerRequest {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub approval_mode: Option<PermissionApprovalMode>,
    pub request_id: String,
    pub session_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub turn_id: Option<String>,
    pub trace_id: String,
    pub tool_call_id: String,
    pub tool_name: String,
    pub input: Value,
    pub mode: CollaborationMode,
    pub rule_id: String,
    pub reason: String,
    pub risk_level: RiskLevel,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub side_effect_scope: Option<ToolSideEffectScope>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub suggested_permission_updates: Option<Vec<PermissionUpdate>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub options_policy: Option<PermissionOptionsPolicy>,
    pub requested_at: DateTime<Utc>,
}

/// Upstream `PermissionBrokerResult`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PermissionBrokerResult {
    pub decision: PermissionDecision,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub modified_input: Option<Value>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub permission_updates: Vec<PermissionUpdate>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub session_permission_updates: Vec<PermissionUpdate>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub approval_mode: Option<PermissionApprovalMode>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resolved_at: Option<DateTime<Utc>>,
}

/// Async client permission boundary (upstream `PermissionBrokerPort`).
pub trait PermissionBroker: Send + Sync {
    fn request_permission<'a>(
        &'a self,
        request: PermissionBrokerRequest,
    ) -> BoxFuture<'a, Result<PermissionBrokerResult, CoreError>>;
}

/// Default broker when no permission client is configured. Mirrors upstream
/// `DenyPermissionBroker`: guarded mode is a configuration error, otherwise the
/// request is denied with the upstream not-granted message.
#[derive(Debug, Clone, Copy, Default)]
pub struct DenyPermissionBroker;

fn not_granted_message(request: &PermissionBrokerRequest) -> String {
    let file_path = request
        .input
        .as_object()
        .and_then(|object| object.get("file_path"))
        .and_then(Value::as_str);
    let action = if matches!(request.tool_name.as_str(), "Write" | "Edit") {
        match file_path {
            Some(path) => format!("write to {path}"),
            None => format!("use {}", request.tool_name),
        }
    } else {
        format!("use {}", request.tool_name)
    };
    format!("WitCode requested permissions to {action}, but you haven't granted it yet.")
}

impl PermissionBroker for DenyPermissionBroker {
    fn request_permission<'a>(
        &'a self,
        request: PermissionBrokerRequest,
    ) -> BoxFuture<'a, Result<PermissionBrokerResult, CoreError>> {
        Box::pin(async move {
            if request.mode == CollaborationMode::Guarded {
                return Err(CoreError::new(
                    CoreErrorType::ConfigurationError,
                    format!("No permission client configured for {}", request.tool_name),
                )
                .with_recoverable(true));
            }
            Ok(PermissionBrokerResult {
                decision: PermissionDecision::Deny,
                reason: Some(not_granted_message(&request)),
                modified_input: None,
                permission_updates: Vec::new(),
                session_permission_updates: Vec::new(),
                approval_mode: None,
                resolved_at: Some(Utc::now()),
            })
        })
    }
}

/// Injection point for tool approval: pure policy check plus async user ask.
pub trait ApprovalGate: Send + Sync {
    /// Evaluate policy synchronously: allow, ask (needs user) or deny.
    fn check_permission(&self, request: &PermissionRequest) -> PermissionCheck;

    /// Resolve a permission request (normally only called when
    /// `check_permission` returned `Ask`). Implementations may also return an
    /// allow/deny result directly.
    fn request_permission<'a>(
        &'a self,
        request: PermissionRequest,
    ) -> BoxFuture<'a, Result<PermissionResult, CoreError>>;

    /// Cancellation-aware variant of [`ApprovalGate::request_permission`].
    ///
    /// Implementations that can observe a [`CancelToken`] should propagate it
    /// to pending broker waits and clean up broker state when the token fires.
    /// The default implementation ignores the token for backwards
    /// compatibility; the runtime still bounds its wait before abandoning the
    /// turn.
    fn request_permission_with_cancel<'a>(
        &'a self,
        request: PermissionRequest,
        _cancel: CancelToken,
    ) -> BoxFuture<'a, Result<PermissionResult, CoreError>> {
        self.request_permission(request)
    }
}

/// Upstream `PermissionConfig`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct PermissionConfig {
    pub allowed_tools: HashSet<String>,
    pub disallowed_tools: HashSet<String>,
    pub auto_approve_high_risk: bool,
    pub allow_medium_risk_in_auto_mode: bool,
}

impl PermissionConfig {
    pub fn with_disallowed_tools<I, S>(mut self, tools: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.disallowed_tools = tools.into_iter().map(Into::into).collect();
        self
    }

    pub fn with_allowed_tools<I, S>(mut self, tools: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.allowed_tools = tools.into_iter().map(Into::into).collect();
        self
    }
}

#[derive(Debug, Clone)]
struct ResolvedCapability {
    permission_name: Option<String>,
    allowed_in_plan_mode: bool,
    always_ask: bool,
    read_only: bool,
    destructive: bool,
    requires_user_interaction: bool,
    side_effect_scope: ToolSideEffectScope,
    risk_level: RiskLevel,
    needs_approval: bool,
    confirmation_handled_by_tool: bool,
    user_approval_rule: Option<String>,
}

fn is_read_only_tool(name: &str) -> bool {
    matches!(
        name,
        "Read"
            | "Glob"
            | "Grep"
            | "WebSearch"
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

fn default_risk_level(name: &str) -> RiskLevel {
    if is_read_only_tool(name) {
        RiskLevel::Low
    } else if is_write_tool(name) {
        RiskLevel::Medium
    } else if is_destructive_tool(name) {
        RiskLevel::High
    } else {
        RiskLevel::Medium
    }
}

fn resolve_capability(request: &PermissionRequest) -> ResolvedCapability {
    let capability = &request.capability;
    let tool_name = request.tool_name.as_str();
    let spec = capability.permission.as_ref();
    let read_only = capability
        .read_only
        .unwrap_or_else(|| is_read_only_tool(tool_name));
    let side_effect_scope = capability
        .side_effect_scope
        .or_else(|| spec.map(|value| value.side_effect_scope))
        .unwrap_or(if read_only {
            ToolSideEffectScope::None
        } else {
            ToolSideEffectScope::Workspace
        });
    ResolvedCapability {
        permission_name: capability
            .permission_name
            .clone()
            .or_else(|| spec.map(|value| value.permission.clone())),
        allowed_in_plan_mode: capability.allowed_in_plan_mode.unwrap_or(false),
        always_ask: capability
            .always_ask
            .or_else(|| spec.and_then(|value| value.always_ask))
            .unwrap_or(false),
        read_only,
        destructive: capability
            .destructive
            .unwrap_or_else(|| is_destructive_tool(tool_name)),
        requires_user_interaction: capability.requires_user_interaction.unwrap_or(
            capability.side_effect_scope == Some(ToolSideEffectScope::UserInteraction)
                || spec.map(|value| value.side_effect_scope)
                    == Some(ToolSideEffectScope::UserInteraction),
        ),
        side_effect_scope,
        risk_level: capability
            .risk_level
            .or_else(|| spec.map(|value| value.risk_level))
            .unwrap_or_else(|| default_risk_level(tool_name)),
        needs_approval: capability
            .needs_approval
            .or_else(|| spec.map(|value| value.needs_approval))
            .unwrap_or_else(|| !is_read_only_tool(tool_name)),
        confirmation_handled_by_tool: capability
            .confirmation_handled_by_tool
            .or_else(|| spec.and_then(|value| value.confirmation_handled_by_tool))
            .unwrap_or(false),
        user_approval_rule: capability.user_approval_rule.clone(),
    }
}

/// Pure permission decision engine (`PermissionService` policy subset).
#[derive(Debug)]
pub struct PermissionEngine {
    config: PermissionConfig,
    session_rules: Mutex<PermissionRuleset>,
}

impl PermissionEngine {
    pub fn new(config: PermissionConfig) -> Self {
        Self {
            config,
            session_rules: Mutex::new(PermissionRuleset {
                version: Some(1),
                ..PermissionRuleset::default()
            }),
        }
    }

    pub fn config(&self) -> &PermissionConfig {
        &self.config
    }

    /// Upstream `grantSessionPermission`: apply session-scoped allow updates
    /// to the in-memory ruleset only.
    pub fn grant_session_permission(&self, updates: &[PermissionUpdate]) {
        if let Ok(mut rules) = self.session_rules.lock() {
            let mut next = rules.clone();
            apply_permission_updates(&mut next, updates);
            *rules = next;
        }
    }

    pub fn session_rules(&self) -> PermissionRuleset {
        self.session_rules
            .lock()
            .map(|rules| rules.clone())
            .unwrap_or_default()
    }

    pub fn check_permission(
        &self,
        request: &PermissionRequest,
        project_rules: Option<&PermissionRuleset>,
    ) -> PermissionCheck {
        let capability = resolve_capability(request);
        let mode = request.mode;
        let plan_enabled = request
            .plan_enabled
            .unwrap_or(mode == CollaborationMode::Plan);

        if let Some(plan_transition) =
            resolve_plan_mode_transition_permission(request, plan_enabled)
        {
            return if plan_transition.behavior == PermissionBehavior::Allow {
                self.result(
                    PermissionBehavior::Allow,
                    request,
                    &capability,
                    plan_transition.rule_id,
                    Some(plan_transition.reason),
                )
            } else {
                self.result(
                    PermissionBehavior::Deny,
                    request,
                    &capability,
                    plan_transition.rule_id,
                    Some(plan_transition.reason),
                )
            };
        }

        if capability.requires_user_interaction {
            if self.config.disallowed_tools.contains(&request.tool_name) {
                return self.result(
                    PermissionBehavior::Deny,
                    request,
                    &capability,
                    "rule.disallowedTools",
                    Some(tool_denied_message(&request.tool_name)),
                );
            }
            return self.result(
                PermissionBehavior::Ask,
                request,
                &capability,
                "tool.userInteraction",
                Some(format!(
                    "Tool {} requires user interaction",
                    request.tool_name
                )),
            );
        }

        if !plan_enabled && mode == CollaborationMode::Guarded {
            if let Some(rule) = capability.user_approval_rule.clone() {
                return self.guarded_single_use_ask(request, &capability, rule);
            }
        }

        if capability.always_ask {
            return self.check_always_ask(request, &capability, project_rules);
        }

        if (mode == CollaborationMode::Yolo || mode == CollaborationMode::Guarded) && !plan_enabled
        {
            return self.result(
                PermissionBehavior::Allow,
                request,
                &capability,
                "mode.yolo",
                Some("Yolo mode bypasses permission prompts".to_string()),
            );
        }

        if mode == CollaborationMode::Auto {
            return self.result(
                PermissionBehavior::Deny,
                request,
                &capability,
                "mode.auto.unimplemented",
                Some("Auto mode is reserved but not implemented yet".to_string()),
            );
        }

        if self.config.disallowed_tools.contains(&request.tool_name) {
            return self.result(
                PermissionBehavior::Deny,
                request,
                &capability,
                "rule.disallowedTools",
                Some(tool_denied_message(&request.tool_name)),
            );
        }

        if self.matches_project_rules(
            project_rules,
            PermissionRuleBehavior::Deny,
            request,
            &capability,
        ) {
            return self.result(
                PermissionBehavior::Deny,
                request,
                &capability,
                "rule.project.deny",
                Some(format!(
                    "Tool {} is denied by project permission rules",
                    request.tool_name
                )),
            );
        }

        if self.matches_project_rules(
            project_rules,
            PermissionRuleBehavior::Ask,
            request,
            &capability,
        ) {
            return self.result(
                PermissionBehavior::Ask,
                request,
                &capability,
                "rule.project.ask",
                Some(format!(
                    "Tool {} requires approval by project permission rules",
                    request.tool_name
                )),
            );
        }

        if plan_enabled {
            let plan_decision = self.check_plan_mode(request, &capability);
            if matches!(
                plan_decision.as_ref().map(|check| check.decision),
                Some(PermissionBehavior::Deny)
            ) {
                return plan_decision.expect("checked deny");
            }
            if mode == CollaborationMode::Guarded {
                if let Some(rule) = capability.user_approval_rule.clone() {
                    return self.guarded_single_use_ask(request, &capability, rule);
                }
            }
            if let Some(decision) = plan_decision {
                return decision;
            }
            if mode == CollaborationMode::Yolo || mode == CollaborationMode::Guarded {
                return self.result(
                    PermissionBehavior::Allow,
                    request,
                    &capability,
                    "mode.yolo",
                    Some("Yolo mode bypasses permission prompts".to_string()),
                );
            }
        }

        if self.matches_project_rules(
            project_rules,
            PermissionRuleBehavior::Allow,
            request,
            &capability,
        ) {
            return self.result(
                PermissionBehavior::Allow,
                request,
                &capability,
                "rule.project.allow",
                Some(format!(
                    "Tool {} is allowed by project permission rules",
                    request.tool_name
                )),
            );
        }

        if self.config.allowed_tools.contains(&request.tool_name) {
            return self.result(
                PermissionBehavior::Allow,
                request,
                &capability,
                "rule.allowedTools",
                Some(format!("Tool {} is explicitly allowed", request.tool_name)),
            );
        }

        if capability.confirmation_handled_by_tool {
            return self.result(
                PermissionBehavior::Allow,
                request,
                &capability,
                "tool.explicitConfirmation",
                Some("Tool collects explicit confirmation before mutations".to_string()),
            );
        }

        if mode == CollaborationMode::Edit {
            if capability.permission_name.as_deref() == Some("edit")
                && capability.side_effect_scope == ToolSideEffectScope::Workspace
            {
                return self.result(
                    PermissionBehavior::Allow,
                    request,
                    &capability,
                    "mode.edit.fileEdit",
                    Some("Edit mode allows file edit tools".to_string()),
                );
            }
            return self.check_build_mode(request, &capability);
        }

        self.check_build_mode(request, &capability)
    }

    fn check_always_ask(
        &self,
        request: &PermissionRequest,
        capability: &ResolvedCapability,
        project_rules: Option<&PermissionRuleset>,
    ) -> PermissionCheck {
        if request.mode == CollaborationMode::Auto {
            return self.result(
                PermissionBehavior::Deny,
                request,
                capability,
                "mode.auto.unimplemented",
                Some("Auto mode is reserved but not implemented yet".to_string()),
            );
        }
        if self.config.disallowed_tools.contains(&request.tool_name) {
            return self.result(
                PermissionBehavior::Deny,
                request,
                capability,
                "rule.disallowedTools",
                Some(tool_denied_message(&request.tool_name)),
            );
        }
        if self.matches_project_rules(
            project_rules,
            PermissionRuleBehavior::Deny,
            request,
            capability,
        ) {
            return self.result(
                PermissionBehavior::Deny,
                request,
                capability,
                "rule.project.deny",
                Some(format!(
                    "Tool {} is denied by project permission rules",
                    request.tool_name
                )),
            );
        }
        let session_rules = self.session_rules();
        if self.matches_project_rules(
            Some(&session_rules),
            PermissionRuleBehavior::Allow,
            request,
            capability,
        ) {
            return self.result(
                PermissionBehavior::Allow,
                request,
                capability,
                "rule.session.allow",
                Some(format!(
                    "Tool {} was allowed for this session",
                    request.tool_name
                )),
            );
        }
        self.result(
            PermissionBehavior::Ask,
            request,
            capability,
            "tool.alwaysAsk",
            Some(format!(
                "Tool {} always requires explicit approval",
                request.tool_name
            )),
        )
    }

    fn guarded_single_use_ask(
        &self,
        request: &PermissionRequest,
        capability: &ResolvedCapability,
        rule_id: String,
    ) -> PermissionCheck {
        let mut check = self.result(
            PermissionBehavior::Ask,
            request,
            capability,
            rule_id,
            Some("Dangerous command requires your approval for this execution".to_string()),
        );
        check.approval_mode = Some(PermissionApprovalMode::UserOnce);
        check
    }

    fn check_plan_mode(
        &self,
        request: &PermissionRequest,
        capability: &ResolvedCapability,
    ) -> Option<PermissionCheck> {
        if capability.read_only && !capability.destructive && !capability.needs_approval {
            return Some(self.result(
                PermissionBehavior::Allow,
                request,
                capability,
                "mode.plan.readOnly",
                Some("Plan mode allows read-only tool execution".to_string()),
            ));
        }
        if capability.read_only && !capability.destructive {
            return None;
        }
        if capability.permission_name.as_deref() == Some("mcp") && !capability.destructive {
            if request.mode == CollaborationMode::Yolo || request.mode == CollaborationMode::Guarded
            {
                return None;
            }
            let mut check = self.result(
                PermissionBehavior::Ask,
                request,
                capability,
                "mode.plan.mcp",
                Some(
                    "Plan mode requires approval for MCP tools that are not read-only".to_string(),
                ),
            );
            check.options_policy = Some(PermissionOptionsPolicy::NoAlwaysAllow);
            return Some(check);
        }
        if capability.allowed_in_plan_mode
            && capability.side_effect_scope == ToolSideEffectScope::Session
            && !capability.destructive
            && !capability.needs_approval
        {
            return Some(
                self.result(
                    PermissionBehavior::Allow,
                    request,
                    capability,
                    "mode.plan.explicitSessionCapability",
                    Some(
                        "Plan mode allows this explicit non-destructive session control action"
                            .to_string(),
                    ),
                ),
            );
        }
        Some(self.result(
            PermissionBehavior::Deny,
            request,
            capability,
            "mode.plan.nonReadOnly",
            Some("Plan mode only allows read-only, non-destructive tools".to_string()),
        ))
    }

    fn check_build_mode(
        &self,
        request: &PermissionRequest,
        capability: &ResolvedCapability,
    ) -> PermissionCheck {
        if capability.read_only && !capability.destructive && !capability.needs_approval {
            return self.result(
                PermissionBehavior::Allow,
                request,
                capability,
                "mode.build.readOnly",
                Some("Build mode allows read-only tools".to_string()),
            );
        }
        if capability.risk_level == RiskLevel::Critical {
            return self.result(
                PermissionBehavior::Ask,
                request,
                capability,
                "mode.build.criticalRisk",
                Some("Critical risk tools require explicit approval".to_string()),
            );
        }
        if capability.risk_level == RiskLevel::High && !self.config.auto_approve_high_risk {
            return self.result(
                PermissionBehavior::Ask,
                request,
                capability,
                "mode.build.highRisk",
                Some("High risk tools require explicit approval".to_string()),
            );
        }
        if capability.side_effect_scope == ToolSideEffectScope::Session
            && capability.risk_level == RiskLevel::Low
            && !capability.destructive
            && !capability.needs_approval
        {
            return self.result(
                PermissionBehavior::Allow,
                request,
                capability,
                "mode.build.sessionState",
                Some("Build mode allows low-risk session-local state updates".to_string()),
            );
        }
        if capability.needs_approval
            || capability.destructive
            || capability.side_effect_scope != ToolSideEffectScope::None
        {
            return self.result(
                PermissionBehavior::Ask,
                request,
                capability,
                "mode.build.sideEffect",
                Some("Tool has side effects and requires approval".to_string()),
            );
        }
        self.result(
            PermissionBehavior::Allow,
            request,
            capability,
            "mode.build.lowRisk",
            Some("Build mode allows low-risk tool execution".to_string()),
        )
    }

    fn matches_project_rules(
        &self,
        ruleset: Option<&PermissionRuleset>,
        behavior: PermissionRuleBehavior,
        request: &PermissionRequest,
        capability: &ResolvedCapability,
    ) -> bool {
        let Some(ruleset) = ruleset else {
            return false;
        };
        let rules = match behavior {
            PermissionRuleBehavior::Allow => ruleset.allow.as_deref(),
            PermissionRuleBehavior::Deny => ruleset.deny.as_deref(),
            PermissionRuleBehavior::Ask => ruleset.ask.as_deref(),
        };
        let Some(rules) = rules else {
            return false;
        };
        let tool_rules: Vec<&PermissionRuleValue> = rules
            .iter()
            .filter(|rule| matches_rule_scope(rule, &request.tool_name, capability))
            .collect();
        if tool_rules.is_empty() {
            return false;
        }
        tool_rules
            .into_iter()
            .any(|rule| matches_rule(rule, request, capability))
    }

    fn result(
        &self,
        decision: PermissionBehavior,
        request: &PermissionRequest,
        capability: &ResolvedCapability,
        rule_id: impl Into<String>,
        reason: Option<String>,
    ) -> PermissionCheck {
        PermissionCheck {
            decision,
            allowed: decision == PermissionBehavior::Allow,
            reason,
            modified_input: None,
            escalated: decision == PermissionBehavior::Ask,
            mode: request.mode,
            rule_id: rule_id.into(),
            risk_level: capability.risk_level,
            side_effect_scope: Some(capability.side_effect_scope),
            always_ask: capability.always_ask.then_some(true),
            approval_mode: None,
            options_policy: None,
        }
    }
}

fn tool_denied_message(tool_name: &str) -> String {
    format!("Permission to use {tool_name} has been denied.")
}

fn resolve_plan_mode_transition_permission(
    request: &PermissionRequest,
    plan_enabled: bool,
) -> Option<PlanTransitionPermission> {
    if request.tool_name == ENTER_PLAN_MODE_TOOL_NAME {
        return Some(PlanTransitionPermission {
            behavior: PermissionBehavior::Allow,
            reason: "EnterPlanMode switches to plan mode without a permission prompt".to_string(),
            rule_id: "tool.plan.enter".to_string(),
        });
    }
    if request.tool_name == EXIT_PLAN_MODE_TOOL_NAME && !plan_enabled {
        return Some(PlanTransitionPermission {
            behavior: PermissionBehavior::Deny,
            reason: "ExitPlanMode can only be used while plan mode is active".to_string(),
            rule_id: "mode.plan.exitOnly".to_string(),
        });
    }
    None
}

struct PlanTransitionPermission {
    behavior: PermissionBehavior,
    reason: String,
    rule_id: String,
}

fn matches_rule_tool_name(rule_tool_name: &str, tool_name: &str) -> bool {
    rule_tool_name == tool_name || (tool_name == "Write" && rule_tool_name == "Edit")
}

fn matches_rule_scope(
    rule: &PermissionRuleValue,
    tool_name: &str,
    _capability: &ResolvedCapability,
) -> bool {
    matches_rule_tool_name(&rule.tool_name, tool_name)
}

fn matches_rule(
    rule: &PermissionRuleValue,
    request: &PermissionRequest,
    capability: &ResolvedCapability,
) -> bool {
    if !matches_rule_scope(rule, &request.tool_name, capability) {
        return false;
    }
    let Some(rule_content) = rule.rule_content.as_deref() else {
        return true;
    };
    let subjects = rule_subjects(&request.input, &request.tool_name);
    if subjects.is_empty() {
        return false;
    }
    subjects
        .iter()
        .any(|subject| matches_rule_content(subject, rule_content))
}

fn rule_subjects(input: &Value, tool_name: &str) -> Vec<String> {
    if let Some(subject) = input.as_str() {
        return vec![subject.to_string()];
    }
    let Some(record) = input.as_object() else {
        return Vec::new();
    };
    if tool_name == "WebFetch" {
        return record
            .get("url")
            .and_then(Value::as_str)
            .and_then(domain_rule_subject)
            .into_iter()
            .collect();
    }
    for key in [
        "command",
        "url",
        "file_path",
        "path",
        "pattern",
        "patch_text",
    ] {
        if let Some(value) = record.get(key).and_then(Value::as_str) {
            return vec![value.to_string()];
        }
    }
    Vec::new()
}

fn domain_rule_subject(url: &str) -> Option<String> {
    let trimmed = url.trim();
    let without_scheme = trimmed
        .split_once("://")
        .map(|(_, rest)| rest)
        .unwrap_or(trimmed);
    let authority = without_scheme
        .split(['/', '?', '#'])
        .next()
        .unwrap_or(without_scheme);
    let host_port = authority.rsplit('@').next().unwrap_or(authority);
    let hostname = host_port.split(':').next().unwrap_or(host_port);
    let hostname = hostname.trim_end_matches('.').to_ascii_lowercase();
    if hostname.is_empty() {
        None
    } else {
        Some(format!("domain:{hostname}"))
    }
}

/// Upstream `wildcardToRegExp` + `matchesRuleContent`.
fn matches_rule_content(subject: &str, rule_content: &str) -> bool {
    if let Some(prefix) = rule_content.strip_suffix(":*") {
        return subject == prefix
            || subject.starts_with(&format!("{prefix} "))
            || subject.starts_with(&format!("{prefix}\t"));
    }
    if rule_content.contains('*') {
        return wildcard_matches(rule_content, subject);
    }
    subject == rule_content
}

/// Anchored glob semantics equivalent to `^escaped$` built by splitting on `*`.
pub fn wildcard_matches(pattern: &str, text: &str) -> bool {
    let parts: Vec<&str> = pattern.split('*').collect();
    if parts.len() == 1 {
        return pattern == text;
    }
    let starts_with_star = pattern.starts_with('*');
    let ends_with_star = pattern.ends_with('*');
    let mut remaining = text;
    for (index, part) in parts.iter().enumerate() {
        if part.is_empty() {
            continue;
        }
        if index == 0 && !starts_with_star {
            let Some(rest) = remaining.strip_prefix(part) else {
                return false;
            };
            remaining = rest;
            continue;
        }
        if index == parts.len() - 1 && !ends_with_star {
            return remaining.ends_with(part);
        }
        let Some(position) = remaining.find(part) else {
            return false;
        };
        remaining = &remaining[position + part.len()..];
    }
    ends_with_star || remaining.is_empty()
}

fn apply_permission_updates(ruleset: &mut PermissionRuleset, updates: &[PermissionUpdate]) {
    for update in updates {
        let PermissionUpdate::AddRules { behavior, rules } = update;
        let target = match behavior {
            PermissionRuleBehavior::Allow => ruleset.allow.get_or_insert_with(Vec::new),
            PermissionRuleBehavior::Deny => ruleset.deny.get_or_insert_with(Vec::new),
            PermissionRuleBehavior::Ask => ruleset.ask.get_or_insert_with(Vec::new),
        };
        for rule in rules {
            if !target.contains(rule) {
                target.push(rule.clone());
            }
        }
    }
}

/// Production approval gate: policy engine + broker port. Mirrors upstream
/// `PermissionService` with an injectable `PermissionBroker`.
pub struct PermissionService {
    engine: PermissionEngine,
    broker: std::sync::Arc<dyn PermissionBroker>,
    project_rules: Option<PermissionRuleset>,
    timeout_ms: Option<u64>,
}

impl PermissionService {
    pub fn new(config: PermissionConfig, broker: std::sync::Arc<dyn PermissionBroker>) -> Self {
        Self {
            engine: PermissionEngine::new(config),
            broker,
            project_rules: None,
            timeout_ms: None,
        }
    }

    /// No permission client configured: allows policy-allowed tools, denies
    /// asks via upstream `DenyPermissionBroker`.
    pub fn deny_all() -> Self {
        Self::new(
            PermissionConfig::default(),
            std::sync::Arc::new(DenyPermissionBroker),
        )
    }

    pub fn with_project_rules(mut self, rules: Option<PermissionRuleset>) -> Self {
        self.project_rules = rules;
        self
    }

    pub fn with_timeout_ms(mut self, timeout_ms: Option<u64>) -> Self {
        self.timeout_ms = timeout_ms;
        self
    }

    pub fn engine(&self) -> &PermissionEngine {
        &self.engine
    }

    pub fn grant_session_permission(&self, updates: &[PermissionUpdate]) {
        self.engine.grant_session_permission(updates);
    }
}

impl ApprovalGate for PermissionService {
    fn check_permission(&self, request: &PermissionRequest) -> PermissionCheck {
        self.engine
            .check_permission(request, self.project_rules.as_ref())
    }

    fn request_permission<'a>(
        &'a self,
        request: PermissionRequest,
    ) -> BoxFuture<'a, Result<PermissionResult, CoreError>> {
        Box::pin(async move {
            let check = self.check_permission(&request);
            match check.decision {
                PermissionBehavior::Allow => Ok(PermissionResult {
                    decision: PermissionDecision::Allow,
                    reason: check.reason,
                    modified_input: None,
                    permission_updates: Vec::new(),
                    session_permission_updates: Vec::new(),
                    approval_mode: check.approval_mode,
                    resolved_at: Utc::now(),
                }),
                PermissionBehavior::Deny => Ok(PermissionResult {
                    decision: PermissionDecision::Deny,
                    reason: check.reason,
                    modified_input: None,
                    permission_updates: Vec::new(),
                    session_permission_updates: Vec::new(),
                    approval_mode: None,
                    resolved_at: Utc::now(),
                }),
                PermissionBehavior::Ask => {
                    let broker_request = PermissionBrokerRequest {
                        approval_mode: check.approval_mode,
                        request_id: request.request_id.clone(),
                        session_id: request.session_id.clone(),
                        turn_id: request.turn_id.clone(),
                        trace_id: request.trace_id.clone(),
                        tool_call_id: request.tool_call_id.clone(),
                        tool_name: request.tool_name.clone(),
                        input: request.input.clone(),
                        mode: request.mode,
                        rule_id: check.rule_id.clone(),
                        reason: check.reason.clone().unwrap_or_else(|| {
                            format!("Tool {} requires approval", request.tool_name)
                        }),
                        risk_level: check.risk_level,
                        side_effect_scope: check.side_effect_scope,
                        suggested_permission_updates: None,
                        options_policy: check.options_policy,
                        requested_at: request.requested_at,
                    };
                    let result = match self.timeout_ms {
                        Some(timeout_ms) => {
                            match tokio::time::timeout(
                                Duration::from_millis(timeout_ms),
                                self.broker.request_permission(broker_request),
                            )
                            .await
                            {
                                Ok(result) => result?,
                                Err(_) => {
                                    return Err(CoreError::new(
                                        CoreErrorType::PermissionTimeout,
                                        "Permission request timed out",
                                    )
                                    .with_recoverable(true))
                                }
                            }
                        }
                        None => self.broker.request_permission(broker_request).await?,
                    };
                    if !result.session_permission_updates.is_empty() {
                        self.engine
                            .grant_session_permission(&result.session_permission_updates);
                    }
                    Ok(PermissionResult {
                        decision: result.decision,
                        reason: result.reason,
                        modified_input: result.modified_input,
                        permission_updates: result.permission_updates,
                        session_permission_updates: result.session_permission_updates,
                        approval_mode: result.approval_mode.or(check.approval_mode),
                        resolved_at: result.resolved_at.unwrap_or_else(Utc::now),
                    })
                }
            }
        })
    }
}

/// JSON helper used by tests and event payloads.
pub fn permission_capability_from_tool(contract: &ModelToolContract) -> PermissionCapability {
    PermissionCapability::from_tool_contract(contract)
}

/// Compact diagnostic for a denied request.
pub fn permission_denied_payload(request: &PermissionRequest, reason: &str) -> Value {
    json!({
        "toolCallId": request.tool_call_id,
        "toolName": request.tool_name,
        "reason": reason,
        "inputSummary": request.input,
    })
}
