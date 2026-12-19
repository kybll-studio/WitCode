//! Host/Agent-facing MCP runtime for WitCode (Phase 1 native Rust rewrite).
//!
//! This crate wraps the committed `witcode-mcp` client/manager with the pieces a Host or Agent
//! runtime needs:
//!
//! - **Configuration loading** ([`config`]): injected `witcode-mcp` `ServerConfig` values and/or
//!   user/workspace config files (`~/.witcode/cli/config.json` `mcp.servers`, `.agents/mcp.json`
//!   `mcpServers` fallback, `<workspace>/.witcode/config.json`, `<workspace>/.agents/mcp.json`),
//!   with workspace declarations overriding same-named user declarations and explicit parse
//!   errors. JSON parse/shape failures return [`McpRuntimeError::ConfigFileParse`]; invalid
//!   individual server entries surface as [`witcode_mcp::ConfigDiagnostic`]s.
//! - **Workspace trust** ([`trust`]): reuses `witcode-mcp::trust` declaration digests and the
//!   persistent `workspace-mcp-trust-v1.json` store. Untrusted/disabled servers never connect;
//!   corrupt stores fail closed; trust decisions are bound to the exact declaration digest.
//! - **Lifecycle** ([`McpRuntime`]): `load`/`new`/`from_servers`, concurrent [`start_all`],
//!   [`start_server`], [`stop_server`], [`restart_server`], [`shutdown`]. A single server
//!   failure is isolated and reported in statuses/[`StartAllOutcome`].
//! - **Status** ([`status`]): [`McpRuntime::server_statuses`] returns connection status, tool
//!   count, last error, transport and a descriptor aligned with upstream
//!   `listMcpServerStatuses`; [`McpRuntime::statuses_result_json`] gives the `{ "statuses": … }`
//!   shape.
//! - **Tools**: [`McpRuntime::list_tools`] (qualified names `mcp__<server>__<tool>`),
//!   [`McpRuntime::call_tool`] / [`call_tool_with_options`](McpRuntime::call_tool_with_options)
//!   with timeout, progress and cancellation; explicit errors for unknown/unconnected/
//!   untrusted/disabled servers/tools.
//! - **Resources & prompts**: `list_resources`, `read_resource`, resource templates, prompts.
//! - **Events**: [`McpRuntime::subscribe_events`] (`tokio::sync::broadcast`) emits enriched
//!   [`McpRuntimeEvent`]s (status changed with descriptor, tools changed with catalog, resource
//!   updates, logging messages, shutdown).
//! - **Bridges** ([`bridge`]): [`McpToolBridge`] implements `witcode_agent::tool::ToolExecutor`;
//!   it also converts MCP tools into `witcode_tools::ToolSpec`s (register via
//!   [`McpToolBridge::register_tools`]) with `needs_approval = true`, `permission = "mcp"`,
//!   network side-effect scope and the standard upstream permission metadata, so the Host's
//!   existing `ToolRegistry` + `ToolExecutor` + permission broker (fail-closed
//!   `DenyPermissionBroker` by default) applies unchanged.
//!
//! ## Host integration sketch
//!
//! ```text
//! let runtime = McpRuntime::load(
//!     McpRuntimeOptions::new()
//!         .with_working_directory(workspace_dir.clone())
//!         .with_witcode_paths(witcode_paths.clone())
//!         .with_load_config_files(true)
//!         .with_server("demo", ServerConfig::Stdio(stdio_config)),
//! )?;
//! let mut events = runtime.subscribe_events();
//! let outcome = runtime.start_all().await?;        // untrusted workspace servers stay Untrusted
//! let bridge = McpToolBridge::new(runtime.clone());
//! // Option A: agent executor
//! let contracts = bridge.tools();                  // ModelToolContract list (needs_approval = true)
//! // Option B: merge into the Host ToolRegistry before constructing witcode_tools::ToolExecutor
//! let mut registry = witcode_tools::ToolRegistry::new();
//! witcode_tools::register_builtin_tools(&mut registry);
//! bridge.register_tools(&mut registry);
//! // Calls go through your Host PermissionBroker (default deny fails closed).
//! ```
//!
//! Trust prompts are driven by the Host from
//! [`McpRuntime::server_statuses`] (`workspaceTrust`) plus
//! [`McpRuntime::grant_workspace_trust`] / [`McpRuntime::set_workspace_trust`] and
//! [`McpRuntime::revoke_workspace_trust`]. Granting resets the server to disconnected so the
//! Host explicitly starts it; revoking tears down a live connection immediately.

// `CoreError` mirrors the upstream wire error shape and is intentionally unboxed across the
// agent/tools trait boundaries (same allow as `witcode-agent` and `witcode-tools`).
#![allow(clippy::result_large_err)]

pub mod bridge;
pub mod config;
pub mod error;
pub mod events;
pub mod runtime;
pub mod status;
pub mod trust;

pub use bridge::{
    format_mcp_output_value, format_mcp_result_text, mcp_tool_output_schema,
    model_content_from_result, normalize_mcp_input_schema, McpCancelBridge, McpToolBridge,
    McpToolHandler, MCP_ERROR_PRESENTATION_MESSAGE_ONLY, MCP_ERROR_PRESENTATION_META_KEY,
    MCP_TOOL_TIMEOUT_MS,
};
pub use config::{
    load_mcp_config_file, load_mcp_config_from_paths, load_mcp_config_from_witcode_paths,
    parse_mcp_config_document, parse_mcp_config_value, LoadedMcpConfig, McpConfigPaths,
    McpConfigScope, McpServerEntry, McpServerOrigin, ParsedMcpConfigFile,
};
pub use error::{McpRuntimeError, McpRuntimeResult};
pub use events::McpRuntimeEvent;
pub use runtime::{McpCallOptions, McpRuntime, McpRuntimeOptions};
pub use status::{McpRuntimeServerStatus, McpServerDescriptor, StartAllOutcome};
pub use trust::{default_trust_store_path, RuntimeTrustGate, WorkspaceMcpTrustPolicy};

// Re-export core `witcode-mcp` types that appear in this crate's public API so Hosts can depend
// on `witcode-mcp-runtime` alone for the common MCP integration surface.
pub use witcode_mcp::{
    CallToolOptions, CallToolResult, CancelToken, ClientCapabilities, ConfigDiagnostic,
    FailureKind, GetPromptResult, HttpServerConfig, Implementation, ListResourceTemplatesResult,
    ListResourcesResult, McpError, McpManager, McpServerStatus, McpServerStatusKind,
    McpToolDescriptor, ProgressCallback, Prompt, ReadResourceResult, Resource, ResourceTemplate,
    ServerConfig, ServerSourceKind, StdioServerConfig, StdioTransportOptions, TrustDecision,
    TrustGate, WorkspaceMcpTrustReview, WorkspaceMcpTrustStore,
};
