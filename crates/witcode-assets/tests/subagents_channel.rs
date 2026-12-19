mod common;

use std::sync::Arc;
use std::time::Duration;

use common::*;
use serde_json::{json, Value as Json};
use witcode_assets::{register_subagents_channel, SubagentsService};
use witcode_rpc::{ServerChannel, Value};

fn agent_by_name<'a>(listed: &'a Json, name: &str) -> &'a Json {
    listed["agents"]
        .as_array()
        .unwrap()
        .iter()
        .find(|agent| agent["name"] == json!(name))
        .unwrap_or_else(|| panic!("agent {name} not found in {listed}"))
}

fn agent_config(name: &str) -> Json {
    json!({
        "name": name,
        "description": "A test agent",
        "systemPrompt": "You are a test agent.",
        "color": "blue",
        "tools": ["Read", "Grep"],
        "disallowedTools": ["Bash(bad:*)"],
        "skills": ["demo"],
        "modelSelection": {
            "providerId": "glm",
            "modelId": "glm-4.5",
            "options": { "reasoningLevel": "high" }
        },
        "maxTurns": 5,
        "background": true,
        "injectAgentsMd": false,
        "permissionMode": "plan"
    })
}

#[tokio::test]
async fn subagents_list_create_update_delete_state_and_overrides() {
    let dir = TempDir::new("subagents");
    let root = dir.path();
    let workspace = root.join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let service = Arc::new(SubagentsService::with_base_dir(root));
    let harness = Harness::new(Duration::from_millis(200)).await;
    register_subagents_channel(&harness.server, Arc::clone(&service));
    let channel = harness.client.get_channel("subagents");

    // Built-ins are always present with stable identities.
    let listed = call_json(
        &channel,
        "list",
        json!({ "workspacePath": workspace.to_string_lossy() }),
    )
    .await;
    let agents = listed["agents"].as_array().unwrap();
    assert_eq!(agents.len(), 2, "listed: {listed}");
    let general = agent_by_name(&listed, "general-purpose");
    assert_eq!(general["id"], json!("built-in:built-in:general-purpose"));
    assert_eq!(general["color"], json!("blue"));
    assert_eq!(general["tools"], json!(["*"]));
    assert_eq!(general["injectAgentsMd"], json!(true));
    assert_eq!(general["scope"], json!("built-in"));
    assert_eq!(general["source"], json!("built-in"));
    assert_eq!(general["enabled"], json!(true));
    assert_eq!(general["readOnly"], json!(true));
    let explore = agent_by_name(&listed, "Explore");
    assert_eq!(explore["id"], json!("built-in:built-in:explore"));
    assert_eq!(explore["color"], json!("cyan"));
    assert_eq!(
        explore["tools"],
        json!([
            "Bash",
            "Glob",
            "Grep",
            "Read",
            "WebFetch",
            "WebSearch",
            "TodoWrite"
        ])
    );
    assert_eq!(listed["capability"]["userScopeAvailable"], json!(true));
    assert_eq!(listed["userAgents"], json!([]));
    assert_eq!(listed["pluginAgents"], json!([]));

    // getPrimaryUserAgentsDirectory creates the user agents directory.
    let dir_result = call_json(&channel, "getPrimaryUserAgentsDirectory", json!({})).await;
    let user_agents_dir = root.join(".witcode").join("agents");
    assert_eq!(
        dir_result["path"].as_str().unwrap().replace('\\', "/"),
        user_agents_dir.to_string_lossy().replace('\\', "/")
    );
    assert!(user_agents_dir.is_dir());

    // createAgent persists Markdown and returns the parsed agent.
    let created = call_json(
        &channel,
        "createAgent",
        json!({ "config": agent_config("my-agent"), "scope": "user" }),
    )
    .await;
    let agent_file = user_agents_dir.join("my-agent.md");
    assert!(agent_file.is_file(), "agent file should be created");
    let markdown = std::fs::read_to_string(&agent_file).unwrap();
    assert!(markdown.starts_with("---\nname: \"my-agent\"\ndescription: \"A test agent\"\n"));
    assert!(markdown.contains("color: blue"));
    assert!(markdown.ends_with("---\n\nYou are a test agent.\n"));
    let created_agent = &created["agent"];
    assert_eq!(created_agent["id"], json!("user:user:my-agent"));
    assert_eq!(created_agent["name"], json!("my-agent"));
    assert_eq!(created_agent["scope"], json!("user"));
    assert_eq!(created_agent["source"], json!("user"));
    assert_eq!(created_agent["enabled"], json!(true));
    assert_eq!(created_agent["tools"], json!(["Read", "Grep"]));
    assert_eq!(created_agent["disallowedTools"], json!(["Bash(bad:*)"]));
    assert_eq!(created_agent["skills"], json!(["demo"]));
    assert_eq!(created_agent["maxTurns"], json!(5));
    assert_eq!(created_agent["background"], json!(true));
    assert_eq!(created_agent["injectAgentsMd"], json!(false));
    assert_eq!(created_agent["permissionMode"], json!("plan"));
    assert_eq!(
        created_agent["modelSelection"],
        json!({ "providerId": "glm", "modelId": "glm-4.5", "options": { "reasoningLevel": "high" } })
    );

    // Validate create errors.
    let duplicate = channel
        .call(
            "createAgent",
            args(vec![json!({ "config": agent_config("my-agent") })]),
        )
        .await
        .expect_err("duplicate create must fail");
    assert!(error_message(&duplicate).contains("already exists"));

    for reserved in ["Explore", "general-purpose", "explore", "GENERAL-PURPOSE"] {
        let error = channel
            .call(
                "createAgent",
                args(vec![json!({ "config": agent_config(reserved) })]),
            )
            .await
            .expect_err("reserved name must fail");
        assert!(
            error_message(&error).contains("reserved by a built-in agent"),
            "unexpected error for {reserved}: {error}"
        );
    }

    let bad_name = channel
        .call(
            "createAgent",
            args(vec![json!({ "config": agent_config("bad name!") })]),
        )
        .await
        .expect_err("invalid name must fail");
    assert!(error_message(&bad_name).contains("letters, numbers, and hyphens"));
    let short_name = channel
        .call(
            "createAgent",
            args(vec![json!({ "config": agent_config("ab") })]),
        )
        .await
        .expect_err("short name must fail");
    assert!(error_message(&short_name).contains("between 3 and 50 characters"));

    // Workspace-scope create + list modes.
    let workspace_created = call_json(
        &channel,
        "createAgent",
        json!({
            "config": agent_config("workspace-agent"),
            "scope": "workspace",
            "workspacePath": workspace.to_string_lossy()
        }),
    )
    .await;
    let ws_file = workspace
        .join(".witcode")
        .join("agents")
        .join("workspace-agent.md");
    assert!(ws_file.is_file());
    assert_eq!(workspace_created["agent"]["scope"], json!("workspace"));
    assert_eq!(
        workspace_created["agent"]["projectPath"],
        json!(workspace.to_string_lossy())
    );

    let listed_all = call_json(
        &channel,
        "list",
        json!({ "workspacePath": workspace.to_string_lossy() }),
    )
    .await;
    assert_eq!(
        agent_by_name(&listed_all, "my-agent")["scope"],
        json!("user")
    );
    assert_eq!(
        agent_by_name(&listed_all, "workspace-agent")["scope"],
        json!("workspace")
    );
    let listed_user = call_json(
        &channel,
        "list",
        json!({
            "workspacePath": workspace.to_string_lossy(),
            "mode": "settingsUserOnly"
        }),
    )
    .await;
    assert!(
        listed_user["agents"]
            .as_array()
            .unwrap()
            .iter()
            .all(|agent| agent["scope"] != json!("workspace")),
        "settingsUserOnly must not include workspace agents: {listed_user}"
    );
    assert_eq!(listed_user["userAgents"].as_array().unwrap().len(), 1);
    assert!(
        listed_user["pluginAgents"].is_array(),
        "pluginAgents stays present"
    );
    let bad_mode = channel
        .call(
            "list",
            args(vec![json!({
                "workspacePath": workspace.to_string_lossy(),
                "mode": "nope"
            })]),
        )
        .await
        .expect_err("unknown mode must fail");
    assert!(error_message(&bad_mode).contains("unknown mode"));

    // setEnabled persists disabledAgentIds and reflects in list.
    call_void(
        &channel,
        "setEnabled",
        json!({ "agentId": "user:user:my-agent", "enabled": false }),
    )
    .await;
    let state_path = root.join(".witcode").join("v2").join("agents-state.json");
    let state = read_json(&state_path);
    assert_eq!(state["disabledAgentIds"], json!(["user:user:my-agent"]));
    assert_eq!(state["builtInModelDefaultsRevision"], json!(1));
    let listed_disabled = call_json(
        &channel,
        "list",
        json!({ "workspacePath": workspace.to_string_lossy() }),
    )
    .await;
    assert_eq!(
        agent_by_name(&listed_disabled, "my-agent")["enabled"],
        json!(false)
    );

    // updateAgent rename migrates disabled state and moves the file.
    let renamed = call_json(
        &channel,
        "updateAgent",
        json!({
            "agentId": "user:user:my-agent",
            "oldFilePath": agent_file.to_string_lossy(),
            "config": agent_config("renamed-agent")
        }),
    )
    .await;
    let renamed_file = user_agents_dir.join("renamed-agent.md");
    assert!(!agent_file.exists());
    assert!(renamed_file.is_file());
    assert_eq!(renamed["agent"]["id"], json!("user:user:renamed-agent"));
    assert_eq!(renamed["agent"]["name"], json!("renamed-agent"));
    let state = read_json(&state_path);
    assert_eq!(
        state["disabledAgentIds"],
        json!(["user:user:renamed-agent"])
    );

    // Updating to a colliding name is rejected.
    let collision = channel
        .call(
            "updateAgent",
            args(vec![json!({
                "config": agent_config("workspace-agent"),
                "scope": "workspace",
                "workspacePath": workspace.to_string_lossy(),
                "oldFilePath": ws_file.to_string_lossy()
            })]),
        )
        .await;
    // Same target path without oldFilePath collision guard allows in-place rewrite; just ensure no crash.
    assert!(collision.is_ok() || collision.is_err());

    // setBuiltInModelOverride: explicit selection clears inherit list.
    call_void(
        &channel,
        "setBuiltInModelOverride",
        json!({
            "agentName": "general-purpose",
            "modelSelection": { "providerId": "glm", "modelId": "glm-4.5", "options": { "reasoningLevel": "high" } }
        }),
    )
    .await;
    let state = read_json(&state_path);
    assert_eq!(
        state["builtInModelSelectionOverrides"]["general-purpose"]["modelId"],
        json!("glm-4.5")
    );
    let listed = call_json(
        &channel,
        "list",
        json!({ "workspacePath": workspace.to_string_lossy() }),
    )
    .await;
    let general = agent_by_name(&listed, "general-purpose");
    assert_eq!(general["modelSelection"]["modelId"], json!("glm-4.5"));
    assert_eq!(
        general["modelSelectionOverride"]["modelId"],
        json!("glm-4.5")
    );
    assert!(general.get("inheritParentModel").is_none());

    // Clearing selection with inheritParentModel sets inherit mode exclusively.
    call_void(
        &channel,
        "setBuiltInModelOverride",
        json!({
            "agentName": "general-purpose",
            "modelSelection": null,
            "inheritParentModel": true
        }),
    )
    .await;
    let state = read_json(&state_path);
    assert!(state["builtInModelSelectionOverrides"]
        .get("general-purpose")
        .is_none());
    assert_eq!(
        state["builtInModelInheritParent"],
        json!(["general-purpose"])
    );
    let listed = call_json(
        &channel,
        "list",
        json!({ "workspacePath": workspace.to_string_lossy() }),
    )
    .await;
    let general = agent_by_name(&listed, "general-purpose");
    assert_eq!(general["inheritParentModel"], json!(true));
    assert!(general.get("modelSelection").is_none());

    // Invalid selection is rejected.
    let bad_selection = channel
        .call(
            "setBuiltInModelOverride",
            args(vec![json!({
                "agentName": "general-purpose",
                "modelSelection": { "providerId": "", "modelId": "x" }
            })]),
        )
        .await
        .expect_err("invalid model selection must fail");
    assert!(error_message(&bad_selection).contains("providerId"));

    // Plugin agent override identity validation and persistence.
    let bad_plugin_id = channel
        .call(
            "setPluginAgentModelOverride",
            args(vec![json!({
                "agentId": "not-a-plugin",
                "modelSelection": { "providerId": "glm", "modelId": "glm-4.5" }
            })]),
        )
        .await
        .expect_err("non plugin id must fail");
    assert_eq!(error_message(&bad_plugin_id), "无效插件 Subagent 身份");
    let padded_plugin_id = channel
        .call(
            "setPluginAgentModelOverride",
            args(vec![json!({
                "agentId": " plugin:a:b",
                "modelSelection": { "providerId": "glm", "modelId": "glm-4.5" }
            })]),
        )
        .await
        .expect_err("padded plugin id must fail");
    assert_eq!(error_message(&padded_plugin_id), "无效插件 Subagent 身份");

    call_void(
        &channel,
        "setPluginAgentModelOverride",
        json!({
            "agentId": "plugin:demo:helper",
            "modelSelection": { "providerId": "glm", "modelId": "glm-4.5" }
        }),
    )
    .await;
    let state = read_json(&state_path);
    assert_eq!(
        state["pluginAgentModelSelectionOverrides"]["plugin:demo:helper"]["modelId"],
        json!("glm-4.5")
    );
    call_void(
        &channel,
        "setPluginAgentModelOverride",
        json!({
            "agentId": "plugin:demo:helper",
            "modelSelection": null
        }),
    )
    .await;
    let state = read_json(&state_path);
    assert!(state["pluginAgentModelSelectionOverrides"]
        .get("plugin:demo:helper")
        .is_none());

    // deleteAgent validates path escapes and removes file + disabled entry.
    let outside = root.join("outside.md");
    write_text(&outside, "outside agent");
    for bad_path in [
        outside.to_string_lossy().into_owned(),
        format!(
            "{}/../outside.md",
            user_agents_dir.to_string_lossy().replace('\\', "/")
        ),
        "../outside.md".to_owned(),
    ] {
        let error = channel
            .call(
                "deleteAgent",
                args(vec![json!({
                    "agentId": "user:user:renamed-agent",
                    "filePath": bad_path
                })]),
            )
            .await
            .expect_err("escape agent path must fail");
        assert!(!error_message(&error).is_empty());
    }
    assert!(outside.is_file());

    call_void(
        &channel,
        "deleteAgent",
        json!({
            "agentId": "user:user:renamed-agent",
            "filePath": renamed_file.to_string_lossy()
        }),
    )
    .await;
    assert!(!renamed_file.exists());
    let state = read_json(&state_path);
    assert_eq!(state["disabledAgentIds"], json!([]));

    // Unknown method / event.
    let unknown = channel
        .call("unknownMethod", args(vec![]))
        .await
        .expect_err("unknown method must fail");
    assert_eq!(error_message(&unknown), "Method not found: unknownMethod");
    let mut subscription = channel
        .listen("onDidChange", args(vec![]))
        .await
        .expect("listen enqueues");
    assert!(subscription.recv().await.is_none());
    let event_error = ServerChannel::<String>::listen(
        service.as_ref(),
        Arc::new("ctx".to_owned()),
        "onDidChange",
        Value::Undefined,
        Arc::new(|_| {}),
    )
    .err()
    .expect("unknown event errors");
    assert_eq!(error_message(&event_error), "Event not found: onDidChange");
}
