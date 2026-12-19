//! Structured errors shared by the supervisor, the JSON-RPC codec and the Node bootstrap.

use serde::{Deserialize, Serialize};

/// The vendor error codes (`ui/vendor/witcode/shared/src/extension-host/errors.ts`).
pub const EXTENSION_ERROR_CODES: [&str; 13] = [
    "not-declared",
    "invalid-input",
    "disposed",
    "host-unavailable",
    "internal",
    "not-granted",
    "incompatible",
    "forbidden",
    "unavailable",
    "conflict",
    "cancelled",
    "limit-exceeded",
    "timeout",
];

/// Error returned by the extension host protocol (vendor `ExtensionError`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExtensionError {
    pub code: String,
    pub message: String,
}

impl ExtensionError {
    pub fn new(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
        }
    }

    pub fn not_declared(message: impl Into<String>) -> Self {
        Self::new("not-declared", message)
    }

    pub fn invalid_input(message: impl Into<String>) -> Self {
        Self::new("invalid-input", message)
    }

    pub fn host_unavailable(message: impl Into<String>) -> Self {
        Self::new("host-unavailable", message)
    }

    pub fn internal(message: impl Into<String>) -> Self {
        Self::new("internal", message)
    }
}

impl std::fmt::Display for ExtensionError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{}: {}", self.code, self.message)
    }
}

impl std::error::Error for ExtensionError {}

/// Error carried in a JSON-RPC `error` object.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WireError {
    pub code: String,
    pub message: String,
}

impl WireError {
    pub fn new(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
        }
    }
}

impl From<ExtensionError> for WireError {
    fn from(error: ExtensionError) -> Self {
        Self::new(error.code, error.message)
    }
}

impl From<WireError> for ExtensionError {
    fn from(error: WireError) -> Self {
        Self::new(error.code, error.message)
    }
}

impl std::fmt::Display for WireError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{}: {}", self.code, self.message)
    }
}

impl std::error::Error for WireError {}

/// Error returned by supervisor operations.
#[derive(Debug, thiserror::Error)]
pub enum SupervisorError {
    #[error("configuration error: {0}")]
    Config(String),
    #[error("failed to start extension host: {0}")]
    Spawn(String),
    #[error("protocol error: {0}")]
    Protocol(String),
    #[error("{code}: {message}")]
    Rpc { code: String, message: String },
    #[error("extension host request `{method}` timed out after {timeout_ms} ms")]
    Timeout { method: String, timeout_ms: u64 },
    #[error("extension host is unavailable: {0}")]
    Unavailable(String),
    #[error("i/o error: {0}")]
    Io(#[from] std::io::Error),
}

impl SupervisorError {
    pub fn invalid_input(message: impl Into<String>) -> Self {
        Self::Rpc {
            code: "invalid-input".to_owned(),
            message: message.into(),
        }
    }

    pub fn host_unavailable(message: impl Into<String>) -> Self {
        Self::Unavailable(message.into())
    }

    pub fn rpc(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self::Rpc {
            code: code.into(),
            message: message.into(),
        }
    }

    /// Stable wire error code for hub adapters and logs.
    pub fn code(&self) -> &str {
        match self {
            Self::Rpc { code, .. } => code,
            Self::Timeout { .. } => "timeout",
            Self::Spawn(_) | Self::Unavailable(_) => "host-unavailable",
            Self::Protocol(_) | Self::Config(_) | Self::Io(_) => "internal",
        }
    }

    pub fn to_wire(&self) -> WireError {
        WireError::new(self.code(), self.to_string())
    }
}

impl From<WireError> for SupervisorError {
    fn from(error: WireError) -> Self {
        Self::Rpc {
            code: error.code,
            message: error.message,
        }
    }
}
