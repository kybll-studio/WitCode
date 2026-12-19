//! Shared wiring for real `witcode-tools` components plus conversions between
//! the duplicated `witcode-tools` and `witcode-agent` permission/model types.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use serde_json::Value;

use witcode_agent::permission::{
    PermissionApprovalMode as AgentApprovalMode, PermissionBehavior as AgentPermissionBehavior,
    PermissionOptionsPolicy as AgentPermissionOptionsPolicy,
    PermissionRuleBehavior as AgentPermissionRuleBehavior,
    PermissionUpdate as AgentPermissionUpdate,
};
use witcode_agent::types::{
    CollaborationMode as AgentCollaborationMode, ModelToolContract as AgentModelToolContract,
    RiskLevel as AgentRiskLevel, ToolPermissionDenyPriority as AgentToolPermissionDenyPriority,
    ToolPermissionPatternSource as AgentToolPermissionPatternSource,
    ToolPermissionSpec as AgentToolPermissionSpec, ToolSideEffectScope as AgentToolSideEffectScope,
};
use witcode_tools::{
    CollaborationMode as ToolsCollaborationMode, DenyPermissionBroker, PermissionBroker,
    PermissionConfig, PermissionRuleBehavior as ToolsPermissionRuleBehavior, PermissionService,
    PermissionUpdate as ToolsPermissionUpdate, RiskLevel as ToolsRiskLevel,
    SideEffectScope as ToolsSideEffectScope, ToolPermissionAskOptions,
    ToolPermissionPatternSource as ToolsToolPermissionPatternSource,
    ToolPermissionSpec as ToolsToolPermissionSpec, ToolRegistry, ToolRegistryContract,
};

/// Shared real `witcode-tools` backend used by [`crate::tool_adapter::ToolsAdapter`]
/// and [`crate::approval_adapter::ToolsApprovalGate`].
pub struct ToolsBackend {
    pub registry: Arc<ToolRegistry>,
    pub permission_service: Arc<Mutex<PermissionService>>,
    pub broker: Arc<dyn PermissionBroker>,
    pub permission_timeout_ms: Option<u64>,
}

impl ToolsBackend {
    /// Built-in tools with the default (fail-closed) permission configuration
    /// and deny-all broker. Use [`ToolsBackend::with_broker`] to supply a real
    /// or scripted broker.
    pub fn builtin() -> Self {
        Self::with_broker(Arc::new(DenyPermissionBroker))
    }

    /// Built-in tools with a custom permission broker.
    pub fn with_broker(broker: Arc<dyn PermissionBroker>) -> Self {
        let mut registry = ToolRegistry::new();
        witcode_tools::register_builtin_tools(&mut registry);
        Self {
            registry: Arc::new(registry),
            permission_service: Arc::new(Mutex::new(PermissionService::new(
                PermissionConfig::default(),
            ))),
            broker,
            permission_timeout_ms: Some(10_000),
        }
    }

    pub fn permission_service(&self) -> Arc<Mutex<PermissionService>> {
        self.permission_service.clone()
    }

    /// Convert the real registry's tool contracts into the agent runtime's
    /// `ModelToolContract` shape.
    pub fn tool_contracts(&self) -> Vec<AgentModelToolContract> {
        self.registry
            .to_contracts()
            .iter()
            .map(contract_from_registry)
            .collect()
    }

    pub fn tool_adapter(
        self: &Arc<Self>,
        working_directory: impl Into<PathBuf>,
        workspace_root: impl Into<PathBuf>,
        session_id: impl Into<String>,
        mode: ToolsCollaborationMode,
    ) -> crate::tool_adapter::ToolsAdapter {
        crate::tool_adapter::ToolsAdapter::new(
            self.clone(),
            working_directory,
            workspace_root,
            session_id,
            mode,
        )
    }

    pub fn approval_gate(
        self: &Arc<Self>,
        working_directory: impl Into<PathBuf>,
        workspace_root: impl Into<PathBuf>,
        mode: ToolsCollaborationMode,
    ) -> crate::approval_adapter::ToolsApprovalGate {
        crate::approval_adapter::ToolsApprovalGate::new(
            self.clone(),
            working_directory,
            workspace_root,
            mode,
        )
    }
}

/// Convert a `witcode_tools::ToolRegistryContract` to the agent runtime's model
/// tool contract.
///
/// The two structs are not identical: the registry contract uses non-optional
/// booleans while the agent contract uses `Option` flags and includes extra
/// provider-facing fields.
pub fn contract_from_registry(contract: &ToolRegistryContract) -> AgentModelToolContract {
    AgentModelToolContract {
        name: contract.name.clone(),
        description: contract.description.clone(),
        input_schema: contract.input_schema.clone(),
        output_schema: contract.output_schema.clone(),
        capability: contract.capability.clone(),
        execution_mode: None,
        provider_native: None,
        defer_loading: None,
        strict: None,
        read_only: Some(contract.read_only),
        destructive: Some(contract.destructive),
        concurrent_safe: Some(contract.concurrent_safe),
        requires_user_interaction: contract.requires_user_interaction,
        max_output_bytes: contract.max_output_bytes.map(|value| value as u64),
        timeout_ms: contract.timeout_ms,
        needs_approval: Some(contract.needs_approval),
        side_effect_scope: Some(convert_side_effect(contract.side_effect_scope)),
        permission: contract.permission.as_ref().map(convert_permission_spec),
    }
}

fn convert_permission_spec(spec: &ToolsToolPermissionSpec) -> AgentToolPermissionSpec {
    AgentToolPermissionSpec {
        confirmation_handled_by_tool: spec.confirmation_handled_by_tool,
        permission: spec.permission.clone(),
        reason: spec.reason.clone(),
        risk_level: convert_risk(spec.risk_level),
        side_effect_scope: convert_side_effect(spec.side_effect_scope),
        needs_approval: spec.needs_approval,
        pattern_sources: spec
            .pattern_sources
            .iter()
            .copied()
            .map(convert_pattern_source)
            .collect(),
        always_allow_pattern_sources: Some(
            spec.always_allow_pattern_sources
                .iter()
                .copied()
                .map(convert_pattern_source)
                .collect(),
        ),
        deny_priority: Some(convert_deny_priority(spec.deny_priority)),
        always_ask: spec.always_ask,
        ask_options: spec.ask_options.as_ref().map(ask_options_to_value),
    }
}

fn ask_options_to_value(options: &ToolPermissionAskOptions) -> Value {
    serde_json::to_value(options).unwrap_or(Value::Null)
}

fn convert_pattern_source(
    source: ToolsToolPermissionPatternSource,
) -> AgentToolPermissionPatternSource {
    match source {
        ToolsToolPermissionPatternSource::None => AgentToolPermissionPatternSource::None,
        ToolsToolPermissionPatternSource::ToolName => AgentToolPermissionPatternSource::ToolName,
        ToolsToolPermissionPatternSource::Input => AgentToolPermissionPatternSource::Input,
        ToolsToolPermissionPatternSource::Path => AgentToolPermissionPatternSource::Path,
        ToolsToolPermissionPatternSource::Command => AgentToolPermissionPatternSource::Command,
        ToolsToolPermissionPatternSource::Network => AgentToolPermissionPatternSource::Network,
        ToolsToolPermissionPatternSource::Custom => AgentToolPermissionPatternSource::Custom,
    }
}

fn convert_deny_priority(priority: witcode_tools::DenyPriority) -> AgentToolPermissionDenyPriority {
    match priority {
        witcode_tools::DenyPriority::BeforeAsk => AgentToolPermissionDenyPriority::BeforeAsk,
        witcode_tools::DenyPriority::AfterStaticAllow => {
            AgentToolPermissionDenyPriority::AfterStaticAllow
        }
    }
}

pub fn convert_mode(mode: AgentCollaborationMode) -> ToolsCollaborationMode {
    match mode {
        AgentCollaborationMode::Plan => ToolsCollaborationMode::Plan,
        AgentCollaborationMode::Build => ToolsCollaborationMode::Build,
        AgentCollaborationMode::Edit => ToolsCollaborationMode::Edit,
        AgentCollaborationMode::Yolo => ToolsCollaborationMode::Yolo,
        AgentCollaborationMode::Guarded => ToolsCollaborationMode::Guarded,
        AgentCollaborationMode::Auto => ToolsCollaborationMode::Auto,
    }
}

pub fn convert_risk(risk: ToolsRiskLevel) -> AgentRiskLevel {
    match risk {
        ToolsRiskLevel::Low => AgentRiskLevel::Low,
        ToolsRiskLevel::Medium => AgentRiskLevel::Medium,
        ToolsRiskLevel::High => AgentRiskLevel::High,
        ToolsRiskLevel::Critical => AgentRiskLevel::Critical,
    }
}

pub fn convert_side_effect(scope: ToolsSideEffectScope) -> AgentToolSideEffectScope {
    match scope {
        ToolsSideEffectScope::None => AgentToolSideEffectScope::None,
        ToolsSideEffectScope::Workspace => AgentToolSideEffectScope::Workspace,
        ToolsSideEffectScope::Git => AgentToolSideEffectScope::Git,
        ToolsSideEffectScope::Network => AgentToolSideEffectScope::Network,
        ToolsSideEffectScope::System => AgentToolSideEffectScope::System,
        ToolsSideEffectScope::Session => AgentToolSideEffectScope::Session,
        ToolsSideEffectScope::UserInteraction => AgentToolSideEffectScope::UserInteraction,
    }
}

pub fn convert_behavior(behavior: ToolsPermissionRuleBehavior) -> AgentPermissionBehavior {
    match behavior {
        ToolsPermissionRuleBehavior::Allow => AgentPermissionBehavior::Allow,
        ToolsPermissionRuleBehavior::Ask => AgentPermissionBehavior::Ask,
        ToolsPermissionRuleBehavior::Deny => AgentPermissionBehavior::Deny,
    }
}

pub fn convert_rule_behavior_to_agent(
    behavior: ToolsPermissionRuleBehavior,
) -> AgentPermissionRuleBehavior {
    match behavior {
        ToolsPermissionRuleBehavior::Allow => AgentPermissionRuleBehavior::Allow,
        ToolsPermissionRuleBehavior::Ask => AgentPermissionRuleBehavior::Ask,
        ToolsPermissionRuleBehavior::Deny => AgentPermissionRuleBehavior::Deny,
    }
}

pub fn convert_approval_mode(mode: witcode_tools::ApprovalMode) -> AgentApprovalMode {
    match mode {
        witcode_tools::ApprovalMode::UserOnce => AgentApprovalMode::UserOnce,
    }
}

pub fn convert_options_policy(
    policy: witcode_tools::PermissionOptionsPolicy,
) -> AgentPermissionOptionsPolicy {
    match policy {
        witcode_tools::PermissionOptionsPolicy::NoAlwaysAllow => {
            AgentPermissionOptionsPolicy::NoAlwaysAllow
        }
        witcode_tools::PermissionOptionsPolicy::SessionAlwaysAllow => {
            AgentPermissionOptionsPolicy::SessionAlwaysAllow
        }
    }
}

pub fn convert_permission_update(update: &ToolsPermissionUpdate) -> AgentPermissionUpdate {
    match update {
        ToolsPermissionUpdate::AddRules { behavior, rules } => AgentPermissionUpdate::AddRules {
            behavior: convert_rule_behavior_to_agent(*behavior),
            rules: rules
                .iter()
                .map(|rule| witcode_agent::permission::PermissionRuleValue {
                    tool_name: rule.tool_name.clone(),
                    rule_content: rule.rule_content.clone(),
                })
                .collect(),
        },
    }
}
