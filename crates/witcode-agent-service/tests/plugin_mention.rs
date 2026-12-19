//! `getPluginMentionItems`：真实 PluginStore 校验 + 会话 mention 后端的
//! 方法级链路测试。覆盖启用/禁用插件、清单 tool 声明、scope/query 参数、
//! 无会话 peer、`supported:false` 与非法 items 的 fail-closed 错误码。

mod common;

use std::path::Path;
use std::sync::{Arc, Mutex};

use common::{args, call_json, ServiceHarness, TestDir};
use serde_json::{json, Value as Json};
use witcode_host::extensions::backend::{HostChannelHub, HostChannelMessage};
use witcode_host::WitcodePaths;
use witcode_rpc::{Channel, Value};

const PLUGIN_ID: &str = "mention-ext@inline";

fn write_mention_plugin(root: &Path, name: &str, tool: &str) {
    let manifest_dir = root.join(".witcode-plugin");
    std::fs::create_dir_all(&manifest_dir).expect("create plugin manifest dir");
    let manifest = json!({
        "name": name,
        "version": "0.1.0",
        "slots": {
            "composer.mention": [
                { "id": "lookup", "target": { "tool": tool } },
            ],
        },
    });
    std::fs::write(
        manifest_dir.join("plugin.json"),
        serde_json::to_vec(&manifest).expect("encode manifest"),
    )
    .expect("write plugin manifest");
}

/// 写入与 HostServices 相同 base 的 user 配置（`{base}/cli/config.json`）。
fn write_user_config(dir: &TestDir, plugin_root: &Path, enabled: Option<bool>) {
    let paths = WitcodePaths::with_base_dir(dir.path().join("data"));
    let path = paths.cli_config_file();
    std::fs::create_dir_all(path.parent().expect("config parent")).expect("create config dir");
    let mut plugins = json!({
        "dirs": [plugin_root.to_string_lossy()],
    });
    if let Some(enabled) = enabled {
        plugins["enabledPlugins"] = json!({ PLUGIN_ID: enabled });
    }
    std::fs::write(
        &path,
        serde_json::to_vec(&json!({ "plugins": plugins })).expect("encode config"),
    )
    .expect("write user config");
}

/// 订阅 session hub，记录收到的请求并返回固定响应。
fn session_peer(
    hub: &Arc<HostChannelHub>,
    response: Json,
) -> (Arc<Mutex<Vec<Json>>>, witcode_extensions::HostSubscription) {
    let calls = Arc::new(Mutex::new(Vec::new()));
    let calls_for_listener = Arc::clone(&calls);
    let hub_for_listener = Arc::clone(hub);
    let subscription = hub.subscribe(Arc::new(move |message| {
        if let HostChannelMessage::Request {
            request_id,
            method,
            params,
        } = message
        {
            calls_for_listener
                .lock()
                .expect("calls lock")
                .push(json!({ "method": method, "params": params }));
            hub_for_listener.respond_ok(request_id, response.clone());
        }
    }));
    (calls, subscription)
}

fn error_code(error: &witcode_rpc::Error) -> String {
    let rpc = error.as_rpc().expect("rpc error");
    rpc.data
        .as_ref()
        .and_then(|data| data.get("code"))
        .and_then(Value::as_str)
        .map(str::to_owned)
        .or_else(|| rpc.code.as_ref().and_then(Value::as_str).map(str::to_owned))
        .unwrap_or_default()
}

async fn call_error(channel: &Channel, params: Json) -> witcode_rpc::Error {
    channel
        .call("getPluginMentionItems", args(vec![params]))
        .await
        .expect_err("getPluginMentionItems must fail")
}

async fn call_error_code(channel: &Channel, params: Json) -> String {
    error_code(&call_error(channel, params).await)
}

fn workspace_path(dir: &TestDir) -> String {
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace).expect("create workspace");
    workspace.to_string_lossy().to_string()
}

fn mention_params(dir: &TestDir, tool: &str, query: &str) -> Json {
    json!({
        "workspacePath": workspace_path(dir),
        "sessionId": "session-1",
        "pluginId": PLUGIN_ID,
        "tool": tool,
        "query": query,
    })
}

#[tokio::test]
async fn mention_items_route_to_the_session_backend_with_real_plugin_store() {
    let dir = TestDir::new("mention-ok");
    let plugin_root = dir.path().join("plugins").join("mention-ext");
    write_mention_plugin(&plugin_root, "mention-ext", "lookup_items");
    write_user_config(&dir, &plugin_root, None);

    let harness = ServiceHarness::new(&dir, None).await;
    let channel = harness.agent();
    let response = json!({
        "supported": true,
        "items": [
            { "id": "item-1", "label": "Lookup one", "description": "first", "insertText": "@one" },
        ],
    });
    let (calls, subscription) = session_peer(harness.host.session_hub(), response);

    let result = call_json(
        &channel,
        "getPluginMentionItems",
        mention_params(&dir, "lookup_items", "one"),
    )
    .await;
    assert_eq!(
        result,
        json!({
            "supported": true,
            "items": [
                { "id": "item-1", "label": "Lookup one", "description": "first", "insertText": "@one" },
            ],
        })
    );

    let calls = calls.lock().expect("calls lock").clone();
    assert_eq!(calls.len(), 1, "session peer must receive one request");
    assert_eq!(calls[0]["method"], json!("mention.callTool"));
    let params = &calls[0]["params"];
    assert_eq!(params["pluginId"], json!(PLUGIN_ID));
    assert_eq!(params["toolId"], json!("lookup_items"));
    assert_eq!(params["query"], json!("one"));
    assert_eq!(params["sessionId"], json!("session-1"));
    assert_eq!(
        params["workspace"]["workspacePath"],
        json!(workspace_path(&dir))
    );

    subscription.dispose();
}

#[tokio::test]
async fn disabled_plugin_is_unavailable_and_never_reaches_the_session() {
    let dir = TestDir::new("mention-disabled");
    let plugin_root = dir.path().join("plugins").join("mention-ext");
    write_mention_plugin(&plugin_root, "mention-ext", "lookup_items");
    write_user_config(&dir, &plugin_root, Some(false));

    let harness = ServiceHarness::new(&dir, None).await;
    let channel = harness.agent();
    let (calls, subscription) =
        session_peer(harness.host.session_hub(), json!({ "supported": false }));

    let code = call_error_code(&channel, mention_params(&dir, "lookup_items", "one")).await;
    assert_eq!(code, "plugin_mention_plugin_unavailable");
    assert!(
        calls.lock().expect("calls lock").is_empty(),
        "disabled plugin must not reach the session"
    );

    subscription.dispose();
}

#[tokio::test]
async fn undeclared_tool_is_rejected_before_the_session_call() {
    let dir = TestDir::new("mention-undeclared");
    let plugin_root = dir.path().join("plugins").join("mention-ext");
    write_mention_plugin(&plugin_root, "mention-ext", "lookup_items");
    write_user_config(&dir, &plugin_root, None);

    let harness = ServiceHarness::new(&dir, None).await;
    let channel = harness.agent();
    let (calls, subscription) =
        session_peer(harness.host.session_hub(), json!({ "supported": false }));

    let code = call_error_code(&channel, mention_params(&dir, "other_tool", "one")).await;
    assert_eq!(code, "plugin_mention_tool_not_found");
    assert!(
        calls.lock().expect("calls lock").is_empty(),
        "undeclared tool must not reach the session"
    );

    subscription.dispose();
}

#[tokio::test]
async fn missing_session_peer_reports_session_unavailable() {
    let dir = TestDir::new("mention-no-session");
    let plugin_root = dir.path().join("plugins").join("mention-ext");
    write_mention_plugin(&plugin_root, "mention-ext", "lookup_items");
    write_user_config(&dir, &plugin_root, None);

    let harness = ServiceHarness::new(&dir, None).await;
    let channel = harness.agent();

    let code = call_error_code(&channel, mention_params(&dir, "lookup_items", "one")).await;
    assert_eq!(code, "session-unavailable");
}

#[tokio::test]
async fn unsupported_from_session_maps_to_supported_false() {
    let dir = TestDir::new("mention-unsupported");
    let plugin_root = dir.path().join("plugins").join("mention-ext");
    write_mention_plugin(&plugin_root, "mention-ext", "lookup_items");
    write_user_config(&dir, &plugin_root, None);

    let harness = ServiceHarness::new(&dir, None).await;
    let channel = harness.agent();
    let (_, subscription) = session_peer(
        harness.host.session_hub(),
        json!({ "supported": false, "items": [] }),
    );

    let result = call_json(
        &channel,
        "getPluginMentionItems",
        mention_params(&dir, "lookup_items", ""),
    )
    .await;
    assert_eq!(result, json!({ "supported": false }));

    subscription.dispose();
}

#[tokio::test]
async fn invalid_items_from_session_are_rejected() {
    let dir = TestDir::new("mention-invalid-items");
    let plugin_root = dir.path().join("plugins").join("mention-ext");
    write_mention_plugin(&plugin_root, "mention-ext", "lookup_items");
    write_user_config(&dir, &plugin_root, None);

    let harness = ServiceHarness::new(&dir, None).await;
    let channel = harness.agent();
    // 缺少必填 label：上游插件提及项 schema 必须拒绝。
    let (_, subscription) = session_peer(
        harness.host.session_hub(),
        json!({ "supported": true, "items": [{ "id": "item-1", "insertText": "@one" }] }),
    );

    let code = call_error_code(&channel, mention_params(&dir, "lookup_items", "one")).await;
    assert_eq!(code, "plugin_mention_result_invalid");

    subscription.dispose();
}

#[tokio::test]
async fn params_are_validated_before_plugin_lookup() {
    let dir = TestDir::new("mention-params");
    let harness = ServiceHarness::new(&dir, None).await;
    let channel = harness.agent();

    let long_tool = "t".repeat(201);
    let params = mention_params(&dir, &long_tool, "one");
    let message = call_error(&channel, params).await.message();
    assert!(
        message.starts_with("invalidParams:"),
        "long tool must be an invalid parameter: {message}"
    );

    let long_query = "q".repeat(1001);
    let params = mention_params(&dir, "lookup_items", &long_query);
    let message = call_error(&channel, params).await.message();
    assert!(
        message.contains("at most 1000 characters"),
        "long query must be an invalid parameter: {message}"
    );

    let mut params = mention_params(&dir, "lookup_items", "one");
    params
        .as_object_mut()
        .expect("params object")
        .remove("sessionId");
    let message = call_error(&channel, params).await.message();
    assert!(
        message.contains("sessionId"),
        "missing sessionId must be an invalid parameter: {message}"
    );

    let mut params = mention_params(&dir, "lookup_items", "one");
    params["query"] = json!(7);
    let message = call_error(&channel, params).await.message();
    assert!(
        message.contains("query must be a string"),
        "non-string query must be an invalid parameter: {message}"
    );
}
