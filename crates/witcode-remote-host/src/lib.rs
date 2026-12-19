//! Host-side remote connection session manager for WitCode Desktop.
//!
//! Pure logic (no Tauri/COM dependency) implementing the core of the eight
//! remote connection platform members:
//!
//! | Platform member | Rust entry point |
//! |---|---|
//! | `connectRemote` | [`RemoteSessionManager::connect_remote`] / [`RemoteSessionManager::connect_remote_json`] |
//! | `cancelPendingRemoteConnection` | [`RemoteSessionManager::cancel_pending_remote_connection`] |
//! | `bindRemoteWorkspaceSessionContext` | [`RemoteSessionManager::bind_remote_workspace_session_context`] |
//! | `disposeRemoteSession` | [`RemoteSessionManager::dispose_remote_session`] |
//! | `requestSourceSettingsAttachment` | [`RemoteSessionManager::request_source_settings_attachment`] |
//! | `onRemoteConnectionLog` | [`RemoteSessionManager::subscribe_connection_log`] (ring buffer + replay) |
//! | `onRemoteSessionClosed` | [`RemoteSessionManager::handle_host_exit`] + [`RemoteSessionManager::subscribe_session_closed`] |
//! | `onRemoteSessionReconnected` | [`RemoteSessionManager::handle_session_reconnected`] + [`RemoteSessionManager::subscribe_session_reconnected`] |
//!
//! Security boundaries:
//! - Transient secrets are stripped from stored targets, never serialized into
//!   results/snapshots and never logged (`stripRemoteTargetSecrets` semantics).
//! - Log messages and error strings pass through `witcode_remote`'s
//!   `sanitize_remote_connection_log` (with exact secret values during the
//!   connect attempt, plus generic redaction afterwards).
//! - Source settings attachments are scoped to configuration services only and
//!   carry no workspace binding; unsupported capabilities return explicit
//!   errors instead of fabricated attachment ids.
//!
//! [`SourceServerTransportAdapter`] wires the manager to
//! `witcode_remote::SourceServerTransport` for SSH/WSL/Docker and to injectable
//! endpoint / settings-attachment providers. Tests use
//! [`MemoryRemoteSessionTransport`] directly and through the adapter with
//! `witcode_remote::MemorySourceServerTransport` (two-layer memory stack).

pub mod adapter;
pub mod cancellation;
pub mod endpoint;
pub mod manager;
pub mod memory;
pub mod release;
pub mod settings_attachment;
pub mod sha256;
pub mod time;
pub mod transport;
pub mod types;

pub use adapter::{ProfileIdResolver, SourceServerTransportAdapter, WslTargetResolver};
pub use cancellation::CancellationToken;
pub use endpoint::{EndpointTimeouts, ProductionServerEndpointTransport};
pub use manager::{
    HostExitDetail, RemoteSessionManager, RemoteSessionManagerOptions, RemoteSessionSnapshot,
    SourceSettingsAttachmentSnapshot, DEFAULT_LOG_CAPACITY, DEFAULT_RECOVERY_LIMIT,
    DEFAULT_WINDOW_ID, SOURCE_SETTINGS_ATTACHMENT_SCOPE, SOURCE_SETTINGS_ATTACHMENT_UNAVAILABLE,
    SOURCE_SETTINGS_ATTACHMENT_UNSUPPORTED,
};
pub use memory::{
    EndpointRequestRecord, MemoryRemoteSessionTransport, MemoryServerEndpointTransport,
    MemorySettingsAttachmentTransport, MemoryTransportCall, DEFAULT_MEMORY_SOURCE_SERVER_ID,
};
pub use release::{
    LocalReleaseResolver, ReleaseLimits, SOURCE_SERVER_RELEASE_DESCRIPTOR_FILE_NAME,
};
pub use settings_attachment::{
    ProductionSettingsAttachmentTransport, SettingsAttachmentLimits, METADATA_FILE_NAME,
    SETTINGS_FILE_NAME,
};
pub use time::{format_iso8601_utc, system_now_ms, Clock};
pub use transport::{
    RemoteSessionTransport, RemoteTransportConnectRequest, RemoteTransportError,
    ServerEndpointConnectRequest, ServerEndpointConnection, ServerEndpointTransport,
    SettingsAttachmentTransport, SourceSettingsAttachmentHandle, TransportBackend,
    TransportConnection,
};
pub use types::{
    compute_workspace_identity, BindRemoteWorkspaceSessionContextIpcResult,
    BindRemoteWorkspaceSessionContextRequest, BindRemoteWorkspaceSessionContextResult,
    ConnectRemoteContext, ConnectRemoteResult, DockerTarget, RemoteConnectionRuntimeLog,
    RemoteLogLevel, RemoteSessionClosedEvent, RemoteSessionClosedReason, RemoteSessionError,
    RemoteSessionReconnectedEvent, RemoteTarget, RemoteTargetInput, ResolvedWslTarget,
    ResourcePackages, ServerCapabilities, ServerInput, ServerTarget,
    SourceSettingsAttachmentResult, SshInput, SshTarget, TransientSecrets, WorkspacePurpose,
    WslTarget, CONNECT_TRIGGERS, DEFAULT_SSH_PORT, WORKSPACE_PURPOSES,
};
