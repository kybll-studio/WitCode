//! In-memory transport doubles for tests and ephemeral hosts.
//!
//! [`MemoryRemoteSessionTransport`] implements the manager-facing transport
//! trait directly. Together with `witcode_remote::MemorySourceServerTransport`
//! (used through [`crate::SourceServerTransportAdapter`]) it forms the
//! two-layer memory test stack. No real network or external binary is touched.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::json;
use tokio::sync::Notify;
use witcode_remote::codes::REMOTE_CONNECTION_CANCELED;
use witcode_remote::{BoxFuture, ServiceError, ServiceResult, TransportContext};

use crate::transport::{
    RemoteSessionTransport, RemoteTransportConnectRequest, RemoteTransportError,
    ServerEndpointConnectRequest, ServerEndpointConnection, ServerEndpointTransport,
    SettingsAttachmentTransport, SourceSettingsAttachmentHandle, TransportBackend,
    TransportConnection,
};
use crate::types::{RemoteTarget, ResolvedWslTarget, ServerCapabilities};

pub const DEFAULT_MEMORY_SOURCE_SERVER_ID: &str = "11111111-1111-4111-8111-111111111111";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MemoryTransportCall {
    Connect {
        kind: String,
        has_password: bool,
        has_passphrase: bool,
        has_token: bool,
    },
    Close {
        handle: String,
    },
    RequestSettingsAttachment {
        source_server_id: Option<String>,
        transport_handle: String,
    },
    ReleaseSettingsAttachment {
        attachment_id: String,
    },
}

struct MemoryInner {
    connect_delay_ms: u64,
    connect_error: Option<ServiceError>,
    close_error: Option<ServiceError>,
    source_server_id: Option<String>,
    profile_id: Option<String>,
    resolved_wsl_target: Option<ResolvedWslTarget>,
    server_version: Option<String>,
    capabilities: ServerCapabilities,
    settings_attachments_enabled: bool,
    settings_attachment_error: Option<ServiceError>,
    next_handle: u64,
    next_attachment: u64,
    calls: Vec<MemoryTransportCall>,
    closed_handles: Vec<String>,
    released_attachments: Vec<String>,
    started: Arc<Notify>,
}

impl Default for MemoryInner {
    fn default() -> Self {
        Self {
            connect_delay_ms: 0,
            connect_error: None,
            close_error: None,
            source_server_id: Some(DEFAULT_MEMORY_SOURCE_SERVER_ID.to_owned()),
            profile_id: None,
            resolved_wsl_target: None,
            server_version: Some(env!("CARGO_PKG_VERSION").to_owned()),
            capabilities: ServerCapabilities::from_json(&json!({
                "desktopContinuous": true,
                "websocketRpc": true,
            })),
            settings_attachments_enabled: false,
            settings_attachment_error: None,
            next_handle: 0,
            next_attachment: 0,
            calls: Vec::new(),
            closed_handles: Vec::new(),
            released_attachments: Vec::new(),
            started: Arc::new(Notify::new()),
        }
    }
}

/// Configurable in-memory [`RemoteSessionTransport`].
#[derive(Clone, Default)]
pub struct MemoryRemoteSessionTransport {
    inner: Arc<Mutex<MemoryInner>>,
}

impl MemoryRemoteSessionTransport {
    pub fn new() -> Self {
        Self::default()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, MemoryInner> {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn mutate(self, change: impl FnOnce(&mut MemoryInner)) -> Self {
        {
            let mut inner = self.lock();
            change(&mut inner);
        }
        self
    }

    pub fn with_connect_delay_ms(self, delay_ms: u64) -> Self {
        self.mutate(|inner| inner.connect_delay_ms = delay_ms)
    }

    pub fn with_connect_error(self, error: ServiceError) -> Self {
        self.mutate(|inner| inner.connect_error = Some(error))
    }

    pub fn with_close_error(self, error: ServiceError) -> Self {
        self.mutate(|inner| inner.close_error = Some(error))
    }

    pub fn with_source_server_id(self, source_server_id: impl Into<String>) -> Self {
        self.mutate(|inner| inner.source_server_id = Some(source_server_id.into()))
    }

    pub fn without_source_server_id(self) -> Self {
        self.mutate(|inner| inner.source_server_id = None)
    }

    pub fn with_profile_id(self, profile_id: impl Into<String>) -> Self {
        self.mutate(|inner| inner.profile_id = Some(profile_id.into()))
    }

    pub fn with_resolved_wsl_target(self, target: ResolvedWslTarget) -> Self {
        self.mutate(|inner| inner.resolved_wsl_target = Some(target))
    }

    pub fn with_server_version(self, version: impl Into<String>) -> Self {
        self.mutate(|inner| inner.server_version = Some(version.into()))
    }

    pub fn with_capabilities(self, capabilities: ServerCapabilities) -> Self {
        self.mutate(|inner| inner.capabilities = capabilities)
    }

    pub fn with_settings_attachments(self, enabled: bool) -> Self {
        self.mutate(|inner| inner.settings_attachments_enabled = enabled)
    }

    pub fn with_settings_attachment_error(self, error: ServiceError) -> Self {
        self.mutate(|inner| inner.settings_attachment_error = Some(error))
    }

    /// Notified whenever a connect call enters the transport (before any
    /// configured delay). Tests await this instead of sleeping.
    pub fn connect_started_notify(&self) -> Arc<Notify> {
        Arc::clone(&self.lock().started)
    }

    pub fn calls(&self) -> Vec<MemoryTransportCall> {
        self.lock().calls.clone()
    }

    pub fn closed_handles(&self) -> Vec<String> {
        self.lock().closed_handles.clone()
    }

    pub fn released_attachments(&self) -> Vec<String> {
        self.lock().released_attachments.clone()
    }

    pub fn clear_calls(&self) {
        self.lock().calls.clear();
    }
}

fn cancellation_error() -> ServiceError {
    ServiceError::new("Remote connection canceled")
        .with_code(REMOTE_CONNECTION_CANCELED)
        .with_retryable(true)
}

impl RemoteSessionTransport for MemoryRemoteSessionTransport {
    fn connect<'a>(
        &'a self,
        request: &'a RemoteTransportConnectRequest,
        context: TransportContext,
    ) -> BoxFuture<'a, Result<TransportConnection, RemoteTransportError>> {
        Box::pin(async move {
            let started = {
                let mut inner = self.lock();
                inner.calls.push(MemoryTransportCall::Connect {
                    kind: request.target.kind().to_owned(),
                    has_password: request
                        .secrets
                        .password
                        .as_deref()
                        .is_some_and(|value| !value.is_empty()),
                    has_passphrase: request
                        .secrets
                        .private_key_passphrase
                        .as_deref()
                        .is_some_and(|value| !value.is_empty()),
                    has_token: request
                        .secrets
                        .token
                        .as_deref()
                        .is_some_and(|value| !value.is_empty()),
                });
                Arc::clone(&inner.started)
            };
            started.notify_one();
            let delay_ms = self.lock().connect_delay_ms;
            if delay_ms > 0 {
                tokio::time::sleep(Duration::from_millis(delay_ms)).await;
            }
            if context.is_aborted() || request.cancellation.is_cancelled() {
                return Err(RemoteTransportError::new(cancellation_error()));
            }
            let mut inner = self.lock();
            if let Some(error) = &inner.connect_error {
                return Err(RemoteTransportError::new(error.clone()));
            }
            inner.next_handle += 1;
            let handle = format!("memory-connection-{}", inner.next_handle);
            let backend = match &request.target {
                RemoteTarget::Server(_) => TransportBackend::ServerEndpoint,
                _ => TransportBackend::SourceServer,
            };
            Ok(TransportConnection {
                transport_handle: handle,
                backend,
                source_server_id: inner.source_server_id.clone(),
                profile_id: inner.profile_id.clone(),
                resolved_wsl_target: inner.resolved_wsl_target.clone(),
                server_version: inner.server_version.clone(),
                capabilities: inner.capabilities.clone(),
            })
        })
    }

    fn close<'a>(
        &'a self,
        connection: &'a TransportConnection,
    ) -> BoxFuture<'a, ServiceResult<()>> {
        Box::pin(async move {
            let mut inner = self.lock();
            inner.calls.push(MemoryTransportCall::Close {
                handle: connection.transport_handle.clone(),
            });
            inner
                .closed_handles
                .push(connection.transport_handle.clone());
            if let Some(error) = &inner.close_error {
                return Err(error.clone());
            }
            Ok(())
        })
    }

    fn request_settings_attachment<'a>(
        &'a self,
        connection: &'a TransportConnection,
    ) -> BoxFuture<'a, ServiceResult<Option<SourceSettingsAttachmentHandle>>> {
        Box::pin(async move {
            let mut inner = self.lock();
            inner
                .calls
                .push(MemoryTransportCall::RequestSettingsAttachment {
                    source_server_id: connection.source_server_id.clone(),
                    transport_handle: connection.transport_handle.clone(),
                });
            if let Some(error) = &inner.settings_attachment_error {
                return Err(error.clone());
            }
            if !inner.settings_attachments_enabled {
                return Ok(None);
            }
            inner.next_attachment += 1;
            Ok(Some(SourceSettingsAttachmentHandle {
                attachment_id: format!("memory-settings-attachment-{}", inner.next_attachment),
            }))
        })
    }

    fn release_settings_attachment<'a>(
        &'a self,
        handle: &'a SourceSettingsAttachmentHandle,
    ) -> BoxFuture<'a, ServiceResult<()>> {
        Box::pin(async move {
            let mut inner = self.lock();
            inner
                .calls
                .push(MemoryTransportCall::ReleaseSettingsAttachment {
                    attachment_id: handle.attachment_id.clone(),
                });
            inner
                .released_attachments
                .push(handle.attachment_id.clone());
            Ok(())
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EndpointRequestRecord {
    pub url: String,
    pub name: Option<String>,
    pub server_id: Option<String>,
    pub workspace_path: Option<String>,
}

struct EndpointInner {
    server_id: String,
    version: Option<String>,
    capabilities: ServerCapabilities,
    error: Option<ServiceError>,
    last_token: Option<String>,
    next_handle: u64,
    requests: Vec<EndpointRequestRecord>,
    closed_handles: Vec<String>,
}

impl Default for EndpointInner {
    fn default() -> Self {
        Self {
            server_id: "22222222-2222-4222-8222-222222222222".to_owned(),
            version: Some(env!("CARGO_PKG_VERSION").to_owned()),
            capabilities: ServerCapabilities::from_json(&json!({
                "desktopContinuous": true,
                "websocketRpc": true,
            })),
            error: None,
            last_token: None,
            next_handle: 0,
            requests: Vec::new(),
            closed_handles: Vec::new(),
        }
    }
}

/// In-memory [`ServerEndpointTransport`] double.
#[derive(Clone, Default)]
pub struct MemoryServerEndpointTransport {
    inner: Arc<Mutex<EndpointInner>>,
}

impl MemoryServerEndpointTransport {
    pub fn new() -> Self {
        Self::default()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, EndpointInner> {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn mutate(self, change: impl FnOnce(&mut EndpointInner)) -> Self {
        {
            let mut inner = self.lock();
            change(&mut inner);
        }
        self
    }

    pub fn with_server_id(self, server_id: impl Into<String>) -> Self {
        self.mutate(|inner| inner.server_id = server_id.into())
    }

    pub fn with_version(self, version: impl Into<String>) -> Self {
        self.mutate(|inner| inner.version = Some(version.into()))
    }

    pub fn with_capabilities(self, capabilities: ServerCapabilities) -> Self {
        self.mutate(|inner| inner.capabilities = capabilities)
    }

    pub fn with_error(self, error: ServiceError) -> Self {
        self.mutate(|inner| inner.error = Some(error))
    }

    pub fn requests(&self) -> Vec<EndpointRequestRecord> {
        self.lock().requests.clone()
    }

    pub fn closed_handles(&self) -> Vec<String> {
        self.lock().closed_handles.clone()
    }

    pub fn last_token(&self) -> Option<String> {
        self.lock().last_token.clone()
    }
}

impl ServerEndpointTransport for MemoryServerEndpointTransport {
    fn connect<'a>(
        &'a self,
        request: &'a ServerEndpointConnectRequest,
        context: TransportContext,
    ) -> BoxFuture<'a, ServiceResult<ServerEndpointConnection>> {
        Box::pin(async move {
            if context.is_aborted() {
                return Err(cancellation_error());
            }
            let mut inner = self.lock();
            inner.requests.push(EndpointRequestRecord {
                url: request.url.clone(),
                name: request.name.clone(),
                server_id: request.server_id.clone(),
                workspace_path: request.workspace_path.clone(),
            });
            inner.last_token = request.token.clone();
            if let Some(error) = &inner.error {
                return Err(error.clone());
            }
            inner.next_handle += 1;
            Ok(ServerEndpointConnection {
                handle: format!("memory-endpoint-{}", inner.next_handle),
                server_id: inner.server_id.clone(),
                version: inner.version.clone(),
                capabilities: inner.capabilities.clone(),
            })
        })
    }

    fn close<'a>(&'a self, handle: &'a str) -> BoxFuture<'a, ServiceResult<()>> {
        Box::pin(async move {
            self.lock().closed_handles.push(handle.to_owned());
            Ok(())
        })
    }
}

#[derive(Default)]
struct AttachmentInner {
    next_id: u64,
    returns_none: bool,
    error: Option<ServiceError>,
    open_calls: Vec<String>,
    released: Vec<String>,
}

/// In-memory [`SettingsAttachmentTransport`] double for adapter tests.
#[derive(Clone, Default)]
pub struct MemorySettingsAttachmentTransport {
    inner: Arc<Mutex<AttachmentInner>>,
}

impl MemorySettingsAttachmentTransport {
    pub fn new() -> Self {
        Self::default()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, AttachmentInner> {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub fn unsupported() -> Self {
        let transport = Self::new();
        transport.lock().returns_none = true;
        transport
    }

    pub fn with_error(error: ServiceError) -> Self {
        let transport = Self::new();
        transport.lock().error = Some(error);
        transport
    }

    pub fn open_calls(&self) -> Vec<String> {
        self.lock().open_calls.clone()
    }

    pub fn released(&self) -> Vec<String> {
        self.lock().released.clone()
    }
}

impl SettingsAttachmentTransport for MemorySettingsAttachmentTransport {
    fn open<'a>(
        &'a self,
        source_server_id: &'a str,
        _connection: &'a TransportConnection,
    ) -> BoxFuture<'a, ServiceResult<Option<SourceSettingsAttachmentHandle>>> {
        Box::pin(async move {
            let mut inner = self.lock();
            inner.open_calls.push(source_server_id.to_owned());
            if let Some(error) = &inner.error {
                return Err(error.clone());
            }
            if inner.returns_none {
                return Ok(None);
            }
            inner.next_id += 1;
            Ok(Some(SourceSettingsAttachmentHandle {
                attachment_id: format!("memory-settings-attachment-{}", inner.next_id),
            }))
        })
    }

    fn release<'a>(
        &'a self,
        handle: &'a SourceSettingsAttachmentHandle,
    ) -> BoxFuture<'a, ServiceResult<()>> {
        Box::pin(async move {
            self.lock().released.push(handle.attachment_id.clone());
            Ok(())
        })
    }
}
