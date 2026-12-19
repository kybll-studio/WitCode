//! Structured host startup errors.
//!
//! Every fallible startup step maps to an explicit variant; the host never
//! panics or silently substitutes a fake dependency.

use thiserror::Error;

/// Errors returned while assembling the host runtime.
#[derive(Debug, Error)]
pub enum HostError {
    /// Storage path resolution or initialization failed.
    #[error("host storage error: {0}")]
    Storage(#[from] witcode_storage::error::StorageError),
    /// The bundled provider catalog or provider runtime failed to initialize.
    #[error("provider runtime initialization failed: {0}")]
    ProviderRuntime(String),
    /// The project service database failed to initialize.
    #[error("project service initialization failed: {0}")]
    Project(String),
    /// The SQLite-backed agent context store failed to open.
    #[error("agent storage initialization failed: {0}")]
    AgentStorage(String),
    /// The agent runtime itself failed to initialize.
    #[error("agent runtime initialization failed: {0}")]
    Agent(#[from] witcode_agent::error::CoreError),
    /// A host option (for example a configured WebSearch endpoint) is invalid.
    #[error("host configuration error: {0}")]
    Configuration(String),
    /// A required path could not be resolved.
    #[error("host path resolution failed: {0}")]
    Path(String),
    /// A late-bound channel extension could not be installed.
    #[error("host channel extension error: {0}")]
    Extension(String),
    /// MCP runtime loading, trust or server lifecycle failure.
    #[error("MCP runtime error: {0}")]
    Mcp(String),
    /// 工作区 MCP 声明在用户确认信任前已变化（摘要不匹配），需要重新读取声明。
    #[error("workspace MCP declaration changed: {server}")]
    McpTrustDeclarationChanged { server: String },
}

/// Convenience result alias used across `witcode-host`.
pub type HostResult<T> = Result<T, HostError>;
