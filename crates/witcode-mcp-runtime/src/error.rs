//! Error types for the MCP runtime and tool-bridge layer.

use std::path::PathBuf;
use witcode_mcp::{FailureKind, McpError};

pub type McpRuntimeResult<T> = Result<T, McpRuntimeError>;

/// Errors surfaced by [`crate::McpRuntime`] and its bridges.
///
/// The runtime never converts a failure into a successful result: untrusted or
/// disabled servers, unknown tools, disconnected servers, exhausted deadlines
/// and cancelled calls all return an explicit error variant.
#[derive(Debug, Clone, thiserror::Error)]
pub enum McpRuntimeError {
    /// Invalid runtime/configuration input.
    #[error("MCP configuration error: {0}")]
    Config(String),

    /// A configuration file could not be read (excluding `NotFound`, which is
    /// treated as an absent optional config).
    #[error("failed to read MCP configuration file `{path}`: {message}")]
    ConfigFileRead { path: PathBuf, message: String },

    /// A configuration file exists but is not valid JSON / has an invalid shape.
    #[error("failed to parse MCP configuration file `{path}`: {message}")]
    ConfigFileParse { path: PathBuf, message: String },

    /// Underlying `witcode-mcp` client/transport error.
    #[error(transparent)]
    Mcp(#[from] McpError),

    /// The requested server is not registered with this runtime.
    #[error("MCP server not found: {0}")]
    ServerNotFound(String),

    /// The server exists but has no live connection.
    #[error("MCP server `{server}` is not connected ({status})")]
    ServerNotConnected { server: String, status: String },

    /// The server is configured with `enabled: false`.
    #[error("MCP server `{server}` is disabled")]
    ServerDisabled { server: String },

    /// The workspace-scoped server has not been trusted (or trust was revoked).
    #[error("MCP server `{server}` is not trusted: {reason}")]
    ServerUntrusted { server: String, reason: String },

    /// Explicit start/restart failed (connection refused, handshake error, ...).
    #[error("MCP server `{server}` failed to start: {message}")]
    ServerStartFailed {
        server: String,
        message: String,
        failure_kind: Option<FailureKind>,
    },

    /// The caller supplied a declaration digest that no longer matches the
    /// current workspace server declaration.
    #[error(
        "MCP server `{server}` declaration changed; review the current configuration before changing trust"
    )]
    TrustDeclarationChanged { server: String },

    /// No connected server exposes the qualified tool name.
    #[error("MCP tool not found: {0}")]
    ToolNotFound(String),

    /// The tool name does not use the `mcp__<server>__<tool>` contract format.
    #[error("invalid MCP tool name `{0}`: expected mcp__<server>__<tool>")]
    InvalidToolName(String),

    /// Tool arguments were not a JSON object or otherwise invalid.
    #[error("invalid arguments for MCP tool `{tool}`: {message}")]
    InvalidArguments { tool: String, message: String },

    /// A tool call exceeded its timeout.
    #[error("MCP tool `{tool}` timed out after {timeout_ms}ms")]
    Timeout { tool: String, timeout_ms: u64 },

    /// A tool call was cancelled through its cancellation token.
    #[error(
        "MCP tool `{tool}` was cancelled{}",
        .reason.as_ref().map(|reason| format!(": {reason}")).unwrap_or_default()
    )]
    Cancelled {
        tool: String,
        reason: Option<String>,
    },

    /// The runtime has been shut down.
    #[error("MCP runtime is shut down")]
    Closed,

    /// A lifecycle/operation failed for another reason.
    #[error("MCP operation `{operation}` failed: {message}")]
    OperationFailed { operation: String, message: String },

    /// The server/build does not support the requested MCP capability.
    #[error("unsupported MCP capability: {0}")]
    Unsupported(String),

    /// Unexpected internal failure (for example a panic in a spawned task).
    #[error("MCP runtime internal error: {0}")]
    Internal(String),
}

impl McpRuntimeError {
    /// Upstream-aligned failure classification when one is available.
    pub fn failure_kind(&self) -> Option<FailureKind> {
        match self {
            Self::Mcp(error) => Some(error.failure_kind()),
            Self::ServerNotConnected { .. } => Some(FailureKind::ConnectionFailed),
            Self::ServerUntrusted { .. } | Self::ServerDisabled { .. } => {
                Some(FailureKind::ConfigInvalid)
            }
            Self::ServerStartFailed { failure_kind, .. } => *failure_kind,
            Self::Timeout { .. } => Some(FailureKind::ConnectionTimeout),
            Self::Cancelled { .. } => Some(FailureKind::ConnectionFailed),
            Self::Unsupported(_) => Some(FailureKind::ProtocolError),
            Self::InvalidToolName(_) | Self::ToolNotFound(_) | Self::InvalidArguments { .. } => {
                Some(FailureKind::ProtocolError)
            }
            Self::TrustDeclarationChanged { .. } => Some(FailureKind::ConfigInvalid),
            Self::ServerNotFound(_) => Some(FailureKind::ServerNotFound),
            Self::Closed
            | Self::Config(_)
            | Self::ConfigFileRead { .. }
            | Self::ConfigFileParse { .. }
            | Self::OperationFailed { .. }
            | Self::Internal(_) => None,
        }
    }

    /// Upstream `connectionErrorCode` equivalent when available.
    pub fn error_code(&self) -> Option<String> {
        match self {
            Self::Mcp(error) => error.error_code(),
            Self::Timeout { .. } => Some("CONNECT_TIMEOUT".to_string()),
            _ => None,
        }
    }

    pub fn is_cancelled(&self) -> bool {
        matches!(self, Self::Cancelled { .. })
            || matches!(self, Self::Mcp(McpError::Cancelled { .. }))
    }

    pub fn is_timeout(&self) -> bool {
        matches!(self, Self::Timeout { .. }) || matches!(self, Self::Mcp(McpError::Timeout { .. }))
    }

    pub fn is_untrusted(&self) -> bool {
        matches!(self, Self::ServerUntrusted { .. })
    }

    pub fn is_disabled(&self) -> bool {
        matches!(self, Self::ServerDisabled { .. })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timeout_and_cancel_helpers() {
        let timeout = McpRuntimeError::Timeout {
            tool: "mcp__s__t".to_string(),
            timeout_ms: 50,
        };
        assert!(timeout.is_timeout());
        assert_eq!(timeout.error_code().as_deref(), Some("CONNECT_TIMEOUT"));
        assert!(timeout.to_string().contains("timed out after 50ms"));

        let cancelled = McpRuntimeError::Cancelled {
            tool: "mcp__s__t".to_string(),
            reason: Some("user stop".to_string()),
        };
        assert!(cancelled.is_cancelled());
        assert!(cancelled.to_string().contains("user stop"));

        let plain = McpRuntimeError::Cancelled {
            tool: "mcp__s__t".to_string(),
            reason: None,
        };
        assert_eq!(plain.to_string(), "MCP tool `mcp__s__t` was cancelled");
    }
}
