mod common;

use std::sync::Arc;
use std::time::Duration;

use common::*;
use serde_json::{json, Value as Json};
use witcode_extensions::{
    register_extensions_channel, ExtensionHostError, ExtensionHostState, ExtensionHostStatus,
    ExtensionOptions, ExtensionServices, ExtensionsService, MentionToolResponse,
};
use witcode_rpc::Value;
use witcode_storage::paths::WitcodePaths;

fn extension_runtime_options(
    paths: &WitcodePaths,
    workspace: &std::path::Path,
    backend: Arc<TestHostBackend>,
    mention_tools: Option<Arc<TestMentionTools>>,
) -> ExtensionOptions {
    ExtensionOptions {
        paths: paths.clone(),
        backend: Some(backend as Arc<dyn witcode_extensions::ExtensionHostBackend>),
        sandbox: None,
        mention_tools: mention_tools
            .map(|tools| tools as Arc<dyn witcode_extensions::MentionToolBackend>),
        inventory_workspace_path: Some(workspace.to_path_buf()),
        plugin_store: None,
    }
}

#[tokio::test]
async fn extensions_static_table_contributions_status_and_logs() {
    let temp = TempDir::new("ext-static");
    let paths = WitcodePaths::with_base_dir(temp.join("base"));
    let workspace = temp.join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let plugin_dir = setup_extension_plugin(temp.path(), &paths);
    let backend = TestHostBackend::running(1);
    let services = ExtensionServices::with_options(extension_runtime_options(
        &paths,
        &workspace,
        Arc::clone(&backend),
        None,
    ));

    let harness = Harness::new(Duration::from_secs(10)).await;
    register_extensions_channel(&harness.server, Arc::clone(&services.extensions));
    let channel = harness.client.get_channel("extensions");

    // Subscribing to contributions immediately delivers the static table, then detached.
    let mut contributions = channel
        .listen("onDynamicContributions", Value::Undefined)
        .await
        .expect("listen contributions");
    let static_message = recv_json(&mut contributions).await;
    assert_eq!(static_message["kind"], "static");
    let table = &static_message["table"];
    assert_eq!(table["rev"], 1);
    let plugins = table["plugins"].as_array().unwrap();
    assert_eq!(plugins.len(), 1);
    let plugin = &plugins[0];
    assert_eq!(plugin["pluginId"], "demo-ext@inline");
    assert_eq!(plugin["name"], "demo-ext");
    assert_eq!(plugin["version"], "1.2.0");
    assert_eq!(plugin["problems"], json!([]));
    assert_eq!(plugin["slotItems"].as_array().unwrap().len(), 5);
    let extension = &plugin["extension"];
    assert_eq!(extension["state"], "ok");
    assert_eq!(extension["main"], "dist/main.js");
    let activation_events: Vec<&str> = extension["activationEvents"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Json::as_str)
        .collect();
    assert!(activation_events.contains(&"onAvailable"));
    assert!(activation_events.contains(&"onCommand:hello"));
    assert!(activation_events.contains(&"onView:panel"));
    assert!(activation_events.contains(&"onView:app-view"));
    let command_ids: Vec<&str> = extension["commands"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|command| command["id"].as_str())
        .collect();
    assert_eq!(
        command_ids,
        vec!["demo-ext@inline/hello", "demo-ext@inline/status"]
    );
    assert_eq!(
        extension["commands"][1]["title"],
        json!({ "en": "Status", "zh-CN": "状态" })
    );
    let views = extension["views"].as_array().unwrap();
    assert_eq!(views[0]["id"], "demo-ext@inline/panel");
    assert_eq!(views[0]["icon"], "layout-panel-left");
    assert_eq!(views[1]["id"], "demo-ext@inline/app-view");
    assert_eq!(views[1]["scope"], "app");
    // sessions.read is covered by sessions.write and normalized away.
    assert_eq!(
        extension["grants"],
        json!(["sessions.write", "notifications"])
    );
    assert_eq!(extension["protocols"], json!({ "sessions": 1, "rows": 4 }));
    assert_eq!(
        plugin["ignored"],
        json!([{ "path": "slots[\"unknown.slot\"]", "reason": "unknown slot: unknown.slot" }])
    );
    let slot_items = plugin["slotItems"].as_array().unwrap();
    let status_item = slot_items
        .iter()
        .find(|item| item["id"] == "demo-ext@inline/status-item")
        .expect("status slot item");
    assert_eq!(status_item["slot"], "composer.status");
    assert_eq!(status_item["order"], 0);
    assert_eq!(
        status_item["target"],
        json!({ "kind": "command", "id": "demo-ext@inline/status" })
    );
    assert_eq!(status_item["title"], "Status");
    let file_viewer = slot_items
        .iter()
        .find(|item| item["id"] == "demo-ext@inline/file-viewer")
        .expect("file viewer slot item");
    assert_eq!(file_viewer["slot"], "file.viewer");
    assert_eq!(file_viewer["fileExtensions"], json!([".txt", ".md"]));
    assert_eq!(
        file_viewer["target"],
        json!({ "kind": "view", "id": "demo-ext@inline/panel" })
    );
    let open_panel = slot_items
        .iter()
        .find(|item| item["id"] == "demo-ext@inline/open-panel")
        .expect("launcher slot item");
    assert_eq!(open_panel["order"], 5);
    let mention_tool = slot_items
        .iter()
        .find(|item| item["id"] == "demo-ext@inline/mention-tool")
        .expect("mention tool slot item");
    assert_eq!(
        mention_tool["target"],
        json!({ "kind": "tool", "id": "lookup" })
    );
    let detached_message = recv_json(&mut contributions).await;
    assert_eq!(detached_message, json!({ "kind": "detached" }));

    // Host status replays the current status first, then transitions.
    let mut host_status = channel
        .listen("onDynamicHostStatus", Value::Undefined)
        .await
        .expect("listen host status");
    assert_eq!(
        recv_json(&mut host_status).await,
        json!({ "state": "running", "gen": 1 })
    );
    backend.emit_status(ExtensionHostStatus {
        state: ExtensionHostState::Restarting,
        gen: 1,
        reason: Some("crash".to_owned()),
    });
    let status_event = recv_json(&mut host_status).await;
    assert_eq!(
        status_event,
        json!({ "state": "restarting", "gen": 1, "reason": "crash" })
    );
    assert_eq!(
        recv_json(&mut contributions).await,
        json!({ "kind": "detached" })
    );
    backend.emit_status(ExtensionHostStatus::running(2));
    assert_eq!(
        recv_json(&mut host_status).await,
        json!({ "state": "running", "gen": 2 })
    );
    expect_no_event(&mut contributions, 150).await;

    // Logs subscription does not replay.
    let mut logs = channel
        .listen("onDynamicLogs", Value::Undefined)
        .await
        .expect("listen logs");
    expect_no_event(&mut logs, 150).await;
    let log_entry = json!({
        "seq": 1, "ts": 100, "level": "info", "gen": 2, "pluginId": "demo-ext@inline", "message": "hello"
    });
    backend.emit_logs(vec![log_entry.clone()]);
    assert_eq!(recv_json(&mut logs).await, json!([log_entry]));

    // Contribution snapshot + delta rules.
    let snapshot = json!({
        "kind": "snapshot",
        "gen": 2,
        "rev": 1,
        "extensions": [{ "pluginId": "demo-ext@inline", "state": "active" }],
        "values": {
            "demo-ext@inline/status-item": {
                "session:1": { "text": "Idle" }
            }
        }
    });
    backend.emit_contribution(snapshot.clone());
    assert_eq!(recv_json(&mut contributions).await, snapshot);
    backend.emit_contribution(json!({
        "kind": "delta",
        "gen": 2,
        "rev": 2,
        "itemId": "demo-ext@inline/status-item",
        "scopeKey": "session:1",
        "value": { "text": "OK", "badge": 3 }
    }));
    let delta = recv_json(&mut contributions).await;
    assert_eq!(delta["kind"], "delta");
    assert_eq!(delta["rev"], 2);
    // Stale rev and invalid slot values are dropped silently.
    backend.emit_contribution(json!({
        "kind": "delta",
        "gen": 2,
        "rev": 2,
        "itemId": "demo-ext@inline/status-item",
        "scopeKey": "session:1",
        "value": { "text": "stale" }
    }));
    backend.emit_contribution(json!({
        "kind": "delta",
        "gen": 2,
        "rev": 3,
        "itemId": "demo-ext@inline/status-item",
        "scopeKey": "session:1",
        "value": { "text": 42 }
    }));
    expect_no_event(&mut contributions, 150).await;
    backend.emit_contribution(json!({
        "kind": "delta",
        "gen": 2,
        "rev": 3,
        "itemId": "demo-ext@inline/status-item",
        "scopeKey": "session:1",
        "value": null
    }));
    let removal = recv_json(&mut contributions).await;
    assert_eq!(removal["rev"], 3);

    // A later listener receives the static table and the latest snapshot.
    let mut late = channel
        .listen("onDynamicContributions", Value::Undefined)
        .await
        .expect("late listen");
    let late_static = recv_json(&mut late).await;
    assert_eq!(late_static["kind"], "static");
    let late_snapshot = recv_json(&mut late).await;
    assert_eq!(late_snapshot["kind"], "snapshot");
    assert_eq!(late_snapshot["gen"], 2);
    assert_eq!(late_snapshot["rev"], 3);
    assert_eq!(late_snapshot["values"], json!({}));
    late.dispose();

    // reload() asks the backend to reload and re-reads the static table.
    let second_dir = temp.path().join("plugins").join("second");
    create_minimal_extension_plugin(&second_dir, "second", "0.1.0");
    set_user_plugin_dirs(&paths, &[plugin_dir, second_dir]);
    call_void(&channel, "reload", json!({})).await;
    let refreshed = recv_json(&mut contributions).await;
    assert_eq!(refreshed["kind"], "static");
    assert_eq!(refreshed["table"]["rev"], 2);
    assert_eq!(refreshed["table"]["plugins"].as_array().unwrap().len(), 2);
    assert_eq!(backend.state.lock().unwrap().reloads, 1);
    let declarations = backend
        .state
        .lock()
        .unwrap()
        .declarations
        .last()
        .cloned()
        .expect("declarations pushed");
    assert_eq!(declarations["plugins"].as_array().unwrap().len(), 2);

    // Unknown method and event text.
    let error = channel
        .call("nope", args(vec![json!({})]))
        .await
        .unwrap_err();
    assert_eq!(error_message(&error), "Method not found: nope");
    let error = direct_listen_error(services.extensions.as_ref(), "nope", Value::Undefined);
    assert_eq!(error_message(&error), "Event not found: nope");
}

#[tokio::test]
async fn extensions_commands_mentions_logs_reports_and_default_backend() {
    let temp = TempDir::new("ext-methods");
    let paths = WitcodePaths::with_base_dir(temp.join("base"));
    let workspace = temp.join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    setup_extension_plugin(temp.path(), &paths);
    let backend = TestHostBackend::running(1);
    let mention_tools = TestMentionTools::new();
    let services = ExtensionServices::with_options(extension_runtime_options(
        &paths,
        &workspace,
        Arc::clone(&backend),
        Some(Arc::clone(&mention_tools)),
    ));
    let harness = Harness::new(Duration::from_secs(10)).await;
    register_extensions_channel(&harness.server, Arc::clone(&services.extensions));
    let channel = harness.client.get_channel("extensions");

    // executeCommand forwards to the host with a validated scope.
    call_void(
        &channel,
        "executeCommand",
        json!({ "commandId": "demo-ext@inline/hello", "scope": { "kind": "app" } }),
    )
    .await;
    {
        let state = backend.state.lock().unwrap();
        assert_eq!(state.execute_commands.len(), 1);
        assert_eq!(
            state.execute_commands[0],
            json!({ "commandId": "demo-ext@inline/hello", "scope": { "kind": "app" } })
        );
    }
    let bad_scope = call_error(
        &channel,
        "executeCommand",
        json!({ "commandId": "demo-ext@inline/hello", "scope": { "kind": "bogus" } }),
    )
    .await;
    assert!(error_message(&bad_scope).contains("scope.kind"));
    let missing_command = call_error(
        &channel,
        "executeCommand",
        json!({ "scope": { "kind": "app" } }),
    )
    .await;
    assert!(error_message(&missing_command).contains("commandId"));

    let session_scope = json!({
        "kind": "session",
        "workspace": { "workspacePath": "/ws" },
        "sessionId": "s1"
    });

    // Unknown mention entries become not-declared results.
    let unknown = call_json(
        &channel,
        "provideMentionItems",
        json!({ "entry": "demo-ext@inline/missing", "query": "x", "scope": { "kind": "app" }, "seq": 1 }),
    )
    .await;
    assert_eq!(
        unknown,
        json!({ "seq": 1, "status": "error", "code": "not-declared" })
    );
    let wrong_slot = call_json(
        &channel,
        "provideMentionItems",
        json!({ "entry": "demo-ext@inline/status-item", "query": "x", "scope": { "kind": "app" }, "seq": 2 }),
    )
    .await;
    assert_eq!(wrong_slot["code"], "not-declared");

    // Command target success.
    backend.state.lock().unwrap().execute_result = Some(Ok(json!([
        { "id": "m1", "label": "Hello", "description": "Say hi", "icon": "sparkles", "insertText": "@hello" }
    ])));
    let ok = call_json(
        &channel,
        "provideMentionItems",
        json!({ "entry": "demo-ext@inline/mention-cmd", "query": "he", "scope": session_scope, "seq": 5 }),
    )
    .await;
    assert_eq!(
        ok,
        json!({
            "seq": 5,
            "status": "ok",
            "items": [{ "id": "m1", "label": "Hello", "description": "Say hi", "icon": "sparkles", "insertText": "@hello" }]
        })
    );
    {
        let state = backend.state.lock().unwrap();
        let invocation = state.execute_commands.last().unwrap();
        assert_eq!(invocation["commandId"], "demo-ext@inline/hello");
        assert_eq!(invocation["scope"], session_scope);
        assert_eq!(invocation["args"]["query"], "he");
    }
    // Invalid command result and command failure are folded into result codes.
    backend.state.lock().unwrap().execute_result = Some(Ok(json!([{ "id": "x", "label": "X" }])));
    let invalid = call_json(
        &channel,
        "provideMentionItems",
        json!({ "entry": "demo-ext@inline/mention-cmd", "query": "x", "scope": session_scope, "seq": 6 }),
    )
    .await;
    assert_eq!(invalid["status"], "error");
    assert_eq!(invalid["code"], "invalid-result");
    backend.state.lock().unwrap().execute_result = Some(Err(ExtensionHostError::new("boom")));
    let failed = call_json(
        &channel,
        "provideMentionItems",
        json!({ "entry": "demo-ext@inline/mention-cmd", "query": "x", "scope": session_scope, "seq": 7 }),
    )
    .await;
    assert_eq!(failed["code"], "command-failed");

    // Tool targets require a session scope and a tool backend.
    let no_session = call_json(
        &channel,
        "provideMentionItems",
        json!({ "entry": "demo-ext@inline/mention-tool", "query": "x", "scope": { "kind": "app" }, "seq": 8 }),
    )
    .await;
    assert_eq!(
        no_session,
        json!({ "seq": 8, "status": "error", "code": "no-session" })
    );
    *mention_tools.result.lock().unwrap() = Ok(MentionToolResponse {
        supported: true,
        items: json!([{ "id": "t1", "label": "Tool", "insertText": "@tool" }]),
    });
    let tool_ok = call_json(
        &channel,
        "provideMentionItems",
        json!({ "entry": "demo-ext@inline/mention-tool", "query": "to", "scope": session_scope, "seq": 9 }),
    )
    .await;
    assert_eq!(tool_ok["status"], "ok");
    assert_eq!(tool_ok["items"][0]["id"], "t1");
    {
        let requests = mention_tools.requests.lock().unwrap();
        let request = requests.last().unwrap();
        assert_eq!(request.plugin_id, "demo-ext@inline");
        assert_eq!(request.tool_id, "lookup");
        assert_eq!(request.query, "to");
        assert_eq!(request.session_id, "s1");
        assert_eq!(request.workspace_path, "/ws");
    }
    *mention_tools.result.lock().unwrap() = Ok(MentionToolResponse {
        supported: false,
        items: json!([]),
    });
    let unsupported = call_json(
        &channel,
        "provideMentionItems",
        json!({ "entry": "demo-ext@inline/mention-tool", "query": "x", "scope": session_scope, "seq": 10 }),
    )
    .await;
    assert_eq!(unsupported, json!({ "seq": 10, "status": "unsupported" }));
    *mention_tools.result.lock().unwrap() = Err(ExtensionHostError::with_code(
        "plugin_mention_rate_limited",
        "slow down",
    ));
    let limited = call_json(
        &channel,
        "provideMentionItems",
        json!({ "entry": "demo-ext@inline/mention-tool", "query": "x", "scope": session_scope, "seq": 11 }),
    )
    .await;
    assert_eq!(limited["code"], "plugin_mention_rate_limited");
    *mention_tools.result.lock().unwrap() =
        Err(ExtensionHostError::with_code("session-unavailable", "gone"));
    let session_gone = call_json(
        &channel,
        "provideMentionItems",
        json!({ "entry": "demo-ext@inline/mention-tool", "query": "x", "scope": session_scope, "seq": 12 }),
    )
    .await;
    assert_eq!(session_gone["code"], "session-unavailable");
    *mention_tools.result.lock().unwrap() = Err(ExtensionHostError::new("other"));
    let internal = call_json(
        &channel,
        "provideMentionItems",
        json!({ "entry": "demo-ext@inline/mention-tool", "query": "x", "scope": session_scope, "seq": 13 }),
    )
    .await;
    assert_eq!(internal["code"], "internal");

    // getLogs proxies the backend snapshot and defensively filters by sinceSeq.
    backend.state.lock().unwrap().get_logs_result = Some(Ok(json!({
        "entries": [
            { "seq": 1, "ts": 1, "level": "info", "gen": 1, "message": "one" },
            { "seq": 2, "ts": 2, "level": "warn", "gen": 1, "message": "two" }
        ],
        "lastSeq": 2
    })));
    let logs_snapshot = call_json(&channel, "getLogs", json!({})).await;
    assert_eq!(logs_snapshot["entries"].as_array().unwrap().len(), 2);
    assert_eq!(logs_snapshot["lastSeq"], 2);
    let filtered_logs = call_json(&channel, "getLogs", json!({ "sinceSeq": 1 })).await;
    assert_eq!(filtered_logs["entries"].as_array().unwrap().len(), 1);
    assert_eq!(filtered_logs["entries"][0]["seq"], 2);
    assert_eq!(filtered_logs["lastSeq"], 2);
    assert_eq!(
        *backend.state.lock().unwrap().get_logs_calls,
        vec![None, Some(1)]
    );
    backend.state.lock().unwrap().get_logs_result = Some(Err(ExtensionHostError::with_code(
        "internal",
        "host logs unavailable",
    )));
    let logs_error = call_error(&channel, "getLogs", json!({})).await;
    assert_eq!(error_message(&logs_error), "host logs unavailable");

    // Workbench and env reports validate and are stored.
    let report = json!({
        "sessions": [{
            "sessionId": "s1",
            "workspace": { "workspacePath": "/ws" },
            "isDraft": false,
            "focused": true,
            "draftModel": "model-a"
        }]
    });
    call_void(&channel, "reportWorkbench", report.clone()).await;
    assert_eq!(services.runtime.workbench(), Some(report));
    let too_many: Vec<Json> = (0..17)
        .map(|index| {
            json!({
                "sessionId": format!("s{index}"),
                "workspace": { "workspacePath": "/ws" },
                "isDraft": false,
                "focused": false
            })
        })
        .collect();
    let report_error =
        call_error(&channel, "reportWorkbench", json!({ "sessions": too_many })).await;
    assert!(error_message(&report_error).contains("at most 16"));
    call_void(&channel, "reportEnv", json!({ "locale": "zh-CN" })).await;
    assert_eq!(services.runtime.env(), Some(json!({ "locale": "zh-CN" })));
    let env_error = call_error(&channel, "reportEnv", json!({ "locale": "z" })).await;
    assert!(error_message(&env_error).contains("locale"));

    // A service without a tool backend reports tool entries as unsupported.
    let no_tools_services = ExtensionServices::with_options(extension_runtime_options(
        &paths,
        &workspace,
        Arc::clone(&backend),
        None,
    ));
    let harness2 = Harness::new(Duration::from_secs(10)).await;
    register_extensions_channel(&harness2.server, Arc::clone(&no_tools_services.extensions));
    let channel2 = harness2.client.get_channel("extensions");
    let no_tool_backend = call_json(
        &channel2,
        "provideMentionItems",
        json!({ "entry": "demo-ext@inline/mention-tool", "query": "x", "scope": session_scope, "seq": 14 }),
    )
    .await;
    assert_eq!(
        no_tool_backend,
        json!({ "seq": 14, "status": "unsupported" })
    );

    // Default runtime: the extension host is explicitly unavailable (never faked as running).
    let default_paths = WitcodePaths::with_base_dir(temp.join("base-default"));
    let default_service = ExtensionsService::new(default_paths.clone());
    let harness3 = Harness::new(Duration::from_secs(10)).await;
    register_extensions_channel(&harness3.server, default_service);
    let default_channel = harness3.client.get_channel("extensions");
    let mut status_sub = default_channel
        .listen("onDynamicHostStatus", Value::Undefined)
        .await
        .expect("listen default status");
    let status = recv_json(&mut status_sub).await;
    assert_eq!(status["state"], "stopped");
    assert_eq!(status["gen"], 0);
    assert!(status["reason"]
        .as_str()
        .unwrap()
        .contains("extension host is unavailable"));
    let command_error = call_error(
        &default_channel,
        "executeCommand",
        json!({ "commandId": "demo-ext@inline/hello", "scope": { "kind": "app" } }),
    )
    .await;
    assert_eq!(
        error_message(&command_error),
        "extension host is not connected"
    );
    let empty_logs = call_json(&default_channel, "getLogs", json!({})).await;
    assert_eq!(empty_logs, json!({ "entries": [], "lastSeq": 0 }));
    let mut default_contrib = default_channel
        .listen("onDynamicContributions", Value::Undefined)
        .await
        .expect("listen default contributions");
    let default_static = recv_json(&mut default_contrib).await;
    assert_eq!(default_static["kind"], "static");
    assert_eq!(default_static["table"]["rev"], 1);
    assert_eq!(
        recv_json(&mut default_contrib).await,
        json!({ "kind": "detached" })
    );
}
