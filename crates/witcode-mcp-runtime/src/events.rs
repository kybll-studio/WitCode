//! Runtime-level broadcast events for host forwarding.

use serde_json::Value;
use witcode_mcp::{McpServerStatus, McpToolDescriptor};

use crate::status::McpServerDescriptor;

/// Enriched event mirrored from [`witcode_mcp::McpManagerEvent`] plus runtime lifecycle state.
#[derive(Debug, Clone, PartialEq)]
pub enum McpRuntimeEvent {
    /// Server status changed (connecting/connected/disconnected/failed/untrusted/disabled).
    ServerStatusChanged {
        name: String,
        status: Box<McpServerStatus>,
        descriptor: Box<McpServerDescriptor>,
    },
    /// Tool catalog for a connected server changed (for example after `notifications/tools/list_changed`).
    ToolsChanged {
        name: String,
        tool_count: usize,
        tools: Vec<McpToolDescriptor>,
    },
    ResourceListChanged {
        name: String,
    },
    ResourceUpdated {
        name: String,
        uri: String,
    },
    LoggingMessage {
        name: String,
        level: String,
        logger: Option<String>,
        data: Value,
    },
    /// Any other server notification (method name preserved).
    Notification {
        name: String,
        method: String,
    },
    /// The runtime completed `shutdown()`.
    Shutdown,
}

impl McpRuntimeEvent {
    /// Stable snake_case event kind for host/channel forwarding.
    pub fn kind(&self) -> &'static str {
        match self {
            Self::ServerStatusChanged { .. } => "server_status_changed",
            Self::ToolsChanged { .. } => "tools_changed",
            Self::ResourceListChanged { .. } => "resource_list_changed",
            Self::ResourceUpdated { .. } => "resource_updated",
            Self::LoggingMessage { .. } => "logging_message",
            Self::Notification { .. } => "notification",
            Self::Shutdown => "shutdown",
        }
    }

    pub fn server_name(&self) -> Option<&str> {
        match self {
            Self::ServerStatusChanged { name, .. }
            | Self::ToolsChanged { name, .. }
            | Self::ResourceListChanged { name }
            | Self::ResourceUpdated { name, .. }
            | Self::LoggingMessage { name, .. }
            | Self::Notification { name, .. } => Some(name.as_str()),
            Self::Shutdown => None,
        }
    }
}
