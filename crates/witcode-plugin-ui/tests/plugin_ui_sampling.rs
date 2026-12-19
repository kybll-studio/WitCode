mod common;

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use common::{call_args, get_bool, get_str, obj, rpc_error, s, wait_until, Harness};
use witcode_plugin_ui::{
    bridge_error, McpAppInstance, McpAppsSamplingContent, McpAppsSamplingResult,
    PluginUiBridgeBackend, PluginUiBridgeService, PluginUiCancelSamplingParams, PluginUiFuture,
    PluginUiPluginScope, PluginUiSamplingBackend, PluginUiSamplingInstanceValidator,
    PluginUiSamplingOptions, PluginUiSamplingParams, PluginUiSamplingService,
    MCP_APPS_SAMPLING_MAX_LEDGERS, MCP_APPS_SAMPLING_MAX_OPERATIONS,
    MCP_APPS_SAMPLING_MAX_TOTAL_OPERATIONS,
};
use witcode_rpc::{CancellationToken, Error, ServerChannel, Value};

struct AllowAllValidator;

impl PluginUiSamplingInstanceValidator for AllowAllValidator {
    fn validate_instance<'a>(&'a self, scope: &'a PluginUiPluginScope) -> PluginUiFuture<'a, ()> {
        Box::pin(async move { scope.validate() })
    }
}

fn allow_all() -> Arc<dyn PluginUiSamplingInstanceValidator> {
    Arc::new(AllowAllValidator)
}

fn sampling_with_backend(
    backend: Arc<dyn PluginUiSamplingBackend>,
) -> Arc<PluginUiSamplingService> {
    Arc::new(PluginUiSamplingService::with_options(
        PluginUiSamplingOptions {
            backend: Some(backend),
            timeout: PluginUiSamplingOptions::default().timeout,
            validator: Some(allow_all()),
        },
    ))
}

fn sampling_params_json(operation_id: &str) -> Value {
    obj(vec![
        ("workspacePath", s("/ws")),
        (
            "instance",
            obj(vec![
                ("runtimeId", s("runtime-1")),
                ("generation", Value::Int(1)),
                ("appIdentity", s(&"a".repeat(64))),
                ("token", s("tok-1")),
            ]),
        ),
        ("sessionId", s("sess-1")),
        ("pluginId", s("plugin-1")),
        ("serverName", s("server-1")),
        ("operationId", s(operation_id)),
        (
            "request",
            obj(vec![
                (
                    "messages",
                    Value::Array(vec![obj(vec![
                        ("role", s("user")),
                        (
                            "content",
                            obj(vec![("type", s("text")), ("text", s("hello"))]),
                        ),
                    ])]),
                ),
                ("maxTokens", Value::Int(64)),
            ]),
        ),
    ])
}

fn set_request_field(params: &mut Value, key: &str, value: Value) {
    if let Value::Object(entries) = params {
        if let Some((_, Value::Object(request))) = entries
            .iter_mut()
            .find(|(entry_key, _)| entry_key == "request")
        {
            if let Some(entry) = request.iter_mut().find(|(entry_key, _)| entry_key == key) {
                entry.1 = value;
            } else {
                request.push((key.to_owned(), value));
            }
        }
    }
}

fn set_scope_field(params: &mut Value, key: &str, value: Value) {
    let Value::Object(entries) = params else {
        unreachable!("params object")
    };
    if let Some(entry) = entries.iter_mut().find(|(entry_key, _)| entry_key == key) {
        entry.1 = value;
    } else {
        entries.push((key.to_owned(), value));
    }
}

fn set_instance_token(params: &mut Value, token: &str) {
    let Value::Object(entries) = params else {
        unreachable!("params object")
    };
    let Some((_, Value::Object(instance))) = entries
        .iter_mut()
        .find(|(entry_key, _)| entry_key == "instance")
    else {
        unreachable!("instance object")
    };
    if let Some(entry) = instance.iter_mut().find(|(key, _)| key == "token") {
        entry.1 = s(token);
    } else {
        instance.push(("token".to_owned(), s(token)));
    }
}

fn cancel_params_json(operation_id: &str) -> Value {
    obj(vec![
        ("workspacePath", s("/ws")),
        (
            "instance",
            obj(vec![
                ("runtimeId", s("runtime-1")),
                ("generation", Value::Int(1)),
                ("appIdentity", s(&"a".repeat(64))),
                ("token", s("tok-1")),
            ]),
        ),
        ("sessionId", s("sess-1")),
        ("pluginId", s("plugin-1")),
        ("serverName", s("server-1")),
        ("operationId", s(operation_id)),
    ])
}

fn cancel_params_struct(operation_id: &str, token: &str) -> PluginUiCancelSamplingParams {
    PluginUiCancelSamplingParams {
        scope: PluginUiPluginScope {
            workspace_path: "/ws".to_owned(),
            workspace_identity: None,
            instance: McpAppInstance {
                runtime_id: "runtime-1".to_owned(),
                generation: 1,
                app_identity: "a".repeat(64),
                token: token.to_owned(),
            },
            session_id: "sess-1".to_owned(),
            plugin_id: "plugin-1".to_owned(),
            server_name: "server-1".to_owned(),
        },
        operation_id: operation_id.to_owned(),
    }
}

fn good_result() -> McpAppsSamplingResult {
    McpAppsSamplingResult {
        role: "assistant".to_owned(),
        model: "mock-model".to_owned(),
        content: McpAppsSamplingContent {
            kind: "text".to_owned(),
            text: "sampled".to_owned(),
        },
        stop_reason: "end_turn".to_owned(),
    }
}

#[derive(Clone)]
enum SampleMode {
    Success,
    InvalidResult,
    Error(String),
    WaitCancel,
    WaitGate(Arc<tokio::sync::Notify>),
    Slow(Duration),
}

struct MockState {
    mode: SampleMode,
    started: bool,
    sample_count: usize,
    last_operation_id: Option<String>,
    cancel_count: usize,
    last_cancel_id: Option<String>,
}

struct MockSamplingBackend {
    state: Arc<Mutex<MockState>>,
}

impl MockSamplingBackend {
    fn new(mode: SampleMode) -> Arc<Self> {
        Arc::new(Self {
            state: Arc::new(Mutex::new(MockState {
                mode,
                started: false,
                sample_count: 0,
                last_operation_id: None,
                cancel_count: 0,
                last_cancel_id: None,
            })),
        })
    }

    fn set_mode(&self, mode: SampleMode) {
        let mut guard = self.state.lock().unwrap();
        guard.mode = mode;
        guard.started = false;
    }

    fn with_state<T>(&self, run: impl FnOnce(&mut MockState) -> T) -> T {
        run(&mut self.state.lock().unwrap())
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
            let mode = {
                let mut guard = state.lock().unwrap();
                guard.sample_count += 1;
                guard.last_operation_id = Some(params.operation_id.clone());
                guard.started = true;
                guard.mode.clone()
            };
            match mode {
                SampleMode::Success => Ok(good_result()),
                SampleMode::InvalidResult => Ok(McpAppsSamplingResult {
                    role: "user".to_owned(),
                    ..good_result()
                }),
                SampleMode::Error(message) => Err(Error::new(message)),
                SampleMode::WaitCancel => {
                    tokio::select! {
                        _ = cancellation.cancelled() => {
                            Err(Error::new("backend cancelled"))
                        }
                        _ = tokio::time::sleep(Duration::from_secs(30)) => Ok(good_result()),
                    }
                }
                SampleMode::WaitGate(notify) => {
                    tokio::select! {
                        _ = cancellation.cancelled() => {
                            Err(Error::new("backend cancelled"))
                        }
                        _ = notify.notified() => Ok(good_result()),
                        _ = tokio::time::sleep(Duration::from_secs(30)) => Ok(good_result()),
                    }
                }
                SampleMode::Slow(duration) => {
                    tokio::time::sleep(duration).await;
                    Ok(good_result())
                }
            }
        })
    }

    fn cancel_sampling(
        &self,
        params: &PluginUiCancelSamplingParams,
    ) -> PluginUiFuture<'_, witcode_plugin_ui::PluginUiCancelCallResult> {
        let state = Arc::clone(&self.state);
        let operation_id = params.operation_id.clone();
        Box::pin(async move {
            let mut guard = state.lock().unwrap();
            guard.cancel_count += 1;
            guard.last_cancel_id = Some(operation_id);
            Ok(witcode_plugin_ui::PluginUiCancelCallResult { cancelled: false })
        })
    }
}

#[tokio::test]
async fn sampling_without_backend_and_unknown_methods_events() {
    let harness = Harness::new().await;
    let service = Arc::new(PluginUiSamplingService::new());
    witcode_plugin_ui::register_plugin_ui_sampling_channel(&harness.server, Arc::clone(&service));
    let channel = harness.channel("plugin-ui-sampling");

    let error = channel
        .call("sample", call_args(sampling_params_json("op-1")))
        .await
        .unwrap_err();
    let rpc = rpc_error(&error);
    assert_eq!(
        rpc.message,
        "Plugin UI sampling instance validation is unavailable in this runtime"
    );
    assert_eq!(rpc.code, Some(Value::String("unavailable".to_owned())));

    // Without a validator, cancel also fails closed instead of skipping
    // instance validation.
    let error = channel
        .call("cancelSampling", call_args(cancel_params_json("op-1")))
        .await
        .unwrap_err();
    let rpc = rpc_error(&error);
    assert_eq!(
        rpc.message,
        "Plugin UI sampling instance validation is unavailable in this runtime"
    );
    assert_eq!(rpc.code, Some(Value::String("unavailable".to_owned())));

    let error = channel
        .call("bogus", call_args(obj(vec![])))
        .await
        .unwrap_err();
    assert_eq!(rpc_error(&error).message, "Method not found: bogus");

    let listen_error = witcode_plugin_ui::PluginUiSamplingChannel::new(service)
        .listen(
            Arc::new("ctx".to_owned()),
            "onDone",
            Value::Undefined,
            Arc::new(|_| {}),
        )
        .err()
        .expect("unknown event rejects");
    assert_eq!(rpc_error(&listen_error).message, "Event not found: onDone");
}

#[tokio::test]
async fn sampling_success_duplicate_busy_and_terminal_operations() {
    let harness = Harness::new().await;
    let backend = MockSamplingBackend::new(SampleMode::Success);
    let service = sampling_with_backend(backend.clone());
    witcode_plugin_ui::register_plugin_ui_sampling_channel(&harness.server, Arc::clone(&service));
    let channel = harness.channel("plugin-ui-sampling");

    let result = channel
        .call("sample", call_args(sampling_params_json("op-success")))
        .await
        .unwrap();
    assert_eq!(get_str(&result, "role"), "assistant");
    assert_eq!(get_str(&result, "model"), "mock-model");
    assert_eq!(get_str(&result, "stopReason"), "end_turn");
    assert_eq!(get_str(result.get("content").unwrap(), "type"), "text");
    assert_eq!(get_str(result.get("content").unwrap(), "text"), "sampled");
    assert_eq!(service.active_operation_count(), 0);

    // Completed operation ids are terminal.
    let duplicate = channel
        .call("sample", call_args(sampling_params_json("op-success")))
        .await
        .unwrap_err();
    let rpc = rpc_error(&duplicate);
    assert_eq!(rpc.message, "Duplicate sampling operationId");
    assert_eq!(rpc.code, Some(Value::Int(-32602)));
    assert_eq!(backend.with_state(|state| state.sample_count), 1);

    // While an operation is active: duplicate id, then per-instance busy.
    backend.set_mode(SampleMode::WaitCancel);
    let channel_for_call = channel.clone();
    let active_task = tokio::spawn(async move {
        channel_for_call
            .call("sample", call_args(sampling_params_json("op-active")))
            .await
    });
    wait_until(Duration::from_secs(2), || {
        backend.with_state(|state| state.started)
    })
    .await;
    assert_eq!(service.active_operation_count(), 1);

    let duplicate = channel
        .call("sample", call_args(sampling_params_json("op-active")))
        .await
        .unwrap_err();
    assert_eq!(
        rpc_error(&duplicate).message,
        "Duplicate sampling operationId"
    );

    let busy = channel
        .call("sample", call_args(sampling_params_json("op-other")))
        .await
        .unwrap_err();
    let rpc = rpc_error(&busy);
    assert_eq!(rpc.message, "Sampling busy");
    assert_eq!(rpc.code, Some(Value::Int(-32000)));

    let cancelled = channel
        .call("cancelSampling", call_args(cancel_params_json("op-active")))
        .await
        .unwrap();
    assert!(get_bool(&cancelled, "cancelled"));
    assert_eq!(backend.with_state(|state| state.cancel_count), 1);
    assert_eq!(
        backend
            .with_state(|state| state.last_cancel_id.clone())
            .as_deref(),
        Some("op-active")
    );
    let active_result = active_task.await.unwrap().unwrap_err();
    let rpc = rpc_error(&active_result);
    assert_eq!(rpc.name, "ProtocolRequestError");
    assert_eq!(rpc.message, "Sampling cancelled");
    assert_eq!(rpc.code, Some(Value::Int(-32000)));
    assert_eq!(service.active_operation_count(), 0);

    // Cancel is idempotent and keeps the operation id retired.
    let again = channel
        .call("cancelSampling", call_args(cancel_params_json("op-active")))
        .await
        .unwrap();
    assert!(!get_bool(&again, "cancelled"));
    let duplicate = channel
        .call("sample", call_args(sampling_params_json("op-active")))
        .await
        .unwrap_err();
    assert_eq!(
        rpc_error(&duplicate).message,
        "Duplicate sampling operationId"
    );

    // Cancelling an operation that was never started is a no-op: it returns
    // cancelled:false, must not create a ledger/terminal entry, and must not
    // retire the id, so the same id can still be sampled afterwards.
    let tracked_before_early = service.tracked_operation_count();
    let early_cancel = channel
        .call("cancelSampling", call_args(cancel_params_json("op-early")))
        .await
        .unwrap();
    assert!(!get_bool(&early_cancel, "cancelled"));
    assert_eq!(service.tracked_operation_count(), tracked_before_early);
    backend.set_mode(SampleMode::Success);
    let early_sample = channel
        .call("sample", call_args(sampling_params_json("op-early")))
        .await
        .unwrap();
    assert_eq!(get_str(&early_sample, "role"), "assistant");

    // Backend error propagates and releases the ledger slot.
    backend.set_mode(SampleMode::Error("provider failed".to_owned()));
    let error = channel
        .call("sample", call_args(sampling_params_json("op-error")))
        .await
        .unwrap_err();
    assert_eq!(rpc_error(&error).message, "provider failed");
    assert_eq!(service.active_operation_count(), 0);

    // Invalid result shape from backend is rejected.
    backend.set_mode(SampleMode::InvalidResult);
    let error = channel
        .call("sample", call_args(sampling_params_json("op-invalid")))
        .await
        .unwrap_err();
    assert_eq!(
        rpc_error(&error).message,
        "Sampling result role must be assistant"
    );
    assert_eq!(service.active_operation_count(), 0);
}

#[tokio::test]
async fn sampling_timeout_invalidation_and_request_validation() {
    let harness = Harness::new().await;
    let backend = MockSamplingBackend::new(SampleMode::Slow(Duration::from_secs(5)));
    let service = Arc::new(PluginUiSamplingService::with_options(
        PluginUiSamplingOptions {
            backend: Some(backend.clone()),
            timeout: Duration::from_millis(40),
            validator: Some(allow_all()),
        },
    ));
    witcode_plugin_ui::register_plugin_ui_sampling_channel(&harness.server, Arc::clone(&service));
    let channel = harness.channel("plugin-ui-sampling");

    let error = channel
        .call("sample", call_args(sampling_params_json("op-timeout")))
        .await
        .unwrap_err();
    let rpc = rpc_error(&error);
    assert_eq!(rpc.name, "ProtocolRequestError");
    assert_eq!(rpc.message, "Sampling timed out");
    assert_eq!(rpc.code, Some(Value::Int(-32000)));
    assert_eq!(service.active_operation_count(), 0);

    // Cancellation via instance invalidation aborts the active operation.
    backend.set_mode(SampleMode::WaitCancel);
    let channel_for_call = channel.clone();
    let active_task = tokio::spawn(async move {
        channel_for_call
            .call("sample", call_args(sampling_params_json("op-invalidate")))
            .await
    });
    wait_until(Duration::from_secs(2), || {
        backend.with_state(|state| state.started)
    })
    .await;
    service.invalidate_instance("tok-1");
    let error = active_task.await.unwrap().unwrap_err();
    assert_eq!(rpc_error(&error).message, "Sampling cancelled");
    assert_eq!(service.active_operation_count(), 0);

    // Request validation failures map to invalid params without hitting backend.
    let before = backend.with_state(|state| state.sample_count);
    let mut bad_tokens = sampling_params_json("op-bad");
    set_request_field(&mut bad_tokens, "maxTokens", Value::Int(0));
    let error = channel
        .call("sample", call_args(bad_tokens))
        .await
        .unwrap_err();
    assert!(rpc_error(&error)
        .message
        .contains("Invalid params for sample"));
    assert!(rpc_error(&error).message.contains("maxTokens"));

    let mut bad_context = sampling_params_json("op-context");
    set_request_field(
        &mut bad_context,
        "includeContext",
        Value::String("all".to_owned()),
    );
    let error = channel
        .call("sample", call_args(bad_context))
        .await
        .unwrap_err();
    assert!(rpc_error(&error).message.contains("includeContext"));

    let mut empty_messages = sampling_params_json("op-messages");
    set_request_field(&mut empty_messages, "messages", Value::Array(Vec::new()));
    let error = channel
        .call("sample", call_args(empty_messages))
        .await
        .unwrap_err();
    assert!(rpc_error(&error).message.contains("messages"));

    // Missing operationId is a structural parse error.
    let Value::Object(mut missing) = sampling_params_json("op-x") else {
        unreachable!()
    };
    missing.retain(|(key, _)| key != "operationId");
    let error = channel
        .call("sample", call_args(Value::Object(missing)))
        .await
        .unwrap_err();
    assert!(rpc_error(&error)
        .message
        .contains("Invalid params for sample"));
    assert_eq!(backend.with_state(|state| state.sample_count), before);
}

#[tokio::test]
async fn invalidate_releases_counts_and_allows_same_operation_reuse() {
    let harness = Harness::new().await;
    let backend = MockSamplingBackend::new(SampleMode::WaitCancel);
    let service = sampling_with_backend(backend.clone());
    witcode_plugin_ui::register_plugin_ui_sampling_channel(&harness.server, Arc::clone(&service));
    let channel = harness.channel("plugin-ui-sampling");

    let first_channel = channel.clone();
    let first = tokio::spawn(async move {
        first_channel
            .call("sample", call_args(sampling_params_json("op-reuse")))
            .await
    });
    wait_until(Duration::from_secs(2), || {
        backend.with_state(|state| state.started)
    })
    .await;
    assert_eq!(service.active_operation_count(), 1);

    // Invalidation aborts and releases the active counters synchronously.
    service.invalidate_instance("tok-1");
    assert_eq!(service.active_operation_count(), 0);
    assert_eq!(service.ledger_count(), 0);
    let error = first.await.unwrap().unwrap_err();
    assert_eq!(rpc_error(&error).message, "Sampling cancelled");

    // A new call reusing the same token + operationId after invalidation must
    // stay cancellable: the old task's cleanup cannot clobber the new slot.
    backend.set_mode(SampleMode::WaitCancel);
    let second_channel = channel.clone();
    let second = tokio::spawn(async move {
        second_channel
            .call("sample", call_args(sampling_params_json("op-reuse")))
            .await
    });
    wait_until(Duration::from_secs(2), || {
        backend.with_state(|state| state.started)
    })
    .await;
    assert_eq!(service.active_operation_count(), 1);

    let cancelled = channel
        .call("cancelSampling", call_args(cancel_params_json("op-reuse")))
        .await
        .unwrap();
    assert!(get_bool(&cancelled, "cancelled"));
    let error = second.await.unwrap().unwrap_err();
    assert_eq!(rpc_error(&error).message, "Sampling cancelled");
    assert_eq!(service.active_operation_count(), 0);
    assert_eq!(service.tracked_operation_count(), 1);
}

#[tokio::test]
async fn random_tokens_cannot_grow_ledgers_without_bound() {
    let harness = Harness::new().await;
    let backend = MockSamplingBackend::new(SampleMode::Success);
    let service = sampling_with_backend(backend.clone());
    witcode_plugin_ui::register_plugin_ui_sampling_channel(&harness.server, Arc::clone(&service));
    let channel = harness.channel("plugin-ui-sampling");

    for index in 0..(MCP_APPS_SAMPLING_MAX_LEDGERS + 40) {
        let mut params = sampling_params_json(&format!("op-{index}"));
        set_instance_token(&mut params, &format!("random-token-{index}"));
        set_scope_field(&mut params, "sessionId", s(&format!("sess-{index}")));
        channel
            .call("sample", call_args(params))
            .await
            .unwrap_or_else(|error| panic!("sample {index} failed: {}", error.message()));
    }
    assert!(
        service.ledger_count() <= MCP_APPS_SAMPLING_MAX_LEDGERS,
        "ledgers grew to {}",
        service.ledger_count()
    );
    assert!(
        service.tracked_operation_count() <= MCP_APPS_SAMPLING_MAX_TOTAL_OPERATIONS,
        "tracked operations grew to {}",
        service.tracked_operation_count()
    );
    assert_eq!(service.active_operation_count(), 0);
}

#[tokio::test]
async fn per_session_concurrency_is_shared_across_instance_tokens() {
    let harness = Harness::new().await;
    let backend = MockSamplingBackend::new(SampleMode::WaitCancel);
    let service = sampling_with_backend(backend.clone());
    witcode_plugin_ui::register_plugin_ui_sampling_channel(&harness.server, Arc::clone(&service));
    let channel = harness.channel("plugin-ui-sampling");

    let mut tasks = Vec::new();
    for index in 0..4 {
        let mut params = sampling_params_json(&format!("op-sess-{index}"));
        set_instance_token(&mut params, &format!("tok-{index}"));
        let call_channel = channel.clone();
        tasks.push(tokio::spawn(async move {
            call_channel.call("sample", call_args(params)).await
        }));
    }
    wait_until(Duration::from_secs(2), || {
        backend.with_state(|state| state.sample_count >= 4)
    })
    .await;
    assert_eq!(service.active_operation_count(), 4);

    let mut fifth = sampling_params_json("op-sess-4");
    set_instance_token(&mut fifth, "tok-4");
    let error = channel.call("sample", call_args(fifth)).await.unwrap_err();
    let rpc = rpc_error(&error);
    assert_eq!(rpc.message, "Sampling busy");
    assert_eq!(rpc.code, Some(Value::Int(-32000)));

    for index in 0..4 {
        service.invalidate_instance(&format!("tok-{index}"));
    }
    for task in tasks {
        let error = task.await.unwrap().unwrap_err();
        assert_eq!(rpc_error(&error).message, "Sampling cancelled");
    }
    assert_eq!(service.active_operation_count(), 0);
}

#[tokio::test]
async fn unknown_cancels_do_not_consume_ledger_capacity_or_block_sampling() {
    let harness = Harness::new().await;
    let backend = MockSamplingBackend::new(SampleMode::Success);
    let service = sampling_with_backend(backend.clone());
    witcode_plugin_ui::register_plugin_ui_sampling_channel(&harness.server, Arc::clone(&service));
    let channel = harness.channel("plugin-ui-sampling");

    // Unknown operation ids across fresh tokens must not create ledgers.
    for index in 0..(MCP_APPS_SAMPLING_MAX_LEDGERS + 32) {
        let params = cancel_params_struct(
            &format!("ghost-token-op-{index}"),
            &format!("ghost-token-{index}"),
        );
        let result = service
            .cancel_sampling(&params)
            .await
            .expect("unknown cancel is a no-op");
        assert!(!result.cancelled);
    }
    // Spamming unknown ids on one token must not fill its per-ledger quota.
    for index in 0..(MCP_APPS_SAMPLING_MAX_OPERATIONS + 16) {
        let params = cancel_params_struct(&format!("ghost-op-{index}"), "tok-1");
        let result = service
            .cancel_sampling(&params)
            .await
            .expect("unknown cancel is a no-op");
        assert!(!result.cancelled);
    }
    assert_eq!(service.ledger_count(), 0);
    assert_eq!(service.tracked_operation_count(), 0);
    assert_eq!(service.active_operation_count(), 0);
    assert_eq!(backend.with_state(|state| state.cancel_count), 0);

    // Sampling on the same token still succeeds after all those cancels.
    let sampled = channel
        .call("sample", call_args(sampling_params_json("real-op")))
        .await
        .unwrap();
    assert_eq!(get_str(&sampled, "role"), "assistant");
    assert_eq!(service.ledger_count(), 1);
    assert_eq!(service.tracked_operation_count(), 1);

    // Cancelling an existing terminal operation keeps the existing shape and
    // still consults the backend without growing the ledger.
    let terminal_cancel = channel
        .call("cancelSampling", call_args(cancel_params_json("real-op")))
        .await
        .unwrap();
    assert!(!get_bool(&terminal_cancel, "cancelled"));
    assert_eq!(service.tracked_operation_count(), 1);
    assert_eq!(backend.with_state(|state| state.cancel_count), 1);
}

#[derive(Default)]
struct ChannelScopeBridge {
    scopes: Mutex<Vec<PluginUiPluginScope>>,
    disabled: AtomicBool,
    validations: AtomicUsize,
    closes: AtomicUsize,
    recycles: AtomicUsize,
}

impl ChannelScopeBridge {
    fn register(&self, scope: PluginUiPluginScope) {
        self.scopes.lock().unwrap().push(scope);
    }

    fn remove(&self, scope: &PluginUiPluginScope) -> bool {
        let mut scopes = self.scopes.lock().unwrap();
        if let Some(index) = scopes.iter().position(|entry| entry == scope) {
            scopes.remove(index);
            true
        } else {
            false
        }
    }

    fn token_registered(&self, token: &str) -> bool {
        self.scopes
            .lock()
            .unwrap()
            .iter()
            .any(|entry| entry.instance.token == token)
    }

    fn matches(&self, scope: &PluginUiPluginScope) -> bool {
        self.scopes
            .lock()
            .unwrap()
            .iter()
            .any(|entry| entry == scope)
    }
}

impl PluginUiBridgeBackend for ChannelScopeBridge {
    fn validate_instance(&self, scope: &PluginUiPluginScope) -> PluginUiFuture<'_, ()> {
        let disabled = self.disabled.load(Ordering::SeqCst);
        let exact_match = self.matches(scope);
        let token_registered = self.token_registered(&scope.instance.token);
        let validation = scope.validate();
        self.validations.fetch_add(1, Ordering::SeqCst);
        Box::pin(async move {
            validation?;
            if disabled {
                return Err(bridge_error(
                    "mcp_ui_server_forbidden",
                    "Plugin is disabled",
                ));
            }
            if exact_match {
                Ok(())
            } else if token_registered {
                Err(bridge_error(
                    "mcp_ui_instance_not_registered",
                    "MCP App instance does not match the scope",
                ))
            } else {
                Err(bridge_error(
                    "mcp_ui_instance_not_registered",
                    "MCP App instance is not registered",
                ))
            }
        })
    }

    fn close_instance(&self, scope: &PluginUiPluginScope) -> PluginUiFuture<'_, ()> {
        let removed = self.remove(scope);
        let validation = scope.validate();
        self.closes.fetch_add(1, Ordering::SeqCst);
        Box::pin(async move {
            validation?;
            if removed {
                Ok(())
            } else {
                Err(bridge_error(
                    "mcp_ui_instance_not_registered",
                    "MCP App instance is not registered",
                ))
            }
        })
    }

    fn recycle_instance(&self, scope: &PluginUiPluginScope) -> PluginUiFuture<'_, bool> {
        self.recycles.fetch_add(1, Ordering::SeqCst);
        let recycled = self.remove(scope);
        let validation = scope.validate();
        Box::pin(async move {
            validation?;
            Ok(recycled)
        })
    }
}

fn registered_scope(token: &str, session_id: &str, plugin_id: &str) -> PluginUiPluginScope {
    PluginUiPluginScope {
        workspace_path: "/ws".to_owned(),
        workspace_identity: None,
        instance: McpAppInstance {
            runtime_id: "runtime-1".to_owned(),
            generation: 1,
            app_identity: "a".repeat(64),
            token: token.to_owned(),
        },
        session_id: session_id.to_owned(),
        plugin_id: plugin_id.to_owned(),
        server_name: format!("plugin:{plugin_id}:srv"),
    }
}

fn apply_scope_fields(params: &mut Value, scope: &PluginUiPluginScope) {
    set_scope_field(params, "workspacePath", s(&scope.workspace_path));
    set_scope_field(params, "sessionId", s(&scope.session_id));
    set_scope_field(params, "pluginId", s(&scope.plugin_id));
    set_scope_field(params, "serverName", s(&scope.server_name));
    set_instance_token(params, &scope.instance.token);
}

fn params_for_scope(scope: &PluginUiPluginScope, operation_id: &str) -> Value {
    let mut params = sampling_params_json(operation_id);
    apply_scope_fields(&mut params, scope);
    params
}

fn cancel_for_scope(scope: &PluginUiPluginScope, operation_id: &str) -> Value {
    let mut params = cancel_params_json(operation_id);
    apply_scope_fields(&mut params, scope);
    params
}

fn scope_call_json(scope: &PluginUiPluginScope) -> Value {
    obj(vec![
        ("workspacePath", s(&scope.workspace_path)),
        ("sessionId", s(&scope.session_id)),
        ("pluginId", s(&scope.plugin_id)),
        ("serverName", s(&scope.server_name)),
        (
            "instance",
            obj(vec![
                ("runtimeId", s(&scope.instance.runtime_id)),
                (
                    "generation",
                    Value::Int(
                        scope
                            .instance
                            .generation
                            .try_into()
                            .expect("generation fits i32"),
                    ),
                ),
                ("appIdentity", s(&scope.instance.app_identity)),
                ("token", s(&scope.instance.token)),
            ]),
        ),
    ])
}

#[tokio::test]
async fn channel_sampling_validates_scope_and_rejects_forged_instances() {
    let harness = Harness::new().await;
    let bridge_state = Arc::new(ChannelScopeBridge::default());
    let primary = registered_scope("tok-1", "sess-1", "plugin-1");
    bridge_state.register(primary.clone());
    for index in 2..=5 {
        bridge_state.register(registered_scope(
            &format!("tok-{index}"),
            "sess-1",
            "plugin-1",
        ));
    }
    let bridge = Arc::new(PluginUiBridgeService::with_backend(bridge_state.clone()));
    let backend = MockSamplingBackend::new(SampleMode::Success);
    let service = Arc::new(PluginUiSamplingService::with_options(
        PluginUiSamplingOptions {
            backend: Some(backend.clone()),
            timeout: PluginUiSamplingOptions::default().timeout,
            validator: Some(Arc::clone(&bridge) as Arc<dyn PluginUiSamplingInstanceValidator>),
        },
    ));
    witcode_plugin_ui::register_plugin_ui_sampling_channel(&harness.server, Arc::clone(&service));
    let channel = harness.channel("plugin-ui-sampling");

    // Registered scope succeeds; cancelSampling goes through validation too.
    let result = channel
        .call("sample", call_args(params_for_scope(&primary, "op-valid")))
        .await
        .unwrap();
    assert_eq!(get_str(&result, "model"), "mock-model");
    let cancelled = channel
        .call(
            "cancelSampling",
            call_args(cancel_for_scope(&primary, "op-valid")),
        )
        .await
        .unwrap();
    assert!(!get_bool(&cancelled, "cancelled"));
    assert_eq!(backend.with_state(|state| state.sample_count), 1);
    let cancel_count_after_valid_cancel = backend.with_state(|state| state.cancel_count);
    assert!(bridge_state.validations.load(Ordering::SeqCst) >= 2);

    // Unregistered token is rejected for both sample and cancel.
    let mut forged_token = primary.clone();
    forged_token.instance.token = "tok-forged".to_owned();
    let error = channel
        .call(
            "sample",
            call_args(params_for_scope(&forged_token, "op-forged-token")),
        )
        .await
        .unwrap_err();
    assert_eq!(
        rpc_error(&error).code,
        Some(Value::String("mcp_ui_instance_not_registered".to_owned()))
    );
    let error = channel
        .call(
            "cancelSampling",
            call_args(cancel_for_scope(&forged_token, "op-forged-token")),
        )
        .await
        .unwrap_err();
    assert_eq!(
        rpc_error(&error).code,
        Some(Value::String("mcp_ui_instance_not_registered".to_owned()))
    );
    assert_eq!(backend.with_state(|state| state.sample_count), 1);
    assert_eq!(
        backend.with_state(|state| state.cancel_count),
        cancel_count_after_valid_cancel
    );

    // Cross-session / cross-plugin / server-name spoofing is rejected.
    let mut forged_session = primary.clone();
    forged_session.session_id = "sess-other".to_owned();
    let mut forged_plugin = primary.clone();
    forged_plugin.plugin_id = "plugin-other".to_owned();
    forged_plugin.server_name = "plugin:plugin-other:srv".to_owned();
    let mut forged_server = primary.clone();
    forged_server.server_name = "plugin:plugin-1:other".to_owned();
    for mutated in [forged_session, forged_plugin, forged_server] {
        let error = channel
            .call(
                "sample",
                call_args(params_for_scope(&mutated, "op-forged-scope")),
            )
            .await
            .unwrap_err();
        assert_eq!(
            rpc_error(&error).code,
            Some(Value::String("mcp_ui_instance_not_registered".to_owned()))
        );
        let error = channel
            .call(
                "cancelSampling",
                call_args(cancel_for_scope(&mutated, "op-forged-scope")),
            )
            .await
            .unwrap_err();
        assert_eq!(
            rpc_error(&error).code,
            Some(Value::String("mcp_ui_instance_not_registered".to_owned()))
        );
    }
    assert_eq!(backend.with_state(|state| state.sample_count), 1);

    // Disabled plugin is rejected for both entry points.
    bridge_state.disabled.store(true, Ordering::SeqCst);
    let error = channel
        .call(
            "sample",
            call_args(params_for_scope(&primary, "op-disabled")),
        )
        .await
        .unwrap_err();
    assert_eq!(
        rpc_error(&error).code,
        Some(Value::String("mcp_ui_server_forbidden".to_owned()))
    );
    let error = channel
        .call(
            "cancelSampling",
            call_args(cancel_for_scope(&primary, "op-disabled")),
        )
        .await
        .unwrap_err();
    assert_eq!(
        rpc_error(&error).code,
        Some(Value::String("mcp_ui_server_forbidden".to_owned()))
    );
    bridge_state.disabled.store(false, Ordering::SeqCst);
    assert_eq!(backend.with_state(|state| state.sample_count), 1);

    // Per-session concurrency limit counts validated sessions only: a fifth
    // validated token for the same session is busy, and a forged session id is
    // rejected without creating an extra slot.
    backend.set_mode(SampleMode::WaitCancel);
    let mut tasks = Vec::new();
    for index in 1..=4 {
        let scope = registered_scope(&format!("tok-{index}"), "sess-1", "plugin-1");
        let call_channel = channel.clone();
        tasks.push(tokio::spawn(async move {
            call_channel
                .call(
                    "sample",
                    call_args(params_for_scope(&scope, &format!("op-sess-{index}"))),
                )
                .await
        }));
    }
    wait_until(Duration::from_secs(2), || {
        backend.with_state(|state| state.sample_count >= 5)
    })
    .await;
    assert_eq!(service.active_operation_count(), 4);
    let fifth = registered_scope("tok-5", "sess-1", "plugin-1");
    let error = channel
        .call("sample", call_args(params_for_scope(&fifth, "op-sess-5")))
        .await
        .unwrap_err();
    assert_eq!(rpc_error(&error).message, "Sampling busy");

    let mut forged_session = primary.clone();
    forged_session.session_id = "sess-other".to_owned();
    let error = channel
        .call(
            "sample",
            call_args(params_for_scope(&forged_session, "op-forged-session")),
        )
        .await
        .unwrap_err();
    assert_eq!(
        rpc_error(&error).code,
        Some(Value::String("mcp_ui_instance_not_registered".to_owned()))
    );
    assert_eq!(service.active_operation_count(), 4);

    // A forged cancel cannot abort a valid in-flight call.
    let error = channel
        .call(
            "cancelSampling",
            call_args(cancel_for_scope(&forged_session, "op-sess-1")),
        )
        .await
        .unwrap_err();
    assert_eq!(
        rpc_error(&error).code,
        Some(Value::String("mcp_ui_instance_not_registered".to_owned()))
    );
    assert_eq!(service.active_operation_count(), 4);

    let cancelled = channel
        .call(
            "cancelSampling",
            call_args(cancel_for_scope(&primary, "op-sess-1")),
        )
        .await
        .unwrap();
    assert!(get_bool(&cancelled, "cancelled"));
    for index in 2..=4 {
        service.invalidate_instance(&format!("tok-{index}"));
    }
    for task in tasks {
        let error = task.await.unwrap().unwrap_err();
        assert_eq!(rpc_error(&error).message, "Sampling cancelled");
    }
    assert_eq!(service.active_operation_count(), 0);
}

#[tokio::test]
async fn sample_revalidates_instance_before_returning_success() {
    let harness = Harness::new().await;
    let bridge_state = Arc::new(ChannelScopeBridge::default());
    let scope = registered_scope("tok-1", "sess-1", "plugin-1");
    bridge_state.register(scope.clone());
    let gate = Arc::new(tokio::sync::Notify::new());
    let backend = MockSamplingBackend::new(SampleMode::WaitGate(gate.clone()));
    // Real bridge service used as the sampling validator, but no sampling
    // invalidation hook: the final validation inside `sample` must catch the
    // closed instance on its own.
    let bridge = Arc::new(PluginUiBridgeService::with_backend(bridge_state.clone()));
    let service = Arc::new(PluginUiSamplingService::with_options(
        PluginUiSamplingOptions {
            backend: Some(backend.clone()),
            timeout: PluginUiSamplingOptions::default().timeout,
            validator: Some(Arc::clone(&bridge) as Arc<dyn PluginUiSamplingInstanceValidator>),
        },
    ));
    witcode_plugin_ui::register_plugin_ui_bridge_channel(&harness.server, Arc::clone(&bridge));
    witcode_plugin_ui::register_plugin_ui_sampling_channel(&harness.server, Arc::clone(&service));
    let sampling_channel = harness.channel("plugin-ui-sampling");

    let call_channel = sampling_channel.clone();
    let params = params_for_scope(&scope, "op-final");
    let task = tokio::spawn(async move { call_channel.call("sample", call_args(params)).await });
    wait_until(Duration::from_secs(2), || {
        backend.with_state(|state| state.started)
    })
    .await;
    assert_eq!(service.active_operation_count(), 1);

    bridge
        .close_instance(&scope)
        .await
        .expect("close instance succeeds");
    gate.notify_one();
    let error = task
        .await
        .expect("sample task joins")
        .expect_err("closed instance must not return success");
    assert_eq!(
        rpc_error(&error).code,
        Some(Value::String("mcp_ui_instance_not_registered".to_owned()))
    );
    assert_eq!(service.active_operation_count(), 0);

    service.invalidate_instance(&scope.instance.token);
    assert_eq!(service.ledger_count(), 0);
    assert_eq!(service.tracked_operation_count(), 0);
}

#[tokio::test]
async fn bridge_direct_close_and_recycle_invalidate_sampling() {
    let harness = Harness::new().await;
    let bridge_state = Arc::new(ChannelScopeBridge::default());
    let scope = registered_scope("tok-1", "sess-1", "plugin-1");
    bridge_state.register(scope.clone());
    let bridge = Arc::new(PluginUiBridgeService::with_backend(bridge_state.clone()));
    let backend = MockSamplingBackend::new(SampleMode::WaitCancel);
    let service = Arc::new(PluginUiSamplingService::with_options(
        PluginUiSamplingOptions {
            backend: Some(backend.clone()),
            timeout: PluginUiSamplingOptions::default().timeout,
            validator: Some(Arc::clone(&bridge) as Arc<dyn PluginUiSamplingInstanceValidator>),
        },
    ));
    let weak_sampling = Arc::downgrade(&service);
    bridge.set_instance_invalidator(Arc::new(move |token: &str| {
        if let Some(sampling) = weak_sampling.upgrade() {
            sampling.invalidate_instance(token);
        }
    }));
    witcode_plugin_ui::register_plugin_ui_bridge_channel(&harness.server, Arc::clone(&bridge));
    witcode_plugin_ui::register_plugin_ui_sampling_channel(&harness.server, Arc::clone(&service));
    let sampling_channel = harness.channel("plugin-ui-sampling");
    let bridge_channel = harness.channel("plugin-ui-bridge");

    // Direct bridge close (plugin-ui-bridge channel) aborts the in-flight call.
    let call_channel = sampling_channel.clone();
    let params = params_for_scope(&scope, "op-close");
    let task = tokio::spawn(async move { call_channel.call("sample", call_args(params)).await });
    wait_until(Duration::from_secs(2), || {
        backend.with_state(|state| state.started)
    })
    .await;
    assert_eq!(service.active_operation_count(), 1);
    bridge_channel
        .call("closeInstance", call_args(scope_call_json(&scope)))
        .await
        .unwrap();
    let error = task.await.unwrap().unwrap_err();
    assert_eq!(rpc_error(&error).message, "Sampling cancelled");
    assert_eq!(service.active_operation_count(), 0);
    assert_eq!(service.ledger_count(), 0);
    assert_eq!(service.tracked_operation_count(), 0);
    assert_eq!(bridge_state.closes.load(Ordering::SeqCst), 1);

    // Direct bridge recycle returning true also invalidates the ledger.
    bridge_state.register(scope.clone());
    backend.set_mode(SampleMode::WaitCancel);
    let sample_count_before = backend.with_state(|state| state.sample_count);
    let call_channel = sampling_channel.clone();
    let params = params_for_scope(&scope, "op-recycle");
    let task = tokio::spawn(async move { call_channel.call("sample", call_args(params)).await });
    wait_until(Duration::from_secs(2), || {
        backend.with_state(|state| state.sample_count > sample_count_before)
    })
    .await;
    assert_eq!(service.active_operation_count(), 1);
    let recycled = bridge_channel
        .call("recycleInstance", call_args(scope_call_json(&scope)))
        .await
        .unwrap();
    assert!(
        matches!(recycled, Value::Bool(true)),
        "recycleInstance must report true"
    );
    let error = task.await.unwrap().unwrap_err();
    assert_eq!(rpc_error(&error).message, "Sampling cancelled");
    assert_eq!(service.active_operation_count(), 0);
    assert_eq!(service.ledger_count(), 0);
    assert_eq!(service.tracked_operation_count(), 0);
    assert_eq!(bridge_state.recycles.load(Ordering::SeqCst), 1);
}
