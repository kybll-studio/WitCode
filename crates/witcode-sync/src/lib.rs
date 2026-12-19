//! Native Rust sync services for WitCode v4.2.0.
//!
//! Implements the six ServiceChannels `mcp-sync`, `plugin-sync`, `skill-sync`,
//! `settings-sync`, `user-config-sync` and `device-sync-state` following the
//! upstream TypeScript services and `contracts/witcode-4.2/service-channels.json`.
//!
//! All six channels are local file-system services (no HTTP/cloud protocol
//! exists upstream at v4.2.0): sync items are exchanged through per-channel
//! export/import payloads and all state is persisted under the paths provided
//! by [`witcode_storage::paths::WitcodePaths`].

pub mod archive;
pub mod channels;
pub mod command_data_sync;
pub mod contract;
pub mod device_sync_state;
pub mod directory_content;
pub mod error;
pub mod hook_data_sync;
pub mod layout;
pub mod mcp_sync;
pub mod plugin_sync;
pub mod settings_sync;
pub mod skill_sync;
pub mod subagent_data_sync;
pub mod text;
pub mod user_config_sync;
pub mod util;
pub mod write_access;

pub use archive::{
    create_archive, extract_archive, ExtractError, ExtractOptions,
    PLUGIN_SYNC_METADATA_ARCHIVE_PATH,
};
pub use channels::{
    channel_name_device_sync_state, channel_name_mcp_sync, channel_name_plugin_sync,
    channel_name_settings_sync, channel_name_skill_sync, channel_name_user_config_sync,
    implemented_channel_names, register_all, register_device_sync_state_channel,
    register_mcp_sync_channel, register_plugin_sync_channel, register_settings_sync_channel,
    register_skill_sync_channel, register_user_config_sync_channel, DeviceSyncStateChannel,
    McpSyncChannel, PluginSyncChannel, SettingsSyncChannel, SkillSyncChannel, SyncServiceSet,
    UserConfigSyncChannel,
};
pub use device_sync_state::{
    DeviceSyncStateOptions, DeviceSyncStateService, NowFn as DeviceSyncStateNowFn,
};
pub use error::{plain_error, SyncResult};
pub use mcp_sync::{McpSyncDependencies, McpSyncOptions, McpSyncService};
pub use plugin_sync::{PluginSyncOptions, PluginSyncService};
pub use settings_sync::{SettingsSyncOptions, SettingsSyncService};
pub use skill_sync::{SkillSyncOptions, SkillSyncService};
pub use user_config_sync::{UserConfigSyncOptions, UserConfigSyncService};
pub use write_access::{
    check_remote_sync_directories_write_access, check_remote_sync_directory_write_access,
    RemoteSyncWriteAccessResult,
};
