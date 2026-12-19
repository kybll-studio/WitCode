mod common;

use std::sync::Arc;
use std::time::Duration;

use common::*;
use serde_json::json;
use witcode_extensions::{register_plugins_channel, PluginsOptions, PluginsService};
use witcode_rpc::Value;
use witcode_storage::paths::WitcodePaths;

#[tokio::test]
async fn plugins_channel_overview_marketplace_and_plugin_lifecycle() {
    let temp = TempDir::new("plugins-lifecycle");
    let paths = WitcodePaths::with_base_dir(temp.join("base"));
    let workspace = temp.join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let market_dir = temp.join("marketplace");
    create_demo_marketplace(&market_dir);

    let harness = Harness::new(Duration::from_secs(10)).await;
    let service = Arc::new(PluginsService::with_options(PluginsOptions::new(
        paths.clone(),
    )));
    register_plugins_channel(&harness.server, Arc::clone(&service));
    let channel = harness.client.get_channel("plugins");
    let workspace_str = workspace.to_string_lossy().into_owned();

    // Empty store: defaults are seeded on overview.
    let overview = call_json(
        &channel,
        "getOverview",
        json!({ "workspacePath": workspace_str }),
    )
    .await;
    assert_eq!(overview["capability"]["supported"], true);
    let marketplace_ids: Vec<&str> = overview["marketplaces"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|item| item["id"].as_str())
        .collect();
    assert!(marketplace_ids.contains(&"zcode-plugins-official"));
    assert!(marketplace_ids.contains(&"claude-plugins-official"));
    assert_eq!(overview["availablePlugins"], json!([]));
    assert_eq!(overview["installedPlugins"], json!([]));

    // Add local marketplace.
    call_void(
        &channel,
        "addMarketplace",
        json!({
            "workspacePath": workspace_str,
            "source": market_dir.to_string_lossy(),
        }),
    )
    .await;
    let known = read_json(&paths.cli_plugins_dir().join("known_marketplaces.json"));
    assert!(known["marketplaces"]
        .as_array()
        .unwrap()
        .iter()
        .any(|record| record["id"] == "local-test"));

    let overview = call_json(
        &channel,
        "getOverview",
        json!({ "workspacePath": workspace_str }),
    )
    .await;
    let local = overview["marketplaces"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["id"] == "local-test")
        .expect("local marketplace in overview");
    assert_eq!(local["pluginCount"], 2);
    assert_eq!(local["isOfficial"], false);
    assert_eq!(local["source"]["source"], "directory");
    let available = overview["availablePlugins"].as_array().unwrap();
    assert_eq!(available.len(), 2);
    let demo = available
        .iter()
        .find(|item| item["id"] == "demo@local-test")
        .expect("demo available");
    assert_eq!(demo["installed"], false);
    assert_eq!(demo["version"], "1.0.0");
    assert_eq!(demo["description"], "Demo plugin");
    assert_eq!(demo["listing"]["displayName"], "Demo Plugin");

    // Install, verify persistence in installed_plugins.json and config.json.
    call_void(
        &channel,
        "installPlugin",
        json!({
            "workspacePath": workspace_str,
            "pluginName": "demo",
            "marketplace": "local-test",
        }),
    )
    .await;
    let installed_file = read_json(&paths.cli_plugins_dir().join("installed_plugins.json"));
    let records = installed_file["plugins"].as_array().unwrap();
    assert_eq!(records.len(), 1);
    assert_eq!(records[0]["id"], "demo@local-test");
    let install_path = records[0]["installPath"].as_str().unwrap().to_owned();
    assert!(std::path::Path::new(&install_path)
        .join(".witcode-plugin")
        .join("plugin.json")
        .is_file());
    let config = read_json(&paths.cli_config_file());
    assert_eq!(config["plugins"]["enabledPlugins"]["demo@local-test"], true);

    let overview = call_json(
        &channel,
        "getOverview",
        json!({ "workspacePath": workspace_str }),
    )
    .await;
    let installed = overview["installedPlugins"].as_array().unwrap();
    assert_eq!(installed.len(), 1);
    assert_eq!(installed[0]["id"], "demo@local-test");
    assert_eq!(installed[0]["enabled"], true);
    assert_eq!(installed[0]["scope"], "user");
    assert_eq!(installed[0]["installPath"], install_path);
    assert!(installed[0]["componentTypes"]
        .as_array()
        .unwrap()
        .iter()
        .any(|kind| kind == "command"));
    let available_demo = overview["availablePlugins"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["id"] == "demo@local-test")
        .unwrap();
    assert_eq!(available_demo["installed"], true);

    // Disable then verify config + overview.
    call_void(
        &channel,
        "setPluginEnabled",
        json!({
            "workspacePath": workspace_str,
            "pluginName": "demo",
            "marketplace": "local-test",
            "enabled": false,
        }),
    )
    .await;
    let config = read_json(&paths.cli_config_file());
    assert_eq!(
        config["plugins"]["enabledPlugins"]["demo@local-test"],
        false
    );
    let overview = call_json(
        &channel,
        "getOverview",
        json!({ "workspacePath": workspace_str }),
    )
    .await;
    assert_eq!(overview["installedPlugins"][0]["enabled"], false);

    // Uninstall removes record, config entry and cache.
    call_void(
        &channel,
        "uninstallPlugin",
        json!({
            "workspacePath": workspace_str,
            "pluginName": "demo",
            "marketplace": "local-test",
        }),
    )
    .await;
    let installed_file = read_json(&paths.cli_plugins_dir().join("installed_plugins.json"));
    assert_eq!(installed_file["plugins"], json!([]));
    let config = read_json(&paths.cli_config_file());
    assert!(config["plugins"]["enabledPlugins"]
        .get("demo@local-test")
        .is_none());
    assert!(!std::path::Path::new(&install_path).exists());
    let overview = call_json(
        &channel,
        "getOverview",
        json!({ "workspacePath": workspace_str }),
    )
    .await;
    assert_eq!(overview["installedPlugins"], json!([]));

    // Update marketplace and remove marketplace.
    let updated = call_json(
        &channel,
        "updateMarketplace",
        json!({ "workspacePath": workspace_str, "marketplace": "local-test" }),
    )
    .await;
    assert!(updated["marketplaces"]
        .as_array()
        .unwrap()
        .iter()
        .any(|item| item["id"] == "local-test"));
    assert_eq!(updated["diagnostics"], json!([]));
    call_void(
        &channel,
        "removeMarketplace",
        json!({ "workspacePath": workspace_str, "marketplace": "local-test" }),
    )
    .await;
    let overview = call_json(
        &channel,
        "getOverview",
        json!({ "workspacePath": workspace_str }),
    )
    .await;
    assert!(!overview["marketplaces"]
        .as_array()
        .unwrap()
        .iter()
        .any(|item| item["id"] == "local-test"));

    // Unknown plugin / marketplace errors.
    let error = call_error(
        &channel,
        "installPlugin",
        json!({ "workspacePath": workspace_str, "pluginName": "nope", "marketplace": "local-test" }),
    )
    .await;
    assert_eq!(error_message(&error), "Marketplace not found: local-test");
    let error = call_error(
        &channel,
        "updateMarketplace",
        json!({ "workspacePath": workspace_str, "marketplace": "missing-market" }),
    )
    .await;
    assert_eq!(
        error_message(&error),
        "Marketplace not found: missing-market"
    );

    // Unknown method and unknown event messages.
    let error = channel
        .call("bogus", args(vec![json!({})]))
        .await
        .unwrap_err();
    assert_eq!(error_message(&error), "Method not found: bogus");
    let error = direct_listen_error(service.as_ref(), "onDynamicAnything", Value::Undefined);
    assert_eq!(error_message(&error), "Event not found: onDynamicAnything");
}

#[tokio::test]
async fn plugins_channel_rejects_path_escaping_plugin_source() {
    let temp = TempDir::new("plugins-escape");
    let paths = WitcodePaths::with_base_dir(temp.join("base"));
    let workspace = temp.join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();

    // Valid plugin placed outside the marketplace directory.
    let outside_plugin = temp.join("outside").join("evil");
    write_plugin_manifest(
        &outside_plugin,
        &json!({ "name": "evil", "version": "9.9.9", "description": "Outside plugin" }),
    );
    let market_dir = temp.join("market").join("nested");
    std::fs::create_dir_all(&market_dir).unwrap();
    write_json(
        &market_dir.join("marketplace.json"),
        &json!({
            "name": "escape-market",
            "plugins": [
                {
                    "name": "evil",
                    "source": "../../outside/evil",
                    "version": "9.9.9"
                }
            ]
        }),
    );

    let harness = Harness::new(Duration::from_secs(10)).await;
    register_plugins_channel(&harness.server, PluginsService::new(paths.clone()));
    let channel = harness.client.get_channel("plugins");
    let workspace_str = workspace.to_string_lossy().into_owned();

    call_void(
        &channel,
        "addMarketplace",
        json!({
            "workspacePath": workspace_str,
            "source": market_dir.to_string_lossy(),
        }),
    )
    .await;
    let error = call_error(
        &channel,
        "installPlugin",
        json!({
            "workspacePath": workspace_str,
            "pluginName": "evil",
            "marketplace": "escape-market",
        }),
    )
    .await;
    let message = error_message(&error);
    assert!(
        message.contains("escapes marketplace root"),
        "expected escape rejection, got: {message}"
    );
    let installed_path = paths.cli_plugins_dir().join("installed_plugins.json");
    if installed_path.exists() {
        let installed = read_json(&installed_path);
        assert_eq!(installed["plugins"], json!([]));
    }
    let cache_root = paths.cli_plugins_dir().join("cache").join("escape-market");
    assert!(!cache_root.join("evil").exists());
    assert!(outside_plugin
        .join(".witcode-plugin")
        .join("plugin.json")
        .is_file());
}
