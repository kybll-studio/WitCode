mod common;

use std::sync::Arc;
use std::time::Duration;

use common::*;
use serde_json::{json, Value as Json};
use witcode_assets::{register_hooks_channel, sha256_hex, HooksService};
use witcode_rpc::{ServerChannel, Value};

fn norm(path: &str) -> String {
    path.replace('\\', "/")
}

fn hook_by_id<'a>(hooks: &'a Json, id: &str) -> &'a Json {
    hooks
        .as_array()
        .unwrap()
        .iter()
        .find(|hook| hook["id"] == json!(id))
        .unwrap_or_else(|| panic!("hook {id} not found in {hooks}"))
}

fn snapshot_entry<'a>(snapshot: &'a Json, review_item_id: &str) -> &'a Json {
    snapshot["hooks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|hook| hook["reviewItemId"] == json!(review_item_id))
        .unwrap_or_else(|| panic!("entry {review_item_id} not found in {snapshot}"))
}

#[tokio::test]
async fn hooks_load_project_user_legacy_validation_and_unknowns() {
    let dir = TempDir::new("hooks-load");
    let root = dir.path();
    let workspace = root.join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    write_text(
        &workspace.join("scripts").join("check.js"),
        "console.log('check');\n",
    );
    let workspace_config_path = workspace.join(".witcode").join("config.json");
    write_text(
        &workspace_config_path,
        &serde_json::to_string_pretty(&json!({
            "hooks": {
                "enabled": true,
                "timeoutMs": 5000,
                "maxOutputBytes": 4096,
                "events": {
                    "PreToolUse": [
                        {
                            "matcher": "Bash",
                            "hooks": [
                                {
                                    "type": "process",
                                    "command": "node",
                                    "args": ["scripts/check.js", "--flag"],
                                    "timeoutMs": 2000,
                                    "statusMessage": "Checking",
                                    "customField": 42
                                },
                                {
                                    "type": "command",
                                    "command": "  echo hi  ",
                                    "timeout": 1.5,
                                    "enabled": false,
                                    "async": true,
                                    "shell": true,
                                    "statusMessage": "Run"
                                }
                            ]
                        }
                    ]
                }
            }
        }))
        .unwrap(),
    );
    let user_cli_config_path = root.join(".witcode").join("cli").join("config.json");
    write_text(
        &user_cli_config_path,
        &serde_json::to_string_pretty(&json!({
            "mcp": { "keep": true },
            "hooks": {
                "enabled": true,
                "events": {
                    "SessionStart": [
                        {
                            "hooks": [
                                {
                                    "type": "process",
                                    "command": "bash",
                                    "args": ["hook.sh"],
                                    "timeoutMs": 2500
                                }
                            ]
                        }
                    ]
                }
            }
        }))
        .unwrap(),
    );
    write_text(
        &workspace.join(".claude").join("settings.json"),
        &serde_json::to_string(&json!({
            "hooks": {
                "SessionStart": [
                    {
                        "matcher": "start",
                        "hooks": [
                            {
                                "type": "command",
                                "command": "echo legacy",
                                "statusMessage": "Legacy",
                                "timeout": 3,
                                "enabled": true
                            }
                        ]
                    }
                ]
            }
        }))
        .unwrap(),
    );
    write_text(
        &root.join(".claude").join("settings.json"),
        &serde_json::to_string(&json!({
            "hooks": {
                "SessionStart": [
                    { "hooks": [{ "type": "command", "command": "echo user legacy" }] }
                ]
            }
        }))
        .unwrap(),
    );

    let service = Arc::new(HooksService::with_base_dir(root));
    let harness = Harness::new(Duration::from_millis(200)).await;
    register_hooks_channel(&harness.server, Arc::clone(&service));
    let channel = harness.client.get_channel("hooks");

    let loaded = channel
        .call(
            "loadHooks",
            args(vec![
                json!({ "workspacePath": workspace.to_string_lossy() }),
            ]),
        )
        .await
        .expect("loadHooks should succeed");
    let loaded = to_json(&loaded);
    assert_eq!(loaded["hooksEnabled"], json!(true));
    assert!(loaded.get("trustStoreCorrupt").is_none());
    let hooks = &loaded["hooks"];
    assert_eq!(hooks.as_array().unwrap().len(), 5, "loaded: {loaded}");

    let first = hook_by_id(hooks, "workspace-hook-0-PreToolUse-0-0");
    assert_eq!(first["event"], json!("PreToolUse"));
    assert_eq!(first["matcher"], json!("Bash"));
    assert_eq!(first["type"], json!("process"));
    assert_eq!(first["command"], json!("node"));
    assert_eq!(first["args"], json!(["scripts/check.js", "--flag"]));
    assert_eq!(first["timeout"], json!(2));
    assert_eq!(first["enabled"], json!(true));
    assert_eq!(first["editable"], json!(true));
    assert_eq!(first["statusMessage"], json!("Checking"));
    assert_eq!(first["custom"], json!({ "customField": 42 }));
    assert_eq!(first["configuredState"]["sourceRootEnabled"], json!(true));
    assert_eq!(first["configuredState"]["declarationEnabled"], json!(true));
    assert_eq!(first["configuredState"]["runtimeHooksEnabled"], json!(true));
    assert_eq!(first["configuredState"]["configuredEnabled"], json!(true));
    assert_eq!(
        norm(first["configuredState"]["sourcePath"].as_str().unwrap()),
        norm(&workspace_config_path.to_string_lossy())
    );
    assert_eq!(first["location"]["source"], json!("witcode"));
    assert_eq!(first["location"]["scope"], json!("project"));
    assert_eq!(
        norm(first["location"]["directoryPath"].as_str().unwrap()),
        norm(&workspace.join(".witcode").to_string_lossy())
    );
    assert_eq!(
        norm(first["location"]["projectPath"].as_str().unwrap()),
        norm(&workspace.to_string_lossy())
    );
    assert_eq!(
        first["workspaceHook"]["reviewItemId"],
        json!("workspace-hook-0-PreToolUse-0-0")
    );
    assert_eq!(first["workspaceHook"]["sourceFileIndex"], json!(0));
    assert_eq!(first["workspaceHook"]["trustState"], json!("pending_trust"));
    assert!(first["workspaceHook"].get("scriptUnavailable").is_none());
    assert!(first["workspaceHook"].get("scriptUnbound").is_none());

    let second = hook_by_id(hooks, "workspace-hook-0-PreToolUse-0-1");
    assert_eq!(second["type"], json!("command"));
    assert_eq!(second["command"], json!("  echo hi  "));
    assert_eq!(second["timeout"], json!(1.5));
    assert_eq!(second["async"], json!(true));
    assert_eq!(second["shell"], json!(true));
    assert_eq!(second["statusMessage"], json!("Run"));
    assert_eq!(second["enabled"], json!(false));
    assert_eq!(
        second["configuredState"]["declarationEnabled"],
        json!(false)
    );
    assert_eq!(second["configuredState"]["configuredEnabled"], json!(false));
    assert_eq!(
        second["workspaceHook"]["trustState"],
        json!("pending_trust")
    );
    assert_eq!(second["workspaceHook"]["scriptUnbound"], json!(true));

    let legacy = hook_by_id(hooks, "hook-claude-project-0");
    assert_eq!(legacy["event"], json!("SessionStart"));
    assert_eq!(legacy["matcher"], json!("start"));
    assert_eq!(legacy["type"], json!("command"));
    assert_eq!(legacy["command"], json!("echo legacy"));
    assert_eq!(legacy["statusMessage"], json!("Legacy"));
    assert_eq!(legacy["timeout"], json!(3));
    assert_eq!(legacy["enabled"], json!(false));
    assert_eq!(legacy["editable"], json!(false));
    assert!(legacy.get("configuredState").is_none());
    assert!(legacy.get("workspaceHook").is_none());
    assert_eq!(legacy["location"]["source"], json!("claude"));
    assert_eq!(legacy["location"]["scope"], json!("project"));
    assert_eq!(
        norm(legacy["location"]["directoryPath"].as_str().unwrap()),
        norm(&workspace.join(".claude").to_string_lossy())
    );
    assert_eq!(
        norm(legacy["location"]["projectPath"].as_str().unwrap()),
        norm(&workspace.to_string_lossy())
    );

    let user = hook_by_id(hooks, "hook-witcode-user-0");
    assert_eq!(user["event"], json!("SessionStart"));
    assert_eq!(user["type"], json!("process"));
    assert_eq!(user["command"], json!("bash"));
    assert_eq!(user["args"], json!(["hook.sh"]));
    assert_eq!(user["timeout"], json!(2.5));
    assert_eq!(user["enabled"], json!(true));
    assert_eq!(user["editable"], json!(true));
    assert!(user.get("workspaceHook").is_none());
    assert_eq!(user["configuredState"]["configuredEnabled"], json!(true));
    assert_eq!(
        norm(user["configuredState"]["sourcePath"].as_str().unwrap()),
        norm(&user_cli_config_path.to_string_lossy())
    );
    assert_eq!(user["location"]["source"], json!("witcode"));
    assert_eq!(user["location"]["scope"], json!("user"));
    assert_eq!(
        norm(user["location"]["directoryPath"].as_str().unwrap()),
        norm(&root.join(".witcode").join("cli").to_string_lossy())
    );
    assert!(user["location"].get("projectPath").is_none());

    let user_legacy = hook_by_id(hooks, "hook-claude-user-0");
    assert_eq!(user_legacy["command"], json!("echo user legacy"));
    assert_eq!(user_legacy["enabled"], json!(false));
    assert_eq!(user_legacy["editable"], json!(false));
    assert_eq!(user_legacy["location"]["source"], json!("claude"));
    assert_eq!(user_legacy["location"]["scope"], json!("user"));
    assert!(user_legacy.get("timeout").is_none());

    // Snapshot covers project sources only and exposes canonical fields.
    let snapshot = &loaded["workspaceHookSnapshot"];
    assert_eq!(snapshot["schemaVersion"], json!(1));
    assert_eq!(snapshot["digestAlgorithm"], json!("sha256"));
    assert_eq!(snapshot["bundleDigest"].as_str().unwrap().len(), 64);
    assert!(snapshot["discoveredAt"].as_str().unwrap().ends_with('Z'));
    assert_eq!(
        norm(snapshot["workspaceIdentity"].as_str().unwrap()),
        norm(&workspace.to_string_lossy())
    );
    let source_files = snapshot["sourceFiles"].as_array().unwrap();
    assert_eq!(source_files.len(), 1);
    assert_eq!(source_files[0]["discoveryOrder"], json!(0));
    assert_eq!(
        source_files[0]["configFileKind"],
        json!(".witcode/config.json")
    );
    assert_eq!(source_files[0]["explicitProjectConfig"], json!(false));
    assert_eq!(source_files[0]["editable"], json!(true));
    assert_eq!(source_files[0]["hooksRoot"]["enabled"], json!(true));
    assert_eq!(source_files[0]["hooksRoot"]["timeoutMs"], json!(5000));
    assert_eq!(source_files[0]["hooksRoot"]["maxOutputBytes"], json!(4096));
    assert_eq!(
        norm(source_files[0]["baseDir"].as_str().unwrap()),
        norm(&workspace.to_string_lossy())
    );
    let entry = snapshot_entry(snapshot, "workspace-hook-0-PreToolUse-0-0");
    assert_eq!(entry["event"], json!("PreToolUse"));
    assert_eq!(entry["matcherIndex"], json!(0));
    assert_eq!(entry["hookIndex"], json!(0));
    assert_eq!(entry["sourceFileIndex"], json!(0));
    assert_eq!(entry["sourceRelativePath"], json!(".witcode/config.json"));
    assert_eq!(entry["matcher"], json!("Bash"));
    assert_eq!(entry["type"], json!("process"));
    assert_eq!(entry["resolvedTimeoutMs"], json!(2000));
    assert_eq!(entry["resolvedMaxOutputBytes"], json!(4096));
    assert_eq!(entry["statusMessage"], json!("Checking"));
    assert_eq!(entry["sourceRootEnabled"], json!(true));
    assert_eq!(entry["declarationEnabled"], json!(true));
    assert_eq!(entry["runtimeHooksEnabled"], json!(true));
    assert_eq!(entry["configuredEnabled"], json!(true));
    assert_eq!(entry["editable"], json!(true));
    assert_eq!(entry["declarationDigestAlgorithm"], json!("sha256"));
    let script_entry = &entry["scriptEntry"];
    assert_eq!(script_entry["path"], json!("scripts/check.js"));
    assert_eq!(script_entry["state"]["kind"], json!("file"));
    let script_content = std::fs::read(workspace.join("scripts").join("check.js")).unwrap();
    assert_eq!(
        script_entry["state"]["sha256"],
        json!(sha256_hex(&script_content))
    );
    assert_eq!(
        first["workspaceHook"]["bundleDigest"],
        snapshot["bundleDigest"]
    );
    assert_eq!(
        first["workspaceHook"]["hookDeclarationDigest"],
        entry["hookDeclarationDigest"]
    );

    // scope: "user" reads only user-level sources and omits project snapshot.
    let user_only = channel
        .call(
            "loadHooks",
            args(vec![json!({
                "workspacePath": workspace.to_string_lossy(),
                "scope": "user"
            })]),
        )
        .await
        .expect("user loadHooks should succeed");
    let user_only = to_json(&user_only);
    assert_eq!(user_only["hooksEnabled"], json!(true));
    assert!(user_only.get("workspaceHookSnapshot").is_none());
    assert!(user_only.get("trustStoreCorrupt").is_none());
    let user_only_hooks = user_only["hooks"].as_array().unwrap();
    assert_eq!(user_only_hooks.len(), 2, "user only: {user_only}");
    assert!(user_only_hooks
        .iter()
        .all(|hook| hook["location"]["scope"] == json!("user")));

    // Malformed project config is ignored without failing the load.
    let bad_workspace = root.join("bad-workspace");
    write_text(
        &bad_workspace.join(".witcode").join("config.json"),
        "{ not json",
    );
    let bad_loaded = call_json(
        &channel,
        "loadHooks",
        json!({ "workspacePath": bad_workspace.to_string_lossy() }),
    )
    .await;
    assert!(bad_loaded.get("workspaceHookSnapshot").is_none());
    assert!(bad_loaded["hooks"]
        .as_array()
        .unwrap()
        .iter()
        .all(|hook| hook["location"]["scope"] != json!("project")));

    // Invalid hooks schema (unknown keys, bad values) is also skipped.
    write_text(
        &bad_workspace.join(".witcode").join("config.json"),
        &serde_json::to_string(&json!({
            "hooks": {
                "enabled": "yes",
                "events": { "PreToolUse": [{ "matcher": "x", "hooks": [] }] }
            }
        }))
        .unwrap(),
    );
    let bad_schema_loaded = call_json(
        &channel,
        "loadHooks",
        json!({ "workspacePath": bad_workspace.to_string_lossy() }),
    )
    .await;
    assert!(bad_schema_loaded.get("workspaceHookSnapshot").is_none());

    // Unknown method / event.
    let unknown = channel
        .call("unknownMethod", args(vec![]))
        .await
        .expect_err("unknown method must fail");
    assert_eq!(error_message(&unknown), "Method not found: unknownMethod");
    let mut subscription = channel
        .listen("onHooksChanged", args(vec![]))
        .await
        .expect("listen enqueues");
    assert!(subscription.recv().await.is_none());
    let event_error = ServerChannel::<String>::listen(
        service.as_ref(),
        Arc::new("ctx".to_owned()),
        "onHooksChanged",
        Value::Undefined,
        Arc::new(|_| {}),
    )
    .err()
    .expect("unknown event errors");
    assert_eq!(
        error_message(&event_error),
        "Event not found: onHooksChanged"
    );
}

#[tokio::test]
async fn hooks_snapshot_script_digest_discovery_save_and_validation() {
    let dir = TempDir::new("hooks-snapshot");
    let root = dir.path();

    // Project config discovery walks ancestors up to the .git worktree root.
    let repo = root.join("repo");
    std::fs::create_dir_all(repo.join(".git")).unwrap();
    let workspace = repo.join("packages").join("app");
    std::fs::create_dir_all(&workspace).unwrap();
    let script_path = workspace.join("scripts").join("check.js");
    write_text(&script_path, "console.log('one');\n");
    write_text(
        &repo.join("witcode.json"),
        &serde_json::to_string(&json!({
            "hooks": {
                "enabled": false,
                "timeoutMs": 1000,
                "events": {
                    "Stop": [{ "hooks": [{ "type": "command", "command": "echo root" }] }]
                }
            }
        }))
        .unwrap(),
    );
    write_text(
        &repo.join(".witcode").join("config.json"),
        &serde_json::to_string(&json!({
            "hooks": {
                "timeoutMs": 2000,
                "events": {
                    "Stop": [{ "hooks": [{ "type": "command", "command": "echo root-witcode" }] }]
                }
            }
        }))
        .unwrap(),
    );
    write_text(
        &workspace.join("witcode.json"),
        &serde_json::to_string(&json!({
            "hooks": {
                "maxOutputBytes": 3000,
                "events": {
                    "Stop": [{ "hooks": [{ "type": "command", "command": "echo app-json" }] }]
                }
            }
        }))
        .unwrap(),
    );
    let workspace_config_path = workspace.join(".witcode").join("config.json");
    write_text(
        &workspace_config_path,
        &serde_json::to_string(&json!({
            "mcp": { "keep": true },
            "hooks": {
                "enabled": true,
                "timeoutMs": 4000,
                "events": {
                    "PreToolUse": [
                        {
                            "matcher": "Bash",
                            "hooks": [
                                { "type": "process", "command": "node", "args": ["scripts/check.js"] }
                            ]
                        }
                    ],
                    "Stop": [{ "hooks": [{ "type": "command", "command": "echo app-witcode" }] }]
                }
            }
        }))
        .unwrap(),
    );

    let service = Arc::new(HooksService::with_base_dir(root));
    let harness = Harness::new(Duration::from_millis(200)).await;
    register_hooks_channel(&harness.server, Arc::clone(&service));
    let channel = harness.client.get_channel("hooks");

    let loaded = call_json(
        &channel,
        "loadHooks",
        json!({ "workspacePath": workspace.to_string_lossy() }),
    )
    .await;
    let snapshot = loaded["workspaceHookSnapshot"].clone();
    let sources = snapshot["sourceFiles"].as_array().unwrap();
    assert_eq!(sources.len(), 4, "sources: {snapshot}");
    let repo_prefix = format!("{}/", norm(&repo.to_string_lossy()).to_lowercase());
    let ws_prefix = format!("{}/", norm(&workspace.to_string_lossy()).to_lowercase());
    let source_names: Vec<String> = sources
        .iter()
        .map(|source| {
            let path = norm(source["canonicalPath"].as_str().unwrap()).to_lowercase();
            if let Some(rest) = path.strip_prefix(&ws_prefix) {
                format!("<ws>/{rest}")
            } else if let Some(rest) = path.strip_prefix(&repo_prefix) {
                format!("<repo>/{rest}")
            } else {
                path
            }
        })
        .collect();
    assert_eq!(
        source_names,
        vec![
            "<repo>/witcode.json".to_owned(),
            "<repo>/.witcode/config.json".to_owned(),
            "<ws>/witcode.json".to_owned(),
            "<ws>/.witcode/config.json".to_owned(),
        ]
    );
    assert_eq!(sources[0]["configFileKind"], json!("witcode.json"));
    assert_eq!(sources[0]["editable"], json!(false));
    assert_eq!(
        norm(sources[0]["baseDir"].as_str().unwrap()),
        norm(&repo.to_string_lossy())
    );
    assert_eq!(sources[1]["configFileKind"], json!(".witcode/config.json"));
    assert_eq!(sources[1]["editable"], json!(false));
    assert_eq!(
        norm(sources[1]["baseDir"].as_str().unwrap()),
        norm(&repo.to_string_lossy())
    );
    assert_eq!(sources[2]["configFileKind"], json!("witcode.json"));
    assert_eq!(sources[2]["editable"], json!(false));
    assert_eq!(sources[3]["configFileKind"], json!(".witcode/config.json"));
    assert_eq!(sources[3]["editable"], json!(true));
    assert_eq!(sources[3]["discoveryOrder"], json!(3));

    // Runtime root merges: enabled is sticky, later timeout/maxOutputBytes overwrite.
    let entries = snapshot["hooks"].as_array().unwrap();
    assert_eq!(entries.len(), 5, "entries: {snapshot}");
    let entry_sources: Vec<u64> = entries
        .iter()
        .map(|entry| entry["sourceFileIndex"].as_u64().unwrap())
        .collect();
    assert_eq!(entry_sources, vec![0, 1, 2, 3, 3]);
    assert_eq!(sources[0]["hooksRoot"]["timeoutMs"], json!(1000));
    assert_eq!(sources[1]["hooksRoot"]["timeoutMs"], json!(2000));
    assert_eq!(sources[2]["hooksRoot"]["maxOutputBytes"], json!(3000));
    assert_eq!(sources[3]["hooksRoot"]["enabled"], json!(true));
    assert_eq!(sources[3]["hooksRoot"]["timeoutMs"], json!(4000));
    // Source 0 has enabled false; the merged runtime root applies 4000/3000 to all entries.
    assert_eq!(entries[0]["event"], json!("Stop"));
    assert_eq!(entries[0]["resolvedTimeoutMs"], json!(4000));
    assert_eq!(entries[0]["resolvedMaxOutputBytes"], json!(3000));
    assert_eq!(entries[0]["sourceRootEnabled"], json!(false));
    assert_eq!(entries[0]["runtimeHooksEnabled"], json!(true));
    assert_eq!(entries[0]["configuredEnabled"], json!(false));
    assert_eq!(entries[0]["editable"], json!(false));
    // final merged root has timeout 4000 and maxOutputBytes 3000.
    let pre_tool = snapshot_entry(&snapshot, "workspace-hook-3-PreToolUse-0-0");
    assert_eq!(pre_tool["resolvedTimeoutMs"], json!(4000));
    assert_eq!(pre_tool["resolvedMaxOutputBytes"], json!(3000));
    assert_eq!(pre_tool["configuredEnabled"], json!(true));
    assert_eq!(pre_tool["scriptEntry"]["state"]["kind"], json!("file"));

    let first = hook_by_id(&loaded["hooks"], "workspace-hook-3-PreToolUse-0-0");
    assert!(
        first.get("timeout").is_none(),
        "hook timeout reflects raw declaration timeout, not root default: {first}"
    );
    assert_eq!(first["location"]["scope"], json!("project"));
    assert_eq!(
        hook_by_id(&loaded["hooks"], "workspace-hook-3-Stop-0-0")["editable"],
        json!(true)
    );
    assert_eq!(
        hook_by_id(&loaded["hooks"], "workspace-hook-0-Stop-0-0")["editable"],
        json!(false)
    );
    assert_eq!(loaded["hooksEnabled"], json!(true));

    let original_bundle = snapshot["bundleDigest"].as_str().unwrap().to_owned();
    let original_digest = pre_tool["hookDeclarationDigest"]
        .as_str()
        .unwrap()
        .to_owned();
    let original_script_sha = pre_tool["scriptEntry"]["state"]["sha256"]
        .as_str()
        .unwrap()
        .to_owned();

    // Changing script content changes both script state digest and bundle digest.
    write_text(&script_path, "console.log('two');\n");
    let reloaded = call_json(
        &channel,
        "loadHooks",
        json!({ "workspacePath": workspace.to_string_lossy() }),
    )
    .await;
    let new_snapshot = &reloaded["workspaceHookSnapshot"];
    assert_ne!(new_snapshot["bundleDigest"], json!(original_bundle));
    let new_entry = snapshot_entry(new_snapshot, "workspace-hook-3-PreToolUse-0-0");
    assert_ne!(new_entry["hookDeclarationDigest"], json!(original_digest));
    assert_ne!(
        new_entry["scriptEntry"]["state"]["sha256"],
        json!(original_script_sha)
    );
    assert_eq!(
        new_entry["scriptEntry"]["state"]["sha256"],
        json!(sha256_hex(b"console.log('two');\n"))
    );

    // Removing the script marks the hook blocked/untrusted with scriptUnavailable.
    std::fs::remove_file(&script_path).unwrap();
    let missing = call_json(
        &channel,
        "loadHooks",
        json!({ "workspacePath": workspace.to_string_lossy() }),
    )
    .await;
    let missing_snapshot = &missing["workspaceHookSnapshot"];
    let missing_entry = snapshot_entry(missing_snapshot, "workspace-hook-3-PreToolUse-0-0");
    assert_eq!(
        missing_entry["scriptEntry"]["state"]["kind"],
        json!("missing")
    );
    let missing_hook = hook_by_id(&missing["hooks"], "workspace-hook-3-PreToolUse-0-0");
    assert_eq!(
        missing_hook["workspaceHook"]["trustState"],
        json!("blocked_untrusted")
    );
    assert_eq!(
        missing_hook["workspaceHook"]["scriptUnavailable"],
        json!(true)
    );
    // Command hooks without an identifiable script entry remain trustable by declaration.
    let stop_hook = hook_by_id(&missing["hooks"], "workspace-hook-3-Stop-0-0");
    assert_eq!(
        stop_hook["workspaceHook"]["trustState"],
        json!("pending_trust")
    );
    assert_eq!(stop_hook["workspaceHook"]["scriptUnbound"], json!(true));

    // saveHooks: user + project hooks, filtering, root-enabled calculation, custom fields.
    let save_workspace = root.join("save-workspace");
    std::fs::create_dir_all(&save_workspace).unwrap();
    let save_config_path = save_workspace.join(".witcode").join("config.json");
    write_text(
        &save_config_path,
        &serde_json::to_string(&json!({
            "mcp": { "keep": true },
            "hooks": { "enabled": false }
        }))
        .unwrap(),
    );
    let user_config_path = root.join(".witcode").join("cli").join("config.json");
    write_text(
        &user_config_path,
        &serde_json::to_string(&json!({
            "plugins": { "enabled": true },
            "hooks": { "enabled": false, "events": { "Stop": [] } }
        }))
        .unwrap(),
    );
    let user_hook = json!({
        "id": "user-hook-1",
        "event": "UserPromptSubmit",
        "type": "process",
        "command": "node",
        "args": ["u.js"],
        "statusMessage": "User hook",
        "timeout": 1.5,
        "enabled": true,
        "editable": true,
        "custom": { "customKey": "customVal" },
        "location": {
            "source": "witcode",
            "scope": "user",
            "directoryPath": norm(&root.join(".witcode").join("cli").to_string_lossy())
        }
    });
    let user_disabled_filtered = json!({
        "id": "user-hook-filtered",
        "event": "Stop",
        "type": "command",
        "command": "echo filtered",
        "enabled": true,
        "editable": false,
        "location": { "source": "witcode", "scope": "user", "directoryPath": "/x" }
    });
    let user_claude_filtered = json!({
        "id": "user-hook-claude",
        "event": "Stop",
        "type": "command",
        "command": "echo claude",
        "enabled": true,
        "editable": true,
        "location": { "source": "claude", "scope": "user", "directoryPath": "/x" }
    });
    let project_toggled_on = json!({
        "id": "project-hook-a",
        "event": "PreToolUse",
        "matcher": "Bash",
        "type": "command",
        "command": "echo a",
        "enabled": true,
        "editable": true,
        "location": {
            "source": "witcode",
            "scope": "project",
            "directoryPath": norm(&save_workspace.join(".witcode").to_string_lossy()),
            "projectPath": norm(&save_workspace.to_string_lossy())
        },
        "configuredState": {
            "sourceRootEnabled": false,
            "declarationEnabled": false,
            "runtimeHooksEnabled": false,
            "configuredEnabled": false,
            "sourcePath": norm(&save_config_path.to_string_lossy())
        }
    });
    let project_declaration_off = json!({
        "id": "project-hook-b",
        "event": "PreToolUse",
        "type": "process",
        "command": "node",
        "args": ["b.js"],
        "enabled": false,
        "editable": true,
        "custom": { "keep": "yes" },
        "location": {
            "source": "witcode",
            "scope": "project",
            "directoryPath": norm(&save_workspace.join(".witcode").to_string_lossy()),
            "projectPath": norm(&save_workspace.to_string_lossy())
        },
        "configuredState": {
            "sourceRootEnabled": true,
            "declarationEnabled": true,
            "runtimeHooksEnabled": true,
            "configuredEnabled": true,
            "sourcePath": norm(&save_config_path.to_string_lossy())
        }
    });
    let project_stale_source = json!({
        "id": "project-hook-stale",
        "event": "Stop",
        "type": "command",
        "command": "echo stale",
        "enabled": true,
        "editable": true,
        "location": { "source": "witcode", "scope": "project", "directoryPath": "/x", "projectPath": "/x" },
        "configuredState": {
            "sourceRootEnabled": true,
            "declarationEnabled": true,
            "runtimeHooksEnabled": true,
            "configuredEnabled": true,
            "sourcePath": norm(&save_workspace.join("other").join("config.json").to_string_lossy())
        }
    });
    let project_readonly = json!({
        "id": "project-hook-readonly",
        "event": "Stop",
        "type": "command",
        "command": "echo readonly",
        "enabled": true,
        "editable": false,
        "location": { "source": "witcode", "scope": "project", "directoryPath": "/x", "projectPath": "/x" }
    });
    call_void(
        &channel,
        "saveHooks",
        json!({
            "workspacePath": save_workspace.to_string_lossy(),
            "hooks": [
                user_hook,
                user_disabled_filtered,
                user_claude_filtered,
                project_toggled_on,
                project_declaration_off,
                project_stale_source,
                project_readonly
            ]
        }),
    )
    .await;

    let user_config = read_json(&user_config_path);
    assert_eq!(user_config["plugins"]["enabled"], json!(true));
    assert_eq!(user_config["hooks"]["enabled"], json!(true));
    assert!(user_config["hooks"]["events"].get("Stop").is_none());
    let user_events = user_config["hooks"]["events"].as_object().unwrap();
    assert_eq!(user_events.len(), 1);
    let user_matchers = user_config["hooks"]["events"]["UserPromptSubmit"]
        .as_array()
        .unwrap();
    assert_eq!(user_matchers.len(), 1);
    assert!(user_matchers[0].get("matcher").is_none());
    let user_written = &user_matchers[0]["hooks"][0];
    assert_eq!(user_written["type"], json!("process"));
    assert_eq!(user_written["command"], json!("node"));
    assert_eq!(user_written["args"], json!(["u.js"]));
    assert_eq!(user_written["enabled"], json!(true));
    assert_eq!(user_written["statusMessage"], json!("User hook"));
    assert_eq!(user_written["timeoutMs"], json!(1500));
    assert_eq!(user_written["customKey"], json!("customVal"));
    assert!(
        !user_config["hooks"]["events"]
            .to_string()
            .contains("filtered"),
        "readonly hooks must not be written: {user_config}"
    );
    assert!(!user_config["hooks"]["events"]
        .to_string()
        .contains("claude"));

    let project_config = read_json(&save_config_path);
    assert_eq!(project_config["mcp"]["keep"], json!(true));
    assert_eq!(project_config["hooks"]["enabled"], json!(true));
    let project_events = project_config["hooks"]["events"].as_object().unwrap();
    assert_eq!(project_events.len(), 1);
    let pre_matchers = project_config["hooks"]["events"]["PreToolUse"]
        .as_array()
        .unwrap();
    assert_eq!(pre_matchers.len(), 2, "project config: {project_config}");
    let bash_matcher = pre_matchers
        .iter()
        .find(|matcher| matcher["matcher"] == json!("Bash"))
        .expect("matcher with Bash");
    assert_eq!(bash_matcher["hooks"][0]["command"], json!("echo a"));
    assert_eq!(bash_matcher["hooks"][0]["enabled"], json!(true));
    let no_matcher = pre_matchers
        .iter()
        .find(|matcher| matcher.get("matcher").is_none())
        .expect("matcher without matcher");
    assert_eq!(no_matcher["hooks"][0]["command"], json!("node"));
    assert_eq!(no_matcher["hooks"][0]["args"], json!(["b.js"]));
    assert_eq!(no_matcher["hooks"][0]["enabled"], json!(false));
    assert_eq!(no_matcher["hooks"][0]["keep"], json!("yes"));
    let project_text = project_config.to_string();
    assert!(!project_text.contains("stale"));
    assert!(!project_text.contains("readonly"));

    // scope: "user" leaves the project config untouched.
    let before_project_text = std::fs::read_to_string(&save_config_path).unwrap();
    let scope_user_hook = json!({
        "id": "user-hook-2",
        "event": "Stop",
        "type": "command",
        "command": "echo scope user",
        "enabled": true,
        "editable": true,
        "location": { "source": "witcode", "scope": "user", "directoryPath": "/x" }
    });
    let project_ignored_for_scope = json!({
        "id": "project-hook-scope",
        "event": "Stop",
        "type": "command",
        "command": "echo should not write",
        "enabled": true,
        "editable": true,
        "location": { "source": "witcode", "scope": "project", "directoryPath": "/x", "projectPath": "/x" },
        "configuredState": {
            "sourceRootEnabled": true,
            "declarationEnabled": true,
            "runtimeHooksEnabled": true,
            "configuredEnabled": true,
            "sourcePath": norm(&save_config_path.to_string_lossy())
        }
    });
    call_void(
        &channel,
        "saveHooks",
        json!({
            "workspacePath": save_workspace.to_string_lossy(),
            "scope": "user",
            "hooks": [scope_user_hook, project_ignored_for_scope]
        }),
    )
    .await;
    let user_config = read_json(&user_config_path);
    assert_eq!(
        user_config["hooks"]["events"]["Stop"][0]["hooks"][0]["command"],
        json!("echo scope user")
    );
    assert!(user_config["hooks"]["events"]
        .get("UserPromptSubmit")
        .is_none());
    assert_eq!(
        std::fs::read_to_string(&save_config_path).unwrap(),
        before_project_text
    );

    // Corrupt config file must fail saveHooks without being overwritten.
    let corrupt_workspace = root.join("corrupt-workspace");
    let corrupt_path = corrupt_workspace.join(".witcode").join("config.json");
    write_text(&corrupt_path, "{ broken json");
    let corrupt_error = channel
        .call(
            "saveHooks",
            args(vec![json!({
                "workspacePath": corrupt_workspace.to_string_lossy(),
                "hooks": [{
                    "id": "hook-1",
                    "event": "Stop",
                    "type": "command",
                    "command": "echo x",
                    "enabled": true,
                    "editable": true,
                    "location": { "source": "witcode", "scope": "project", "directoryPath": "/x", "projectPath": "/x" },
                    "configuredState": {
                        "sourceRootEnabled": true,
                        "declarationEnabled": true,
                        "runtimeHooksEnabled": true,
                        "configuredEnabled": true,
                        "sourcePath": norm(&corrupt_path.to_string_lossy())
                    }
                }]
            })]),
        )
        .await
        .expect_err("corrupt project config must fail saveHooks");
    assert!(!error_message(&corrupt_error).is_empty());
    assert_eq!(
        std::fs::read_to_string(&corrupt_path).unwrap(),
        "{ broken json"
    );
}

#[tokio::test]
async fn hooks_grant_trust_store_corruption_and_remote_identity() {
    let dir = TempDir::new("hooks-trust");
    let root = dir.path();
    let workspace = root.join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let script_path = workspace.join("scripts").join("check.js");
    write_text(&script_path, "console.log('trust');\n");
    let config_path = workspace.join(".witcode").join("config.json");
    write_text(
        &config_path,
        &serde_json::to_string(&json!({
            "hooks": {
                "enabled": true,
                "events": {
                    "PreToolUse": [
                        {
                            "matcher": "Bash",
                            "hooks": [
                                { "type": "process", "command": "node", "args": ["scripts/check.js"] },
                                { "type": "command", "command": "echo trusted" }
                            ]
                        }
                    ]
                }
            }
        }))
        .unwrap(),
    );

    let service = Arc::new(HooksService::with_base_dir(root));
    let harness = Harness::new(Duration::from_millis(200)).await;
    register_hooks_channel(&harness.server, Arc::clone(&service));
    let channel = harness.client.get_channel("hooks");

    let loaded = call_json(
        &channel,
        "loadHooks",
        json!({ "workspacePath": workspace.to_string_lossy() }),
    )
    .await;
    let snapshot = loaded["workspaceHookSnapshot"].clone();
    let bundle_digest = snapshot["bundleDigest"].as_str().unwrap().to_owned();
    let script_entry = snapshot_entry(&snapshot, "workspace-hook-0-PreToolUse-0-0");
    let command_entry = snapshot_entry(&snapshot, "workspace-hook-0-PreToolUse-0-1");
    let script_digest = script_entry["hookDeclarationDigest"]
        .as_str()
        .unwrap()
        .to_owned();
    let command_digest = command_entry["hookDeclarationDigest"]
        .as_str()
        .unwrap()
        .to_owned();

    // Granting with mismatched digests returns structured refusal reasons.
    let bad_bundle = call_json(
        &channel,
        "grantWorkspaceHookTrust",
        json!({
            "workspacePath": workspace.to_string_lossy(),
            "bundleDigest": "0".repeat(64),
            "hookDeclarationDigest": script_digest
        }),
    )
    .await;
    assert_eq!(
        bad_bundle,
        json!({ "accepted": false, "reasonCode": "workspace_hooks_bundle_changed" })
    );
    let bad_entry = call_json(
        &channel,
        "grantWorkspaceHookTrust",
        json!({
            "workspacePath": workspace.to_string_lossy(),
            "bundleDigest": bundle_digest,
            "hookDeclarationDigest": "f".repeat(64)
        }),
    )
    .await;
    assert_eq!(
        bad_entry,
        json!({ "accepted": false, "reasonCode": "workspace_hooks_snapshot_mismatch" })
    );

    // Successful grant writes the trust store record.
    let granted = call_json(
        &channel,
        "grantWorkspaceHookTrust",
        json!({
            "workspacePath": workspace.to_string_lossy(),
            "bundleDigest": bundle_digest,
            "hookDeclarationDigest": script_digest
        }),
    )
    .await;
    assert_eq!(granted, json!({ "accepted": true }));
    let trust_store_path = root
        .join(".witcode")
        .join("security")
        .join("workspace-hook-trust-v1.json");
    let store = read_json(&trust_store_path);
    assert_eq!(store["schemaVersion"], json!(1));
    let records = store["records"].as_array().unwrap();
    assert_eq!(records.len(), 1);
    let record = &records[0];
    assert_eq!(
        norm(record["workspaceIdentity"].as_str().unwrap()),
        norm(&workspace.to_string_lossy())
    );
    assert_eq!(record["hookDeclarationDigest"], json!(script_digest));
    assert_eq!(record["digestAlgorithm"], json!("sha256"));
    assert_eq!(record["decision"], json!("trusted"));
    let granted_at = record["grantedAt"].as_str().unwrap();
    assert!(granted_at.ends_with('Z') && granted_at.contains('T'));
    assert_eq!(record["bundleDigestAtGrant"], json!(bundle_digest));
    assert_eq!(record["eventAtGrant"], json!("PreToolUse"));
    assert_eq!(record["displayCommandAtGrant"], json!("node"));
    assert_eq!(record["sourcePathAtGrant"], json!(".witcode/config.json"));
    assert_eq!(record["sourceDiscoveryOrderAtGrant"], json!(0));
    assert_eq!(record["matcherAtGrant"], json!("Bash"));
    assert_eq!(record["matcherIndexAtGrant"], json!(0));
    assert_eq!(record["hookIndexAtGrant"], json!(0));
    assert_eq!(
        record["appVersionAtGrant"],
        json!(env!("CARGO_PKG_VERSION"))
    );

    let loaded = call_json(
        &channel,
        "loadHooks",
        json!({ "workspacePath": workspace.to_string_lossy() }),
    )
    .await;
    let script_hook = hook_by_id(&loaded["hooks"], "workspace-hook-0-PreToolUse-0-0");
    assert_eq!(
        script_hook["workspaceHook"]["trustState"],
        json!("trusted_persistent")
    );
    let command_hook = hook_by_id(&loaded["hooks"], "workspace-hook-0-PreToolUse-0-1");
    assert_eq!(
        command_hook["workspaceHook"]["trustState"],
        json!("pending_trust")
    );
    assert_eq!(command_hook["workspaceHook"]["scriptUnbound"], json!(true));

    // Granting the second declaration appends without dropping the first record.
    let second_grant = call_json(
        &channel,
        "grantWorkspaceHookTrust",
        json!({
            "workspacePath": workspace.to_string_lossy(),
            "bundleDigest": bundle_digest,
            "hookDeclarationDigest": command_digest
        }),
    )
    .await;
    assert_eq!(second_grant, json!({ "accepted": true }));
    let store = read_json(&trust_store_path);
    assert_eq!(store["records"].as_array().unwrap().len(), 2);
    assert!(store["records"]
        .as_array()
        .unwrap()
        .iter()
        .any(|record| record["hookDeclarationDigest"] == json!(script_digest)));
    assert!(store["records"]
        .as_array()
        .unwrap()
        .iter()
        .any(|record| record["hookDeclarationDigest"] == json!(command_digest)));

    // Missing script cannot be granted.
    std::fs::remove_file(&script_path).unwrap();
    let missing_loaded = call_json(
        &channel,
        "loadHooks",
        json!({ "workspacePath": workspace.to_string_lossy() }),
    )
    .await;
    let missing_snapshot = &missing_loaded["workspaceHookSnapshot"];
    let missing_entry = snapshot_entry(missing_snapshot, "workspace-hook-0-PreToolUse-0-0");
    let missing_grant = call_json(
        &channel,
        "grantWorkspaceHookTrust",
        json!({
            "workspacePath": workspace.to_string_lossy(),
            "bundleDigest": missing_snapshot["bundleDigest"],
            "hookDeclarationDigest": missing_entry["hookDeclarationDigest"]
        }),
    )
    .await;
    assert_eq!(
        missing_grant,
        json!({ "accepted": false, "reasonCode": "workspace_hook_script_unavailable" })
    );

    // Corrupt trust store fails closed on load and grant.
    for corrupt_content in [
        "{ not json".to_owned(),
        serde_json::to_string(&json!({
            "schemaVersion": 1,
            "records": [{ "workspaceIdentity": "x" }]
        }))
        .unwrap(),
        serde_json::to_string(&json!({
            "schemaVersion": 1,
            "records": [{
                "workspaceIdentity": "x",
                "hookDeclarationDigest": "a".repeat(64),
                "digestAlgorithm": "sha256",
                "decision": "trusted",
                "grantedAt": "2026-01-01T00:00:00.000Z",
                "eventAtGrant": "Stop",
                "displayCommandAtGrant": "echo",
                "sourcePathAtGrant": ".witcode/config.json",
                "unknownField": true
            }]
        }))
        .unwrap(),
    ] {
        write_text(&trust_store_path, &corrupt_content);
        let loaded = call_json(
            &channel,
            "loadHooks",
            json!({ "workspacePath": workspace.to_string_lossy() }),
        )
        .await;
        assert_eq!(loaded["trustStoreCorrupt"], json!(true));
        let refused = call_json(
            &channel,
            "grantWorkspaceHookTrust",
            json!({
                "workspacePath": workspace.to_string_lossy(),
                "bundleDigest": missing_snapshot["bundleDigest"],
                "hookDeclarationDigest": missing_entry["hookDeclarationDigest"]
            }),
        )
        .await;
        assert_eq!(
            refused,
            json!({ "accepted": false, "reasonCode": "workspace_hooks_trust_store_corrupt" })
        );
    }

    // Unreadable project config reports config_unreadable.
    std::fs::remove_file(&trust_store_path).unwrap();
    let bad_workspace = root.join("bad-config");
    write_text(&bad_workspace.join(".witcode").join("config.json"), "{ bad");
    let unreadable = call_json(
        &channel,
        "grantWorkspaceHookTrust",
        json!({
            "workspacePath": bad_workspace.to_string_lossy(),
            "bundleDigest": bundle_digest,
            "hookDeclarationDigest": script_digest
        }),
    )
    .await;
    assert_eq!(
        unreadable,
        json!({ "accepted": false, "reasonCode": "workspace_hooks_config_unreadable" })
    );

    // Remote workspace identity keeps its host namespace and uses the execution path.
    let _ = std::fs::remove_file(&trust_store_path);
    write_text(&script_path, "console.log('trust');\n");
    let loaded = call_json(
        &channel,
        "loadHooks",
        json!({ "workspacePath": workspace.to_string_lossy() }),
    )
    .await;
    let snapshot = loaded["workspaceHookSnapshot"].clone();
    let entry = snapshot_entry(&snapshot, "workspace-hook-0-PreToolUse-0-0");
    let remote_identity = "remote:ssh:Host:22:alice:/remote/ws";
    let remote_grant = call_json(
        &channel,
        "grantWorkspaceHookTrust",
        json!({
            "workspacePath": workspace.to_string_lossy(),
            "workspaceIdentity": remote_identity,
            "bundleDigest": snapshot["bundleDigest"],
            "hookDeclarationDigest": entry["hookDeclarationDigest"]
        }),
    )
    .await;
    assert_eq!(remote_grant, json!({ "accepted": true }));
    let store = read_json(&trust_store_path);
    let stored_identity = store["records"][0]["workspaceIdentity"]
        .as_str()
        .unwrap()
        .to_owned();
    let resolved_workspace = witcode_assets::resolve_path(&workspace);
    let workspace_slashes = resolved_workspace.to_string_lossy().replace('\\', "/");
    let collapsed = {
        let mut out = String::new();
        for ch in workspace_slashes.chars() {
            if ch == '/' && out.ends_with('/') {
                continue;
            }
            out.push(ch);
        }
        out
    };
    let normalized_path = format!("/{}", collapsed.trim_matches('/'));
    assert_eq!(
        stored_identity,
        format!("remote:ssh:Host:22:alice:{normalized_path}")
    );
    let remote_loaded = call_json(
        &channel,
        "loadHooks",
        json!({
            "workspacePath": workspace.to_string_lossy(),
            "workspaceIdentity": remote_identity
        }),
    )
    .await;
    assert_eq!(
        hook_by_id(&remote_loaded["hooks"], "workspace-hook-0-PreToolUse-0-0")["workspaceHook"]
            ["trustState"],
        json!("trusted_persistent")
    );
    // Malformed remote identities are preserved verbatim and never fall into local namespace.
    let malformed_identity = "remote:ssh:broken";
    let malformed_grant = call_json(
        &channel,
        "grantWorkspaceHookTrust",
        json!({
            "workspacePath": workspace.to_string_lossy(),
            "workspaceIdentity": malformed_identity,
            "bundleDigest": snapshot["bundleDigest"],
            "hookDeclarationDigest": entry["hookDeclarationDigest"]
        }),
    )
    .await;
    assert_eq!(malformed_grant, json!({ "accepted": true }));
    let store = read_json(&trust_store_path);
    assert!(store["records"]
        .as_array()
        .unwrap()
        .iter()
        .any(|record| record["workspaceIdentity"] == json!(malformed_identity)));
}
