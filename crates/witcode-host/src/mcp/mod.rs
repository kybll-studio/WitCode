//! Host-level MCP runtime integration.
//!
//! [`HostMcpRuntime`] owns one [`McpRuntime`] per workspace (lazy, created on
//! first use), starts all configured servers in the background with per-server
//! failure isolation, forwards [`McpRuntimeEvent`]s to host subscribers, and
//! reloads the runtime when the user/workspace MCP config files change on
//! disk (the desktop app writes those files directly, without going through
//! the host).
//!
//! Workspace-scoped servers are only connected after an explicit
//! [`HostMcpRuntime::set_workspace_trust`] grant; until then they stay
//! `untrusted` and their tools are not registered.
//!
//! In addition to the lifecycle it provides the host-injected service ports
//! ([`HostMcpServerWaitPort`], [`HostToolSearchPort`]) and the plugin-UI
//! bridge backend ([`HostMcpPluginUiBackend`]).

mod plugin_ui;
mod ports;

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, Weak};
use std::time::SystemTime;

use serde_json::Value;
use tokio::sync::broadcast;
use tokio::task::JoinHandle;

use witcode_mcp_runtime::{
    McpConfigPaths, McpRuntime, McpRuntimeError, McpRuntimeEvent, McpRuntimeOptions,
    McpRuntimeServerStatus, McpToolBridge, StartAllOutcome, WorkspaceMcpTrustReview,
};
use witcode_shared::PreinstalledEnvironment;
use witcode_storage::paths::WitcodePaths;

use crate::error::{HostError, HostResult};

pub use plugin_ui::HostMcpPluginUiBackend;
pub use ports::{HostMcpServerWaitPort, HostToolSearchPort};

/// Capacity of the host-level MCP event broadcast channel.
const EVENT_CAPACITY: usize = 512;

/// One MCP runtime event forwarded from a workspace runtime, tagged with the
/// workspace it belongs to and the workspace's monotonic tools revision.
///
/// `tools_revision` is incremented on every server-status or tools change, so
/// consumers can cheaply detect stale tool catalogs.
#[derive(Debug, Clone)]
pub struct HostMcpEvent {
    /// Workspace path (lossy UTF-8) this event belongs to.
    pub workspace_path: String,
    /// Monotonic revision of the workspace's status/tools state.
    pub tools_revision: u64,
    /// The underlying runtime event.
    pub event: McpRuntimeEvent,
}

impl HostMcpEvent {
    /// Stable snake_case event kind (see [`McpRuntimeEvent::kind`]).
    pub fn kind(&self) -> &'static str {
        self.event.kind()
    }

    /// Server this event belongs to, when applicable.
    pub fn server_name(&self) -> Option<&str> {
        self.event.server_name()
    }
}

/// Handle to one workspace's live MCP runtime.
#[derive(Clone)]
pub struct HostMcpWorkspaceHandle {
    /// Workspace directory the runtime was created for.
    pub workspace_path: PathBuf,
    /// The underlying `witcode-mcp-runtime` runtime.
    pub runtime: McpRuntime,
    /// Tool bridge for the runtime (queries the live tool catalog).
    pub bridge: McpToolBridge,
}

struct WorkspaceState {
    workspace_path: PathBuf,
    identity: Option<String>,
    fingerprint: ConfigFingerprint,
    runtime: McpRuntime,
    bridge: McpToolBridge,
    started: bool,
    event_task: Option<JoinHandle<()>>,
}

struct WorkspaceEntry {
    revision: AtomicU64,
    state: Mutex<Option<WorkspaceState>>,
}

/// `(path, modified, len)` for every MCP config file that can change a
/// workspace's server catalog.
type ConfigFingerprint = Vec<(PathBuf, Option<(u64, u64)>)>;

/// Host-owned, lazily created MCP runtimes keyed by workspace path.
pub struct HostMcpRuntime {
    paths: WitcodePaths,
    config_paths: Option<McpConfigPaths>,
    preinstalled_environment: Arc<PreinstalledEnvironment>,
    events: broadcast::Sender<HostMcpEvent>,
    workspaces: Mutex<BTreeMap<String, Arc<WorkspaceEntry>>>,
    /// Plugin-UI MCP App 实例登记表（agent 侧归属校验用，按 instance token 索引）。
    plugin_ui_instances: plugin_ui::PluginUiInstanceRegistry,
}

impl HostMcpRuntime {
    /// Creates an idle MCP host runtime. Runtimes are created on first
    /// [`HostMcpRuntime::ensure_workspace`] call.
    pub fn new(paths: WitcodePaths) -> Self {
        let (events, _) = broadcast::channel(EVENT_CAPACITY);
        Self {
            paths,
            config_paths: None,
            preinstalled_environment: Arc::new(PreinstalledEnvironment::default()),
            events,
            workspaces: Mutex::new(BTreeMap::new()),
            plugin_ui_instances: plugin_ui::PluginUiInstanceRegistry::default(),
        }
    }

    /// Overrides the MCP config file layout used for every workspace. When not
    /// set the layout is derived from [`WitcodePaths`] (`~/.witcode/cli/config.json`,
    /// `~/.agents/mcp.json`, `<workspace>/.witcode/config.json`,
    /// `<workspace>/.agents/mcp.json`).
    pub fn with_config_paths(mut self, config_paths: McpConfigPaths) -> Self {
        self.config_paths = Some(config_paths);
        self
    }

    /// Injects the installer-backed environment snapshot into stdio MCP children.
    pub fn with_preinstalled_environment(
        mut self,
        environment: Arc<PreinstalledEnvironment>,
    ) -> Self {
        self.preinstalled_environment = environment;
        self
    }

    /// Subscribes to host-level MCP events (all workspaces).
    pub fn subscribe_events(&self) -> broadcast::Receiver<HostMcpEvent> {
        self.events.subscribe()
    }

    /// Synchronous snapshot of every live MCP tool name currently exposed by
    /// any workspace runtime (empty before a workspace server connects).
    ///
    /// Used by the app-tools reserved-name filter so `apply_tools` never
    /// reports a name as applied when an existing dynamic MCP tool would
    /// shadow it. Reads only the in-memory tool caches (no I/O or startup).
    pub fn live_tool_names(&self) -> HashSet<String> {
        let entries: Vec<Arc<WorkspaceEntry>> = {
            let workspaces = lock(&self.workspaces);
            workspaces.values().cloned().collect()
        };
        let mut names = HashSet::new();
        for entry in entries {
            let state = lock(&entry.state);
            let Some(state) = state.as_ref() else {
                continue;
            };
            for descriptor in state.runtime.list_tools() {
                names.insert(descriptor.name);
            }
        }
        names
    }

    /// Returns the workspace runtime, creating (and starting) it on first use.
    pub async fn ensure_workspace(
        &self,
        workspace_path: &Path,
    ) -> HostResult<HostMcpWorkspaceHandle> {
        self.ensure_workspace_with_identity(workspace_path, None)
            .await
    }

    /// Like [`HostMcpRuntime::ensure_workspace`] but binds the runtime trust
    /// identity (part of the workspace trust declaration digest).
    pub async fn ensure_workspace_with_identity(
        &self,
        workspace_path: &Path,
        workspace_identity: Option<&str>,
    ) -> HostResult<HostMcpWorkspaceHandle> {
        self.ensure_workspace_inner(workspace_path, workspace_identity, false)
            .await
    }

    /// Forces a rebuild of the workspace runtime from the current config files
    /// (the old runtime is shut down in the background). The workspace
    /// identity bound at creation time is preserved.
    ///
    /// Kept for the desktop app's "save MCP config" path (src-tauri writes the
    /// files directly and then asks the host to reload); not called by the
    /// current crate-internal code.
    pub async fn reload_workspace(
        &self,
        workspace_path: &Path,
    ) -> HostResult<HostMcpWorkspaceHandle> {
        self.ensure_workspace_inner(workspace_path, None, true)
            .await
    }

    /// Server statuses for a workspace (started lazily).
    pub async fn server_statuses(
        &self,
        workspace_path: &Path,
        workspace_identity: Option<&str>,
    ) -> HostResult<BTreeMap<String, McpRuntimeServerStatus>> {
        let handle = self
            .ensure_workspace_with_identity(workspace_path, workspace_identity)
            .await?;
        Ok(handle.runtime.server_statuses())
    }

    /// The `{ "statuses": ... }` payload consumed by
    /// `listMcpServerStatuses` in `mode: "connect"` (default): the workspace
    /// runtime is created/started lazily and its live status is returned.
    ///
    /// The payload contains only the strict upstream snapshot fields
    /// (`WitCodeMcpServerStatusSnapshot`): no host/runtime-only enrichment.
    pub async fn statuses_json(
        &self,
        workspace_path: &Path,
        workspace_identity: Option<&str>,
    ) -> HostResult<Value> {
        let handle = self
            .ensure_workspace_with_identity(workspace_path, workspace_identity)
            .await?;
        Ok(handle.runtime.statuses_result_json())
    }

    /// The `{ "statuses": ... }` payload for `mode: "status"`: a read-only
    /// snapshot that never creates a workspace runtime and never triggers
    /// `start_all` (no subprocess/network side effects).
    ///
    /// An existing runtime is queried in memory; otherwise the saved config is
    /// loaded into a temporary runtime only to compute initial statuses
    /// (`untrusted` / `disabled` / `disconnected`).
    pub fn statuses_only_json(
        &self,
        workspace_path: &Path,
        workspace_identity: Option<&str>,
    ) -> HostResult<Value> {
        let requested_identity = normalize_identity(workspace_identity);
        let key = workspace_key(workspace_path);
        let fingerprint = config_fingerprint(&self.effective_config_paths(workspace_path));

        let existing = {
            let workspaces = lock(&self.workspaces);
            workspaces.get(&key).cloned()
        };
        if let Some(entry) = existing {
            let state = lock(&entry.state);
            if let Some(state) = state.as_ref() {
                let identity_matches =
                    match (requested_identity.as_deref(), state.identity.as_deref()) {
                        (Some(requested), Some(current)) => requested == current,
                        (Some(_), None) => false,
                        (None, _) => true,
                    };
                // 只有现存 runtime 与请求的 workspace/身份/配置指纹一致时才复用；
                // 配置已变化时退回只读加载，避免返回过期但看起来“实时”的状态。
                if state.workspace_path == workspace_path
                    && identity_matches
                    && state.fingerprint == fingerprint
                {
                    return Ok(state.runtime.statuses_result_json());
                }
            }
        }

        // 只读加载已保存配置：不写入 workspaces 表、不启动服务器。
        let runtime =
            McpRuntime::load(self.runtime_options(workspace_path, requested_identity.as_deref()))
                .map_err(|error| HostError::Mcp(error.to_string()))?;
        Ok(runtime.statuses_result_json())
    }

    /// Persists or revokes workspace MCP trust. Granting re-evaluates the
    /// server and starts it in the background (trust alone never auto-connects
    /// inside the runtime); revoking tears a live connection down immediately.
    pub async fn set_workspace_trust(
        &self,
        workspace_path: &Path,
        workspace_identity: Option<&str>,
        server_name: &str,
        declaration_digest: &str,
        trusted: bool,
    ) -> HostResult<WorkspaceMcpTrustReview> {
        let handle = self
            .ensure_workspace_with_identity(workspace_path, workspace_identity)
            .await?;
        let review = handle
            .runtime
            .set_workspace_trust(server_name, declaration_digest, trusted)
            .map_err(|error| match error {
                // 保留结构化原因：声明摘要在用户确认前已变化，UI 需要重新读取声明，
                // 不能与“信任存储不可用”混为一谈。
                McpRuntimeError::TrustDeclarationChanged { server } => {
                    HostError::McpTrustDeclarationChanged { server }
                }
                other => HostError::Mcp(other.to_string()),
            })?;
        if trusted {
            let runtime = handle.runtime.clone();
            let server_name = server_name.to_string();
            tokio::spawn(async move {
                if let Err(error) = runtime.start_server(&server_name).await {
                    tracing::warn!(
                        server = %server_name,
                        %error,
                        "trusted MCP server failed to start"
                    );
                }
            });
        }
        Ok(review)
    }

    /// Shuts down every workspace runtime and waits for server processes to
    /// exit. Idempotent.
    pub async fn shutdown(&self) {
        let entries: Vec<Arc<WorkspaceEntry>> = {
            let workspaces = lock(&self.workspaces);
            workspaces.values().cloned().collect()
        };
        for entry in entries {
            let state = lock(&entry.state).take();
            if let Some(state) = state {
                if let Some(task) = state.event_task {
                    task.abort();
                }
                state.runtime.shutdown().await;
            }
        }
    }

    /// Best-effort shutdown for `Drop`: spawns [`HostMcpRuntime::shutdown`]
    /// when a Tokio runtime is available, otherwise aborts the event
    /// forwarders and drops the runtimes (their managers tear down children).
    pub fn schedule_shutdown(self: &Arc<Self>) {
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            let this = Arc::clone(self);
            handle.spawn(async move { this.shutdown().await });
        } else {
            let entries: Vec<Arc<WorkspaceEntry>> = {
                let workspaces = lock(&self.workspaces);
                workspaces.values().cloned().collect()
            };
            for entry in entries {
                if let Some(state) = lock(&entry.state).take() {
                    if let Some(task) = state.event_task {
                        task.abort();
                    }
                }
            }
        }
    }

    async fn ensure_workspace_inner(
        &self,
        workspace_path: &Path,
        workspace_identity: Option<&str>,
        force_reload: bool,
    ) -> HostResult<HostMcpWorkspaceHandle> {
        let workspace_path = workspace_path.to_path_buf();
        let requested_identity = normalize_identity(workspace_identity);
        let key = workspace_key(&workspace_path);
        let fingerprint = config_fingerprint(&self.effective_config_paths(&workspace_path));

        let entry = {
            let mut workspaces = lock(&self.workspaces);
            match workspaces.get(&key) {
                Some(entry) => Arc::clone(entry),
                None => {
                    let entry = Arc::new(WorkspaceEntry {
                        revision: AtomicU64::new(0),
                        state: Mutex::new(None),
                    });
                    workspaces.insert(key, Arc::clone(&entry));
                    entry
                }
            }
        };

        let mut state = lock(&entry.state);
        // The workspace identity is sticky: callers that do not know it (UI
        // status queries, config reloads) must not downgrade a runtime created
        // by an identity-aware caller, because the identity is part of the
        // workspace trust declaration digest.
        let identity = match (requested_identity, state.as_ref()) {
            (Some(identity), _) => Some(identity),
            (None, Some(current)) if current.workspace_path == workspace_path => {
                current.identity.clone()
            }
            (None, _) => None,
        };
        let rebuild = force_reload
            || match state.as_ref() {
                None => true,
                Some(current) => {
                    current.workspace_path != workspace_path
                        || current.identity != identity
                        || current.fingerprint != fingerprint
                }
            };
        if rebuild {
            let runtime =
                McpRuntime::load(self.runtime_options(&workspace_path, identity.as_deref()))
                    .map_err(|error| HostError::Mcp(error.to_string()))?;
            let bridge = McpToolBridge::new(runtime.clone());
            if let Some(previous) = state.take() {
                if let Some(task) = previous.event_task {
                    task.abort();
                }
                let previous_runtime = previous.runtime;
                tokio::spawn(async move { previous_runtime.shutdown().await });
            }
            let event_task = self.spawn_event_forwarder(
                Arc::downgrade(&entry),
                workspace_path.clone(),
                &runtime,
            );
            *state = Some(WorkspaceState {
                workspace_path: workspace_path.clone(),
                identity,
                fingerprint,
                runtime,
                bridge,
                started: false,
                event_task: Some(event_task),
            });
        }
        let state = state
            .as_mut()
            .expect("workspace state is initialized above");
        if !state.started {
            state.started = true;
            let runtime = state.runtime.clone();
            tokio::spawn(async move { start_all(runtime).await });
        }
        Ok(HostMcpWorkspaceHandle {
            workspace_path: state.workspace_path.clone(),
            runtime: state.runtime.clone(),
            bridge: state.bridge.clone(),
        })
    }

    fn spawn_event_forwarder(
        &self,
        entry: Weak<WorkspaceEntry>,
        workspace_path: PathBuf,
        runtime: &McpRuntime,
    ) -> JoinHandle<()> {
        let mut events = runtime.subscribe_events();
        let sender = self.events.clone();
        tokio::spawn(async move {
            loop {
                match events.recv().await {
                    Ok(event) => {
                        let Some(entry) = entry.upgrade() else {
                            break;
                        };
                        if matches!(
                            event,
                            McpRuntimeEvent::ServerStatusChanged { .. }
                                | McpRuntimeEvent::ToolsChanged { .. }
                        ) {
                            entry.revision.fetch_add(1, Ordering::SeqCst);
                        }
                        let payload = HostMcpEvent {
                            workspace_path: workspace_path.to_string_lossy().into_owned(),
                            tools_revision: entry.revision.load(Ordering::SeqCst),
                            event,
                        };
                        let _ = sender.send(payload);
                    }
                    Err(broadcast::error::RecvError::Lagged(skipped)) => {
                        tracing::warn!(
                            skipped,
                            workspace = %workspace_path.display(),
                            "MCP runtime event stream lagged"
                        );
                    }
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
        })
    }

    fn effective_config_paths(&self, workspace_path: &Path) -> McpConfigPaths {
        match &self.config_paths {
            Some(paths) => paths.clone().with_workspace_dir(workspace_path),
            None => McpConfigPaths::from_witcode_paths(&self.paths, Some(workspace_path)),
        }
    }

    fn runtime_options(&self, workspace_path: &Path, identity: Option<&str>) -> McpRuntimeOptions {
        let mut options = McpRuntimeOptions::new()
            .with_working_directory(workspace_path.to_path_buf())
            .with_witcode_paths(self.paths.clone())
            .with_load_config_files(true)
            .with_preinstalled_environment(Arc::clone(&self.preinstalled_environment));
        if let Some(config_paths) = &self.config_paths {
            options =
                options.with_config_paths(config_paths.clone().with_workspace_dir(workspace_path));
        }
        if let Some(identity) = identity {
            options = options.with_workspace_identity(identity);
        }
        options
    }
}

async fn start_all(runtime: McpRuntime) {
    match runtime.start_all().await {
        Ok(StartAllOutcome { errors, .. }) => {
            for (server, error) in errors {
                tracing::warn!(
                    server = %server,
                    %error,
                    "MCP server did not connect"
                );
            }
        }
        Err(error) => {
            tracing::warn!(%error, "MCP start_all failed");
        }
    }
}

fn normalize_identity(identity: Option<&str>) -> Option<String> {
    identity
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
}

fn workspace_key(workspace_path: &Path) -> String {
    workspace_path.to_string_lossy().into_owned()
}

fn config_fingerprint(paths: &McpConfigPaths) -> ConfigFingerprint {
    let mut files = vec![paths.user_config.clone(), paths.user_agents_config.clone()];
    files.extend(paths.workspace_config_paths());
    files
        .into_iter()
        .map(|path| {
            let stamp = std::fs::metadata(&path).ok().and_then(|metadata| {
                let modified = metadata.modified().ok()?;
                let millis = modified
                    .duration_since(SystemTime::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_millis() as u64;
                Some((millis, metadata.len()))
            });
            (path, stamp)
        })
        .collect()
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}
