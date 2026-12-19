//! Tool specification (`ToolEntry`), handler trait and capability resolution.

use crate::error::{ToolError, ToolHandlerFailure};
use crate::permission::service::ToolPermissionRulePolicy;
use crate::tool::context::{
    ToolContext, ToolResolutionContext, ToolRuntimeContext, ToolValidationContext,
};
use crate::tool::executor::ToolModelContentBlock;
use crate::tool::types::ToolApprovalGate;
use crate::types::*;
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::sync::Arc;

/// Tool handler output plus optional structured model content blocks.
///
/// Handlers that only return JSON keep implementing `handle`; multimodal
/// handlers (for example `browser_screenshot`) override `handle_with_content`
/// to attach ordered model-facing blocks such as images.
#[derive(Debug, Clone)]
pub struct ToolHandlerOutput {
    pub output: Value,
    pub model_content_blocks: Vec<ToolModelContentBlock>,
}

impl ToolHandlerOutput {
    pub fn text(output: Value) -> Self {
        Self {
            output,
            model_content_blocks: Vec::new(),
        }
    }

    pub fn with_blocks(output: Value, model_content_blocks: Vec<ToolModelContentBlock>) -> Self {
        Self {
            output,
            model_content_blocks,
        }
    }
}

#[async_trait]
pub trait ToolHandler: Send + Sync {
    async fn handle(&self, input: Value, context: &ToolContext) -> Result<Value, ToolError>;

    /// Execute the handler and return optional structured model content blocks
    /// (e.g. images) alongside the JSON output. Defaults to text-only `handle`.
    async fn handle_with_content(
        &self,
        input: Value,
        context: &ToolContext,
    ) -> Result<ToolHandlerOutput, ToolError> {
        let output = self.handle(input, context).await?;
        Ok(ToolHandlerOutput::text(output))
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolCancellationPolicy {
    pub supported: bool,
    pub cleanup: String,
    pub user_visible_message: String,
}

impl Default for ToolCancellationPolicy {
    fn default() -> Self {
        Self {
            supported: true,
            cleanup: "none".to_string(),
            user_visible_message: "Tool was cancelled".to_string(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum ToolTimeoutPolicy {
    None,
    Timed {
        default_ms: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        max_ms: Option<u64>,
        allow_call_override: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cleanup_grace_ms: Option<u64>,
    },
}

impl ToolTimeoutPolicy {
    pub fn timed(default_ms: u64) -> Self {
        Self::Timed {
            default_ms,
            max_ms: None,
            allow_call_override: false,
            cleanup_grace_ms: None,
        }
    }

    pub fn default_ms(&self, fallback: u64) -> u64 {
        match self {
            Self::None => fallback,
            Self::Timed { default_ms, .. } => *default_ms,
        }
    }

    pub fn max_ms(&self, fallback: u64) -> u64 {
        match self {
            Self::None => fallback,
            Self::Timed {
                default_ms, max_ms, ..
            } => max_ms.unwrap_or(*default_ms),
        }
    }
}

pub type ValidateInputFn =
    Arc<dyn Fn(&Value, &ToolValidationContext) -> Result<(), ToolHandlerFailure> + Send + Sync>;
pub type ResolveInputFn =
    Arc<dyn Fn(Value, &ToolResolutionContext) -> Result<Value, ToolHandlerFailure> + Send + Sync>;
pub type PrepareApprovalFn = Arc<dyn Fn(&Value) -> ToolApprovalGate + Send + Sync>;
pub type ResolvePermissionCapabilityFn = Arc<
    dyn Fn(&Value, &ToolRuntimeContext) -> Option<ToolRuntimePermissionCapability> + Send + Sync,
>;
pub type ResolvePermissionRulePolicyFn = Arc<
    dyn Fn(&Value, &ToolRuntimeContext) -> Option<Arc<dyn ToolPermissionRulePolicy>> + Send + Sync,
>;
pub type FormatModelContentFn = Arc<dyn Fn(&Value) -> String + Send + Sync>;

/// Registered tool specification. Upstream name: `ToolEntry`.
pub struct ToolSpec {
    pub metadata: ToolMetadata,
    pub capability: String,
    pub permission: Option<ToolPermissionSpec>,
    pub permission_capability_group: Option<PermissionCapabilityGroup>,
    pub aliases: Vec<String>,
    pub input_schema: Value,
    pub output_schema: Option<Value>,
    pub handler: Arc<dyn ToolHandler>,
    pub validate_input: Option<ValidateInputFn>,
    pub resolve_input: Option<ResolveInputFn>,
    pub prepare_approval: Option<PrepareApprovalFn>,
    pub resolve_permission_capability: Option<ResolvePermissionCapabilityFn>,
    pub resolve_permission_rule_policy: Option<ResolvePermissionRulePolicyFn>,
    pub format_model_content: Option<FormatModelContentFn>,
    pub timeout: ToolTimeoutPolicy,
    pub cancellation: ToolCancellationPolicy,
}

pub type ToolEntry = ToolSpec;

impl ToolSpec {
    pub fn new(
        metadata: ToolMetadata,
        capability: impl Into<String>,
        permission: ToolPermissionSpec,
        handler: Arc<dyn ToolHandler>,
        input_schema: Value,
    ) -> Self {
        Self {
            metadata,
            capability: capability.into(),
            permission: Some(permission),
            permission_capability_group: None,
            aliases: Vec::new(),
            input_schema,
            output_schema: None,
            handler,
            validate_input: None,
            resolve_input: None,
            prepare_approval: None,
            resolve_permission_capability: None,
            resolve_permission_rule_policy: None,
            format_model_content: None,
            timeout: ToolTimeoutPolicy::timed(30_000),
            cancellation: ToolCancellationPolicy::default(),
        }
    }

    /// Build the `PermissionToolCapability` for this entry and input, merging
    /// metadata + tool permission spec + runtime capability overrides.
    pub fn permission_capability(
        &self,
        input: &Value,
        runtime: &ToolRuntimeContext,
    ) -> PermissionToolCapability {
        let mut capability = PermissionToolCapability {
            user_approval_rule: None,
            allowed_in_plan_mode: self.metadata.allowed_in_plan_mode,
            always_ask: None,
            read_only: Some(self.metadata.read_only),
            destructive: Some(self.metadata.destructive),
            requires_user_interaction: self.metadata.requires_user_interaction,
            side_effect_scope: Some(self.metadata.side_effect_scope),
            risk_level: Some(self.metadata.risk_level),
            needs_approval: Some(self.metadata.needs_approval),
            permission_capability_group: self.permission_capability_group,
            permission: self.permission.clone(),
        };

        let Some(resolver) = &self.resolve_permission_capability else {
            return capability;
        };
        let Some(runtime_cap) = resolver(input, runtime) else {
            return capability;
        };

        if let Some(value) = runtime_cap.user_approval_rule {
            capability.user_approval_rule = Some(value);
        }
        if let Some(value) = runtime_cap.allowed_in_plan_mode {
            capability.allowed_in_plan_mode = Some(value);
        }
        if let Some(value) = runtime_cap.destructive {
            capability.destructive = Some(value);
        }
        if let Some(value) = runtime_cap.needs_approval {
            capability.needs_approval = Some(value);
        }
        if let Some(value) = runtime_cap.read_only {
            capability.read_only = Some(value);
        }
        if let Some(value) = runtime_cap.requires_user_interaction {
            capability.requires_user_interaction = Some(value);
        }
        if let Some(value) = runtime_cap.risk_level {
            capability.risk_level = Some(value);
        }
        if let Some(value) = runtime_cap.side_effect_scope {
            capability.side_effect_scope = Some(value);
        }
        if let Some(patch) = runtime_cap.permission {
            let mut spec = capability.permission.take().unwrap_or(ToolPermissionSpec {
                permission: String::new(),
                reason: String::new(),
                risk_level: capability.risk_level.unwrap_or(RiskLevel::Medium),
                side_effect_scope: capability
                    .side_effect_scope
                    .unwrap_or(SideEffectScope::Workspace),
                needs_approval: capability.needs_approval.unwrap_or(true),
                pattern_sources: Vec::new(),
                always_allow_pattern_sources: Vec::new(),
                deny_priority: DenyPriority::BeforeAsk,
                always_ask: None,
                ask_options: None,
                confirmation_handled_by_tool: None,
            });
            if let Some(value) = patch.needs_approval {
                spec.needs_approval = value;
            }
            if let Some(value) = patch.risk_level {
                spec.risk_level = value;
            }
            if let Some(value) = patch.side_effect_scope {
                spec.side_effect_scope = value;
            }
            if let Some(value) = patch.always_ask {
                spec.always_ask = Some(value);
            }
            if let Some(value) = patch.permission {
                spec.permission = value;
            }
            if let Some(value) = patch.reason {
                spec.reason = value;
            }
            if let Some(value) = patch.confirmation_handled_by_tool {
                spec.confirmation_handled_by_tool = Some(value);
            }
            capability.permission = Some(spec);
        }
        // Capability group is provenance, never overridable at runtime.
        capability.permission_capability_group = self.permission_capability_group;
        capability
    }

    pub fn model_description(&self) -> Option<String> {
        self.metadata.description.clone()
    }

    pub fn format_model_content(&self, output: &Value) -> Option<String> {
        self.format_model_content.as_ref().map(|f| f(output))
    }

    pub fn validate_input(
        &self,
        input: &Value,
        context: &ToolValidationContext,
    ) -> Result<(), ToolHandlerFailure> {
        match &self.validate_input {
            Some(f) => f(input, context),
            None => Ok(()),
        }
    }

    pub fn resolve_input(
        &self,
        input: Value,
        context: &ToolResolutionContext,
    ) -> Result<Value, ToolHandlerFailure> {
        match &self.resolve_input {
            Some(f) => f(input, context),
            None => Ok(input),
        }
    }

    pub fn resolve_rule_policy(
        &self,
        input: &Value,
        runtime: &ToolRuntimeContext,
    ) -> Option<Arc<dyn ToolPermissionRulePolicy>> {
        self.resolve_permission_rule_policy
            .as_ref()
            .and_then(|f| f(input, runtime))
    }

    pub fn gate_for(&self, input: &Value) -> ToolApprovalGate {
        match &self.prepare_approval {
            Some(f) => f(input),
            None => ToolApprovalGate::Ask { display: None },
        }
    }
}

/// Helper to wrap a typed handler closure for a tool.
pub struct FnTool<F>(pub F);

#[async_trait]
impl<F, Fut> ToolHandler for FnTool<F>
where
    F: Fn(Value, &ToolContext) -> Fut + Send + Sync + 'static,
    Fut: std::future::Future<Output = Result<Value, ToolError>> + Send,
{
    async fn handle(&self, input: Value, context: &ToolContext) -> Result<Value, ToolError> {
        (self.0)(input, context).await
    }
}
