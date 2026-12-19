//! `witcode-rpc` channel handlers for `plugins`, `plugin-management`, `extensions`,
//! `extension-views` and `extension-grants`.
//!
//! Dispatch mirrors upstream `ProxyChannel.fromService`: wire arguments are positional arrays
//! (a single params object), results are JSON values, unknown methods return
//! `Method not found: <command>` and unknown events return `Event not found: <event>`.

use std::sync::Arc;

use witcode_rpc::{
    BoxFuture, CancellationToken, ChannelServer, Error, EventListener, ServerChannel, Subscription,
    Value,
};
use witcode_shared::channels::service_channels;

use crate::extension_grants::ExtensionGrantsService;
use crate::extension_views::ExtensionViewsService;
use crate::extensions::ExtensionsService;
use crate::plugin_management::PluginManagementService;
use crate::plugins::PluginsService;

pub const PLUGINS_METHODS: &[&str] = &[
    "addMarketplace",
    "getOverview",
    "installPlugin",
    "removeMarketplace",
    "setPluginEnabled",
    "uninstallPlugin",
    "updateMarketplace",
];
pub const PLUGINS_EVENTS: &[&str] = &[];

pub const PLUGIN_MANAGEMENT_METHODS: &[&str] = &[
    "addPluginMarketplace",
    "cancelPluginOperation",
    "configurePlugin",
    "describePlugin",
    "getPluginReferenceCatalog",
    "getPluginsOverview",
    "installPlugin",
    "listPlugins",
    "removePluginMarketplace",
    "resetPluginConfig",
    "resolveSuggestedPluginReference",
    "restoreBuiltinPlugin",
    "setPluginEnabled",
    "setWorkspacePluginTrust",
    "uninstallPlugin",
    "updatePlugin",
    "updatePluginMarketplace",
    "validatePlugin",
];
pub const PLUGIN_MANAGEMENT_EVENTS: &[&str] = &["onDynamicPluginOperationProgress"];

pub const EXTENSIONS_METHODS: &[&str] = &[
    "executeCommand",
    "getLogs",
    "provideMentionItems",
    "reload",
    "reportEnv",
    "reportWorkbench",
];
pub const EXTENSIONS_EVENTS: &[&str] = &[
    "onDynamicContributions",
    "onDynamicHostStatus",
    "onDynamicLogs",
];

pub const EXTENSION_VIEWS_METHODS: &[&str] = &[
    "ackDraftRequest",
    "ackNotificationRequest",
    "ackViewOpen",
    "closeView",
    "prepareView",
    "viewRequest",
];
pub const EXTENSION_VIEWS_EVENTS: &[&str] = &[
    "onDynamicDraftRequests",
    "onDynamicNotificationRequests",
    "onDynamicViewNotifications",
    "onDynamicViewOpenRequests",
];

pub const EXTENSION_GRANTS_METHODS: &[&str] = &[
    "ackGrantRequest",
    "decideActivation",
    "describeEnable",
    "getRecentActions",
    "grant",
    "revoke",
    "setNotificationsEnabled",
];
pub const EXTENSION_GRANTS_EVENTS: &[&str] = &["onDynamicGrantRequests", "onDynamicGrants"];

macro_rules! define_extension_channel {
    ($channel:ident, $service:ty, $register:ident, $name:path) => {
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
                $name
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
                arg: Value,
                listener: EventListener,
            ) -> Result<Subscription, Error> {
                self.service.listen(event, &arg, listener)
            }
        }

        impl<C: Send + Sync + 'static> ServerChannel<C> for $service {
            fn call<'a>(
                &'a self,
                _ctx: Arc<C>,
                command: &'a str,
                arg: Value,
                _cancellation_token: CancellationToken,
            ) -> BoxFuture<'a, Result<Value, Error>> {
                Box::pin(async move { self.dispatch(command, &arg).await })
            }

            fn listen(
                &self,
                _ctx: Arc<C>,
                event: &str,
                arg: Value,
                listener: EventListener,
            ) -> Result<Subscription, Error> {
                self.listen(event, &arg, listener)
            }
        }

        /// Registers the channel on a [`witcode_rpc::ChannelServer`].
        pub fn $register<C: Send + Sync + 'static>(
            server: &ChannelServer<C>,
            service: impl Into<Arc<$service>>,
        ) {
            server.register_channel($name, Arc::new($channel::new(service)));
        }
    };
}

define_extension_channel!(
    PluginsChannel,
    PluginsService,
    register_plugins_channel,
    service_channels::PLUGINS
);
define_extension_channel!(
    PluginManagementChannel,
    PluginManagementService,
    register_plugin_management_channel,
    service_channels::PLUGIN_MANAGEMENT
);
define_extension_channel!(
    ExtensionsChannel,
    ExtensionsService,
    register_extensions_channel,
    service_channels::EXTENSIONS
);
define_extension_channel!(
    ExtensionViewsChannel,
    ExtensionViewsService,
    register_extension_views_channel,
    service_channels::EXTENSION_VIEWS
);
define_extension_channel!(
    ExtensionGrantsChannel,
    ExtensionGrantsService,
    register_extension_grants_channel,
    service_channels::EXTENSION_GRANTS
);

/// Registers all five extension-family channels on `server`.
pub fn register_all<C: Send + Sync + 'static>(
    server: &ChannelServer<C>,
    plugins: impl Into<Arc<PluginsService>>,
    plugin_management: impl Into<Arc<PluginManagementService>>,
    extensions: impl Into<Arc<ExtensionsService>>,
    views: impl Into<Arc<ExtensionViewsService>>,
    grants: impl Into<Arc<ExtensionGrantsService>>,
) {
    register_plugins_channel(server, plugins);
    register_plugin_management_channel(server, plugin_management);
    register_extensions_channel(server, extensions);
    register_extension_views_channel(server, views);
    register_extension_grants_channel(server, grants);
}

/// Channel names implemented by this crate.
pub fn implemented_channel_names() -> [&'static str; 5] {
    [
        service_channels::PLUGINS,
        service_channels::PLUGIN_MANAGEMENT,
        service_channels::EXTENSIONS,
        service_channels::EXTENSION_VIEWS,
        service_channels::EXTENSION_GRANTS,
    ]
}
