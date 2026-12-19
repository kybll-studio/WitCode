mod common;

use std::path::Path;
use std::time::Duration;

use common::{args, call_json, rpc_error, to_json, Harness, NativeHost};
use serde_json::{json, Value as Json};
use witcode_host::{
    HostOptions, WitcodePaths, EXTENSION_CHANNELS, IMPLEMENTED_CHANNELS, TOTAL_SERVICE_CHANNELS,
};
use witcode_rpc::Value;

fn run_git(dir: &Path, arguments: &[&str]) {
    let output = std::process::Command::new("git")
        .args(arguments)
        .current_dir(dir)
        .output()
        .expect("git must be available for the host git channel test");
    assert!(
        output.status.success(),
        "git {:?} failed: stdout={} stderr={}",
        arguments,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

async fn call_no_args(channel: &witcode_rpc::Channel, method: &str) -> Json {
    let result = channel
        .call(method, args(vec![]))
        .await
        .unwrap_or_else(|error| panic!("{method} failed: {}", error.message()));
    to_json(&result)
}

#[tokio::test]
async fn host_services_registers_all_implemented_channels_and_serves_them() {
    let dir = tempfile::tempdir().expect("tempdir");
    let paths = WitcodePaths::with_base_dir(dir.path());
    let options = HostOptions::new(paths)
        .with_client_endpoint_origin("http://127.0.0.1:9")
        .with_client_request_timeout(Duration::from_millis(300))
        .with_permission_timeout_ms(Some(5_000));
    let services = NativeHost::new(options);

    // A plain workspace for file / memory / session calls.
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    std::fs::write(workspace.join("hello.txt"), "hello host").unwrap();
    let workspace_str = workspace.to_string_lossy().to_string();

    // A temporary git repository for the git summary call.
    let repo = dir.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    std::fs::write(repo.join("README.md"), "repo").unwrap();
    run_git(&repo, &["init", "-b", "main"]);
    run_git(&repo, &["config", "user.email", "host-test@example.com"]);
    run_git(&repo, &["config", "user.name", "Host Test"]);
    run_git(&repo, &["add", "."]);
    run_git(&repo, &["commit", "-m", "init"]);
    let repo_str = repo.to_string_lossy().to_string();

    // Contract self-check: all 66 contract channels are wired (64 built-in +
    // the `witcode-task`/`witcode-agent` extensions installed on the host runtime).
    assert_eq!(IMPLEMENTED_CHANNELS.len(), 66);
    assert_eq!(TOTAL_SERVICE_CHANNELS, 66);
    assert_eq!(EXTENSION_CHANNELS, ["witcode-task", "witcode-agent"]);
    assert!(
        witcode_host::missing_channel_names().is_empty(),
        "no contract channel may be missing"
    );
    assert!(
        services.runtime().missing_channel_names().is_empty(),
        "host runtime must have both extensions installed"
    );
    assert!(
        services.services().uncovered_channel_names().is_empty(),
        "every implemented channel must be covered by register_all"
    );
    assert_eq!(witcode_host::builtin_channel_names().len(), 64);
    for name in IMPLEMENTED_CHANNELS {
        assert!(
            witcode_host::is_channel_registered(services.services(), name),
            "channel `{name}` must be reported as registered"
        );
    }
    assert!(!witcode_host::is_channel_registered(
        services.services(),
        "completely-unknown-channel"
    ));

    let harness = Harness::with_services(&services, Duration::from_secs(5)).await;

    // 1. Every implemented channel is actually registered on the server:
    //    an unknown method returns `Method not found` immediately (a missing
    //    channel would instead time out).
    for name in IMPLEMENTED_CHANNELS {
        let channel = harness.client.get_channel(name);
        let error = channel
            .call("__witcode_host_probe__", Value::Undefined)
            .await
            .expect_err("unknown method must error for a registered channel");
        assert_eq!(
            error.message(),
            "Method not found: __witcode_host_probe__",
            "channel `{name}` was not registered on the host server"
        );
    }

    // 2. `setting.get`
    let setting = call_no_args(&harness.client.get_channel(IMPLEMENTED_CHANNELS[0]), "get").await;
    assert!(setting.is_object(), "setting.get must return an object");
    assert!(
        setting.get("locale").is_some(),
        "setting payload: {setting}"
    );

    // 3. `file.readdir`
    let entries = call_json(
        &harness.client.get_channel("file"),
        "readdir",
        json!({ "path": workspace_str }),
    )
    .await;
    let entries = entries.as_array().expect("readdir returns an array");
    assert!(
        entries
            .iter()
            .any(|entry| entry["name"] == json!("hello.txt") && entry["type"] == json!("file")),
        "readdir entries: {entries:?}"
    );

    // 4. `git.getRepositorySummary`
    let summary = call_json(
        &harness.client.get_channel("git"),
        "getRepositorySummary",
        json!({ "workspacePath": repo_str }),
    )
    .await;
    assert_eq!(summary["isRepository"], json!(true), "summary: {summary}");
    assert_eq!(summary["branchName"], json!("main"), "summary: {summary}");
    assert_eq!(summary["workspacePath"], json!(repo_str));

    // 5. `project.readProjects`
    let projects = call_no_args(&harness.client.get_channel("project"), "readProjects").await;
    assert_eq!(projects, json!([]));

    // 6. `provider-settings.getView`
    let view = call_no_args(&harness.client.get_channel("provider-settings"), "getView").await;
    let providers = view["providers"].as_array().expect("providers array");
    assert!(!providers.is_empty(), "provider view: {view}");
    assert!(
        view["providerTemplates"]
            .as_array()
            .is_some_and(|templates| !templates.is_empty()),
        "provider templates missing: {view}"
    );

    // 7. `system.info`
    let info = call_no_args(&harness.client.get_channel("system"), "info").await;
    assert!(
        info["platform"]
            .as_str()
            .is_some_and(|platform| !platform.is_empty()),
        "system info: {info}"
    );

    // 8. `broadcast.send`
    let sent = harness
        .client
        .get_channel("broadcast")
        .call(
            "send",
            args(vec![
                json!({ "channel": "host.test", "payload": { "ok": true } }),
            ]),
        )
        .await
        .expect("broadcast.send");
    assert!(matches!(sent, Value::Undefined));

    // 9. `memory.loadMemory` and `commands.list`
    let memory = call_json(
        &harness.client.get_channel("memory"),
        "loadMemory",
        json!({ "workspacePath": workspace_str, "agentId": "claude" }),
    )
    .await;
    assert_eq!(memory, json!({ "memory": null }));
    let commands = call_json(&harness.client.get_channel("commands"), "list", json!({})).await;
    assert_eq!(commands["commands"], json!([]), "commands: {commands}");
    assert_eq!(commands["userCommands"], json!([]), "commands: {commands}");

    // 10. `witcode-session`: initializeWorkspace / createSession / listSessions
    let session_channel = harness.client.get_channel("witcode-session");
    let initialized = call_json(
        &session_channel,
        "initializeWorkspace",
        json!({ "workspacePath": workspace_str }),
    )
    .await;
    assert_eq!(initialized["available"], json!(true), "init: {initialized}");
    assert_eq!(initialized["protocolName"], json!("WitCode Protocol"));

    let created = call_json(
        &session_channel,
        "createSession",
        json!({
            "workspacePath": workspace_str,
            "sessionId": "sess_host_channel",
            "mode": "build"
        }),
    )
    .await;
    assert_eq!(created["session"]["sessionId"], json!("sess_host_channel"));
    assert_eq!(created["protocol"]["name"], json!("WitCode Protocol"));

    let listed = call_json(
        &session_channel,
        "listSessions",
        json!({ "workspacePath": workspace_str }),
    )
    .await;
    let listed = listed.as_array().expect("listSessions returns an array");
    assert_eq!(listed.len(), 1, "listed sessions: {listed:?}");
    assert_eq!(listed[0]["sessionId"], json!("sess_host_channel"));

    // 11. `client-config` with an unreachable endpoint must fail explicitly
    //     (not return a fake snapshot and not be reported as missing).
    let error = harness
        .client
        .get_channel("client-config")
        .call("getSnapshot", args(vec![]))
        .await
        .expect_err("offline client-config must return an explicit error");
    let message = error.message();
    assert!(
        !message.is_empty(),
        "client-config error must have a message"
    );
    let lower = message.to_ascii_lowercase();
    assert!(
        !message.contains("Method not found") && !message.contains("Channel name"),
        "unexpected client-config error: {message}"
    );
    // An explicit request failure (connection error / timeout) is expected; a
    // fabricated snapshot would have returned Ok above.
    assert!(
        lower.contains("client config") || lower.contains("request") || lower.contains("unable"),
        "client-config offline error should be explicit, got: {message}"
    );

    // `client-scenes` offline also errors explicitly (registered, real network attempt).
    let scenes_error = harness
        .client
        .get_channel("client-scenes")
        .call("list", args(vec![]))
        .await
        .expect_err("offline client-scenes must fail explicitly");
    assert!(!scenes_error.message().contains("Method not found"));

    // `usage-stats` and `feedback` local snapshots succeed without network.
    let usage = call_json(
        &harness.client.get_channel("usage-stats"),
        "getAppUsageSnapshot",
        json!({}),
    )
    .await;
    assert_eq!(usage["source"], json!("agent-db"));
    assert_eq!(usage["summary"]["totalTokens"], json!(0));

    let feedback = call_no_args(&harness.client.get_channel("feedback"), "getDeviceSnapshot").await;
    assert_eq!(feedback["appVersion"], json!(env!("CARGO_PKG_VERSION")));

    // Shared services: the host's V4 runtime is the one used by witcode-session.
    assert!(services
        .v4_runtime
        .snapshot("sess_host_channel")
        .await
        .is_some());
}

#[tokio::test]
async fn agent_and_task_channels_serve_representative_methods() {
    let dir = tempfile::tempdir().expect("tempdir");
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let workspace_str = workspace.to_string_lossy().to_string();
    let native = NativeHost::new(
        HostOptions::new(WitcodePaths::with_base_dir(dir.path()))
            .with_client_endpoint_origin("http://127.0.0.1:9")
            .with_client_request_timeout(Duration::from_millis(300))
            .with_permission_timeout_ms(Some(5_000)),
    );
    assert_eq!(IMPLEMENTED_CHANNELS.len(), 66);
    assert!(witcode_host::missing_channel_names().is_empty());
    assert!(native.runtime().missing_channel_names().is_empty());
    assert!(native.services().uncovered_channel_names().is_empty());
    let harness = Harness::with_services(&native, Duration::from_secs(5)).await;

    // ---- witcode-agent: initialize / createSession / listSessions /
    // readWorkspacePresentation ----
    let agent = harness.client.get_channel("witcode-agent");
    let agent_init = call_json(
        &agent,
        "initialize",
        json!({ "workspacePath": workspace_str }),
    )
    .await;
    assert_eq!(
        agent_init["available"],
        json!(true),
        "witcode-agent.initialize: {agent_init}"
    );
    let agent_created = call_json(
        &agent,
        "createSession",
        json!({
            "workspacePath": workspace_str,
            "sessionId": "sess_host_agent",
            "mode": "build"
        }),
    )
    .await;
    assert_eq!(
        agent_created.pointer("/session/sessionId"),
        Some(&json!("sess_host_agent")),
        "witcode-agent.createSession: {agent_created}"
    );
    let agent_listed = call_json(
        &agent,
        "listSessions",
        json!({ "workspacePath": workspace_str }),
    )
    .await;
    let agent_listed = agent_listed
        .as_array()
        .expect("witcode-agent.listSessions must return an array");
    assert!(
        agent_listed
            .iter()
            .any(|session| session["sessionId"] == json!("sess_host_agent")),
        "witcode-agent.listSessions: {agent_listed:?}"
    );
    let presentation = call_json(
        &agent,
        "readWorkspacePresentation",
        json!({ "workspacePath": workspace_str }),
    )
    .await;
    assert!(
        presentation.is_object(),
        "witcode-agent.readWorkspacePresentation: {presentation}"
    );

    // Shared WitCodeSessionService: the session created through witcode-agent is
    // visible on the built-in witcode-session channel.
    let session_channel = harness.client.get_channel("witcode-session");
    let host_listed = call_json(
        &session_channel,
        "listSessions",
        json!({ "workspacePath": workspace_str }),
    )
    .await;
    assert!(
        host_listed.as_array().is_some_and(|sessions| sessions
            .iter()
            .any(|session| session["sessionId"] == json!("sess_host_agent"))),
        "witcode-session.listSessions must see the witcode-agent session: {host_listed}"
    );

    // ---- witcode-task: initialize / listTasks / createTask ----
    let task = harness.client.get_channel("witcode-task");
    let task_init = call_json(
        &task,
        "initialize",
        json!({ "workspacePath": workspace_str }),
    )
    .await;
    assert_eq!(
        task_init["available"],
        json!(true),
        "witcode-task.initialize: {task_init}"
    );
    let tasks_before = call_json(
        &task,
        "listTasks",
        json!({ "workspacePath": workspace_str }),
    )
    .await;
    assert_eq!(
        tasks_before,
        json!([]),
        "witcode-task.listTasks before create: {tasks_before}"
    );
    let task_created = call_json(
        &task,
        "createTask",
        json!({
            "workspacePath": workspace_str,
            "mode": "build"
        }),
    )
    .await;
    let task_id = task_created["taskId"]
        .as_str()
        .unwrap_or_else(|| panic!("witcode-task.createTask missing taskId: {task_created}"))
        .to_string();
    assert!(!task_id.is_empty());
    assert_eq!(
        task_created["workspacePath"],
        json!(workspace_str),
        "witcode-task.createTask: {task_created}"
    );
    let tasks_after = call_json(
        &task,
        "listTasks",
        json!({ "workspacePath": workspace_str }),
    )
    .await;
    let tasks_after = tasks_after
        .as_array()
        .expect("witcode-task.listTasks must return an array");
    assert!(
        tasks_after
            .iter()
            .any(|meta| meta["taskId"] == json!(task_id)),
        "witcode-task.listTasks: {tasks_after:?}"
    );

    // Shared WitCodeSessionService: the task session is the same native session
    // the built-in witcode-session channel reports.
    let host_listed = call_json(
        &session_channel,
        "listSessions",
        json!({ "workspacePath": workspace_str }),
    )
    .await;
    assert!(
        host_listed.as_array().is_some_and(|sessions| sessions
            .iter()
            .any(|session| session["sessionId"] == json!(task_id))),
        "witcode-session.listSessions must see the witcode-task session: {host_listed}"
    );
}

#[tokio::test]
async fn unknown_channels_keep_the_original_timeout_behavior() {
    let dir = tempfile::tempdir().expect("tempdir");
    let native = NativeHost::new(HostOptions::new(WitcodePaths::with_base_dir(dir.path())));
    let harness = Harness::with_services(&native, Duration::from_millis(120)).await;

    // Channels outside the 66-channel contract keep the original unknown
    // channel timeout behavior.
    for name in ["completely-unknown-channel", "another-unknown-channel"] {
        let error = harness
            .client
            .get_channel(name)
            .call("anything", Value::Undefined)
            .await
            .expect_err("unregistered channel must not be answered");
        let message = error.message();
        assert!(
            message.contains(&format!("Channel name '{name}' timed out after 120ms")),
            "unexpected unknown-channel error for {name}: {message}"
        );
        if let Some(rpc) = error.as_rpc() {
            assert_eq!(
                rpc.name, "Unknown channel",
                "unexpected RPC name: {}",
                rpc.name
            );
        }
    }

    // `witcode-agent` and `witcode-task` are registered now: an unknown method
    // returns `Method not found` immediately instead of timing out.
    for name in EXTENSION_CHANNELS {
        let error = harness
            .client
            .get_channel(name)
            .call("__witcode_host_probe__", Value::Undefined)
            .await
            .expect_err("unknown method on a registered channel must error");
        assert_eq!(
            error.message(),
            "Method not found: __witcode_host_probe__",
            "channel `{name}` was not registered on the host server"
        );
    }

    // Sanity check: an unknown method on a built-in registered channel stays
    // `Method not found`.
    let error = harness
        .client
        .get_channel("setting")
        .call("doesNotExist", args(vec![]))
        .await
        .expect_err("unknown method");
    assert_eq!(rpc_error(&error).message, "Method not found: doesNotExist");
}

fn assert_not_unregistered(channel: &str, method: &str, message: &str) {
    assert!(
        !message.is_empty(),
        "{channel}.{method} error message must not be empty"
    );
    assert!(
        !message.contains("Method not found"),
        "{channel}.{method} must call a real registered method, got: {message}"
    );
    assert!(
        !message.contains("timed out after"),
        "{channel}.{method} timed out (channel not registered?): {message}"
    );
    assert!(
        !message.contains("Unknown channel"),
        "{channel}.{method} hit an unknown channel: {message}"
    );
}

#[tokio::test]
async fn second_wave_service_channels_serve_representative_methods() {
    let dir = tempfile::tempdir().expect("tempdir");
    let services = NativeHost::new(HostOptions::new(WitcodePaths::with_base_dir(dir.path())));
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let workspace_str = workspace.to_string_lossy().to_string();
    let harness = Harness::with_services(&services, Duration::from_secs(5)).await;

    // ---- sync (6) ----
    for channel in ["mcp-sync", "plugin-sync", "skill-sync"] {
        let result = call_no_args(&harness.client.get_channel(channel), "listSyncItems").await;
        assert!(
            result.is_object(),
            "{channel}.listSyncItems must return an object: {result}"
        );
        assert!(
            result.get("items").and_then(Json::as_array).is_some(),
            "{channel}.listSyncItems items: {result}"
        );
    }
    let first_run = call_no_args(
        &harness.client.get_channel("settings-sync"),
        "getFirstRunPromptState",
    )
    .await;
    assert_eq!(
        first_run,
        json!({ "handled": false }),
        "settings-sync.getFirstRunPromptState"
    );
    let user_config = call_json(
        &harness.client.get_channel("user-config-sync"),
        "listSyncItems",
        json!({ "category": "subagents" }),
    )
    .await;
    assert!(
        user_config.is_object(),
        "user-config-sync.listSyncItems: {user_config}"
    );
    let device_states = call_no_args(
        &harness.client.get_channel("device-sync-state"),
        "getDeviceSyncStates",
    )
    .await;
    assert_eq!(
        device_states,
        json!({}),
        "device-sync-state.getDeviceSyncStates"
    );

    // ---- remote (4) ----
    let snapshot = call_no_args(
        &harness.client.get_channel("source-server-management"),
        "getSnapshot",
    )
    .await;
    assert!(
        snapshot.is_object(),
        "source-server-management.getSnapshot: {snapshot}"
    );
    let reports = call_no_args(
        &harness.client.get_channel("source-server-workspace"),
        "listMigrationReports",
    )
    .await;
    assert!(
        reports.is_object(),
        "source-server-workspace.listMigrationReports: {reports}"
    );
    for channel in ["remote-projects", "window-remote-projects"] {
        let directory = call_no_args(&harness.client.get_channel(channel), "readDirectory").await;
        assert!(
            directory.get("hosts").and_then(Json::as_array).is_some()
                && directory.get("entries").and_then(Json::as_array).is_some(),
            "{channel}.readDirectory: {directory}"
        );
    }

    // ---- extensions (5) ----
    let overview = call_json(
        &harness.client.get_channel("plugins"),
        "getOverview",
        json!({ "workspacePath": workspace_str }),
    )
    .await;
    assert!(overview.is_object(), "plugins.getOverview: {overview}");
    let plugin_list = call_json(
        &harness.client.get_channel("plugin-management"),
        "listPlugins",
        json!({ "workspacePath": workspace_str }),
    )
    .await;
    assert!(
        plugin_list
            .get("plugins")
            .and_then(Json::as_array)
            .is_some(),
        "plugin-management.listPlugins: {plugin_list}"
    );
    let logs = call_json(
        &harness.client.get_channel("extensions"),
        "getLogs",
        json!({}),
    )
    .await;
    assert!(
        logs.get("entries").and_then(Json::as_array).is_some(),
        "extensions.getLogs: {logs}"
    );
    let ack = harness
        .client
        .get_channel("extension-views")
        .call(
            "ackViewOpen",
            args(vec![json!({ "requestId": "missing", "ok": true })]),
        )
        .await
        .expect("extension-views.ackViewOpen");
    assert!(matches!(ack, Value::Undefined));
    let actions = call_json(
        &harness.client.get_channel("extension-grants"),
        "getRecentActions",
        json!({ "pluginId": "unknown-plugin" }),
    )
    .await;
    assert!(
        actions.get("entries").and_then(Json::as_array).is_some(),
        "extension-grants.getRecentActions: {actions}"
    );

    // ---- plugin UI + gen-ui (4) ----
    let error = harness
        .client
        .get_channel("plugin-ui-bridge")
        .call(
            "listSurfaces",
            args(vec![json!({ "workspacePath": workspace_str })]),
        )
        .await
        .expect_err("plugin-ui-bridge.listSurfaces must fail closed without a peer");
    assert_not_unregistered("plugin-ui-bridge", "listSurfaces", &error.message());
    // 生产装配后 listSurfaces 走 `plugin-ui` hub：无桌面 peer 时必须给出
    // 结构化的 unavailable 错误（而不是空桩默认的 surfaces unavailable）。
    assert_eq!(
        rpc_error(&error)
            .code
            .as_ref()
            .and_then(|code| code.as_str()),
        Some("unavailable"),
        "plugin-ui-bridge.listSurfaces error: {}",
        error.message()
    );
    assert!(
        error.message().contains("no plugin-ui peer is connected"),
        "plugin-ui-bridge.listSurfaces error: {}",
        error.message()
    );

    let app_scope = json!({
        "workspacePath": workspace_str,
        "instance": {
            "runtimeId": "runtime-1",
            "generation": 1,
            "appIdentity": "a".repeat(64),
            "token": "token-1",
        },
        "sessionId": "session-plugin-ui",
        "pluginId": "plugin-1",
        "serverName": "server-1",
    });
    let mut cancel_params = app_scope.clone();
    cancel_params["operationId"] = json!("operation-1");
    let error = harness
        .client
        .get_channel("plugin-ui-sampling")
        .call("cancelSampling", args(vec![cancel_params]))
        .await
        .expect_err("forged sampling scope must fail closed in production wiring");
    assert_not_unregistered("plugin-ui-sampling", "cancelSampling", &error.message());
    assert_eq!(
        rpc_error(&error).code.as_ref().and_then(Value::as_str),
        Some("mcp_ui_server_forbidden"),
        "plugin-ui-sampling.cancelSampling error: {}",
        error.message()
    );
    let mut unregister_params = app_scope;
    unregister_params["scopeId"] = json!("token-1");
    unregister_params["generation"] = json!(1);
    let unregistered = call_json(
        &harness.client.get_channel("plugin-ui-app-tools"),
        "unregisterAppTools",
        unregister_params,
    )
    .await;
    assert_eq!(
        unregistered,
        json!({ "removed": 0 }),
        "plugin-ui-app-tools.unregisterAppTools"
    );
    let gen_ui = call_json(
        &harness.client.get_channel("gen-ui"),
        "listState",
        json!({ "workspacePath": workspace_str, "sessionId": "session-gen-ui" }),
    )
    .await;
    assert_eq!(gen_ui, json!([]), "gen-ui.listState");

    // ---- worktrees (2) ----
    let creations = call_no_args(
        &harness.client.get_channel("managed-worktrees"),
        "listCreations",
    )
    .await;
    assert_eq!(creations, json!([]), "managed-worktrees.listCreations");
    let worktrees = call_no_args(
        &harness.client.get_channel("managed-worktree-inventory"),
        "listWorktrees",
    )
    .await;
    assert_eq!(
        worktrees,
        json!([]),
        "managed-worktree-inventory.listWorktrees"
    );

    // ---- misc (8) ----
    let released = harness
        .client
        .get_channel("cloud-content")
        .call("release", args(vec![json!({ "leaseId": "missing-lease" })]))
        .await
        .expect("cloud-content.release");
    assert!(matches!(released, Value::Undefined));

    let highspeed =
        call_no_args(&harness.client.get_channel("highspeed-card"), "getSnapshot").await;
    assert_eq!(
        highspeed,
        json!({ "card": null, "nextDrawAt": null, "drawing": false }),
        "highspeed-card.getSnapshot"
    );
    let owner_key = call_no_args(
        &harness.client.get_channel("highspeed-card"),
        "getCurrentOwnerKey",
    )
    .await;
    assert_eq!(owner_key, json!(null), "highspeed-card.getCurrentOwnerKey");

    let error = harness
        .client
        .get_channel("marketing-touch")
        .call("query", args(vec![json!({ "locale": "xx-XX" })]))
        .await
        .expect_err("marketing-touch.query with an unsupported locale must fail before HTTP");
    assert_not_unregistered("marketing-touch", "query", &error.message());
    assert!(
        error.message().contains("Unsupported locale"),
        "marketing-touch.query error: {}",
        error.message()
    );

    let tasks = call_no_args(&harness.client.get_channel("off-peak-task"), "list").await;
    assert_eq!(tasks, json!([]), "off-peak-task.list");
    let support = call_no_args(
        &harness.client.get_channel("off-peak-task"),
        "getCodingPlanSupport",
    )
    .await;
    assert_eq!(
        support,
        json!({ "supported": false, "reason": "connection_unselected" }),
        "off-peak-task.getCodingPlanSupport"
    );

    let attachment_cancelled = harness
        .client
        .get_channel("prompt-attachment-transfer")
        .call("cancel", args(vec![json!("missing-operation")]))
        .await
        .expect("prompt-attachment-transfer.cancel");
    assert!(matches!(attachment_cancelled, Value::Undefined));

    let voice_cancelled = harness
        .client
        .get_channel("voice-input")
        .call(
            "cancel",
            args(vec![json!({ "attemptId": "missing-attempt" })]),
        )
        .await
        .expect("voice-input.cancel");
    assert!(matches!(voice_cancelled, Value::Undefined));

    let cua_status = harness
        .client
        .get_channel("cua-permission")
        .call("getStatus", args(vec![json!(workspace_str)]))
        .await
        .expect("cua-permission.getStatus");
    let cua_status = to_json(&cua_status);
    assert_eq!(
        cua_status["available"],
        json!(false),
        "cua-permission.getStatus: {cua_status}"
    );
    assert!(
        cua_status.get("reason").and_then(Json::as_str).is_some(),
        "cua-permission.getStatus reason: {cua_status}"
    );

    let pip_disposed = harness
        .client
        .get_channel("cua-pip-session")
        .call("dispose", args(vec![]))
        .await
        .expect("cua-pip-session.dispose");
    assert!(matches!(pip_disposed, Value::Undefined));

    // ---- oauth (3) ----
    let providers = call_no_args(&harness.client.get_channel("oauth"), "getProviders").await;
    let providers = providers
        .as_array()
        .expect("oauth.getProviders must return an array");
    assert!(
        !providers.is_empty(),
        "oauth.getProviders must list the built-in providers"
    );

    let error = harness
        .client
        .get_channel("coding-plan-subscription")
        .call("payStripe", args(vec![]))
        .await
        .expect_err("coding-plan-subscription.payStripe without a request must fail validation");
    assert_not_unregistered("coding-plan-subscription", "payStripe", &error.message());
    assert!(
        error.message().contains("Missing argument: request"),
        "coding-plan-subscription.payStripe error: {}",
        error.message()
    );

    let bots = call_no_args(&harness.client.get_channel("bots"), "getStatus").await;
    assert!(bots.is_object(), "bots.getStatus: {bots}");

    // ---- conversation-share (1) ----
    let error = harness
        .client
        .get_channel("conversation-share")
        .call("getCapabilities", args(vec![]))
        .await
        .expect_err("conversation-share.getCapabilities without a token must fail");
    assert_not_unregistered("conversation-share", "getCapabilities", &error.message());
    assert!(
        error.message().contains("authentication required"),
        "conversation-share.getCapabilities error: {}",
        error.message()
    );
    assert!(
        error.as_rpc().is_some(),
        "conversation-share error must be structured: {}",
        error.message()
    );
}
