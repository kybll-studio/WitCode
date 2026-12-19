mod common;

use std::sync::Arc;
use std::time::Duration;

use common::*;
use serde_json::{json, Value as Json};
use witcode_assets::{register_commands_channel, CommandsService};
use witcode_rpc::Value;

#[tokio::test]
async fn commands_dispatch_list_write_update_delete_toggle_and_unknowns() {
    let dir = TempDir::new("commands");
    let root = dir.path();
    let workspace = root.join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let service = Arc::new(CommandsService::with_base_dir(root));
    let harness = Harness::new(Duration::from_millis(200)).await;
    register_commands_channel(&harness.server, Arc::clone(&service));
    let channel = harness.client.get_channel("commands");

    // Empty list with explicit params.
    let empty = call_json(&channel, "list", json!({})).await;
    assert_eq!(empty["commands"], json!([]));
    assert_eq!(empty["userCommands"], json!([]));
    assert_eq!(empty["pluginCommands"], json!([]));
    assert_eq!(empty["capability"]["userScopeAvailable"], json!(true));

    // getPrimaryUserCommandsDirectory creates and returns the user directory.
    let primary = call_json(&channel, "getPrimaryUserCommandsDirectory", json!({})).await;
    let user_commands_dir = root.join(".witcode").join("commands");
    assert_eq!(
        normalized(primary["path"].as_str().unwrap()),
        normalized(&user_commands_dir.to_string_lossy())
    );
    assert!(user_commands_dir.is_dir());

    // writeCommandFile: persists Markdown with frontmatter.
    let written = call_json(
        &channel,
        "writeCommandFile",
        json!({
            "config": {
                "name": "hello",
                "prompt": "Say hello to $1",
                "description": "Greets someone",
                "argumentHint": "[name]"
            },
            "storageLevel": "user"
        }),
    )
    .await;
    let hello_path = user_commands_dir.join("hello.md");
    let content = std::fs::read_to_string(&hello_path).expect("command file written");
    assert_eq!(
        content,
        "---\ndescription: Greets someone\nargument-hint: [name]\n---\n\nSay hello to $1"
    );
    assert_eq!(
        written["command"]["name"],
        json!("/hello"),
        "written command: {written}"
    );
    assert_eq!(written["command"]["enabled"], json!(true));
    assert_eq!(written["command"]["scope"], json!("global"));
    assert_eq!(written["command"]["source"], json!("user"));
    assert_eq!(written["command"]["location"]["source"], json!("witcode"));
    assert_eq!(written["command"]["location"]["scope"], json!("user"));
    assert_eq!(
        written["command"]["id"],
        json!("witcodeAgent:witcode:global:/hello")
    );

    // Duplicate write is rejected without clobbering.
    let duplicate = channel
        .call(
            "writeCommandFile",
            args(vec![json!({
                "config": { "name": "hello", "prompt": "other" }
            })]),
        )
        .await
        .expect_err("duplicate write must fail");
    assert!(
        error_message(&duplicate).contains("already exists"),
        "unexpected error: {duplicate}"
    );
    assert!(std::fs::read_to_string(&hello_path)
        .unwrap()
        .contains("Say hello to $1"));

    // list reflects the written command and its parsed description/hint.
    let listed = call_json(&channel, "list", json!({})).await;
    let user_commands = listed["userCommands"].as_array().unwrap();
    assert_eq!(user_commands.len(), 1, "listed: {listed}");
    assert_eq!(user_commands[0]["name"], json!("/hello"));
    assert_eq!(user_commands[0]["description"], json!("Greets someone"));
    assert_eq!(user_commands[0]["argumentHint"], json!("[name]"));
    assert_eq!(user_commands[0]["prompt"], json!("Say hello to $1"));
    assert_eq!(user_commands[0]["enabled"], json!(true));

    // Project-scope write + precedence ordering (project before global).
    call_json(
        &channel,
        "writeCommandFile",
        json!({
            "config": { "name": "project-only", "prompt": "Workspace prompt" },
            "storageLevel": "project",
            "workspacePath": workspace.to_string_lossy()
        }),
    )
    .await;
    let project_path = workspace
        .join(".witcode")
        .join("commands")
        .join("project-only.md");
    assert!(project_path.is_file());
    let listed = call_json(
        &channel,
        "list",
        json!({ "workspacePath": workspace.to_string_lossy() }),
    )
    .await;
    let names: Vec<&str> = listed["userCommands"]
        .as_array()
        .unwrap()
        .iter()
        .map(|command| command["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, vec!["/project-only", "/hello"]);
    assert_eq!(listed["userCommands"][0]["scope"], json!("project"));
    assert_eq!(listed["userCommands"][1]["scope"], json!("global"));

    // .agents/commands fallback is only consulted when .witcode/commands found nothing.
    let agents_dir = root.join(".agents").join("commands");
    write_text(&agents_dir.join("legacy.md"), "Legacy body");
    let listed = call_json(&channel, "list", json!({})).await;
    let names: Vec<&str> = listed["userCommands"]
        .as_array()
        .unwrap()
        .iter()
        .map(|command| command["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, vec!["/hello"], "witcode root wins over agents root");
    assert_eq!(
        listed["userCommands"][0]["location"]["source"],
        json!("witcode")
    );

    // updateCommandFile preserves unknown frontmatter keys.
    write_text(
        &hello_path,
        "---\nmodel: dontAsk\ndescription: old\n  continued\nargument-hint: old\n---\nold body",
    );
    let updated = call_json(
        &channel,
        "updateCommandFile",
        json!({
            "config": {
                "name": "hello",
                "prompt": "Updated prompt",
                "description": "New description",
                "argumentHint": "[who]"
            },
            "oldFilePath": hello_path.to_string_lossy()
        }),
    )
    .await;
    assert_eq!(updated["command"]["prompt"], json!("Updated prompt"));
    assert_eq!(
        std::fs::read_to_string(&hello_path).unwrap(),
        "---\nmodel: dontAsk\ndescription: New description\nargument-hint: [who]\n---\n\nUpdated prompt"
    );

    // Rename via updateCommandFile: moves the file and preserves enabled override.
    call_json(
        &channel,
        "setCommandEnabled",
        json!({ "filePath": hello_path.to_string_lossy(), "enabled": false }),
    )
    .await;
    let cli_config_path = root.join(".witcode").join("cli").join("config.json");
    let config = read_json(&cli_config_path);
    assert_eq!(
        config["command"][hello_path.to_string_lossy().as_ref()]["enable"],
        json!(false)
    );
    let renamed = call_json(
        &channel,
        "updateCommandFile",
        json!({
            "config": { "name": "hello-renamed", "prompt": "Renamed prompt" },
            "oldFilePath": hello_path.to_string_lossy()
        }),
    )
    .await;
    assert_eq!(renamed["command"]["name"], json!("/hello-renamed"));
    assert_eq!(renamed["command"]["enabled"], json!(false));
    assert!(!hello_path.exists());
    let renamed_path = user_commands_dir.join("hello-renamed.md");
    assert!(renamed_path.is_file());
    let config = read_json(&cli_config_path);
    assert!(config["command"]
        .get(hello_path.to_string_lossy().as_ref())
        .is_none());
    assert_eq!(
        config["command"][renamed_path.to_string_lossy().as_ref()]["enable"],
        json!(false)
    );

    // setCommandEnabled(true) removes the override and then drops the empty `command` field.
    call_json(
        &channel,
        "setCommandEnabled",
        json!({ "filePath": renamed_path.to_string_lossy(), "enabled": true }),
    )
    .await;
    let config = read_json(&cli_config_path);
    assert!(config.get("command").is_none(), "config: {config}");

    // deleteCommandFile rejects path escapes.
    let outside = root.join("outside.md");
    write_text(&outside, "keep me");
    for bad_path in [
        outside.to_string_lossy().into_owned(),
        format!(
            "{}/../outside.md",
            user_commands_dir.to_string_lossy().replace('\\', "/")
        ),
        "../outside.md".to_owned(),
    ] {
        let error = channel
            .call(
                "deleteCommandFile",
                args(vec![json!({ "filePath": bad_path })]),
            )
            .await
            .expect_err("path escape must be rejected");
        assert!(
            !error_message(&error).is_empty(),
            "escape error must carry a message"
        );
    }
    assert!(outside.is_file(), "outside file must not be deleted");

    // deleteCommandFile removes an allowed command file and clears its override.
    call_json(
        &channel,
        "setCommandEnabled",
        json!({ "filePath": renamed_path.to_string_lossy(), "enabled": false }),
    )
    .await;
    call_void(
        &channel,
        "deleteCommandFile",
        json!({ "filePath": renamed_path.to_string_lossy() }),
    )
    .await;
    assert!(!renamed_path.exists());
    let config = read_json(&cli_config_path);
    assert!(config.get("command").is_none());

    // Unknown method / event error messages.
    let unknown = channel
        .call("unknownMethod", args(vec![]))
        .await
        .expect_err("unknown method must fail");
    assert_eq!(error_message(&unknown), "Method not found: unknownMethod");
    let mut unknown_subscription = channel
        .listen("onDidChange", args(vec![]))
        .await
        .expect("client listen only enqueues the request");
    assert!(
        tokio::time::timeout(Duration::from_secs(2), unknown_subscription.recv())
            .await
            .expect("event timeout")
            .is_none(),
        "unknown event subscription must be rejected and closed"
    );
    let unknown_event_error = witcode_rpc::ServerChannel::<String>::listen(
        service.as_ref(),
        Arc::new("ctx".to_owned()),
        "onDidChange",
        Value::Undefined,
        Arc::new(|_| {}),
    )
    .err()
    .expect("unknown event must fail");
    assert_eq!(
        error_message(&unknown_event_error),
        "Event not found: onDidChange"
    );

    // Unknown agent source is rejected.
    let bad_source = channel
        .call(
            "getPrimaryUserCommandsDirectory",
            args(vec![json!({ "agentSource": "unknown" })]),
        )
        .await
        .expect_err("unknown agent source must fail");
    assert!(error_message(&bad_source).contains("Unknown command agent source"));
}

fn normalized(path: &str) -> String {
    path.replace('\\', "/").to_ascii_lowercase()
}

#[tokio::test]
async fn commands_list_accepts_no_params_and_agents_fallback_when_witcode_empty() {
    let dir = TempDir::new("commands-fallback");
    let root = dir.path();
    let service = Arc::new(CommandsService::with_base_dir(root));
    let harness = Harness::new(Duration::from_millis(200)).await;
    register_commands_channel(&harness.server, Arc::clone(&service));
    let channel = harness.client.get_channel("commands");

    write_text(
        &root
            .join(".agents")
            .join("commands")
            .join("nested")
            .join("legacy.md"),
        "---\ndescription: Legacy\n---\n\nLegacy body\n",
    );
    let listed = channel.call("list", args(vec![])).await.unwrap();
    let listed = to_json(&listed);
    let commands = listed["userCommands"].as_array().unwrap();
    assert_eq!(commands.len(), 1);
    assert_eq!(commands[0]["name"], json!("/nested/legacy"));
    assert_eq!(commands[0]["description"], json!("Legacy"));
    assert_eq!(commands[0]["location"]["source"], json!("agents"));
    assert_eq!(commands[0]["prompt"], json!("Legacy body"));

    // Full result `commands` is the same combined list.
    assert_eq!(listed["commands"], listed["userCommands"]);

    // Missing project workspace path for storageLevel=project errors.
    let missing = channel
        .call(
            "writeCommandFile",
            args(vec![json!({
                "config": { "name": "p", "prompt": "x" },
                "storageLevel": "project"
            })]),
        )
        .await
        .expect_err("project write without workspacePath must fail");
    assert!(error_message(&missing).contains("workspace"));

    // Name containing traversal is rejected by safe_relative_join.
    let traversal = channel
        .call(
            "writeCommandFile",
            args(vec![json!({
                "config": { "name": "../../escape", "prompt": "x" }
            })]),
        )
        .await
        .expect_err("name traversal must fail");
    assert!(!error_message(&traversal).is_empty());
    assert!(!root.join("escape.md").exists());
    assert!(!root.join(".witcode").join("escape.md").exists());

    let _: Json = listed;
}

#[tokio::test]
async fn commands_plugin_discovery_from_inline_plugin_dir() {
    let dir = TempDir::new("commands-plugin");
    let root = dir.path();
    let plugin_root = root.join("my-plugin");
    std::fs::create_dir_all(plugin_root.join(".witcode-plugin")).unwrap();
    std::fs::create_dir_all(plugin_root.join("commands").join("nested")).unwrap();
    write_text(
        &plugin_root.join(".witcode-plugin").join("plugin.json"),
        r#"{"name":"demo-plugin"}"#,
    );
    write_text(
        &plugin_root.join("commands").join("hello.md"),
        "---\ndescription: Plugin hello\n---\n\nPlugin prompt",
    );
    write_text(
        &plugin_root.join("commands").join("nested").join("deep.md"),
        "Deep plugin prompt",
    );
    let cli_config = root.join(".witcode").join("cli").join("config.json");
    write_text(
        &cli_config,
        &json!({
            "plugins": { "dirs": [plugin_root.to_string_lossy()] },
            "keep": true
        })
        .to_string(),
    );

    let service = Arc::new(CommandsService::with_base_dir(root));
    let harness = Harness::new(Duration::from_millis(200)).await;
    register_commands_channel(&harness.server, Arc::clone(&service));
    let channel = harness.client.get_channel("commands");

    let listed = call_json(&channel, "list", json!({})).await;
    let plugins = listed["pluginCommands"].as_array().unwrap();
    assert_eq!(plugins.len(), 2, "plugin commands: {listed}");
    assert_eq!(plugins[0]["name"], json!("/hello"));
    assert_eq!(plugins[0]["source"], json!("plugin"));
    assert_eq!(plugins[0]["scope"], json!("global"));
    assert_eq!(plugins[0]["pluginName"], json!("demo-plugin"));
    assert_eq!(plugins[0]["pluginMarketplace"], json!("inline"));
    assert_eq!(plugins[0]["pluginEnabled"], json!(true));
    assert_eq!(plugins[0]["enabled"], json!(true));
    assert_eq!(plugins[0]["description"], json!("Plugin hello"));
    assert_eq!(plugins[0]["prompt"], json!("Plugin prompt"));
    let id = plugins[0]["id"].as_str().unwrap();
    assert!(id.starts_with("plugin:inline:demo-plugin:/hello:"), "{id}");
    assert_eq!(plugins[1]["name"], json!("/nested/deep"));
    assert_eq!(listed["commands"].as_array().unwrap().len(), 2);
    assert_eq!(listed["userCommands"], json!([]));
}
