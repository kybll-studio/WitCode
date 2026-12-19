//! Shared types ported from WitCode v4.2.0 contracts
//! (`contracts/src/interfaces/permission.port.ts`, `contracts/src/tools/contract.ts`,
//! `contracts/src/model/index.ts`, `contracts/src/interfaces/session.port.ts`).

use chrono::{DateTime, Utc};
use serde::de::{self, Visitor};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fmt;

// -----------------------------------------------
// Collaboration mode / risk / side effects
// -----------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum CollaborationMode {
    Plan,
    #[default]
    Build,
    Edit,
    Yolo,
    Guarded,
    Auto,
}

impl CollaborationMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Plan => "plan",
            Self::Build => "build",
            Self::Edit => "edit",
            Self::Yolo => "yolo",
            Self::Guarded => "guarded",
            Self::Auto => "auto",
        }
    }

    /// Auto mode is reserved but not implemented; unknown values fail closed.
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "plan" => Some(Self::Plan),
            "build" => Some(Self::Build),
            "edit" => Some(Self::Edit),
            "yolo" => Some(Self::Yolo),
            "guarded" => Some(Self::Guarded),
            "auto" => Some(Self::Auto),
            _ => None,
        }
    }
}

impl fmt::Display for CollaborationMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Parent guarded only tightens internally derived YOLO; explicit other modes keep policy.
pub fn inherit_permission_mode(
    parent: Option<CollaborationMode>,
    resolved: CollaborationMode,
) -> CollaborationMode {
    if parent == Some(CollaborationMode::Guarded) && resolved == CollaborationMode::Yolo {
        CollaborationMode::Guarded
    } else {
        resolved
    }
}

/// Strictness order: plan < build < edit < guarded < yolo (auto cannot be compared).
pub fn restrict_permission_mode(
    parent: CollaborationMode,
    child: CollaborationMode,
) -> CollaborationMode {
    fn rank(mode: CollaborationMode) -> Option<usize> {
        match mode {
            CollaborationMode::Plan => Some(0),
            CollaborationMode::Build => Some(1),
            CollaborationMode::Edit => Some(2),
            CollaborationMode::Guarded => Some(3),
            CollaborationMode::Yolo => Some(4),
            CollaborationMode::Auto => None,
        }
    }
    match (rank(parent), rank(child)) {
        (Some(p), Some(c)) if c < p => child,
        _ => parent,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RiskLevel {
    Low,
    Medium,
    High,
    Critical,
}

impl RiskLevel {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
            Self::Critical => "critical",
        }
    }
}

impl fmt::Display for RiskLevel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum SideEffectScope {
    None,
    Workspace,
    Git,
    Network,
    System,
    Session,
    UserInteraction,
}

impl SideEffectScope {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Workspace => "workspace",
            Self::Git => "git",
            Self::Network => "network",
            Self::System => "system",
            Self::Session => "session",
            Self::UserInteraction => "userInteraction",
        }
    }
}

// -----------------------------------------------
// Permission rule / ruleset / updates
// -----------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PermissionRuleBehavior {
    Allow,
    Ask,
    Deny,
}

impl PermissionRuleBehavior {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Allow => "allow",
            Self::Ask => "ask",
            Self::Deny => "deny",
        }
    }
}

/// Alias matching upstream naming.
pub type PermissionBehavior = PermissionRuleBehavior;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PermissionRuleValue {
    pub tool_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rule_content: Option<String>,
}

impl PermissionRuleValue {
    pub fn tool(tool_name: impl Into<String>) -> Self {
        Self {
            tool_name: tool_name.into(),
            rule_content: None,
        }
    }

    pub fn content(tool_name: impl Into<String>, rule_content: impl Into<String>) -> Self {
        Self {
            tool_name: tool_name.into(),
            rule_content: Some(rule_content.into()),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PermissionRulesetScope {
    Session,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PermissionRuleset {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<PermissionRulesetScope>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allow: Option<Vec<PermissionRuleValue>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deny: Option<Vec<PermissionRuleValue>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ask: Option<Vec<PermissionRuleValue>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<CollaborationMode>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

impl PermissionRuleset {
    pub fn empty() -> Self {
        Self {
            version: Some(1),
            ..Self::default()
        }
    }

    pub fn allow(rules: Vec<PermissionRuleValue>) -> Self {
        Self {
            version: Some(1),
            allow: Some(rules),
            ..Self::default()
        }
    }

    pub fn deny(rules: Vec<PermissionRuleValue>) -> Self {
        Self {
            version: Some(1),
            deny: Some(rules),
            ..Self::default()
        }
    }

    pub fn ask(rules: Vec<PermissionRuleValue>) -> Self {
        Self {
            version: Some(1),
            ask: Some(rules),
            ..Self::default()
        }
    }

    pub fn rules(&self, behavior: PermissionRuleBehavior) -> &[PermissionRuleValue] {
        let rules = match behavior {
            PermissionRuleBehavior::Allow => self.allow.as_ref(),
            PermissionRuleBehavior::Ask => self.ask.as_ref(),
            PermissionRuleBehavior::Deny => self.deny.as_ref(),
        };
        rules.map(Vec::as_slice).unwrap_or(&[])
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum PermissionUpdate {
    #[serde(rename = "addRules")]
    AddRules {
        behavior: PermissionRuleBehavior,
        rules: Vec<PermissionRuleValue>,
    },
}

impl fmt::Display for ApprovalMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UserOnce => f.write_str("user-once"),
        }
    }
}

impl PermissionUpdate {
    pub fn add_rules(behavior: PermissionRuleBehavior, rules: Vec<PermissionRuleValue>) -> Self {
        Self::AddRules { behavior, rules }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PermissionCapabilityGroup {
    OfficialCua,
}

impl PermissionCapabilityGroup {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::OfficialCua => "official_cua",
        }
    }
}

/// Reserved key used by certified Official CUA tools only; must never be inferred
/// from model-visible tool names.
pub const OFFICIAL_CUA_PERMISSION_RULE_TOOL_NAME: &str = "official_cua";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum PermissionOptionsPolicy {
    NoAlwaysAllow,
    SessionAlwaysAllow,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ApprovalMode {
    UserOnce,
}

/// Approval lifetime. `Once` == upstream `approvalMode: "user-once"`.
/// `Session` == in-memory session grants. `Project` == persisted project rules.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalScope {
    #[default]
    Once,
    Session,
    Project,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PermissionDecision {
    Allow,
    Deny,
    Modify,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PermissionBrokerReasonSource {
    PlanApprovalFeedback,
    WorkflowRefineFeedback,
}

// -----------------------------------------------
// Tool permission metadata
// -----------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ToolPermissionPatternSource {
    None,
    ToolName,
    Input,
    Path,
    Command,
    Network,
    Custom,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum DenyPriority {
    BeforeAsk,
    AfterStaticAllow,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AskAllowAlways {
    False,
    Session,
}

impl Serialize for AskAllowAlways {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::False => serializer.serialize_bool(false),
            Self::Session => serializer.serialize_str("session"),
        }
    }
}

impl<'de> Deserialize<'de> for AskAllowAlways {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct AskAllowAlwaysVisitor;
        impl Visitor<'_> for AskAllowAlwaysVisitor {
            type Value = AskAllowAlways;
            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("false or \"session\"")
            }
            fn visit_bool<E: de::Error>(self, value: bool) -> Result<Self::Value, E> {
                if value {
                    Err(E::custom("allowAlways only accepts false or \"session\""))
                } else {
                    Ok(AskAllowAlways::False)
                }
            }
            fn visit_str<E: de::Error>(self, value: &str) -> Result<Self::Value, E> {
                match value {
                    "session" => Ok(AskAllowAlways::Session),
                    "false" => Ok(AskAllowAlways::False),
                    _ => Err(E::custom("allowAlways only accepts false or \"session\"")),
                }
            }
        }
        deserializer.deserialize_any(AskAllowAlwaysVisitor)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolPermissionAskOptions {
    pub allow_always: AskAllowAlways,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolPermissionSpec {
    pub permission: String,
    pub reason: String,
    pub risk_level: RiskLevel,
    pub side_effect_scope: SideEffectScope,
    pub needs_approval: bool,
    #[serde(default)]
    pub pattern_sources: Vec<ToolPermissionPatternSource>,
    #[serde(default)]
    pub always_allow_pattern_sources: Vec<ToolPermissionPatternSource>,
    pub deny_priority: DenyPriority,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub always_ask: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ask_options: Option<ToolPermissionAskOptions>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub confirmation_handled_by_tool: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolMetadata {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    pub read_only: bool,
    pub destructive: bool,
    pub concurrent_safe: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub requires_user_interaction: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_output_bytes: Option<usize>,
    pub side_effect_scope: SideEffectScope,
    pub risk_level: RiskLevel,
    pub needs_approval: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub should_defer: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allowed_in_plan_mode: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_visible: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub search_hint: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop_turn_on_success: Option<bool>,
}

impl ToolMetadata {
    pub fn new(
        name: impl Into<String>,
        read_only: bool,
        destructive: bool,
        concurrent_safe: bool,
        side_effect_scope: SideEffectScope,
        risk_level: RiskLevel,
        needs_approval: bool,
    ) -> Self {
        Self {
            name: name.into(),
            description: None,
            read_only,
            destructive,
            concurrent_safe,
            requires_user_interaction: None,
            timeout_ms: None,
            max_output_bytes: None,
            side_effect_scope,
            risk_level,
            needs_approval,
            should_defer: None,
            allowed_in_plan_mode: None,
            provider_visible: None,
            search_hint: None,
            stop_turn_on_success: None,
        }
    }

    pub fn description(mut self, description: impl Into<String>) -> Self {
        self.description = Some(description.into());
        self
    }

    pub fn timeout_ms(mut self, timeout_ms: u64) -> Self {
        self.timeout_ms = Some(timeout_ms);
        self
    }

    pub fn max_output_bytes(mut self, max_output_bytes: usize) -> Self {
        self.max_output_bytes = Some(max_output_bytes);
        self
    }

    pub fn should_defer(mut self, should_defer: bool) -> Self {
        self.should_defer = Some(should_defer);
        self
    }

    pub fn requires_user_interaction(mut self, value: bool) -> Self {
        self.requires_user_interaction = Some(value);
        self
    }

    pub fn allowed_in_plan_mode(mut self, value: bool) -> Self {
        self.allowed_in_plan_mode = Some(value);
        self
    }

    pub fn stop_turn_on_success(mut self, value: bool) -> Self {
        self.stop_turn_on_success = Some(value);
        self
    }

    pub fn search_hint(mut self, search_hint: impl Into<String>) -> Self {
        self.search_hint = Some(search_hint.into());
        self
    }
}

/// Capability override resolved at runtime (e.g. Bash read-only command detection).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolRuntimePermissionCapability {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user_approval_rule: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allowed_in_plan_mode: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub destructive: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub needs_approval: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub read_only: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub requires_user_interaction: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub risk_level: Option<RiskLevel>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub side_effect_scope: Option<SideEffectScope>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub permission: Option<ToolPermissionCapabilityPatch>,
}

/// Partial permission override returned by runtime capability resolvers.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolPermissionCapabilityPatch {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub needs_approval: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub risk_level: Option<RiskLevel>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub side_effect_scope: Option<SideEffectScope>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub always_ask: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub permission: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub confirmation_handled_by_tool: Option<bool>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PermissionToolCapability {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user_approval_rule: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allowed_in_plan_mode: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub always_ask: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub read_only: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub destructive: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub requires_user_interaction: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub side_effect_scope: Option<SideEffectScope>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub risk_level: Option<RiskLevel>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub needs_approval: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub permission_capability_group: Option<PermissionCapabilityGroup>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub permission: Option<ToolPermissionSpec>,
}

#[derive(Debug, Clone)]
pub struct PermissionContext {
    pub tool_name: String,
    pub input: Value,
    pub risk_level: RiskLevel,
    pub mode: CollaborationMode,
    pub plan_enabled: Option<bool>,
    pub pre_plan_mode: Option<CollaborationMode>,
    pub working_directory: Option<std::path::PathBuf>,
}

impl PermissionContext {
    pub fn new(
        tool_name: impl Into<String>,
        input: Value,
        mode: CollaborationMode,
        risk_level: RiskLevel,
    ) -> Self {
        Self {
            tool_name: tool_name.into(),
            input,
            risk_level,
            mode,
            plan_enabled: None,
            pre_plan_mode: None,
            working_directory: None,
        }
    }

    pub fn plan_enabled(mut self, plan_enabled: bool) -> Self {
        self.plan_enabled = Some(plan_enabled);
        self
    }

    pub fn working_directory(mut self, working_directory: impl Into<std::path::PathBuf>) -> Self {
        self.working_directory = Some(working_directory.into());
        self
    }
}

fn is_false(value: &bool) -> bool {
    !*value
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PermissionDecisionResult {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approval_mode: Option<ApprovalMode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub options_policy: Option<PermissionOptionsPolicy>,
    pub decision: PermissionRuleBehavior,
    pub allowed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub modified_input: Option<Value>,
    pub escalated: bool,
    pub mode: CollaborationMode,
    pub rule_id: String,
    pub risk_level: RiskLevel,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub side_effect_scope: Option<SideEffectScope>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub always_ask: bool,
}

// -----------------------------------------------
// Permission broker protocol
// -----------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PermissionBrokerRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approval_mode: Option<ApprovalMode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approval_scope: Option<ApprovalScope>,
    /// Canonical hash of the normalized execution input this request approves.
    /// Responses carrying a mismatched hash are rejected (approve A, run B guard).
    pub args_hash: String,
    pub request_id: String,
    pub session_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_id: Option<String>,
    pub trace_id: String,
    pub tool_call_id: String,
    pub tool_name: String,
    pub input: Value,
    pub mode: CollaborationMode,
    pub rule_id: String,
    pub reason: String,
    pub risk_level: RiskLevel,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub side_effect_scope: Option<SideEffectScope>,
    #[serde(default)]
    pub suggested_permission_updates: Vec<PermissionUpdate>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub options_policy: Option<PermissionOptionsPolicy>,
    pub requested_at: DateTime<Utc>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin: Option<Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PermissionBrokerResult {
    pub decision: PermissionDecision,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preserve_reason_formatting: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason_source: Option<PermissionBrokerReasonSource>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub modified_input: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub args_hash: Option<String>,
    #[serde(default)]
    pub permission_updates: Vec<PermissionUpdate>,
    #[serde(default)]
    pub session_permission_updates: Vec<PermissionUpdate>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_adjustments: Option<BTreeMap<String, Value>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolved_at: Option<DateTime<Utc>>,
}

impl PermissionBrokerResult {
    pub fn allow() -> Self {
        Self {
            decision: PermissionDecision::Allow,
            reason: None,
            preserve_reason_formatting: None,
            reason_source: None,
            modified_input: None,
            args_hash: None,
            permission_updates: Vec::new(),
            session_permission_updates: Vec::new(),
            input_adjustments: None,
            resolved_at: Some(Utc::now()),
        }
    }

    pub fn deny(reason: impl Into<String>) -> Self {
        Self {
            decision: PermissionDecision::Deny,
            reason: Some(reason.into()),
            preserve_reason_formatting: None,
            reason_source: None,
            modified_input: None,
            args_hash: None,
            permission_updates: Vec::new(),
            session_permission_updates: Vec::new(),
            input_adjustments: None,
            resolved_at: Some(Utc::now()),
        }
    }
}

#[derive(Clone, Default)]
pub struct PermissionBrokerRequestOptions {
    /// Optional one-shot claim used when an answer carries commit side effects.
    pub claim_response: Option<std::sync::Arc<dyn Fn() -> bool + Send + Sync>>,
    pub signal: Option<crate::tool::cancel::CancelToken>,
    pub timeout_ms: Option<u64>,
}

// -----------------------------------------------
// Canonical args hash
// -----------------------------------------------

/// Canonicalize arbitrary JSON into a deterministic key-sorted value.
/// Object keys are ordered lexicographically (serde_json's map is a `BTreeMap`
/// without the `preserve_order` feature); arrays keep order; compact JSON is
/// hashed with SHA-256 and returned as lowercase hex.
pub fn canonicalize_approval_args(value: &Value) -> Value {
    match value {
        Value::Object(map) => {
            let mut sorted = serde_json::Map::new();
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            for key in keys {
                if let Some(entry) = map.get(key) {
                    sorted.insert(key.clone(), canonicalize_approval_args(entry));
                }
            }
            Value::Object(sorted)
        }
        Value::Array(items) => Value::Array(items.iter().map(canonicalize_approval_args).collect()),
        other => other.clone(),
    }
}

pub fn canonical_args_hash(value: &Value) -> String {
    let canonical = canonicalize_approval_args(value);
    let encoded = serde_json::to_vec(&canonical).unwrap_or_default();
    let mut hasher = Sha256::new();
    hasher.update(&encoded);
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(digest.len() * 2);
    for byte in digest.iter() {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{byte:02x}");
    }
    hex
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn canonical_args_hash_is_key_order_independent() {
        let a = serde_json::json!({"b": 1, "a": {"y": [1, 2], "x": "s"}});
        let b = serde_json::json!({"a": {"x": "s", "y": [1, 2]}, "b": 1});
        assert_eq!(canonical_args_hash(&a), canonical_args_hash(&b));
        assert_eq!(canonical_args_hash(&a).len(), 64);
    }

    #[test]
    fn canonical_args_hash_changes_with_values() {
        let a = serde_json::json!({"command": "ls"});
        let b = serde_json::json!({"command": "ls -la"});
        assert_ne!(canonical_args_hash(&a), canonical_args_hash(&b));
    }

    #[test]
    fn rule_value_uses_upstream_json_field_names() {
        let rule = PermissionRuleValue::content("Bash", "git status:*");
        let value = serde_json::to_value(&rule).unwrap();
        assert_eq!(value["toolName"], "Bash");
        assert_eq!(value["ruleContent"], "git status:*");
    }

    #[test]
    fn permission_update_wire_shape() {
        let update = PermissionUpdate::add_rules(
            PermissionRuleBehavior::Allow,
            vec![PermissionRuleValue::tool("Read")],
        );
        let value = serde_json::to_value(&update).unwrap();
        assert_eq!(value["type"], "addRules");
        assert_eq!(value["behavior"], "allow");
        assert_eq!(value["rules"][0]["toolName"], "Read");
    }

    #[test]
    fn side_effect_scope_wire_values() {
        let value = serde_json::to_value(SideEffectScope::UserInteraction).unwrap();
        assert_eq!(value, "userInteraction");
        assert_eq!(ApprovalMode::UserOnce.to_string(), "user-once");
        assert_eq!(
            serde_json::to_value(ApprovalMode::UserOnce).unwrap(),
            "user-once"
        );
    }

    #[test]
    fn mode_helpers_match_upstream() {
        assert_eq!(
            inherit_permission_mode(Some(CollaborationMode::Guarded), CollaborationMode::Yolo),
            CollaborationMode::Guarded
        );
        assert_eq!(
            inherit_permission_mode(Some(CollaborationMode::Yolo), CollaborationMode::Build),
            CollaborationMode::Build
        );
        assert_eq!(
            restrict_permission_mode(CollaborationMode::Guarded, CollaborationMode::Build),
            CollaborationMode::Build
        );
        assert_eq!(
            restrict_permission_mode(CollaborationMode::Build, CollaborationMode::Yolo),
            CollaborationMode::Build
        );
    }
}
