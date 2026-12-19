//! Core error types mirroring `packages/contracts/src/errors/index.ts` of WitCode v4.2.0.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::fmt;

/// Wire-compatible `CoreErrorType` values.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CoreErrorType {
    SessionNotFound,
    SessionAlreadyExists,
    SessionCorrupted,
    TurnNotFound,
    TurnInProgress,
    InvalidTurnPhase,
    TurnCancelled,
    ModelError,
    ModelTimeout,
    ModelRateLimited,
    ModelContextExceeded,
    ToolNotFound,
    ToolExecutionFailed,
    ToolTimeout,
    ToolCancelled,
    ToolMaxCalls,
    InvalidInput,
    PermissionDenied,
    PermissionEscalation,
    PermissionTimeout,
    InvalidStateTransition,
    EventOutOfOrder,
    ProjectionCorrupted,
    StorageError,
    ConfigurationError,
    Cancelled,
    UnknownError,
}

impl CoreErrorType {
    pub fn as_str(self) -> &'static str {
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
}

impl fmt::Display for CoreErrorType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Business failure returned by a tool handler (upstream `ToolHandlerFailure`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolHandlerFailure {
    pub result: bool,
    pub error_code: i64,
    pub message: String,
}

impl ToolHandlerFailure {
    pub fn new(error_code: i64, message: impl Into<String>) -> Self {
        Self {
            result: false,
            error_code,
            message: message.into(),
        }
    }
}

/// Normalized error returned by the permission layer, executor and tool handlers.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CoreError {
    #[serde(rename = "type")]
    pub error_type: CoreErrorType,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context: Option<Value>,
    pub recoverable: bool,
    pub retryable: bool,
    pub timestamp: DateTime<Utc>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_handler_failure: Option<ToolHandlerFailure>,
}

impl CoreError {
    pub fn new(error_type: CoreErrorType, message: impl Into<String>) -> Self {
        Self {
            error_type,
            code: None,
            message: message.into(),
            context: None,
            recoverable: false,
            retryable: false,
            timestamp: Utc::now(),
            tool_handler_failure: None,
        }
    }

    pub fn recoverable(mut self, recoverable: bool) -> Self {
        self.recoverable = recoverable;
        self
    }

    pub fn retryable(mut self, retryable: bool) -> Self {
        self.retryable = retryable;
        self
    }

    pub fn code(mut self, code: impl Into<String>) -> Self {
        self.code = Some(code.into());
        self
    }

    pub fn context(mut self, context: Value) -> Self {
        self.context = Some(context);
        self
    }

    pub fn configuration(message: impl Into<String>) -> Self {
        Self::new(CoreErrorType::ConfigurationError, message)
    }

    pub fn tool_execution(message: impl Into<String>) -> Self {
        Self::new(CoreErrorType::ToolExecutionFailed, message).recoverable(true)
    }

    pub fn permission_denied(message: impl Into<String>) -> Self {
        Self::new(CoreErrorType::PermissionDenied, message).recoverable(true)
    }

    pub fn invalid_state(message: impl Into<String>) -> Self {
        Self::new(CoreErrorType::InvalidStateTransition, message).recoverable(true)
    }

    pub fn cancelled(message: impl Into<String>) -> Self {
        Self::new(CoreErrorType::ToolCancelled, message).recoverable(true)
    }

    pub fn from_handler_failure(
        failure: ToolHandlerFailure,
        tool_name: &str,
        call_id: &str,
    ) -> Self {
        let message = failure.message.clone();
        let code = failure.error_code;
        Self::new(CoreErrorType::ToolExecutionFailed, message)
            .recoverable(true)
            .code(code.to_string())
            .context(serde_json::json!({
                "code": code,
                "toolHandlerFailure": failure,
                "toolCallId": call_id,
                "toolName": tool_name,
            }))
    }
}

impl fmt::Display for CoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.error_type, self.message)
    }
}

impl std::error::Error for CoreError {}

/// Error returned by a tool handler. Preserves the distinction between a
/// business failure (rendered with `<tool_use_error>` envelope) and a core error.
#[derive(Debug, Clone)]
pub enum ToolError {
    Core(CoreError),
    HandlerFailure(ToolHandlerFailure),
}

impl ToolError {
    pub fn handler_failure(error_code: i64, message: impl Into<String>) -> Self {
        Self::HandlerFailure(ToolHandlerFailure::new(error_code, message))
    }
}

impl From<CoreError> for ToolError {
    fn from(value: CoreError) -> Self {
        Self::Core(value)
    }
}

impl From<ToolHandlerFailure> for ToolError {
    fn from(value: ToolHandlerFailure) -> Self {
        Self::HandlerFailure(value)
    }
}

impl fmt::Display for ToolError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Core(error) => write!(f, "{error}"),
            Self::HandlerFailure(failure) => write!(f, "{}", failure.message),
        }
    }
}

impl std::error::Error for ToolError {}
