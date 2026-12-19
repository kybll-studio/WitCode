mod common;

use std::sync::Arc;
use std::time::Duration;

use common::*;
use serde_json::{json, Value as Json};
use witcode_extensions::{
    register_plugin_management_channel, PluginManagementOptions, PluginManagementService,
};
use witcode_rpc::Value;
use witcode_storage::paths::WitcodePaths;

fn create_inline_demo_plugin(root: &std::path::Path) {
    let manifest = json!({
        "name": "demo",
        "version": "1.0.0",
        "description": "Inline demo plugin",
        "author": "WitCode",
        "homepage": "https://example.invalid/home",
        "commands": "commands",
        "skills": "skills",
        "userConfig": {
            "apiKey": { "type": "string", "sensitive": true, "title": "API Key" },
            "greeting": { "type": "string", "default": "hi", "title": "Greeting" }
        },
        "mcpServers": { "weather": { "command": "node", "args": ["server.js"] } },
        "hooks": {
            "PreToolUse": [
                {
                    "matcher": "Bash",
                    "hooks": [{ "type": "command", "command": "echo hi", "timeoutMs": 1000 }]
                }
            ]
        }
    });
    write_plugin_manifest(root, &manifest);
    write_text(
        &root.join("commands").join("hello.md"),
        &command_markdown("hello", "Say hello"),
    );
    write_text(
        &root.join("skills").join("greet").join("SKILL.md"),
        "---\nname: greet\ndescription: Greet skill\n---\nBody\n",
    );
}

#[tokio::test]
async fn plugin_management_list_configure_reset_and_enable_persistence() {
    let temp = TempDir::new("pm-config");
    let paths = WitcodePaths::with_base_dir(temp.join("base"));
    let workspace = temp.join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let plugin_dir = temp.join("demo-plugin");
    create_inline_demo_plugin(&plugin_dir);
    set_user_plugin_dirs(&paths, std::slice::from_ref(&plugin_dir));

    let harness = Harness::new(Duration::from_secs(10)).await;
    register_plugin_management_channel(
        &harness.server,
        PluginManagementService::new(paths.clone()),
    );
    let channel = harness.client.get_channel("plugin-management");
    let workspace_str = workspace.to_string_lossy().into_owned();

    // Discovery.
    let listed = call_json(
        &channel,
        "listPlugins",
        json!({ "workspacePath": workspace_str }),
    )
    .await;
    assert_eq!(listed["diagnostics"], json!([]));
    let plugins = listed["plugins"].as_array().unwrap();
    assert_eq!(plugins.len(), 1);
    let demo = &plugins[0];
    assert_eq!(demo["id"], "demo@inline");
    assert_eq!(demo["name"], "demo");
    assert_eq!(demo["version"], "1.0.0");
    assert_eq!(demo["description"], "Inline demo plugin");
    assert_eq!(demo["enabled"], true);
    assert_eq!(demo["source"], "inline");
    assert_eq!(demo["marketplace"], "inline");
    assert_eq!(demo["author"], "WitCode");
    assert_eq!(demo["homepage"], "https://example.invalid/home");
    assert_eq!(demo["skillCount"], 1);
    assert_eq!(demo["skillRootCount"], 1);
    assert_eq!(demo["commandRootCount"], 1);
    assert_eq!(demo["declaredMcpServerNames"], json!(["weather"]));
    assert_eq!(demo["mcpServerNames"], json!(["plugin:demo:weather"]));
    assert_eq!(demo["rootSource"], "user");
    assert_eq!(demo["userConfig"]["apiKey"]["sensitive"], true);
    assert!(demo["configuredOptions"].is_null());
    let components = demo["components"].as_array().unwrap();
    let command_group = components
        .iter()
        .find(|group| group["kind"] == "command")
        .expect("command group");
    assert_eq!(
        command_group["items"],
        json!([{ "name": "hello", "description": "Say hello" }])
    );
    let skill_group = components
        .iter()
        .find(|group| group["kind"] == "skill")
        .expect("skill group");
    assert_eq!(
        skill_group["items"],
        json!([{ "name": "greet", "description": "Greet skill" }])
    );
    let mcp_group = components
        .iter()
        .find(|group| group["kind"] == "mcp")
        .expect("mcp group");
    assert_eq!(mcp_group["items"][0]["name"], "weather");
    let hooks = demo["hookDetails"].as_array().unwrap();
    assert_eq!(hooks.len(), 1);
    assert_eq!(hooks[0]["event"], "PreToolUse");
    assert_eq!(hooks[0]["type"], "command");
    assert_eq!(hooks[0]["command"], "echo hi");
    assert_eq!(hooks[0]["matcher"], "Bash");
    assert_eq!(hooks[0]["timeoutMs"], 1000);
    assert_eq!(hooks[0]["runnable"], true);

    // Configure user scope: sensitive key goes to secrets, scalars into config.json.
    let configured = call_json(
        &channel,
        "configurePlugin",
        json!({
            "workspacePath": workspace_str,
            "pluginId": "demo@inline",
            "options": {
                "apiKey": "secret-1",
                "greeting": "hello",
                "count": 2,
                "flag": true,
                "bad": { "nested": true }
            }
        }),
    )
    .await;
    assert_eq!(
        configured,
        json!({ "pluginId": "demo@inline", "diagnostics": [] })
    );
    let config = read_json(&paths.cli_config_file());
    let stored = config["plugins"]["options"]["demo@inline"].clone();
    assert_eq!(
        stored,
        json!({ "greeting": "hello", "count": 2, "flag": true })
    );
    let secrets_path = paths.cli_storage_root().join("plugin-secrets.json");
    let secrets = read_json(&secrets_path);
    assert_eq!(
        secrets["user"]["demo@inline"],
        json!({ "apiKey": "secret-1" })
    );

    let listed = call_json(
        &channel,
        "listPlugins",
        json!({ "workspacePath": workspace_str }),
    )
    .await;
    let demo = &listed["plugins"][0];
    assert_eq!(
        demo["configuredOptions"],
        json!({ "greeting": "hello", "count": 2, "flag": true })
    );
    assert_eq!(demo["optionSources"]["apiKey"], "user");
    assert_eq!(demo["optionSources"]["greeting"], "user");

    // Clear a key and update another.
    call_json(
        &channel,
        "configurePlugin",
        json!({
            "workspacePath": workspace_str,
            "pluginId": "demo@inline",
            "options": { "count": 3 },
            "clearOptionKeys": ["greeting"]
        }),
    )
    .await;
    let config = read_json(&paths.cli_config_file());
    assert_eq!(
        config["plugins"]["options"]["demo@inline"],
        json!({ "count": 3, "flag": true })
    );

    // Workspace scope stores options in workspace secrets; list with/without scope differs.
    call_json(
        &channel,
        "configurePlugin",
        json!({
            "workspacePath": workspace_str,
            "pluginId": "demo@inline",
            "scope": "workspace",
            "options": { "greeting": "ws-hello" }
        }),
    )
    .await;
    let secrets = read_json(&secrets_path);
    let workspace_key = witcode_storage::paths::resolve_lexical_path(&workspace)
        .to_string_lossy()
        .replace('\\', "/")
        .trim_end_matches('/')
        .to_string();
    let workspace_key = if cfg!(windows) {
        workspace_key.to_lowercase()
    } else {
        workspace_key
    };
    assert_eq!(
        secrets["workspaces"][&workspace_key]["demo@inline"],
        json!({ "greeting": "ws-hello" })
    );
    let listed = call_json(
        &channel,
        "listPlugins",
        json!({ "workspacePath": workspace_str }),
    )
    .await;
    let demo = &listed["plugins"][0];
    assert_eq!(
        demo["configuredOptions"],
        json!({ "count": 3, "flag": true, "greeting": "ws-hello" })
    );
    assert_eq!(demo["optionSources"]["greeting"], "workspace");
    assert_eq!(demo["optionSources"]["count"], "user");
    // Sensitive option value never appears in the list projection.
    assert!(demo["configuredOptions"].get("apiKey").is_none());
    let user_view = call_json(
        &channel,
        "listPlugins",
        json!({ "workspacePath": workspace_str, "configScope": "user" }),
    )
    .await;
    let demo_user = &user_view["plugins"][0];
    assert_eq!(
        demo_user["configuredOptions"],
        json!({ "count": 3, "flag": true })
    );

    // Workspace enable override + workspace reset keeps options but removes the override.
    let enabled_result = call_json(
        &channel,
        "setPluginEnabled",
        json!({
            "workspacePath": workspace_str,
            "pluginId": "demo@inline",
            "enabled": false,
            "scope": "workspace"
        }),
    )
    .await;
    assert_eq!(enabled_result["enabled"], false);
    assert_eq!(enabled_result["plugin"]["enabled"], false);
    assert_eq!(enabled_result["plugin"]["enabledSource"], "workspace");
    let workspace_config_path = workspace.join(".witcode").join("config.json");
    assert_eq!(
        read_json(&workspace_config_path)["plugins"]["enabledPlugins"]["demo@inline"],
        false
    );
    let workspace_reset = call_json(
        &channel,
        "resetPluginConfig",
        json!({ "workspacePath": workspace_str, "pluginId": "demo@inline", "scope": "workspace" }),
    )
    .await;
    assert_eq!(
        workspace_reset,
        json!({ "pluginId": "demo@inline", "diagnostics": [] })
    );
    let workspace_config = read_json(&workspace_config_path);
    assert!(workspace_config["plugins"]["enabledPlugins"]
        .as_object()
        .map(|map| !map.contains_key("demo@inline"))
        .unwrap_or(true));
    let secrets = read_json(&secrets_path);
    assert_eq!(
        secrets["workspaces"][&workspace_key]["demo@inline"],
        json!({ "greeting": "ws-hello" })
    );

    // User reset removes config options and user secrets.
    let user_reset = call_json(
        &channel,
        "resetPluginConfig",
        json!({ "workspacePath": workspace_str, "pluginId": "demo@inline", "scope": "user" }),
    )
    .await;
    assert_eq!(
        user_reset,
        json!({ "pluginId": "demo@inline", "diagnostics": [] })
    );
    let config = read_json(&paths.cli_config_file());
    assert!(config["plugins"].get("options").is_none());
    let secrets = read_json(&secrets_path);
    assert!(secrets["user"].get("demo@inline").is_none());

    // Disable via user config: components stay enumerated, counts and MCP names reset.
    let result = call_json(
        &channel,
        "setPluginEnabled",
        json!({ "workspacePath": workspace_str, "pluginId": "demo@inline", "enabled": false }),
    )
    .await;
    assert_eq!(result["enabled"], false);
    assert_eq!(result["plugin"]["enabledSource"], "user");
    let listed = call_json(
        &channel,
        "listPlugins",
        json!({ "workspacePath": workspace_str }),
    )
    .await;
    let demo = &listed["plugins"][0];
    assert_eq!(demo["enabled"], false);
    assert_eq!(demo["skillCount"], 0);
    assert_eq!(demo["commandRootCount"], 0);
    assert_eq!(demo["mcpServerNames"], json!([]));
    assert_eq!(demo["declaredMcpServerNames"], json!(["weather"]));
    assert_eq!(demo["components"].as_array().unwrap().len(), 4);

    // Unknown selector error.
    let error = call_error(
        &channel,
        "setPluginEnabled",
        json!({ "workspacePath": workspace_str, "pluginId": "nope@inline", "enabled": true }),
    )
    .await;
    assert_eq!(error_message(&error), "Plugin not found: nope@inline");

    // Missing configured plugin row stays visible.
    let mut config = read_json(&paths.cli_config_file());
    config["plugins"]["enabledPlugins"]["ghost@market"] = json!(true);
    write_json(&paths.cli_config_file(), &config);
    let listed = call_json(
        &channel,
        "listPlugins",
        json!({ "workspacePath": workspace_str }),
    )
    .await;
    let ghost = listed["plugins"]
        .as_array()
        .unwrap()
        .iter()
        .find(|plugin| plugin["id"] == "ghost@market")
        .expect("missing configured plugin row");
    assert_eq!(ghost["packageStatus"], "missing");
    assert_eq!(ghost["source"], "missing");
    assert_eq!(ghost["enabled"], true);
    assert_eq!(ghost["components"], json!([]));
}

#[tokio::test]
async fn plugin_management_marketplace_install_configure_update_uninstall_flow() {
    let temp = TempDir::new("pm-marketplace");
    let paths = WitcodePaths::with_base_dir(temp.join("base"));
    let workspace = temp.join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let market_dir = temp.join("marketplace");
    create_demo_marketplace(&market_dir);

    let harness = Harness::new(Duration::from_secs(10)).await;
    register_plugin_management_channel(
        &harness.server,
        PluginManagementService::new(paths.clone()),
    );
    let channel = harness.client.get_channel("plugin-management");
    let workspace_str = workspace.to_string_lossy().into_owned();

    // Add marketplace.
    let added = call_json(
        &channel,
        "addPluginMarketplace",
        json!({ "workspacePath": workspace_str, "source": market_dir.to_string_lossy() }),
    )
    .await;
    assert_eq!(added["marketplace"]["id"], "local-test");
    assert_eq!(added["marketplace"]["pluginCount"], 2);
    assert_eq!(added["marketplace"]["isOfficial"], false);
    assert_eq!(added["diagnostics"], json!([]));

    let overview = call_json(
        &channel,
        "getPluginsOverview",
        json!({ "workspacePath": workspace_str }),
    )
    .await;
    assert_eq!(overview["capability"]["supported"], true);
    let local = overview["marketplaces"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["id"] == "local-test")
        .expect("local marketplace");
    assert_eq!(local["pluginCount"], 2);
    assert_eq!(local["description"], "Local test marketplace");
    let available = overview["availablePlugins"].as_array().unwrap();
    assert_eq!(available.len(), 2);
    let available_demo = available
        .iter()
        .find(|item| item["id"] == "demo@local-test")
        .unwrap();
    assert_eq!(available_demo["installed"], false);
    assert_eq!(available_demo["listing"]["displayName"], "Demo Plugin");
    assert!(available_demo["componentTypes"]
        .as_array()
        .unwrap()
        .iter()
        .any(|kind| kind == "mcp"));
    assert_eq!(overview["installedPlugins"], json!([]));

    // Install with operation progress listener; dependency closure installs demo first.
    let mut progress = channel
        .listen(
            "onDynamicPluginOperationProgress",
            Value::String("op-install".to_owned()),
        )
        .await
        .expect("listen progress");
    let result = call_json(
        &channel,
        "installPlugin",
        json!({
            "workspacePath": workspace_str,
            "pluginName": "app",
            "marketplace": "local-test",
            "operationId": "op-install"
        }),
    )
    .await;
    assert_eq!(
        result["dependencyClosure"],
        json!(["demo@local-test", "app@local-test"])
    );
    assert_eq!(result["diagnostics"], json!([]));
    let installed = result["installedPlugins"].as_array().unwrap();
    assert_eq!(installed.len(), 2);
    assert!(installed.iter().all(|plugin| plugin["enabled"] == true));
    let mut states = Vec::new();
    for _ in 0..4 {
        let event = recv_json(&mut progress).await;
        assert_eq!(event["operationId"], "op-install");
        states.push(event["state"].as_str().unwrap().to_owned());
    }
    assert_eq!(
        states,
        vec!["checking", "installing", "enabling", "complete"]
    );
    progress.dispose();

    // Persistence checks.
    let installed_file = read_json(&paths.cli_plugins_dir().join("installed_plugins.json"));
    let records = installed_file["plugins"].as_array().unwrap();
    assert_eq!(records.len(), 2);
    let demo_record = records
        .iter()
        .find(|record| record["id"] == "demo@local-test")
        .unwrap()
        .clone();
    assert_eq!(demo_record["version"], "1.0.0");
    let demo_install_path = demo_record["installPath"].as_str().unwrap().to_owned();
    assert!(std::path::Path::new(&demo_install_path).is_dir());
    let config = read_json(&paths.cli_config_file());
    assert_eq!(config["plugins"]["enabledPlugins"]["demo@local-test"], true);
    assert_eq!(config["plugins"]["enabledPlugins"]["app@local-test"], true);

    // listPlugins sees the installed cache plugins.
    let listed = call_json(
        &channel,
        "listPlugins",
        json!({ "workspacePath": workspace_str }),
    )
    .await;
    let ids: Vec<&str> = listed["plugins"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|plugin| plugin["id"].as_str())
        .collect();
    assert!(ids.contains(&"demo@local-test"));
    assert!(ids.contains(&"app@local-test"));
    let demo = listed["plugins"]
        .as_array()
        .unwrap()
        .iter()
        .find(|plugin| plugin["id"] == "demo@local-test")
        .unwrap();
    assert_eq!(demo["source"], "cache");
    assert_eq!(demo["marketplace"], "local-test");
    assert_eq!(demo["enabled"], true);
    assert_eq!(demo["mcpServerNames"], json!(["plugin:demo:weather"]));

    // Configure installed plugin.
    call_json(
        &channel,
        "configurePlugin",
        json!({
            "workspacePath": workspace_str,
            "pluginId": "demo@local-test",
            "options": { "greeting": "installed-hello" }
        }),
    )
    .await;
    let listed = call_json(
        &channel,
        "listPlugins",
        json!({ "workspacePath": workspace_str }),
    )
    .await;
    let demo = listed["plugins"]
        .as_array()
        .unwrap()
        .iter()
        .find(|plugin| plugin["id"] == "demo@local-test")
        .unwrap();
    assert_eq!(
        demo["configuredOptions"],
        json!({ "greeting": "installed-hello" })
    );

    // Update: bump the source plugin version and run updatePlugin.
    let updated_manifest = demo_manifest("demo", "1.1.0", "Demo plugin updated");
    write_plugin_manifest(&market_dir.join("plugins").join("demo"), &updated_manifest);
    write_text(
        &market_dir
            .join("plugins")
            .join("demo")
            .join("commands")
            .join("hello.md"),
        &command_markdown("hello", "Say hello again"),
    );
    let update = call_json(
        &channel,
        "updatePlugin",
        json!({ "workspacePath": workspace_str, "pluginId": "demo@local-test" }),
    )
    .await;
    assert_eq!(update["previousVersion"], "1.0.0");
    assert_eq!(update["diagnostics"], json!([]));
    let updated_demo = update["installedPlugins"]
        .as_array()
        .unwrap()
        .iter()
        .find(|plugin| plugin["id"] == "demo@local-test")
        .expect("updated demo summary");
    assert_eq!(updated_demo["version"], "1.1.0");
    let installed_file = read_json(&paths.cli_plugins_dir().join("installed_plugins.json"));
    let demo_record_after = installed_file["plugins"]
        .as_array()
        .unwrap()
        .iter()
        .find(|record| record["id"] == "demo@local-test")
        .unwrap();
    assert_eq!(demo_record_after["version"], "1.1.0");
    assert_eq!(demo_record_after["installedAt"], demo_record["installedAt"]);
    let demo_install_path_v2 = demo_record_after["installPath"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(demo_install_path_v2.contains("1.1.0"));
    let listed = call_json(
        &channel,
        "listPlugins",
        json!({ "workspacePath": workspace_str }),
    )
    .await;
    let demo = listed["plugins"]
        .as_array()
        .unwrap()
        .iter()
        .find(|plugin| plugin["id"] == "demo@local-test")
        .unwrap();
    assert_eq!(demo["version"], "1.1.0");
    assert_eq!(
        demo["configuredOptions"],
        json!({ "greeting": "installed-hello" })
    );

    let missing_update = call_error(
        &channel,
        "updatePlugin",
        json!({ "workspacePath": workspace_str, "pluginId": "absent@local-test" }),
    )
    .await;
    assert_eq!(
        error_message(&missing_update),
        "Plugin not installed: absent@local-test"
    );

    // Uninstall demo: record/config/cache removed, app stays installed.
    let uninstalled = call_json(
        &channel,
        "uninstallPlugin",
        json!({ "workspacePath": workspace_str, "pluginId": "demo@local-test" }),
    )
    .await;
    assert_eq!(uninstalled["removedPlugin"]["id"], "demo@local-test");
    assert_eq!(uninstalled["diagnostics"], json!([]));
    let installed_file = read_json(&paths.cli_plugins_dir().join("installed_plugins.json"));
    let remaining = installed_file["plugins"].as_array().unwrap();
    assert_eq!(remaining.len(), 1);
    assert_eq!(remaining[0]["id"], "app@local-test");
    let config = read_json(&paths.cli_config_file());
    assert!(config["plugins"]["enabledPlugins"]
        .as_object()
        .map(|map| !map.contains_key("demo@local-test"))
        .unwrap_or(true));
    assert!(!std::path::Path::new(&demo_install_path_v2).exists());

    // Overview lists the installed plugin summary with listing data joined by id.
    let overview = call_json(
        &channel,
        "getPluginsOverview",
        json!({ "workspacePath": workspace_str }),
    )
    .await;
    let installed_summaries = overview["installedPlugins"].as_array().unwrap();
    assert_eq!(installed_summaries.len(), 1);
    assert_eq!(installed_summaries[0]["id"], "app@local-test");
    assert_eq!(installed_summaries[0]["enabled"], true);
    assert_eq!(
        installed_summaries[0]["listing"]["displayName"],
        "App Plugin"
    );

    // Remove marketplace returns remaining summaries.
    let removed = call_json(
        &channel,
        "removePluginMarketplace",
        json!({ "workspacePath": workspace_str, "marketplace": "local-test" }),
    )
    .await;
    assert!(removed["marketplaces"]
        .as_array()
        .unwrap()
        .iter()
        .all(|item| item["id"] != "local-test"));
}

#[tokio::test]
async fn plugin_management_validation_describe_errors_and_misc() {
    let temp = TempDir::new("pm-validate");
    let paths = WitcodePaths::with_base_dir(temp.join("base"));
    let workspace = temp.join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let market_dir = temp.join("marketplace");
    create_demo_marketplace(&market_dir);
    // Invalid plugin entry whose manifest is missing the required name.
    write_text(
        &market_dir
            .join("plugins")
            .join("broken")
            .join(".witcode-plugin")
            .join("plugin.json"),
        "{}",
    );

    let harness = Harness::new(Duration::from_secs(10)).await;
    let service = Arc::new(PluginManagementService::new(paths.clone()));
    register_plugin_management_channel(&harness.server, Arc::clone(&service));
    let channel = harness.client.get_channel("plugin-management");
    let workspace_str = workspace.to_string_lossy().into_owned();

    // Validate before any marketplace is added: local source validation.
    let validated = call_json(
        &channel,
        "validatePlugin",
        json!({ "workspacePath": workspace_str, "source": market_dir.to_string_lossy() }),
    )
    .await;
    assert_eq!(validated["ok"], true);
    assert_eq!(validated["diagnostics"], json!([]));
    assert!(validated["compatibility"]["runnable"]
        .as_array()
        .unwrap()
        .iter()
        .any(|item| item == "skills"));
    assert!(validated["compatibility"]["unsupported"]
        .as_array()
        .unwrap()
        .iter()
        .any(|item| item == "npm"));

    let invalid_source = call_json(
        &channel,
        "validatePlugin",
        json!({ "workspacePath": workspace_str, "source": "not-a-real-source" }),
    )
    .await;
    assert_eq!(invalid_source["ok"], false);
    assert_eq!(
        invalid_source["diagnostics"][0]["code"],
        "plugin_marketplace_invalid"
    );

    // Empty-ish validation with no source returns ok.
    let empty_validation = call_json(
        &channel,
        "validatePlugin",
        json!({ "workspacePath": workspace_str }),
    )
    .await;
    assert_eq!(empty_validation["ok"], true);
    assert_eq!(empty_validation["diagnostics"], json!([]));

    // Add marketplace then validate marketplace + pluginName.
    call_json(
        &channel,
        "addPluginMarketplace",
        json!({ "workspacePath": workspace_str, "source": market_dir.to_string_lossy() }),
    )
    .await;
    let valid_named = call_json(
        &channel,
        "validatePlugin",
        json!({
            "workspacePath": workspace_str,
            "marketplace": "local-test",
            "pluginName": "app"
        }),
    )
    .await;
    assert_eq!(valid_named["ok"], true);
    assert_eq!(valid_named["diagnostics"], json!([]));
    let unknown_named = call_json(
        &channel,
        "validatePlugin",
        json!({
            "workspacePath": workspace_str,
            "marketplace": "local-test",
            "pluginName": "missing"
        }),
    )
    .await;
    assert_eq!(unknown_named["ok"], false);
    assert_eq!(unknown_named["diagnostics"][0]["code"], "plugin_not_found");
    let missing_market = call_json(
        &channel,
        "validatePlugin",
        json!({
            "workspacePath": workspace_str,
            "marketplace": "unknown-market",
            "pluginName": "demo"
        }),
    )
    .await;
    assert_eq!(missing_market["ok"], false);
    assert_eq!(
        missing_market["diagnostics"][0]["code"],
        "plugin_marketplace_invalid"
    );

    // Describe returns component groups + metadata.
    let described = call_json(
        &channel,
        "describePlugin",
        json!({
            "workspacePath": workspace_str,
            "marketplace": "local-test",
            "pluginName": "demo"
        }),
    )
    .await;
    let components = described["components"].as_array().unwrap();
    let command_group = components
        .iter()
        .find(|group| group["kind"] == "command")
        .expect("command group");
    assert!(command_group["items"]
        .as_array()
        .unwrap()
        .iter()
        .any(|item| item["name"] == "hello" && item["description"] == "Say hello"));
    let skill_group = components
        .iter()
        .find(|group| group["kind"] == "skill")
        .expect("skill group");
    assert!(skill_group["items"]
        .as_array()
        .unwrap()
        .iter()
        .any(|item| item["name"] == "greet"));
    assert_eq!(described["metadata"]["version"], "1.0.0");
    assert_eq!(described["metadata"]["author"], "WitCode");
    assert_eq!(
        described["metadata"]["homepage"],
        "https://example.invalid/demo"
    );

    let described_missing = call_json(
        &channel,
        "describePlugin",
        json!({
            "workspacePath": workspace_str,
            "marketplace": "local-test",
            "pluginName": "nope"
        }),
    )
    .await;
    assert_eq!(described_missing["components"], json!([]));
    assert_eq!(
        described_missing["diagnostics"][0]["code"],
        "plugin_not_found"
    );

    // Install errors surface as diagnostics, not throws.
    let missing_plugin = call_json(
        &channel,
        "installPlugin",
        json!({ "workspacePath": workspace_str, "pluginName": "nope", "marketplace": "local-test" }),
    )
    .await;
    assert_eq!(missing_plugin["installedPlugins"], json!([]));
    assert_eq!(missing_plugin["diagnostics"][0]["code"], "plugin_not_found");
    let missing_market_install = call_json(
        &channel,
        "installPlugin",
        json!({ "workspacePath": workspace_str, "pluginName": "demo", "marketplace": "no-market" }),
    )
    .await;
    assert_eq!(
        missing_market_install["diagnostics"][0]["code"],
        "plugin_not_found"
    );

    // Cancel unknown operation.
    let cancel = call_json(
        &channel,
        "cancelPluginOperation",
        json!({ "operationId": "missing-op" }),
    )
    .await;
    assert_eq!(
        cancel,
        json!({ "operationId": "missing-op", "cancelled": false })
    );

    // Restore built-in clears the suppression marker.
    let mut config = if paths.cli_config_file().exists() {
        read_json(&paths.cli_config_file())
    } else {
        json!({})
    };
    {
        let object = config.as_object_mut().unwrap();
        let plugins = object
            .entry("plugins".to_owned())
            .or_insert_with(|| json!({}));
        if let Some(plugins) = plugins.as_object_mut() {
            plugins.insert(
                "suppressedBuiltins".to_owned(),
                json!(["visualize@zcode-plugins-official"]),
            );
        }
    }
    write_json(&paths.cli_config_file(), &config);
    let restored = call_json(
        &channel,
        "restoreBuiltinPlugin",
        json!({
            "workspacePath": workspace_str,
            "pluginId": "visualize@zcode-plugins-official"
        }),
    )
    .await;
    assert_eq!(restored["pluginId"], "visualize@zcode-plugins-official");
    assert_eq!(restored["diagnostics"], json!([]));
    let config = read_json(&paths.cli_config_file());
    assert!(!config["plugins"]
        .get("suppressedBuiltins")
        .and_then(Json::as_array)
        .map(|items| items
            .iter()
            .any(|item| item == "visualize@zcode-plugins-official"))
        .unwrap_or(false));

    // Unknown method and unknown event messages.
    let error = channel
        .call("nope", args(vec![json!({})]))
        .await
        .unwrap_err();
    assert_eq!(error_message(&error), "Method not found: nope");
    let error = direct_listen_error(service.as_ref(), "nope", Value::Undefined);
    assert_eq!(error_message(&error), "Event not found: nope");
}

#[tokio::test]
async fn plugin_management_install_rejects_path_escape_and_dependency_errors() {
    let temp = TempDir::new("pm-escape");
    let paths = WitcodePaths::with_base_dir(temp.join("base"));
    let workspace = temp.join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let outside = temp.join("outside").join("evil");
    write_plugin_manifest(
        &outside,
        &json!({ "name": "evil", "version": "1.0.0", "description": "Outside" }),
    );
    let market_dir = temp.join("market").join("nested");
    write_json(
        &market_dir.join("marketplace.json"),
        &json!({
            "name": "escape-market",
            "plugins": [
                { "name": "evil", "source": "../../outside/evil", "version": "1.0.0" },
                {
                    "name": "needs-missing",
                    "source": "./plugins/ok",
                    "version": "1.0.0",
                    "dependencies": ["absent-dep"]
                }
            ]
        }),
    );
    let ok_dir = market_dir.join("plugins").join("ok");
    write_plugin_manifest(
        &ok_dir,
        &json!({ "name": "needs-missing", "version": "1.0.0", "description": "Ok" }),
    );

    let harness = Harness::new(Duration::from_secs(10)).await;
    register_plugin_management_channel(
        &harness.server,
        PluginManagementService::new(paths.clone()),
    );
    let channel = harness.client.get_channel("plugin-management");
    let workspace_str = workspace.to_string_lossy().into_owned();
    call_json(
        &channel,
        "addPluginMarketplace",
        json!({ "workspacePath": workspace_str, "source": market_dir.to_string_lossy() }),
    )
    .await;

    let escaped = call_json(
        &channel,
        "installPlugin",
        json!({
            "workspacePath": workspace_str,
            "pluginName": "evil",
            "marketplace": "escape-market"
        }),
    )
    .await;
    assert_eq!(escaped["installedPlugins"], json!([]));
    assert_eq!(escaped["dependencyClosure"], json!([]));
    let diagnostic = &escaped["diagnostics"][0];
    assert_eq!(diagnostic["severity"], "error");
    assert_eq!(diagnostic["code"], "plugin_root_not_found");
    assert!(
        diagnostic["message"]
            .as_str()
            .unwrap()
            .contains("escapes marketplace root"),
        "unexpected diagnostic: {diagnostic}"
    );
    assert!(!paths
        .cli_plugins_dir()
        .join("cache")
        .join("escape-market")
        .join("evil")
        .exists());
    assert!(!paths
        .cli_plugins_dir()
        .join("installed_plugins.json")
        .exists());

    let bad_dep = call_json(
        &channel,
        "installPlugin",
        json!({
            "workspacePath": workspace_str,
            "pluginName": "needs-missing",
            "marketplace": "escape-market"
        }),
    )
    .await;
    assert_eq!(bad_dep["installedPlugins"], json!([]));
    assert_eq!(
        bad_dep["diagnostics"][0]["code"],
        "plugin_dependency_not_found"
    );

    // Unknown marketplace on install also yields diagnostics.
    let unknown_market = call_json(
        &channel,
        "installPlugin",
        json!({ "workspacePath": workspace_str, "pluginName": "x", "marketplace": "not-there" }),
    )
    .await;
    assert_eq!(unknown_market["diagnostics"][0]["severity"], "error");
}

#[tokio::test]
async fn plugin_management_workspace_plugin_trust_flow() {
    let temp = TempDir::new("pm-trust");
    let paths = WitcodePaths::with_base_dir(temp.join("base"));
    let workspace = temp.join("workspace");
    let plugin_dir = workspace.join("plugins").join("local");
    write_plugin_manifest(
        &plugin_dir,
        &json!({
            "name": "local-demo",
            "version": "1.0.0",
            "description": "Workspace plugin",
            "commands": "commands"
        }),
    );
    write_text(
        &plugin_dir.join("commands").join("hi.md"),
        &command_markdown("hi", "Say hi"),
    );
    write_json(
        &workspace.join(".witcode").join("config.json"),
        &json!({ "plugins": { "dirs": ["plugins/local"] } }),
    );

    let harness = Harness::new(Duration::from_secs(10)).await;
    register_plugin_management_channel(
        &harness.server,
        PluginManagementService::new(paths.clone()),
    );
    let channel = harness.client.get_channel("plugin-management");
    let workspace_str = workspace.to_string_lossy().into_owned();

    let listed = call_json(
        &channel,
        "listPlugins",
        json!({ "workspacePath": workspace_str }),
    )
    .await;
    let plugin = listed["plugins"]
        .as_array()
        .unwrap()
        .iter()
        .find(|plugin| plugin["id"] == "local-demo@inline")
        .expect("workspace plugin listed as pending");
    assert_eq!(plugin["enabled"], false);
    assert_eq!(plugin["rootSource"], "workspace");
    assert_eq!(plugin["workspaceTrust"]["state"], "pending");
    assert_eq!(plugin["workspaceTrust"]["pluginRoot"], "plugins/local");
    let digest = plugin["workspaceTrust"]["declarationDigest"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(digest.len(), 64);
    assert!(digest.chars().all(|ch| ch.is_ascii_hexdigit()));
    assert_eq!(plugin["components"], json!([]));
    assert_eq!(plugin["commandRootCount"], 0);

    // Wrong digest and escaping plugin root are rejected.
    let rejected = call_json(
        &channel,
        "setWorkspacePluginTrust",
        json!({
            "workspacePath": workspace_str,
            "pluginRoot": "plugins/local",
            "declarationDigest": "0".repeat(64),
            "trusted": true
        }),
    )
    .await;
    assert_eq!(rejected["accepted"], false);
    assert_eq!(
        rejected["reasonCode"],
        "workspace_plugin_declaration_changed"
    );
    let escaped = call_json(
        &channel,
        "setWorkspacePluginTrust",
        json!({
            "workspacePath": workspace_str,
            "pluginRoot": "../outside",
            "declarationDigest": digest,
            "trusted": true
        }),
    )
    .await;
    assert_eq!(escaped["accepted"], false);
    assert_eq!(
        escaped["reasonCode"],
        "workspace_plugin_declaration_changed"
    );

    // Trusting with the reviewed digest enables the plugin.
    let accepted = call_json(
        &channel,
        "setWorkspacePluginTrust",
        json!({
            "workspacePath": workspace_str,
            "pluginRoot": "plugins/local",
            "declarationDigest": digest,
            "trusted": true
        }),
    )
    .await;
    assert_eq!(accepted, json!({ "accepted": true }));
    let trust_store = paths
        .data_root_dir()
        .join("security")
        .join("workspace-plugin-trust-v1.json");
    assert!(trust_store.is_file());
    let listed = call_json(
        &channel,
        "listPlugins",
        json!({ "workspacePath": workspace_str }),
    )
    .await;
    let plugin = listed["plugins"]
        .as_array()
        .unwrap()
        .iter()
        .find(|plugin| plugin["id"] == "local-demo@inline")
        .unwrap();
    assert_eq!(plugin["workspaceTrust"]["state"], "trusted");
    assert_eq!(plugin["enabled"], true);
    assert_eq!(plugin["commandRootCount"], 1);

    // Changing a declaration file (hooks/hooks.json is part of the digest) invalidates the trust
    // record. Script/skill/command bodies are intentionally excluded from the digest upstream.
    write_text(
        &plugin_dir.join("hooks").join("hooks.json"),
        "{ \"PreToolUse\": [] }\n",
    );
    let listed = call_json(
        &channel,
        "listPlugins",
        json!({ "workspacePath": workspace_str }),
    )
    .await;
    let plugin = listed["plugins"]
        .as_array()
        .unwrap()
        .iter()
        .find(|plugin| plugin["id"] == "local-demo@inline")
        .unwrap();
    assert_eq!(plugin["workspaceTrust"]["state"], "pending");
    assert_ne!(plugin["workspaceTrust"]["declarationDigest"], json!(digest));

    // Untrusting clears the record.
    let revoked = call_json(
        &channel,
        "setWorkspacePluginTrust",
        json!({
            "workspacePath": workspace_str,
            "pluginRoot": "plugins/local",
            "declarationDigest": digest,
            "trusted": false
        }),
    )
    .await;
    assert_eq!(revoked, json!({ "accepted": true }));
}

#[tokio::test]
async fn plugin_management_marketplace_refresh_uses_injected_http_base_url() {
    let temp = TempDir::new("pm-http");
    let paths = WitcodePaths::with_base_dir(temp.join("base"));
    let workspace = temp.join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();

    let manifest = json!({
        "name": "zcode-plugins-official",
        "description": "Local official mirror",
        "plugins": [
            {
                "name": "remote-demo",
                "version": "2.0.0",
                "description": "Remote demo",
                "source": "./plugins/remote-demo",
                "displayName": "Remote Demo",
                "icon": "box"
            }
        ]
    });
    let (base_url, server) = spawn_http_server(json_response_map(vec![(
        "/zcode/official-plugin/marketplace.json",
        manifest,
    )]))
    .await;

    let options = PluginManagementOptions {
        paths: paths.clone(),
        http_base_url: Some(base_url),
        http_timeout_ms: 5_000,
    };
    let harness = Harness::new(Duration::from_secs(10)).await;
    register_plugin_management_channel(
        &harness.server,
        PluginManagementService::with_options(options),
    );
    let channel = harness.client.get_channel("plugin-management");
    let workspace_str = workspace.to_string_lossy().into_owned();

    let updated = call_json(
        &channel,
        "updatePluginMarketplace",
        json!({
            "workspacePath": workspace_str,
            "marketplace": "zcode-plugins-official",
            "operationId": "refresh-op"
        }),
    )
    .await;
    assert_eq!(updated["diagnostics"], json!([]));
    let summary = &updated["marketplaces"][0];
    assert_eq!(summary["id"], "zcode-plugins-official");
    assert_eq!(summary["description"], "Local official mirror");
    assert_eq!(summary["pluginCount"], 1);
    assert_eq!(summary["isOfficial"], true);
    let cached = read_json(
        &paths
            .cli_plugins_dir()
            .join("marketplaces")
            .join("zcode-plugins-official")
            .join("marketplace.json"),
    );
    assert_eq!(cached["name"], "zcode-plugins-official");

    // Overview shows the refreshed entries without touching the real network.
    let overview = call_json(
        &channel,
        "getPluginsOverview",
        json!({ "workspacePath": workspace_str }),
    )
    .await;
    assert!(overview["availablePlugins"]
        .as_array()
        .unwrap()
        .iter()
        .any(|plugin| plugin["id"] == "remote-demo@zcode-plugins-official"));
    server.abort();

    // A closed port yields an explicit failure diagnostic (never a silent success).
    let failing_options = PluginManagementOptions {
        paths: paths.clone(),
        http_base_url: Some("http://127.0.0.1:1".to_owned()),
        http_timeout_ms: 600,
    };
    let harness2 = Harness::new(Duration::from_secs(10)).await;
    register_plugin_management_channel(
        &harness2.server,
        PluginManagementService::with_options(failing_options),
    );
    let channel2 = harness2.client.get_channel("plugin-management");
    let failed = call_json(
        &channel2,
        "updatePluginMarketplace",
        json!({
            "workspacePath": workspace_str,
            "marketplace": "claude-plugins-official"
        }),
    )
    .await;
    let diagnostics = failed["diagnostics"].as_array().unwrap();
    assert_eq!(diagnostics.len(), 1);
    assert_eq!(diagnostics[0]["code"], "marketplace_refresh_failed");
    assert_eq!(diagnostics[0]["severity"], "error");
    assert_eq!(failed["marketplaces"], json!([]));
}

#[tokio::test]
async fn plugin_management_reference_catalog_and_suggested_reference() {
    let temp = TempDir::new("pm-reference");
    let paths = WitcodePaths::with_base_dir(temp.join("base"));
    let workspace = temp.join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();

    let official_manifest = json!({
        "name": "zcode-plugins-official",
        "plugins": [
            {
                "name": "suggested",
                "version": "1.0.0",
                "description": "Suggested plugin",
                "source": "./plugins/suggested",
                "displayName": "Suggested Plugin",
                "displayNameI18n": { "zh-CN": "建议插件" },
                "icon": "sparkles",
                "publisherType": "official",
                "extensionSummary": {
                    "engines": { "witcode": "^1.4.0" },
                    "grants": ["sessions.read"]
                }
            }
        ]
    });
    let (base_url, server) = spawn_http_server(json_response_map(vec![(
        "/zcode/official-plugin/marketplace.json",
        official_manifest,
    )]))
    .await;

    let options = PluginManagementOptions {
        paths: paths.clone(),
        http_base_url: Some(base_url),
        http_timeout_ms: 5_000,
    };
    let harness = Harness::new(Duration::from_secs(10)).await;
    register_plugin_management_channel(
        &harness.server,
        PluginManagementService::with_options(options),
    );
    let channel = harness.client.get_channel("plugin-management");
    let workspace_str = workspace.to_string_lossy().into_owned();

    // Untrusted source fails closed without refreshing.
    let untrusted = call_json(
        &channel,
        "resolveSuggestedPluginReference",
        json!({
            "workspacePath": workspace_str,
            "stableId": "suggested@untrusted-market",
            "operationId": "op-untrusted",
            "clientMode": "desktop",
            "deliveryKind": "desktop"
        }),
    )
    .await;
    assert_eq!(untrusted["status"], "unavailable");
    assert_eq!(
        untrusted["diagnostics"][0]["code"],
        "plugin_suggested_reference_untrusted_source"
    );

    // Missing plugin triggers an official refresh and progress notification.
    let mut progress = channel
        .listen(
            "onDynamicPluginOperationProgress",
            Value::String("op-ref".to_owned()),
        )
        .await
        .expect("listen progress");
    let resolved = call_json(
        &channel,
        "resolveSuggestedPluginReference",
        json!({
            "workspacePath": workspace_str,
            "stableId": "suggested@zcode-plugins-official",
            "operationId": "op-ref",
            "clientMode": "desktop",
            "deliveryKind": "desktop"
        }),
    )
    .await;
    let event = recv_json(&mut progress).await;
    assert_eq!(
        event,
        json!({ "operationId": "op-ref", "state": "refreshing" })
    );
    progress.dispose();
    assert_eq!(resolved["status"], "missing");
    assert_eq!(resolved["marketplace"], "zcode-plugins-official");
    assert_eq!(resolved["pluginName"], "suggested");
    assert_eq!(resolved["sourceTrust"], "official");
    assert_eq!(resolved["icon"], "sparkles");
    assert_eq!(resolved["listing"]["displayName"], "Suggested Plugin");
    assert_eq!(resolved["listing"]["displayNameI18n"]["zh-CN"], "建议插件");
    assert_eq!(
        resolved["listing"]["extensionSummary"]["engines"]["witcode"],
        "^1.4.0"
    );
    assert_eq!(resolved["diagnostics"], json!([]));

    // First refresh already cached the official manifest, so a second call skips the refresh.
    let resolved_again = call_json(
        &channel,
        "resolveSuggestedPluginReference",
        json!({
            "workspacePath": workspace_str,
            "stableId": "suggested@zcode-plugins-official",
            "operationId": "op-ref-2",
            "clientMode": "desktop",
            "deliveryKind": "desktop"
        }),
    )
    .await;
    assert_eq!(resolved_again["status"], "missing");

    // Materialize the plugin inside the cached official marketplace directory and install it.
    let cached_plugin_root = paths
        .cli_plugins_dir()
        .join("marketplaces")
        .join("zcode-plugins-official")
        .join("plugins")
        .join("suggested");
    write_plugin_manifest(
        &cached_plugin_root,
        &json!({
            "name": "suggested",
            "version": "1.0.0",
            "description": "Suggested plugin",
            "commands": "commands"
        }),
    );
    write_text(
        &cached_plugin_root.join("commands").join("go.md"),
        &command_markdown("go", "Go command"),
    );
    let installed = call_json(
        &channel,
        "installPlugin",
        json!({
            "workspacePath": workspace_str,
            "pluginName": "suggested",
            "marketplace": "zcode-plugins-official"
        }),
    )
    .await;
    assert_eq!(installed["diagnostics"], json!([]));
    assert_eq!(
        installed["dependencyClosure"],
        json!(["suggested@zcode-plugins-official"])
    );

    // Now the catalog resolves it as ready.
    let ready = call_json(
        &channel,
        "resolveSuggestedPluginReference",
        json!({
            "workspacePath": workspace_str,
            "stableId": "suggested@zcode-plugins-official",
            "operationId": "op-ready",
            "clientMode": "desktop",
            "deliveryKind": "desktop"
        }),
    )
    .await;
    assert_eq!(ready["status"], "ready");
    assert_eq!(ready["diagnostics"], json!([]));

    let catalog = call_json(
        &channel,
        "getPluginReferenceCatalog",
        json!({ "workspacePath": workspace_str }),
    )
    .await;
    assert_eq!(catalog["authority"], "workspace");
    let entry = catalog["plugins"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["pluginId"] == "suggested@zcode-plugins-official")
        .expect("catalog entry");
    assert_eq!(entry["name"], "suggested");
    assert_eq!(entry["marketplace"], "zcode-plugins-official");
    assert_eq!(entry["enabled"], true);
    assert_eq!(entry["conflictingPluginIds"], json!([]));
    assert_eq!(entry["skillQualifiedNames"], json!([]));
    assert_eq!(entry["mcpServerNames"], json!([]));
    assert_eq!(entry["subagentNames"], json!([]));
    assert_eq!(entry["displayName"], "Suggested Plugin");
    assert_eq!(entry["icon"], "sparkles");

    let session_error = call_error(
        &channel,
        "getPluginReferenceCatalog",
        json!({ "workspacePath": workspace_str, "sessionId": "sess-404" }),
    )
    .await;
    assert_eq!(error_message(&session_error), "Session not found: sess-404");
    server.abort();
}
