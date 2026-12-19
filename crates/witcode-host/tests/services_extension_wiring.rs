//! services 级接线测试：`HostServices` 生产装配必须把
//! [`HostExtensionBackends`] 注入 `extensions` / `gen-ui` / `plugin-ui-bridge`，
//! 而不是保留 `unavailable` 空桩。
//!
//! 断言点的选择原则：未接线（None）与已接线（真实 hub / registrar）在这几条
//! 路径上给出的错误/行为可区分，且全部 fail-closed：
//!
//! - `executeCommand` 在“已连接但不回复”的 peer 下必须走 hub 超时，而不是
//!   空桩的 `extension host is not connected`；
//! - `gen-ui.prepareSandbox` 必须走到 `plugin-ui` hub 的 `sandbox.register`；
//! - `plugin-ui-bridge` 资源读取仍走宿主 MCP runtime（实例未登记 →
//!   `mcp_ui_instance_not_registered`），UI 工具调用走 channel（无 peer →
//!   明确的缺监听者错误）。

use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{json, Value as Json};
use witcode_extensions::{ExtensionHostState, MentionToolRequest};
use witcode_host::extensions::backend::{HostChannelMessage, HostExtensionBackends};
use witcode_host::{HostOptions, HostServices, WitcodePaths};
use witcode_plugin_ui::{
    GenUiPrepareParams, McpAppInstance, PluginUiCallToolParams, PluginUiPluginScope,
    PluginUiReadResourceParams,
};

fn build_services(dir: &std::path::Path) -> HostServices {
    let paths = WitcodePaths::with_base_dir(dir);
    HostServices::with_options(
        HostOptions::new(paths).with_client_endpoint_origin("http://127.0.0.1:9"),
    )
    .expect("host services")
}

fn rpc_error_code(error: &witcode_rpc::Error) -> Option<String> {
    error
        .as_rpc()
        .and_then(|rpc| rpc.code.as_ref())
        .and_then(|code| code.as_str())
        .map(ToOwned::to_owned)
}

fn plugin_ui_scope() -> PluginUiPluginScope {
    PluginUiPluginScope {
        workspace_path: "/ws".to_owned(),
        workspace_identity: None,
        instance: McpAppInstance {
            runtime_id: "runtime-1".to_owned(),
            generation: 1,
            app_identity: "a".repeat(64),
            token: "instance-token".to_owned(),
        },
        session_id: "session-1".to_owned(),
        plugin_id: "demo-ext@inline".to_owned(),
        server_name: "plugin:demo-ext@inline:weather".to_owned(),
    }
}

#[tokio::test]
async fn host_services_wires_extension_backends_to_real_hubs() {
    let dir = tempfile::tempdir().expect("tempdir");
    let services = build_services(dir.path());

    // runtime 的 backend 必须就是 HostServices 暴露的真实 gateway：attach 后
    // 状态变为 Running；未接线的 `UnavailableExtensionHostBackend` 永远不会
    // 进入 Running。
    services
        .extension_backends
        .extension_host
        .attach(3)
        .expect("attach extension host supervisor");
    assert_eq!(
        services.extension_services.runtime.backend().status().state,
        ExtensionHostState::Running
    );

    // ExtensionOptions 注入的 sandbox / mention 后端必须存在且可调用。
    let sandbox = services
        .extension_services
        .runtime
        .sandbox_registrar()
        .expect("sandbox registrar must be wired");
    let mention = services
        .extension_services
        .runtime
        .mention_tools()
        .expect("mention tool backend must be wired");

    // 已连接但不回复的扩展宿主 peer：executeCommand 必须真正走 hub 并按 hub
    // 超时失败（明确错误），而不是返回未接线空桩的 “extension host is not
    // connected”。
    services
        .extension_backends
        .extension_host_hub
        .set_timeout(Duration::from_millis(50));
    let _silent_peer = services
        .extension_backends
        .extension_host_hub
        .subscribe(Arc::new(|_message| {}));
    let error = services
        .extension_services
        .runtime
        .backend()
        .execute_command(&json!({
            "commandId": "demo-ext@inline/hello",
            "scope": { "kind": "app" },
        }))
        .expect_err("a silent peer must time out");
    assert_eq!(error.code.as_deref(), Some("timeout"));
    assert!(error.message.contains("extension.executeCommand"));

    // sandbox registrar：无桌面 peer 时返回 plugin-ui hub 的明确缺监听者错误。
    let error = sandbox
        .register_sandbox(&json!({ "contentKind": "extension" }))
        .expect_err("no sandbox peer is connected");
    assert_eq!(error.code.as_deref(), Some("unavailable"));
    assert!(error.message.contains("no plugin-ui peer is connected"));

    // mention backend：无 session peer 时明确 session-unavailable。
    let error = mention
        .call_mention_tool(&MentionToolRequest {
            plugin_id: "demo-ext@inline".to_owned(),
            tool_id: "demo-ext@inline/lookup".to_owned(),
            query: "he".to_owned(),
            session_id: "session-1".to_owned(),
            workspace_path: "/ws".to_owned(),
            workspace_identity: None,
        })
        .expect_err("no session peer is connected");
    assert_eq!(error.code.as_deref(), Some("session-unavailable"));
    assert!(error.message.contains("no session-agent peer is connected"));
}

#[tokio::test]
async fn host_services_injects_gen_ui_sandbox_registrar() {
    let dir = tempfile::tempdir().expect("tempdir");
    let services = build_services(dir.path());

    let calls = Arc::new(Mutex::new(Vec::<(String, Json)>::new()));
    let calls_for_listener = Arc::clone(&calls);
    let hub = Arc::clone(services.plugin_ui_hub());
    let hub_for_listener = Arc::clone(&hub);
    let subscription = hub.subscribe(Arc::new(move |message| {
        let HostChannelMessage::Request {
            request_id,
            method,
            params,
        } = message
        else {
            return;
        };
        calls_for_listener
            .lock()
            .unwrap()
            .push((method.clone(), params.clone()));
        if method == "sandbox.register" {
            hub_for_listener.respond_ok(
                request_id,
                json!({
                    "instance": params["instance"].clone(),
                    "sandboxId": "sandbox-gen-ui",
                    "initId": 1,
                    "shellUrl": "ui://sandbox/gen-ui",
                    "partition": "persist:plugin-ui",
                }),
            );
        } else {
            hub_for_listener.respond_err(
                request_id,
                "method_not_found",
                format!("unexpected method: {method}"),
            );
        }
    }));

    let handle = services
        .gen_ui_service
        .prepare_sandbox(GenUiPrepareParams {
            workspace_path: "/ws".to_owned(),
            workspace_identity: None,
            session_id: "session-1".to_owned(),
            path: "/ws/report-widget.html".to_owned(),
            html: "<div>chart</div>".to_owned(),
            owner_web_contents_id: 7,
            instance_key: "gen-ui:widget-1".to_owned(),
        })
        .await
        .expect("gen-ui prepareSandbox must reach the injected registrar");
    assert_eq!(handle.sandbox_id, "sandbox-gen-ui");
    assert_eq!(
        handle.instance.runtime_id,
        services.gen_ui_service.runtime_id()
    );

    let calls = calls.lock().unwrap().clone();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].0, "sandbox.register");
    assert_eq!(calls[0].1["contentKind"], "gen-ui");
    drop(subscription);
}

#[tokio::test]
async fn host_services_plugin_ui_bridge_composes_mcp_resources_with_channel_tools() {
    let dir = tempfile::tempdir().expect("tempdir");
    let services = build_services(dir.path());
    let scope = plugin_ui_scope();

    // 资源读取仍走宿主 MCP runtime：实例未在 agent 侧登记时返回明确的 MCP
    // 归属错误，而不是 channel 的缺监听者错误，也不是空桩默认的
    // “resource reads are unavailable”。
    let error = services
        .plugin_ui_bridge_service
        .read_resource(&PluginUiReadResourceParams {
            scope: scope.clone(),
            uri: "ui://weather/data.json".to_owned(),
        })
        .await
        .expect_err("unregistered MCP App instance must be rejected");
    assert_eq!(
        rpc_error_code(&error).as_deref(),
        Some("mcp_ui_instance_not_registered")
    );

    // UI 工具调用走 plugin-ui channel：没有桌面 peer 时返回明确的缺监听者
    // 错误；调用只做转发，不在此处伪造结果，审批语义保持不变。
    let error = services
        .plugin_ui_bridge_service
        .call_tool(PluginUiCallToolParams {
            scope,
            tool_name: "lookup".to_owned(),
            arguments: None,
            call_id: "call-1".to_owned(),
        })
        .await
        .expect_err("no plugin-ui peer is connected");
    assert_eq!(rpc_error_code(&error).as_deref(), Some("unavailable"));
    assert!(error.message().contains("no plugin-ui peer is connected"));
    assert_eq!(
        services.plugin_ui_bridge_service.pending_tool_call_count(),
        0
    );
}

#[test]
fn host_services_extension_backends_are_shared_through_accessors() {
    let dir = tempfile::tempdir().expect("tempdir");
    let paths = WitcodePaths::with_base_dir(dir.path());
    let services = HostServices::with_options(
        HostOptions::new(paths).with_client_endpoint_origin("http://127.0.0.1:9"),
    )
    .expect("host services");

    // 访问器与 `extension_backends` 字段必须指向同一组 hub / gateway，
    // src-tauri IPC 后续挂载 peer 时不会出现两套连接。
    let backends: &HostExtensionBackends = &services.extension_backends;
    assert!(Arc::ptr_eq(
        services.plugin_ui_hub(),
        &backends.plugin_ui_hub
    ));
    assert!(Arc::ptr_eq(
        services.extension_host_hub(),
        &backends.extension_host_hub
    ));
    assert!(Arc::ptr_eq(services.session_hub(), &backends.session_hub));
    assert!(Arc::ptr_eq(
        services.extension_host(),
        &backends.extension_host
    ));
}
