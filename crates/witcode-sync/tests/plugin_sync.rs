mod common;

use std::sync::Arc;
use std::time::Duration;

use common::*;
use serde_json::json;
use witcode_storage::paths::WitcodePaths;
use witcode_sync::{register_plugin_sync_channel, PluginSyncService};

#[tokio::test]
async fn plugin_sync_list_hash_export_import_roundtrip() {
    let source_dir = TempDir::new("plugin-source");
    let home = source_dir.path();
    let plugin_root = home.join(".witcode").join("plugins").join("hello");
    write_json(
        &plugin_root.join(".claude-plugin").join("plugin.json"),
        &json!({
            "name": "hello",
            "version": "1.0.0",
            "description": "Hello plugin",
            "userConfig": {
                "theme": { "type": "string" },
                "secret": { "type": "string", "sensitive": true }
            }
        }),
    );
    write_text(&plugin_root.join("README.md"), "# Hello\n");
    write_text(
        &plugin_root.join("data").join("cache.txt"),
        "runtime cache\n",
    );
    write_json(
        &home.join(".witcode").join("cli").join("config.json"),
        &json!({
            "plugins": {
                "dirs": [plugin_root.to_string_lossy()],
                "options": {
                    "hello@inline": { "theme": "dark", "secret": "shh", "unknown": "x" }
                }
            }
        }),
    );

    let source_harness = Harness::new(Duration::from_millis(200)).await;
    register_plugin_sync_channel(
        &source_harness.server,
        Arc::new(PluginSyncService::new(WitcodePaths::with_base_dir(home))),
    );
    let source = source_harness.client.get_channel("plugin-sync");

    let listed = to_json(&call_no_args(&source, "listSyncItems").await);
    let items = listed["items"].as_array().expect("items array");
    assert_eq!(items.len(), 1);
    assert_eq!(items[0]["key"], "hello@inline");
    assert_eq!(items[0]["name"], "hello");
    assert_eq!(items[0]["pluginId"], "hello@inline");
    assert_eq!(items[0]["description"], "Hello plugin");
    assert_eq!(items[0]["version"], "1.0.0");
    assert_eq!(items[0]["enabled"], true);
    assert_eq!(items[0]["signature"]["fileCount"], 2);
    assert!(items[0].get("overwriteBlockedReason").is_none());

    let hashes = call_json(
        &source,
        "getSyncContentHashes",
        json!({ "keys": ["hello@inline", "missing@inline"] }),
    )
    .await;
    assert_eq!(hashes["hashes"]["hello@inline"].as_str().unwrap().len(), 64);
    assert!(hashes["hashes"].get("missing@inline").is_none());

    let access = to_json(&call_no_args(&source, "checkSyncWriteAccess").await);
    assert_eq!(access["ok"], true, "write access: {access}");

    let exported = call_json(
        &source,
        "exportSyncItems",
        json!({ "keys": ["hello@inline"] }),
    )
    .await;
    assert_eq!(exported["items"][0]["key"], "hello@inline");
    assert_eq!(exported["items"][0]["pluginId"], "hello@inline");
    assert_eq!(exported["items"][0]["directoryName"], "hello");
    assert_eq!(exported["items"][0]["enabled"], true);
    assert_eq!(exported["items"][0]["options"]["theme"], "dark");
    assert!(exported["items"][0]["options"].get("secret").is_none());
    assert!(exported["items"][0]["options"].get("unknown").is_none());
    assert!(exported["archive"].as_array().is_some());

    let target_dir = TempDir::new("plugin-target");
    let target_harness = Harness::new(Duration::from_millis(200)).await;
    register_plugin_sync_channel(
        &target_harness.server,
        Arc::new(PluginSyncService::new(WitcodePaths::with_base_dir(
            target_dir.path(),
        ))),
    );
    let target = target_harness.client.get_channel("plugin-sync");

    let imported = call_json(
        &target,
        "importSyncItems",
        json!({
            "items": [{ "key": "hello@inline", "mode": "createOnly" }],
            "payload": exported
        }),
    )
    .await;
    assert_eq!(imported["results"][0]["key"], "hello@inline");
    assert_eq!(imported["results"][0]["status"], "created");

    let imported_root = target_dir
        .path()
        .join(".witcode")
        .join("plugins")
        .join("hello");
    assert!(imported_root.join("README.md").is_file());
    assert!(imported_root
        .join(".claude-plugin")
        .join("plugin.json")
        .is_file());
    assert!(
        !imported_root.join("data").exists(),
        "plugin data directory must not be exported"
    );
    let target_config = read_json(
        &target_dir
            .path()
            .join(".witcode")
            .join("cli")
            .join("config.json"),
    );
    let dirs = target_config["plugins"]["dirs"]
        .as_array()
        .expect("dirs array");
    assert!(dirs
        .iter()
        .any(|dir| dir.as_str() == Some(imported_root.to_string_lossy().as_ref())));
    assert_eq!(
        target_config["plugins"]["options"]["hello@inline"]["theme"],
        "dark"
    );
    assert!(target_config["plugins"]["options"]["hello@inline"]
        .get("secret")
        .is_none());

    let listed_target = to_json(&call_no_args(&target, "listSyncItems").await);
    let target_item = &listed_target["items"][0];
    assert_eq!(target_item["key"], "hello@inline");
    assert_eq!(target_item["enabled"], true);

    let conflict = call_json(
        &target,
        "importSyncItems",
        json!({
            "items": [{ "key": "hello@inline", "mode": "createOnly" }],
            "payload": exported
        }),
    )
    .await;
    assert_eq!(conflict["results"][0]["status"], "conflict");
}

#[tokio::test]
async fn plugin_sync_marketplace_source_export_inspect_and_import() {
    let dir = TempDir::new("plugin-marketplace");
    let harness = Harness::new(Duration::from_millis(200)).await;
    register_plugin_sync_channel(
        &harness.server,
        Arc::new(PluginSyncService::new(WitcodePaths::with_base_dir(
            dir.path(),
        ))),
    );
    let channel = harness.client.get_channel("plugin-sync");

    let manifest = json!({
        "name": "test-mkt",
        "plugins": [
            {
                "name": "remote-plugin",
                "source": { "source": "github", "repo": "owner/repo" }
            },
            {
                "name": "bad-plugin",
                "dependencies": ["remote-plugin@other-mkt"],
                "source": { "source": "github", "repo": "owner/other" }
            }
        ]
    });
    let source = json!({ "source": "settings", "marketplace": manifest });

    let exported = call_json(
        &channel,
        "exportMarketplaceSourceArchive",
        json!({
            "marketplaceId": "test-mkt",
            "pluginNames": ["remote-plugin"],
            "source": source
        }),
    )
    .await;
    assert_eq!(exported["marketplaceId"], "test-mkt");
    assert_eq!(exported["pluginNames"], json!(["remote-plugin"]));
    let archive = exported["archive"].as_array().expect("archive bytes array");
    assert!(!archive.is_empty());
    assert_eq!(
        exported["archiveBytes"]
            .as_u64()
            .map(|value| value as usize),
        Some(archive.len())
    );

    let inspected = call_json(
        &channel,
        "inspectMarketplaceSourceMirror",
        json!({
            "marketplaceId": "test-mkt",
            "pluginNames": ["remote-plugin", "bad-plugin"],
            "source": source
        }),
    )
    .await;
    assert_eq!(
        inspected["blocked"],
        json!({ "bad-plugin": "cross-marketplace-dependency" })
    );

    let imported = call_json(
        &channel,
        "importMarketplaceSourceArchive",
        json!({ "archive": exported["archive"], "overwrite": false }),
    )
    .await;
    assert_eq!(imported["marketplaceId"], "test-mkt");
    assert_eq!(imported["status"], "synced");
    let imported_path = std::path::PathBuf::from(imported["path"].as_str().expect("import path"));
    assert!(imported_path.join("marketplace.json").is_file());
    assert!(
        imported_path
            .parent()
            .and_then(|parent| parent.file_name())
            .map(|name| name.to_string_lossy() == "marketplace-sources")
            .unwrap_or(false),
        "imported marketplace source should live under marketplace-sources: {imported_path:?}"
    );

    let duplicate = call_json(
        &channel,
        "importMarketplaceSourceArchive",
        json!({ "archive": exported["archive"], "overwrite": false }),
    )
    .await;
    assert_eq!(duplicate["status"], "skipped");
    assert_eq!(duplicate["path"], imported["path"]);

    let overwrite_error = call_error(
        &channel,
        "importMarketplaceSourceArchive",
        json!({ "archive": exported["archive"], "overwrite": true }),
    )
    .await;
    assert_eq!(
        overwrite_error,
        "plugin marketplace source overwrite is not supported"
    );
}
