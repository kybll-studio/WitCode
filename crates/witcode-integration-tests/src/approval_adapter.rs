//! Adapter from `witcode-agent`'s `ApprovalGate` trait to the real
//! `witcode-tools::PermissionService` and `PermissionBroker`.
//!
//! The two crates duplicate the permission contracts (modes, risk levels,
//! side-effect scopes, rule behaviors and broker request/result types). This
//! adapter performs the conversion and preserves `witcode-tools` security
//! semantics: static policy comes from the real registry entry capability
//! (including dynamic Bash read-only capability), broker answers are validated
//! against the canonical `args_hash`, and `user-once` approvals never persist
//! or widen grants.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use witcode_agent::cancel::CancelToken;
use witcode_agent::error::CoreError;
use witcode_agent::permission::{
    ApprovalGate, PermissionCheck, PermissionDecision as AgentPermissionDecision,
    PermissionRequest, PermissionResult,
};
use witcode_agent::BoxFuture;
use witcode_tools::{
    build_default_permission_updates, canonical_args_hash, validate_broker_result,
    ApprovalMode as ToolsApprovalMode, ApprovalScope, CollaborationMode as ToolsCollaborationMode,
    PermissionBroker, PermissionBrokerRequest, PermissionBrokerRequestOptions,
    PermissionCapabilityGroup, PermissionContext, PermissionDecision as ToolsPermissionDecision,
    PermissionDecisionResult as ToolsPermissionDecisionResult,
    PermissionRuleBehavior as ToolsPermissionRuleBehavior, PermissionService,
    PermissionToolCapability, RiskLevel as ToolsRiskLevel, SideEffectScope as ToolsSideEffectScope,
    ToolRegistry, ToolRuntimeContext,
};

use crate::tool_adapter::map_tools_error;
use crate::tools_backend::ToolsBackend;
use crate::tools_backend::{
    convert_approval_mode, convert_behavior, convert_mode, convert_options_policy, convert_risk,
    convert_side_effect,
};

/// `ApprovalGate` implementation backed by the real `witcode-tools` permission
/// policy engine and broker.
pub struct ToolsApprovalGate {
    registry: Arc<ToolRegistry>,
    permission_service: Arc<Mutex<PermissionService>>,
    broker: Arc<dyn PermissionBroker>,
    working_directory: PathBuf,
    workspace_root: PathBuf,
    permission_timeout_ms: Option<u64>,
}

impl ToolsApprovalGate {
    pub fn new(
        backend: Arc<ToolsBackend>,
        working_directory: impl Into<PathBuf>,
        workspace_root: impl Into<PathBuf>,
        _mode: ToolsCollaborationMode,
    ) -> Self {
        Self {
            registry: backend.registry.clone(),
            permission_service: backend.permission_service.clone(),
            broker: backend.broker.clone(),
            working_directory: working_directory.into(),
            workspace_root: workspace_root.into(),
            permission_timeout_ms: backend.permission_timeout_ms,
        }
    }

    fn runtime_context(&self, mode: ToolsCollaborationMode) -> ToolRuntimeContext {
        ToolRuntimeContext {
            mode,
            working_directory: Some(self.working_directory.clone()),
            workspace_root: Some(self.workspace_root.clone()),
            ..Default::default()
        }
    }

    fn evaluate(&self, request: &PermissionRequest) -> GateEvaluation {
        let mode = resolve_mode(request.mode);
        let runtime_context = self.runtime_context(mode);
        let (capability, rule_policy, capability_group) =
            match self.registry.get(&request.tool_name) {
                Some(entry) => {
                    let capability = entry.permission_capability(&request.input, &runtime_context);
                    let rule_policy = entry.resolve_rule_policy(&request.input, &runtime_context);
                    (capability, rule_policy, entry.permission_capability_group)
                }
                None => (fallback_capability(request), None, None),
            };
        let risk_level = capability.risk_level.unwrap_or(ToolsRiskLevel::Medium);
        let working_directory = request
            .working_directory
            .as_ref()
            .map(PathBuf::from)
            .unwrap_or_else(|| self.working_directory.clone());
        let mut context = PermissionContext::new(
            request.tool_name.clone(),
            request.input.clone(),
            mode,
            risk_level,
        );
        context.plan_enabled = request.plan_enabled;
        context.pre_plan_mode = request.pre_plan_mode.map(resolve_mode);
        context.working_directory = Some(working_directory);
        let check = {
            let service = self
                .permission_service
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            service.check_permission(&context, Some(&capability), None, rule_policy.as_deref())
        };
        GateEvaluation {
            check,
            capability,
            capability_group,
        }
    }

    async fn request_permission_inner(
        &self,
        request: PermissionRequest,
        cancel: Option<CancelToken>,
    ) -> Result<PermissionResult, CoreError> {
        if cancel
            .as_ref()
            .is_some_and(witcode_agent::cancel::CancelToken::is_cancelled)
        {
            return Err(CoreError::turn_cancelled());
        }
        let evaluation = self.evaluate(&request);
        match evaluation.check.decision {
            ToolsPermissionRuleBehavior::Allow => {
                return Ok(PermissionResult {
                    decision: AgentPermissionDecision::Allow,
                    reason: evaluation.check.reason.clone(),
                    modified_input: evaluation.check.modified_input.clone(),
                    permission_updates: Vec::new(),
                    session_permission_updates: Vec::new(),
                    approval_mode: evaluation.check.approval_mode.map(convert_approval_mode),
                    resolved_at: request.requested_at,
                });
            }
            ToolsPermissionRuleBehavior::Deny => {
                let reason = evaluation.check.reason.clone().unwrap_or_else(|| {
                    format!("Permission to use {} has been denied.", request.tool_name)
                });
                let mut result = PermissionResult::deny(reason);
                result.resolved_at = request.requested_at;
                return Ok(result);
            }
            ToolsPermissionRuleBehavior::Ask => {}
        }

        let once = evaluation.check.approval_mode == Some(ToolsApprovalMode::UserOnce);
        let mode = resolve_mode(request.mode);
        let suggested_permission_updates = if once {
            Vec::new()
        } else {
            build_default_permission_updates(
                &request.tool_name,
                &request.input,
                evaluation.capability_group,
            )
        };
        let broker_request = PermissionBrokerRequest {
            approval_mode: evaluation.check.approval_mode,
            approval_scope: Some(if once {
                ApprovalScope::Once
            } else {
                ApprovalScope::Project
            }),
            args_hash: canonical_args_hash(&request.input),
            request_id: request.request_id.clone(),
            session_id: request.session_id.clone(),
            turn_id: request.turn_id.clone(),
            trace_id: request.trace_id.clone(),
            tool_call_id: request.tool_call_id.clone(),
            tool_name: request.tool_name.clone(),
            input: request.input.clone(),
            mode,
            rule_id: evaluation.check.rule_id.clone(),
            reason: evaluation
                .check
                .reason
                .clone()
                .unwrap_or_else(|| format!("Tool {} requires approval", request.tool_name)),
            risk_level: evaluation.check.risk_level,
            side_effect_scope: evaluation
                .check
                .side_effect_scope
                .or(evaluation.capability.side_effect_scope),
            suggested_permission_updates,
            options_policy: evaluation.check.options_policy,
            requested_at: request.requested_at,
            origin: None,
        };
        let (signal, _cancel_link) = match cancel {
            Some(cancel) => {
                let tools_cancel = witcode_tools::CancelToken::new();
                if cancel.is_cancelled() {
                    tools_cancel.cancel();
                }
                let link = ApprovalCancelLink::link(cancel, tools_cancel.clone());
                (Some(tools_cancel), Some(link))
            }
            None => (None, None),
        };
        let options = PermissionBrokerRequestOptions {
            claim_response: None,
            signal,
            timeout_ms: self.permission_timeout_ms,
        };
        let mut response = self
            .broker
            .request_permission(broker_request.clone(), options)
            .await
            .map_err(map_tools_error)?;
        validate_broker_result(&broker_request, &mut response).map_err(map_tools_error)?;
        if response.decision == ToolsPermissionDecision::Modify && response.modified_input.is_none()
        {
            return Err(CoreError::invalid_input(
                "Permission broker returned modify without modified input",
            ));
        }
        if response.decision != ToolsPermissionDecision::Deny
            && !response.session_permission_updates.is_empty()
        {
            let mut service = self
                .permission_service
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            service.grant_session_permission(&response.session_permission_updates);
        }
        Ok(PermissionResult {
            decision: convert_decision(response.decision),
            reason: response.reason,
            modified_input: response.modified_input,
            permission_updates: response
                .permission_updates
                .iter()
                .map(crate::tools_backend::convert_permission_update)
                .collect(),
            session_permission_updates: response
                .session_permission_updates
                .iter()
                .map(crate::tools_backend::convert_permission_update)
                .collect(),
            approval_mode: evaluation.check.approval_mode.map(convert_approval_mode),
            resolved_at: response.resolved_at.unwrap_or(request.requested_at),
        })
    }
}

impl ApprovalGate for ToolsApprovalGate {
    fn check_permission(&self, request: &PermissionRequest) -> PermissionCheck {
        let evaluation = self.evaluate(request);
        PermissionCheck {
            decision: convert_behavior(evaluation.check.decision),
            allowed: evaluation.check.allowed,
            reason: evaluation.check.reason.clone(),
            modified_input: evaluation.check.modified_input.clone(),
            escalated: evaluation.check.escalated,
            mode: request.mode,
            rule_id: evaluation.check.rule_id.clone(),
            risk_level: convert_risk(evaluation.check.risk_level),
            side_effect_scope: evaluation.check.side_effect_scope.map(convert_side_effect),
            always_ask: Some(evaluation.check.always_ask),
            approval_mode: evaluation.check.approval_mode.map(convert_approval_mode),
            options_policy: evaluation.check.options_policy.map(convert_options_policy),
        }
    }

    fn request_permission<'a>(
        &'a self,
        request: PermissionRequest,
    ) -> BoxFuture<'a, Result<PermissionResult, CoreError>> {
        Box::pin(async move { self.request_permission_inner(request, None).await })
    }

    fn request_permission_with_cancel<'a>(
        &'a self,
        request: PermissionRequest,
        cancel: CancelToken,
    ) -> BoxFuture<'a, Result<PermissionResult, CoreError>> {
        Box::pin(async move { self.request_permission_inner(request, Some(cancel)).await })
    }
}

/// Propagates the agent runtime's cancellation token into the `witcode-tools`
/// cancellation token used as the broker request's `signal`. Cancelling the
/// target on drop also covers callers that abandon the approval future instead
/// of dropping through a normal poll.
struct ApprovalCancelLink {
    handle: Option<tokio::task::JoinHandle<()>>,
    target: witcode_tools::CancelToken,
}

impl ApprovalCancelLink {
    fn link(from: CancelToken, to: witcode_tools::CancelToken) -> Self {
        let bridge_target = to.clone();
        let handle = tokio::spawn(async move {
            from.cancelled().await;
            bridge_target.cancel();
        });
        Self {
            handle: Some(handle),
            target: to,
        }
    }
}

impl Drop for ApprovalCancelLink {
    fn drop(&mut self) {
        if let Some(handle) = self.handle.take() {
            handle.abort();
        }
        self.target.cancel();
    }
}

struct GateEvaluation {
    check: ToolsPermissionDecisionResult,
    capability: PermissionToolCapability,
    capability_group: Option<PermissionCapabilityGroup>,
}

/// The agent runtime's configured mode and the tool-executor mode can differ;
/// prefer the request's mode when set (the agent runtime always fills it from
/// its own config), falling back to the adapter's configured mode.
fn resolve_mode(request_mode: witcode_agent::types::CollaborationMode) -> ToolsCollaborationMode {
    convert_mode(request_mode)
}

fn fallback_capability(request: &PermissionRequest) -> PermissionToolCapability {
    let capability = &request.capability;
    PermissionToolCapability {
        user_approval_rule: capability.user_approval_rule.clone(),
        allowed_in_plan_mode: capability.allowed_in_plan_mode,
        always_ask: capability.always_ask,
        read_only: capability.read_only,
        destructive: capability.destructive,
        requires_user_interaction: capability.requires_user_interaction,
        side_effect_scope: capability.side_effect_scope.map(agent_side_effect_to_tools),
        risk_level: capability.risk_level.map(agent_risk_to_tools),
        needs_approval: capability.needs_approval,
        permission_capability_group: None,
        permission: capability
            .permission
            .as_ref()
            .map(convert_agent_permission_spec),
    }
}

fn convert_agent_permission_spec(
    spec: &witcode_agent::types::ToolPermissionSpec,
) -> witcode_tools::ToolPermissionSpec {
    witcode_tools::ToolPermissionSpec {
        confirmation_handled_by_tool: spec.confirmation_handled_by_tool,
        permission: spec.permission.clone(),
        reason: spec.reason.clone(),
        risk_level: agent_risk_to_tools(spec.risk_level),
        side_effect_scope: agent_side_effect_to_tools(spec.side_effect_scope),
        needs_approval: spec.needs_approval,
        pattern_sources: spec
            .pattern_sources
            .iter()
            .copied()
            .map(convert_agent_pattern_source)
            .collect(),
        always_allow_pattern_sources: spec
            .always_allow_pattern_sources
            .clone()
            .unwrap_or_default()
            .into_iter()
            .map(convert_agent_pattern_source)
            .collect(),
        deny_priority: spec
            .deny_priority
            .map(convert_agent_deny_priority)
            .unwrap_or(witcode_tools::DenyPriority::BeforeAsk),
        always_ask: spec.always_ask,
        ask_options: spec
            .ask_options
            .as_ref()
            .and_then(|value| serde_json::from_value(value.clone()).ok()),
    }
}

fn convert_agent_pattern_source(
    source: witcode_agent::types::ToolPermissionPatternSource,
) -> witcode_tools::ToolPermissionPatternSource {
    match source {
        witcode_agent::types::ToolPermissionPatternSource::None => {
            witcode_tools::ToolPermissionPatternSource::None
        }
        witcode_agent::types::ToolPermissionPatternSource::ToolName => {
            witcode_tools::ToolPermissionPatternSource::ToolName
        }
        witcode_agent::types::ToolPermissionPatternSource::Input => {
            witcode_tools::ToolPermissionPatternSource::Input
        }
        witcode_agent::types::ToolPermissionPatternSource::Path => {
            witcode_tools::ToolPermissionPatternSource::Path
        }
        witcode_agent::types::ToolPermissionPatternSource::Command => {
            witcode_tools::ToolPermissionPatternSource::Command
        }
        witcode_agent::types::ToolPermissionPatternSource::Network => {
            witcode_tools::ToolPermissionPatternSource::Network
        }
        witcode_agent::types::ToolPermissionPatternSource::Custom => {
            witcode_tools::ToolPermissionPatternSource::Custom
        }
    }
}

fn convert_agent_deny_priority(
    priority: witcode_agent::types::ToolPermissionDenyPriority,
) -> witcode_tools::DenyPriority {
    match priority {
        witcode_agent::types::ToolPermissionDenyPriority::BeforeAsk => {
            witcode_tools::DenyPriority::BeforeAsk
        }
        witcode_agent::types::ToolPermissionDenyPriority::AfterStaticAllow => {
            witcode_tools::DenyPriority::AfterStaticAllow
        }
    }
}

fn convert_decision(decision: ToolsPermissionDecision) -> AgentPermissionDecision {
    match decision {
        ToolsPermissionDecision::Allow => AgentPermissionDecision::Allow,
        ToolsPermissionDecision::Deny => AgentPermissionDecision::Deny,
        ToolsPermissionDecision::Modify => AgentPermissionDecision::Modify,
    }
}

fn agent_risk_to_tools(risk: witcode_agent::types::RiskLevel) -> ToolsRiskLevel {
    match risk {
        witcode_agent::types::RiskLevel::Low => ToolsRiskLevel::Low,
        witcode_agent::types::RiskLevel::Medium => ToolsRiskLevel::Medium,
        witcode_agent::types::RiskLevel::High => ToolsRiskLevel::High,
        witcode_agent::types::RiskLevel::Critical => ToolsRiskLevel::Critical,
    }
}

fn agent_side_effect_to_tools(
    scope: witcode_agent::types::ToolSideEffectScope,
) -> ToolsSideEffectScope {
    match scope {
        witcode_agent::types::ToolSideEffectScope::None => ToolsSideEffectScope::None,
        witcode_agent::types::ToolSideEffectScope::Workspace => ToolsSideEffectScope::Workspace,
        witcode_agent::types::ToolSideEffectScope::Git => ToolsSideEffectScope::Git,
        witcode_agent::types::ToolSideEffectScope::Network => ToolsSideEffectScope::Network,
        witcode_agent::types::ToolSideEffectScope::System => ToolsSideEffectScope::System,
        witcode_agent::types::ToolSideEffectScope::Session => ToolsSideEffectScope::Session,
        witcode_agent::types::ToolSideEffectScope::UserInteraction => {
            ToolsSideEffectScope::UserInteraction
        }
    }
}
