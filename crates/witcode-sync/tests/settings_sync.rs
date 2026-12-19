mod common;

use std::sync::Arc;
use std::time::Duration;

use common::*;
use serde_json::json;
use witcode_rpc::Value;
use witcode_storage::paths::WitcodePaths;
use witcode_sync::{register_settings_sync_channel, SettingsSyncService};

#[tokio::test]
async fn settings_sync_detects_and_imports_external_agent_assets() {
    let dir = TempDir::new("settings-sync-import");
    let home = dir.path();

    write_text(
        &home
            .join(".claude")
            .join("skills")
            .join("my-skill")
            .join("SKILL.md"),
        "---\nname: my-skill\ndescription: Imported skill\nversion: 1.2.3\n---\n\nSkill body\n",
    );
    write_text(
        &home.join(".claude").join("commands").join("demo.md"),
        "---\ndescription: Demo command\nargument-hint: <arg>\n---\n\nCommand body\n",
    );
    write_json(
        &home
            .join(".claude")
            .join("plugins")
            .join("demo-plugin")
            .join(".claude-plugin")
            .join("plugin.json"),
        &json!({ "name": "demo-plugin", "version": "1.0.0", "description": "Demo plugin" }),
    );
    write_text(
        &home
            .join(".claude")
            .join("plugins")
            .join("demo-plugin")
            .join("index.js"),
        "console.log('demo');\n",
    );
    write_json(
        &home.join(".claude").join("settings.json"),
        &json!({
            "mcpServers": {
                "demo-mcp": { "command": "node", "args": ["server.js"], "timeout": 30 }
            }
        }),
    );

    let harness = Harness::new(Duration::from_millis(200)).await;
    register_settings_sync_channel(
        &harness.server,
        Arc::new(SettingsSyncService::new(WitcodePaths::with_base_dir(home))),
    );
    let channel = harness.client.get_channel("settings-sync");

    // Non-manual intents do not scan.
    let skipped = call_json(
        &channel,
        "detect",
        json!({ "intent": "autoImport", "categories": ["skills", "commands", "plugins", "mcpServers"] }),
    )
    .await;
    assert_eq!(skipped["agents"], json!([]));

    // Priority: only the first matching category is returned (skills > commands > plugins > mcpServers).
    let skills = call_json(
        &channel,
        "detect",
        json!({ "intent": "manualImport", "categories": ["commands", "skills"] }),
    )
    .await;
    let agents = skills["agents"].as_array().expect("agents array");
    assert_eq!(agents.len(), 1);
    assert_eq!(agents[0]["agent"], "claudeCode");
    assert_eq!(agents[0]["discovered"], true);
    let category = &agents[0]["categories"][0];
    assert_eq!(category["category"], "skills");
    assert_eq!(category["discoveredCount"], 1);
    assert_eq!(category["importableCount"], 1);
    assert_eq!(category["skippedCount"], 0);
    assert_eq!(category["selectedByDefault"], true);
    let root_summary = &category["sourceRoots"][0];
    assert_eq!(root_summary["scope"], "global");
    assert_eq!(
        root_summary["path"],
        json!(home.join(".claude").join("skills").to_string_lossy())
    );
    assert_eq!(root_summary["skills"][0]["name"], "my-skill");
    assert_eq!(root_summary["skills"][0]["importable"], true);
    assert_eq!(root_summary["skills"][0]["version"], "1.2.3");

    let commands = call_json(
        &channel,
        "detect",
        json!({ "intent": "manualImport", "categories": ["commands"] }),
    )
    .await;
    let command_summary = &commands["agents"][0]["categories"][0]["sourceRoots"][0]["commands"][0];
    assert_eq!(command_summary["name"], "/demo");
    assert_eq!(command_summary["importable"], true);
    assert_eq!(command_summary["description"], "Demo command");
    assert_eq!(command_summary["argumentHint"], "<arg>");

    let plugins = call_json(
        &channel,
        "detect",
        json!({ "intent": "manualImport", "categories": ["plugins"] }),
    )
    .await;
    let plugin_summary = &plugins["agents"][0]["categories"][0]["sourceRoots"][0]["plugins"][0];
    assert_eq!(plugin_summary["name"], "demo-plugin");
    assert_eq!(plugin_summary["importable"], true);
    assert_eq!(plugin_summary["version"], "1.0.0");

    let mcp = call_json(
        &channel,
        "detect",
        json!({ "intent": "manualImport", "categories": ["mcpServers"] }),
    )
    .await;
    let mcp_summary = &mcp["agents"][0]["categories"][0]["sourceRoots"][0]["mcpServers"][0];
    assert_eq!(mcp_summary["name"], "demo-mcp");
    assert_eq!(mcp_summary["importable"], true);

    // Import all four categories.
    let imported = call_json(
        &channel,
        "importSelected",
        json!({
            "selections": [
                { "agent": "claudeCode", "category": "skills", "importMode": "copy" },
                { "agent": "claudeCode", "category": "commands", "importMode": "copy" },
                { "agent": "claudeCode", "category": "plugins", "importMode": "copy" },
                { "agent": "claudeCode", "category": "mcpServers" }
            ]
        }),
    )
    .await;
    assert_eq!(imported["successCount"], 4, "import result: {imported}");
    assert_eq!(imported["failedCount"], 0, "import result: {imported}");
    let tasks = imported["taskResults"]
        .as_array()
        .expect("taskResults array");
    assert_eq!(tasks.len(), 4);
    for task in tasks {
        assert_eq!(task["status"], "success", "task result: {task}");
        assert_eq!(task["importedCount"], 1, "task result: {task}");
        assert_eq!(task["skippedCount"], 0, "task result: {task}");
    }

    // skills imported (copied)
    assert_eq!(
        std::fs::read_to_string(
            home.join(".witcode")
                .join("skills")
                .join("my-skill")
                .join("SKILL.md")
        )
        .unwrap(),
        "---\nname: my-skill\ndescription: Imported skill\nversion: 1.2.3\n---\n\nSkill body\n"
    );
    // commands imported
    assert_eq!(
        std::fs::read_to_string(home.join(".witcode").join("commands").join("demo.md")).unwrap(),
        "---\ndescription: Demo command\nargument-hint: <arg>\n---\n\nCommand body\n"
    );
    // plugins imported and registered
    let imported_plugin = home.join(".witcode").join("plugins").join("demo-plugin");
    assert!(imported_plugin
        .join(".claude-plugin")
        .join("plugin.json")
        .is_file());
    assert!(imported_plugin.join("index.js").is_file());
    let config = read_json(&home.join(".witcode").join("cli").join("config.json"));
    let plugin_dirs = config["plugins"]["dirs"].as_array().expect("plugin dirs");
    assert!(plugin_dirs
        .iter()
        .any(|entry| entry.as_str() == Some(imported_plugin.to_string_lossy().as_ref())));
    // mcp server imported with external timeout fields stripped
    assert_eq!(config["mcp"]["servers"]["demo-mcp"]["command"], "node");
    assert_eq!(
        config["mcp"]["servers"]["demo-mcp"]["args"],
        json!(["server.js"])
    );
    assert!(config["mcp"]["servers"]["demo-mcp"]
        .get("timeout")
        .is_none());

    // Re-detect: skills and plugins now report skip reasons.
    let skills_again = call_json(
        &channel,
        "detect",
        json!({ "intent": "manualImport", "categories": ["skills"] }),
    )
    .await;
    let skill_again = &skills_again["agents"][0]["categories"][0]["sourceRoots"][0]["skills"][0];
    assert_eq!(skill_again["importable"], false);
    assert_eq!(skill_again["skipReason"], "targetExists");
    assert_eq!(
        skills_again["agents"][0]["categories"][0]["importableCount"],
        0
    );
    assert_eq!(
        skills_again["agents"][0]["categories"][0]["selectedByDefault"],
        false
    );

    let plugins_again = call_json(
        &channel,
        "detect",
        json!({ "intent": "manualImport", "categories": ["plugins"] }),
    )
    .await;
    let plugin_again = &plugins_again["agents"][0]["categories"][0]["sourceRoots"][0]["plugins"][0];
    assert_eq!(plugin_again["importable"], false);
    assert_eq!(plugin_again["skipReason"], "targetExists");

    let mcp_again = call_json(
        &channel,
        "detect",
        json!({ "intent": "manualImport", "categories": ["mcpServers"] }),
    )
    .await;
    let mcp_again_summary =
        &mcp_again["agents"][0]["categories"][0]["sourceRoots"][0]["mcpServers"][0];
    assert_eq!(mcp_again_summary["importable"], false);
    assert_eq!(mcp_again_summary["skipReason"], "sameNameExists");

    // Importing again reports skipped entries without failing.
    let imported_again = call_json(
        &channel,
        "importSelected",
        json!({
            "selections": [
                { "agent": "claudeCode", "category": "skills", "importMode": "copy" }
            ]
        }),
    )
    .await;
    assert_eq!(imported_again["successCount"], 0);
    assert_eq!(imported_again["skippedCount"], 1);
    assert_eq!(imported_again["taskResults"][0]["status"], "skipped");
    assert_eq!(
        imported_again["taskResults"][0]["skillResults"][0]["skipReason"],
        "targetExists"
    );
}

#[tokio::test]
async fn settings_sync_claude_agents_file_migration_and_first_run_prompt() {
    let dir = TempDir::new("settings-sync-migration");
    let home = dir.path();
    let harness = Harness::new(Duration::from_millis(200)).await;
    register_settings_sync_channel(
        &harness.server,
        Arc::new(SettingsSyncService::new(WitcodePaths::with_base_dir(home))),
    );
    let channel = harness.client.get_channel("settings-sync");

    // Missing source
    let status = to_json(&call_no_args(&channel, "getClaudeAgentsFileMigrationStatus").await);
    assert_eq!(status["sourceExists"], false);
    assert_eq!(status["supported"], false);
    assert_eq!(status["unavailableReason"], "missingSource");
    let skipped = call_json(
        &channel,
        "copyClaudeAgentsFileToWitcodeAgentsFile",
        json!({}),
    )
    .await;
    assert_eq!(skipped["status"], "skipped");
    assert_eq!(skipped["skippedReason"], "missingSource");
    assert_eq!(skipped["overwritten"], false);

    // Copy when source exists
    write_text(
        &home.join(".claude").join("CLAUDE.md"),
        "# Rules\nFollow them.\n",
    );
    let status = to_json(&call_no_args(&channel, "getClaudeAgentsFileMigrationStatus").await);
    assert_eq!(status["sourceExists"], true);
    assert_eq!(status["targetExists"], false);
    assert_eq!(status["supported"], true);
    assert!(status.get("unavailableReason").is_none());

    let copied = call_json(
        &channel,
        "copyClaudeAgentsFileToWitcodeAgentsFile",
        json!({}),
    )
    .await;
    assert_eq!(copied["status"], "copied");
    assert_eq!(copied["overwritten"], false);
    let target = home.join(".witcode").join("AGENTS.md");
    assert_eq!(
        std::fs::read_to_string(&target).unwrap(),
        "# Rules\nFollow them.\n"
    );

    // Existing target without overwrite is skipped
    write_text(&target, "changed locally\n");
    let skipped = call_json(
        &channel,
        "copyClaudeAgentsFileToWitcodeAgentsFile",
        json!({}),
    )
    .await;
    assert_eq!(skipped["status"], "skipped");
    assert_eq!(skipped["skippedReason"], "targetExists");
    assert_eq!(
        std::fs::read_to_string(&target).unwrap(),
        "changed locally\n"
    );

    // Overwrite replaces target
    let copied = call_json(
        &channel,
        "copyClaudeAgentsFileToWitcodeAgentsFile",
        json!({ "overwrite": true }),
    )
    .await;
    assert_eq!(copied["status"], "copied");
    assert_eq!(copied["overwritten"], true);
    assert_eq!(
        std::fs::read_to_string(&target).unwrap(),
        "# Rules\nFollow them.\n"
    );
    let status = to_json(&call_no_args(&channel, "getClaudeAgentsFileMigrationStatus").await);
    assert_eq!(status["targetExists"], true);

    // First-run prompt state is stored through SettingService
    let state = to_json(&call_no_args(&channel, "getFirstRunPromptState").await);
    assert_eq!(state["handled"], false);
    let marked = call_no_args(&channel, "markFirstRunPromptHandled").await;
    assert!(matches!(marked, Value::Undefined));
    let state = to_json(&call_no_args(&channel, "getFirstRunPromptState").await);
    assert_eq!(state["handled"], true);

    // A fresh service instance observes the persisted handled flag
    let second_harness = Harness::new(Duration::from_millis(200)).await;
    register_settings_sync_channel(
        &second_harness.server,
        Arc::new(SettingsSyncService::new(WitcodePaths::with_base_dir(home))),
    );
    let second_channel = second_harness.client.get_channel("settings-sync");
    let state = to_json(&call_no_args(&second_channel, "getFirstRunPromptState").await);
    assert_eq!(state["handled"], true);
}

#[tokio::test]
async fn settings_sync_detects_and_imports_codex_toml_mcp_servers() {
    let dir = TempDir::new("settings-sync-codex-toml");
    let home = dir.path();
    write_text(
        &home.join(".codex").join("config.toml"),
        "model = \"gpt-5\"\n\n[mcp_servers.codex-ctx]\ncommand = \"npx\"\nargs = [\"-y\", \"ctx-server\"]\nstartup_timeout_sec = 20\n",
    );

    let harness = Harness::new(Duration::from_millis(200)).await;
    register_settings_sync_channel(
        &harness.server,
        Arc::new(SettingsSyncService::new(WitcodePaths::with_base_dir(home))),
    );
    let channel = harness.client.get_channel("settings-sync");

    let detected = call_json(
        &channel,
        "detect",
        json!({ "intent": "manualImport", "categories": ["mcpServers"] }),
    )
    .await;
    let agents = detected["agents"].as_array().expect("agents array");
    assert_eq!(agents.len(), 1, "detected: {detected}");
    assert_eq!(agents[0]["agent"], "codexCli");
    let server_summary = &agents[0]["categories"][0]["sourceRoots"][0]["mcpServers"][0];
    assert_eq!(server_summary["name"], "codex-ctx");
    assert_eq!(server_summary["importable"], true);

    let imported = call_json(
        &channel,
        "importSelected",
        json!({
            "selections": [
                { "agent": "codexCli", "category": "mcpServers" }
            ]
        }),
    )
    .await;
    assert_eq!(imported["successCount"], 1, "import result: {imported}");
    let config = read_json(&home.join(".witcode").join("cli").join("config.json"));
    assert_eq!(config["mcp"]["servers"]["codex-ctx"]["command"], "npx");
    assert_eq!(
        config["mcp"]["servers"]["codex-ctx"]["args"],
        json!(["-y", "ctx-server"])
    );
    assert!(config["mcp"]["servers"]["codex-ctx"]
        .get("startup_timeout_sec")
        .is_none());
}
