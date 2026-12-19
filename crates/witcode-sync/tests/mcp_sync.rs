mod common;

use std::sync::Arc;
use std::time::Duration;

use common::*;
use serde_json::{json, Value as Json};
use witcode_rpc::BoxFuture;
use witcode_storage::paths::WitcodePaths;
use witcode_sync::{
    register_mcp_sync_channel, McpSyncDependencies, McpSyncOptions, McpSyncService,
};

fn echoing_dependency(result_key: &'static str) -> witcode_sync::mcp_sync::McpSyncHandler {
    Arc::new(
        move |params: Json| -> BoxFuture<'static, Result<Json, witcode_rpc::Error>> {
            Box::pin(async move { Ok::<Json, witcode_rpc::Error>(json!({ result_key: params })) })
        },
    )
}

#[tokio::test]
async fn mcp_sync_list_hash_save_load_and_callbacks() {
    let dir = TempDir::new("mcp-sync");
    let home = dir.path();
    write_json(
        &home.join(".witcode").join("cli").join("config.json"),
        &json!({
            "mcp": {
                "servers": {
                    "alpha": { "command": "node", "args": ["--foo"] },
                    "beta": { "command": "npx", "enabled": false }
                }
            }
        }),
    );

    let options = McpSyncOptions {
        paths: WitcodePaths::with_base_dir(home),
        dependencies: McpSyncDependencies {
            list_mcp_server_statuses: Some(echoing_dependency("listed")),
            set_workspace_mcp_trust: Some(echoing_dependency("trusted")),
        },
    };
    let harness = Harness::new(Duration::from_millis(200)).await;
    register_mcp_sync_channel(
        &harness.server,
        Arc::new(McpSyncService::with_options(options)),
    );
    let channel = harness.client.get_channel("mcp-sync");

    let listed = to_json(&call_no_args(&channel, "listSyncItems").await);
    let items = listed["items"].as_array().expect("items array");
    assert_eq!(items.len(), 2);
    let alpha = items
        .iter()
        .find(|item| item["key"] == "alpha")
        .expect("alpha listed");
    let beta = items
        .iter()
        .find(|item| item["key"] == "beta")
        .expect("beta listed");
    assert_eq!(alpha["name"], "alpha");
    assert_eq!(alpha["enabled"], true);
    assert_eq!(beta["enabled"], false);
    assert_eq!(listed["homeDir"], json!(home.to_string_lossy()));
    assert!(listed.get("importBlockedReason").is_none());

    let hashes = call_json(
        &channel,
        "getSyncContentHashes",
        json!({ "keys": ["alpha", "beta", "missing"] }),
    )
    .await;
    let hash_map = hashes["hashes"].as_object().expect("hashes object");
    let alpha_hash = hash_map["alpha"].as_str().expect("alpha hash");
    assert_eq!(alpha_hash.len(), 64);
    assert!(alpha_hash
        .chars()
        .all(|character| character.is_ascii_hexdigit()));
    assert!(hash_map.contains_key("beta"));
    assert!(!hash_map.contains_key("missing"));

    let access = to_json(&call_no_args(&channel, "checkSyncWriteAccess").await);
    assert_eq!(access["ok"], true, "write access: {access}");

    // save: upsert, set-enabled, delete
    call_void(
        &channel,
        "saveMcpToUserDirectory",
        json!({ "action": "upsert", "name": "gamma", "config": { "command": "echo", "args": ["hi"] } }),
    )
    .await;
    let config_path = home.join(".witcode").join("cli").join("config.json");
    let config = read_json(&config_path);
    assert_eq!(config["mcp"]["servers"]["gamma"]["command"], "echo");
    assert_eq!(config["mcp"]["servers"]["alpha"]["command"], "node");

    call_void(
        &channel,
        "saveMcpToUserDirectory",
        json!({ "action": "set-enabled", "name": "gamma", "enabled": false }),
    )
    .await;
    let config = read_json(&config_path);
    assert_eq!(config["mcp"]["servers"]["gamma"]["enabled"], false);
    let listed = to_json(&call_no_args(&channel, "listSyncItems").await);
    let gamma = listed["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["key"] == "gamma")
        .expect("gamma listed");
    assert_eq!(gamma["enabled"], false);

    call_void(
        &channel,
        "saveMcpToUserDirectory",
        json!({ "action": "delete", "name": "gamma" }),
    )
    .await;
    let config = read_json(&config_path);
    assert!(config["mcp"]["servers"].get("gamma").is_none());
    assert_eq!(config["mcp"]["servers"]["alpha"]["command"], "node");

    // load with workspace config
    let workspace = home.join("workspace");
    write_json(
        &workspace.join(".witcode").join("config.json"),
        &json!({ "mcp": { "servers": { "ws1": { "command": "ws" } } } }),
    );
    let loaded = call_json(
        &channel,
        "loadMcpFromUserDirectory",
        json!({ "workspacePath": workspace.to_string_lossy() }),
    )
    .await;
    let servers = loaded["servers"].as_array().expect("servers array");
    let ws_record = servers
        .iter()
        .find(|server| server["name"] == "ws1")
        .expect("workspace server listed");
    assert_eq!(ws_record["source"], "witcodeagentmcp");
    assert_eq!(ws_record["scope"], "workspace");
    assert_eq!(ws_record["enabled"], true);
    assert_eq!(ws_record["projectPath"], json!(workspace.to_string_lossy()));
    assert_eq!(ws_record["location"]["source"], "witcode");
    assert_eq!(ws_record["location"]["scope"], "project");
    assert_eq!(ws_record["file"]["format"], "json");
    let alpha_record = servers
        .iter()
        .find(|server| server["name"] == "alpha")
        .expect("user server listed");
    assert_eq!(alpha_record["scope"], "user");
    assert_eq!(alpha_record["location"]["scope"], "user");
    assert_eq!(alpha_record["file"]["format"], "json");

    // workspace callbacks
    let statuses = call_json(
        &channel,
        "listWorkspaceMcpServerStatuses",
        json!({ "workspacePath": workspace.to_string_lossy() }),
    )
    .await;
    assert_eq!(
        statuses["listed"]["workspacePath"],
        json!(workspace.to_string_lossy())
    );
    let trust = call_json(
        &channel,
        "setWorkspaceMcpTrust",
        json!({ "workspacePath": workspace.to_string_lossy(), "serverName": "alpha", "trusted": true }),
    )
    .await;
    assert_eq!(trust["trusted"]["serverName"], "alpha");
    assert_eq!(trust["trusted"]["trusted"], true);
}

#[tokio::test]
async fn mcp_sync_export_import_roundtrip_between_homes() {
    let source_dir = TempDir::new("mcp-source");
    write_json(
        &source_dir
            .path()
            .join(".witcode")
            .join("cli")
            .join("config.json"),
        &json!({
            "mcp": {
                "servers": {
                    "alpha": { "command": "node", "args": ["--foo"], "env": { "A": "1" } },
                    "beta": { "command": "npx", "enabled": false }
                }
            }
        }),
    );
    let source_harness = Harness::new(Duration::from_millis(200)).await;
    register_mcp_sync_channel(
        &source_harness.server,
        Arc::new(McpSyncService::new(WitcodePaths::with_base_dir(
            source_dir.path(),
        ))),
    );
    let source = source_harness.client.get_channel("mcp-sync");

    let exported = call_json(&source, "exportSyncItems", json!({ "keys": ["alpha"] })).await;
    assert_eq!(exported["items"][0]["key"], "alpha");
    assert_eq!(exported["items"][0]["name"], "alpha");
    assert_eq!(exported["items"][0]["config"]["command"], "node");
    assert_eq!(exported["items"][0]["enabled"], true);
    assert_eq!(
        exported["sourceHomeDir"],
        json!(source_dir.path().to_string_lossy())
    );

    let target_dir = TempDir::new("mcp-target");
    let target_harness = Harness::new(Duration::from_millis(200)).await;
    register_mcp_sync_channel(
        &target_harness.server,
        Arc::new(McpSyncService::new(WitcodePaths::with_base_dir(
            target_dir.path(),
        ))),
    );
    let target = target_harness.client.get_channel("mcp-sync");

    let imported = call_json(
        &target,
        "importSyncItems",
        json!({
            "items": [{ "key": "alpha", "mode": "createOnly" }],
            "payload": exported
        }),
    )
    .await;
    assert_eq!(imported["results"][0]["key"], "alpha");
    assert_eq!(imported["results"][0]["status"], "created");

    let target_config = read_json(
        &target_dir
            .path()
            .join(".witcode")
            .join("cli")
            .join("config.json"),
    );
    assert_eq!(target_config["mcp"]["servers"]["alpha"]["command"], "node");
    assert_eq!(target_config["mcp"]["servers"]["alpha"]["env"]["A"], "1");

    let conflict = call_json(
        &target,
        "importSyncItems",
        json!({
            "items": [{ "key": "alpha", "mode": "createOnly" }],
            "payload": exported
        }),
    )
    .await;
    assert_eq!(conflict["results"][0]["status"], "conflict");
}

#[tokio::test]
async fn mcp_sync_compat_config_blocks_import_and_missing_dependencies_error() {
    let dir = TempDir::new("mcp-compat");
    write_json(
        &dir.path().join(".agents").join("mcp.json"),
        &json!({ "mcpServers": { "legacy": { "command": "legacy-cmd" } } }),
    );
    let harness = Harness::new(Duration::from_millis(200)).await;
    register_mcp_sync_channel(
        &harness.server,
        Arc::new(McpSyncService::new(WitcodePaths::with_base_dir(dir.path()))),
    );
    let channel = harness.client.get_channel("mcp-sync");

    let listed = to_json(&call_no_args(&channel, "listSyncItems").await);
    assert_eq!(listed["importBlockedReason"], "target-compat-config");
    assert_eq!(listed["items"][0]["key"], "legacy");

    let exported = call_json(&channel, "exportSyncItems", json!({ "keys": ["legacy"] })).await;
    let imported = call_json(
        &channel,
        "importSyncItems",
        json!({
            "items": [{ "key": "legacy", "mode": "createOnly" }],
            "payload": exported
        }),
    )
    .await;
    assert_eq!(imported["results"][0]["status"], "failed");
    assert_eq!(
        imported["results"][0]["error"],
        "target uses the ~/.agents/mcp.json compatibility config; pushing would disable it"
    );

    let statuses_error = call_error(
        &channel,
        "listWorkspaceMcpServerStatuses",
        json!({ "workspacePath": dir.path().to_string_lossy() }),
    )
    .await;
    assert_eq!(
        statuses_error,
        "MCP server status listing is unavailable in this runtime"
    );
    let trust_error = call_error(&channel, "setWorkspaceMcpTrust", json!({})).await;
    assert_eq!(trust_error, "workspace_mcp_trust_unavailable");
}
