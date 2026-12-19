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
use witcode_mcp_runtime::McpToolBridge;
use witcode_tools::{
    CollaborationMode as ToolsCollaborationMode, DenyPermissionBroker, PermissionBroker,
    PermissionConfig, PermissionRuleBehavior as ToolsPermissionRuleBehavior, PermissionService,
    PermissionUpdate as ToolsPermissionUpdate, RiskLevel as ToolsRiskLevel, RuntimeScope,
    SessionModePort, SessionStorePort, SideEffectScope as ToolsSideEffectScope,
    ToolPermissionAskOptions, ToolPermissionPatternSource as ToolsToolPermissionPatternSource,
    ToolPermissionSpec as ToolsToolPermissionSpec, ToolPorts, ToolRegistry, ToolRegistryContract,
};

use crate::agent::app_tools::{app_tool_contract, HostAppToolsRuntime};
use crate::agent::ports::HostBrowserRouteContext;
use crate::agent::{approval::ToolsApprovalGate, tool_adapter::ToolsAdapter};

/// Per-turn tool allowlist/denylist applied to model-visible contracts, tool
/// execution and the approval gate.
///
/// `allowed_tools == None` means unrestricted by allowlist. `Some(list)`
/// allows only those tool names (case-insensitive; `*` means all). Any entry
/// in `disallowed_tools` wins over the allowlist; `*` denies every tool.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ToolScope {
    pub allowed_tools: Option<Vec<String>>,
    pub disallowed_tools: Vec<String>,
}

impl ToolScope {
    /// Unrestricted scope (no allowlist, no denylist).
    pub fn unrestricted() -> Self {
        Self::default()
    }

    /// Builds a normalized scope from raw allow/disallow lists.
    pub fn from_lists(allowed: Option<&[String]>, disallowed: &[String]) -> Self {
        let allowed_tools = normalize_allowed_scope(allowed);
        Self {
            allowed_tools,
            disallowed_tools: normalize_scope_entries(disallowed),
        }
    }

    /// Computes the tool scope for a subagent: the child definition's
    /// allowlist/disallowlist (missing or `*` = all tools), minus the depth
    /// guard (subagents at or below `max_depth` lose `Agent`/`Task`), then
    /// intersected with the parent's active scope (`父 ∩ 子`).
    pub fn for_subagent(
        definition_tools: Option<&[String]>,
        definition_disallowed_tools: &[String],
        parent_scope: &ToolScope,
        depth: u32,
        max_depth: u32,
    ) -> Self {
        let allowed_tools = normalize_allowed_scope(definition_tools);
        let mut disallowed_tools = normalize_scope_entries(definition_disallowed_tools);
        if depth >= max_depth {
            for denied in ["Agent", "Task"] {
                if !disallowed_tools
                    .iter()
                    .any(|entry| entry.eq_ignore_ascii_case(denied))
                {
                    disallowed_tools.push(denied.to_string());
                }
            }
        }
        ToolScope {
            allowed_tools,
            disallowed_tools,
        }
        .intersect(parent_scope)
    }

    /// Intersects two scopes: allowlists intersect (one `None` yields the
    /// other), denylists union.
    pub fn intersect(&self, other: &ToolScope) -> Self {
        let allowed_tools = match (&self.allowed_tools, &other.allowed_tools) {
            (Some(left), Some(right)) => Some(
                left.iter()
                    .filter(|name| {
                        right
                            .iter()
                            .any(|candidate| candidate.eq_ignore_ascii_case(name))
                    })
                    .cloned()
                    .collect(),
            ),
            (Some(left), None) => Some(left.clone()),
            (None, Some(right)) => Some(right.clone()),
            (None, None) => None,
        };
        let mut disallowed_tools = self.disallowed_tools.clone();
        for entry in &other.disallowed_tools {
            if !disallowed_tools
                .iter()
                .any(|existing| existing.eq_ignore_ascii_case(entry))
            {
                disallowed_tools.push(entry.clone());
            }
        }
        Self {
            allowed_tools,
            disallowed_tools,
        }
    }

    /// True when `tool_name` is allowed by this scope.
    pub fn allows(&self, tool_name: &str) -> bool {
        let name = tool_name.trim();
        if self
            .disallowed_tools
            .iter()
            .any(|entry| entry == "*" || entry.eq_ignore_ascii_case(name))
        {
            return false;
        }
        match &self.allowed_tools {
            None => true,
            Some(allowed) => allowed
                .iter()
                .any(|entry| entry == "*" || entry.eq_ignore_ascii_case(name)),
        }
    }

    /// True when this scope restricts any tool name.
    pub fn is_restricted(&self) -> bool {
        self.allowed_tools.is_some() || !self.disallowed_tools.is_empty()
    }
}

fn normalize_allowed_scope(allowed: Option<&[String]>) -> Option<Vec<String>> {
    let list = allowed?;
    let normalized = normalize_scope_entries(list);
    if normalized.iter().any(|entry| entry == "*") {
        None
    } else {
        Some(normalized)
    }
}

fn normalize_scope_entries(entries: &[String]) -> Vec<String> {
    let mut normalized: Vec<String> = Vec::new();
    for entry in entries {
        let trimmed = entry.trim();
        if trimmed.is_empty() {
            continue;
        }
        if normalized
            .iter()
            .any(|existing| existing.eq_ignore_ascii_case(trimmed))
        {
            continue;
        }
        normalized.push(trimmed.to_string());
    }
    normalized
}

/// Shared real `witcode-tools` backend used by [`ToolsAdapter`] and
/// [`ToolsApprovalGate`].
pub struct ToolsBackend {
    pub registry: Arc<ToolRegistry>,
    pub permission_service: Arc<Mutex<PermissionService>>,
    pub broker: Arc<dyn PermissionBroker>,
    pub permission_timeout_ms: Option<u64>,
    /// Host-injected service ports (for example the elicitation broker wired
    /// as `AskUserQuestionPort`). Cloned into every per-call `ToolContext`.
    pub tool_ports: ToolPorts,
    /// 绑定的实时 MCP bridge：本 turn 内新连接的服务器工具不经过启动时快照，
    /// 而是按需从 bridge 动态解析（审批仍走同一个 permission service/broker）。
    mcp_bridge: Option<McpToolBridge>,
    /// Per-turn session store port (`TodoRead`/`TodoWrite`/`GoalRead` and
    /// `ReadTopicResource`'s trusted input intent). `None` keeps the explicit
    /// "SessionStorePort is not configured" fail-closed error.
    session_store: Option<Arc<dyn SessionStorePort>>,
    /// Exposed App-Provided Tools (`app__<server>__<tool>`) runtime, when the
    /// host wired `plugin-ui-app-tools`.
    app_tools: Option<Arc<HostAppToolsRuntime>>,
    /// Per-turn session mode state (`EnterPlanMode` / `ExitPlanMode`).
    session_mode_port: Option<Arc<dyn SessionModePort>>,
    /// Installer-backed environment snapshot copied into every `ToolContext`.
    pub(crate) preinstalled_environment: Arc<witcode_shared::PreinstalledEnvironment>,
    /// Per-turn runtime fields copied into every `ToolContext`.
    pub(crate) runtime_scope: RuntimeScope,
    pub(crate) automation_id: Option<String>,
    pub(crate) automation_turn: bool,
    pub(crate) off_peak_turn: bool,
    /// Host-trusted browser routing identity copied into every per-call
    /// `ToolContext` (G8 Q5-1b). Defaults to all-`None`; never read from
    /// model tool input.
    pub(crate) browser_route: HostBrowserRouteContext,
    /// Per-turn tool scope: filters model-visible contracts, blocks execution
    /// of out-of-scope tools, and short-circuits the outer approval gate.
    pub(crate) tool_scope: ToolScope,
    /// When `true` (session `toolSearchMode` = `local`/`auto`), MCP contracts
    /// carrying `defer_loading == Some(true)` are withheld from the
    /// model-visible list and discovered through `ToolSearch` instead.
    pub(crate) defer_mcp_tools: bool,
    /// Session snapshot of `nativeSearchEnhancementsEnabled`, copied into
    /// every per-call `ToolContext` (`Grep` degrades to literal search when
    /// `false`).
    pub(crate) native_search_enhancements: bool,
}

impl ToolsBackend {
    /// Built-in tools with the default (fail-closed) permission configuration
    /// and deny-all broker. Use [`ToolsBackend::with_broker`] to supply a real
    /// or scripted broker.
    pub fn builtin() -> Self {
        Self::with_broker(Arc::new(DenyPermissionBroker))
    }

    /// Built-in tools with a custom permission broker (10s broker timeout).
    pub fn with_broker(broker: Arc<dyn PermissionBroker>) -> Self {
        Self::with_broker_and_timeout(broker, Some(10_000))
    }

    /// Built-in tools with a custom broker and explicit broker timeout.
    pub fn with_broker_and_timeout(
        broker: Arc<dyn PermissionBroker>,
        permission_timeout_ms: Option<u64>,
    ) -> Self {
        let mut registry = ToolRegistry::new();
        witcode_tools::register_builtin_tools(&mut registry);
        Self {
            registry: Arc::new(registry),
            permission_service: Arc::new(Mutex::new(PermissionService::new(
                PermissionConfig::default(),
            ))),
            broker,
            permission_timeout_ms,
            preinstalled_environment: Arc::new(witcode_shared::PreinstalledEnvironment::default()),
            tool_ports: ToolPorts::default(),
            mcp_bridge: None,
            session_store: None,
            app_tools: None,
            session_mode_port: None,
            runtime_scope: RuntimeScope::Main,
            automation_id: None,
            automation_turn: false,
            off_peak_turn: false,
            browser_route: HostBrowserRouteContext::default(),
            tool_scope: ToolScope::default(),
            defer_mcp_tools: false,
            native_search_enhancements: true,
        }
    }

    /// Attaches host service ports (elicitation broker, ...) to every tool
    /// execution.
    /// Injects the installer-backed environment snapshot into child processes.
    pub fn with_preinstalled_environment(
        mut self,
        environment: Arc<witcode_shared::PreinstalledEnvironment>,
    ) -> Self {
        self.preinstalled_environment = environment;
        self
    }

    pub fn with_tool_ports(mut self, ports: ToolPorts) -> Self {
        self.tool_ports = ports;
        self
    }

    /// Attaches the per-turn session store port to every tool execution.
    pub fn with_session_store(mut self, store: Arc<dyn SessionStorePort>) -> Self {
        self.session_store = Some(store);
        self
    }

    pub fn session_store(&self) -> Option<&Arc<dyn SessionStorePort>> {
        self.session_store.as_ref()
    }

    /// Attaches the exposed App-Provided Tools runtime (dynamic `app__*` tool
    /// contracts + execution through the mailbox state machine).
    pub fn with_app_tools(mut self, runtime: Arc<HostAppToolsRuntime>) -> Self {
        self.app_tools = Some(runtime);
        self
    }

    pub fn app_tools(&self) -> Option<&Arc<HostAppToolsRuntime>> {
        self.app_tools.as_ref()
    }

    /// Attaches the per-turn session mode port (`EnterPlanMode`/`ExitPlanMode`).
    pub fn with_session_mode_port(mut self, port: Arc<dyn SessionModePort>) -> Self {
        self.session_mode_port = Some(port);
        self
    }

    pub fn session_mode_port(&self) -> Option<&Arc<dyn SessionModePort>> {
        self.session_mode_port.as_ref()
    }

    /// Sets the runtime fields copied into every per-call `ToolContext`.
    pub fn with_turn_runtime(
        mut self,
        runtime_scope: RuntimeScope,
        automation_id: Option<String>,
        automation_turn: bool,
        off_peak_turn: bool,
    ) -> Self {
        self.runtime_scope = runtime_scope;
        self.automation_id = automation_id;
        self.automation_turn = automation_turn;
        self.off_peak_turn = off_peak_turn;
        self
    }

    /// Sets the host-trusted browser routing identity copied into every
    /// per-call `ToolContext` (G8 Q5-1b). The runtime builds this per turn
    /// from the normalized workspace key and host session/window bindings;
    /// model tool input is never consulted.
    pub fn with_browser_route(mut self, route: HostBrowserRouteContext) -> Self {
        self.browser_route = route;
        self
    }

    /// Browser routing identity attached to this backend.
    pub fn browser_route(&self) -> &HostBrowserRouteContext {
        &self.browser_route
    }

    /// Sets the per-turn tool scope applied to contracts, execution and the
    /// approval gate.
    pub fn with_tool_scope(mut self, tool_scope: ToolScope) -> Self {
        self.tool_scope = tool_scope;
        self
    }

    /// Tool scope attached to this backend.
    pub fn tool_scope(&self) -> &ToolScope {
        &self.tool_scope
    }

    /// Sets the session's tool-search mode (`local`/`auto` defer MCP tool
    /// contracts until `ToolSearch` returns their definitions).
    pub fn with_defer_mcp_tools(mut self, defer_mcp_tools: bool) -> Self {
        self.defer_mcp_tools = defer_mcp_tools;
        self
    }

    /// Sets the session snapshot of `nativeSearchEnhancementsEnabled`.
    pub fn with_native_search_enhancements(mut self, enabled: bool) -> Self {
        self.native_search_enhancements = enabled;
        self
    }

    /// Rebuilds the registry with the built-in tools plus every MCP tool the
    /// bridge currently exposes (`mcp__<server>__<tool>`). MCP specs keep
    /// `needs_approval = true` / `permission = "mcp"`, so calls continue to
    /// flow through the configured permission broker.
    ///
    /// The bridge itself is retained: tools from servers connected later in
    /// the same turn are resolved dynamically through [`ToolsBackend::mcp_tool_spec`]
    /// instead of being frozen out by the start-of-turn registry snapshot.
    pub fn with_mcp_bridge(mut self, bridge: &McpToolBridge) -> Self {
        let mut registry = ToolRegistry::new();
        witcode_tools::register_builtin_tools(&mut registry);
        bridge.register_tools(&mut registry);
        self.registry = Arc::new(registry);
        self.mcp_bridge = Some(bridge.clone());
        self
    }

    /// 实时解析一个模型可见的 MCP 工具规格（用于本 turn 内新连接的服务器）。
    ///
    /// 返回 `None` 表示：未绑定 MCP bridge、工具未连接/不可见，或静态注册表已包含它。
    pub fn mcp_tool_spec(&self, name: &str) -> Option<witcode_tools::ToolSpec> {
        let bridge = self.mcp_bridge.as_ref()?;
        let descriptor = bridge.runtime().find_tool(name)?;
        if !descriptor
            .visibility
            .contains(&witcode_mcp::McpAppsToolVisibility::Model)
        {
            return None;
        }
        Some(bridge.tool_spec_for(&descriptor))
    }

    /// 为一个动态 MCP 工具构造只含该工具的注册表；静态注册表已有该工具时返回 `None`。
    ///
    /// 执行器仍使用同一个 permission service / broker / approval handoff 路径。
    pub fn dynamic_tool_registry(&self, name: &str) -> Option<Arc<ToolRegistry>> {
        self.dynamic_tool_registry_for(name, "")
    }

    /// Session-aware dynamic tool resolution: static registry > live MCP
    /// bridge > exposed App-Provided Tools (`app__<server>__<tool>`). The
    /// returned single-tool registry still flows through the exact same
    /// permission service / broker / approval handoff pipeline.
    pub fn dynamic_tool_registry_for(
        &self,
        name: &str,
        session_id: &str,
    ) -> Option<Arc<ToolRegistry>> {
        if self.registry.get(name).is_some() {
            return None;
        }
        if let Some(spec) = self.mcp_tool_spec(name) {
            let mut registry = ToolRegistry::new();
            registry.register(Arc::new(spec));
            return Some(Arc::new(registry));
        }
        let runtime = self.app_tools.as_ref()?;
        let definition = runtime.backend().definition_for(session_id, name)?;
        let spec = crate::agent::app_tools::app_tool_spec(&definition, Arc::clone(runtime));
        let mut registry = ToolRegistry::new();
        registry.register(Arc::new(spec));
        Some(Arc::new(registry))
    }

    pub fn permission_service(&self) -> Arc<Mutex<PermissionService>> {
        self.permission_service.clone()
    }

    /// Convert the real registry's tool contracts into the agent runtime's
    /// `ModelToolContract` shape.
    ///
    /// 本 turn 内新连接的 MCP 工具不在启动时的 registry 快照里，因此额外合并
    /// bridge 的实时模型工具契约（按名称去重），模型下一步即可看到并调用。
    pub fn tool_contracts(&self) -> Vec<AgentModelToolContract> {
        self.tool_contracts_for("")
    }

    /// Session-aware tool contracts: static registry + live MCP bridge +
    /// exposed App-Provided Tools for `session_id`. Existing tools always win
    /// on name conflicts (upstream `replaceMcpAppProvidedTools`).
    pub fn tool_contracts_for(&self, session_id: &str) -> Vec<AgentModelToolContract> {
        let mut contracts: Vec<AgentModelToolContract> = self
            .registry
            .to_contracts()
            .iter()
            .map(contract_from_registry)
            .collect();
        if let Some(bridge) = &self.mcp_bridge {
            let mut names: std::collections::HashSet<String> = contracts
                .iter()
                .map(|contract| contract.name.clone())
                .collect();
            for contract in bridge.model_tool_contracts() {
                if names.insert(contract.name.clone()) {
                    contracts.push(contract);
                }
            }
        }
        if let Some(runtime) = &self.app_tools {
            let mut names: std::collections::HashSet<String> = contracts
                .iter()
                .map(|contract| contract.name.clone())
                .collect();
            for definition in runtime.backend().definitions_for(session_id) {
                if !names.insert(definition.model_name.clone()) {
                    continue;
                }
                let contract = app_tool_contract(&definition, Arc::clone(runtime));
                contracts.push(contract_from_registry(&contract));
            }
        }
        apply_deferred_tool_filter(&mut contracts, self.defer_mcp_tools);
        contracts.retain(|contract| self.tool_scope.allows(&contract.name));
        contracts
    }

    pub fn tool_adapter(
        self: &Arc<Self>,
        working_directory: impl Into<PathBuf>,
        workspace_root: impl Into<PathBuf>,
        session_id: impl Into<String>,
        mode: ToolsCollaborationMode,
    ) -> ToolsAdapter {
        ToolsAdapter::new(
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
    ) -> ToolsApprovalGate {
        ToolsApprovalGate::new(self.clone(), working_directory, workspace_root, mode)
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

/// Applies the session `toolSearchMode` to the model-visible tool contracts.
///
/// In `local`/`auto` mode MCP contracts that advertise
/// `defer_loading == Some(true)` are withheld; the model discovers them
/// through `ToolSearch`, which returns name/description/inputSchema. Execution
/// still resolves the tool through the live MCP bridge and the same
/// permission/approval pipeline, so this filter never widens authority.
/// `ToolSearch` itself has no `defer_loading` flag and therefore stays.
pub(crate) fn apply_deferred_tool_filter(
    contracts: &mut Vec<AgentModelToolContract>,
    defer_mcp_tools: bool,
) {
    if defer_mcp_tools {
        contracts.retain(|contract| contract.defer_loading != Some(true));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn contract(name: &str, defer_loading: Option<bool>) -> AgentModelToolContract {
        let mut contract = AgentModelToolContract::simple(
            name,
            "test contract",
            serde_json::json!({"type": "object"}),
        );
        contract.defer_loading = defer_loading;
        contract
    }

    #[test]
    fn tool_search_mode_off_keeps_every_contract() {
        let mut contracts = vec![
            contract("Read", None),
            contract("ToolSearch", None),
            contract("mcp__mock__deferred", Some(true)),
            contract("mcp__mock__eager", Some(false)),
        ];
        apply_deferred_tool_filter(&mut contracts, false);
        assert_eq!(contracts.len(), 4);
    }

    #[test]
    fn local_and_auto_modes_withhold_only_deferred_mcp_contracts() {
        let mut contracts = vec![
            contract("Read", None),
            contract("ToolSearch", None),
            contract("mcp__mock__deferred", Some(true)),
            contract("mcp__mock__eager", Some(false)),
        ];
        apply_deferred_tool_filter(&mut contracts, true);
        let names: Vec<&str> = contracts.iter().map(|item| item.name.as_str()).collect();
        assert_eq!(names, vec!["Read", "ToolSearch", "mcp__mock__eager"]);
    }

    #[test]
    fn tools_backend_defaults_keep_enhanced_search_and_no_deferral() {
        let backend = ToolsBackend::builtin();
        assert!(!backend.defer_mcp_tools);
        assert!(backend.native_search_enhancements);
        assert_eq!(
            backend.tool_contracts().len(),
            backend.registry.to_contracts().len()
        );
    }
}
