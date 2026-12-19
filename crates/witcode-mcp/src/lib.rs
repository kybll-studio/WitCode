//! Native Rust implementation of the WitCode v4.2.0 MCP client foundation.
//!
//! Layers:
//! - [`framing`] / [`sse`] — stdio JSON framing and SSE parsing
//! - [`transport`] — stdio (process lifecycle, process-tree cleanup, env filtering, stderr)
//!   and Streamable HTTP (POST JSON-RPC, SSE responses, session header, DELETE)
//! - [`protocol`] — JSON-RPC 2.0 and MCP data model with `_meta` / MCP Apps passthrough
//! - [`client`] — request correlation, timeouts, cancellation, progress, notifications,
//!   initialize handshake and typed tools/resources/prompts methods
//! - [`config`] — upstream-compatible MCP server config parsing and normalization
//! - [`naming`] / [`descriptor`] — `mcp__<server>__<tool>` naming and tool/UI metadata
//! - [`trust`] — workspace MCP trust review, declaration digest and trust store
//! - [`manager`] — multi-server lifecycle, statuses, trust gating, tool catalog and retry

pub mod cancel;
pub mod client;
pub mod config;
pub mod descriptor;
pub mod env;
pub mod error;
pub mod framing;
pub mod manager;
pub mod naming;
pub mod process_tree;
pub mod protocol;
#[path = "../../witcode-settings/src/proxy.rs"]
pub mod proxy;
pub mod redaction;
pub mod sse;
pub mod transport;
pub mod trust;

pub use cancel::CancelToken;
pub use client::{
    CallToolOptions, ClientOptions, ClosedInfo, IncomingRequestHandler, McpClient,
    ProgressCallback, RequestOptions, ServerNotification,
};
pub use config::{
    canonical_json, extract_mcp_servers_from_config, parse_mcp_servers_map,
    parse_server_config_value, validate_runtime_support, CommonServerConfig, ConfigDiagnostic,
    DiagnosticSeverity, HttpServerConfig, Isolation, ProtocolVersionMode, ServerConfig,
    ServerSource, ServerSourceKind, SseServerConfig, StdioServerConfig, CONFIG_MCP_SERVER_INVALID,
    DEFAULT_MCP_TIMEOUT_MS,
};
pub use descriptor::{
    normalize_mcp_tool_ui_meta, normalize_tool_descriptor, read_mcp_tool_visibility,
    McpAppsDisplayMode, McpAppsToolVisibility, McpToolDescriptor, McpToolUiCsp,
    McpToolUiDescriptor,
};
pub use env::{
    build_stdio_env, current_host_env, is_sanitized_runtime_env_key, sanitize_runtime_env,
    InheritedEnvPolicy, NetworkEnvPolicy, StdioEnvOptions, SANITIZED_RUNTIME_ENV_KEYS,
};
pub use error::{FailureKind, JsonRpcErrorObject, McpError};
pub use framing::{encode_message, StdioDecoder, StdioFraming};
pub use manager::{
    McpManager, McpManagerEvent, McpManagerOptions, McpServerStatus, McpServerStatusKind,
};
pub use naming::{
    is_mcp_tool_name, matches_model_visible_mcp_server_name, normalize_search_hint,
    normalize_stdio_command, sanitize_mcp_name_part, to_mcp_tool_name, MCP_TOOL_NAME_PREFIX,
};
pub use protocol::{
    CallToolParams, CallToolResult, CancelledNotificationParams, ClientCapabilities,
    GetPromptParams, GetPromptResult, Implementation, InitializeParams, InitializeResult,
    ListPromptsResult, ListResourceTemplatesResult, ListResourcesResult, ListToolsResult,
    McpAuthorizationInfo, ProgressNotification, Prompt, PromptArgument, PromptMessage, ProtocolEra,
    ReadResourceResult, RequestId, Resource, ResourceContent, ResourceTemplate, ServerCapabilities,
    Tool, ToolAnnotations, LATEST_PROTOCOL_VERSION, SUPPORTED_PROTOCOL_VERSIONS,
};
pub use transport::http::{HttpTransportConfig, StreamableHttpTransport};
pub use transport::stdio::{StdioTransport, StdioTransportConfig, StdioTransportOptions};

pub use transport::{Transport, TransportEvent, TransportKind};
pub use trust::{
    declaration_digest, sha256_hex, TrustDecision, TrustGate, TrustRecord, TrustStoreFile,
    WorkspaceMcpTrustReview, WorkspaceMcpTrustStore, WorkspaceTrustGate, TRUST_STORE_FILE_NAME,
};
/// Shared preinstalled-tools environment type for explicit child-process injection.
pub use witcode_shared::PreinstalledEnvironment;
