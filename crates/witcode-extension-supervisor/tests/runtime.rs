mod common;

use std::time::Duration;

use common::*;
use serde_json::{json, Value as Json};
use witcode_extension_supervisor::{
    is_running, CapabilitySubscriptionMessage, Declarations, ExtensionGrant, ExtensionHostState,
    ExtensionProtocols, ExtensionSupervisor, SupervisorError,
};

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn command_roundtrip_contributions_and_logs() {
    let temp = TempDir::new("runtime");
    let mock = MockHost::new();
    let supervisor = start_demo(&temp, test_config(&temp), &mock).await;

    let status = supervisor.status();
    assert_eq!(status.state, ExtensionHostState::Running);
    assert_eq!(status.gen, 1);
    assert!(is_running(&status));

    // executeCommand round trip: host -> Node -> plugin -> host.
    let echo = run_demo(&supervisor, "echo", Some(json!({ "text": "hello" })))
        .await
        .expect("echo command");
    assert_eq!(echo["command"], "echo");
    assert_eq!(echo["args"], json!({ "text": "hello" }));
    assert_eq!(echo["scope"], json!({ "kind": "app" }));
    assert_eq!(echo["plugin"], "demo-plugin");

    let pid1 = run_demo(&supervisor, "pid", None).await.expect("pid")["pid"]
        .as_u64()
        .expect("pid value");
    assert!(pid1 > 0);
    let pid2 = run_demo(&supervisor, "pid", None).await.expect("pid")["pid"]
        .as_u64()
        .expect("pid value");
    assert_eq!(
        pid1, pid2,
        "same host generation must keep the same process"
    );

    // slots.update during active state emits a contribution delta mirrored by
    // the supervisor.
    let bump = run_demo(
        &supervisor,
        "bump",
        Some(json!({ "text": "Ready", "tooltip": "All good", "badge": 2 })),
    )
    .await
    .expect("bump");
    assert_eq!(bump["ok"], true);
    wait_for(
        "slot contribution value",
        Duration::from_secs(5),
        || async {
            let snapshot = supervisor.contribution_snapshot()?;
            let value = snapshot
                .get("values")?
                .get("demo-plugin/status")?
                .get("app")?
                .clone();
            let matches = value.get("text").and_then(Json::as_str) == Some("Ready")
                && value.get("tooltip").and_then(Json::as_str) == Some("All good")
                && value.get("badge").and_then(Json::as_u64) == Some(2);
            matches.then_some(value)
        },
    )
    .await;

    let cleared = run_demo(&supervisor, "bump", Some(json!({ "clear": true })))
        .await
        .expect("bump clear");
    assert_eq!(cleared["cleared"], true);
    wait_for(
        "slot contribution cleared",
        Duration::from_secs(5),
        || async {
            let snapshot = supervisor.contribution_snapshot()?;
            let present = snapshot
                .get("values")
                .and_then(|values| values.get("demo-plugin/status"))
                .and_then(|scopes| scopes.get("app"))
                .is_some();
            (!present).then_some(())
        },
    )
    .await;

    // process.exit is blocked inside extensions; the host stays alive.
    let exit = run_demo(&supervisor, "exit", None)
        .await
        .expect("exit command");
    assert_eq!(exit["ok"], false);
    assert_eq!(exit["error"]["code"], "internal");
    assert!(
        exit["error"]["message"]
            .as_str()
            .unwrap_or("")
            .contains("process.exit"),
        "unexpected exit error: {exit}"
    );
    let pid_after_exit = run_demo(&supervisor, "pid", None)
        .await
        .expect("pid after exit")["pid"]
        .as_u64()
        .expect("pid value");
    assert_eq!(
        pid_after_exit, pid1,
        "process.exit must not terminate the host"
    );

    // Undeclared slot item rejected by the plugin SDK.
    let bad_slot = run_demo(&supervisor, "bad-slot", None)
        .await
        .expect("bad-slot");
    assert_eq!(bad_slot["ok"], false);
    assert_eq!(bad_slot["error"]["code"], "not-declared");

    // Plugin logs are captured and attributed.
    wait_until("activation logs", Duration::from_secs(5), || {
        let messages = log_messages(&supervisor);
        messages.contains("demo-plugin activated") && messages.contains("extension host ready")
    })
    .await;
    let logs = supervisor.get_logs(None);
    assert!(logs.entries.iter().any(|entry| {
        entry.plugin_id.as_deref() == Some("demo-plugin")
            && entry.message.contains("demo-plugin activated")
    }));
    for pair in logs.entries.windows(2) {
        assert_eq!(pair[1].seq, pair[0].seq + 1, "log seq must be continuous");
    }

    supervisor.dispose().await.expect("dispose");
    assert_eq!(supervisor.status().state, ExtensionHostState::Stopped);
    let after_dispose = run_demo(&supervisor, "echo", None)
        .await
        .expect_err("disposed supervisor must reject commands");
    assert!(
        matches!(after_dispose, SupervisorError::Unavailable(_)),
        "unexpected error: {after_dispose:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn capability_authorization_is_fail_closed() {
    let temp = TempDir::new("authz");
    let mock = MockHost::new();
    let mut declaration = demo_declaration(temp.path());
    declaration.granted_grants = vec![ExtensionGrant::SessionsRead];
    declaration.protocols = ExtensionProtocols {
        sessions: Some(2),
        rows: Some(4),
    };
    let declarations = Declarations::new(vec![declaration]);
    let supervisor =
        start_supervisor(&temp, test_config(&temp), mock.as_host(), declarations).await;
    wait_plugin_active(&supervisor, "demo-plugin").await;

    // Declared protocol version is incompatible with the host (sessions=1).
    let sessions = run_demo(
        &supervisor,
        "call-host",
        Some(json!({ "capability": "sessions.listSessions", "input": {} })),
    )
    .await
    .expect("call-host listSessions");
    assert_eq!(sessions["ok"], false);
    assert_eq!(sessions["error"]["code"], "incompatible");
    assert!(mock.calls_for("sessions.listSessions").is_empty());

    // Declared in manifest but not granted by the user -> not-granted, and the
    // host bridge must not be called.
    let notify = run_demo(
        &supervisor,
        "call-host",
        Some(json!({
            "capability": "notifications.show",
            "input": { "title": "x", "body": "y" }
        })),
    )
    .await
    .expect("call-host notify");
    assert_eq!(notify["ok"], false);
    assert_eq!(notify["error"]["code"], "not-granted");
    assert!(mock.calls_for("notifications.show").is_empty());

    // Requires sessions.write which the manifest does not declare (rows
    // protocol is compatible, so the declaration check is reached).
    let create = run_demo(
        &supervisor,
        "call-host",
        Some(json!({ "capability": "sessions.resolveInteraction", "input": {} })),
    )
    .await
    .expect("call-host resolveInteraction");
    assert_eq!(create["ok"], false);
    assert_eq!(create["error"]["code"], "not-declared");
    assert!(mock.calls_for("sessions.resolveInteraction").is_empty());

    // rows protocol is compatible (4) and sessions.read is granted.
    let rows = run_demo(
        &supervisor,
        "call-host",
        Some(json!({ "capability": "sessions.readRows", "input": {} })),
    )
    .await
    .expect("call-host readRows");
    assert_eq!(rows["ok"], true);
    assert_eq!(rows["result"], json!({ "rows": [] }));
    let calls = mock.calls_for("sessions.readRows");
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].plugin_id, "demo-plugin");

    // Capabilities without grants/protocol requirements pass through.
    let context = run_demo(
        &supervisor,
        "call-host",
        Some(json!({ "capability": "context.get", "input": { "k": "v" } })),
    )
    .await
    .expect("call-host context.get");
    assert_eq!(context["ok"], true);
    assert_eq!(context["result"]["pluginId"], "demo-plugin");
    assert_eq!(context["result"]["context"], json!({ "k": "v" }));
    assert_eq!(mock.calls_for("context.get").len(), 1);

    // Host bridge failures surface with their vendor error code.
    let failed = run_demo(
        &supervisor,
        "call-host",
        Some(json!({ "capability": "context.get", "input": { "fail": true } })),
    )
    .await
    .expect("call-host failure");
    assert_eq!(failed["ok"], false);
    assert_eq!(failed["error"]["code"], "internal");
    assert!(
        failed["error"]["message"]
            .as_str()
            .unwrap_or("")
            .contains("mock host failure"),
        "unexpected failure: {failed}"
    );

    supervisor.dispose().await.expect("dispose");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn views_and_capability_subscriptions() {
    let temp = TempDir::new("views");
    let mock = MockHost::new();
    let supervisor = start_demo(&temp, test_config(&temp), &mock).await;

    let mut view_rx = supervisor.subscribe_view_notifications();
    let opened = supervisor
        .open_view(json!({
            "instanceId": "view-1",
            "viewId": "demo-plugin/panel",
            "scope": { "kind": "app" }
        }))
        .await
        .expect("openView");
    let contents = opened["contents"].as_array().expect("contents array");
    assert_eq!(contents.len(), 1);
    assert_eq!(contents[0]["uri"], "ui://demo-plugin/panel");
    assert_eq!(contents[0]["mimeType"], "text/html;profile=mcp-app");
    assert!(contents[0]["text"]
        .as_str()
        .unwrap_or("")
        .contains("Demo Panel"));

    let tools = supervisor
        .view_request(json!({ "instanceId": "view-1", "method": "tools/list" }))
        .await
        .expect("tools/list");
    let tool_names: Vec<&str> = tools["tools"]
        .as_array()
        .expect("tools array")
        .iter()
        .filter_map(|tool| tool["name"].as_str())
        .collect();
    assert!(tool_names.contains(&"echo"));
    assert!(tool_names.contains(&"fail"));

    let call = supervisor
        .view_request(json!({
            "instanceId": "view-1",
            "method": "tools/call",
            "params": { "name": "echo", "arguments": { "text": "hi" } }
        }))
        .await
        .expect("tools/call echo");
    assert_eq!(call["structuredContent"]["echoed"], "hi");
    assert_eq!(call["structuredContent"]["instanceId"], "view-1");
    assert_eq!(call["structuredContent"]["scope"], json!({ "kind": "app" }));

    let failed_call = supervisor
        .view_request(json!({
            "instanceId": "view-1",
            "method": "tools/call",
            "params": { "name": "fail" }
        }))
        .await
        .expect("tools/call fail");
    assert_eq!(failed_call["isError"], true);
    assert!(failed_call["content"][0]["text"]
        .as_str()
        .unwrap_or("")
        .contains("tool boom"));

    let resources = supervisor
        .view_request(json!({ "instanceId": "view-1", "method": "resources/list" }))
        .await
        .expect("resources/list");
    let uris: Vec<&str> = resources["resources"]
        .as_array()
        .expect("resources array")
        .iter()
        .filter_map(|resource| resource["uri"].as_str())
        .collect();
    assert!(uris.contains(&"ui://demo-plugin/panel"));
    assert!(uris.contains(&"demo://info"));

    let templates = supervisor
        .view_request(json!({
            "instanceId": "view-1",
            "method": "resources/templates/list"
        }))
        .await
        .expect("resources/templates/list");
    assert_eq!(templates["resourceTemplates"], json!([]));

    let read_info = supervisor
        .view_request(json!({
            "instanceId": "view-1",
            "method": "resources/read",
            "params": { "uri": "demo://info" }
        }))
        .await
        .expect("resources/read demo://info");
    let info_text = read_info["contents"][0]["text"]
        .as_str()
        .expect("resource text");
    let info: Json = serde_json::from_str(info_text).expect("info resource JSON");
    assert_eq!(info["instanceId"], "view-1");
    assert_eq!(info["viewId"], "panel");

    let read_page = supervisor
        .view_request(json!({
            "instanceId": "view-1",
            "method": "resources/read",
            "params": { "uri": "ui://demo-plugin/panel" }
        }))
        .await
        .expect("resources/read page");
    assert_eq!(
        read_page["contents"][0]["mimeType"],
        "text/html;profile=mcp-app"
    );
    assert!(read_page["contents"][0]["text"]
        .as_str()
        .unwrap_or("")
        .contains("Demo Panel"));

    supervisor
        .view_request(json!({
            "instanceId": "view-1",
            "method": "resources/subscribe",
            "params": { "uri": "ui://demo-plugin/panel" }
        }))
        .await
        .expect("resources/subscribe");
    let notify = run_demo(&supervisor, "notify-view", None)
        .await
        .expect("notify-view");
    assert_eq!(notify["ok"], true);
    assert_eq!(notify["instanceId"], "view-1");
    let notification = tokio::time::timeout(Duration::from_secs(5), view_rx.recv())
        .await
        .expect("view notification timeout")
        .expect("view notification");
    assert_eq!(notification["instanceId"], "view-1");
    assert_eq!(notification["method"], "notifications/resources/updated");
    assert_eq!(notification["params"]["uri"], "ui://demo-plugin/panel");

    // views.open capability from the plugin SDK.
    let open_cap = run_demo(&supervisor, "open-view", Some(json!({ "viewId": "panel" })))
        .await
        .expect("open-view command");
    assert_eq!(open_cap["ok"], true);
    let calls = mock.calls_for("views.open");
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].input["viewId"], "panel");

    let bad_method = supervisor
        .view_request(json!({ "instanceId": "view-1", "method": "tools/unknown" }))
        .await
        .expect_err("unsupported view method");
    assert_eq!(rpc_code(&bad_method), Some("invalid-input"));

    supervisor
        .close_view(json!({ "instanceId": "view-1" }))
        .await
        .expect("closeView");
    let closed = supervisor
        .view_request(json!({ "instanceId": "view-1", "method": "tools/list" }))
        .await
        .expect_err("closed view must reject requests");
    assert_eq!(rpc_code(&closed), Some("invalid-input"));
    let late = run_demo(&supervisor, "notify-view", None)
        .await
        .expect("notify-view after close");
    assert_eq!(late["ok"], false);
    assert_eq!(late["error"]["code"], "conflict");

    // Capability subscriptions.
    let subscribed = run_demo(&supervisor, "subscribe-context", None)
        .await
        .expect("subscribe-context");
    assert_eq!(subscribed["subscribed"], true);
    let first_subscription = wait_for("host subscribe record", Duration::from_secs(5), || async {
        mock.subscribe_records()
            .first()
            .map(|record| record.subscription_id.clone())
    })
    .await;
    {
        let records = mock.subscribe_records();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].plugin_id, "demo-plugin");
        assert_eq!(records[0].capability_id, "context.onDidChange");
    }
    supervisor
        .push_subscription_message(
            &first_subscription,
            CapabilitySubscriptionMessage::Event {
                event: json!({ "changed": true, "n": 1 }),
            },
        )
        .await
        .expect("push subscription event");
    let events = wait_for(
        "subscription event observed",
        Duration::from_secs(5),
        || async {
            let result = run_demo(&supervisor, "last-events", None).await.ok()?;
            let events = result["events"].as_array()?.clone();
            if events.iter().any(|event| event["changed"] == true) {
                Some(events)
            } else {
                None
            }
        },
    )
    .await;
    assert_eq!(events[0]["n"], 1);

    run_demo(&supervisor, "unsubscribe-context", None)
        .await
        .expect("unsubscribe-context");
    wait_until("host unsubscribe record", Duration::from_secs(5), || {
        mock.unsubscribes().contains(&first_subscription)
    })
    .await;

    run_demo(&supervisor, "subscribe-context", None)
        .await
        .expect("resubscribe-context");
    let second_subscription = wait_for(
        "second host subscribe record",
        Duration::from_secs(5),
        || async {
            let records = mock.subscribe_records();
            (records.len() >= 2).then(|| records[1].subscription_id.clone())
        },
    )
    .await;
    assert_ne!(second_subscription, first_subscription);
    supervisor
        .push_subscription_message(
            &second_subscription,
            CapabilitySubscriptionMessage::Error {
                code: "not-granted".into(),
                message: "revoked".into(),
            },
        )
        .await
        .expect("push subscription error");
    wait_for(
        "subscription error observed",
        Duration::from_secs(5),
        || async {
            let result = run_demo(&supervisor, "last-events", None).await.ok()?;
            let error = result.get("error")?;
            (error["code"] == "not-granted" && error["message"] == "revoked").then_some(())
        },
    )
    .await;

    let unknown = supervisor
        .push_subscription_message(
            "sub-missing",
            CapabilitySubscriptionMessage::Event { event: json!({}) },
        )
        .await
        .expect_err("unknown subscription must fail");
    assert!(matches!(unknown, SupervisorError::Unavailable(_)));

    supervisor.dispose().await.expect("dispose");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hub_adapter_bridges_declarations_and_requests() {
    let temp = TempDir::new("hub");
    let mock = MockHost::new();
    let mut declaration = demo_declaration(temp.path());
    declaration.granted_grants = vec![ExtensionGrant::SessionsRead, ExtensionGrant::Notifications];
    let declarations = Declarations::new(vec![declaration]);
    let supervisor =
        ExtensionSupervisor::new(test_config(&temp), mock.as_host()).expect("create supervisor");
    let payload = json!({
        "declarations": serde_json::to_value(&declarations).expect("serialize declarations")
    });
    supervisor
        .handle_hub_notification("extension.setDeclarations", payload)
        .await
        .expect("hub setDeclarations");
    supervisor.start().await.expect("start");
    wait_plugin_active(&supervisor, "demo-plugin").await;

    let echo = supervisor
        .handle_hub_request(
            "extension.executeCommand",
            json!({
                "commandId": "demo-plugin/echo",
                "scope": { "kind": "app" },
                "args": { "from": "hub" }
            }),
        )
        .await
        .expect("hub executeCommand");
    assert_eq!(echo["command"], "echo");
    assert_eq!(echo["args"]["from"], "hub");

    let context = supervisor
        .handle_hub_request(
            "extension.executeCommand",
            json!({
                "commandId": "demo-plugin/call-host",
                "scope": { "kind": "app" },
                "args": { "capability": "context.get", "input": { "k": "v" } }
            }),
        )
        .await
        .expect("hub call-host");
    assert_eq!(context["ok"], true);
    assert_eq!(mock.calls_for("context.get").len(), 1);

    let opened = supervisor
        .handle_hub_request(
            "extension.openView",
            json!({
                "instanceId": "hub-view",
                "viewId": "demo-plugin/panel",
                "scope": { "kind": "app" }
            }),
        )
        .await
        .expect("hub openView");
    assert_eq!(opened["contents"][0]["uri"], "ui://demo-plugin/panel");
    let listed = supervisor
        .handle_hub_request(
            "extension.viewRequest",
            json!({ "instanceId": "hub-view", "method": "tools/list" }),
        )
        .await
        .expect("hub viewRequest");
    assert!(
        listed["tools"]
            .as_array()
            .map(|tools| tools.len())
            .unwrap_or(0)
            >= 2
    );
    let closed = supervisor
        .handle_hub_request("extension.closeView", json!({ "instanceId": "hub-view" }))
        .await
        .expect("hub closeView");
    assert_eq!(closed, Json::Null);

    let unknown_request = supervisor
        .handle_hub_request("extension.unknown", json!({}))
        .await
        .expect_err("unknown hub request");
    assert_eq!(rpc_code(&unknown_request), Some("unavailable"));
    let unknown_notification = supervisor
        .handle_hub_notification("extension.unknown", json!({}))
        .await
        .expect_err("unknown hub notification");
    assert_eq!(rpc_code(&unknown_notification), Some("not-declared"));
    let invalid = supervisor
        .handle_hub_notification("extension.setDeclarations", json!({}))
        .await
        .expect_err("missing declarations field");
    assert_eq!(rpc_code(&invalid), Some("invalid-input"));

    supervisor.dispose().await.expect("dispose");
}
