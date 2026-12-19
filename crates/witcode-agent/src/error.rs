//! Core error types ported from WitCode v4.2.0 `contracts/src/errors` and the
//! error payload wire contract in `contracts/src/events/session.events.ts`.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::fmt;

/// Upstream `CoreErrorType` wire values (`snake_case`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CoreErrorType {
    // Session errors
    SessionNotFound,
    SessionAlreadyExists,
    SessionCorrupted,
    // Turn errors
    TurnNotFound,
    TurnInProgress,
    InvalidTurnPhase,
    TurnCancelled,
    // Model errors
    ModelError,
    ModelTimeout,
    ModelRateLimited,
    ModelContextExceeded,
    // Tool errors
    ToolNotFound,
    ToolExecutionFailed,
    ToolTimeout,
    ToolCancelled,
    ToolMaxCalls,
    InvalidInput,
    // Permission errors
    PermissionDenied,
    PermissionEscalation,
    PermissionTimeout,
    // State errors
    InvalidStateTransition,
    EventOutOfOrder,
    ProjectionCorrupted,
    // System errors
    StorageError,
    ConfigurationError,
    Cancelled,
    UnknownError,
}

impl CoreErrorType {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::SessionNotFound => "session_not_found",
            Self::SessionAlreadyExists => "session_already_exists",
            Self::SessionCorrupted => "session_corrupted",
            Self::TurnNotFound => "turn_not_found",
            Self::TurnInProgress => "turn_in_progress",
            Self::InvalidTurnPhase => "invalid_turn_phase",
            Self::TurnCancelled => "turn_cancelled",
            Self::ModelError => "model_error",
            Self::ModelTimeout => "model_timeout",
            Self::ModelRateLimited => "model_rate_limited",
            Self::ModelContextExceeded => "model_context_exceeded",
            Self::ToolNotFound => "tool_not_found",
            Self::ToolExecutionFailed => "tool_execution_failed",
            Self::ToolTimeout => "tool_timeout",
            Self::ToolCancelled => "tool_cancelled",
            Self::ToolMaxCalls => "tool_max_calls",
            Self::InvalidInput => "invalid_input",
            Self::PermissionDenied => "permission_denied",
            Self::PermissionEscalation => "permission_escalation",
            Self::PermissionTimeout => "permission_timeout",
            Self::InvalidStateTransition => "invalid_state_transition",
            Self::EventOutOfOrder => "event_out_of_order",
            Self::ProjectionCorrupted => "projection_corrupted",
            Self::StorageError => "storage_error",
            Self::ConfigurationError => "configuration_error",
            Self::Cancelled => "cancelled",
            Self::UnknownError => "unknown_error",
        }
    }

    /// Upstream `code` is the uppercase type string.
    pub fn code(self) -> String {
        self.as_str().to_uppercase()
    }
}

impl fmt::Display for CoreErrorType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Error attribution subset from `contracts/src/events/session.events.ts`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ErrorAttribution {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error_phase: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exception_kind: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provider_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model_id: Option<String>,
}

/// Wire payload used by `TurnError`, `ModelError` and tool error events.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ErrorPayload {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub underlying_error_message: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub underlying_error_detail: Option<String>,
    #[serde(rename = "type")]
    pub error_type: String,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub attribution: Option<ErrorAttribution>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub retryable: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stack: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
}

/// Core runtime error. Mirrors the fields of upstream `CoreError` without
/// carrying non-wire JS `Error` internals.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CoreError {
    #[serde(rename = "type")]
    pub error_type: CoreErrorType,
    pub code: String,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context: Option<Value>,
    pub recoverable: bool,
    pub retryable: bool,
    pub timestamp: DateTime<Utc>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub attribution: Option<ErrorAttribution>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cause: Option<String>,
}

impl CoreError {
    pub fn new(error_type: CoreErrorType, message: impl Into<String>) -> Self {
        Self {
            error_type,
            code: error_type.code(),
            message: message.into(),
            context: None,
            recoverable: false,
            retryable: false,
            timestamp: Utc::now(),
            attribution: None,
            cause: None,
        }
    }

    pub fn with_context(mut self, context: Value) -> Self {
        self.context = Some(context);
        self
    }

    pub fn with_recoverable(mut self, recoverable: bool) -> Self {
        self.recoverable = recoverable;
        self
    }

    pub fn with_retryable(mut self, retryable: bool) -> Self {
        self.retryable = retryable;
        self
    }

    pub fn with_attribution(mut self, attribution: ErrorAttribution) -> Self {
        self.attribution = Some(attribution);
        self
    }

    pub fn with_cause(mut self, cause: impl Into<String>) -> Self {
        self.cause = Some(cause.into());
        self
    }

    pub fn is_cancellation(&self) -> bool {
        matches!(
            self.error_type,
            CoreErrorType::TurnCancelled | CoreErrorType::Cancelled | CoreErrorType::ToolCancelled
        )
    }

    /// Convert into the event `ErrorPayload` wire shape.
    pub fn to_payload(&self) -> ErrorPayload {
        ErrorPayload {
            code: Some(self.code.clone()),
            detail: self.cause.clone(),
            underlying_error_message: None,
            underlying_error_detail: None,
            error_type: self.error_type.as_str().to_string(),
            message: self.message.clone(),
            attribution: self.attribution.clone(),
            retryable: Some(self.retryable),
            stack: None,
            data: self.context.clone(),
        }
    }

    // Specific factories mirrored from `contracts/src/errors/index.ts`.

    pub fn session_not_found(session_id: &str) -> Self {
        Self::new(
            CoreErrorType::SessionNotFound,
            format!("Session not found: {session_id}"),
        )
        .with_context(json!({ "sessionId": session_id }))
        .with_recoverable(true)
    }

    pub fn invalid_turn_phase(current: &str, expected: &[&str]) -> Self {
        Self::new(
            CoreErrorType::InvalidTurnPhase,
            format!("Invalid turn phase: {current}"),
        )
        .with_context(json!({ "current": current, "expected": expected }))
        .with_recoverable(true)
    }

    pub fn tool_not_found(tool_name: &str) -> Self {
        Self::new(
            CoreErrorType::ToolNotFound,
            format!("Tool not found: {tool_name}"),
        )
        .with_context(json!({ "toolName": tool_name }))
    }

    pub fn tool_execution_failed(tool_name: &str, cause: Option<&str>) -> Self {
        let mut err = Self::new(
            CoreErrorType::ToolExecutionFailed,
            format!("Tool execution failed: {tool_name}"),
        )
        .with_context(json!({ "toolName": tool_name }))
        .with_recoverable(true)
        .with_retryable(true);
        if let Some(cause) = cause {
            err = err.with_cause(cause);
        }
        err
    }

    pub fn permission_denied(tool_name: &str, reason: Option<&str>) -> Self {
        Self::new(
            CoreErrorType::PermissionDenied,
            format!("Permission denied: {tool_name}"),
        )
        .with_context(json!({ "toolName": tool_name, "reason": reason }))
        .with_recoverable(true)
    }

    pub fn turn_cancelled() -> Self {
        Self::new(CoreErrorType::TurnCancelled, "Turn was cancelled.")
            .with_recoverable(true)
            .with_retryable(false)
    }

    pub fn cancelled() -> Self {
        Self::new(CoreErrorType::Cancelled, "Operation was cancelled.")
            .with_recoverable(true)
            .with_retryable(false)
    }

    pub fn storage(message: impl Into<String>) -> Self {
        Self::new(CoreErrorType::StorageError, message).with_recoverable(true)
    }

    pub fn configuration(message: impl Into<String>) -> Self {
        Self::new(CoreErrorType::ConfigurationError, message)
    }

    pub fn invalid_input(message: impl Into<String>) -> Self {
        Self::new(CoreErrorType::InvalidInput, message)
    }

    pub fn model_error(message: impl Into<String>, retryable: bool) -> Self {
        Self::new(CoreErrorType::ModelError, message)
            .with_recoverable(true)
            .with_retryable(retryable)
    }

    pub fn unknown(message: impl Into<String>) -> Self {
        Self::new(CoreErrorType::UnknownError, message)
    }
}

impl fmt::Display for CoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.error_type, self.message)
    }
}

impl std::error::Error for CoreError {}

pub type CoreResult<T> = Result<T, CoreError>;

/// Convenience conversion for `serde_json` failures inside the runtime.
impl From<serde_json::Error> for CoreError {
    fn from(value: serde_json::Error) -> Self {
        CoreError::invalid_input(format!("JSON error: {value}"))
    }
}
