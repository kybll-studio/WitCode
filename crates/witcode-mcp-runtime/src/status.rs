//! Server descriptors, enriched status snapshots and start-all outcomes.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use witcode_mcp::{
    FailureKind, Implementation, Isolation, McpAuthorizationInfo, McpServerStatus,
    McpServerStatusKind, ProtocolEra, ProtocolVersionMode, ServerCapabilities, ServerSourceKind,
    TransportKind, WorkspaceMcpTrustReview,
};

use crate::config::{McpConfigScope, McpServerEntry};
use crate::error::McpRuntimeError;

/// Static descriptor for one configured MCP server. Never contains env/header values or URL
/// credentials: `redacted_config` is produced by `witcode-mcp`'s redacted display helper.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McpServerDescriptor {
    pub name: String,
    pub transport: TransportKind,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_kind: Option<ServerSourceKind>,
    pub scope: McpConfigScope,
    pub enabled: bool,
    pub always_load: bool,
    pub timeout_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub isolation: Option<Isolation>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub protocol_version: Option<ProtocolVersionMode>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub config_path: Option<String>,
    pub source_paths: Vec<String>,
    /// SHA-256 of the canonical execution config (the raw `config_key` contains header/env
    /// values and must never be exposed in status payloads).
    pub config_key_hash: String,
    pub redacted_config: String,
    pub tool_count: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub server_info: Option<Implementation>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub protocol_version_negotiated: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub instructions: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub capabilities: Option<ServerCapabilities>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
}

pub(crate) fn build_descriptor(
    entry: &McpServerEntry,
    status: Option<&McpServerStatus>,
    working_directory: &std::path::Path,
) -> McpServerDescriptor {
    let working_directory_display = working_directory.to_string_lossy();
    McpServerDescriptor {
        name: entry.name.clone(),
        transport: entry.config.transport_type(),
        source_kind: entry.config.source_kind(),
        scope: entry.origin.scope,
        enabled: entry.config.enabled(),
        always_load: entry.config.always_load(),
        timeout_ms: entry.config.timeout_ms(),
        isolation: entry.config.common().isolation,
        protocol_version: entry.config.common().protocol_version,
        config_path: entry
            .origin
            .config_path
            .as_ref()
            .map(|path| path.to_string_lossy().into_owned()),
        source_paths: entry.origin.source_paths.clone(),
        config_key_hash: witcode_mcp::sha256_hex(entry.config.config_key().as_bytes()),
        redacted_config: entry
            .config
            .redacted_display(Some(working_directory_display.as_ref())),
        tool_count: status.map_or(0, |status| status.tool_count),
        server_info: status.and_then(|status| status.server_info.clone()),
        protocol_version_negotiated: status.and_then(|status| status.protocol_version.clone()),
        instructions: status.and_then(|status| status.instructions.clone()),
        capabilities: status.and_then(|status| status.capabilities.clone()),
        pid: status.and_then(|status| status.pid),
        session_id: status.and_then(|status| status.session_id.clone()),
    }
}

/// Enriched per-server status. Top-level fields align with upstream
/// `WitCodeMcpServerStatusSnapshot` (`status`, `workspaceTrust`, `transport`, `toolCount`,
/// `updatedAt`, `error`, `failureKind`, `serverRequestId`, `protocolEra`, `authorization`);
/// `name`, `connected`, `lastError` and `descriptor` are runtime additions.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct McpRuntimeServerStatus {
    pub name: String,
    pub status: McpServerStatusKind,
    pub transport: TransportKind,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub workspace_trust: Option<WorkspaceMcpTrustReview>,
    pub tool_count: usize,
    pub updated_at: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub failure_kind: Option<FailureKind>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub server_request_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub protocol_era: Option<ProtocolEra>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub authorization: Option<McpAuthorizationInfo>,
    pub connected: bool,
    /// Alias of `error` for callers that query the last recorded failure directly.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
    pub descriptor: McpServerDescriptor,
}

impl McpRuntimeServerStatus {
    pub fn from_snapshot(snapshot: &McpServerStatus, descriptor: McpServerDescriptor) -> Self {
        Self {
            name: snapshot.name.clone(),
            status: snapshot.status,
            transport: snapshot.transport,
            workspace_trust: snapshot.workspace_trust.clone(),
            tool_count: snapshot.tool_count,
            updated_at: snapshot.updated_at.clone(),
            error: snapshot.error.clone(),
            failure_kind: snapshot.failure_kind,
            server_request_id: snapshot.server_request_id.clone(),
            protocol_era: snapshot.protocol_era,
            authorization: snapshot.authorization.clone(),
            connected: snapshot.is_connected(),
            last_error: snapshot.error.clone(),
            descriptor,
        }
    }

    pub fn is_connected(&self) -> bool {
        self.connected
    }

    pub fn last_error(&self) -> Option<&str> {
        self.error.as_deref()
    }

    pub fn is_untrusted(&self) -> bool {
        self.status == McpServerStatusKind::Untrusted
    }

    pub fn is_disabled(&self) -> bool {
        self.status == McpServerStatusKind::Disabled
    }
}

/// Result of a concurrent `start_all` sweep. `statuses` contains the final manager snapshot
/// for every registered server; `errors` records explicit per-server failures (untrusted,
/// disabled, connection failed, ...) without aborting the remaining servers.
#[derive(Debug, Clone, Default)]
pub struct StartAllOutcome {
    pub statuses: BTreeMap<String, McpServerStatus>,
    pub errors: BTreeMap<String, McpRuntimeError>,
}

impl StartAllOutcome {
    pub fn connected_names(&self) -> Vec<String> {
        self.statuses
            .iter()
            .filter(|(_, status)| status.is_connected())
            .map(|(name, _)| name.clone())
            .collect()
    }

    pub fn has_errors(&self) -> bool {
        !self.errors.is_empty()
    }

    pub fn status(&self, name: &str) -> Option<&McpServerStatus> {
        self.statuses.get(name)
    }

    pub fn error(&self, name: &str) -> Option<&McpRuntimeError> {
        self.errors.get(name)
    }
}
