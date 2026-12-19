//! G8 Phase R2 remote session platform bridge.
//!
//! Wraps `witcode_remote_host::RemoteSessionManager` as the single main-window runtime behind the
//! `connectRemote` / `cancelPendingRemoteConnection` / `bindRemoteWorkspaceSessionContext` /
//! `disposeRemoteSession` / `requestSourceSettingsAttachment` platform methods and forwards the
//! manager's runtime log, session-closed and session-reconnected events to platform subscribers.
//!
//! Production wiring uses the real CLI source-server transport
//! (`witcode_remote::CliSourceServerTransport`) through `SourceServerTransportAdapter` and injects
//! the production endpoint transport, local release resolver and isolated settings-attachment
//! provider. Paths under the application data directory are only used when Tauri resolves them;
//! when a provider cannot be configured (or an endpoint uses a scheme this build cannot serve,
//! such as `https://`) the adapter/manager still fail explicitly and never fabricate a connection
//! or attachment.
//!
//! The production event emitter holds the `AppHandle` in a process-wide bridge while the runtime
//! closures retain only a `Weak` reference, breaking the `AppHandle -> PlatformManager ->
//! RemoteRuntime -> emitter -> AppHandle` reference cycle; shutdown clears manager subscriptions,
//! drops the runtime and releases the bridge.

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};

use serde_json::{json, Value};
use tauri::{AppHandle, Manager};
use witcode_remote::{CliSourceServerTransport, CompatibilityManifest, SourceServerTransport};
use witcode_remote_host::{
    HostExitDetail, LocalReleaseResolver, ProductionServerEndpointTransport,
    ProductionSettingsAttachmentTransport, RemoteSessionManager, RemoteSessionManagerOptions,
    RemoteSessionTransport, SourceServerTransportAdapter, TransportConnection,
    DEFAULT_LOG_CAPACITY,
};

use crate::platform::{emit_platform_event_locked, lock_platform_event_order, PlatformManager};

pub type PlatformEventEmitter = Arc<dyn Fn(&str, Value) + Send + Sync>;

pub const REMOTE_CONNECTION_LOG_EVENT: &str = "onRemoteConnectionLog";
pub const REMOTE_SESSION_CLOSED_EVENT: &str = "onRemoteSessionClosed";
pub const REMOTE_SESSION_RECONNECTED_EVENT: &str = "onRemoteSessionReconnected";

/// Remote session runtime for the main window.
pub struct RemoteRuntime {
    manager: RemoteSessionManager,
    /// Event emitter, dropped by [`RemoteRuntime::teardown`] once subscriptions are cleared.
    emitter: Mutex<Option<PlatformEventEmitter>>,
    /// Mirror of the manager's connection-log ring buffer, updated together with live emission
    /// under the platform event ordering lock so `onRemoteConnectionLog` replay cannot duplicate
    /// or reorder entries relative to live events.
    connection_logs: Arc<Mutex<VecDeque<Value>>>,
}

impl RemoteRuntime {
    /// Builds a runtime over an arbitrary manager-facing transport (tests inject the memory
    /// transport or a mock) and wires the manager event subscriptions to `emitter`.
    ///
    /// The bridge invokes `emitter` while holding the platform event ordering lock; production
    /// emitters must therefore deliver via `emit_platform_event_locked`.
    pub fn from_transport(
        transport: Arc<dyn RemoteSessionTransport>,
        emitter: PlatformEventEmitter,
    ) -> Self {
        let manager = RemoteSessionManager::new(RemoteSessionManagerOptions::new(transport));
        let runtime = Self {
            manager,
            emitter: Mutex::new(Some(emitter)),
            connection_logs: Arc::new(Mutex::new(VecDeque::new())),
        };
        runtime.install_event_bridge();
        runtime
    }

    /// Production runtime: CLI source-server transport via `SourceServerTransportAdapter` with
    /// production providers injected.
    ///
    /// - Server endpoint targets go through [`ProductionServerEndpointTransport`]; plain
    ///   `http://` endpoints are probed over TCP, while `https://`/`wss://` fail closed with an
    ///   explicit TLS-unavailable error because this build has no TLS client.
    /// - Source settings attachments use an isolated local store under
    ///   `<app_data>/remote/settings-attachments`.
    /// - Release install/upgrade resolves from a verified local bundle under
    ///   `<app_data>/remote/releases`; when absent the adapter reports the release unavailable.
    ///
    /// If the Tauri application data directory cannot be resolved the settings/release roots are
    /// left unset so those paths keep failing closed instead of writing to an unexpected location.
    pub fn production(app: AppHandle) -> Self {
        let bridge = install_production_event_bridge(&app);
        let emitter = production_event_emitter(&bridge);
        let app_data = app.path().app_data_dir().ok();
        let settings_root = app_data
            .as_ref()
            .map(|dir| dir.join("remote").join("settings-attachments"));
        let releases_root = app_data
            .as_ref()
            .map(|dir| dir.join("remote").join("releases"));
        let adapter = production_adapter(
            Arc::new(CliSourceServerTransport::new()),
            settings_root,
            releases_root,
        );
        Self::from_transport(adapter, emitter)
    }

    fn install_event_bridge(&self) {
        let Some(emitter) = self
            .emitter
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
        else {
            return;
        };
        let log_emitter = Arc::clone(&emitter);
        let log_mirror = Arc::clone(&self.connection_logs);
        self.manager
            .subscribe_connection_log(Arc::new(move |entry| {
                let Ok(value) = serde_json::to_value(entry) else {
                    return;
                };
                // Mirror update and live emission share one critical section with
                // `subscribe_platform_event` so replays and live events never overlap/duplicate.
                let _order = lock_platform_event_order();
                {
                    let mut logs = log_mirror
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    while logs.len() >= DEFAULT_LOG_CAPACITY {
                        logs.pop_front();
                    }
                    logs.push_back(value.clone());
                }
                log_emitter(REMOTE_CONNECTION_LOG_EVENT, value);
            }));
        let closed_emitter = Arc::clone(&emitter);
        self.manager
            .subscribe_session_closed(Arc::new(move |event| {
                if let Ok(value) = serde_json::to_value(event) {
                    let _order = lock_platform_event_order();
                    closed_emitter(REMOTE_SESSION_CLOSED_EVENT, value);
                }
            }));
        let reconnected_emitter = Arc::clone(&emitter);
        self.manager
            .subscribe_session_reconnected(Arc::new(move |event| {
                if let Ok(value) = serde_json::to_value(event) {
                    let _order = lock_platform_event_order();
                    reconnected_emitter(REMOTE_SESSION_RECONNECTED_EVENT, value);
                }
            }));
    }

    /// Serialized ring-buffer snapshot of runtime connection logs (oldest → newest), used to
    /// replay recent entries when `onRemoteConnectionLog` subscriptions register.
    pub fn connection_logs(&self) -> Vec<Value> {
        let logs = self
            .connection_logs
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        logs.iter().cloned().collect()
    }

    /// `connectRemote` dispatch. Always resolves to the contract result object (invalid input is
    /// reported as a structured failure, never a transaction that touches the transport).
    pub async fn connect_remote(
        &self,
        target: Value,
        request_id: Option<String>,
        context: Option<Value>,
    ) -> Value {
        let result = self
            .manager
            .connect_remote_json(&target, request_id, context.as_ref())
            .await;
        serde_json::to_value(result).unwrap_or_else(|error| {
            json!({
                "success": false,
                "error": format!("failed to serialize remote connection result: {error}"),
                "retryable": false,
            })
        })
    }

    /// `cancelPendingRemoteConnection` dispatch.
    pub fn cancel_pending_remote_connection(&self, request_id: Option<&str>) {
        self.manager.cancel_pending_remote_connection(request_id);
    }

    /// `bindRemoteWorkspaceSessionContext` dispatch. Returns the contract's untagged structured
    /// IPC result (`{success:true,result}` or `{success:false,error,reasonCode?,retryable?}`).
    pub fn bind_remote_workspace_session_context(&self, context: &Value) -> Value {
        let result = self
            .manager
            .bind_remote_workspace_session_context_json(context);
        serde_json::to_value(result).unwrap_or_else(|error| {
            json!({
                "success": false,
                "error": format!("failed to serialize remote workspace bind result: {error}"),
                "retryable": false,
            })
        })
    }

    /// `disposeRemoteSession` dispatch. Unknown ids are idempotent no-ops.
    pub async fn dispose_remote_session(&self, session_id: &str) -> Result<(), String> {
        self.manager
            .dispose_remote_session(session_id)
            .await
            .map_err(|error| error.message)
    }

    /// `requestSourceSettingsAttachment` dispatch. Unsupported capabilities / missing provider
    /// return explicit errors; no attachment id is ever fabricated.
    pub async fn request_source_settings_attachment(
        &self,
        source_server_id: &str,
    ) -> Result<Value, String> {
        let result = self
            .manager
            .request_source_settings_attachment(source_server_id)
            .await
            .map_err(|error| error.message)?;
        serde_json::to_value(result)
            .map_err(|error| format!("failed to serialize source settings attachment: {error}"))
    }

    /// Host-driven transport monitor entry: reports a host exit and emits `onRemoteSessionClosed`
    /// through the manager subscription bridge.
    pub async fn handle_host_exit(
        &self,
        session_id: &str,
        detail: HostExitDetail,
    ) -> Option<Value> {
        let event = self.manager.handle_host_exit(session_id, detail).await?;
        serde_json::to_value(event).ok()
    }

    /// Host-driven reconnect entry: rotates the logical session id and emits
    /// `onRemoteSessionReconnected` through the manager subscription bridge.
    pub fn handle_session_reconnected(
        &self,
        previous_session_id: &str,
        connection: Option<TransportConnection>,
    ) -> Result<Option<Value>, String> {
        let event = self
            .manager
            .handle_session_reconnected(previous_session_id, connection)
            .map_err(|error| error.message)?;
        Ok(event.and_then(|event| serde_json::to_value(event).ok()))
    }

    /// Shuts down the remote session manager: releases every logical session, settings
    /// attachment and transport connection. Idempotent; individual release/close failures are
    /// logged by the manager and do not stop the remaining cleanup.
    pub async fn shutdown(&self) {
        self.manager.shutdown().await;
    }

    /// Clears manager event subscriptions and releases the runtime emitter so no bridge state
    /// survives runtime teardown. Idempotent.
    pub fn teardown(&self) {
        self.manager.clear_subscriptions();
        let mut emitter = self
            .emitter
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *emitter = None;
    }
}

impl Drop for RemoteRuntime {
    fn drop(&mut self) {
        self.teardown();
    }
}

/// Strong `AppHandle` holder for the production event emitter. It lives in a process-wide static
/// so `RemoteRuntime` closures only retain a `Weak` reference, breaking the
/// `AppHandle -> PlatformManager -> RemoteRuntime -> emitter -> AppHandle` cycle.
struct ProductionEventBridge {
    app: AppHandle,
}

static PRODUCTION_EVENT_BRIDGE: Mutex<Option<Arc<ProductionEventBridge>>> = Mutex::new(None);
static REMOTE_SHUTDOWN_LOCK: OnceLock<tauri::async_runtime::Mutex<()>> = OnceLock::new();

fn install_production_event_bridge(app: &AppHandle) -> Arc<ProductionEventBridge> {
    let mut slot = PRODUCTION_EVENT_BRIDGE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some(existing) = slot.as_ref() {
        return Arc::clone(existing);
    }
    let bridge = Arc::new(ProductionEventBridge { app: app.clone() });
    *slot = Some(Arc::clone(&bridge));
    bridge
}

fn production_event_emitter(bridge: &Arc<ProductionEventBridge>) -> PlatformEventEmitter {
    let bridge = Arc::downgrade(bridge);
    Arc::new(move |event, payload| {
        let Some(bridge) = bridge.upgrade() else {
            return;
        };
        let app = &bridge.app;
        let Some(manager) = app.try_state::<PlatformManager>() else {
            return;
        };
        // Bridge handlers hold the platform event ordering lock across snapshot updates and
        // emission, so deliver directly without re-acquiring it.
        emit_platform_event_locked(app, &manager, event, payload);
    })
}

/// Releases the process-wide production event bridge (including the strong `AppHandle` it
/// holds). Called after remote runtime teardown; safe to call repeatedly.
pub fn release_production_event_bridge() {
    let mut slot = PRODUCTION_EVENT_BRIDGE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    *slot = None;
}

fn production_adapter(
    source_transport: Arc<dyn SourceServerTransport>,
    settings_root: Option<PathBuf>,
    releases_root: Option<PathBuf>,
) -> Arc<dyn RemoteSessionTransport> {
    let version = env!("CARGO_PKG_VERSION");
    let mut adapter = SourceServerTransportAdapter::new(source_transport)
        .with_compatibility_manifest(CompatibilityManifest::new(version, version))
        .with_server_endpoint_transport(Arc::new(ProductionServerEndpointTransport::new()));
    if let Some(root) = settings_root {
        adapter = adapter.with_settings_attachment_transport(Arc::new(
            ProductionSettingsAttachmentTransport::new(root),
        ));
    }
    if let Some(root) = releases_root {
        adapter = adapter.with_release_resolver(LocalReleaseResolver::new(root).into_resolver());
    }
    Arc::new(adapter)
}

/// Returns the main-window remote runtime, lazily creating it on first use.
pub fn runtime_for(app: &AppHandle) -> Arc<RemoteRuntime> {
    let state = app.state::<PlatformManager>();
    if let Some(runtime) = state.lock().remote.clone() {
        return runtime;
    }
    let candidate = Arc::new(RemoteRuntime::production(app.clone()));
    let mut inner = state.lock();
    Arc::clone(inner.remote.get_or_insert(candidate))
}

/// Shuts down the main-window remote runtime if it has already been created. Does not lazily
/// create a runtime; safe to call from exit/window-destroyed hooks and safe to call repeatedly.
pub async fn shutdown_runtime_for<R: tauri::Runtime>(app: &AppHandle<R>) {
    // Use `try_state`: exit hooks can run after state teardown and must not panic.
    match app.try_state::<PlatformManager>() {
        Some(manager) => shutdown_runtime_in(Some(&manager)).await,
        None => shutdown_runtime_in(None).await,
    }
}

async fn shutdown_runtime_in(manager: Option<&PlatformManager>) {
    // Serialize concurrent window-destroyed / exit teardown so the first caller takes the
    // runtime and later callers observe it already removed.
    let lock = REMOTE_SHUTDOWN_LOCK.get_or_init(|| tauri::async_runtime::Mutex::new(()));
    let _guard = lock.lock().await;
    let runtime = manager.and_then(|manager| manager.lock().remote.take());
    if let Some(runtime) = runtime {
        runtime.shutdown().await;
        runtime.teardown();
    }
    release_production_event_bridge();
}

/// Main-window teardown hook: closes remote sessions on a worker task when the main window is
/// destroyed. Safe to call repeatedly (the manager shutdown is idempotent).
pub fn handle_window_event<R: tauri::Runtime>(
    window: &tauri::Window<R>,
    event: &tauri::WindowEvent,
) {
    if window.label() != "main" || !matches!(event, tauri::WindowEvent::Destroyed) {
        return;
    }
    let app = window.app_handle().clone();
    tauri::async_runtime::spawn(async move {
        shutdown_runtime_for(&app).await;
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
    use std::time::Duration;
    use witcode_remote_host::MemoryRemoteSessionTransport;

    static NEXT_TEST_DIR: AtomicU64 = AtomicU64::new(1);

    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!(
                "witcode-remote-r2-{}-{}",
                std::process::id(),
                NEXT_TEST_DIR.fetch_add(1, Ordering::Relaxed)
            ));
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir_all(&path).expect("create temp dir");
            Self { path }
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }

    fn test_emitter() -> PlatformEventEmitter {
        Arc::new(|_, _| {})
    }

    fn server_target() -> Value {
        json!({
            "kind": "server",
            "url": "https://device.example:8443",
            "name": "devbox",
            "token": "secret-token",
            "serverId": "srv-shutdown"
        })
    }

    fn server_target_with_url(url: &str, server_id: &str) -> Value {
        json!({
            "kind": "server",
            "url": url,
            "name": "devbox",
            "token": "secret-token",
            "serverId": server_id
        })
    }

    fn spawn_server_info_stub(server_id: &'static str) -> u16 {
        let listener = TcpListener::bind(("127.0.0.1", 0)).expect("bind stub");
        let port = listener.local_addr().expect("stub addr").port();
        std::thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                let mut request = Vec::new();
                let mut buffer = [0u8; 1024];
                loop {
                    match stream.read(&mut buffer) {
                        Ok(0) => break,
                        Ok(read) => {
                            request.extend_from_slice(&buffer[..read]);
                            if request.windows(4).any(|window| window == b"\r\n\r\n") {
                                break;
                            }
                        }
                        Err(_) => break,
                    }
                }
                let body = serde_json::to_string(&json!({
                    "serverId": server_id,
                    "version": "4.2.0",
                    "protocolVersion": 1,
                    "authRequired": true,
                    "workspaces": [],
                    "capabilities": { "desktopContinuous": true, "websocketRpc": true }
                }))
                .expect("serialize server info");
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = stream.write_all(response.as_bytes());
                let _ = stream.flush();
            }
        });
        port
    }

    #[tokio::test]
    async fn shutdown_closes_connections_and_releases_attachments_idempotently() {
        let transport = MemoryRemoteSessionTransport::new().with_settings_attachments(true);
        let runtime = RemoteRuntime::from_transport(Arc::new(transport.clone()), test_emitter());
        let connected = runtime
            .connect_remote(server_target(), Some("req-shutdown".to_owned()), None)
            .await;
        assert_eq!(connected["success"], json!(true));
        let session_id = connected["sessionId"].as_str().unwrap().to_owned();
        let attachment = runtime
            .request_source_settings_attachment(
                witcode_remote_host::DEFAULT_MEMORY_SOURCE_SERVER_ID,
            )
            .await
            .unwrap();
        let attachment_id = attachment["attachmentId"].as_str().unwrap().to_owned();
        assert!(transport.closed_handles().is_empty());
        assert!(transport.released_attachments().is_empty());

        runtime.shutdown().await;
        assert_eq!(transport.closed_handles().len(), 1);
        assert_eq!(
            transport.released_attachments(),
            vec![attachment_id.clone()]
        );

        // Idempotent: a second shutdown releases nothing further.
        runtime.shutdown().await;
        assert_eq!(transport.closed_handles().len(), 1);
        assert_eq!(transport.released_attachments(), vec![attachment_id]);

        // The logical session is gone after shutdown (dispose is an idempotent no-op).
        assert_eq!(runtime.dispose_remote_session(&session_id).await, Ok(()));
        let bound = runtime.bind_remote_workspace_session_context(&json!({
            "remoteSessionId": session_id,
            "workspacePath": "/work/app"
        }));
        assert_eq!(bound["success"], json!(false));
        assert!(runtime.connection_logs().len() >= 2);
    }

    #[tokio::test]
    async fn shutdown_runtime_in_handles_missing_state_and_idle_manager() {
        // Missing manager state (as used by `shutdown_runtime_for` when `try_state` returns
        // None during teardown) is a no-op rather than a panic.
        shutdown_runtime_in(None).await;
        let manager = PlatformManager::new();
        shutdown_runtime_in(Some(&manager)).await;
        assert!(manager.lock().remote.is_none());
    }

    #[tokio::test]
    async fn shutdown_runtime_in_closes_created_sessions_idempotently() {
        let manager = PlatformManager::new();
        let transport = MemoryRemoteSessionTransport::new();
        let runtime = Arc::new(RemoteRuntime::from_transport(
            Arc::new(transport.clone()),
            test_emitter(),
        ));
        assert_eq!(runtime.manager.subscription_count(), 3);
        let connected = runtime
            .connect_remote(server_target(), Some("req-window-close".to_owned()), None)
            .await;
        assert_eq!(connected["success"], json!(true));
        assert!(transport.closed_handles().is_empty());
        manager.lock().remote = Some(Arc::clone(&runtime));
        let weak = Arc::downgrade(&runtime);

        shutdown_runtime_in(Some(&manager)).await;
        assert_eq!(transport.closed_handles().len(), 1);
        assert!(manager.lock().remote.is_none());
        assert_eq!(runtime.manager.subscription_count(), 0);
        drop(runtime);
        assert!(
            weak.upgrade().is_none(),
            "runtime must be dropped after teardown"
        );

        // Repeated teardown (window-destroyed hook followed by exit hook) is idempotent.
        shutdown_runtime_in(Some(&manager)).await;
        assert_eq!(transport.closed_handles().len(), 1);
    }

    #[tokio::test]
    async fn shutdown_runtime_in_serializes_concurrent_teardown_calls() {
        let manager = PlatformManager::new();
        let transport = MemoryRemoteSessionTransport::new();
        let runtime = Arc::new(RemoteRuntime::from_transport(
            Arc::new(transport.clone()),
            test_emitter(),
        ));
        let connected = runtime
            .connect_remote(
                server_target(),
                Some("req-concurrent-close".to_owned()),
                None,
            )
            .await;
        assert_eq!(connected["success"], json!(true));
        manager.lock().remote = Some(runtime);

        tokio::join!(
            shutdown_runtime_in(Some(&manager)),
            shutdown_runtime_in(Some(&manager))
        );
        assert_eq!(transport.closed_handles().len(), 1);
        assert!(manager.lock().remote.is_none());
    }

    #[tokio::test]
    async fn teardown_clears_subscriptions_and_stops_emission() {
        let emitted = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&emitted);
        let emitter: PlatformEventEmitter = Arc::new(move |_, _| {
            counter.fetch_add(1, Ordering::Relaxed);
        });
        let transport = MemoryRemoteSessionTransport::new().with_settings_attachments(true);
        let runtime = RemoteRuntime::from_transport(Arc::new(transport), emitter);
        assert_eq!(runtime.manager.subscription_count(), 3);

        let connected = runtime
            .connect_remote(server_target(), Some("req-teardown".to_owned()), None)
            .await;
        assert_eq!(connected["success"], json!(true));
        assert!(emitted.load(Ordering::Relaxed) > 0);

        runtime.teardown();
        assert_eq!(runtime.manager.subscription_count(), 0);
        assert!(runtime
            .emitter
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .is_none());
        // Idempotent.
        runtime.teardown();
        assert_eq!(runtime.manager.subscription_count(), 0);
    }

    #[tokio::test]
    async fn production_adapter_serves_settings_attachment_and_cleans_up() {
        let fixture = TempDir::new();
        let settings_root = fixture.path.join("settings-attachments");
        let releases_root = fixture.path.join("releases");
        let port = spawn_server_info_stub("srv-production");
        let adapter = production_adapter(
            Arc::new(witcode_remote::MemorySourceServerTransport::new()),
            Some(settings_root.clone()),
            Some(releases_root),
        );
        let runtime = RemoteRuntime::from_transport(adapter, test_emitter());

        let connected = runtime
            .connect_remote(
                server_target_with_url(&format!("http://127.0.0.1:{port}"), "srv-production"),
                Some("req-production".to_owned()),
                None,
            )
            .await;
        assert_eq!(
            connected["success"],
            json!(true),
            "connect failed: {connected}"
        );
        let session_id = connected["sessionId"].as_str().unwrap().to_owned();

        let attachment = runtime
            .request_source_settings_attachment("srv-production")
            .await
            .expect("production settings attachment provider is wired");
        let attachment_id = attachment["attachmentId"].as_str().unwrap().to_owned();
        assert!(attachment_id.starts_with("settings-"));
        let attachment_dir = settings_root.join(&attachment_id);
        assert!(attachment_dir.is_dir());
        assert!(attachment_dir
            .join(witcode_remote_host::METADATA_FILE_NAME)
            .is_file());
        assert!(attachment_dir
            .join(witcode_remote_host::SETTINGS_FILE_NAME)
            .is_file());

        // Disposing the session releases the attachment and removes its private directory.
        runtime
            .dispose_remote_session(&session_id)
            .await
            .expect("dispose session");
        assert!(!attachment_dir.exists());
    }

    #[tokio::test]
    async fn production_adapter_fails_closed_for_https_and_missing_settings_provider() {
        let adapter = production_adapter(
            Arc::new(witcode_remote::MemorySourceServerTransport::new()),
            None,
            None,
        );
        let runtime = RemoteRuntime::from_transport(adapter, test_emitter());

        let result = runtime
            .connect_remote(server_target(), Some("req-https".to_owned()), None)
            .await;
        assert_eq!(result["success"], json!(false));
        assert_eq!(result["reasonCode"], json!("remote-connection-unknown"));
        let error = result["error"].as_str().unwrap_or_default();
        assert!(error.contains("TLS"), "unexpected error: {error}");
        assert!(!result.to_string().contains("secret-token"));

        // Without a settings root the provider stays unset: fail closed, never fabricate.
        let attachment = runtime
            .request_source_settings_attachment("srv-missing")
            .await
            .unwrap_err();
        assert!(!attachment.is_empty());
    }
}
