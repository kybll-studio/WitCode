//! Error types and upstream-aligned failure classification for the MCP client.

use serde::{Deserialize, Serialize};
use std::fmt;

/// JSON-RPC 2.0 standard error codes.
pub const JSONRPC_PARSE_ERROR: i64 = -32700;
pub const JSONRPC_INVALID_REQUEST: i64 = -32600;
pub const JSONRPC_METHOD_NOT_FOUND: i64 = -32601;
pub const JSONRPC_INVALID_PARAMS: i64 = -32602;
pub const JSONRPC_INTERNAL_ERROR: i64 = -32603;
/// MCP SDK convention: request timeout.
pub const JSONRPC_REQUEST_TIMEOUT: i64 = -32001;
/// MCP SDK convention: server replied that the connection was closed.
pub const JSONRPC_CONNECTION_CLOSED: i64 = -32000;

/// JSON-RPC 2.0 error object.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JsonRpcErrorObject {
    pub code: i64,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<serde_json::Value>,
}

impl JsonRpcErrorObject {
    pub fn new(code: i64, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            data: None,
        }
    }

    pub fn with_data(mut self, data: serde_json::Value) -> Self {
        self.data = Some(data);
        self
    }
}

impl fmt::Display for JsonRpcErrorObject {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "JSON-RPC error {}: {}", self.code, self.message)?;
        if let Some(data) = &self.data {
            write!(f, " ({data})")?;
        }
        Ok(())
    }
}

impl std::error::Error for JsonRpcErrorObject {}

/// Error type returned by all MCP client / transport / manager operations.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum McpError {
    #[error("{0}")]
    JsonRpc(JsonRpcErrorObject),

    #[error("MCP request `{operation}` timed out after {timeout_ms}ms")]
    Timeout { operation: String, timeout_ms: u64 },

    #[error("MCP request `{operation}` was cancelled")]
    Cancelled {
        operation: String,
        reason: Option<String>,
    },

    #[error("MCP connection closed: {0}")]
    ConnectionClosed(String),

    #[error("MCP transport error: {0}")]
    Transport(String),

    #[error("MCP protocol error: {0}")]
    Protocol(String),

    /// Streamable HTTP session is gone (404 with a session id or 400 session-expired body).
    #[error("MCP HTTP session expired (status {status}): {body}")]
    SessionExpired { status: u16, body: String },

    #[error("MCP HTTP error (status {status}): {body}")]
    HttpStatus { status: u16, body: String },

    #[error("MCP network error: {0}")]
    Network(String),

    #[error("MCP I/O error: {0}")]
    Io(String),

    #[error("MCP configuration error: {0}")]
    Config(String),

    #[error("MCP server not found: {0}")]
    ServerNotFound(String),

    #[error("MCP server is not connected: {0}")]
    ServerNotConnected(String),

    #[error("MCP capability is not supported: {0}")]
    NotSupported(String),

    #[error("MCP server {0} does not support resource subscriptions")]
    ResourceSubscribeUnsupported(String),

    #[error("MCP transport is not supported: {0}")]
    UnsupportedTransport(String),

    #[error("MCP protocol version is not supported: {0}")]
    UnsupportedProtocolVersion(String),
}

impl McpError {
    /// Upstream `McpServerStatus.failureKind` values (the shared protocol module).
    pub fn failure_kind(&self) -> FailureKind {
        match self {
            McpError::Config(_) => FailureKind::ConfigInvalid,
            McpError::UnsupportedTransport(_) => FailureKind::RuntimeUnavailable,
            McpError::UnsupportedProtocolVersion(_) => FailureKind::ProtocolNegotiationFailed,
            McpError::Timeout { .. } => FailureKind::ConnectionTimeout,
            McpError::Cancelled { .. } => FailureKind::ConnectionFailed,
            McpError::ConnectionClosed(_) => FailureKind::ConnectionFailed,
            McpError::Transport(_) => FailureKind::ConnectionFailed,
            McpError::Protocol(_) => FailureKind::ProtocolError,
            McpError::SessionExpired { .. } => FailureKind::ConnectionFailed,
            McpError::HttpStatus { status, .. } => match status {
                401 | 403 => FailureKind::NotAuthenticated,
                404 => FailureKind::ServerNotFound,
                408 => FailureKind::ConnectionTimeout,
                429 => FailureKind::RateLimited,
                503 => FailureKind::ServerUnavailable,
                500..=599 => FailureKind::ServerInternalError,
                _ => FailureKind::ConnectionFailed,
            },
            McpError::Network(_) => FailureKind::NetworkUnreachable,
            McpError::Io(_) => FailureKind::ProcessStartFailed,
            McpError::JsonRpc(err) => {
                if err.code == JSONRPC_CONNECTION_CLOSED {
                    FailureKind::ConnectionFailed
                } else if err.code == JSONRPC_METHOD_NOT_FOUND {
                    FailureKind::ProtocolError
                } else {
                    FailureKind::ConnectionFailed
                }
            }
            McpError::ServerNotFound(_) => FailureKind::ServerNotFound,
            McpError::ServerNotConnected(_) => FailureKind::ConnectionFailed,
            McpError::NotSupported(_) | McpError::ResourceSubscribeUnsupported(_) => {
                FailureKind::ProtocolError
            }
        }
    }

    /// Upstream `connectionErrorCode` equivalent: timeout → CONNECT_TIMEOUT, HTTP status /
    /// JSON-RPC code as decimal strings.
    pub fn error_code(&self) -> Option<String> {
        match self {
            McpError::Timeout { .. } => Some("CONNECT_TIMEOUT".to_string()),
            McpError::HttpStatus { status, .. } | McpError::SessionExpired { status, .. } => {
                Some(status.to_string())
            }
            McpError::JsonRpc(err) => Some(err.code.to_string()),
            _ => None,
        }
    }

    /// Upstream `isRetryableCallError` transport-level portion: Streamable HTTP session expiry
    /// or connection-closed can be retried once after reconnecting. Server JSON-RPC errors,
    /// timeouts, HTTP 5xx and dropped responses are not retried.
    pub fn is_reconnect_retryable(&self) -> bool {
        match self {
            McpError::SessionExpired { .. } | McpError::ConnectionClosed(_) => true,
            McpError::JsonRpc(err) => {
                err.code == JSONRPC_CONNECTION_CLOSED
                    && err
                        .message
                        .to_ascii_lowercase()
                        .contains("connection closed")
            }
            _ => false,
        }
    }

    /// True when the peer answered with a JSON-RPC error (the connection itself is alive).
    pub fn is_peer_answered(&self) -> bool {
        matches!(self, McpError::JsonRpc(_))
    }
}

impl From<serde_json::Error> for McpError {
    fn from(value: serde_json::Error) -> Self {
        McpError::Protocol(format!("JSON serialization error: {value}"))
    }
}

impl From<std::io::Error> for McpError {
    fn from(value: std::io::Error) -> Self {
        McpError::Io(value.to_string())
    }
}

/// Upstream `MCP_SERVER_FAILURE_KINDS` (the shared protocol module's `index.ts`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FailureKind {
    ConfigInvalid,
    RuntimeUnavailable,
    ProcessStartFailed,
    NetworkUnreachable,
    ConnectionTimeout,
    ProtocolNegotiationFailed,
    ToolListFailed,
    UnexpectedDisconnect,
    OauthAuthorizationFailed,
    OfficialOriginUntrusted,
    NotAuthenticated,
    CodingPlanRequired,
    ServerNotFound,
    ServerUnavailable,
    RateLimited,
    ServerInternalError,
    ProtocolError,
    StatusUnavailable,
    ConnectionFailed,
}
