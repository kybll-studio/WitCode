//! plugin-ui sampling / app-tools 的 agent-service 方法级链路测试。
//!
//! 固定两类事实：
//! - 默认服务（host `new()`）fail-closed：sampling 返回明确 unavailable，
//!   取消返回 `{cancelled:false}`；app-tools 注册表仍真实工作，但模型侧
//!   未同步（无 apply_tools 后端）。
//! - 注入后端后，agent-service 的参数转发、响应返回与 app-tools
//!   注册/发布/认领/回填生命周期完整。

mod common;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use common::{args, call_json, ServiceHarness, TestDir};
use serde_json::{json, Map, Value as Json};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use witcode_plugin_ui::{
    AppToolInvocation, McpAppProvidedToolDefinition, McpAppsAppToolCallRequest,
    McpAppsSamplingContent, McpAppsSamplingResult, PluginUiAppToolCallTarget,
    PluginUiAppToolsBackend, PluginUiAppToolsService, PluginUiBridgeBackend, PluginUiBridgeService,
    PluginUiCancelCallResult, PluginUiFuture, PluginUiPluginScope, PluginUiSamplingBackend,
    PluginUiSamplingInstanceValidator, PluginUiSamplingOptions, PluginUiSamplingParams,
    PluginUiSamplingService,
};
use witcode_rpc::{CancellationToken, Value};

const INSTANCE_TOKEN: &str = "tok-1";

fn sampling_with_validator(
    backend: Arc<dyn PluginUiSamplingBackend>,
    bridge: &Arc<PluginUiBridgeService>,
) -> Arc<PluginUiSamplingService> {
    Arc::new(PluginUiSamplingService::with_options(
        PluginUiSamplingOptions {
            backend: Some(backend),
            timeout: PluginUiSamplingOptions::default().timeout,
            validator: Some(Arc::clone(bridge) as Arc<dyn PluginUiSamplingInstanceValidator>),
        },
    ))
}

fn instance_json() -> Json {
    json!({
        "runtimeId": "runtime-1",
        "generation": 1,
        "appIdentity": "a".repeat(64),
        "token": INSTANCE_TOKEN,
    })
}

fn sampling_params(operation_id: &str) -> Json {
    json!({
        "workspacePath": "/ws",
        "sessionId": "sess-1",
        "pluginId": "plugin-1",
        "serverName": "server-1",
        "instance": instance_json(),
        "operationId": operation_id,
        "request": {
            "messages": [
                { "role": "user", "content": { "type": "text", "text": "hello" } },
            ],
            "maxTokens": 64,
        },
    })
}

fn cancel_params(operation_id: &str) -> Json {
    json!({
        "workspacePath": "/ws",
        "sessionId": "sess-1",
        "pluginId": "plugin-1",
        "serverName": "server-1",
        "instance": instance_json(),
        "operationId": operation_id,
    })
}

fn scope_params() -> Json {
    json!({
        "workspacePath": "/ws",
        "sessionId": "sess-1",
        "pluginId": "plugin-1",
        "serverName": "server-1",
        "instance": instance_json(),
    })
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

/// Bridge backend mirroring the host registry checks: accepts only the exact
/// registered scope, and can be flipped to simulate a closed instance or a
/// disabled plugin.
#[derive(Default)]
struct ScopeValidatingBridge {
    closed: AtomicBool,
    disabled: AtomicBool,
    recycle_closes: AtomicBool,
    close_calls: AtomicUsize,
    recycle_calls: AtomicUsize,
    validations: AtomicUsize,
}

impl PluginUiBridgeBackend for ScopeValidatingBridge {
    fn validate_instance(&self, scope: &PluginUiPluginScope) -> PluginUiFuture<'_, ()> {
        if let Err(error) = scope.validate() {
            return Box::pin(async move { Err(error) });
        }
        self.validations.fetch_add(1, Ordering::SeqCst);
        if self.disabled.load(Ordering::SeqCst) {
            return Box::pin(async {
                Err(witcode_plugin_ui::bridge_error(
                    "mcp_ui_server_forbidden",
                    "Plugin `plugin-1` is disabled",
                ))
            });
        }
        if self.closed.load(Ordering::SeqCst) {
            return Box::pin(async {
                Err(witcode_plugin_ui::bridge_error(
                    "mcp_ui_instance_not_registered",
                    "MCP App instance was closed",
                ))
            });
        }
        if scope.instance.token != INSTANCE_TOKEN {
            return Box::pin(async {
                Err(witcode_plugin_ui::bridge_error(
                    "mcp_ui_instance_not_registered",
                    "MCP App instance is not registered for this scope",
                ))
            });
        }
        if scope.workspace_path != "/ws"
            || scope.session_id != "sess-1"
            || scope.plugin_id != "plugin-1"
            || scope.server_name != "server-1"
        {
            return Box::pin(async {
                Err(witcode_plugin_ui::bridge_error(
                    "mcp_ui_instance_not_registered",
                    "MCP App instance is not registered for this workspace/session/plugin/server scope",
                ))
            });
        }
        Box::pin(async { Ok(()) })
    }

    fn close_instance(&self, scope: &PluginUiPluginScope) -> PluginUiFuture<'_, ()> {
        if let Err(error) = scope.validate() {
            return Box::pin(async move { Err(error) });
        }
        self.close_calls.fetch_add(1, Ordering::SeqCst);
        self.closed.store(true, Ordering::SeqCst);
        Box::pin(async { Ok(()) })
    }

    fn recycle_instance(&self, scope: &PluginUiPluginScope) -> PluginUiFuture<'_, bool> {
        if let Err(error) = scope.validate() {
            return Box::pin(async move { Err(error) });
        }
        self.recycle_calls.fetch_add(1, Ordering::SeqCst);
        if self.recycle_closes.load(Ordering::SeqCst) {
            self.closed.store(true, Ordering::SeqCst);
            Box::pin(async { Ok(true) })
        } else {
            Box::pin(async { Ok(false) })
        }
    }
}

#[derive(Default)]
struct SamplingState {
    sample_count: usize,
    last_operation_id: Option<String>,
    last_session_id: Option<String>,
    last_max_tokens: Option<i64>,
    wait_cancel: bool,
    cancel_count: usize,
    last_cancel_id: Option<String>,
}

struct MockSamplingBackend {
    state: Arc<Mutex<SamplingState>>,
}

impl MockSamplingBackend {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            state: Arc::new(Mutex::new(SamplingState::default())),
        })
    }

    fn with_state<T>(&self, run: impl FnOnce(&mut SamplingState) -> T) -> T {
        run(&mut self.state.lock().expect("sampling state lock"))
    }

    fn set_wait_cancel(&self, wait_cancel: bool) {
        self.state.lock().expect("sampling state lock").wait_cancel = wait_cancel;
    }
}

impl PluginUiSamplingBackend for MockSamplingBackend {
    fn sample(
        &self,
        params: PluginUiSamplingParams,
        cancellation: CancellationToken,
    ) -> PluginUiFuture<'_, McpAppsSamplingResult> {
        let state = Arc::clone(&self.state);
        Box::pin(async move {
            let wait_cancel = {
                let mut guard = state.lock().expect("sampling state lock");
                guard.sample_count += 1;
                guard.last_operation_id = Some(params.operation_id.clone());
                guard.last_session_id = Some(params.scope.session_id.clone());
                guard.last_max_tokens = Some(params.request.max_tokens);
                guard.wait_cancel
            };
            let result = McpAppsSamplingResult {
                role: "assistant".to_owned(),
                model: "mock-model".to_owned(),
                content: McpAppsSamplingContent {
                    kind: "text".to_owned(),
                    text: "sampled".to_owned(),
                },
                stop_reason: "end_turn".to_owned(),
            };
            if wait_cancel {
                tokio::select! {
                    _ = cancellation.cancelled() => Err(witcode_rpc::Error::new("backend cancelled")),
                    _ = tokio::time::sleep(Duration::from_secs(30)) => Ok(result),
                }
            } else {
                Ok(result)
            }
        })
    }

    fn cancel_sampling(
        &self,
        params: &witcode_plugin_ui::PluginUiCancelSamplingParams,
    ) -> PluginUiFuture<'_, PluginUiCancelCallResult> {
        let state = Arc::clone(&self.state);
        let operation_id = params.operation_id.clone();
        Box::pin(async move {
            let mut guard = state.lock().expect("sampling state lock");
            guard.cancel_count += 1;
            guard.last_cancel_id = Some(operation_id);
            Ok(PluginUiCancelCallResult { cancelled: true })
        })
    }
}

#[derive(Default)]
struct AppToolsState {
    applied: Vec<(String, Vec<McpAppProvidedToolDefinition>)>,
    published: Vec<(String, String, McpAppsAppToolCallRequest)>,
}

struct MockAppToolsBackend {
    state: Arc<Mutex<AppToolsState>>,
}

impl MockAppToolsBackend {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            state: Arc::new(Mutex::new(AppToolsState::default())),
        })
    }

    fn with_state<T>(&self, run: impl FnOnce(&mut AppToolsState) -> T) -> T {
        run(&mut self.state.lock().expect("app tools state lock"))
    }
}

impl PluginUiAppToolsBackend for MockAppToolsBackend {
    fn apply_tools(
        &self,
        session_id: &str,
        definitions: &[McpAppProvidedToolDefinition],
    ) -> Option<Vec<String>> {
        let mut guard = self.state.lock().expect("app tools state lock");
        guard
            .applied
            .push((session_id.to_owned(), definitions.to_vec()));
        Some(
            definitions
                .iter()
                .map(|definition| definition.model_name.clone())
                .collect(),
        )
    }

    fn publish_call(
        &self,
        session_id: &str,
        _target: &PluginUiAppToolCallTarget,
        call: &McpAppsAppToolCallRequest,
    ) {
        self.state
            .lock()
            .expect("app tools state lock")
            .published
            .push((session_id.to_owned(), call.call_id.clone(), call.clone()));
    }
}

fn register_params() -> Json {
    json!({
        "workspacePath": "/ws",
        "sessionId": "sess-1",
        "pluginId": "plugin-1",
        "serverName": "srv",
        "instance": instance_json(),
        "scopeId": INSTANCE_TOKEN,
        "generation": 1,
        "tools": [
            {
                "name": "echo",
                "inputSchema": { "type": "object", "properties": {} },
            },
        ],
    })
}

fn instance_params() -> Json {
    json!({
        "workspacePath": "/ws",
        "sessionId": "sess-1",
        "pluginId": "plugin-1",
        "serverName": "srv",
        "instance": instance_json(),
        "scopeId": INSTANCE_TOKEN,
        "generation": 1,
    })
}

fn call_params(call_id: &str) -> Json {
    let mut params = instance_params();
    params["callId"] = json!(call_id);
    params
}

fn resolve_params(call_id: &str) -> Json {
    let mut params = call_params(call_id);
    params["result"] = json!({
        "content": [{ "type": "text", "text": "ok" }],
    });
    params
}

#[tokio::test]
async fn sampling_defaults_fail_closed_without_a_backend() {
    let dir = TestDir::new("sampling-default");
    let harness = ServiceHarness::new(&dir, None).await;
    let channel = harness.agent();

    // Without a bridge/token backend the scope cannot be validated, so both
    // sample and cancel fail closed at the instance-validation boundary.
    let error = channel
        .call("sampleMcpApp", args(vec![sampling_params("op-1")]))
        .await
        .expect_err("sampling without backend must fail");
    assert_eq!(error_code(&error), "unavailable");
    assert!(
        error
            .message()
            .contains("instance validation is unavailable"),
        "unexpected error: {}",
        error.message()
    );

    let cancel_error = channel
        .call("cancelMcpAppSampling", args(vec![cancel_params("op-1")]))
        .await
        .expect_err("cancel without validated instance must fail");
    assert_eq!(error_code(&cancel_error), "unavailable");
}

#[tokio::test]
async fn sampling_without_sampling_backend_fails_closed_after_validation() {
    let dir = TestDir::new("sampling-no-backend");
    let bridge = Arc::new(PluginUiBridgeService::with_backend(Arc::new(
        ScopeValidatingBridge::default(),
    )));
    let sampling = Arc::new(PluginUiSamplingService::with_options(
        PluginUiSamplingOptions {
            backend: None,
            timeout: PluginUiSamplingOptions::default().timeout,
            validator: Some(Arc::clone(&bridge) as Arc<dyn PluginUiSamplingInstanceValidator>),
        },
    ));
    let harness =
        ServiceHarness::with_plugin_ui_bridge(&dir, Some(bridge), Some(sampling), None).await;
    let channel = harness.agent();

    let error = channel
        .call("sampleMcpApp", args(vec![sampling_params("op-1")]))
        .await
        .expect_err("sampling without sampling backend must fail");
    assert_eq!(error_code(&error), "unavailable");
    assert_eq!(
        error.message(),
        "Plugin UI sampling is unavailable in this runtime"
    );

    let cancelled = call_json(&channel, "cancelMcpAppSampling", cancel_params("op-1")).await;
    assert_eq!(cancelled, json!({ "cancelled": false }));
}

#[tokio::test]
async fn open_mcp_ui_instance_validates_scope_and_prepare_params() {
    let dir = TestDir::new("open-invalid-params");
    let harness = ServiceHarness::with_plugin_ui_bridge(&dir, None, None, None).await;
    let channel = harness.agent();
    let mut params = json!({
        "workspacePath": "/ws",
        "sessionId": "sess-1",
        "pluginId": "plugin-1",
        "serverName": "plugin:plugin-1:server-1",
        "scopeId": "",
        "resourceUri": "ui://plugin-1/app.html",
        "ownerWebContentsId": 7,
    });

    // Empty scopeId is rejected by `PluginUiPrepareSandboxParams::validate`
    // before the bridge backend is touched.
    let error = channel
        .call("openMcpUiInstance", args(vec![params.clone()]))
        .await
        .expect_err("empty scopeId must be rejected");
    assert!(
        error.message().contains("invalid openMcpUiInstance params"),
        "unexpected error: {}",
        error.message()
    );
    assert!(
        error.message().contains("scopeId"),
        "unexpected error: {}",
        error.message()
    );

    // Missing required prepare fields fail deserialization as invalid params.
    let map = params.as_object_mut().expect("object");
    map.remove("resourceUri");
    let error = channel
        .call("openMcpUiInstance", args(vec![params]))
        .await
        .expect_err("missing resourceUri must be rejected");
    assert!(
        error.message().contains("invalid openMcpUiInstance params"),
        "unexpected error: {}",
        error.message()
    );
}

#[tokio::test]
async fn sampling_forwards_params_and_returns_the_backend_result() {
    let dir = TestDir::new("sampling-forward");
    let backend = MockSamplingBackend::new();
    let bridge = Arc::new(PluginUiBridgeService::with_backend(Arc::new(
        ScopeValidatingBridge::default(),
    )));
    let sampling = sampling_with_validator(backend.clone(), &bridge);
    let harness =
        ServiceHarness::with_plugin_ui_bridge(&dir, Some(bridge), Some(sampling), None).await;
    let channel = harness.agent();

    let result = call_json(&channel, "sampleMcpApp", sampling_params("op-42")).await;
    assert_eq!(
        result,
        json!({
            "role": "assistant",
            "model": "mock-model",
            "content": { "type": "text", "text": "sampled" },
            "stopReason": "end_turn",
        })
    );
    backend.with_state(|state| {
        assert_eq!(state.sample_count, 1);
        assert_eq!(state.last_operation_id.as_deref(), Some("op-42"));
        assert_eq!(state.last_session_id.as_deref(), Some("sess-1"));
        assert_eq!(state.last_max_tokens, Some(64));
    });

    let cancelled = call_json(&channel, "cancelMcpAppSampling", cancel_params("op-42")).await;
    assert_eq!(cancelled, json!({ "cancelled": true }));
    backend.with_state(|state| {
        assert_eq!(state.cancel_count, 1);
        assert_eq!(state.last_cancel_id.as_deref(), Some("op-42"));
    });
}

#[tokio::test]
async fn sampling_rejects_forged_unregistered_closed_or_disabled_instances() {
    let dir = TestDir::new("sampling-scope");
    let backend = MockSamplingBackend::new();
    let bridge_state = Arc::new(ScopeValidatingBridge::default());
    let bridge = Arc::new(PluginUiBridgeService::with_backend(bridge_state.clone()));
    let sampling = sampling_with_validator(backend.clone(), &bridge);
    let harness =
        ServiceHarness::with_plugin_ui_bridge(&dir, Some(bridge), Some(sampling), None).await;
    let channel = harness.agent();

    // The exact registered scope succeeds: agent-service pre-validation,
    // sampling start validation and the final result re-validation.
    call_json(&channel, "sampleMcpApp", sampling_params("op-valid")).await;
    assert_eq!(bridge_state.validations.load(Ordering::SeqCst), 3);

    // Unregistered token is rejected before any sampling backend call.
    let mut forged_token = sampling_params("op-forged-token");
    forged_token["instance"]["token"] = json!("tok-forged");
    let error = channel
        .call("sampleMcpApp", args(vec![forged_token]))
        .await
        .expect_err("forged token must be rejected");
    assert_eq!(error_code(&error), "mcp_ui_instance_not_registered");
    assert_eq!(backend.with_state(|state| state.sample_count), 1);

    // Forged session id (cross-session scope) is rejected.
    let mut forged_session = sampling_params("op-forged-session");
    forged_session["sessionId"] = json!("sess-other");
    let error = channel
        .call("sampleMcpApp", args(vec![forged_session]))
        .await
        .expect_err("forged session must be rejected");
    assert_eq!(error_code(&error), "mcp_ui_instance_not_registered");
    assert_eq!(backend.with_state(|state| state.sample_count), 1);

    // Closed instance is rejected for both sample and cancel.
    bridge_state.closed.store(true, Ordering::SeqCst);
    let error = channel
        .call("sampleMcpApp", args(vec![sampling_params("op-closed")]))
        .await
        .expect_err("closed instance must be rejected");
    assert_eq!(error_code(&error), "mcp_ui_instance_not_registered");
    let error = channel
        .call(
            "cancelMcpAppSampling",
            args(vec![cancel_params("op-closed")]),
        )
        .await
        .expect_err("closed instance cancel must be rejected");
    assert_eq!(error_code(&error), "mcp_ui_instance_not_registered");
    assert_eq!(backend.with_state(|state| state.sample_count), 1);
    assert_eq!(backend.with_state(|state| state.cancel_count), 0);

    // Disabled plugin is rejected.
    bridge_state.closed.store(false, Ordering::SeqCst);
    bridge_state.disabled.store(true, Ordering::SeqCst);
    let error = channel
        .call("sampleMcpApp", args(vec![sampling_params("op-disabled")]))
        .await
        .expect_err("disabled plugin must be rejected");
    assert_eq!(error_code(&error), "mcp_ui_server_forbidden");
    assert_eq!(backend.with_state(|state| state.sample_count), 1);
}

#[tokio::test]
async fn close_and_recycle_invalidate_sampling_and_abort_inflight_calls() {
    let dir = TestDir::new("sampling-close-recycle");
    let backend = MockSamplingBackend::new();
    let bridge_state = Arc::new(ScopeValidatingBridge::default());
    let bridge = Arc::new(PluginUiBridgeService::with_backend(bridge_state.clone()));
    let sampling = sampling_with_validator(backend.clone(), &bridge);
    let harness = ServiceHarness::with_plugin_ui_bridge(
        &dir,
        Some(bridge),
        Some(Arc::clone(&sampling)),
        None,
    )
    .await;
    let channel = harness.agent();

    // closeMcpUiInstance aborts an in-flight sampling call and retires its ledger.
    backend.set_wait_cancel(true);
    let channel_for_call = channel.clone();
    let active = tokio::spawn(async move {
        channel_for_call
            .call(
                "sampleMcpApp",
                args(vec![sampling_params("op-close-active")]),
            )
            .await
    });
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while backend.with_state(|state| state.sample_count) == 0 {
        assert!(
            tokio::time::Instant::now() < deadline,
            "sampling call did not reach the backend"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(sampling.active_operation_count(), 1);

    call_json(&channel, "closeMcpUiInstance", scope_params()).await;
    let error = active
        .await
        .expect("sample task joins")
        .expect_err("close must abort in-flight sampling");
    assert_eq!(error.message(), "Sampling cancelled");
    assert_eq!(sampling.active_operation_count(), 0);
    assert_eq!(sampling.ledger_count(), 0);
    assert_eq!(sampling.tracked_operation_count(), 0);
    assert_eq!(bridge_state.close_calls.load(Ordering::SeqCst), 1);

    // The closed instance is rejected at validation and cannot grow a ledger.
    let error = channel
        .call(
            "sampleMcpApp",
            args(vec![sampling_params("op-closed-after")]),
        )
        .await
        .expect_err("closed instance must be rejected");
    assert_eq!(error_code(&error), "mcp_ui_instance_not_registered");
    assert_eq!(sampling.ledger_count(), 0);
    assert_eq!(sampling.tracked_operation_count(), 0);

    // Recycle returning false must NOT invalidate the sampling ledger.
    bridge_state.closed.store(false, Ordering::SeqCst);
    backend.set_wait_cancel(false);
    call_json(
        &channel,
        "sampleMcpApp",
        sampling_params("op-before-recycle"),
    )
    .await;
    assert_eq!(sampling.ledger_count(), 1);
    assert_eq!(sampling.tracked_operation_count(), 1);
    let recycled = call_json(&channel, "recycleMcpUiInstance", scope_params()).await;
    assert_eq!(recycled, json!(false));
    assert_eq!(sampling.ledger_count(), 1);
    assert_eq!(sampling.tracked_operation_count(), 1);

    // Recycle returning true aborts in-flight sampling and retires the ledger.
    bridge_state.closed.store(false, Ordering::SeqCst);
    bridge_state.recycle_closes.store(true, Ordering::SeqCst);
    backend.set_wait_cancel(true);
    let sample_count_before = backend.with_state(|state| state.sample_count);
    let channel_for_call = channel.clone();
    let active = tokio::spawn(async move {
        channel_for_call
            .call(
                "sampleMcpApp",
                args(vec![sampling_params("op-recycle-active")]),
            )
            .await
    });
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while backend.with_state(|state| state.sample_count) == sample_count_before {
        assert!(
            tokio::time::Instant::now() < deadline,
            "recycle sampling call did not reach the backend"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(sampling.active_operation_count(), 1);

    let recycled = call_json(&channel, "recycleMcpUiInstance", scope_params()).await;
    assert_eq!(recycled, json!(true));
    let error = active
        .await
        .expect("sample task joins")
        .expect_err("recycle must abort in-flight sampling");
    assert_eq!(error.message(), "Sampling cancelled");
    assert_eq!(sampling.active_operation_count(), 0);
    assert_eq!(sampling.ledger_count(), 0);
    assert_eq!(sampling.tracked_operation_count(), 0);
    assert_eq!(bridge_state.recycle_calls.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn app_tools_registry_works_without_a_runtime_backend() {
    let dir = TestDir::new("app-tools-default");
    let harness = ServiceHarness::new(&dir, None).await;
    let channel = harness.agent();

    let registered = call_json(&channel, "registerAppToolsForUi", register_params()).await;
    assert_eq!(
        registered,
        json!({ "tools": [{ "name": "echo", "modelName": "app__srv__echo" }] })
    );

    // 没有 host 侧的模型调用入口，claim/resolve 只能返回 accepted:false，
    // 不会伪造一次成功的 App 工具调用。
    let claimed = call_json(&channel, "claimAppToolCallForUi", call_params("call-1")).await;
    assert_eq!(claimed, json!({ "accepted": false }));
    let resolved = call_json(
        &channel,
        "resolveAppToolCallForUi",
        resolve_params("call-1"),
    )
    .await;
    assert_eq!(resolved, json!({ "accepted": false }));

    let unregistered = call_json(&channel, "unregisterAppToolsForUi", instance_params()).await;
    assert_eq!(unregistered, json!({ "removed": 1 }));
}

#[tokio::test]
async fn app_tools_claim_and_resolve_round_trip_with_a_backend() {
    let dir = TestDir::new("app-tools-round-trip");
    let backend = MockAppToolsBackend::new();
    let app_tools = Arc::new(PluginUiAppToolsService::with_backend(backend.clone()));
    let harness =
        ServiceHarness::with_plugin_ui_services(&dir, None, Some(Arc::clone(&app_tools))).await;
    let channel = harness.agent();

    let registered = call_json(&channel, "registerAppToolsForUi", register_params()).await;
    assert_eq!(
        registered,
        json!({ "tools": [{ "name": "echo", "modelName": "app__srv__echo" }] })
    );
    backend.with_state(|state| {
        assert_eq!(state.applied.len(), 1);
        assert_eq!(state.applied[0].0, "sess-1");
        assert_eq!(state.applied[0].1.len(), 1);
        assert_eq!(state.applied[0].1[0].model_name, "app__srv__echo");
    });

    // Host 侧入口（真实会话运行时将来接入的位置）入队一次模型发起的调用。
    let enqueued = app_tools
        .enqueue_tool_call(
            &AppToolInvocation {
                session_id: "sess-1".to_owned(),
                server_name: "srv".to_owned(),
                scope_id: INSTANCE_TOKEN.to_owned(),
                generation: 1,
                tool_name: "echo".to_owned(),
                arguments: Map::new(),
            },
            Some("call-1".to_owned()),
        )
        .expect("enqueue app tool call");
    assert_eq!(enqueued.call_id, "call-1");
    backend.with_state(|state| {
        assert_eq!(state.published.len(), 1);
        assert_eq!(state.published[0].0, "sess-1");
        assert_eq!(state.published[0].1, "call-1");
        assert_eq!(state.published[0].2.tool_name, "echo");
    });

    let claimed = call_json(&channel, "claimAppToolCallForUi", call_params("call-1")).await;
    assert_eq!(claimed, json!({ "accepted": true }));
    let resolved = call_json(
        &channel,
        "resolveAppToolCallForUi",
        resolve_params("call-1"),
    )
    .await;
    assert_eq!(resolved, json!({ "accepted": true }));

    let completion = tokio::time::timeout(Duration::from_secs(2), enqueued.completion)
        .await
        .expect("completion within timeout")
        .expect("completion channel")
        .expect("app tool result");
    assert_eq!(completion.content.len(), 1);
    assert_eq!(completion.content[0]["type"], json!("text"));
    assert_eq!(completion.content[0]["text"], json!("ok"));

    let unregistered = call_json(&channel, "unregisterAppToolsForUi", instance_params()).await;
    assert_eq!(unregistered, json!({ "removed": 1 }));
    backend.with_state(|state| {
        assert_eq!(state.applied.len(), 2);
        assert!(state.applied[1].1.is_empty());
    });
}
