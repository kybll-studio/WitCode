//! WitCode preinstalled tools core installer (T2).
//!
//! Contract-aligned core library for the preinstalled tools runtime:
//!
//! - contract types, commands, messages and strict validation (contract)
//! - typed errors carrying the closed contract error codes and Chinese reasons (error)
//! - injectable download transport plus the production reqwest implementation (download)
//! - SHA-256 verification and bounded tar.gz extraction with path/type/size guards (archive)
//! - atomic installation layout, crash recovery, lifecycle and progress events (runtime)
//! - bin entry reconciliation, rewrite-byte relocation and settings persistence (entries,
//!   rewrite, settings)

pub mod archive;
pub mod atomic;
pub mod checks;
pub mod contract;
pub mod download;
pub mod entries;
pub mod error;
pub mod manifest;
pub mod paths;
#[path = "../../witcode-settings/src/proxy.rs"]
pub mod proxy;
pub mod rewrite;
pub mod runtime;
pub mod settings;

pub use archive::{
    apply_rewrites, extract_tar_gz, verify_archive_file, verify_required_files,
    ArchiveIdentityExpectation, ArchiveLimits, ExtractOptions, ExtractedArchive,
};
pub use contract::{
    is_valid_absolute_path, is_valid_download_url, is_valid_entry_name, is_valid_env_name,
    is_valid_relative_path, is_valid_resource_id, is_valid_sha256, is_valid_tool_id,
    is_valid_version, resolve_preinstalled_tools_release, validate_catalog, validate_configuration,
    validate_configurations, validate_installation, validate_manifest, validate_resource, LogLevel,
    MainToPreinstalledToolsMessage, PreinstalledToolArch, PreinstalledToolArchive,
    PreinstalledToolArchiveIdentity, PreinstalledToolArtifact, PreinstalledToolCatalogEntry,
    PreinstalledToolConfiguration, PreinstalledToolEntry, PreinstalledToolEnv,
    PreinstalledToolError, PreinstalledToolInstallation, PreinstalledToolInstalledSummary,
    PreinstalledToolManifest, PreinstalledToolPhase, PreinstalledToolPlatform,
    PreinstalledToolPlatformTarget, PreinstalledToolResource, PreinstalledToolResourceArchive,
    PreinstalledToolRewriteMode, PreinstalledToolRewriteRule, PreinstalledToolRuntimeCheck,
    PreinstalledToolState, PreinstalledToolStatus, PreinstalledToolTarget,
    PreinstalledToolsCommand, PreinstalledToolsRelease, PreinstalledToolsState,
    PreinstalledToolsToMainMessage, PREINSTALLED_TOOL_ARCHIVE_IDENTITY_FILE,
};
pub use download::{
    proxy_configuration_error, CancellationToken, DownloadFuture, DownloadOptions, DownloadOutcome,
    DownloadTransport, ReqwestTransport, ReqwestTransportConfig, DEFAULT_CONNECT_TIMEOUT,
    DEFAULT_IDLE_TIMEOUT, DEFAULT_MAX_REDIRECTS, DEFAULT_USER_AGENT,
};
pub use entries::{sync_bin_entries, EntrySyncOutcome, ENTRY_MANIFEST_FILE};
pub use error::{
    is_disk_full_error, redact_path, IoStage, PreinstalledError, PreinstalledErrorKind,
    PreinstalledToolErrorCode,
};
pub use manifest::{
    join_download_url, parse_catalog_json, resolve_catalog_from_json,
    resolve_preinstalled_tools_catalog, CatalogManifestProvider, ManifestProvider, ResolvedCatalog,
    StaticManifestProvider,
};
pub use paths::{validate_data_root, PreinstalledToolsPaths, ToolPaths};
pub use proxy::{
    load_proxy_settings_from_files, ProxyConfigError, ProxyConfigErrorKind, ProxySettings,
};
pub use rewrite::rewrite_preinstalled_tool_bytes;
pub use runtime::{
    EventSink, InstallProgress, Installer, InstallerEvent, InstallerOptions, ManifestInput,
    ToolUsageGuard, DEFAULT_EVENT_CHANNEL_CAPACITY, DEFAULT_MAX_CONCURRENT_PREPARES,
    DEFAULT_PROGRESS_INTERVAL_BYTES,
};
pub use settings::{FileSettingsStore, InstallerSettings, MemorySettingsStore, SettingsStore};
