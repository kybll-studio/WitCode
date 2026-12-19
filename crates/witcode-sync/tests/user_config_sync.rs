mod common;

use std::sync::Arc;
use std::time::Duration;

use common::*;
use serde_json::{json, Value as Json};
use witcode_storage::paths::WitcodePaths;
use witcode_sync::{register_user_config_sync_channel, UserConfigSyncService};

fn service(path: &std::path::Path) -> Arc<UserConfigSyncService> {
    Arc::new(UserConfigSyncService::new(WitcodePaths::with_base_dir(
        path,
    )))
}

#[tokio::test]
async fn user_config_sync_commands_roundtrip() {
    let source_dir = TempDir::new("user-config-commands");
    let home = source_dir.path();
    write_text(
        &home.join(".witcode").join("commands").join("hello.md"),
        "---\ndescription: Say hello\nargument-hint: <name>\n---\n\nHello $ARGUMENTS\n",
    );
    let source_harness = Harness::new(Duration::from_millis(200)).await;
    register_user_config_sync_channel(&source_harness.server, service(home));
    let source = source_harness.client.get_channel("user-config-sync");

    let listed = call_json(&source, "listSyncItems", json!({ "category": "commands" })).await;
    let items = listed["items"].as_array().expect("items array");
    assert_eq!(items.len(), 1);
    assert_eq!(items[0]["key"], "/hello");
    assert_eq!(items[0]["name"], "/hello");
    assert_eq!(items[0]["description"], "Say hello");
    assert_eq!(items[0]["enabled"], true);
    assert_eq!(items[0]["signature"]["fileCount"], 1);

    let hashes = call_json(
        &source,
        "getSyncContentHashes",
        json!({ "category": "commands", "keys": ["/hello", "/missing"] }),
    )
    .await;
    assert_eq!(hashes["hashes"]["/hello"].as_str().unwrap().len(), 64);
    assert!(hashes["hashes"].get("/missing").is_none());

    let access = call_json(
        &source,
        "checkSyncWriteAccess",
        json!({ "category": "commands" }),
    )
    .await;
    assert_eq!(access["ok"], true, "write access: {access}");

    let exported = call_json(
        &source,
        "exportSyncItems",
        json!({ "category": "commands", "keys": ["/hello"] }),
    )
    .await;
    assert_eq!(exported["items"][0]["key"], "/hello");
    assert_eq!(exported["items"][0]["name"], "/hello");
    assert_eq!(exported["items"][0]["relativePath"], "hello.md");
    assert_eq!(exported["items"][0]["enabled"], true);
    assert!(exported["items"][0]["content"].as_array().is_some());

    let target_dir = TempDir::new("user-config-commands-target");
    let target_harness = Harness::new(Duration::from_millis(200)).await;
    register_user_config_sync_channel(&target_harness.server, service(target_dir.path()));
    let target = target_harness.client.get_channel("user-config-sync");

    let imported = call_json(
        &target,
        "importSyncItems",
        json!({
            "category": "commands",
            "items": [{ "key": "/hello", "mode": "createOnly" }],
            "payload": exported
        }),
    )
    .await;
    assert_eq!(imported["results"][0]["key"], "/hello");
    assert_eq!(imported["results"][0]["status"], "created");
    let imported_file = target_dir
        .path()
        .join(".witcode")
        .join("commands")
        .join("hello.md");
    assert_eq!(
        std::fs::read_to_string(&imported_file).unwrap(),
        "---\ndescription: Say hello\nargument-hint: <name>\n---\n\nHello $ARGUMENTS\n"
    );
    let listed_target =
        call_json(&target, "listSyncItems", json!({ "category": "commands" })).await;
    assert_eq!(listed_target["items"][0]["key"], "/hello");

    let conflict = call_json(
        &target,
        "importSyncItems",
        json!({
            "category": "commands",
            "items": [{ "key": "/hello", "mode": "createOnly" }],
            "payload": exported
        }),
    )
    .await;
    assert_eq!(conflict["results"][0]["status"], "conflict");
}

#[tokio::test]
async fn user_config_sync_hooks_roundtrip() {
    let source_dir = TempDir::new("user-config-hooks");
    let home = source_dir.path();
    write_json(
        &home.join(".witcode").join("cli").join("config.json"),
        &json!({
            "hooks": {
                "enabled": true,
                "events": {
                    "PreToolUse": [
                        {
                            "matcher": "Bash",
                            "hooks": [
                                { "type": "command", "command": "echo hi" }
                            ]
                        }
                    ]
                }
            }
        }),
    );
    let source_harness = Harness::new(Duration::from_millis(200)).await;
    register_user_config_sync_channel(&source_harness.server, service(home));
    let source = source_harness.client.get_channel("user-config-sync");

    let listed = call_json(&source, "listSyncItems", json!({ "category": "hooks" })).await;
    let items = listed["items"].as_array().expect("items array");
    assert_eq!(items.len(), 1);
    let key = items[0]["key"].as_str().expect("hook key").to_owned();
    assert_eq!(key.len(), 64);
    assert_eq!(items[0]["name"], "PreToolUse · Bash");
    assert_eq!(items[0]["description"], "echo hi");
    assert_eq!(items[0]["enabled"], true);

    let hashes = call_json(
        &source,
        "getSyncContentHashes",
        json!({ "category": "hooks", "keys": [key] }),
    )
    .await;
    assert_eq!(
        hashes["hashes"][&key], items[0]["contentHash"],
        "list contentHash and hash endpoint should agree"
    );

    let access = call_json(
        &source,
        "checkSyncWriteAccess",
        json!({ "category": "hooks" }),
    )
    .await;
    assert_eq!(access["ok"], true, "write access: {access}");

    let exported = call_json(
        &source,
        "exportSyncItems",
        json!({ "category": "hooks", "keys": [key] }),
    )
    .await;
    assert_eq!(exported["rootEnabled"], true);
    assert_eq!(exported["items"][0]["key"], key);
    assert_eq!(exported["items"][0]["event"], "PreToolUse");
    assert_eq!(exported["items"][0]["matcher"], "Bash");
    assert_eq!(exported["items"][0]["definition"]["command"], "echo hi");

    let target_dir = TempDir::new("user-config-hooks-target");
    let target_harness = Harness::new(Duration::from_millis(200)).await;
    register_user_config_sync_channel(&target_harness.server, service(target_dir.path()));
    let target = target_harness.client.get_channel("user-config-sync");

    let imported = call_json(
        &target,
        "importSyncItems",
        json!({
            "category": "hooks",
            "items": [{ "key": key, "mode": "createOnly" }],
            "payload": exported
        }),
    )
    .await;
    assert_eq!(imported["results"][0]["key"], key);
    assert_eq!(imported["results"][0]["status"], "created");
    let config = read_json(
        &target_dir
            .path()
            .join(".witcode")
            .join("cli")
            .join("config.json"),
    );
    assert_eq!(config["hooks"]["enabled"], true);
    assert_eq!(
        config["hooks"]["events"]["PreToolUse"][0]["matcher"],
        "Bash"
    );
    assert_eq!(
        config["hooks"]["events"]["PreToolUse"][0]["hooks"][0]["command"],
        "echo hi"
    );
    let listed_target = call_json(&target, "listSyncItems", json!({ "category": "hooks" })).await;
    assert_eq!(listed_target["items"][0]["key"], key);
}

#[tokio::test]
async fn user_config_sync_subagents_roundtrip() {
    let source_dir = TempDir::new("user-config-subagents");
    let home = source_dir.path();
    write_text(
        &home.join(".witcode").join("agents").join("helper.md"),
        "---\nname: helper\ndescription: Helps with tasks\n---\n\nYou are a helper.\n",
    );
    let source_harness = Harness::new(Duration::from_millis(200)).await;
    register_user_config_sync_channel(&source_harness.server, service(home));
    let source = source_harness.client.get_channel("user-config-sync");

    let listed = call_json(&source, "listSyncItems", json!({ "category": "subagents" })).await;
    let items = listed["items"].as_array().expect("items array");
    let helper = items
        .iter()
        .find(|item| item["key"] == "helper")
        .unwrap_or_else(|| panic!("helper missing from {listed}"));
    assert_eq!(helper["name"], "helper");
    assert_eq!(helper["description"], "Helps with tasks");
    assert_eq!(helper["enabled"], true);
    let content_hash = helper["contentHash"]
        .as_str()
        .expect("contentHash")
        .to_owned();

    let hashes = call_json(
        &source,
        "getSyncContentHashes",
        json!({ "category": "subagents", "keys": ["helper"] }),
    )
    .await;
    assert_eq!(hashes["hashes"]["helper"], json!(content_hash));

    let access = call_json(
        &source,
        "checkSyncWriteAccess",
        json!({ "category": "subagents" }),
    )
    .await;
    assert_eq!(access["ok"], true, "write access: {access}");

    let exported = call_json(
        &source,
        "exportSyncItems",
        json!({ "category": "subagents", "keys": ["helper"] }),
    )
    .await;
    assert_eq!(exported["items"][0]["key"], "helper");
    assert_eq!(exported["items"][0]["fileName"], "helper.md");
    assert!(exported["items"][0]["content"].as_array().is_some());

    let target_dir = TempDir::new("user-config-subagents-target");
    let target_harness = Harness::new(Duration::from_millis(200)).await;
    register_user_config_sync_channel(&target_harness.server, service(target_dir.path()));
    let target = target_harness.client.get_channel("user-config-sync");

    let imported = call_json(
        &target,
        "importSyncItems",
        json!({
            "category": "subagents",
            "items": [{ "key": "helper", "mode": "createOnly" }],
            "payload": exported
        }),
    )
    .await;
    assert_eq!(imported["results"][0]["key"], "helper");
    assert_eq!(imported["results"][0]["status"], "created");
    let imported_file = target_dir
        .path()
        .join(".witcode")
        .join("agents")
        .join("helper.md");
    assert_eq!(
        std::fs::read_to_string(&imported_file).unwrap(),
        "---\nname: helper\ndescription: Helps with tasks\n---\n\nYou are a helper.\n"
    );
    let listed_target =
        call_json(&target, "listSyncItems", json!({ "category": "subagents" })).await;
    assert!(listed_target["items"]
        .as_array()
        .unwrap()
        .iter()
        .any(|item| item["key"] == "helper"));

    let conflict = call_json(
        &target,
        "importSyncItems",
        json!({
            "category": "subagents",
            "items": [{ "key": "helper", "mode": "createOnly" }],
            "payload": exported
        }),
    )
    .await;
    assert_eq!(conflict["results"][0]["status"], "conflict");
}

#[tokio::test]
async fn user_config_sync_rejects_unknown_category() {
    let dir = TempDir::new("user-config-unknown");
    let harness = Harness::new(Duration::from_millis(200)).await;
    register_user_config_sync_channel(&harness.server, service(dir.path()));
    let channel = harness.client.get_channel("user-config-sync");
    let error = call_error(&channel, "listSyncItems", json!({ "category": "unknown" })).await;
    assert_eq!(error, "unknown user config sync category: unknown");
    let missing = call_error(&channel, "listSyncItems", Json::Null).await;
    assert!(
        missing.to_lowercase().contains("object"),
        "unexpected error: {missing}"
    );
}
