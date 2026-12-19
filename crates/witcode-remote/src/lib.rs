//! Native Rust implementation of the WitCode v4.2.0 remote ServiceChannels.
//!
//! | Channel (wire name) | Contract interface | Implementation |
//! |---|---|---|
//! | `source-server-management` | `ISourceServerManagementService` | [`SourceServerManagementService`] (21 methods + 3 events) |
//! | `source-server-workspace` | `ISourceServerWorkspaceService` | [`SourceServerWorkspaceService`] (6 methods) |
//! | `remote-projects` | `IRemoteProjectService` | [`RemoteProjectService`] (9 methods) |
//! | `window-remote-projects` | `IWindowRemoteProjectService` (`IRemoteProjectService`) | [`RemoteProjectService`] (9 methods) |
//!
//! Every service is registered as a [`witcode_rpc::ServerChannel`] wrapper that
//! holds an `Arc` to the service instance. Use the individual
//! `register_*_channel` functions or [`register_all`] with the canonical names
//! from `witcode-shared`.
//!
//! # Real connections
//!
//! Management operations never touch a remote host directly. They execute
//! through an injected [`SourceServerTransport`]:
//!
//! - [`transport_cli::CliSourceServerTransport`]: system `ssh`, `wsl.exe` and
//!   `docker` CLIs. SSH password/passphrase auth requires `sshpass`; when it is
//!   unavailable the transport fails explicitly with
//!   `remote-authentication-unsupported`.
//! - [`transport_memory::MemorySourceServerTransport`]: in-memory double for
//!   tests and ephemeral hosts.
//!
//! Directory state is persisted in `setting.json` (`connectionProfiles`,
//! `sourceServers`, `sourceServerWorkspaceHistory`,
//! `remoteConversationWorkspaceBySourceServerId`). Remote-project membership
//! and workspace migration state live in the local tasks index SQLite database
//! (`hosts`, `remote_project_entries`, `projects`, `workspace_alias`,
//! `workspace_migration_ledger`, `workspace_migration_conflicts`). Credentials
//! use the system credential store through [`CredentialAccess`] and never enter
//! logs, events or snapshots.
//!
//! # Known approximations
//!
//! - Updates require an injected [`ReleaseResolver`]; without one, updating
//!   fails with `Source Server update release is unavailable` rather than
//!   downloading anything.
//! - Failed update/restart attempts that would schedule an automatic reconnect
//!   in upstream stay in the terminal `failed` state (`retryable: false`)
//!   because no background retry timer is installed.
//! - `ensureConversationWorkspace` prepares the remote directory via the
//!   transport (`$HOME/.witcode/workspace/default` for CLI transports) instead of
//!   calling the remote desktop WebSocket RPC.

pub mod channels;
pub mod codes;
pub mod compat;
pub mod credentials;
pub mod error;
pub mod identity;
pub mod listeners;
pub mod management;
pub mod model;
pub mod normalize;
pub mod operation_logs;
pub mod projects;
pub mod settings_store;
pub mod transport;
pub mod transport_cli;
pub mod transport_memory;
pub mod wire;
pub mod workspace;

pub use channels::{
    implemented_channel_names, register_all, register_remote_projects_channel,
    register_source_server_management_channel, register_source_server_workspace_channel,
    register_window_remote_projects_channel, RemoteProjectsChannel, SourceServerManagementChannel,
    SourceServerWorkspaceChannel, REMOTE_PROJECT_METHODS, SOURCE_SERVER_MANAGEMENT_EVENTS,
    SOURCE_SERVER_MANAGEMENT_METHODS, SOURCE_SERVER_WORKSPACE_METHODS,
};
pub use compat::CompatibilityManifest;
pub use credentials::{
    create_store_access, CredentialAccess, MemoryCredentialAccess, StoreCredentialAccess,
};
pub use error::{ServiceError, ServiceResult};
pub use management::{
    BeforeSourceServerRemovedHook, ManagementOptions, ReleaseResolveOptions, ReleaseResolver,
    ReleaseUnboundProfileHostHook, SourceServerManagementService,
};
pub use model::*;
pub use projects::{
    ConnectHostFn, ReadConnectionStatesFn, RemoteProjectService, RemoteProjectServiceOptions,
    UpdateHostFn,
};
pub use settings_store::SettingsStore;
pub use transport::{
    BoxFuture, DaemonStatus, ExecResult, IngressInfo, InstallOrUpdateOptions, ProbeResult,
    ReleaseAsset, ResolvedTarget, SourceServerTransport, TransportContext, TransportLogEvent,
    TransportLogSink,
};
pub use transport_cli::CliSourceServerTransport;
pub use transport_memory::{
    MemorySourceServerTransport, TransportCall, DEFAULT_MEMORY_INGRESS_TOKEN, DEFAULT_MEMORY_PORT,
    DEFAULT_MEMORY_SERVER_ID,
};
pub use workspace::{SourceServerWorkspaceService, WorkspaceServiceOptions};
