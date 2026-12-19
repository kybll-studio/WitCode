//! `witcode-rpc` channel adapters and registration helpers for the six sync
//! ServiceChannels.

use std::sync::Arc;

use witcode_rpc::{
    BoxFuture, CancellationToken, ChannelServer, Error, EventListener, ServerChannel, Subscription,
    Value,
};
use witcode_shared::channels::service_channels::{
    DEVICE_SYNC_STATE, MCP_SYNC, PLUGIN_SYNC, SETTINGS_SYNC, SKILL_SYNC, USER_CONFIG_SYNC,
};
use witcode_storage::paths::WitcodePaths;

use crate::device_sync_state::DeviceSyncStateService;
use crate::mcp_sync::McpSyncService;
use crate::plugin_sync::PluginSyncService;
use crate::settings_sync::SettingsSyncService;
use crate::skill_sync::SkillSyncService;
use crate::user_config_sync::UserConfigSyncService;
use crate::util::event_not_found;

macro_rules! define_sync_channel {
    ($channel:ident, $service:ty, $name_expr:expr) => {
        /// `ServerChannel` adapter wrapping the service for `witcode-rpc`.
        pub struct $channel {
            service: Arc<$service>,
        }

        impl $channel {
            pub fn new(service: impl Into<Arc<$service>>) -> Self {
                Self {
                    service: service.into(),
                }
            }

            pub fn channel_name() -> &'static str {
                $name_expr
            }
        }

        impl<C: Send + Sync + 'static> ServerChannel<C> for $channel {
            fn call<'a>(
                &'a self,
                _ctx: Arc<C>,
                command: &'a str,
                arg: Value,
                _cancellation_token: CancellationToken,
            ) -> BoxFuture<'a, Result<Value, Error>> {
                Box::pin(async move { self.service.dispatch(command, &arg).await })
            }

            fn listen(
                &self,
                _ctx: Arc<C>,
                event: &str,
                _arg: Value,
                _listener: EventListener,
            ) -> Result<Subscription, Error> {
                // Contracts declare no events for these channels.
                Err(event_not_found(event))
            }
        }
    };
}

define_sync_channel!(McpSyncChannel, McpSyncService, MCP_SYNC);
define_sync_channel!(PluginSyncChannel, PluginSyncService, PLUGIN_SYNC);
define_sync_channel!(SkillSyncChannel, SkillSyncService, SKILL_SYNC);
define_sync_channel!(SettingsSyncChannel, SettingsSyncService, SETTINGS_SYNC);
define_sync_channel!(
    UserConfigSyncChannel,
    UserConfigSyncService,
    USER_CONFIG_SYNC
);
define_sync_channel!(
    DeviceSyncStateChannel,
    DeviceSyncStateService,
    DEVICE_SYNC_STATE
);

pub fn channel_name_mcp_sync() -> &'static str {
    MCP_SYNC
}

pub fn channel_name_plugin_sync() -> &'static str {
    PLUGIN_SYNC
}

pub fn channel_name_skill_sync() -> &'static str {
    SKILL_SYNC
}

pub fn channel_name_settings_sync() -> &'static str {
    SETTINGS_SYNC
}

pub fn channel_name_user_config_sync() -> &'static str {
    USER_CONFIG_SYNC
}

pub fn channel_name_device_sync_state() -> &'static str {
    DEVICE_SYNC_STATE
}

pub fn register_mcp_sync_channel<C: Send + Sync + 'static>(
    server: &ChannelServer<C>,
    service: impl Into<Arc<McpSyncService>>,
) {
    server.register_channel(
        McpSyncChannel::channel_name(),
        Arc::new(McpSyncChannel::new(service)),
    );
}

pub fn register_plugin_sync_channel<C: Send + Sync + 'static>(
    server: &ChannelServer<C>,
    service: impl Into<Arc<PluginSyncService>>,
) {
    server.register_channel(
        PluginSyncChannel::channel_name(),
        Arc::new(PluginSyncChannel::new(service)),
    );
}

pub fn register_skill_sync_channel<C: Send + Sync + 'static>(
    server: &ChannelServer<C>,
    service: impl Into<Arc<SkillSyncService>>,
) {
    server.register_channel(
        SkillSyncChannel::channel_name(),
        Arc::new(SkillSyncChannel::new(service)),
    );
}

pub fn register_settings_sync_channel<C: Send + Sync + 'static>(
    server: &ChannelServer<C>,
    service: impl Into<Arc<SettingsSyncService>>,
) {
    server.register_channel(
        SettingsSyncChannel::channel_name(),
        Arc::new(SettingsSyncChannel::new(service)),
    );
}

pub fn register_user_config_sync_channel<C: Send + Sync + 'static>(
    server: &ChannelServer<C>,
    service: impl Into<Arc<UserConfigSyncService>>,
) {
    server.register_channel(
        UserConfigSyncChannel::channel_name(),
        Arc::new(UserConfigSyncChannel::new(service)),
    );
}

pub fn register_device_sync_state_channel<C: Send + Sync + 'static>(
    server: &ChannelServer<C>,
    service: impl Into<Arc<DeviceSyncStateService>>,
) {
    server.register_channel(
        DeviceSyncStateChannel::channel_name(),
        Arc::new(DeviceSyncStateChannel::new(service)),
    );
}

/// All six services needed by [`register_all`].
#[derive(Clone)]
pub struct SyncServiceSet {
    pub mcp: Arc<McpSyncService>,
    pub plugin: Arc<PluginSyncService>,
    pub skill: Arc<SkillSyncService>,
    pub settings: Arc<SettingsSyncService>,
    pub user_config: Arc<UserConfigSyncService>,
    pub device_sync_state: Arc<DeviceSyncStateService>,
}

impl SyncServiceSet {
    pub fn new(
        mcp: Arc<McpSyncService>,
        plugin: Arc<PluginSyncService>,
        skill: Arc<SkillSyncService>,
        settings: Arc<SettingsSyncService>,
        user_config: Arc<UserConfigSyncService>,
        device_sync_state: Arc<DeviceSyncStateService>,
    ) -> Self {
        Self {
            mcp,
            plugin,
            skill,
            settings,
            user_config,
            device_sync_state,
        }
    }

    /// Builds default services for the given paths (no MCP callbacks).
    pub fn from_paths(paths: &WitcodePaths) -> Self {
        Self {
            mcp: Arc::new(McpSyncService::new(paths.clone())),
            plugin: Arc::new(PluginSyncService::new(paths.clone())),
            skill: Arc::new(SkillSyncService::new(paths.clone())),
            settings: Arc::new(SettingsSyncService::new(paths.clone())),
            user_config: Arc::new(UserConfigSyncService::new(paths.clone())),
            device_sync_state: Arc::new(DeviceSyncStateService::new(paths.clone())),
        }
    }
}

/// Registers all six sync channels (`mcp-sync`, `plugin-sync`, `skill-sync`,
/// `settings-sync`, `user-config-sync`, `device-sync-state`).
pub fn register_all<C: Send + Sync + 'static>(
    server: &ChannelServer<C>,
    services: &SyncServiceSet,
) {
    register_mcp_sync_channel(server, Arc::clone(&services.mcp));
    register_plugin_sync_channel(server, Arc::clone(&services.plugin));
    register_skill_sync_channel(server, Arc::clone(&services.skill));
    register_settings_sync_channel(server, Arc::clone(&services.settings));
    register_user_config_sync_channel(server, Arc::clone(&services.user_config));
    register_device_sync_state_channel(server, Arc::clone(&services.device_sync_state));
}

/// Channel names implemented by this crate, checked against
/// `witcode_shared::channels::service_channels`.
pub fn implemented_channel_names() -> [&'static str; 6] {
    [
        MCP_SYNC,
        PLUGIN_SYNC,
        SKILL_SYNC,
        SETTINGS_SYNC,
        USER_CONFIG_SYNC,
        DEVICE_SYNC_STATE,
    ]
}
