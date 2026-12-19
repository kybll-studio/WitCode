//! Native Rust implementation of the WitCode v4.2.0 extension-family services:
//!
//! * `plugins` — local plugin store overview and mutations (7 methods, no events)
//! * `plugin-management` — marketplace and plugin management (18 methods, operation progress)
//! * `extensions` — extension host facade (6 methods, contributions/status/logs events)
//! * `extension-views` — extension view instances and window request relays (6 methods, 4 events)
//! * `extension-grants` — extension grant records/audit and consent relay (7 methods, 2 events)
//!
//! No Node.js runtime is embedded. Real extension process execution lives behind the
//! injectable [`ExtensionHostBackend`] trait; the default backend reports the host as
//! unavailable and never fakes a running state.

pub mod builtin_plugins;
pub mod channels;
pub mod events;
pub mod extension_grants;
pub mod extension_host;
pub mod extension_manifest;
pub mod extension_runtime;
pub mod extension_views;
pub mod extensions;
pub mod plugin_management;
pub mod plugin_marketplace;
pub mod plugin_scan;
pub mod plugin_store;
pub mod plugins;
pub mod util;
pub mod wire;

pub use builtin_plugins::{
    seed_builtin_official_plugins, BuiltinPluginSeedReport, SeededBuiltinPlugin,
    BUILTIN_OFFICIAL_PLUGIN_NAMES, BUILTIN_SEED_MARKER_FILE,
};
pub use channels::{
    implemented_channel_names, register_all, register_extension_grants_channel,
    register_extension_views_channel, register_extensions_channel,
    register_plugin_management_channel, register_plugins_channel, ExtensionGrantsChannel,
    ExtensionViewsChannel, ExtensionsChannel, PluginManagementChannel, PluginsChannel,
    EXTENSIONS_EVENTS, EXTENSIONS_METHODS, EXTENSION_GRANTS_EVENTS, EXTENSION_GRANTS_METHODS,
    EXTENSION_VIEWS_EVENTS, EXTENSION_VIEWS_METHODS, PLUGINS_EVENTS, PLUGINS_METHODS,
    PLUGIN_MANAGEMENT_EVENTS, PLUGIN_MANAGEMENT_METHODS,
};
pub use extension_grants::{ExtensionGrantsService, ExtensionServices};
pub use extension_host::{
    ExtensionHostBackend, ExtensionHostError, ExtensionHostState, ExtensionHostStatus,
    ExtensionSandboxRegistrar, HostSubscription, MentionToolBackend, MentionToolRequest,
    MentionToolResponse, UnavailableExtensionHostBackend,
};
pub use extension_manifest::{
    ExtensionDeclaration, ExtensionDeclarations, ManifestIssue, StaticCommand, StaticExtension,
    StaticPlugin, StaticSlotItem, StaticSlotTarget, StaticView,
};
pub use extension_runtime::{ExtFailure, ExtensionOptions, ExtensionRuntime};
pub use extension_views::ExtensionViewsService;
pub use extensions::ExtensionsService;
pub use plugin_management::{PluginManagementOptions, PluginManagementService};
pub use plugin_marketplace::MarketplaceHttp;
pub use plugin_store::{PluginMetadata, PluginStore};
pub use plugins::{PluginsOptions, PluginsService};
