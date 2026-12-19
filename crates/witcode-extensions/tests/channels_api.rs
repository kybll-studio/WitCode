mod common;

use std::sync::Arc;
use std::time::Duration;

use common::*;
use serde_json::json;
use witcode_extensions::{
    implemented_channel_names, register_all, ExtensionGrantsChannel, ExtensionGrantsService,
    ExtensionServices, ExtensionViewsChannel, ExtensionsChannel, PluginManagementChannel,
    PluginManagementService, PluginsChannel, PluginsService, EXTENSIONS_EVENTS, EXTENSIONS_METHODS,
    EXTENSION_GRANTS_EVENTS, EXTENSION_GRANTS_METHODS, EXTENSION_VIEWS_EVENTS,
    EXTENSION_VIEWS_METHODS, PLUGINS_EVENTS, PLUGINS_METHODS, PLUGIN_MANAGEMENT_EVENTS,
    PLUGIN_MANAGEMENT_METHODS,
};
use witcode_rpc::Value;
use witcode_storage::paths::WitcodePaths;

fn sorted(values: &[&str]) -> Vec<String> {
    let mut values: Vec<String> = values.iter().map(|value| (*value).to_owned()).collect();
    values.sort();
    values
}

#[test]
fn channel_names_methods_and_events_match_the_4_2_contract() {
    assert_eq!(
        implemented_channel_names(),
        [
            "plugins",
            "plugin-management",
            "extensions",
            "extension-views",
            "extension-grants"
        ]
    );
    assert_eq!(PluginsChannel::channel_name(), "plugins");
    assert_eq!(PluginManagementChannel::channel_name(), "plugin-management");
    assert_eq!(ExtensionsChannel::channel_name(), "extensions");
    assert_eq!(ExtensionViewsChannel::channel_name(), "extension-views");
    assert_eq!(ExtensionGrantsChannel::channel_name(), "extension-grants");

    assert_eq!(
        sorted(PLUGINS_METHODS),
        vec![
            "addMarketplace",
            "getOverview",
            "installPlugin",
            "removeMarketplace",
            "setPluginEnabled",
            "uninstallPlugin",
            "updateMarketplace",
        ]
    );
    assert!(PLUGINS_EVENTS.is_empty());

    assert_eq!(
        sorted(PLUGIN_MANAGEMENT_METHODS),
        vec![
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
        ]
    );
    assert_eq!(
        PLUGIN_MANAGEMENT_EVENTS.to_vec(),
        vec!["onDynamicPluginOperationProgress"]
    );

    assert_eq!(
        sorted(EXTENSIONS_METHODS),
        vec![
            "executeCommand",
            "getLogs",
            "provideMentionItems",
            "reload",
            "reportEnv",
            "reportWorkbench",
        ]
    );
    assert_eq!(
        sorted(EXTENSIONS_EVENTS),
        vec![
            "onDynamicContributions",
            "onDynamicHostStatus",
            "onDynamicLogs",
        ]
    );

    assert_eq!(
        sorted(EXTENSION_VIEWS_METHODS),
        vec![
            "ackDraftRequest",
            "ackNotificationRequest",
            "ackViewOpen",
            "closeView",
            "prepareView",
            "viewRequest",
        ]
    );
    assert_eq!(
        sorted(EXTENSION_VIEWS_EVENTS),
        vec![
            "onDynamicDraftRequests",
            "onDynamicNotificationRequests",
            "onDynamicViewNotifications",
            "onDynamicViewOpenRequests",
        ]
    );

    assert_eq!(
        sorted(EXTENSION_GRANTS_METHODS),
        vec![
            "ackGrantRequest",
            "decideActivation",
            "describeEnable",
            "getRecentActions",
            "grant",
            "revoke",
            "setNotificationsEnabled",
        ]
    );
    assert_eq!(
        sorted(EXTENSION_GRANTS_EVENTS),
        vec!["onDynamicGrantRequests", "onDynamicGrants"]
    );

    assert_eq!(PLUGINS_METHODS.len(), 7);
    assert_eq!(PLUGIN_MANAGEMENT_METHODS.len(), 18);
    assert_eq!(EXTENSIONS_METHODS.len(), 6);
    assert_eq!(EXTENSION_VIEWS_METHODS.len(), 6);
    assert_eq!(EXTENSION_GRANTS_METHODS.len(), 7);
}

#[tokio::test]
async fn register_all_exposes_every_channel_with_unknown_method_and_event_errors() {
    let temp = TempDir::new("channels-api");
    let paths = WitcodePaths::with_base_dir(temp.join("base"));
    let services = ExtensionServices::new(paths.clone());
    let plugins = Arc::new(PluginsService::new(paths.clone()));
    let management = Arc::new(PluginManagementService::new(paths.clone()));
    let harness = Harness::new(Duration::from_secs(10)).await;

    register_all(
        &harness.server,
        Arc::clone(&plugins),
        Arc::clone(&management),
        Arc::clone(&services.extensions),
        Arc::clone(&services.views),
        Arc::clone(&services.grants),
    );

    for name in implemented_channel_names() {
        let channel = harness.client.get_channel(name);
        let error = channel
            .call("definitelyMissing", args(vec![json!({})]))
            .await
            .err()
            .unwrap_or_else(|| panic!("{name} should reject unknown methods"));
        assert_eq!(
            error_message(&error),
            "Method not found: definitelyMissing",
            "unexpected error for {name}"
        );
    }

    // Channel wrappers can also be constructed directly from a service handle; unknown events
    // are rejected by `ServerChannel::listen` itself.
    let plugins_channel = PluginsChannel::new(Arc::clone(&plugins));
    let management_channel = PluginManagementChannel::new(Arc::clone(&management));
    let extensions_channel = ExtensionsChannel::new(Arc::clone(&services.extensions));
    let views_channel = ExtensionViewsChannel::new(Arc::clone(&services.views));
    let grants_channel = ExtensionGrantsChannel::new(Arc::clone(&services.grants));

    let errors = [
        (
            "plugins",
            direct_listen_error(plugins.as_ref(), "onDefinitelyMissing", Value::Undefined),
        ),
        (
            "plugin-management",
            direct_listen_error(management.as_ref(), "onDefinitelyMissing", Value::Undefined),
        ),
        (
            "extensions",
            direct_listen_error(
                services.extensions.as_ref(),
                "onDefinitelyMissing",
                Value::Undefined,
            ),
        ),
        (
            "extension-views",
            direct_listen_error(
                services.views.as_ref(),
                "onDefinitelyMissing",
                Value::Undefined,
            ),
        ),
        (
            "extension-grants",
            direct_listen_error(
                services.grants.as_ref(),
                "onDefinitelyMissing",
                Value::Undefined,
            ),
        ),
        (
            "plugins-channel",
            direct_listen_error(&plugins_channel, "onDefinitelyMissing", Value::Undefined),
        ),
        (
            "plugin-management-channel",
            direct_listen_error(&management_channel, "onDefinitelyMissing", Value::Undefined),
        ),
        (
            "extensions-channel",
            direct_listen_error(&extensions_channel, "onDefinitelyMissing", Value::Undefined),
        ),
        (
            "extension-views-channel",
            direct_listen_error(&views_channel, "onDefinitelyMissing", Value::Undefined),
        ),
        (
            "extension-grants-channel",
            direct_listen_error(&grants_channel, "onDefinitelyMissing", Value::Undefined),
        ),
    ];
    for (name, error) in errors {
        assert_eq!(
            error_message(&error),
            "Event not found: onDefinitelyMissing",
            "unexpected error for {name}"
        );
    }

    let _ = ExtensionGrantsService::from_runtime(Arc::clone(&services.runtime));
}
