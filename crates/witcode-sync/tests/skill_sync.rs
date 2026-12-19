mod common;

use std::sync::Arc;
use std::time::Duration;

use common::*;
use serde_json::json;
use witcode_storage::paths::WitcodePaths;
use witcode_sync::{register_skill_sync_channel, SkillSyncService};

#[tokio::test]
async fn skill_sync_list_hash_export_import_roundtrip() {
    let source_dir = TempDir::new("skill-source");
    let home = source_dir.path();
    write_text(
        &home
            .join(".witcode")
            .join("skills")
            .join("demo")
            .join("SKILL.md"),
        "---\nname: demo\ndescription: Demo skill\n---\n\nDo the demo.\n",
    );
    write_text(
        &home
            .join(".witcode")
            .join("skills")
            .join("demo")
            .join("_meta.json"),
        "{\"version\":\"2.1.0\"}\n",
    );
    write_text(
        &home
            .join(".witcode")
            .join("skills")
            .join("demo")
            .join("extra.txt"),
        "extra payload\n",
    );
    write_text(
        &home
            .join(".witcode")
            .join("skills")
            .join("demo")
            .join("nested")
            .join("SKILL.md"),
        "---\nname: Nested Skill\ndescription: Child skill\n---\n\nChild body.\n",
    );
    write_text(
        &home
            .join(".agents")
            .join("skills")
            .join("agent-only")
            .join("SKILL.md"),
        "---\nname: agent-only\ndescription: From agents dir\n---\n\nAgent body.\n",
    );

    let source_harness = Harness::new(Duration::from_millis(200)).await;
    register_skill_sync_channel(
        &source_harness.server,
        Arc::new(SkillSyncService::new(WitcodePaths::with_base_dir(home))),
    );
    let source = source_harness.client.get_channel("skill-sync");

    let listed = to_json(&call_no_args(&source, "listSyncItems").await);
    let items = listed["items"].as_array().expect("items array");
    let keys: Vec<&str> = items
        .iter()
        .filter_map(|item| item["key"].as_str())
        .collect();
    assert!(keys.contains(&"demo"));
    assert!(keys.contains(&"nested skill"));
    assert!(keys.contains(&"agent-only"));
    let demo = items
        .iter()
        .find(|item| item["key"] == "demo")
        .expect("demo listed");
    assert_eq!(demo["name"], "demo");
    assert_eq!(demo["description"], "Demo skill");
    assert_eq!(demo["version"], "2.1.0");
    assert_eq!(demo["enabled"], true);
    assert_eq!(demo["signature"]["fileCount"], 4);
    assert!(demo.get("exportBlockedReason").is_none());
    let nested = items
        .iter()
        .find(|item| item["key"] == "nested skill")
        .expect("nested listed");
    assert_eq!(nested["parentKey"], "demo");
    let agent_only = items
        .iter()
        .find(|item| item["key"] == "agent-only")
        .expect("agent-only listed");
    assert_eq!(agent_only["overwriteBlockedReason"], "compat-directory");

    let hashes = call_json(
        &source,
        "getSyncContentHashes",
        json!({ "keys": ["demo", "missing"] }),
    )
    .await;
    assert_eq!(hashes["hashes"]["demo"].as_str().unwrap().len(), 64);
    assert!(hashes["hashes"].get("missing").is_none());

    let access = to_json(&call_no_args(&source, "checkSyncWriteAccess").await);
    assert_eq!(access["ok"], true, "write access: {access}");

    let exported = call_json(&source, "exportSyncItems", json!({ "keys": ["demo"] })).await;
    assert_eq!(exported["items"].as_array().unwrap().len(), 1);
    assert_eq!(exported["items"][0]["key"], "demo");
    assert_eq!(exported["items"][0]["directoryName"], "demo");
    assert_eq!(exported["items"][0]["enabled"], true);
    assert!(exported["archive"].as_array().is_some());

    let target_dir = TempDir::new("skill-target");
    let target_harness = Harness::new(Duration::from_millis(200)).await;
    register_skill_sync_channel(
        &target_harness.server,
        Arc::new(SkillSyncService::new(WitcodePaths::with_base_dir(
            target_dir.path(),
        ))),
    );
    let target = target_harness.client.get_channel("skill-sync");

    let imported = call_json(
        &target,
        "importSyncItems",
        json!({
            "items": [{ "key": "demo", "mode": "createOnly" }],
            "payload": exported
        }),
    )
    .await;
    assert_eq!(imported["results"][0]["key"], "demo");
    assert_eq!(imported["results"][0]["status"], "created");

    let imported_skill = target_dir
        .path()
        .join(".witcode")
        .join("skills")
        .join("demo")
        .join("SKILL.md");
    assert!(imported_skill.is_file(), "imported skill must exist");
    assert_eq!(
        std::fs::read_to_string(&imported_skill).unwrap(),
        "---\nname: demo\ndescription: Demo skill\n---\n\nDo the demo.\n"
    );
    assert!(target_dir
        .path()
        .join(".witcode")
        .join("skills")
        .join("demo")
        .join("extra.txt")
        .is_file());
    assert!(target_dir
        .path()
        .join(".witcode")
        .join("skills")
        .join("demo")
        .join("nested")
        .join("SKILL.md")
        .is_file());

    let listed_target = to_json(&call_no_args(&target, "listSyncItems").await);
    let target_keys: Vec<&str> = listed_target["items"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|item| item["key"].as_str())
        .collect();
    assert!(target_keys.contains(&"demo"));
    assert!(target_keys.contains(&"nested skill"));

    let conflict = call_json(
        &target,
        "importSyncItems",
        json!({
            "items": [{ "key": "demo", "mode": "createOnly" }],
            "payload": exported
        }),
    )
    .await;
    assert_eq!(conflict["results"][0]["status"], "conflict");
}
