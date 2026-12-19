//! WitCode v4.2.0 Host filesystem, watcher, terminal and media preview services.
//!
//! This crate implements the four native WitCode channel services using real
//! filesystem, OS watcher and PTY operations:
//!
//! | Channel (wire name) | Contract interface | Implementation |
//! |---|---|---|
//! | `file` | `IFileService` | [`FileService`] |
//! | `file-watcher` | `IFileWatcherService` | [`FileWatcherService`] |
//! | `terminal` | `ITerminalService` | [`TerminalService`] |
//! | `media-preview` | `IMediaPreviewService` | [`MediaPreviewService`] |
//!
//! Each service implements [`witcode_rpc::ServerChannel`] and can be registered
//! individually or through [`register_all`] using the canonical channel names
//! from `witcode-shared`.
//!
//! # Method coverage (contract: `contracts/witcode-4.2/service-channels.json`)
//!
//! - `file` (19/19): all methods implemented.
//! - `file-watcher` (3/3 + `onDynamicChange`): all implemented.
//! - `terminal` (5/5 + `onDynamicData`/`onDynamicExit`): all implemented.
//! - `media-preview` (1/3): `prepare` implemented (inline fallback or injected
//!   local protocol provider); optional `refreshPlaybackUrl` and `release`
//!   return a structured `NotSupported` error (`code = "E_NOT_SUPPORTED"`,
//!   `kind = "platform-unavailable"`) because they only exist for the remote
//!   `host-range-url` proxy / desktop protocol layer, which is not attached.
//!
//! Methods outside the v4.2.0 contract (for example historical `writeFile`,
//! `delete`, `rename`, `copy`, `grep`) are not part of these channels and return
//! `Method not found: <name>`, matching upstream `ProxyChannel`.

pub mod error;
pub mod file_service;
pub mod file_watcher;
pub mod media_preview;
pub mod terminal;
pub mod util;
pub mod workspace_codec;
pub mod workspace_ignore;
pub mod workspace_search;

use std::sync::Arc;

pub use file_service::{
    get_media_preview_format, is_probably_binary, FileService, FileServiceOptions, FileStatData,
    MediaPreviewData, MediaPreviewFormat, MediaPreviewKind,
};
pub use file_watcher::{FileWatcherService, FileWatcherServiceOptions};
pub use media_preview::{
    build_local_media_preview_url, LocalMediaPreviewPathRegistry, MediaPreviewPlatform,
    MediaPreviewService, MediaPreviewServiceOptions, RegistryMediaPreviewPlatform,
    LOCAL_MEDIA_PREVIEW_SCHEME,
};
pub use terminal::{
    resolve_terminal_cwd, resolve_terminal_env, resolve_terminal_shell, CwdBlockedHook,
    TerminalService, TerminalServiceOptions,
};
pub use workspace_codec::{
    pack_workspace_file_entries, unpack_workspace_file_entries, WorkspaceFileEntry,
};
pub use workspace_ignore::{
    WorkspaceFileSearchIgnoreContent, WorkspaceFileSearchIgnoreSource,
    WorkspaceFileSearchIgnoreTransform,
};
pub use workspace_search::{
    filter_workspace_file_search_candidates, WorkspaceFileSearchCandidate,
    WORKSPACE_FILE_SEARCH_DISPLAY_CAP,
};

use witcode_rpc::ChannelServer;

/// Registers all four file/terminal/preview channels on `server`.
pub fn register_all<C: Send + Sync + 'static>(
    server: &ChannelServer<C>,
    file_service: Arc<FileService>,
    file_watcher_service: Arc<FileWatcherService>,
    terminal_service: Arc<TerminalService>,
    media_preview_service: Arc<MediaPreviewService>,
) {
    file_service::register_file_service(server, file_service);
    media_preview::register_media_preview_service(server, media_preview_service);
    terminal::register_terminal_service(server, terminal_service);
    file_watcher::register_file_watcher_service(server, file_watcher_service);
}
