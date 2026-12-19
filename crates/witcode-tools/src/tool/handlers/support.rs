//! Shared helpers for building ToolSpecs for the extended built-in tool set.

use serde_json::Value;

use crate::error::{CoreError, CoreErrorType, ToolError, ToolHandlerFailure};
use crate::tool::spec::{ToolSpec, ToolTimeoutPolicy};
use crate::types::{
    AskAllowAlways, DenyPriority, RiskLevel, SideEffectScope, ToolPermissionAskOptions,
    ToolPermissionPatternSource, ToolPermissionSpec,
};

pub(crate) struct PermBuilder {
    spec: ToolPermissionSpec,
}

impl PermBuilder {
    pub(crate) fn new(permission: &str, reason: &str) -> Self {
        Self {
            spec: ToolPermissionSpec {
                permission: permission.to_string(),
                reason: reason.to_string(),
                risk_level: RiskLevel::Low,
                side_effect_scope: SideEffectScope::None,
                needs_approval: false,
                pattern_sources: Vec::new(),
                always_allow_pattern_sources: Vec::new(),
                deny_priority: DenyPriority::BeforeAsk,
                always_ask: None,
                ask_options: None,
                confirmation_handled_by_tool: None,
            },
        }
    }

    pub(crate) fn risk(mut self, risk: RiskLevel) -> Self {
        self.spec.risk_level = risk;
        self
    }

    pub(crate) fn scope(mut self, scope: SideEffectScope) -> Self {
        self.spec.side_effect_scope = scope;
        self
    }

    pub(crate) fn needs_approval(mut self, needs_approval: bool) -> Self {
        self.spec.needs_approval = needs_approval;
        self
    }

    pub(crate) fn patterns(mut self, sources: &[ToolPermissionPatternSource]) -> Self {
        self.spec.pattern_sources = sources.to_vec();
        self
    }

    pub(crate) fn allow_patterns(mut self, sources: &[ToolPermissionPatternSource]) -> Self {
        self.spec.always_allow_pattern_sources = sources.to_vec();
        self
    }

    pub(crate) fn always_ask(mut self, always_ask: bool) -> Self {
        self.spec.always_ask = Some(always_ask);
        self
    }

    pub(crate) fn ask_allow_always(mut self, allow_always: AskAllowAlways) -> Self {
        self.spec.ask_options = Some(ToolPermissionAskOptions { allow_always });
        self
    }

    pub(crate) fn confirmation_handled_by_tool(mut self, handled: bool) -> Self {
        self.spec.confirmation_handled_by_tool = Some(handled);
        self
    }

    pub(crate) fn build(self) -> ToolPermissionSpec {
        self.spec
    }
}

pub(crate) fn timed(default_ms: u64, max_ms: Option<u64>) -> ToolTimeoutPolicy {
    ToolTimeoutPolicy::Timed {
        default_ms,
        max_ms,
        allow_call_override: false,
        cleanup_grace_ms: None,
    }
}

pub(crate) fn with_timeout(mut spec: ToolSpec, default_ms: u64, max_ms: Option<u64>) -> ToolSpec {
    spec.timeout = timed(default_ms, max_ms);
    spec
}

pub(crate) fn configuration_error(message: impl Into<String>) -> ToolError {
    ToolError::Core(CoreError::new(
        CoreErrorType::ConfigurationError,
        message.into(),
    ))
}

pub(crate) fn configuration_error_code(code: &str, message: impl Into<String>) -> ToolError {
    ToolError::Core(CoreError::new(CoreErrorType::ConfigurationError, message.into()).code(code))
}

pub(crate) fn execution_error(code: &str, message: impl Into<String>) -> ToolError {
    ToolError::Core(CoreError::tool_execution(message.into()).code(code))
}

pub(crate) fn permission_denied(message: impl Into<String>) -> ToolError {
    ToolError::Core(
        CoreError::new(CoreErrorType::PermissionDenied, message.into())
            .recoverable(false)
            .retryable(false),
    )
}

pub(crate) fn handler_failure(code: i32, message: impl Into<String>) -> ToolError {
    ToolError::HandlerFailure(ToolHandlerFailure::new(i64::from(code), message))
}

/// Require an object input with no fields outside `allowed`.
pub(crate) fn check_allowed_fields(input: &Value, allowed: &[&str]) -> Result<(), String> {
    let Some(object) = input.as_object() else {
        return Err("Tool input must be an object".to_string());
    };
    for key in object.keys() {
        if !allowed.contains(&key.as_str()) {
            return Err(format!("Unknown input field: {key}"));
        }
    }
    Ok(())
}
