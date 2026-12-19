//! Host/Agent-facing MCP runtime: configuration loading, trust gating, concurrent
//! lifecycle management, tool catalog/calls, resources, prompts and event forwarding.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use serde_json::{Map, Value};
use tokio::sync::broadcast;
use tokio::task::{JoinHandle, JoinSet};
use witcode_mcp::{
    CallToolOptions, ClientCapabilities, ConfigDiagnostic, Implementation, McpError, McpManager,
    McpManagerEvent, McpManagerOptions, McpServerStatus, McpServerStatusKind, McpToolDescriptor,
    PreinstalledEnvironment, ProgressCallback, ServerConfig, ServerSourceKind,
    StdioTransportOptions, TrustGate, WorkspaceMcpTrustReview, TRUST_STORE_FILE_NAME,
};
use witcode_mcp::{
    CallToolResult, GetPromptResult, ListResourceTemplatesResult, ListResourcesResult, Prompt,
    ReadResourceResult, Resource, ResourceTemplate,
};

use crate::config::{load_mcp_config_from_paths, LoadedMcpConfig, McpConfigPaths, McpServerEntry};
use crate::error::McpRuntimeError;
use crate::events::McpRuntimeEvent;
use crate::status::{
    build_descriptor, McpRuntimeServerStatus, McpServerDescriptor, StartAllOutcome,
};
use crate::trust::{default_trust_store_path, WorkspaceMcpTrustPolicy};

const RUNTIME_EVENT_CAPACITY: usize = 512;

fn default_working_directory() -> PathBuf {
    std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
}

/// Per-call options for [`McpRuntime::call_tool_with_options`].
#[derive(Clone)]
pub struct McpCallOptions {
    /// Override the descriptor/server timeout in milliseconds.
    pub timeout_ms: Option<u64>,
    /// Cooperative cancellation token forwarded to the MCP client.
    pub cancel: Option<witcode_mcp::CancelToken>,
    /// Optional progress callback (receives `notifications/progress` for this request).
    pub on_progress: Option<ProgressCallback>,
    /// Optional `_meta` passed through in `tools/call`.
    pub meta: Option<Map<String, Value>>,
    /// Reset the request timeout whenever a progress notification arrives.
    pub reset_timeout_on_progress: bool,
    /// Allow the one-shot reconnect retry for Streamable HTTP session expiry.
    pub retry_on_reconnect: bool,
}

impl Default for McpCallOptions {
    fn default() -> Self {
        Self {
            timeout_ms: None,
            cancel: None,
            on_progress: None,
            meta: None,
            reset_timeout_on_progress: true,
            retry_on_reconnect: true,
        }
    }
}

impl McpCallOptions {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_timeout_ms(mut self, timeout_ms: u64) -> Self {
        self.timeout_ms = Some(timeout_ms);
        self
    }

    pub fn with_cancel(mut self, cancel: witcode_mcp::CancelToken) -> Self {
        self.cancel = Some(cancel);
        self
    }
}

/// Options for building a [`McpRuntime`].
#[derive(Clone)]
pub struct McpRuntimeOptions {
    /// Workspace/process working directory used for stdio relative `cwd` and trust digests.
    pub working_directory: Option<PathBuf>,
    /// WitCode data paths; when set, default config/trust paths are derived from it.
    pub witcode_paths: Option<witcode_storage::paths::WitcodePaths>,
    /// Explicit config file layout overriding [`WitcodePaths`]-derived paths.
    pub config_paths: Option<McpConfigPaths>,
    /// Load user/workspace config files during [`McpRuntime::load`].
    pub load_config_files: bool,
    /// Explicit servers injected by the host (override same-named file servers).
    pub injected_servers: BTreeMap<String, McpServerEntry>,
    /// Custom trust gate. When provided the runtime does not manage a persistent trust store.
    pub trust_gate: Option<Arc<dyn TrustGate>>,
    /// Override the workspace MCP trust store path.
    pub trust_store_path: Option<PathBuf>,
    /// Workspace identity used in trust declaration digests (defaults to working directory).
    pub workspace_identity: Option<String>,
    /// Stdio transport environment/framing options.
    pub stdio_options: StdioTransportOptions,
    /// Explicit preinstalled-tools environment snapshot for child stdio servers.
    pub preinstalled_environment: std::sync::Arc<PreinstalledEnvironment>,
    /// MCP client implementation info sent during `initialize`.
    pub client_info: Implementation,
    /// Override client capabilities (defaults to MCP Apps-enabled capabilities).
    pub capabilities: Option<ClientCapabilities>,
}

impl Default for McpRuntimeOptions {
    fn default() -> Self {
        Self {
            working_directory: None,
            witcode_paths: None,
            config_paths: None,
            load_config_files: false,
            injected_servers: BTreeMap::new(),
            trust_gate: None,
            trust_store_path: None,
            workspace_identity: None,
            stdio_options: StdioTransportOptions::default(),
            preinstalled_environment: std::sync::Arc::new(PreinstalledEnvironment::default()),
            client_info: Implementation::new("witcode", env!("CARGO_PKG_VERSION")),
            capabilities: None,
        }
    }
}

impl McpRuntimeOptions {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_working_directory(mut self, directory: impl Into<PathBuf>) -> Self {
        self.working_directory = Some(directory.into());
        self
    }

    pub fn with_witcode_paths(mut self, paths: witcode_storage::paths::WitcodePaths) -> Self {
        self.witcode_paths = Some(paths);
        self
    }

    pub fn with_config_paths(mut self, paths: McpConfigPaths) -> Self {
        self.config_paths = Some(paths);
        self
    }

    pub fn with_load_config_files(mut self, load: bool) -> Self {
        self.load_config_files = load;
        self
    }

    /// Inject one server. Scope/source kind follows `config.source` when present, otherwise
    /// user scope is used.
    pub fn with_server(mut self, name: impl Into<String>, mut config: ServerConfig) -> Self {
        let kind = config.source_kind().unwrap_or(ServerSourceKind::User);
        config.set_source(kind);
        let name = name.into();
        let origin = crate::config::McpServerOrigin::injected(kind);
        self.injected_servers.insert(
            name.clone(),
            McpServerEntry {
                name,
                config,
                origin,
            },
        );
        self
    }

    /// Inject a fully described entry (supports workspace source paths for trust review).
    pub fn with_server_entry(mut self, entry: McpServerEntry) -> Self {
        self.injected_servers.insert(entry.name.clone(), entry);
        self
    }

    pub fn with_trust_gate(mut self, gate: Arc<dyn TrustGate>) -> Self {
        self.trust_gate = Some(gate);
        self
    }

    pub fn with_trust_store_path(mut self, path: impl Into<PathBuf>) -> Self {
        self.trust_store_path = Some(path.into());
        self
    }

    pub fn with_workspace_identity(mut self, identity: impl Into<String>) -> Self {
        self.workspace_identity = Some(identity.into());
        self
    }

    pub fn with_stdio_options(mut self, options: StdioTransportOptions) -> Self {
        self.stdio_options = options;
        self
    }

    /// Injects the installer-backed environment snapshot into all stdio transports.
    pub fn with_preinstalled_environment(
        mut self,
        environment: std::sync::Arc<PreinstalledEnvironment>,
    ) -> Self {
        self.preinstalled_environment = environment;
        self
    }

    pub fn with_client_info(mut self, client_info: Implementation) -> Self {
        self.client_info = client_info;
        self
    }

    pub fn with_capabilities(mut self, capabilities: ClientCapabilities) -> Self {
        self.capabilities = Some(capabilities);
        self
    }
}

struct RegisteredServer {
    entry: McpServerEntry,
}

struct RuntimeInner {
    manager: McpManager,
    working_directory: PathBuf,
    servers: Mutex<BTreeMap<String, RegisteredServer>>,
    diagnostics: Vec<ConfigDiagnostic>,
    events_tx: broadcast::Sender<McpRuntimeEvent>,
    forwarder: Mutex<Option<JoinHandle<()>>>,
    closed: AtomicBool,
    trust: Option<WorkspaceMcpTrustPolicy>,
}

impl Drop for RuntimeInner {
    fn drop(&mut self) {
        if let Ok(mut forwarder) = self.forwarder.lock() {
            if let Some(handle) = forwarder.take() {
                handle.abort();
            }
        }
    }
}

impl RuntimeInner {
    fn registered_entry(&self, name: &str) -> Option<McpServerEntry> {
        let servers = self
            .servers
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        servers.get(name).map(|registered| registered.entry.clone())
    }

    fn descriptor_for(
        &self,
        name: &str,
        status: Option<&McpServerStatus>,
    ) -> Option<McpServerDescriptor> {
        let entry = self.registered_entry(name)?;
        if let Some(status) = status {
            return Some(build_descriptor(
                &entry,
                Some(status),
                &self.working_directory,
            ));
        }
        let status = self.manager.status(name)?;
        Some(build_descriptor(
            &entry,
            Some(&status),
            &self.working_directory,
        ))
    }
}

/// MCP lifecycle and tool-bridging runtime. Cheap to clone (shared inner state).
#[derive(Clone)]
pub struct McpRuntime {
    inner: Arc<RuntimeInner>,
}

impl McpRuntime {
    /// Build a runtime from `options` (loading config files when
    /// [`McpRuntimeOptions::load_config_files`] is enabled, then applying injected servers).
    pub fn load(options: McpRuntimeOptions) -> Result<Self, McpRuntimeError> {
        let working_directory = options
            .working_directory
            .clone()
            .unwrap_or_else(default_working_directory);
        let mut loaded = LoadedMcpConfig::default();
        if options.load_config_files {
            let config_paths = resolve_config_paths(&options, &working_directory)?;
            loaded.merge(load_mcp_config_from_paths(&config_paths)?);
        }
        for (key, entry) in &options.injected_servers {
            if key != &entry.name {
                return Err(McpRuntimeError::Config(format!(
                    "injected MCP server key `{key}` does not match entry name `{}`",
                    entry.name
                )));
            }
            loaded.insert(entry.clone());
        }
        Self::build(loaded, options, working_directory)
    }

    /// Alias of [`McpRuntime::load`].
    pub fn new(options: McpRuntimeOptions) -> Result<Self, McpRuntimeError> {
        Self::load(options)
    }

    /// Build a runtime that loads user and workspace MCP config files from [`WitcodePaths`]
    /// (using `workspace_dir` as the workspace root) with the default trust store location
    /// `{storageRoot}/security/workspace-mcp-trust-v1.json`.
    pub fn from_witcode_paths(
        paths: witcode_storage::paths::WitcodePaths,
        workspace_dir: impl Into<PathBuf>,
    ) -> Result<Self, McpRuntimeError> {
        Self::load(
            McpRuntimeOptions::new()
                .with_working_directory(workspace_dir.into())
                .with_witcode_paths(paths)
                .with_load_config_files(true),
        )
    }

    /// Build a runtime from explicit config file paths, loading the files immediately.
    pub fn from_config_paths(
        config_paths: McpConfigPaths,
        working_directory: impl Into<PathBuf>,
    ) -> Result<Self, McpRuntimeError> {
        Self::load(
            McpRuntimeOptions::new()
                .with_working_directory(working_directory.into())
                .with_config_paths(config_paths)
                .with_load_config_files(true),
        )
    }

    /// Build a runtime from an already loaded configuration document.
    pub fn from_loaded_config(
        loaded: LoadedMcpConfig,
        options: McpRuntimeOptions,
    ) -> Result<Self, McpRuntimeError> {
        let working_directory = options
            .working_directory
            .clone()
            .unwrap_or_else(default_working_directory);
        Self::build(loaded, options, working_directory)
    }

    /// Build a runtime from an in-memory server map (user-scope unless the config already
    /// carries a `source.kind`). Config files are not loaded by this constructor.
    pub fn from_servers(
        servers: BTreeMap<String, ServerConfig>,
        mut options: McpRuntimeOptions,
    ) -> Result<Self, McpRuntimeError> {
        options.load_config_files = false;
        let mut loaded = LoadedMcpConfig::from_server_configs(servers)?;
        for entry in options.injected_servers.values() {
            loaded.insert(entry.clone());
        }
        let working_directory = options
            .working_directory
            .clone()
            .unwrap_or_else(default_working_directory);
        Self::build(loaded, options, working_directory)
    }

    fn build(
        loaded: LoadedMcpConfig,
        options: McpRuntimeOptions,
        working_directory: PathBuf,
    ) -> Result<Self, McpRuntimeError> {
        let LoadedMcpConfig {
            servers: mut server_entries,
            diagnostics,
        } = loaded;
        for (key, entry) in &server_entries {
            if key.trim().is_empty() || entry.name.trim().is_empty() {
                return Err(McpRuntimeError::Config(
                    "MCP server name must not be empty".to_string(),
                ));
            }
            if key != &entry.name {
                return Err(McpRuntimeError::Config(format!(
                    "MCP server map key `{key}` does not match entry name `{}`",
                    entry.name
                )));
            }
        }
        for entry in server_entries.values_mut() {
            entry.config.set_source(entry.origin.source_kind);
        }

        let mut trust_policy: Option<WorkspaceMcpTrustPolicy> = None;
        let trust_gate: Arc<dyn TrustGate> = match options.trust_gate.clone() {
            Some(gate) => gate,
            None => {
                let store_path = options
                    .trust_store_path
                    .clone()
                    .or_else(|| options.witcode_paths.as_ref().map(default_trust_store_path))
                    .unwrap_or_else(|| {
                        working_directory
                            .join(".witcode")
                            .join("security")
                            .join(TRUST_STORE_FILE_NAME)
                    });
                let identity = options
                    .workspace_identity
                    .clone()
                    .map(|value| value.trim().to_string())
                    .filter(|value| !value.is_empty())
                    .unwrap_or_else(|| working_directory.to_string_lossy().into_owned());
                let policy =
                    WorkspaceMcpTrustPolicy::new(store_path, identity, working_directory.clone());
                let mut default_paths: Vec<String> = Vec::new();
                for entry in server_entries.values() {
                    if entry.origin.source_kind == ServerSourceKind::Workspace {
                        let paths = entry.effective_source_paths();
                        for path in &paths {
                            if !default_paths.contains(path) {
                                default_paths.push(path.clone());
                            }
                        }
                        policy.set_server_source_paths(&entry.name, paths);
                    }
                }
                policy.set_default_source_paths(default_paths);
                let gate: Arc<dyn TrustGate> = Arc::new(policy.gate());
                trust_policy = Some(policy);
                gate
            }
        };

        let capabilities = options
            .capabilities
            .clone()
            .unwrap_or_else(|| ClientCapabilities::default().with_mcp_apps());
        let manager = McpManager::new(McpManagerOptions {
            client_info: options.client_info.clone(),
            capabilities,
            working_directory: Some(working_directory.clone()),
            stdio_options: options.stdio_options.clone(),
            preinstalled_environment: options.preinstalled_environment.clone(),
            trust_gate: Some(trust_gate),
        });

        let mut registered = BTreeMap::new();
        for (name, entry) in server_entries {
            manager.add_server(name.clone(), entry.config.clone())?;
            registered.insert(name, RegisteredServer { entry });
        }

        let (events_tx, _) = broadcast::channel(RUNTIME_EVENT_CAPACITY);
        let inner = Arc::new(RuntimeInner {
            manager,
            working_directory,
            servers: Mutex::new(registered),
            diagnostics,
            events_tx,
            forwarder: Mutex::new(None),
            closed: AtomicBool::new(false),
            trust: trust_policy,
        });
        let runtime = Self { inner };
        runtime.ensure_forwarder();
        Ok(runtime)
    }

    /// Underlying `witcode-mcp` manager (advanced/escape hatch).
    pub fn manager(&self) -> &McpManager {
        &self.inner.manager
    }

    pub fn working_directory(&self) -> &Path {
        &self.inner.working_directory
    }

    /// Diagnostics collected while parsing config files / entries (invalid per-server entries).
    pub fn config_diagnostics(&self) -> Vec<ConfigDiagnostic> {
        self.inner.diagnostics.clone()
    }

    pub fn is_closed(&self) -> bool {
        self.inner.closed.load(Ordering::SeqCst) || self.inner.manager.is_closed()
    }

    /// Subscribe to enriched runtime events. Call inside a Tokio runtime (or before an async
    /// operation) so the manager-event forwarder is started.
    pub fn subscribe_events(&self) -> broadcast::Receiver<McpRuntimeEvent> {
        self.ensure_forwarder();
        self.inner.events_tx.subscribe()
    }

    /// Alias of [`McpRuntime::subscribe_events`].
    pub fn subscribe(&self) -> broadcast::Receiver<McpRuntimeEvent> {
        self.subscribe_events()
    }

    fn ensure_forwarder(&self) {
        let mut forwarder = match self.inner.forwarder.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        if forwarder.is_some() {
            return;
        }
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let weak = Arc::downgrade(&self.inner);
        let mut receiver = self.inner.manager.subscribe();
        let task = handle.spawn(async move {
            loop {
                match receiver.recv().await {
                    Ok(event) => {
                        let Some(inner) = weak.upgrade() else {
                            break;
                        };
                        if let Some(mapped) = map_manager_event(&inner, event) {
                            let _ = inner.events_tx.send(mapped);
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(skipped)) => {
                        tracing::warn!(
                            target: "witcode_mcp_runtime",
                            skipped,
                            "MCP runtime event stream lagged"
                        );
                    }
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
        });
        *forwarder = Some(task);
    }

    // ---------------------------------------------------------------------
    // Server configuration / registration
    // ---------------------------------------------------------------------

    pub fn server_names(&self) -> Vec<String> {
        let servers = self
            .inner
            .servers
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        servers.keys().cloned().collect()
    }

    pub fn has_server(&self, name: &str) -> bool {
        let servers = self
            .inner
            .servers
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        servers.contains_key(name)
    }

    pub fn server_config(&self, name: &str) -> Option<ServerConfig> {
        self.inner.registered_entry(name).map(|entry| entry.config)
    }

    pub fn server_origin(&self, name: &str) -> Option<crate::config::McpServerOrigin> {
        self.inner.registered_entry(name).map(|entry| entry.origin)
    }

    /// Register or replace a server configuration. Replacing disposes any live connection
    /// (asynchronously, via the underlying manager) and re-evaluates trust.
    pub fn add_server(&self, mut entry: McpServerEntry) -> Result<(), McpRuntimeError> {
        if self.is_closed() {
            return Err(McpRuntimeError::Closed);
        }
        if entry.name.trim().is_empty() {
            return Err(McpRuntimeError::Config(
                "MCP server name must not be empty".to_string(),
            ));
        }
        entry.config.set_source(entry.origin.source_kind);
        let name = entry.name.clone();
        if let Some(policy) = &self.inner.trust {
            if entry.origin.source_kind == ServerSourceKind::Workspace {
                policy.set_server_source_paths(&name, entry.effective_source_paths());
            } else {
                policy.remove_server_source_paths(&name);
            }
        }
        let previous = {
            let mut servers = self
                .inner
                .servers
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            servers.insert(
                name.clone(),
                RegisteredServer {
                    entry: entry.clone(),
                },
            )
        };
        if let Err(error) = self
            .inner
            .manager
            .add_server(name.clone(), entry.config.clone())
        {
            let mut servers = self
                .inner
                .servers
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            match previous {
                Some(previous) => {
                    servers.insert(name, previous);
                }
                None => {
                    servers.remove(&name);
                }
            }
            return Err(error.into());
        }
        Ok(())
    }

    // ---------------------------------------------------------------------
    // Status
    // ---------------------------------------------------------------------

    /// Enriched status for every registered server (connection status, tool count, last
    /// error, upstream-compatible status snapshot fields and config descriptor).
    pub fn server_statuses(&self) -> BTreeMap<String, McpRuntimeServerStatus> {
        let entries: Vec<(String, McpServerEntry)> = {
            let servers = self
                .inner
                .servers
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            servers
                .iter()
                .map(|(name, registered)| (name.clone(), registered.entry.clone()))
                .collect()
        };
        let mut statuses = BTreeMap::new();
        for (name, entry) in entries {
            if let Some(snapshot) = self.inner.manager.status(&name) {
                let descriptor =
                    build_descriptor(&entry, Some(&snapshot), &self.inner.working_directory);
                statuses.insert(
                    name,
                    McpRuntimeServerStatus::from_snapshot(&snapshot, descriptor),
                );
            }
        }
        statuses
    }

    pub fn server_status(&self, name: &str) -> Option<McpRuntimeServerStatus> {
        let entry = self.inner.registered_entry(name)?;
        let snapshot = self.inner.manager.status(name)?;
        let descriptor = build_descriptor(&entry, Some(&snapshot), &self.inner.working_directory);
        Some(McpRuntimeServerStatus::from_snapshot(&snapshot, descriptor))
    }

    /// Raw `witcode-mcp` snapshots aligned with upstream `WitCodeMcpServerStatusSnapshot`.
    pub fn server_status_snapshots(&self) -> BTreeMap<String, McpServerStatus> {
        let names = self.server_names();
        names
            .into_iter()
            .filter_map(|name| {
                self.inner
                    .manager
                    .status(&name)
                    .map(|status| (name, status))
            })
            .collect()
    }

    /// Upstream `listMcpServerStatuses` result shape: `{ "statuses": { ... } }`.
    ///
    /// The payload is the strict upstream snapshot (`WitCodeMcpServerStatusSnapshot`);
    /// enriched runtime details (`name` / `connected` / `descriptor`) are only
    /// available through [`McpRuntime::server_statuses`] and must not leak into
    /// the protocol result (the client schema is `.strict()`).
    pub fn statuses_result_json(&self) -> Value {
        serde_json::json!({ "statuses": self.server_status_snapshots() })
    }

    fn status_error(server: &str, status: &McpServerStatus) -> McpRuntimeError {
        match status.status {
            McpServerStatusKind::Untrusted => McpRuntimeError::ServerUntrusted {
                server: server.to_string(),
                reason: status
                    .error
                    .clone()
                    .unwrap_or_else(|| "workspace MCP server is not trusted".to_string()),
            },
            McpServerStatusKind::Disabled => McpRuntimeError::ServerDisabled {
                server: server.to_string(),
            },
            other => McpRuntimeError::ServerNotConnected {
                server: server.to_string(),
                status: other.as_str().to_string(),
            },
        }
    }

    fn current_status_error(&self, server: &str) -> Option<McpRuntimeError> {
        let status = self.inner.manager.status(server)?;
        if status.is_connected() {
            None
        } else {
            Some(Self::status_error(server, &status))
        }
    }

    fn require_server(&self, server: &str) -> Result<(), McpRuntimeError> {
        if self.has_server(server) {
            Ok(())
        } else {
            Err(McpRuntimeError::ServerNotFound(server.to_string()))
        }
    }

    fn ensure_connected(&self, server: &str) -> Result<(), McpRuntimeError> {
        self.require_server(server)?;
        if let Some(error) = self.current_status_error(server) {
            return Err(error);
        }
        Ok(())
    }

    fn classify_start_status(
        name: &str,
        status: McpServerStatus,
    ) -> Result<McpServerStatus, McpRuntimeError> {
        match status.status {
            McpServerStatusKind::Connected => Ok(status),
            McpServerStatusKind::Untrusted => Err(McpRuntimeError::ServerUntrusted {
                server: name.to_string(),
                reason: status
                    .error
                    .clone()
                    .unwrap_or_else(|| "workspace MCP server is not trusted".to_string()),
            }),
            McpServerStatusKind::Disabled => Err(McpRuntimeError::ServerDisabled {
                server: name.to_string(),
            }),
            McpServerStatusKind::Failed => Err(McpRuntimeError::ServerStartFailed {
                server: name.to_string(),
                message: status
                    .error
                    .clone()
                    .unwrap_or_else(|| "connection failed".to_string()),
                failure_kind: status.failure_kind,
            }),
            other => Err(McpRuntimeError::OperationFailed {
                operation: format!("start MCP server `{name}`"),
                message: format!("unexpected status `{}`", other.as_str()),
            }),
        }
    }

    // ---------------------------------------------------------------------
    // Lifecycle
    // ---------------------------------------------------------------------

    /// Start all registered servers concurrently. A failure in one server is recorded in
    /// [`StartAllOutcome::errors`] and does not abort the other servers; the final status of
    /// every server is captured in [`StartAllOutcome::statuses`].
    pub async fn start_all(&self) -> Result<StartAllOutcome, McpRuntimeError> {
        self.ensure_forwarder();
        if self.is_closed() {
            return Err(McpRuntimeError::Closed);
        }
        let names = self.server_names();
        let mut join_set: JoinSet<(String, Result<McpServerStatus, McpRuntimeError>)> =
            JoinSet::new();
        for name in names.iter().cloned() {
            let manager = self.inner.manager.clone();
            join_set.spawn(async move {
                let result = manager
                    .connect_server(&name)
                    .await
                    .map_err(McpRuntimeError::from)
                    .and_then(|status| Self::classify_start_status(&name, status));
                (name, result)
            });
        }
        let mut outcome = StartAllOutcome::default();
        while let Some(joined) = join_set.join_next().await {
            match joined {
                Ok((_, Ok(_))) => {}
                Ok((name, Err(error))) => {
                    outcome.errors.insert(name, error);
                }
                Err(join_error) => {
                    outcome.errors.insert(
                        "__task__".to_string(),
                        McpRuntimeError::Internal(format!("start task failed: {join_error}")),
                    );
                }
            }
        }
        for name in names {
            if let Some(status) = self.inner.manager.status(&name) {
                outcome.statuses.insert(name, status);
            }
        }
        Ok(outcome)
    }

    /// Connect one server. Untrusted/disabled/failed connects return an explicit error while
    /// the corresponding status remains visible through [`McpRuntime::server_statuses`].
    pub async fn start_server(&self, name: &str) -> Result<McpServerStatus, McpRuntimeError> {
        self.ensure_forwarder();
        if self.is_closed() {
            return Err(McpRuntimeError::Closed);
        }
        self.require_server(name)?;
        let status = self
            .inner
            .manager
            .connect_server(name)
            .await
            .map_err(McpRuntimeError::from)?;
        Self::classify_start_status(name, status)
    }

    /// Disconnect one server. Disabled/untrusted servers keep their fail-closed status.
    pub async fn stop_server(&self, name: &str) -> Result<McpServerStatus, McpRuntimeError> {
        self.ensure_forwarder();
        if self.is_closed() {
            return Err(McpRuntimeError::Closed);
        }
        self.require_server(name)?;
        let current = self
            .inner
            .manager
            .status(name)
            .ok_or_else(|| McpRuntimeError::ServerNotFound(name.to_string()))?;
        if matches!(
            current.status,
            McpServerStatusKind::Disabled | McpServerStatusKind::Untrusted
        ) {
            return Ok(current);
        }
        self.inner
            .manager
            .disconnect_server(name)
            .await
            .map_err(McpRuntimeError::from)
    }

    /// Force a fresh connection (tears down any existing connection first).
    pub async fn restart_server(&self, name: &str) -> Result<McpServerStatus, McpRuntimeError> {
        self.ensure_forwarder();
        if self.is_closed() {
            return Err(McpRuntimeError::Closed);
        }
        self.require_server(name)?;
        let status = self
            .inner
            .manager
            .reconnect_server(name)
            .await
            .map_err(McpRuntimeError::from)?;
        Self::classify_start_status(name, status)
    }

    /// Disconnect all servers and close the runtime. Idempotent.
    pub async fn shutdown(&self) {
        self.ensure_forwarder();
        if self.inner.closed.swap(true, Ordering::SeqCst) {
            return;
        }
        self.inner.manager.close().await;
        let _ = self.inner.events_tx.send(McpRuntimeEvent::Shutdown);
    }

    /// Refresh the cached tool catalog of a connected server.
    pub async fn refresh_tools(&self, name: &str) -> Result<usize, McpRuntimeError> {
        self.ensure_forwarder();
        if self.is_closed() {
            return Err(McpRuntimeError::Closed);
        }
        self.ensure_connected(name)?;
        self.inner
            .manager
            .refresh_tools(name)
            .await
            .map_err(|error| self.map_server_error(name, error))
    }

    pub async fn ping(&self, name: &str) -> Result<Value, McpRuntimeError> {
        self.ensure_forwarder();
        if self.is_closed() {
            return Err(McpRuntimeError::Closed);
        }
        self.ensure_connected(name)?;
        self.inner
            .manager
            .ping(name)
            .await
            .map_err(|error| self.map_server_error(name, error))
    }

    // ---------------------------------------------------------------------
    // Trust management
    // ---------------------------------------------------------------------

    /// Current workspace trust review for a server (present for workspace declarations).
    pub fn trust_review(&self, server_name: &str) -> Option<WorkspaceMcpTrustReview> {
        self.inner
            .manager
            .status(server_name)
            .and_then(|status| status.workspace_trust)
    }

    fn workspace_review(
        &self,
        server_name: &str,
    ) -> Result<(McpServerEntry, WorkspaceMcpTrustReview), McpRuntimeError> {
        let entry = self
            .inner
            .registered_entry(server_name)
            .ok_or_else(|| McpRuntimeError::ServerNotFound(server_name.to_string()))?;
        if entry.origin.source_kind != ServerSourceKind::Workspace {
            return Err(McpRuntimeError::Config(format!(
                "MCP server `{server_name}` is not workspace-scoped"
            )));
        }
        let policy = self.inner.trust.as_ref().ok_or_else(|| {
            McpRuntimeError::Unsupported(
                "workspace MCP trust store is not managed by this runtime (custom trust gate injected)"
                    .to_string(),
            )
        })?;
        let review = policy.review(server_name, &entry.config);
        Ok((entry, review))
    }

    /// Persist or revoke trust for an exact workspace declaration digest. Re-adding the
    /// server makes the manager re-evaluate trust immediately: revoking tears down a live
    /// connection (fail closed), granting resets the server to disconnected until started.
    pub fn set_workspace_trust(
        &self,
        server_name: &str,
        declaration_digest: &str,
        trusted: bool,
    ) -> Result<WorkspaceMcpTrustReview, McpRuntimeError> {
        if self.is_closed() {
            return Err(McpRuntimeError::Closed);
        }
        let (entry, review) = self.workspace_review(server_name)?;
        if review.declaration_digest != declaration_digest {
            return Err(McpRuntimeError::TrustDeclarationChanged {
                server: server_name.to_string(),
            });
        }
        let policy = self.inner.trust.as_ref().ok_or_else(|| {
            McpRuntimeError::Unsupported("workspace MCP trust unavailable".into())
        })?;
        policy.decide(server_name, declaration_digest, trusted)?;
        let updated = policy.review(server_name, &entry.config);
        if updated.trusted != review.trusted {
            self.inner
                .manager
                .add_server(server_name.to_string(), entry.config.clone())?;
        }
        Ok(updated)
    }

    /// Grant trust for the server's current declaration digest.
    pub fn grant_workspace_trust(
        &self,
        server_name: &str,
    ) -> Result<WorkspaceMcpTrustReview, McpRuntimeError> {
        let (_, review) = self.workspace_review(server_name)?;
        self.set_workspace_trust(server_name, &review.declaration_digest, true)
    }

    /// Revoke trust for the server's current declaration digest.
    pub fn revoke_workspace_trust(
        &self,
        server_name: &str,
    ) -> Result<WorkspaceMcpTrustReview, McpRuntimeError> {
        let (_, review) = self.workspace_review(server_name)?;
        self.set_workspace_trust(server_name, &review.declaration_digest, false)
    }

    // ---------------------------------------------------------------------
    // Tools
    // ---------------------------------------------------------------------

    /// All tools from currently connected servers (`mcp__<server>__<tool>` names).
    pub fn list_tools(&self) -> Vec<McpToolDescriptor> {
        self.inner.manager.list_tools()
    }

    /// Model-visible tools only (`visibility` contains `model`).
    pub fn list_model_tools(&self) -> Vec<McpToolDescriptor> {
        self.inner.manager.list_visible_tools()
    }

    /// Cached tools of one connected server (empty when not connected).
    pub fn server_tools(&self, name: &str) -> Vec<McpToolDescriptor> {
        self.inner.manager.server_tools(name)
    }

    /// Find a connected tool by its qualified `mcp__<server>__<tool>` name.
    pub fn find_tool(&self, qualified_name: &str) -> Option<McpToolDescriptor> {
        self.inner
            .manager
            .list_tools()
            .into_iter()
            .find(|descriptor| descriptor.name == qualified_name)
    }

    fn unavailable_tool_error(&self, qualified_name: &str) -> McpRuntimeError {
        let Some(rest) = qualified_name.strip_prefix("mcp__") else {
            return McpRuntimeError::InvalidToolName(qualified_name.to_string());
        };
        let Some((server_part, tool_part)) = rest.split_once("__") else {
            return McpRuntimeError::InvalidToolName(qualified_name.to_string());
        };
        // Sanitized server/tool segments never contain `__`, so any extra separator means the
        // caller passed a malformed qualified name.
        if server_part.is_empty() || tool_part.is_empty() || tool_part.contains("__") {
            return McpRuntimeError::InvalidToolName(qualified_name.to_string());
        }
        let matched_server = self
            .server_names()
            .into_iter()
            .find(|name| witcode_mcp::sanitize_mcp_name_part(name) == server_part);
        let Some(server) = matched_server else {
            return McpRuntimeError::ServerNotFound(server_part.to_string());
        };
        if let Some(status) = self.inner.manager.status(&server) {
            if !status.is_connected() {
                return Self::status_error(&server, &status);
            }
            return McpRuntimeError::ToolNotFound(qualified_name.to_string());
        }
        McpRuntimeError::ServerNotFound(server)
    }

    fn map_server_error(&self, server: &str, error: McpError) -> McpRuntimeError {
        match error {
            McpError::ServerNotFound(name) => McpRuntimeError::ServerNotFound(name),
            McpError::ServerNotConnected(_) => {
                self.current_status_error(server).unwrap_or_else(|| {
                    McpRuntimeError::ServerNotConnected {
                        server: server.to_string(),
                        status: "disconnected".to_string(),
                    }
                })
            }
            McpError::NotSupported(message) => McpRuntimeError::Unsupported(message),
            other => McpRuntimeError::Mcp(other),
        }
    }

    fn map_tool_call_error(
        &self,
        qualified_name: &str,
        descriptor: &McpToolDescriptor,
        error: McpError,
    ) -> McpRuntimeError {
        match error {
            McpError::Timeout { timeout_ms, .. } => McpRuntimeError::Timeout {
                tool: qualified_name.to_string(),
                timeout_ms,
            },
            McpError::Cancelled { reason, .. } => McpRuntimeError::Cancelled {
                tool: qualified_name.to_string(),
                reason,
            },
            McpError::ServerNotFound(server) => McpRuntimeError::ServerNotFound(server),
            McpError::ServerNotConnected(_) => {
                let server = descriptor.server_name.clone();
                self.current_status_error(&server)
                    .unwrap_or(McpRuntimeError::ServerNotConnected {
                        server,
                        status: "disconnected".to_string(),
                    })
            }
            McpError::NotSupported(message) => McpRuntimeError::Unsupported(message),
            other => McpRuntimeError::Mcp(other),
        }
    }

    /// Call a tool by qualified name (`mcp__<server>__<tool>`) with optional cancellation.
    pub async fn call_tool(
        &self,
        qualified_name: &str,
        arguments: Value,
        cancel: Option<witcode_mcp::CancelToken>,
    ) -> Result<CallToolResult, McpRuntimeError> {
        self.call_tool_with_options(
            qualified_name,
            arguments,
            McpCallOptions {
                cancel,
                ..McpCallOptions::default()
            },
        )
        .await
    }

    /// Call a tool by qualified name with explicit timeout/progress/meta/cancel options.
    pub async fn call_tool_with_options(
        &self,
        qualified_name: &str,
        arguments: Value,
        options: McpCallOptions,
    ) -> Result<CallToolResult, McpRuntimeError> {
        self.ensure_forwarder();
        if self.is_closed() {
            return Err(McpRuntimeError::Closed);
        }
        let Some(descriptor) = self.find_tool(qualified_name) else {
            return Err(self.unavailable_tool_error(qualified_name));
        };
        let arguments = match arguments {
            Value::Object(map) => map,
            Value::Null => Map::new(),
            other => {
                return Err(McpRuntimeError::InvalidArguments {
                    tool: qualified_name.to_string(),
                    message: format!(
                        "arguments must be a JSON object, got {}",
                        json_type_name(&other)
                    ),
                })
            }
        };
        let call_options = CallToolOptions {
            timeout_ms: options.timeout_ms,
            cancel: options.cancel,
            on_progress: options.on_progress,
            meta: options.meta,
            reset_timeout_on_progress: options.reset_timeout_on_progress,
            retry_on_reconnect: options.retry_on_reconnect,
        };
        self.inner
            .manager
            .call_tool_on(
                &descriptor.server_name,
                &descriptor.tool_name,
                arguments,
                call_options,
            )
            .await
            .map_err(|error| self.map_tool_call_error(qualified_name, &descriptor, error))
    }

    /// Call a tool by raw server/tool names (qualified name derived via `witcode-mcp` naming).
    pub async fn call_tool_on(
        &self,
        server_name: &str,
        tool_name: &str,
        arguments: Value,
        options: McpCallOptions,
    ) -> Result<CallToolResult, McpRuntimeError> {
        let qualified_name = witcode_mcp::to_mcp_tool_name(server_name, tool_name);
        self.call_tool_with_options(&qualified_name, arguments, options)
            .await
    }

    // ---------------------------------------------------------------------
    // Resources / prompts
    // ---------------------------------------------------------------------

    pub async fn list_resources(&self, server: &str) -> Result<Vec<Resource>, McpRuntimeError> {
        self.ensure_forwarder();
        if self.is_closed() {
            return Err(McpRuntimeError::Closed);
        }
        self.ensure_connected(server)?;
        self.inner
            .manager
            .list_resources(server)
            .await
            .map_err(|error| self.map_server_error(server, error))
    }

    pub async fn list_resources_page(
        &self,
        server: &str,
        cursor: Option<&str>,
    ) -> Result<ListResourcesResult, McpRuntimeError> {
        self.ensure_forwarder();
        if self.is_closed() {
            return Err(McpRuntimeError::Closed);
        }
        self.ensure_connected(server)?;
        self.inner
            .manager
            .list_resources_page(server, cursor)
            .await
            .map_err(|error| self.map_server_error(server, error))
    }

    pub async fn list_resource_templates(
        &self,
        server: &str,
    ) -> Result<Vec<ResourceTemplate>, McpRuntimeError> {
        self.ensure_forwarder();
        if self.is_closed() {
            return Err(McpRuntimeError::Closed);
        }
        self.ensure_connected(server)?;
        self.inner
            .manager
            .list_resource_templates(server)
            .await
            .map_err(|error| self.map_server_error(server, error))
    }

    pub async fn list_resource_templates_page(
        &self,
        server: &str,
        cursor: Option<&str>,
    ) -> Result<ListResourceTemplatesResult, McpRuntimeError> {
        self.ensure_forwarder();
        if self.is_closed() {
            return Err(McpRuntimeError::Closed);
        }
        self.ensure_connected(server)?;
        self.inner
            .manager
            .list_resource_templates_page(server, cursor)
            .await
            .map_err(|error| self.map_server_error(server, error))
    }

    pub async fn read_resource(
        &self,
        server: &str,
        uri: &str,
    ) -> Result<ReadResourceResult, McpRuntimeError> {
        self.ensure_forwarder();
        if self.is_closed() {
            return Err(McpRuntimeError::Closed);
        }
        self.ensure_connected(server)?;
        self.inner
            .manager
            .read_resource(server, uri)
            .await
            .map_err(|error| self.map_server_error(server, error))
    }

    pub async fn list_prompts(&self, server: &str) -> Result<Vec<Prompt>, McpRuntimeError> {
        self.ensure_forwarder();
        if self.is_closed() {
            return Err(McpRuntimeError::Closed);
        }
        self.ensure_connected(server)?;
        self.inner
            .manager
            .list_prompts(server)
            .await
            .map_err(|error| self.map_server_error(server, error))
    }

    pub async fn get_prompt(
        &self,
        server: &str,
        name: &str,
        arguments: Option<std::collections::BTreeMap<String, String>>,
    ) -> Result<GetPromptResult, McpRuntimeError> {
        self.ensure_forwarder();
        if self.is_closed() {
            return Err(McpRuntimeError::Closed);
        }
        self.ensure_connected(server)?;
        self.inner
            .manager
            .get_prompt(server, name, arguments)
            .await
            .map_err(|error| self.map_server_error(server, error))
    }
}

fn resolve_config_paths(
    options: &McpRuntimeOptions,
    working_directory: &Path,
) -> Result<McpConfigPaths, McpRuntimeError> {
    if let Some(paths) = &options.config_paths {
        return Ok(paths.clone());
    }
    if let Some(witcode_paths) = &options.witcode_paths {
        return Ok(McpConfigPaths::from_witcode_paths(
            witcode_paths,
            Some(working_directory),
        ));
    }
    let witcode_paths = witcode_storage::paths::WitcodePaths::from_env().map_err(|error| {
        McpRuntimeError::Config(format!("failed to resolve WitCode data paths: {error}"))
    })?;
    Ok(McpConfigPaths::from_witcode_paths(
        &witcode_paths,
        Some(working_directory),
    ))
}

fn map_manager_event(inner: &RuntimeInner, event: McpManagerEvent) -> Option<McpRuntimeEvent> {
    match event {
        McpManagerEvent::StatusChanged { name, status } => {
            let descriptor = inner.descriptor_for(&name, Some(&status))?;
            Some(McpRuntimeEvent::ServerStatusChanged {
                name,
                status,
                descriptor: Box::new(descriptor),
            })
        }
        McpManagerEvent::ToolsChanged { name, tool_count } => {
            let tools = inner.manager.server_tools(&name);
            Some(McpRuntimeEvent::ToolsChanged {
                name,
                tool_count,
                tools,
            })
        }
        McpManagerEvent::ResourceUpdated { name, uri } => {
            Some(McpRuntimeEvent::ResourceUpdated { name, uri })
        }
        McpManagerEvent::ResourceListChanged { name } => {
            Some(McpRuntimeEvent::ResourceListChanged { name })
        }
        McpManagerEvent::LoggingMessage {
            name,
            level,
            logger,
            data,
        } => Some(McpRuntimeEvent::LoggingMessage {
            name,
            level,
            logger,
            data,
        }),
        McpManagerEvent::Notification { name, method } => {
            Some(McpRuntimeEvent::Notification { name, method })
        }
    }
}

fn json_type_name(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}
