mod common;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use common::*;
use serde_json::{json, Value as Json};
use witcode_extensions::builtin_plugins::BUILTIN_SEED_SOURCE;
use witcode_extensions::plugin_store::scan_official_plugin_cache_roots;
use witcode_extensions::{
    register_plugin_management_channel, seed_builtin_official_plugins, PluginManagementService,
    PluginStore, BUILTIN_SEED_MARKER_FILE,
};
use witcode_storage::paths::WitcodePaths;

fn repo_plugins_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("plugins")
}

fn seed_repo_builtin_plugins(base: &Path) -> WitcodePaths {
    let paths = WitcodePaths::with_base_dir(base);
    let report = seed_builtin_official_plugins(&paths, &repo_plugins_dir())
        .expect("seed repository built-in plugins");
    assert_eq!(
        report.plugins.len(),
        3,
        "unexpected seed report: {report:?}"
    );
    paths
}

fn write_manifest_at(root: &Path, manifest_dir: &str, manifest: &Json) {
    write_json(&root.join(manifest_dir).join("plugin.json"), manifest);
}

fn skill_content(name: &str, body: &str) -> String {
    format!("---\nname: {name}\ndescription: {name} description\n---\n\n{body}\n")
}

#[test]
fn repository_builtin_seed_materializes_official_cache_idempotently() {
    let temp = TempDir::new("builtin-repo-seed");
    let base = temp.join("base");
    let paths = WitcodePaths::with_base_dir(&base);

    let first = seed_builtin_official_plugins(&paths, &repo_plugins_dir()).unwrap();
    let summary: Vec<(&str, &str, bool)> = first
        .plugins
        .iter()
        .map(|plugin| {
            (
                plugin.name.as_str(),
                plugin.version.as_str(),
                plugin.changed,
            )
        })
        .collect();
    assert_eq!(
        summary,
        vec![
            ("browser-use", "0.5.3", true),
            ("computer-use", "0.6.6", true),
            ("node-repl-host", "0.7.2", true),
        ]
    );
    assert!(first.removed_stale_versions.is_empty());

    for (name, version) in [
        ("browser-use", "0.5.3"),
        ("computer-use", "0.6.6"),
        ("node-repl-host", "0.7.2"),
    ] {
        let target = paths
            .cli_plugins_dir()
            .join("cache")
            .join("zcode-plugins-official")
            .join(name)
            .join(version);
        assert!(
            target.is_dir(),
            "missing seeded cache dir {}",
            target.display()
        );
        let marker = read_json(&target.join(BUILTIN_SEED_MARKER_FILE));
        assert_eq!(marker["source"], BUILTIN_SEED_SOURCE);
        assert_eq!(marker["plugin"], name);
        assert_eq!(marker["pluginVersion"], version);
        assert!(
            marker["digest"]
                .as_str()
                .is_some_and(|digest| digest.len() == 64),
            "unexpected marker: {marker}"
        );
    }
    let browser_skill = paths
        .cli_plugins_dir()
        .join("cache/zcode-plugins-official/browser-use/0.5.3/skills/control-browser/SKILL.md");
    assert!(browser_skill.is_file());
    let computer_script = paths
        .cli_plugins_dir()
        .join("cache/zcode-plugins-official/computer-use/0.6.6/scripts/runtime-paths.mjs");
    assert!(computer_script.is_file());

    // Built-ins are discovered from the cache; no installed record is required.
    let installed_path = paths.cli_plugins_dir().join("installed_plugins.json");
    assert!(
        !installed_path.exists()
            || read_json(&installed_path)["plugins"]
                .as_array()
                .is_some_and(|items| items.is_empty()),
        "built-in seed must not create installed plugin records"
    );
    let known = read_json(&paths.cli_plugins_dir().join("known_marketplaces.json"));
    assert!(known["marketplaces"]
        .as_array()
        .unwrap()
        .iter()
        .any(|record| record["id"] == "zcode-plugins-official"));

    let second = seed_builtin_official_plugins(&paths, &repo_plugins_dir()).unwrap();
    assert!(second.plugins.iter().all(|plugin| !plugin.changed));
    assert!(second.removed_stale_versions.is_empty());
}

#[test]
fn builtin_seed_detects_content_changes_and_cleans_only_owned_versions() {
    let temp = TempDir::new("builtin-change-seed");
    let source = temp.join("source");
    let browser_source = source.join("browser-use");
    write_plugin_manifest(
        &browser_source,
        &json!({
            "name": "browser-use",
            "version": "0.5.3",
            "description": "Fixture Browser Use",
            "skills": "skills"
        }),
    );
    let skill_path = browser_source.join("skills/control-browser/SKILL.md");
    write_text(
        &skill_path,
        &skill_content("control-browser", "version one"),
    );
    // Non-whitelisted directories in the source tree must be ignored.
    let ignored = source.join("not-a-builtin");
    write_plugin_manifest(
        &ignored,
        &json!({ "name": "not-a-builtin", "version": "1.0.0" }),
    );
    write_text(
        &ignored.join("skills/ignored/SKILL.md"),
        "---\nname: ignored\n---\n",
    );

    let base = temp.join("base");
    let paths = WitcodePaths::with_base_dir(&base);
    let first = seed_builtin_official_plugins(&paths, &source).unwrap();
    assert_eq!(first.plugins.len(), 1);
    assert_eq!(first.plugins[0].name, "browser-use");
    assert!(first.plugins[0].changed);
    let official_dir = paths
        .cli_plugins_dir()
        .join("cache")
        .join("zcode-plugins-official");
    let target = official_dir.join("browser-use").join("0.5.3");
    let marker_one = read_json(&target.join(BUILTIN_SEED_MARKER_FILE));
    assert!(target.join("skills/control-browser/SKILL.md").is_file());

    // Same content is a no-op.
    let unchanged = seed_builtin_official_plugins(&paths, &source).unwrap();
    assert!(!unchanged.plugins[0].changed);

    // New source content at the same version atomically replaces the copy.
    write_text(
        &skill_path,
        &skill_content("control-browser", "version two"),
    );
    let replaced = seed_builtin_official_plugins(&paths, &source).unwrap();
    assert!(replaced.plugins[0].changed);
    assert!(replaced.removed_stale_versions.is_empty());
    let marker_two = read_json(&target.join(BUILTIN_SEED_MARKER_FILE));
    assert_ne!(marker_one["digest"], marker_two["digest"]);
    assert!(
        std::fs::read_to_string(target.join("skills/control-browser/SKILL.md"))
            .unwrap()
            .contains("version two")
    );

    // A stale version previously seeded by WitCode is removed; an unmanaged
    // version directory and transient temp directories are left untouched.
    let stale_owned = official_dir.join("browser-use").join("0.4.0");
    write_json(
        &stale_owned.join(BUILTIN_SEED_MARKER_FILE),
        &json!({ "source": BUILTIN_SEED_SOURCE, "plugin": "browser-use" }),
    );
    write_text(&stale_owned.join("README.md"), "old seeded");
    let unmanaged = official_dir.join("browser-use").join("0.3.0");
    write_text(&unmanaged.join("README.md"), "user copy");
    let transient = official_dir.join("browser-use").join(".tmp-0.9.0");
    write_text(&transient.join("README.md"), "interrupted copy");

    let cleaned = seed_builtin_official_plugins(&paths, &source).unwrap();
    assert!(!cleaned.plugins[0].changed);
    assert_eq!(cleaned.removed_stale_versions, vec![stale_owned.clone()]);
    assert!(!stale_owned.exists());
    assert!(unmanaged.is_dir(), "unmanaged version must not be deleted");
    assert!(transient.is_dir(), "transient dir must not be touched");

    // Bumping the manifest version creates the new version and removes the old
    // seeded version, while the unmanaged 0.3.0 directory stays.
    write_plugin_manifest(
        &browser_source,
        &json!({
            "name": "browser-use",
            "version": "0.6.0",
            "description": "Fixture Browser Use",
            "skills": "skills"
        }),
    );
    let bumped = seed_builtin_official_plugins(&paths, &source).unwrap();
    assert!(bumped.plugins[0].changed);
    assert_eq!(bumped.plugins[0].version, "0.6.0");
    let new_target = official_dir.join("browser-use").join("0.6.0");
    assert!(new_target.is_dir());
    assert!(
        !target.exists(),
        "superseded seeded version should be cleaned"
    );
    assert_eq!(bumped.removed_stale_versions, vec![target.clone()]);
    assert!(unmanaged.is_dir());
}

#[test]
fn builtin_seed_rejects_invalid_manifest_and_non_directory_source() {
    let temp = TempDir::new("builtin-invalid-seed");
    let source = temp.join("source");
    let bad = source.join("browser-use");
    write_manifest_at(&bad, ".witcode-plugin", &json!({ "name": "other-name" }));
    let base = temp.join("base");
    let paths = WitcodePaths::with_base_dir(&base);
    let error = seed_builtin_official_plugins(&paths, &source).unwrap_err();
    assert!(
        error.contains("manifest name mismatch"),
        "unexpected error: {error}"
    );
    let missing_source = temp.join("does-not-exist");
    assert!(seed_builtin_official_plugins(&paths, &missing_source).is_err());
    let not_dir = temp.join("file");
    write_text(&not_dir, "not a dir");
    assert!(seed_builtin_official_plugins(&paths, &not_dir).is_err());
}

#[test]
fn seeded_official_plugins_are_listed_with_default_policy() {
    let temp = TempDir::new("builtin-list");
    let workspace = temp.join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let paths = seed_repo_builtin_plugins(&temp.join("base"));
    let workspace_str = workspace.to_string_lossy().into_owned();
    let store = PluginStore::new(paths.clone());

    let outcome = store.list_plugins(&workspace_str, None).unwrap();
    assert_eq!(
        outcome.diagnostics,
        Vec::<Json>::new(),
        "unexpected diagnostics: {:?}",
        outcome.diagnostics
    );
    let by_id: BTreeMap<String, &witcode_extensions::PluginMetadata> = outcome
        .plugins
        .iter()
        .map(|plugin| (plugin.id.clone(), plugin))
        .collect();
    assert_eq!(by_id.len(), 3, "listed plugins: {:?}", by_id.keys());

    let browser = by_id["browser-use@zcode-plugins-official"].clone();
    assert_eq!(browser.name, "browser-use");
    assert_eq!(browser.version.as_deref(), Some("0.5.3"));
    assert_eq!(browser.source, "official");
    assert_eq!(browser.marketplace, "zcode-plugins-official");
    assert!(browser.enabled, "browser-use is enabled by default");
    assert_eq!(browser.skill_count, 2);
    assert!(browser.components.iter().any(|group| {
        group["kind"] == "skill"
            && group["items"]
                .as_array()
                .is_some_and(|items| items.iter().any(|item| item["name"] == "control-browser"))
    }));

    let computer = by_id["computer-use@zcode-plugins-official"].clone();
    assert_eq!(computer.name, "computer-use");
    assert_eq!(computer.version.as_deref(), Some("0.6.6"));
    assert_eq!(computer.source, "official");
    assert!(!computer.enabled, "computer-use is opt-in by default");
    assert_eq!(computer.skill_count, 0);

    let node_repl = by_id["node-repl-host@zcode-plugins-official"].clone();
    assert_eq!(node_repl.version.as_deref(), Some("0.7.2"));
    assert_eq!(node_repl.source, "official");
    assert!(node_repl.enabled);
}

#[tokio::test]
async fn plugin_management_enables_official_plugins_and_persists_across_restart() {
    let temp = TempDir::new("builtin-channel");
    let workspace = temp.join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let workspace_str = workspace.to_string_lossy().into_owned();
    let base = temp.join("base");
    let paths = seed_repo_builtin_plugins(&base);

    let harness = Harness::new(Duration::from_secs(10)).await;
    register_plugin_management_channel(
        &harness.server,
        PluginManagementService::new(paths.clone()),
    );
    let channel = harness.client.get_channel("plugin-management");

    let listed = call_json(
        &channel,
        "listPlugins",
        json!({ "workspacePath": workspace_str }),
    )
    .await;
    assert_eq!(listed["diagnostics"], json!([]), "listed: {listed}");
    let overview = call_json(
        &channel,
        "getPluginsOverview",
        json!({ "workspacePath": workspace_str }),
    )
    .await;
    assert_eq!(
        overview["diagnostics"],
        json!([]),
        "overview diagnostics: {overview}"
    );
    let info = listed["plugins"].as_array().unwrap();
    assert_eq!(info.len(), 3, "listed: {listed}");
    let computer = info
        .iter()
        .find(|plugin| plugin["id"] == "computer-use@zcode-plugins-official")
        .expect("computer-use row");
    assert_eq!(computer["source"], "official");
    assert_eq!(computer["marketplace"], "zcode-plugins-official");
    assert_eq!(computer["enabled"], false);

    // Enable Computer Use: must not fail with `Plugin not found`.
    let enabled = call_json(
        &channel,
        "setPluginEnabled",
        json!({
            "workspacePath": workspace_str,
            "pluginId": "computer-use@zcode-plugins-official",
            "enabled": true
        }),
    )
    .await;
    assert_eq!(enabled["enabled"], true, "enabled response: {enabled}");
    assert_eq!(enabled["plugin"]["enabled"], true);
    assert_eq!(enabled["plugin"]["enabledSource"], "user");

    // Disable Browser Use.
    let disabled = call_json(
        &channel,
        "setPluginEnabled",
        json!({
            "workspacePath": workspace_str,
            "pluginId": "browser-use@zcode-plugins-official",
            "enabled": false
        }),
    )
    .await;
    assert_eq!(disabled["enabled"], false);

    // Legacy CUA alias resolves to the canonical Computer Use plugin.
    let legacy = call_json(
        &channel,
        "setPluginEnabled",
        json!({
            "workspacePath": workspace_str,
            "pluginId": "zcode-cua@zcode-plugins-official",
            "enabled": true
        }),
    )
    .await;
    assert_eq!(
        legacy["plugin"]["id"],
        "computer-use@zcode-plugins-official"
    );

    let config = read_json(&paths.cli_config_file());
    assert_eq!(
        config["plugins"]["enabledPlugins"]["computer-use@zcode-plugins-official"],
        true
    );
    assert_eq!(
        config["plugins"]["enabledPlugins"]["browser-use@zcode-plugins-official"],
        false
    );

    // Simulate a fresh process / restarted store over the same data directory.
    let reloaded = PluginStore::new(WitcodePaths::with_base_dir(&base));
    let outcome = reloaded.list_plugins(&workspace_str, None).unwrap();
    assert!(outcome.diagnostics.is_empty());
    let by_id: BTreeMap<String, Json> = outcome
        .plugins
        .iter()
        .map(|plugin| (plugin.id.clone(), plugin.to_info_json()))
        .collect();
    assert_eq!(
        by_id["computer-use@zcode-plugins-official"]["enabled"],
        true
    );
    assert_eq!(
        by_id["computer-use@zcode-plugins-official"]["enabledSource"],
        "user"
    );
    assert_eq!(
        by_id["computer-use@zcode-plugins-official"]["skillCount"],
        1
    );
    assert_eq!(
        by_id["browser-use@zcode-plugins-official"]["enabled"],
        false
    );
    assert_eq!(
        by_id["node-repl-host@zcode-plugins-official"]["enabled"],
        true
    );

    // A second service instance reading the persisted config sees the same state.
    let harness2 = Harness::new(Duration::from_secs(10)).await;
    register_plugin_management_channel(
        &harness2.server,
        PluginManagementService::new(WitcodePaths::with_base_dir(&base)),
    );
    let channel2 = harness2.client.get_channel("plugin-management");
    let listed2 = call_json(
        &channel2,
        "listPlugins",
        json!({ "workspacePath": workspace_str }),
    )
    .await;
    let computer2 = listed2["plugins"]
        .as_array()
        .unwrap()
        .iter()
        .find(|plugin| plugin["id"] == "computer-use@zcode-plugins-official")
        .unwrap();
    assert_eq!(computer2["enabled"], true);
    let browser2 = listed2["plugins"]
        .as_array()
        .unwrap()
        .iter()
        .find(|plugin| plugin["id"] == "browser-use@zcode-plugins-official")
        .unwrap();
    assert_eq!(browser2["enabled"], false);
}

#[tokio::test]
async fn suppressed_builtin_is_hidden_and_restorable_through_channel() {
    let temp = TempDir::new("builtin-suppress");
    let workspace = temp.join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let workspace_str = workspace.to_string_lossy().into_owned();
    let paths = seed_repo_builtin_plugins(&temp.join("base"));
    let store = PluginStore::new(paths.clone());
    store
        .add_suppressed_builtin("browser-use@zcode-plugins-official")
        .unwrap();
    let outcome = store.list_plugins(&workspace_str, None).unwrap();
    assert!(!outcome
        .plugins
        .iter()
        .any(|plugin| plugin.id == "browser-use@zcode-plugins-official"));

    let harness = Harness::new(Duration::from_secs(10)).await;
    register_plugin_management_channel(
        &harness.server,
        PluginManagementService::new(paths.clone()),
    );
    let channel = harness.client.get_channel("plugin-management");
    let restored = call_json(
        &channel,
        "restoreBuiltinPlugin",
        json!({
            "workspacePath": workspace_str,
            "pluginId": "browser-use@zcode-plugins-official"
        }),
    )
    .await;
    assert_eq!(restored["pluginId"], "browser-use@zcode-plugins-official");
    assert_eq!(restored["diagnostics"], json!([]));
    let listed = call_json(
        &channel,
        "listPlugins",
        json!({ "workspacePath": workspace_str }),
    )
    .await;
    assert!(listed["plugins"]
        .as_array()
        .unwrap()
        .iter()
        .any(
            |plugin| plugin["id"] == "browser-use@zcode-plugins-official"
                && plugin["enabled"] == true
        ));
}

#[test]
fn official_cache_scan_prefers_natural_version_ignores_transients_and_accepts_legacy_manifest() {
    let temp = TempDir::new("official-scan");
    let workspace = temp.join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let workspace_str = workspace.to_string_lossy().into_owned();
    let base = temp.join("base");
    let paths = WitcodePaths::with_base_dir(&base);
    let official = paths
        .cli_plugins_dir()
        .join("cache")
        .join("zcode-plugins-official");

    let zeta_old = official.join("zeta").join("0.9.0");
    write_plugin_manifest(&zeta_old, &json!({ "name": "zeta", "version": "0.9.0" }));
    write_text(&zeta_old.join("README.md"), "old");
    let zeta_new = official.join("zeta").join("0.10.0");
    write_plugin_manifest(
        &zeta_new,
        &json!({
            "name": "zeta",
            "version": "0.10.0",
            "skills": "skills"
        }),
    );
    write_text(
        &zeta_new.join("skills/zeta-skill/SKILL.md"),
        &skill_content("zeta-skill", "zeta body"),
    );
    // Newer-looking but invalid/transient directories must not win.
    let zeta_invalid = official.join("zeta").join("0.20.0");
    write_text(&zeta_invalid.join("README.md"), "missing manifest");
    let zeta_tmp = official.join("zeta").join(".tmp-0.30.0");
    write_plugin_manifest(&zeta_tmp, &json!({ "name": "zeta", "version": "0.30.0" }));
    let zeta_backup = official.join("zeta").join("0.40.0.backup");
    write_plugin_manifest(
        &zeta_backup,
        &json!({ "name": "zeta", "version": "0.40.0" }),
    );
    let transient_plugin = official.join(".tmp-plugin").join("9.9.9");
    write_plugin_manifest(
        &transient_plugin,
        &json!({ "name": ".tmp-plugin", "version": "9.9.9" }),
    );

    // Legacy `.zcode-plugin/plugin.json` fallback remains readable.
    let alpha = official.join("alpha").join("1.0.0");
    write_manifest_at(
        &alpha,
        ".zcode-plugin",
        &json!({
            "name": "alpha",
            "version": "1.0.0",
            "description": "Legacy manifest plugin",
            "skills": "skills"
        }),
    );
    write_text(
        &alpha.join("skills/alpha-skill/SKILL.md"),
        &skill_content("alpha-skill", "alpha body"),
    );

    // `.witcode-plugin` takes precedence over `.zcode-plugin` when both exist.
    let beta = official.join("beta").join("2.0.0");
    write_manifest_at(
        &beta,
        ".witcode-plugin",
        &json!({ "name": "beta", "version": "2.0.0" }),
    );
    write_manifest_at(
        &beta,
        ".zcode-plugin",
        &json!({ "name": "wrong-legacy-name", "version": "0.0.1" }),
    );

    let store = PluginStore::new(paths.clone());
    let roots = scan_official_plugin_cache_roots(&store.cache_root());
    assert!(
        roots.contains(&zeta_new),
        "roots should select zeta 0.10.0: {roots:?}"
    );
    assert!(!roots.contains(&zeta_old));
    assert!(!roots.contains(&zeta_invalid));
    assert!(!roots.contains(&zeta_tmp));
    assert!(!roots.contains(&zeta_backup));
    assert!(
        !roots.iter().any(|root| root.starts_with(&transient_plugin)),
        "transient plugin dir must not be scanned: {roots:?}"
    );
    assert!(roots.contains(&alpha));
    assert!(roots.contains(&beta));

    let outcome = store.list_plugins(&workspace_str, None).unwrap();
    assert_eq!(
        outcome.diagnostics,
        Vec::<Json>::new(),
        "unexpected diagnostics: {:?}",
        outcome.diagnostics
    );
    let by_id: BTreeMap<String, &witcode_extensions::PluginMetadata> = outcome
        .plugins
        .iter()
        .map(|plugin| (plugin.id.clone(), plugin))
        .collect();
    assert_eq!(
        by_id["zeta@zcode-plugins-official"].version.as_deref(),
        Some("0.10.0")
    );
    assert_eq!(
        by_id["zeta@zcode-plugins-official"].root_path,
        zeta_new.to_string_lossy().as_ref()
    );
    assert!(
        !by_id["zeta@zcode-plugins-official"].enabled,
        "non-default official plugins are opt-in"
    );
    let alpha_entry = by_id["alpha@zcode-plugins-official"];
    assert_eq!(alpha_entry.version.as_deref(), Some("1.0.0"));
    assert!(!alpha_entry.enabled);
    assert_eq!(
        alpha_entry.skill_count, 0,
        "disabled official plugins report zero active skills"
    );
    assert!(alpha_entry.components.iter().any(|group| {
        group["kind"] == "skill"
            && group["items"]
                .as_array()
                .is_some_and(|items| items.iter().any(|item| item["name"] == "alpha-skill"))
    }));
    assert_eq!(
        by_id["beta@zcode-plugins-official"].version.as_deref(),
        Some("2.0.0")
    );

    store
        .set_plugin_enabled_in_config(&workspace_str, "user", "alpha@zcode-plugins-official", true)
        .unwrap();
    let enabled_outcome = store.list_plugins(&workspace_str, None).unwrap();
    let alpha_enabled = enabled_outcome
        .plugins
        .iter()
        .find(|plugin| plugin.id == "alpha@zcode-plugins-official")
        .unwrap();
    assert!(alpha_enabled.enabled);
    assert_eq!(alpha_enabled.skill_count, 1);
}

#[test]
fn duplicate_official_id_with_installed_record_does_not_warn() {
    let temp = TempDir::new("official-duplicate");
    let workspace = temp.join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let workspace_str = workspace.to_string_lossy().into_owned();
    let base = temp.join("base");
    let paths = WitcodePaths::with_base_dir(&base);
    let official = paths
        .cli_plugins_dir()
        .join("cache")
        .join("zcode-plugins-official");
    let version_root = official.join("gamma").join("1.0.0");
    write_plugin_manifest(
        &version_root,
        &json!({ "name": "gamma", "version": "1.0.0" }),
    );
    let store = PluginStore::new(paths.clone());
    write_json(
        &paths.cli_plugins_dir().join("installed_plugins.json"),
        &json!({
            "version": 1,
            "plugins": [{
                "id": "gamma@zcode-plugins-official",
                "name": "gamma",
                "marketplace": "zcode-plugins-official",
                "version": "1.0.0",
                "installPath": version_root.to_string_lossy(),
                "scope": "user"
            }]
        }),
    );
    let outcome = store.list_plugins(&workspace_str, None).unwrap();
    assert_eq!(
        outcome.diagnostics,
        Vec::<Json>::new(),
        "official fallback duplicate must stay silent: {:?}",
        outcome.diagnostics
    );
    let instances: Vec<_> = outcome
        .plugins
        .iter()
        .filter(|plugin| plugin.id == "gamma@zcode-plugins-official")
        .collect();
    assert_eq!(instances.len(), 1);
    assert_eq!(instances[0].source, "cache");
}
