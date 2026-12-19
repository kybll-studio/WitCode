mod support;

use std::sync::Arc;
use std::time::Duration;

use serde_json::json;
use support::*;
use witcode_rpc::{ServerChannel, Value};
use witcode_session::{
    implemented_channel_names, implemented_method_names, witcode_session_channel_name,
    WitCodeSessionChannel, WITCODE_SESSION_METHODS,
};

#[tokio::test]
async fn unknown_method_and_event_errors_are_explicit() {
    let dir = TestDir::new();
    let env = TestEnv::new(dir.path(), |_| {}).await;
    let channel = env.channel();

    let error = channel
        .call("doesNotExist", args(vec![json!({})]))
        .await
        .unwrap_err();
    assert_eq!(error.message(), "Method not found: doesNotExist");

    // Direct ServerChannel::listen rejects the undeclared event with the exact text.
    {
        let direct = WitCodeSessionChannel::new(Arc::clone(&env.service));
        let error = match ServerChannel::<String>::listen(
            &direct,
            Arc::new("ctx".to_string()),
            "onSomething",
            Value::Undefined,
            Arc::new(|_| {}),
        ) {
            Ok(_) => panic!("unknown event must be rejected by listen()"),
            Err(error) => error,
        };
        assert_eq!(error.message(), "Event not found: onSomething");
    }

    // Over the wire the client surfaces the server-side EventError as a closed subscription.
    let mut bad_subscription = channel
        .listen("onSomething", args(vec![]))
        .await
        .expect("witcode-rpc client listen returns a subscription proxy");
    assert!(
        tokio::time::timeout(Duration::from_secs(2), bad_subscription.recv())
            .await
            .expect("EventError should close the stream")
            .is_none()
    );

    // Contract self-check: one channel, all 16 methods implemented.
    assert_eq!(witcode_session_channel_name(), "witcode-session");
    assert_eq!(implemented_channel_names(), ["witcode-session"]);
    assert_eq!(implemented_method_names(), WITCODE_SESSION_METHODS);
    assert_eq!(WITCODE_SESSION_METHODS.len(), 16);
    for method in WITCODE_SESSION_METHODS {
        assert_ne!(method, "doesNotExist");
    }
}

#[tokio::test]
async fn workspace_initialization_identity_and_presentation() {
    let dir = TestDir::new();
    let env = TestEnv::new(dir.path(), |_| {}).await;
    let workspace = dir.join("project");
    let workspace_str = workspace.to_string_lossy().to_string();

    // Before initializeWorkspace there is no runtime identity.
    let error = env
        .call(
            "getWorkspaceRuntimeIdentity",
            json!({ "workspacePath": workspace_str }),
        )
        .await
        .unwrap_err();
    assert_eq!(
        error.message(),
        "WitCode agent runtime identity is unavailable."
    );

    // Invalid params are -32602 before any state is created.
    let error = env
        .call("initializeWorkspace", json!({}))
        .await
        .unwrap_err();
    assert_code(&error, "-32602");
    assert_eq!(error.message(), "workspacePath must be a non-empty string");
    let error = env
        .call("initializeWorkspace", json!({ "workspacePath": "   " }))
        .await
        .unwrap_err();
    assert_code(&error, "-32602");
    let error = env
        .call(
            "initializeWorkspace",
            json!({ "workspacePath": workspace_str, "workspaceIdentity": "  " }),
        )
        .await
        .unwrap_err();
    assert_code(&error, "-32602");

    // initializeWorkspace with explicit identity.
    let initialized = env
        .call(
            "initializeWorkspace",
            json!({
                "workspacePath": workspace_str,
                "workspaceIdentity": " workspace-alpha "
            }),
        )
        .await
        .expect("initializeWorkspace");
    assert_eq!(initialized["available"], json!(true));
    assert_eq!(initialized["workspaceKey"], json!("workspace-alpha"));
    assert_eq!(initialized["protocolName"], json!("WitCode Protocol"));
    assert_eq!(initialized["protocolVersion"], json!(1));
    assert!(initialized.get("reason").is_none());

    // Second call is idempotent and keeps the same generation/identity.
    let again = env
        .call(
            "initializeWorkspace",
            json!({ "workspacePath": workspace_str, "workspaceIdentity": "workspace-alpha" }),
        )
        .await
        .expect("second initializeWorkspace");
    assert_eq!(again["available"], json!(true));

    let identity = env
        .call(
            "getWorkspaceRuntimeIdentity",
            json!({ "workspacePath": workspace_str, "workspaceIdentity": "workspace-alpha" }),
        )
        .await
        .expect("getWorkspaceRuntimeIdentity");
    let pid = std::process::id();
    assert_eq!(identity["workspaceKey"], json!("workspace-alpha"));
    assert_eq!(identity["generation"], json!(1));
    assert_eq!(identity["processId"], json!(pid));
    assert_eq!(
        identity["identity"],
        json!(format!("workspace-alpha:1:{pid}"))
    );

    // Workspace key falls back to workspacePath when identity is absent.
    let plain = env
        .call(
            "initializeWorkspace",
            json!({ "workspacePath": workspace_str }),
        )
        .await
        .expect("initializeWorkspace without identity");
    assert_eq!(plain["workspaceKey"], json!(workspace_str));
    let plain_identity = env
        .call(
            "getWorkspaceRuntimeIdentity",
            json!({ "workspacePath": workspace_str }),
        )
        .await
        .expect("identity without identity");
    assert_eq!(
        plain_identity["identity"],
        json!(format!("{workspace_str}:1:{pid}"))
    );

    // readWorkspacePresentation returns the workspace ref, build mode and builtins.
    let presentation = env
        .call(
            "readWorkspacePresentation",
            json!({ "workspacePath": workspace_str, "remoteSessionId": "remote-1" }),
        )
        .await
        .expect("readWorkspacePresentation");
    assert_eq!(
        presentation["workspace"],
        json!({
            "workspacePath": workspace_str,
            "remoteSessionId": "remote-1",
            "workspaceKey": workspace_str
        })
    );
    assert_eq!(presentation["mode"], json!("build"));
    let commands = presentation["slashCommands"]
        .as_array()
        .expect("slashCommands array");
    let names: Vec<&str> = commands
        .iter()
        .map(|command| command["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, vec!["goal", "workflow", "compact", "init"]);
    for command in commands {
        assert_eq!(command["source"], json!("builtin"));
        assert!(command["description"].as_str().unwrap().len() > 4);
        assert!(command["inputHint"].as_str().unwrap().starts_with('/'));
    }
    assert_eq!(
        commands[0]["inputHint"],
        json!("/goal [pause|resume|clear|replace <objective>|<objective>]")
    );
    assert_eq!(commands[2]["inputHint"], json!("/compact [instructions]"));
    assert_eq!(commands[3]["inputHint"], json!("/init [notes]"));

    // Presentation can be read before initializeWorkspace; it initializes the runtime itself.
    let other = dir.join("other-project");
    let other_str = other.to_string_lossy().to_string();
    let other_presentation = env
        .call(
            "readWorkspacePresentation",
            json!({ "workspacePath": other_str }),
        )
        .await
        .expect("presentation for new workspace");
    assert_eq!(
        other_presentation["workspace"]["workspaceKey"],
        json!(other_str)
    );
    let other_identity = env
        .call(
            "getWorkspaceRuntimeIdentity",
            json!({ "workspacePath": other_str }),
        )
        .await
        .expect("identity after presentation");
    assert_eq!(other_identity["generation"], json!(1));
}

#[tokio::test]
async fn read_workspace_presentation_hides_workflow_when_dynamic_workflow_disabled() {
    let dir = TestDir::new();
    let env = TestEnv::new(dir.path(), |options| {
        options.dynamic_workflow_enabled = Some(false);
    })
    .await;
    let workspace = dir.join("project");
    let presentation = env
        .call(
            "readWorkspacePresentation",
            json!({ "workspacePath": workspace.to_string_lossy() }),
        )
        .await
        .expect("presentation");
    let names: Vec<&str> = presentation["slashCommands"]
        .as_array()
        .expect("slashCommands")
        .iter()
        .map(|command| command["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, vec!["goal", "compact", "init"]);
}
