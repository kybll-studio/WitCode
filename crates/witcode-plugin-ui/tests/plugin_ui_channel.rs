use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{json, Value as Json};
use witcode_plugin_ui::{
    bridge_error, ChannelBridgeBackend, McpAppInstance, PluginSandboxRegisterInput,
    PluginUiBridgeBackend, PluginUiCallToolParams, PluginUiCancelToolCallParams,
    PluginUiChannelFuture, PluginUiHostChannel, PluginUiListResourcesParams, PluginUiPluginScope,
    PluginUiPrepareSandboxParams, PluginUiReadResourceParams, PluginUiResourceSubscriptionParams,
    PluginUiWorkspaceTarget,
};
use witcode_rpc::{CancellationTokenSource, Error};

type Respond = Arc<dyn Fn(&str, &Json) -> Result<Json, Error> + Send + Sync>;

struct FakeChannel {
    requests: Mutex<Vec<(String, Json)>>,
    notifications: Mutex<Vec<(String, Json)>>,
    respond: Respond,
    notify_error: Mutex<Option<Error>>,
}

impl FakeChannel {
    fn new(respond: Respond) -> Self {
        Self {
            requests: Mutex::new(Vec::new()),
            notifications: Mutex::new(Vec::new()),
            respond,
            notify_error: Mutex::new(None),
        }
    }
}

impl PluginUiHostChannel for FakeChannel {
    fn request<'a>(&'a self, method: &'a str, params: Json) -> PluginUiChannelFuture<'a, Json> {
        self.requests
            .lock()
            .unwrap()
            .push((method.to_owned(), params.clone()));
        let result = (self.respond)(method, &params);
        Box::pin(async move { result })
    }

    fn notify(&self, method: &str, params: Json) -> Result<(), Error> {
        self.notifications
            .lock()
            .unwrap()
            .push((method.to_owned(), params));
        match self.notify_error.lock().unwrap().clone() {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }
}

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

fn scope() -> PluginUiPluginScope {
    PluginUiPluginScope {
        workspace_path: "/ws".to_owned(),
        workspace_identity: None,
        instance: instance(),
        session_id: "session-1".to_owned(),
        plugin_id: "demo-ext@inline".to_owned(),
        server_name: "weather".to_owned(),
    }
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

fn error_code(error: &Error) -> Option<String> {
    error
        .as_rpc()
        .and_then(|rpc| rpc.code.as_ref())
        .and_then(|code| code.as_str())
        .map(ToOwned::to_owned)
}

fn ok_channel() -> Arc<FakeChannel> {
    Arc::new(FakeChannel::new(Arc::new(
        move |method: &str, params: &Json| {
            let result = match method {
                "openInstance" => instance_json(),
                "recycleInstance" => json!(false),
                "readMcpResource" => json!({
                    "contents": [{
                        "uri": params["uri"],
                        "mimeType": "text/html",
                        "text": "<html>hi</html>",
                    }]
                }),
                "registerSandbox" => json!({
                    "instance": params["instance"].clone(),
                    "sandboxId": "sandbox-1",
                    "initId": 1,
                    "shellUrl": "ui://sandbox/sandbox-1",
                    "partition": "persist:plugin-ui",
                }),
                "callTool" => json!({
                    "content": [{ "type": "text", "text": "tool-ok" }],
                    "isError": false,
                }),
                "readResource" => json!({
                    "contents": [{ "uri": params["uri"], "text": "ok" }]
                }),
                "listResources" => json!({ "resources": [] }),
                "listResourceTemplates" => json!({ "resourceTemplates": [] }),
                "listSurfaces" => json!([]),
                _ => Json::Null,
            };
            Ok(result)
        },
    )))
}

#[tokio::test]
async fn channel_backend_forwards_every_bridge_method() {
    let channel = ok_channel();
    let backend = ChannelBridgeBackend::new(channel.clone());

    let opened = backend
        .open_instance(&prepare_params())
        .await
        .expect("open instance");
    assert_eq!(opened.token, "instance-token");

    backend
        .validate_instance(&scope())
        .await
        .expect("validate instance");
    assert!(!backend.recycle_instance(&scope()).await.expect("recycle"));
    backend.close_instance(&scope()).await.expect("close");

    let read = backend
        .read_mcp_resource(witcode_plugin_ui::PluginUiReadMcpResourceParams {
            scope: scope(),
            uri: "ui://weather/card.html".to_owned(),
        })
        .await
        .expect("read mcp resource");
    assert_eq!(read.contents.len(), 1);

    let handle = backend
        .register_sandbox(register_input())
        .await
        .expect("register sandbox");
    assert_eq!(handle.sandbox_id, "sandbox-1");
    assert_eq!(handle.instance.token, "instance-token");

    let tool = backend
        .call_mcp_tool_for_ui(
            PluginUiCallToolParams {
                scope: scope(),
                tool_name: "lookup".to_owned(),
                arguments: None,
                call_id: "call-1".to_owned(),
            },
            CancellationTokenSource::new().token(),
        )
        .await
        .expect("call tool");
    assert_eq!(tool.content.len(), 1);
    assert_eq!(tool.is_error, Some(false));

    backend
        .cancel_mcp_tool_call_for_ui(&PluginUiCancelToolCallParams {
            scope: scope(),
            call_id: "call-1".to_owned(),
        })
        .await
        .expect("cancel tool call");

    backend
        .read_mcp_resource_for_ui(&PluginUiReadResourceParams {
            scope: scope(),
            uri: "ui://weather/data.json".to_owned(),
        })
        .await
        .expect("read resource");

    let list_params = PluginUiListResourcesParams {
        scope: scope(),
        cursor: None,
    };
    backend
        .list_mcp_resources_for_ui(&list_params)
        .await
        .expect("list resources");
    backend
        .list_mcp_resource_templates_for_ui(&list_params)
        .await
        .expect("list templates");

    let subscription = PluginUiResourceSubscriptionParams {
        scope: scope(),
        scope_id: "scope-1".to_owned(),
        generation: 1,
        uri: "ui://weather/card.html".to_owned(),
    };
    backend
        .subscribe_mcp_resource_for_ui(&subscription)
        .await
        .expect("subscribe");
    backend
        .unsubscribe_mcp_resource_for_ui(&subscription)
        .await
        .expect("unsubscribe");

    backend
        .list_plugin_ui_surfaces(&PluginUiWorkspaceTarget {
            workspace_path: "/ws".to_owned(),
            workspace_identity: None,
        })
        .await
        .expect("list surfaces");

    let requests = channel.requests.lock().unwrap().clone();
    let methods: Vec<&str> = requests.iter().map(|(method, _)| method.as_str()).collect();
    assert_eq!(
        methods,
        vec![
            "openInstance",
            "validateInstance",
            "recycleInstance",
            "closeInstance",
            "readMcpResource",
            "registerSandbox",
            "callTool",
            "readResource",
            "listResources",
            "listResourceTemplates",
            "subscribeResource",
            "unsubscribeResource",
            "listSurfaces",
        ]
    );
    assert_eq!(requests[0].1["scopeId"], "scope-1");
    assert_eq!(requests[5].1["html"], "<html>hi</html>");
    assert_eq!(requests[6].1["toolName"], "lookup");
    assert_eq!(requests[6].1["pluginId"], "demo-ext@inline");

    let notifications = channel.notifications.lock().unwrap().clone();
    assert_eq!(notifications.len(), 1);
    assert_eq!(notifications[0].0, "cancelToolCall");
    assert_eq!(notifications[0].1["callId"], "call-1");
    assert_eq!(notifications[0].1["serverName"], "weather");
}

#[tokio::test]
async fn channel_backend_propagates_errors_and_rejects_bad_results() {
    let failing = Arc::new(FakeChannel::new(Arc::new(
        |_method: &str, _params: &Json| {
            Err(bridge_error(
                "unavailable",
                "Plugin UI sandbox host is not connected",
            ))
        },
    )));
    let backend = ChannelBridgeBackend::new(failing.clone());
    let error = backend
        .open_instance(&prepare_params())
        .await
        .expect_err("unavailable backend must fail");
    assert_eq!(error_code(&error).as_deref(), Some("unavailable"));

    failing.notify_error.lock().unwrap().replace(bridge_error(
        "unavailable",
        "no plugin-ui peer is connected",
    ));
    let error = backend
        .cancel_mcp_tool_call_for_ui(&PluginUiCancelToolCallParams {
            scope: scope(),
            call_id: "call-1".to_owned(),
        })
        .await
        .expect_err("notification delivery failure must surface");
    assert_eq!(error_code(&error).as_deref(), Some("unavailable"));

    let malformed = Arc::new(FakeChannel::new(Arc::new(
        |_method: &str, _params: &Json| Ok(json!({ "bogus": true })),
    )));
    let backend = ChannelBridgeBackend::new(malformed);
    let error = backend
        .open_instance(&prepare_params())
        .await
        .expect_err("malformed result must fail");
    assert_eq!(error_code(&error).as_deref(), Some("protocol_error"));
}

struct HangingChannel {
    notifications: Arc<Mutex<Vec<(String, Json)>>>,
    requests: Arc<AtomicUsize>,
}

impl PluginUiHostChannel for HangingChannel {
    fn request<'a>(&'a self, _method: &'a str, _params: Json) -> PluginUiChannelFuture<'a, Json> {
        self.requests.fetch_add(1, Ordering::SeqCst);
        Box::pin(std::future::pending::<Result<Json, Error>>())
    }

    fn notify(&self, method: &str, params: Json) -> Result<(), Error> {
        self.notifications
            .lock()
            .unwrap()
            .push((method.to_owned(), params));
        Ok(())
    }
}

#[tokio::test]
async fn channel_backend_forwards_cancellation_as_notification() {
    let notifications = Arc::new(Mutex::new(Vec::new()));
    let requests = Arc::new(AtomicUsize::new(0));
    let backend = Arc::new(ChannelBridgeBackend::new(Arc::new(HangingChannel {
        notifications: Arc::clone(&notifications),
        requests: Arc::clone(&requests),
    })));
    let source = CancellationTokenSource::new();
    let token = source.token();
    let params = PluginUiCallToolParams {
        scope: scope(),
        tool_name: "lookup".to_owned(),
        arguments: None,
        call_id: "call-9".to_owned(),
    };
    let handle = tokio::spawn(async move { backend.call_mcp_tool_for_ui(params, token).await });
    let mut started = false;
    for _ in 0..100 {
        if requests.load(Ordering::SeqCst) == 1 {
            started = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert!(started, "tool call did not reach the channel");
    source.cancel();
    let error = handle.await.expect("join").expect_err("must abort");
    assert!(error.message().contains("cancelled"), "{}", error.message());
    let notifications = notifications.lock().unwrap().clone();
    assert_eq!(notifications.len(), 1);
    assert_eq!(notifications[0].0, "cancelToolCall");
    assert_eq!(notifications[0].1["callId"], "call-9");
}
