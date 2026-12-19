//! In-memory [`SourceServerTransport`] used by tests and ephemeral hosts.
//!
//! Every call is recorded, success/failure can be injected per operation, and
//! no real network or external binary is touched.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::json;

use crate::compat::CompatibilityManifest;
use crate::error::{ServiceError, ServiceResult};
use crate::model::{DeclaredWorkspaceInput, ServerIdentity, ServerInfo};
use crate::transport::{
    BoxFuture, DaemonStatus, ExecResult, IngressInfo, InstallOrUpdateOptions, ProbeResult,
    ReleaseAsset, ResolvedTarget, SourceServerTransport, TransportContext,
};

pub const DEFAULT_MEMORY_SERVER_ID: &str = "11111111-1111-4111-8111-111111111111";
pub const DEFAULT_MEMORY_INGRESS_TOKEN: &str = "memory-ingress-token";
pub const DEFAULT_MEMORY_PORT: u16 = 41234;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TransportCall {
    Probe {
        kind: String,
    },
    InstallOrUpdate {
        kind: String,
        version: String,
        force: bool,
        allow_downgrade: bool,
    },
    EnsureDaemon {
        kind: String,
    },
    Handshake {
        kind: String,
        port: u16,
    },
    Exec {
        kind: String,
        argv: Vec<String>,
    },
    ReadFile {
        kind: String,
        path: String,
    },
    Upload {
        kind: String,
        local_path: String,
        remote_path: String,
    },
    PrepareConversationWorkspace {
        kind: String,
    },
}

#[derive(Debug)]
struct MemoryTransportInner {
    probe: ProbeResult,
    probe_error: Option<ServiceError>,
    probe_delay_ms: u64,
    daemon: IngressInfo,
    daemon_error: Option<ServiceError>,
    handshake: ServerInfo,
    handshake_error: Option<ServiceError>,
    install_error: Option<ServiceError>,
    conversation_workspace_path: String,
    conversation_workspace_error: Option<ServiceError>,
    exec_error: Option<ServiceError>,
    exec_results: VecDeque<ExecResult>,
    default_exec_result: ExecResult,
    files: HashMap<String, Vec<u8>>,
    calls: Vec<TransportCall>,
}

fn default_probe() -> ProbeResult {
    ProbeResult {
        platform: "linux".to_owned(),
        arch: "x64".to_owned(),
        installed: true,
        install_path: Some("~/.witcode/server".to_owned()),
        installed_version: Some(env!("CARGO_PKG_VERSION").to_owned()),
        installed_archive_sha256: None,
        downgraded_from: None,
        daemon_status: None,
    }
}

fn default_daemon() -> IngressInfo {
    IngressInfo {
        port: DEFAULT_MEMORY_PORT,
        ingress_token: DEFAULT_MEMORY_INGRESS_TOKEN.to_owned(),
        reused_probe_status: false,
    }
}

pub fn default_server_info(server_id: &str) -> ServerInfo {
    let version = env!("CARGO_PKG_VERSION").to_owned();
    ServerInfo {
        server_id: server_id.to_owned(),
        name: None,
        version: version.clone(),
        protocol_version: 1,
        auth_required: true,
        workspaces: vec![DeclaredWorkspaceInput {
            path: "/workspace/project".to_owned(),
            label: Some("project".to_owned()),
            workspace_identity: None,
        }],
        compatibility: Some(CompatibilityManifest::new(
            version.clone(),
            env!("CARGO_PKG_VERSION"),
        )),
        migration_failed_path_count: Some(0),
        identity: Some(ServerIdentity {
            os_user: "tester".to_owned(),
            hostname: "devbox".to_owned(),
        }),
        capabilities: json!({
            "desktopContinuous": true,
            "websocketRpc": true,
            "processResourceTelemetry": true,
            "remoteConversationTelemetry": true,
        }),
    }
}

fn default_exec_result() -> ExecResult {
    ExecResult {
        exit_code: 0,
        stdout: "{\"ok\":true}\n".to_owned(),
        stderr: String::new(),
    }
}

impl Default for MemoryTransportInner {
    fn default() -> Self {
        Self {
            probe: default_probe(),
            probe_error: None,
            probe_delay_ms: 0,
            daemon: default_daemon(),
            daemon_error: None,
            handshake: default_server_info(DEFAULT_MEMORY_SERVER_ID),
            handshake_error: None,
            install_error: None,
            conversation_workspace_path: "/home/tester/.witcode/workspace/default".to_owned(),
            conversation_workspace_error: None,
            exec_error: None,
            exec_results: VecDeque::new(),
            default_exec_result: default_exec_result(),
            files: HashMap::new(),
            calls: Vec::new(),
        }
    }
}

/// Configurable in-memory transport.
#[derive(Clone)]
pub struct MemorySourceServerTransport {
    inner: Arc<Mutex<MemoryTransportInner>>,
}

impl Default for MemorySourceServerTransport {
    fn default() -> Self {
        Self::new()
    }
}

impl MemorySourceServerTransport {
    pub fn new() -> Self {
        Self {
            inner: Arc::new(Mutex::new(MemoryTransportInner::default())),
        }
    }

    fn with_inner(&self, mutate: impl FnOnce(&mut MemoryTransportInner)) -> Self {
        {
            let mut inner = self.lock();
            mutate(&mut inner);
        }
        self.clone()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, MemoryTransportInner> {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub fn with_probe(&self, probe: ProbeResult) -> Self {
        self.with_inner(|inner| inner.probe = probe)
    }

    pub fn with_probe_error(&self, error: ServiceError) -> Self {
        self.with_inner(|inner| inner.probe_error = Some(error))
    }

    pub fn with_probe_delay_ms(&self, delay_ms: u64) -> Self {
        self.with_inner(|inner| inner.probe_delay_ms = delay_ms)
    }

    pub fn with_daemon(&self, daemon: IngressInfo) -> Self {
        self.with_inner(|inner| inner.daemon = daemon)
    }

    pub fn with_daemon_error(&self, error: ServiceError) -> Self {
        self.with_inner(|inner| inner.daemon_error = Some(error))
    }

    pub fn with_handshake(&self, handshake: ServerInfo) -> Self {
        self.with_inner(|inner| inner.handshake = handshake)
    }

    pub fn with_handshake_error(&self, error: ServiceError) -> Self {
        self.with_inner(|inner| inner.handshake_error = Some(error))
    }

    pub fn with_install_error(&self, error: ServiceError) -> Self {
        self.with_inner(|inner| inner.install_error = Some(error))
    }

    pub fn with_conversation_workspace_path(&self, path: impl Into<String>) -> Self {
        self.with_inner(|inner| inner.conversation_workspace_path = path.into())
    }

    pub fn with_conversation_workspace_error(&self, error: ServiceError) -> Self {
        self.with_inner(|inner| inner.conversation_workspace_error = Some(error))
    }

    pub fn with_exec_error(&self, error: ServiceError) -> Self {
        self.with_inner(|inner| inner.exec_error = Some(error))
    }

    pub fn with_exec_results(&self, results: Vec<ExecResult>) -> Self {
        self.with_inner(|inner| {
            inner.exec_results = results.into();
        })
    }

    pub fn with_default_exec_result(&self, result: ExecResult) -> Self {
        self.with_inner(|inner| inner.default_exec_result = result)
    }

    pub fn push_exec_result(&self, result: ExecResult) {
        self.lock().exec_results.push_back(result);
    }

    pub fn set_file(&self, path: &str, content: Vec<u8>) {
        self.lock().files.insert(path.to_owned(), content);
    }

    pub fn file(&self, path: &str) -> Option<Vec<u8>> {
        self.lock().files.get(path).cloned()
    }

    pub fn calls(&self) -> Vec<TransportCall> {
        self.lock().calls.clone()
    }

    pub fn clear_calls(&self) {
        self.lock().calls.clear();
    }
}

fn kind_of(target: &ResolvedTarget) -> String {
    target.kind().to_owned()
}

impl SourceServerTransport for MemorySourceServerTransport {
    fn probe<'a>(
        &'a self,
        target: &'a ResolvedTarget,
        context: TransportContext,
    ) -> BoxFuture<'a, ServiceResult<ProbeResult>> {
        let inner = Arc::clone(&self.inner);
        let kind = kind_of(target);
        Box::pin(async move {
            context.throw_if_aborted()?;
            let (result, delay) = {
                let mut state = inner
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                state.calls.push(TransportCall::Probe { kind });
                if let Some(error) = &state.probe_error {
                    return Err(error.clone());
                }
                (state.probe.clone(), state.probe_delay_ms)
            };
            if delay > 0 {
                tokio::time::sleep(Duration::from_millis(delay)).await;
            }
            context.throw_if_aborted()?;
            Ok(result)
        })
    }

    fn install_or_update<'a>(
        &'a self,
        target: &'a ResolvedTarget,
        release: &'a ReleaseAsset,
        options: InstallOrUpdateOptions,
        context: TransportContext,
    ) -> BoxFuture<'a, ServiceResult<()>> {
        let inner = Arc::clone(&self.inner);
        let kind = kind_of(target);
        let version = release.version.clone();
        Box::pin(async move {
            context.throw_if_aborted()?;
            let mut state = inner
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            state.calls.push(TransportCall::InstallOrUpdate {
                kind,
                version,
                force: options.force,
                allow_downgrade: options.allow_downgrade,
            });
            if let Some(error) = &state.install_error {
                return Err(error.clone());
            }
            state.probe.installed = true;
            state.probe.installed_version = Some(release.version.clone());
            context.log(
                "install",
                format!("Source Server {} installed", release.version),
                None,
                None,
            );
            Ok(())
        })
    }

    fn ensure_daemon<'a>(
        &'a self,
        target: &'a ResolvedTarget,
        _observed_status: Option<DaemonStatus>,
        context: TransportContext,
    ) -> BoxFuture<'a, ServiceResult<IngressInfo>> {
        let inner = Arc::clone(&self.inner);
        let kind = kind_of(target);
        Box::pin(async move {
            context.throw_if_aborted()?;
            let mut state = inner
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            state.calls.push(TransportCall::EnsureDaemon { kind });
            if let Some(error) = &state.daemon_error {
                return Err(error.clone());
            }
            Ok(state.daemon.clone())
        })
    }

    fn handshake<'a>(
        &'a self,
        target: &'a ResolvedTarget,
        ingress: &'a IngressInfo,
        context: TransportContext,
    ) -> BoxFuture<'a, ServiceResult<ServerInfo>> {
        let inner = Arc::clone(&self.inner);
        let kind = kind_of(target);
        let port = ingress.port;
        Box::pin(async move {
            context.throw_if_aborted()?;
            let mut state = inner
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            state.calls.push(TransportCall::Handshake { kind, port });
            if let Some(error) = &state.handshake_error {
                return Err(error.clone());
            }
            Ok(state.handshake.clone())
        })
    }

    fn exec<'a>(
        &'a self,
        target: &'a ResolvedTarget,
        argv: Vec<String>,
        context: TransportContext,
    ) -> BoxFuture<'a, ServiceResult<ExecResult>> {
        let inner = Arc::clone(&self.inner);
        let kind = kind_of(target);
        Box::pin(async move {
            context.throw_if_aborted()?;
            let mut state = inner
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            state.calls.push(TransportCall::Exec {
                kind,
                argv: argv.clone(),
            });
            if let Some(error) = &state.exec_error {
                return Err(error.clone());
            }
            let result = state
                .exec_results
                .pop_front()
                .unwrap_or_else(|| state.default_exec_result.clone());
            Ok(result)
        })
    }

    fn read_file<'a>(
        &'a self,
        target: &'a ResolvedTarget,
        path: &'a str,
    ) -> BoxFuture<'a, ServiceResult<Vec<u8>>> {
        let inner = Arc::clone(&self.inner);
        let kind = kind_of(target);
        Box::pin(async move {
            let mut state = inner
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            state.calls.push(TransportCall::ReadFile {
                kind,
                path: path.to_owned(),
            });
            state.files.get(path).cloned().ok_or_else(|| {
                ServiceError::new(format!("Remote file not found: {path}"))
                    .with_code(crate::codes::REMOTE_PREFLIGHT_FAILED)
            })
        })
    }

    fn upload<'a>(
        &'a self,
        target: &'a ResolvedTarget,
        local_path: &'a str,
        remote_path: &'a str,
        context: TransportContext,
    ) -> BoxFuture<'a, ServiceResult<()>> {
        let inner = Arc::clone(&self.inner);
        let kind = kind_of(target);
        Box::pin(async move {
            context.throw_if_aborted()?;
            let mut state = inner
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            state.calls.push(TransportCall::Upload {
                kind,
                local_path: local_path.to_owned(),
                remote_path: remote_path.to_owned(),
            });
            let content = std::fs::read(local_path).unwrap_or_default();
            state.files.insert(remote_path.to_owned(), content);
            Ok(())
        })
    }

    fn prepare_conversation_workspace<'a>(
        &'a self,
        target: &'a ResolvedTarget,
        context: TransportContext,
    ) -> BoxFuture<'a, ServiceResult<String>> {
        let inner = Arc::clone(&self.inner);
        let kind = kind_of(target);
        Box::pin(async move {
            context.throw_if_aborted()?;
            let mut state = inner
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            state
                .calls
                .push(TransportCall::PrepareConversationWorkspace { kind });
            if let Some(error) = &state.conversation_workspace_error {
                return Err(error.clone());
            }
            Ok(state.conversation_workspace_path.clone())
        })
    }
}
