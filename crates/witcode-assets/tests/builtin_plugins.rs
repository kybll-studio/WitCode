mod common;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use common::*;
use serde_json::{json, Value as Json};
use witcode_assets::{
    register_commands_channel, register_skills_channel, CommandsService, SkillsService,
};

fn repo_plugins_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("plugins")
}

fn copy_dir_all(source: &Path, target: &Path) {
    std::fs::create_dir_all(target).expect("create target dir");
    for entry in std::fs::read_dir(source).expect("read source dir") {
        let entry = entry.expect("source entry");
        let file_type = entry.file_type().expect("source file type");
        assert!(!file_type.is_symlink(), "fixture must not contain symlinks");
        let destination = target.join(entry.file_name());
        if file_type.is_dir() {
            copy_dir_all(&entry.path(), &destination);
        } else if file_type.is_file() {
            std::fs::copy(entry.path(), &destination).expect("copy fixture file");
        }
    }
}

fn install_builtin_plugin(base: &Path, name: &str, version: &str) {
    let source = repo_plugins_dir().join(name);
    assert!(
        source.is_dir(),
        "missing built-in plugin source {}",
        source.display()
    );
    let target = base
        .join(".witcode")
        .join("cli")
        .join("plugins")
        .join("cache")
        .join("zcode-plugins-official")
        .join(name)
        .join(version);
    copy_dir_all(&source, &target);
}

fn config_path(base: &Path) -> PathBuf {
    base.join(".witcode").join("cli").join("config.json")
}

fn write_plugin_config(base: &Path, plugins: Json) {
    write_text(
        &config_path(base),
        &serde_json::to_string_pretty(&json!({ "plugins": plugins })).unwrap(),
    );
}

fn skill_names(listed: &Json) -> Vec<String> {
    listed["skills"]
        .as_array()
        .unwrap()
        .iter()
        .map(|skill| skill["name"].as_str().unwrap().to_owned())
        .collect()
}

fn find_skill<'a>(listed: &'a Json, name: &str) -> &'a Json {
    listed["skills"]
        .as_array()
        .unwrap()
        .iter()
        .find(|skill| skill["name"] == name)
        .unwrap_or_else(|| panic!("missing skill {name} in {listed}"))
}

#[tokio::test]
async fn builtin_plugin_skills_follow_enabled_override_and_suppression() {
    let temp = TempDir::new("assets-builtin-skills");
    let base = temp.join("base");
    let workspace = temp.join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let workspace_str = workspace.to_string_lossy().into_owned();
    install_builtin_plugin(&base, "browser-use", "0.5.3");
    install_builtin_plugin(&base, "computer-use", "0.6.6");
    install_builtin_plugin(&base, "node-repl-host", "0.7.2");

    let harness = Harness::new(Duration::from_millis(500)).await;
    register_skills_channel(
        &harness.server,
        Arc::new(SkillsService::with_base_dir(&base)),
    );
    let channel = harness.client.get_channel("skills");

    // Defaults: Browser Use is enabled, Computer Use is opt-in.
    let listed = call_json(&channel, "list", json!({ "workspacePath": workspace_str })).await;
    let names = skill_names(&listed);
    assert!(
        names.contains(&"control-browser".to_owned()),
        "listed: {listed}"
    );
    assert!(
        names.contains(&"web-gui-tester".to_owned()),
        "listed: {listed}"
    );
    assert!(
        !names.contains(&"computer-use".to_owned()),
        "disabled computer-use must not expose skills: {listed}"
    );
    let browser_skill = find_skill(&listed, "control-browser");
    assert_eq!(browser_skill["scope"], "plugin");
    assert_eq!(browser_skill["pluginName"], "browser-use");
    assert_eq!(
        browser_skill["pluginId"],
        "browser-use@zcode-plugins-official"
    );
    assert_eq!(browser_skill["enabled"], true);

    // Disable Browser Use and enable Computer Use via config.json.
    write_plugin_config(
        &base,
        json!({
            "enabledPlugins": {
                "browser-use@zcode-plugins-official": false,
                "computer-use@zcode-plugins-official": true
            }
        }),
    );
    let listed = call_json(&channel, "list", json!({ "workspacePath": workspace_str })).await;
    let names = skill_names(&listed);
    assert!(
        !names.contains(&"control-browser".to_owned()),
        "disabled browser-use skills must disappear: {listed}"
    );
    assert!(
        names.contains(&"computer-use".to_owned()),
        "enabled computer-use skill should be discoverable: {listed}"
    );
    let computer_skill = find_skill(&listed, "computer-use");
    assert_eq!(computer_skill["scope"], "plugin");
    assert_eq!(computer_skill["pluginName"], "computer-use");
    assert_eq!(
        computer_skill["pluginId"],
        "computer-use@zcode-plugins-official"
    );
    assert_eq!(computer_skill["enabled"], true);

    // Suppressed built-ins stay hidden even when enabled.
    write_plugin_config(
        &base,
        json!({
            "enabledPlugins": {
                "browser-use@zcode-plugins-official": true,
                "computer-use@zcode-plugins-official": true
            },
            "suppressedBuiltins": ["computer-use@zcode-plugins-official"]
        }),
    );
    let listed = call_json(&channel, "list", json!({ "workspacePath": workspace_str })).await;
    let names = skill_names(&listed);
    assert!(names.contains(&"control-browser".to_owned()));
    assert!(
        !names.contains(&"computer-use".to_owned()),
        "suppressed computer-use must stay hidden: {listed}"
    );
}

#[tokio::test]
async fn legacy_zcode_manifest_plugin_skills_and_commands_are_discovered() {
    let temp = TempDir::new("assets-legacy-plugin");
    let base = temp.join("base");
    let workspace = temp.join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let workspace_str = workspace.to_string_lossy().into_owned();

    let plugin_root = base
        .join(".witcode")
        .join("cli")
        .join("plugins")
        .join("cache")
        .join("zcode-plugins-official")
        .join("legacy-plugin")
        .join("1.2.3");
    write_text(
        &plugin_root.join(".zcode-plugin").join("plugin.json"),
        &json!({
            "name": "legacy-plugin",
            "version": "1.2.3",
            "description": "Legacy manifest compatibility fixture",
            "skills": "skills",
            "commands": "commands"
        })
        .to_string(),
    );
    write_text(
        &plugin_root
            .join("skills")
            .join("legacy-skill")
            .join("SKILL.md"),
        "---\nname: legacy-skill\ndescription: Legacy skill\n---\n\nLegacy skill body\n",
    );
    write_text(
        &plugin_root.join("commands").join("legacy-cmd.md"),
        "---\ndescription: Legacy command\n---\n\nLegacy command prompt\n",
    );

    write_plugin_config(
        &base,
        json!({
            "enabledPlugins": {
                "legacy-plugin@zcode-plugins-official": true
            }
        }),
    );

    let harness = Harness::new(Duration::from_millis(500)).await;
    register_skills_channel(
        &harness.server,
        Arc::new(SkillsService::with_base_dir(&base)),
    );
    let skills_channel = harness.client.get_channel("skills");
    let listed = call_json(
        &skills_channel,
        "list",
        json!({ "workspacePath": workspace_str }),
    )
    .await;
    let legacy = find_skill(&listed, "legacy-skill");
    assert_eq!(legacy["pluginName"], "legacy-plugin");
    assert_eq!(legacy["pluginId"], "legacy-plugin@zcode-plugins-official");

    let command_harness = Harness::new(Duration::from_millis(500)).await;
    register_commands_channel(
        &command_harness.server,
        Arc::new(CommandsService::with_base_dir(&base)),
    );
    let commands_channel = command_harness.client.get_channel("commands");
    let listed = call_json(&commands_channel, "list", json!({})).await;
    let plugin_commands = listed["pluginCommands"].as_array().unwrap();
    let legacy_command = plugin_commands
        .iter()
        .find(|command| command["name"] == "/legacy-cmd")
        .unwrap_or_else(|| panic!("missing legacy command in {listed}"));
    assert_eq!(legacy_command["source"], "plugin");
    assert_eq!(legacy_command["pluginName"], "legacy-plugin");
    assert_eq!(
        legacy_command["pluginMarketplace"],
        "zcode-plugins-official"
    );
    assert_eq!(legacy_command["pluginEnabled"], true);
    assert_eq!(legacy_command["enabled"], true);
    assert_eq!(legacy_command["description"], "Legacy command");
    assert_eq!(legacy_command["prompt"], "Legacy command prompt");
}
