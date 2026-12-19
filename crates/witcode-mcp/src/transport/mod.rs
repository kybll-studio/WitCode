//! Pluggable transports for MCP JSON-RPC messages.

pub mod http;
pub mod stdio;

use crate::error::McpError;
use crate::protocol::RequestId;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::future::Future;
use std::pin::Pin;
use tokio::sync::mpsc;

pub use http::{HttpTransportConfig, StreamableHttpTransport};
pub use stdio::{StdioTransport, StdioTransportConfig, StdioTransportOptions};

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TransportKind {
    Stdio,
    Http,
    Sse,
}

impl TransportKind {
    pub fn as_str(self) -> &'static str {
        match self {
            TransportKind::Stdio => "stdio",
            TransportKind::Http => "http",
            TransportKind::Sse => "sse",
        }
    }
}

impl std::fmt::Display for TransportKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Events produced by a transport. The client owns the receiving end once started.
#[derive(Debug, Clone)]
pub enum TransportEvent {
    /// A parsed JSON-RPC message (raw JSON value; validated by the client).
    Message(Value),
    /// The transport failed one specific in-flight request (for example an SSE stream ended
    /// before delivering its response). Other requests may still be alive.
    RequestFailed { id: RequestId, error: McpError },
    /// The transport is permanently closed (EOF, process exit, explicit close, fatal error).
    Closed {
        reason: String,
        exit_code: Option<i32>,
    },
}

/// Transport abstraction implemented by stdio and Streamable HTTP.
///
/// Methods take `&self` so the client can hold an `Arc<dyn Transport>` and spawn tasks
/// (request cancellation notifications, server-request replies, SSE pumps).
pub trait Transport: Send + Sync {
    fn transport_type(&self) -> TransportKind;

    /// Start the transport (spawn child process, validate HTTP config, ...). Idempotent.
    fn start(&self) -> BoxFuture<'_, Result<(), McpError>>;

    /// Send one JSON-RPC message.
    fn send(&self, message: Value) -> BoxFuture<'_, Result<(), McpError>>;

    /// Close the transport and release resources (kill process tree, DELETE HTTP session).
    fn close(&self) -> BoxFuture<'_, Result<(), McpError>>;

    /// Take the event receiver. Only the first call succeeds.
    fn take_events(&self) -> Option<mpsc::Receiver<TransportEvent>>;

    /// Streamable HTTP protocol version header (`MCP-Protocol-Version`); no-op for stdio.
    fn set_protocol_version(&self, _version: &str) {}

    fn protocol_version(&self) -> Option<String> {
        None
    }

    /// Streamable HTTP session id (`Mcp-Session-Id`).
    fn session_id(&self) -> Option<String> {
        None
    }

    /// Direct child PID for stdio transports.
    fn pid(&self) -> Option<u32> {
        None
    }

    /// Bounded, sanitized stderr tail for stdio transports.
    fn stderr_tail(&self) -> Option<String> {
        None
    }

    fn is_closed(&self) -> bool;
}
