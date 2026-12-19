//! WitCode extension host supervisor.
//!
//! Manages a standalone Node.js extension host child process over
//! newline-delimited JSON-RPC, validates plugin manifests, authorizes
//! capability calls against manifest declarations and user grants, and exposes
//! the vendor extension-host channel semantics (declarations, commands, views,
//! contributions, logs, subscriptions, crash recovery and liveness probes).

pub(crate) mod actor;
pub mod bootstrap;
pub mod capability;
pub mod env;
pub mod errors;
pub mod grants;
pub mod logs;
pub mod manifest;
pub mod protocol;
pub mod repl;
pub mod state;
pub mod supervisor;

pub use capability::{CapabilityFuture, CapabilityHost, UnavailableCapabilityHost};
pub use env::{
    build_extension_host_env, build_extension_host_env_with_preinstalled,
    current_preinstalled_tools_release, locate_in_directory, locate_in_path,
    locate_in_path_with_candidates, normalize_proxy_url, preinstalled_bin_dir_from_env,
    preinstalled_tools_bin_dir, resolve_node_binary, resolve_node_binary_with_environment,
    resolve_preinstalled_tools_release, NetworkSettings, NodeSearchEnvironment,
    PreinstalledToolsRelease, EXTENSION_HOST_ENV_ALLOWLIST, WITCODE_PREINSTALLED_TOOLS_BIN_DIR_ENV,
    WITCODE_PREINSTALLED_TOOLS_DATA_ROOT_ENV, WITCODE_RUNTIME_ENV,
};
pub use errors::{ExtensionError, SupervisorError, WireError, EXTENSION_ERROR_CODES};
pub use grants::{
    authorize_capability, get_capability, grant_covers, grants_cover, normalize_grants,
    CapabilityDef, CapabilityKind, ExtensionGrant, ExtensionProtocols, PluginPolicy, ProtocolName,
    CAPABILITIES, EXTENSION_API_VERSION, EXTENSION_GRANTS,
};
pub use logs::{
    truncate_extension_log_message, ExtensionLogEntry, ExtensionLogLevel, ExtensionLogsSnapshot,
    LogStore, EXTENSION_LOG_BUFFER_LIMIT, EXTENSION_LOG_MESSAGE_MAX_BYTES,
    EXTENSION_LOG_TRUNCATED_MARKER,
};
pub use manifest::{
    is_safe_relative_main, load_plugin_declaration, resolve_plugin_declaration, Declarations,
    ExtensionDeclaration, ManifestError, WireExtensionDeclaration, PLUGIN_MANIFEST_CANDIDATES,
};
pub use protocol::{CapabilityRequestInput, CapabilitySubscriptionMessage, IncomingMessage};
pub use repl::{
    NodeReplCancel, NodeReplConfig, NodeReplError, NodeReplManager, ReplErrorInfo, ReplImage,
    ReplOutput, ReplRequest,
};
pub use state::{validate_view_notification, ExtensionHostState, ExtensionHostStatus, Shared};
pub use supervisor::{is_running, ExtensionSupervisor, SupervisorConfig};

/// Re-exported so hosts can build one shared preinstalled-tools environment snapshot.
pub use witcode_shared::PreinstalledEnvironment;
