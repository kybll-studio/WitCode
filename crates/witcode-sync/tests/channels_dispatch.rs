mod common;

use std::sync::Arc;
use std::time::Duration;

use common::*;
use serde_json::json;
use witcode_rpc::ServerChannel;
use witcode_storage::paths::WitcodePaths;
use witcode_sync::{
    implemented_channel_names, register_all, DeviceSyncStateChannel, DeviceSyncStateService,
    McpSyncChannel, McpSyncService, PluginSyncChannel, PluginSyncService, SettingsSyncChannel,
    SettingsSyncService, SkillSyncChannel, SkillSyncService, SyncServiceSet, UserConfigSyncChannel,
    UserConfigSyncService,
};

#[tokio::test]
async fn register_all_dispatches_all_six_channels_and_rejects_unknown_methods() {
    assert_eq!(
        implemented_channel_names(),
        [
            "mcp-sync",
            "plugin-sync",
            "skill-sync",
            "settings-sync",
            "user-config-sync",
            "device-sync-state",
        ]
    );

    let dir = TempDir::new("all-channels");
    let paths = WitcodePaths::with_base_dir(dir.path());
    let services = SyncServiceSet::from_paths(&paths);
    let harness = Harness::new(Duration::from_millis(200)).await;
    register_all(&harness.server, &services);

    // mcp-sync
    let mcp = harness.client.get_channel("mcp-sync");
    let listed = call_no_args(&mcp, "listSyncItems").await;
    let listed = to_json(&listed);
    assert_eq!(listed["items"], json!([]));
    assert_eq!(listed["homeDir"], json!(dir.path().to_string_lossy()));
    assert_eq!(
        call_error(&mcp, "noSuchMethod", json!({})).await,
        "Method not found: noSuchMethod"
    );

    // plugin-sync
    let plugin = harness.client.get_channel("plugin-sync");
    let listed = call_no_args(&plugin, "listSyncItems").await;
    let listed = to_json(&listed);
    assert_eq!(listed["items"], json!([]));
    assert_eq!(
        call_error(&plugin, "unknownPluginMethod", json!({})).await,
        "Method not found: unknownPluginMethod"
    );

    // skill-sync
    let skill = harness.client.get_channel("skill-sync");
    let listed = call_no_args(&skill, "listSyncItems").await;
    let listed = to_json(&listed);
    assert_eq!(listed["items"], json!([]));
    assert_eq!(
        call_error(&skill, "unknownSkillMethod", json!({})).await,
        "Method not found: unknownSkillMethod"
    );

    // settings-sync
    let settings = harness.client.get_channel("settings-sync");
    let status = call_no_args(&settings, "getClaudeAgentsFileMigrationStatus").await;
    let status = to_json(&status);
    assert_eq!(status["sourceExists"], json!(false));
    assert_eq!(status["supported"], json!(false));
    assert_eq!(status["unavailableReason"], json!("missingSource"));
    assert_eq!(
        call_error(&settings, "unknownSettingsMethod", json!({})).await,
        "Method not found: unknownSettingsMethod"
    );

    // user-config-sync
    let user_config = harness.client.get_channel("user-config-sync");
    let listed = call_json(
        &user_config,
        "listSyncItems",
        json!({ "category": "commands" }),
    )
    .await;
    assert_eq!(listed["items"], json!([]));
    let unknown_category = call_error(
        &user_config,
        "listSyncItems",
        json!({ "category": "bogus" }),
    )
    .await;
    assert!(
        unknown_category.contains("unknown user config sync category: bogus"),
        "unexpected error: {unknown_category}"
    );
    assert_eq!(
        call_error(&user_config, "unknownUserConfigMethod", json!({})).await,
        "Method not found: unknownUserConfigMethod"
    );

    // device-sync-state
    let device = harness.client.get_channel("device-sync-state");
    let states = call_no_args(&device, "getDeviceSyncStates").await;
    assert_eq!(to_json(&states), json!({}));
    assert_eq!(
        call_error(&device, "unknownDeviceMethod", json!({})).await,
        "Method not found: unknownDeviceMethod"
    );
}

#[tokio::test]
async fn channel_listen_rejects_unknown_events_with_contract_message() {
    let dir = TempDir::new("unknown-events");
    let paths = WitcodePaths::with_base_dir(dir.path());
    let ctx: Arc<String> = Arc::new("ctx".to_owned());
    let listener: witcode_rpc::EventListener = Arc::new(|_| {});

    let mcp = McpSyncChannel::new(Arc::new(McpSyncService::new(paths.clone())));
    let error = ServerChannel::<String>::listen(
        &mcp,
        ctx.clone(),
        "mcpEvent",
        witcode_rpc::Value::Undefined,
        listener.clone(),
    )
    .err()
    .expect("unknown event must fail");
    assert_eq!(error.message(), "Event not found: mcpEvent");

    let plugin = PluginSyncChannel::new(Arc::new(PluginSyncService::new(paths.clone())));
    let error = ServerChannel::<String>::listen(
        &plugin,
        ctx.clone(),
        "pluginEvent",
        witcode_rpc::Value::Undefined,
        listener.clone(),
    )
    .err()
    .expect("unknown event must fail");
    assert_eq!(error.message(), "Event not found: pluginEvent");

    let skill = SkillSyncChannel::new(Arc::new(SkillSyncService::new(paths.clone())));
    let error = ServerChannel::<String>::listen(
        &skill,
        ctx.clone(),
        "skillEvent",
        witcode_rpc::Value::Undefined,
        listener.clone(),
    )
    .err()
    .expect("unknown event must fail");
    assert_eq!(error.message(), "Event not found: skillEvent");

    let settings = SettingsSyncChannel::new(Arc::new(SettingsSyncService::new(paths.clone())));
    let error = ServerChannel::<String>::listen(
        &settings,
        ctx.clone(),
        "settingsEvent",
        witcode_rpc::Value::Undefined,
        listener.clone(),
    )
    .err()
    .expect("unknown event must fail");
    assert_eq!(error.message(), "Event not found: settingsEvent");

    let user_config =
        UserConfigSyncChannel::new(Arc::new(UserConfigSyncService::new(paths.clone())));
    let error = ServerChannel::<String>::listen(
        &user_config,
        ctx.clone(),
        "userConfigEvent",
        witcode_rpc::Value::Undefined,
        listener.clone(),
    )
    .err()
    .expect("unknown event must fail");
    assert_eq!(error.message(), "Event not found: userConfigEvent");

    let device = DeviceSyncStateChannel::new(Arc::new(DeviceSyncStateService::new(paths)));
    let error = ServerChannel::<String>::listen(
        &device,
        ctx,
        "deviceEvent",
        witcode_rpc::Value::Undefined,
        listener,
    )
    .err()
    .expect("unknown event must fail");
    assert_eq!(error.message(), "Event not found: deviceEvent");

    // The client proxy reports the rejected listen by closing without events.
    let harness = Harness::new(Duration::from_millis(200)).await;
    let services = SyncServiceSet::from_paths(&WitcodePaths::with_base_dir(dir.path()));
    register_all(&harness.server, &services);
    let channel = harness.client.get_channel("skill-sync");
    let mut subscription = channel
        .listen("nope", common::args(Vec::new()))
        .await
        .expect("listen request sent");
    let received = tokio::time::timeout(Duration::from_secs(1), subscription.recv()).await;
    assert!(
        matches!(received, Ok(None)),
        "rejected listen must yield no events"
    );
}
