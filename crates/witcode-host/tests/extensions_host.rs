//! Host-side backend tests: channel hub, extension host gateway, sandbox
//! registrars, mention tool bridge and plugin UI bridge wiring.
//!
//! Every "no peer" path asserts an explicit structured error (fail-closed);
//! every "connected" path asserts the exact wire method and payload shape.

use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use serde_json::{json, Value as Json};
use witcode_extensions::{
    ExtensionHostBackend, ExtensionHostState, ExtensionSandboxRegistrar, HostSubscription,
    MentionToolBackend, MentionToolRequest,
};
use witcode_host::extensions::backend::{
    HostChannelError, HostChannelHub, HostChannelMessage, HostExtensionBackends,
    HostExtensionHostGateway, HostExtensionSandboxRegistrar, HostGenUiSandboxRegistrar,
    HostMentionToolBackend,
};
use witcode_plugin_ui::{
    McpAppInstance, PluginSandboxRegisterInput, PluginUiCallToolParams,
    PluginUiCancelToolCallParams, PluginUiPluginScope, PluginUiPrepareSandboxParams,
    PluginUiReadResourceParams, SandboxRegistrar,
};
use witcode_rpc::Error;

fn instance_json() -> Json {
    json!({
        "runtimeId": "runtime-1",
        "generation": 1,
        "appIdentity": "a".repeat(64),
        "token": "instance-token",
    })
}

fn instance() -> McpAppInstance {
    serde_json::from_value(instance_json()).expect("instance")
}

fn prepare_params() -> PluginUiPrepareSandboxParams {
    PluginUiPrepareSandboxParams {
        workspace_path: "/ws".to_owned(),
        workspace_identity: None,
        session_id: "session-1".to_owned(),
        plugin_id: "demo-ext@inline".to_owned(),
        server_name: "weather".to_owned(),
        scope_id: "scope-1".to_owned(),
        resource_uri: "ui://weather/card.html".to_owned(),
        owner_web_contents_id: 7,
        csp: None,
        prefers_border: None,
    }
}

fn scope(app: &McpAppInstance) -> PluginUiPluginScope {
    PluginUiPluginScope {
        workspace_path: "/ws".to_owned(),
        workspace_identity: None,
        instance: app.clone(),
        session_id: "session-1".to_owned(),
        plugin_id: "demo-ext@inline".to_owned(),
        server_name: "weather".to_owned(),
    }
}

fn register_input() -> PluginSandboxRegisterInput {
    PluginSandboxRegisterInput {
        instance: instance(),
        owner_web_contents_id: 7,
        scope_id: "scope-1".to_owned(),
        html: "<html>hi</html>".to_owned(),
        content_kind: None,
        workspace_path: Some("/ws".to_owned()),
        workspace_identity: None,
        session_id: Some("session-1".to_owned()),
        plugin_id: Some("demo-ext@inline".to_owned()),
        server_name: Some("weather".to_owned()),
        csp: None,
        csp_relaxations: None,
        permissions: None,
        prefers_border: None,
        height_hint: None,
        min_frame_height: None,
        show_inline: None,
        background_retention: None,
    }
}

fn rpc_error_code(error: &Error) -> Option<String> {
    error
        .as_rpc()
        .and_then(|rpc| rpc.code.as_ref())
        .and_then(|code| code.as_str())
        .map(ToOwned::to_owned)
}

#[derive(Default)]
struct UiPeer {
    calls: Mutex<Vec<(String, Json)>>,
    notifications: Mutex<Vec<(String, Json)>>,
}

fn sandbox_handle(params: &Json) -> Json {
    json!({
        "instance": params["instance"].clone(),
        "sandboxId": "sandbox-1",
        "initId": 1,
        "shellUrl": "ui://sandbox/sandbox-1",
        "partition": "persist:plugin-ui",
    })
}

fn install_sandbox_peer(hub: &Arc<HostChannelHub>) -> (HostSubscription, Arc<UiPeer>) {
    let peer = Arc::new(UiPeer::default());
    let peer_for_listener = Arc::clone(&peer);
    let hub_for_listener = Arc::clone(hub);
    let subscription = hub.subscribe(Arc::new(move |message| {
        if let HostChannelMessage::Request {
            request_id,
            method,
            params,
        } = message
        {
            peer_for_listener
                .calls
                .lock()
                .unwrap()
                .push((method.clone(), params.clone()));
            let result = match method.as_str() {
                "sandbox.register" => Ok(sandbox_handle(&params)),
                other => Err(HostChannelError::new(
                    "method_not_found",
                    format!("unexpected sandbox method: {other}"),
                )),
            };
            hub_for_listener.respond(request_id, result);
        }
    }));
    (subscription, peer)
}

#[tokio::test]
async fn channel_hub_requires_peer_and_fails_closed() {
    let hub = HostChannelHub::new("test").with_timeout(Duration::from_millis(50));
    assert!(!hub.is_connected());

    let error = hub.request("ping", Json::Null).await.unwrap_err();
    assert_eq!(error.code, "unavailable");
    assert!(error.message.contains("no test peer is connected"));

    let error = hub.request_sync("ping", Json::Null).unwrap_err();
    assert_eq!(error.code, "unavailable");

    let error = hub.notify("ping", Json::Null).unwrap_err();
    assert_eq!(error.code, "unavailable");

    // A peer that never answers triggers the bounded timeout; nothing stays pending.
    let subscription = hub.subscribe(Arc::new(|_message| {}));
    assert!(hub.is_connected());
    let error = hub.request("ping", Json::Null).await.unwrap_err();
    assert_eq!(error.code, "timeout");
    assert_eq!(hub.pending_count(), 0);
    drop(subscription);
    assert!(!hub.is_connected());
}

#[tokio::test]
async fn channel_hub_round_trips_requests_and_notifications() {
    let hub = Arc::new(HostChannelHub::new("test").with_timeout(Duration::from_secs(2)));
    let notifications = Arc::new(Mutex::new(Vec::new()));
    let hub_for_listener = Arc::clone(&hub);
    let notifications_for_listener = Arc::clone(&notifications);
    let subscription = hub.subscribe(Arc::new(move |message| match message {
        HostChannelMessage::Request {
            request_id,
            method,
            params,
        } => {
            hub_for_listener.respond_ok(request_id, json!({ "method": method, "params": params }));
        }
        HostChannelMessage::Notification { method, params } => {
            notifications_for_listener
                .lock()
                .unwrap()
                .push((method, params));
        }
    }));

    let value = hub
        .request("alpha", json!({ "x": 1 }))
        .await
        .expect("async");
    assert_eq!(value["method"], "alpha");
    assert_eq!(value["params"], json!({ "x": 1 }));

    let value = hub.request_sync("beta", json!({ "y": 2 })).expect("sync");
    assert_eq!(value["method"], "beta");

    hub.notify("gamma", json!(3)).expect("notify");
    let notifications = notifications.lock().unwrap().clone();
    assert_eq!(notifications.len(), 1);
    assert_eq!(notifications[0].0, "gamma");
    assert_eq!(notifications[0].1, json!(3));
    drop(subscription);
}

#[tokio::test]
async fn channel_hub_disconnect_fails_pending_requests() {
    let hub = Arc::new(HostChannelHub::new("test").with_timeout(Duration::from_secs(5)));
    let subscription = hub.subscribe(Arc::new(|_message| {}));
    let hub_for_request = Arc::clone(&hub);
    let request = tokio::spawn(async move { hub_for_request.request("slow", Json::Null).await });
    let mut registered = false;
    for _ in 0..100 {
        if hub.pending_count() == 1 {
            registered = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert!(registered, "request did not register before disconnect");

    drop(subscription);
    let error = request
        .await
        .expect("join")
        .expect_err("disconnect must fail the request");
    assert_eq!(error.code, "unavailable");
    assert!(error.message.contains("disconnected"));
    assert_eq!(hub.pending_count(), 0);
}

#[tokio::test]
async fn channel_hub_dropped_request_future_clears_pending() {
    let hub = Arc::new(HostChannelHub::new("test").with_timeout(Duration::from_secs(30)));
    let _subscription = hub.subscribe(Arc::new(|_message| {}));
    let hub_for_request = Arc::clone(&hub);
    let request = tokio::spawn(async move { hub_for_request.request("slow", Json::Null).await });
    let mut registered = false;
    for _ in 0..100 {
        if hub.pending_count() == 1 {
            registered = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert!(registered, "request did not register before cancellation");
    assert_eq!(hub.pending_count(), 1);

    // 取消（drop）请求 future 后，pending 条目与 oneshot sender 必须被清理。
    request.abort();
    let _ = request.await;
    assert_eq!(hub.pending_count(), 0);
    // 被取消的请求不能再被应答（条目已不存在）。
    assert!(!hub.respond_ok(0, Json::Null));
}

#[tokio::test]
async fn plugin_ui_bridge_prepare_and_tool_calls_cross_the_ui_hub() {
    let backends = HostExtensionBackends::with_timeout(Duration::from_secs(2));
    let peer = Arc::new(UiPeer::default());
    let peer_for_listener = Arc::clone(&peer);
    let hub_for_listener = Arc::clone(&backends.plugin_ui_hub);
    let subscription = backends
        .plugin_ui_hub
        .subscribe(Arc::new(move |message| match message {
            HostChannelMessage::Request {
                request_id,
                method,
                params,
            } => {
                peer_for_listener
                    .calls
                    .lock()
                    .unwrap()
                    .push((method.clone(), params.clone()));
                let result = match method.as_str() {
                    "openInstance" => Ok(instance_json()),
                    "readMcpResource" => Ok(json!({
                        "contents": [{
                            "uri": params["uri"].clone(),
                            "mimeType": "text/html",
                            "text": "<html>hi</html>",
                            "_meta": { "ui": { "prefersBorder": true } },
                        }]
                    })),
                    "registerSandbox" => Ok(sandbox_handle(&params)),
                    "callTool" => Ok(json!({
                        "content": [{ "type": "text", "text": "tool-ok" }],
                        "isError": false,
                    })),
                    other => Err(HostChannelError::new(
                        "method_not_found",
                        format!("unexpected method: {other}"),
                    )),
                };
                hub_for_listener.respond(request_id, result);
            }
            HostChannelMessage::Notification { method, params } => {
                peer_for_listener
                    .notifications
                    .lock()
                    .unwrap()
                    .push((method, params));
            }
        }));

    let service = backends.create_plugin_ui_bridge_service();
    let handle = service
        .prepare_sandbox(prepare_params())
        .await
        .expect("prepare sandbox");
    assert_eq!(handle.sandbox_id, "sandbox-1");
    assert_eq!(handle.instance.token, "instance-token");

    let tool_scope = scope(&handle.instance);
    let result = service
        .call_tool(PluginUiCallToolParams {
            scope: tool_scope.clone(),
            tool_name: "lookup".to_owned(),
            arguments: None,
            call_id: "call-1".to_owned(),
        })
        .await
        .expect("call tool");
    assert_eq!(result.content.len(), 1);

    let cancelled = service
        .cancel_tool_call(&PluginUiCancelToolCallParams {
            scope: tool_scope,
            call_id: "call-1".to_owned(),
        })
        .await
        .expect("cancel tool call");
    assert!(!cancelled.cancelled);

    let calls: Vec<String> = peer
        .calls
        .lock()
        .unwrap()
        .iter()
        .map(|(method, _)| method.clone())
        .collect();
    assert_eq!(
        calls,
        vec![
            "openInstance",
            "readMcpResource",
            "registerSandbox",
            "callTool"
        ]
    );
    let notifications = peer.notifications.lock().unwrap().clone();
    assert_eq!(notifications.len(), 1);
    assert_eq!(notifications[0].0, "cancelToolCall");
    assert_eq!(notifications[0].1["callId"], "call-1");
    drop(subscription);
}

#[tokio::test]
async fn plugin_ui_and_gen_ui_fail_closed_without_a_ui_peer() {
    let backends = HostExtensionBackends::with_timeout(Duration::from_millis(100));
    assert!(!backends.sandbox_capability().available);

    let service = backends.create_plugin_ui_bridge_service();
    let error = service
        .prepare_sandbox(prepare_params())
        .await
        .expect_err("bridge must be unavailable");
    assert_eq!(rpc_error_code(&error).as_deref(), Some("unavailable"));

    let error = backends
        .gen_ui_sandbox
        .register_sandbox(register_input())
        .await
        .expect_err("gen-ui sandbox must be unavailable");
    assert_eq!(rpc_error_code(&error).as_deref(), Some("unavailable"));

    let registrar = backends.extension_sandbox_registrar();
    let error = registrar
        .register_sandbox(&json!({ "contentKind": "extension" }))
        .expect_err("extension sandbox must be unavailable");
    assert_eq!(error.code.as_deref(), Some("unavailable"));

    let read = service
        .read_resource(&PluginUiReadResourceParams {
            scope: scope(&instance()),
            uri: "ui://weather/data.json".to_owned(),
        })
        .await
        .expect_err("resource reads must be unavailable");
    assert_eq!(rpc_error_code(&read).as_deref(), Some("unavailable"));
}

#[tokio::test]
async fn extension_host_gateway_attaches_forwards_and_detaches() {
    let hub = Arc::new(HostChannelHub::new("extension-host").with_timeout(Duration::from_secs(2)));
    let gateway = HostExtensionHostGateway::new(Arc::clone(&hub));

    assert_eq!(gateway.status().state, ExtensionHostState::Stopped);
    assert!(!gateway.is_attached());
    let error = gateway
        .execute_command(&json!({
            "commandId": "demo-ext@inline/hello",
            "scope": { "kind": "app" },
        }))
        .expect_err("detached host must reject commands");
    assert_eq!(error.code.as_deref(), Some("host-unavailable"));
    gateway
        .set_declarations(&json!({ "plugins": [] }))
        .expect("cache declarations while detached");

    let statuses = Arc::new(Mutex::new(Vec::new()));
    let statuses_for_listener = Arc::clone(&statuses);
    let status_subscription = gateway.subscribe_status(Arc::new(move |status| {
        statuses_for_listener.lock().unwrap().push(status);
    }));

    let seen = Arc::new(Mutex::new(Vec::<Json>::new()));
    let seen_for_listener = Arc::clone(&seen);
    let hub_for_listener = Arc::clone(&hub);
    let subscription = hub.subscribe(Arc::new(move |message| match message {
        HostChannelMessage::Request {
            request_id,
            method,
            params,
        } => {
            seen_for_listener
                .lock()
                .unwrap()
                .push(json!({ "request": method, "params": params }));
            let result = match method.as_str() {
                "extension.executeCommand" => json!({ "ok": true }),
                "extension.openView" => json!({ "contents": [] }),
                "extension.viewRequest" => json!({ "result": "pong" }),
                _ => Json::Null,
            };
            hub_for_listener.respond_ok(request_id, result);
        }
        HostChannelMessage::Notification { method, params } => {
            seen_for_listener
                .lock()
                .unwrap()
                .push(json!({ "notification": method, "params": params }));
        }
    }));

    gateway.attach(4).expect("attach");
    assert!(gateway.is_attached());
    assert_eq!(gateway.status().state, ExtensionHostState::Running);
    assert_eq!(gateway.status().gen, 4);
    assert_eq!(
        statuses.lock().unwrap()[0].state,
        ExtensionHostState::Running
    );

    // Attach replayed the declarations cached while detached.
    assert!(seen
        .lock()
        .unwrap()
        .iter()
        .any(|entry| entry["notification"] == "extension.setDeclarations"));

    let executed = gateway
        .execute_command(&json!({
            "commandId": "demo-ext@inline/hello",
            "scope": { "kind": "app" },
        }))
        .expect("execute command");
    assert_eq!(executed["ok"], true);
    gateway
        .open_view(&json!({ "viewId": "demo-ext@inline/panel" }))
        .expect("open view");
    let response = gateway
        .view_request(&json!({ "instanceId": "i", "method": "ping" }))
        .expect("view request");
    assert_eq!(response["result"], "pong");
    gateway.close_view("i").expect("close view");
    gateway.reload().expect("reload");

    let logs = Arc::new(Mutex::new(Vec::new()));
    let logs_for_listener = Arc::clone(&logs);
    let logs_subscription = gateway.subscribe_logs(Arc::new(move |entries| {
        logs_for_listener.lock().unwrap().push(entries);
    }));
    gateway.push_logs(vec![
        json!({ "seq": 1, "message": "one" }),
        json!({ "seq": 3, "message": "three" }),
    ]);
    assert_eq!(logs.lock().unwrap().len(), 1);
    let page = gateway.get_logs(Some(1)).expect("logs");
    assert_eq!(page["entries"].as_array().unwrap().len(), 1);
    assert_eq!(page["entries"][0]["seq"], 3);
    assert_eq!(page["lastSeq"], 3);

    gateway
        .push_contributions(json!({
            "kind": "snapshot",
            "gen": 4,
            "rev": 1,
            "extensions": [],
            "values": {},
        }))
        .expect("contributions");
    assert_eq!(gateway.contribution_snapshot().unwrap()["rev"], 1);

    gateway.detach("supervisor stopped");
    assert_eq!(gateway.status().state, ExtensionHostState::Stopped);
    assert!(gateway
        .status()
        .reason
        .unwrap()
        .contains("supervisor stopped"));
    assert_eq!(
        statuses.lock().unwrap().last().unwrap().state,
        ExtensionHostState::Stopped
    );

    drop(logs_subscription);
    drop(status_subscription);
    drop(subscription);
}

#[derive(Default)]
struct DeclarationRecorder {
    old_replay_started: bool,
    new_seen: bool,
    deliveries: Vec<Json>,
}

#[test]
fn extension_host_gateway_attach_replay_cannot_apply_stale_declarations() {
    let hub = Arc::new(HostChannelHub::new("extension-host").with_timeout(Duration::from_secs(2)));
    let gateway = Arc::new(HostExtensionHostGateway::new(Arc::clone(&hub)));
    let old_declarations = json!({ "plugins": [{ "pluginId": "old@inline" }] });
    let new_declarations = json!({ "plugins": [{ "pluginId": "new@inline" }] });
    gateway
        .set_declarations(&old_declarations)
        .expect("cache old declarations");

    // 注入通知记录器：收到 attach 重放的旧声明后先等待新声明出现，复现
    // “attach 快照旧声明 → set_declarations 推送新声明 → attach 再发旧声明”的交错。
    let recorder = Arc::new((Mutex::new(DeclarationRecorder::default()), Condvar::new()));
    let recorder_for_listener = Arc::clone(&recorder);
    let old_for_listener = old_declarations.clone();
    let _subscription = hub.subscribe(Arc::new(move |message| {
        let HostChannelMessage::Notification { method, params } = message else {
            return;
        };
        if method != "extension.setDeclarations" {
            return;
        }
        let mut state = recorder_for_listener.0.lock().unwrap();
        if params["declarations"] == old_for_listener {
            state.old_replay_started = true;
            recorder_for_listener.1.notify_all();
            while !state.new_seen {
                let (guard, timed_out) = recorder_for_listener
                    .1
                    .wait_timeout(state, Duration::from_secs(2))
                    .unwrap();
                state = guard;
                if timed_out.timed_out() {
                    break;
                }
            }
        } else {
            state.new_seen = true;
            recorder_for_listener.1.notify_all();
        }
        state.deliveries.push(params["declarations"].clone());
    }));

    let gateway_for_attach = Arc::clone(&gateway);
    let attach = std::thread::spawn(move || gateway_for_attach.attach(9));

    // 等 attach 开始重放旧声明，再并发写入新声明。
    {
        let mut state = recorder.0.lock().unwrap();
        while !state.old_replay_started {
            let (guard, timed_out) = recorder
                .1
                .wait_timeout(state, Duration::from_secs(2))
                .unwrap();
            state = guard;
            assert!(!timed_out.timed_out(), "attach replay did not start");
        }
    }
    gateway
        .set_declarations(&new_declarations)
        .expect("push new declarations");
    attach.join().expect("attach thread").expect("attach");

    let state = recorder.0.lock().unwrap();
    assert_eq!(state.deliveries.last(), Some(&new_declarations));
}

#[tokio::test]
async fn sandbox_registrars_round_trip_to_the_ui_host() {
    let hub = Arc::new(HostChannelHub::new("plugin-ui").with_timeout(Duration::from_secs(2)));
    let extension_registrar = HostExtensionSandboxRegistrar::new(Arc::clone(&hub));
    assert!(!extension_registrar.capability().available);

    let (subscription, peer) = install_sandbox_peer(&hub);
    assert!(extension_registrar.capability().available);

    let input = json!({
        "contentKind": "extension",
        "instance": instance_json(),
        "ownerWebContentsId": 7,
        "scopeId": "scope-1",
        "html": "<html>extension</html>",
    });
    let handle = extension_registrar
        .register_sandbox(&input)
        .expect("extension sandbox");
    assert_eq!(handle["sandboxId"], "sandbox-1");
    assert_eq!(handle["instance"]["token"], "instance-token");

    let gen_registrar = HostGenUiSandboxRegistrar::new(Arc::clone(&hub));
    let handle = gen_registrar
        .register_sandbox(register_input())
        .await
        .expect("gen-ui sandbox");
    assert_eq!(handle.sandbox_id, "sandbox-1");
    assert_eq!(handle.instance.token, "instance-token");

    let calls = peer.calls.lock().unwrap().clone();
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[0].0, "sandbox.register");
    assert_eq!(calls[0].1["contentKind"], "extension");
    assert_eq!(calls[1].1["html"], "<html>hi</html>");
    drop(subscription);
}

fn mention_request() -> MentionToolRequest {
    MentionToolRequest {
        plugin_id: "demo-ext@inline".to_owned(),
        tool_id: "demo-ext@inline/lookup".to_owned(),
        query: "he".to_owned(),
        session_id: "session-1".to_owned(),
        workspace_path: "/ws".to_owned(),
        workspace_identity: None,
    }
}

fn hub_with_mention_response(value: Json) -> (Arc<HostChannelHub>, HostSubscription) {
    let hub = Arc::new(HostChannelHub::new("session-agent").with_timeout(Duration::from_secs(2)));
    let hub_for_listener = Arc::clone(&hub);
    let subscription = hub.subscribe(Arc::new(move |message| {
        if let HostChannelMessage::Request {
            request_id,
            method,
            params,
        } = message
        {
            assert_eq!(method, "mention.callTool");
            assert_eq!(params["sessionId"], "session-1");
            hub_for_listener.respond_ok(request_id, value.clone());
        }
    }));
    (hub, subscription)
}

#[tokio::test]
async fn mention_tool_backend_requires_a_connected_session_peer() {
    let hub =
        Arc::new(HostChannelHub::new("session-agent").with_timeout(Duration::from_millis(100)));
    let backend = HostMentionToolBackend::new(Arc::clone(&hub));
    let error = backend
        .call_mention_tool(&mention_request())
        .expect_err("no session peer");
    assert_eq!(error.code.as_deref(), Some("session-unavailable"));

    let (hub, subscription) = hub_with_mention_response(json!({
        "supported": true,
        "items": [{ "id": "tool-1", "label": "Lookup", "insertText": "@lookup" }],
    }));
    let backend = HostMentionToolBackend::new(hub);
    let response = backend
        .call_mention_tool(&mention_request())
        .expect("mention response");
    assert!(response.supported);
    assert_eq!(response.items.as_array().unwrap().len(), 1);
    drop(subscription);

    let (hub, subscription) = hub_with_mention_response(json!({ "supported": false, "items": [] }));
    let backend = HostMentionToolBackend::new(hub);
    let response = backend
        .call_mention_tool(&mention_request())
        .expect("unsupported response");
    assert!(!response.supported);
    drop(subscription);

    let (hub, subscription) = hub_with_mention_response(json!({ "items": [] }));
    let backend = HostMentionToolBackend::new(hub);
    let error = backend
        .call_mention_tool(&mention_request())
        .expect_err("malformed response");
    assert_eq!(error.code.as_deref(), Some("protocol"));
    drop(subscription);
}
