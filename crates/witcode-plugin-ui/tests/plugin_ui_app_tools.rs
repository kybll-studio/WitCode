mod common;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use common::{call_args, get_bool, get_i64, get_str, obj, rpc_error, s, wait_until, Harness};
use serde_json::{json, Map};
use witcode_plugin_ui::{
    build_mcp_apps_app_tool_model_name, AppToolInvocation, McpAppProvidedToolDefinition,
    McpAppsAppToolCallRequest, PluginUiAppToolCallTarget, PluginUiAppToolsBackend,
    PluginUiAppToolsOptions, PluginUiAppToolsService,
};
use witcode_rpc::{CancellationToken, CancellationTokenSource, ServerChannel, Value};

fn instance_json(token: &str, generation: i64) -> Value {
    obj(vec![
        ("runtimeId", s("runtime-1")),
        ("generation", Value::Int(generation as i32)),
        ("appIdentity", s(&"a".repeat(64))),
        ("token", s(token)),
    ])
}

fn base_pairs(token: &str, generation: i64, server_name: &str) -> Vec<(String, Value)> {
    vec![
        ("workspacePath".to_owned(), s("/ws")),
        ("instance".to_owned(), instance_json(token, generation)),
        ("sessionId".to_owned(), s("sess-1")),
        ("pluginId".to_owned(), s("plugin-1")),
        ("serverName".to_owned(), s(server_name)),
    ]
}

fn tool_json(name: &str) -> Value {
    obj(vec![
        ("name", s(name)),
        (
            "inputSchema",
            obj(vec![("type", s("object")), ("properties", obj(vec![]))]),
        ),
    ])
}

fn register_params_json(
    token: &str,
    generation: i64,
    server_name: &str,
    tools: Vec<Value>,
) -> Value {
    let mut entries = base_pairs(token, generation, server_name);
    entries.push(("scopeId".to_owned(), s(token)));
    entries.push(("generation".to_owned(), Value::Int(generation as i32)));
    entries.push(("tools".to_owned(), Value::Array(tools)));
    Value::Object(entries)
}

fn instance_params_json(token: &str, generation: i64) -> Value {
    let mut entries = base_pairs(token, generation, "srv");
    entries.push(("scopeId".to_owned(), s(token)));
    entries.push(("generation".to_owned(), Value::Int(generation as i32)));
    Value::Object(entries)
}

fn call_params_json(token: &str, generation: i64, call_id: &str) -> Value {
    let mut entries = base_pairs(token, generation, "srv");
    entries.push(("scopeId".to_owned(), s(token)));
    entries.push(("generation".to_owned(), Value::Int(generation as i32)));
    entries.push(("callId".to_owned(), s(call_id)));
    Value::Object(entries)
}

fn resolve_params_json(
    token: &str,
    generation: i64,
    call_id: &str,
    outcome: serde_json::Value,
) -> Value {
    let Value::Object(mut entries) = call_params_json(token, generation, call_id) else {
        unreachable!()
    };
    if let serde_json::Value::Object(map) = outcome {
        for (key, value) in map {
            entries.push((key, Value::from(value)));
        }
    }
    Value::Object(entries)
}

#[derive(Clone)]
enum ApplyMode {
    AcceptAll,
    Only(Vec<String>),
    None,
}

struct MockState {
    apply_mode: ApplyMode,
    applied: Vec<(String, Vec<McpAppProvidedToolDefinition>)>,
    published: Vec<(String, PluginUiAppToolCallTarget, McpAppsAppToolCallRequest)>,
}

struct MockAppToolsBackend {
    state: Arc<Mutex<MockState>>,
}

impl MockAppToolsBackend {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            state: Arc::new(Mutex::new(MockState {
                apply_mode: ApplyMode::AcceptAll,
                applied: Vec::new(),
                published: Vec::new(),
            })),
        })
    }

    fn with_state<T>(&self, run: impl FnOnce(&mut MockState) -> T) -> T {
        run(&mut self.state.lock().unwrap())
    }
}

impl PluginUiAppToolsBackend for MockAppToolsBackend {
    fn apply_tools(
        &self,
        session_id: &str,
        definitions: &[McpAppProvidedToolDefinition],
    ) -> Option<Vec<String>> {
        let mut guard = self.state.lock().unwrap();
        guard
            .applied
            .push((session_id.to_owned(), definitions.to_vec()));
        match guard.apply_mode.clone() {
            ApplyMode::AcceptAll => Some(
                definitions
                    .iter()
                    .map(|definition| definition.model_name.clone())
                    .collect(),
            ),
            ApplyMode::Only(names) => Some(
                definitions
                    .iter()
                    .filter(|definition| names.contains(&definition.model_name))
                    .map(|definition| definition.model_name.clone())
                    .collect(),
            ),
            ApplyMode::None => None,
        }
    }

    fn publish_call(
        &self,
        session_id: &str,
        target: &PluginUiAppToolCallTarget,
        call: &McpAppsAppToolCallRequest,
    ) {
        self.state.lock().unwrap().published.push((
            session_id.to_owned(),
            target.clone(),
            call.clone(),
        ));
    }
}

fn invocation(
    token: &str,
    tool_name: &str,
    arguments: Map<String, serde_json::Value>,
) -> AppToolInvocation {
    AppToolInvocation {
        session_id: "sess-1".to_owned(),
        server_name: "srv".to_owned(),
        scope_id: token.to_owned(),
        generation: 1,
        tool_name: tool_name.to_owned(),
        arguments,
    }
}

#[tokio::test]
async fn app_tools_registration_binding_validation_and_unknown_methods() {
    let harness = Harness::new().await;
    let service = Arc::new(PluginUiAppToolsService::new());
    witcode_plugin_ui::register_plugin_ui_app_tools_channel(&harness.server, Arc::clone(&service));
    let channel = harness.channel("plugin-ui-app-tools");

    assert_eq!(
        build_mcp_apps_app_tool_model_name("plugin:demo:server", "echo.tool"),
        "app__plugin_demo_server__echo_tool"
    );
    assert_eq!(build_mcp_apps_app_tool_model_name("s", "工具"), "app__s___");

    let registered = channel
        .call(
            "registerAppTools",
            call_args(register_params_json(
                "tok-1",
                1,
                "srv",
                vec![tool_json("echo"), tool_json("weird name!")],
            )),
        )
        .await
        .unwrap();
    let tools = registered.get("tools").unwrap().as_array().unwrap();
    assert_eq!(tools.len(), 2);
    assert_eq!(get_str(&tools[0], "name"), "echo");
    assert_eq!(get_str(&tools[0], "modelName"), "app__srv__echo");
    assert_eq!(get_str(&tools[1], "name"), "weird name!");
    assert_eq!(get_str(&tools[1], "modelName"), "app__srv__weird_name_");

    // Registration replaces the instance's whole tool set.
    let registered = channel
        .call(
            "registerAppTools",
            call_args(register_params_json(
                "tok-1",
                1,
                "srv",
                vec![tool_json("only")],
            )),
        )
        .await
        .unwrap();
    let tools = registered.get("tools").unwrap().as_array().unwrap();
    assert_eq!(tools.len(), 1);
    assert_eq!(get_str(&tools[0], "modelName"), "app__srv__only");

    // Rejected descriptors and limits.
    let error = channel
        .call(
            "registerAppTools",
            call_args(register_params_json(
                "tok-1",
                1,
                "srv",
                vec![obj(vec![("name", s("bad")), ("inputSchema", obj(vec![]))])],
            )),
        )
        .await
        .unwrap_err();
    assert!(rpc_error(&error)
        .message
        .contains("schema type must be object"));

    let too_many: Vec<Value> = (0..51)
        .map(|index| tool_json(&format!("t{index}")))
        .collect();
    let error = channel
        .call(
            "registerAppTools",
            call_args(register_params_json("tok-1", 1, "srv", too_many)),
        )
        .await
        .unwrap_err();
    assert!(rpc_error(&error).message.contains("at most 50"));

    // Binding checks: scopeId must equal instance.token and generation must match.
    let mut bad_binding = register_params_json("tok-1", 1, "srv", vec![tool_json("echo")]);
    if let Value::Object(entries) = &mut bad_binding {
        if let Some((_, value)) = entries.iter_mut().find(|(key, _)| key == "scopeId") {
            *value = s("other-scope");
        }
    }
    let error = channel
        .call("registerAppTools", call_args(bad_binding))
        .await
        .unwrap_err();
    assert_eq!(
        rpc_error(&error).message,
        "Invalid MCP App registration binding"
    );

    let mut bad_generation = call_params_json("tok-1", 1, "call-x");
    if let Value::Object(entries) = &mut bad_generation {
        if let Some((_, value)) = entries.iter_mut().find(|(key, _)| key == "generation") {
            *value = Value::Int(9);
        }
    }
    let error = channel
        .call("claimAppToolCall", call_args(bad_generation))
        .await
        .unwrap_err();
    assert_eq!(rpc_error(&error).message, "Invalid MCP App binding");

    // Unknown call ids / resolve states are rejected with accepted=false.
    let claim = channel
        .call(
            "claimAppToolCall",
            call_args(call_params_json("tok-1", 1, "missing")),
        )
        .await
        .unwrap();
    assert!(!get_bool(&claim, "accepted"));
    let resolve = channel
        .call(
            "resolveAppToolCall",
            call_args(resolve_params_json(
                "tok-1",
                1,
                "missing",
                json!({"result": {"content": []}}),
            )),
        )
        .await
        .unwrap();
    assert!(!get_bool(&resolve, "accepted"));

    // resolve requires exactly one of result/error.
    let error = channel
        .call(
            "resolveAppToolCall",
            call_args(resolve_params_json(
                "tok-1",
                1,
                "missing",
                json!({"result": {"content": []}, "error": {"message": "x"}}),
            )),
        )
        .await
        .unwrap_err();
    assert!(rpc_error(&error)
        .message
        .contains("exactly one of result or error"));

    // unregister removes the registration and reports the tool count.
    let removed = channel
        .call(
            "unregisterAppTools",
            call_args(instance_params_json("tok-1", 1)),
        )
        .await
        .unwrap();
    assert_eq!(get_i64(&removed, "removed"), 1);
    let removed = channel
        .call(
            "unregisterAppTools",
            call_args(instance_params_json("tok-1", 1)),
        )
        .await
        .unwrap();
    assert_eq!(get_i64(&removed, "removed"), 0);

    let error = channel
        .call("nope", call_args(obj(vec![])))
        .await
        .unwrap_err();
    assert_eq!(rpc_error(&error).message, "Method not found: nope");
    let listen_error = witcode_plugin_ui::PluginUiAppToolsChannel::new(service)
        .listen(
            Arc::new("ctx".to_owned()),
            "onAppTool",
            Value::Undefined,
            Arc::new(|_| {}),
        )
        .err()
        .expect("unknown event rejects");
    assert_eq!(
        rpc_error(&listen_error).message,
        "Event not found: onAppTool"
    );
}

#[tokio::test]
async fn app_tools_state_machine_success_failure_and_instance_lifecycle() {
    let harness = Harness::new().await;
    let backend = MockAppToolsBackend::new();
    let service = Arc::new(PluginUiAppToolsService::with_backend(backend.clone()));
    witcode_plugin_ui::register_plugin_ui_app_tools_channel(&harness.server, Arc::clone(&service));
    let channel = harness.channel("plugin-ui-app-tools");

    channel
        .call(
            "registerAppTools",
            call_args(register_params_json(
                "tok-1",
                1,
                "srv",
                vec![tool_json("echo")],
            )),
        )
        .await
        .unwrap();
    backend.with_state(|state| {
        let (session_id, definitions) = state.applied.last().unwrap();
        assert_eq!(session_id, "sess-1");
        assert_eq!(definitions.len(), 1);
        assert_eq!(definitions[0].model_name, "app__srv__echo");
        assert_eq!(definitions[0].server_name, "srv");
        assert_eq!(definitions[0].plugin_id, "plugin-1");
    });

    // Success round trip: enqueue -> claim (idempotent) -> resolve.
    let mut args = Map::new();
    args.insert("x".to_owned(), json!(1));
    let enqueued = service
        .enqueue_tool_call(
            &invocation("tok-1", "echo", args),
            Some("call-1".to_owned()),
        )
        .unwrap();
    assert_eq!(enqueued.call_id, "call-1");
    backend.with_state(|state| {
        assert_eq!(state.published.len(), 1);
        let (session_id, target, call) = &state.published[0];
        assert_eq!(session_id, "sess-1");
        assert_eq!(target.plugin_id, "plugin-1");
        assert_eq!(target.server_name, "srv");
        assert_eq!(target.instance.scope_id, "tok-1");
        assert_eq!(target.instance.generation, 1);
        assert_eq!(target.credential.token, "tok-1");
        assert_eq!(call.call_id, "call-1");
        assert_eq!(call.tool_name, "echo");
        assert_eq!(call.arguments.get("x"), Some(&json!(1)));
        assert_eq!(call.cancelled, None);
    });

    let before_claim = channel
        .call(
            "resolveAppToolCall",
            call_args(resolve_params_json(
                "tok-1",
                1,
                "call-1",
                json!({"result": {"content": [{"type": "text", "text": "too early"}]}}),
            )),
        )
        .await
        .unwrap();
    assert!(!get_bool(&before_claim, "accepted"));

    let claim = channel
        .call(
            "claimAppToolCall",
            call_args(call_params_json("tok-1", 1, "call-1")),
        )
        .await
        .unwrap();
    assert!(get_bool(&claim, "accepted"));
    let claim_again = channel
        .call(
            "claimAppToolCall",
            call_args(call_params_json("tok-1", 1, "call-1")),
        )
        .await
        .unwrap();
    assert!(get_bool(&claim_again, "accepted"));

    let resolved = channel
        .call(
            "resolveAppToolCall",
            call_args(resolve_params_json(
                "tok-1",
                1,
                "call-1",
                json!({"result": {
                    "content": [{"type": "text", "text": "ok"}],
                    "structuredContent": {"value": 7},
                    "isError": false,
                    "_meta": {"fixture": true}
                }}),
            )),
        )
        .await
        .unwrap();
    assert!(get_bool(&resolved, "accepted"));
    let completion = tokio::time::timeout(Duration::from_secs(2), enqueued.completion)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(
        completion.content[0]
            .get("text")
            .and_then(|value| value.as_str()),
        Some("ok")
    );
    assert_eq!(completion.structured_content.as_ref().unwrap()["value"], 7);
    assert_eq!(completion.is_error, Some(false));
    assert_eq!(completion.meta.as_ref().unwrap()["fixture"], true);
    let resolved_again = channel
        .call(
            "resolveAppToolCall",
            call_args(resolve_params_json(
                "tok-1",
                1,
                "call-1",
                json!({"result": {"content": []}}),
            )),
        )
        .await
        .unwrap();
    assert!(!get_bool(&resolved_again, "accepted"));
    let claim_after = channel
        .call(
            "claimAppToolCall",
            call_args(call_params_json("tok-1", 1, "call-1")),
        )
        .await
        .unwrap();
    assert!(!get_bool(&claim_after, "accepted"));
    backend.with_state(|state| assert_eq!(state.published.len(), 1));

    // Error resolution propagates the message and publishes a cancellation.
    let failed = service
        .enqueue_tool_call(
            &invocation("tok-1", "echo", Map::new()),
            Some("call-2".to_owned()),
        )
        .unwrap();
    channel
        .call(
            "claimAppToolCall",
            call_args(call_params_json("tok-1", 1, "call-2")),
        )
        .await
        .unwrap();
    let resolved = channel
        .call(
            "resolveAppToolCall",
            call_args(resolve_params_json(
                "tok-1",
                1,
                "call-2",
                json!({"error": {"message": "bad tool"}}),
            )),
        )
        .await
        .unwrap();
    assert!(get_bool(&resolved, "accepted"));
    let error = tokio::time::timeout(Duration::from_secs(2), failed.completion)
        .await
        .unwrap()
        .unwrap()
        .unwrap_err();
    assert_eq!(rpc_error(&error).message, "bad tool");
    backend.with_state(|state| {
        let (_, _, call) = state.published.last().unwrap();
        assert_eq!(call.call_id, "call-2");
        assert_eq!(call.tool_name, "echo");
        assert_eq!(call.cancelled, Some(true));
        assert!(call.arguments.is_empty());
    });

    // Empty error message falls back to "App tool failed".
    let failed = service
        .enqueue_tool_call(
            &invocation("tok-1", "echo", Map::new()),
            Some("call-3".to_owned()),
        )
        .unwrap();
    channel
        .call(
            "claimAppToolCall",
            call_args(call_params_json("tok-1", 1, "call-3")),
        )
        .await
        .unwrap();
    channel
        .call(
            "resolveAppToolCall",
            call_args(resolve_params_json(
                "tok-1",
                1,
                "call-3",
                json!({"error": {"message": ""}}),
            )),
        )
        .await
        .unwrap();
    let error = tokio::time::timeout(Duration::from_secs(2), failed.completion)
        .await
        .unwrap()
        .unwrap()
        .unwrap_err();
    assert_eq!(rpc_error(&error).message, "App tool failed");

    // Async host invocation + generated call id.
    let published_before = backend.with_state(|state| state.published.len());
    let service_for_invoke = Arc::clone(&service);
    let invoke_task = tokio::spawn(async move {
        service_for_invoke
            .invoke_tool_call(
                invocation("tok-1", "echo", Map::new()),
                CancellationToken::never(),
            )
            .await
    });
    wait_until(Duration::from_secs(2), || {
        backend.with_state(|state| state.published.len()) > published_before
    })
    .await;
    let generated_call_id =
        backend.with_state(|state| state.published.last().unwrap().2.call_id.clone());
    assert!(!generated_call_id.is_empty());
    let claim = channel
        .call(
            "claimAppToolCall",
            call_args(call_params_json("tok-1", 1, &generated_call_id)),
        )
        .await
        .unwrap();
    assert!(get_bool(&claim, "accepted"));
    channel
        .call(
            "resolveAppToolCall",
            call_args(resolve_params_json(
                "tok-1",
                1,
                &generated_call_id,
                json!({"result": {"content": [{"type": "text", "text": "async ok"}]}}),
            )),
        )
        .await
        .unwrap();
    let result = invoke_task.await.unwrap().unwrap();
    assert_eq!(
        result.content[0]
            .get("text")
            .and_then(|value| value.as_str()),
        Some("async ok")
    );

    // Missing session / instance.
    let error = service
        .enqueue_tool_call(
            &AppToolInvocation {
                session_id: "missing-session".to_owned(),
                ..invocation("tok-1", "echo", Map::new())
            },
            None,
        )
        .err()
        .unwrap();
    assert_eq!(rpc_error(&error).message, "The srv app page is not running");

    // Oversized arguments are rejected before publishing.
    let mut big_args = Map::new();
    big_args.insert(
        "blob".to_owned(),
        json!("a".repeat(witcode_plugin_ui::MCP_APPS_APP_TOOL_ARGUMENTS_MAX_BYTES + 1)),
    );
    let error = service
        .enqueue_tool_call(&invocation("tok-1", "echo", big_args), None)
        .err()
        .unwrap();
    assert_eq!(
        rpc_error(&error).message,
        "App tool arguments are too large"
    );

    // Oversized result is converted into a settlement error (accepted=true).
    let oversized = service
        .enqueue_tool_call(
            &invocation("tok-1", "echo", Map::new()),
            Some("call-big".to_owned()),
        )
        .unwrap();
    channel
        .call(
            "claimAppToolCall",
            call_args(call_params_json("tok-1", 1, "call-big")),
        )
        .await
        .unwrap();
    let big_text = "b".repeat(witcode_plugin_ui::MCP_APPS_APP_TOOL_RESULT_MAX_BYTES);
    let resolved = channel
        .call(
            "resolveAppToolCall",
            call_args(resolve_params_json(
                "tok-1",
                1,
                "call-big",
                json!({"result": {"content": [{"type": "text", "text": big_text}]}}),
            )),
        )
        .await
        .unwrap();
    assert!(get_bool(&resolved, "accepted"));
    let error = tokio::time::timeout(Duration::from_secs(2), oversized.completion)
        .await
        .unwrap()
        .unwrap()
        .unwrap_err();
    assert!(rpc_error(&error).message.contains("exceeds"));

    // Latest instance per server wins; unregistering it restores the earlier one.
    channel
        .call(
            "registerAppTools",
            call_args(register_params_json(
                "tok-b",
                1,
                "srv",
                vec![tool_json("newer")],
            )),
        )
        .await
        .unwrap();
    backend.with_state(|state| {
        let definitions = &state.applied.last().unwrap().1;
        assert_eq!(definitions.len(), 1);
        assert_eq!(definitions[0].tool_name, "newer");
    });
    channel
        .call(
            "unregisterAppTools",
            call_args(instance_params_json("tok-b", 1)),
        )
        .await
        .unwrap();
    backend.with_state(|state| {
        let definitions = &state.applied.last().unwrap().1;
        assert_eq!(definitions.len(), 1);
        assert_eq!(definitions[0].tool_name, "echo");
    });

    // Reloading the same scope with a new generation drops the old one and
    // settles its pending calls.
    let old_pending = service
        .enqueue_tool_call(
            &invocation("tok-1", "echo", Map::new()),
            Some("old-call".to_owned()),
        )
        .unwrap();
    channel
        .call(
            "registerAppTools",
            call_args(register_params_json(
                "tok-1",
                2,
                "srv",
                vec![tool_json("reloaded")],
            )),
        )
        .await
        .unwrap();
    let error = tokio::time::timeout(Duration::from_secs(2), old_pending.completion)
        .await
        .unwrap()
        .unwrap()
        .unwrap_err();
    assert_eq!(rpc_error(&error).message, "App page was reloaded");

    // apply_tools returning None clears the session.
    backend.with_state(|state| state.apply_mode = ApplyMode::None);
    let registered = channel
        .call(
            "registerAppTools",
            call_args(register_params_json(
                "tok-1",
                2,
                "srv",
                vec![tool_json("anything")],
            )),
        )
        .await
        .unwrap();
    assert!(registered
        .get("tools")
        .unwrap()
        .as_array()
        .unwrap()
        .is_empty());
    let claim = channel
        .call(
            "claimAppToolCall",
            call_args(call_params_json("tok-1", 2, "any")),
        )
        .await
        .unwrap();
    assert!(!get_bool(&claim, "accepted"));

    // apply_tools filtering keeps only accepted model names.
    backend
        .with_state(|state| state.apply_mode = ApplyMode::Only(vec!["app__srv__keep".to_owned()]));
    let registered = channel
        .call(
            "registerAppTools",
            call_args(register_params_json(
                "tok-1",
                2,
                "srv",
                vec![tool_json("keep"), tool_json("drop")],
            )),
        )
        .await
        .unwrap();
    let tools = registered.get("tools").unwrap().as_array().unwrap();
    assert_eq!(tools.len(), 1);
    assert_eq!(get_str(&tools[0], "name"), "keep");
}

#[tokio::test]
async fn app_tools_claim_timeout_call_timeout_and_cancellation() {
    // Claim timeout (page never claims -> instance dropped).
    let harness = Harness::new().await;
    let backend = MockAppToolsBackend::new();
    let service = Arc::new(PluginUiAppToolsService::with_options(
        PluginUiAppToolsOptions {
            backend: Some(backend.clone()),
            claim_timeout: Duration::from_millis(40),
            call_timeout: Duration::from_secs(5),
        },
    ));
    witcode_plugin_ui::register_plugin_ui_app_tools_channel(&harness.server, Arc::clone(&service));
    let channel = harness.channel("plugin-ui-app-tools");
    channel
        .call(
            "registerAppTools",
            call_args(register_params_json(
                "tok-1",
                1,
                "srv",
                vec![tool_json("echo")],
            )),
        )
        .await
        .unwrap();
    let invoked = tokio::spawn({
        let service = Arc::clone(&service);
        async move {
            service
                .invoke_tool_call(
                    invocation("tok-1", "echo", Map::new()),
                    CancellationToken::never(),
                )
                .await
        }
    });
    wait_until(Duration::from_secs(2), || {
        backend.with_state(|state| !state.published.is_empty())
    })
    .await;
    let call_id = backend.with_state(|state| state.published[0].2.call_id.clone());
    let error = tokio::time::timeout(Duration::from_secs(2), invoked)
        .await
        .unwrap()
        .unwrap()
        .unwrap_err();
    assert_eq!(rpc_error(&error).message, "The srv app page is not running");
    backend.with_state(|state| {
        assert_eq!(state.published.len(), 2);
        let (_, _, call) = &state.published[1];
        assert_eq!(call.call_id, call_id);
        assert_eq!(call.cancelled, Some(true));
        let definitions = &state.applied.last().unwrap().1;
        assert!(
            definitions.is_empty(),
            "dropped instance must sync empty tools"
        );
    });
    let claim = channel
        .call(
            "claimAppToolCall",
            call_args(call_params_json("tok-1", 1, &call_id)),
        )
        .await
        .unwrap();
    assert!(!get_bool(&claim, "accepted"));

    // Call timeout (claimed but never resolved -> call settles with error).
    let harness = Harness::new().await;
    let backend = MockAppToolsBackend::new();
    let service = Arc::new(PluginUiAppToolsService::with_options(
        PluginUiAppToolsOptions {
            backend: Some(backend.clone()),
            claim_timeout: Duration::from_secs(5),
            call_timeout: Duration::from_millis(40),
        },
    ));
    witcode_plugin_ui::register_plugin_ui_app_tools_channel(&harness.server, Arc::clone(&service));
    let channel = harness.channel("plugin-ui-app-tools");
    channel
        .call(
            "registerAppTools",
            call_args(register_params_json(
                "tok-1",
                1,
                "srv",
                vec![tool_json("echo")],
            )),
        )
        .await
        .unwrap();
    let invoked = tokio::spawn({
        let service = Arc::clone(&service);
        async move {
            service
                .invoke_tool_call(
                    invocation("tok-1", "echo", Map::new()),
                    CancellationToken::never(),
                )
                .await
        }
    });
    wait_until(Duration::from_secs(2), || {
        backend.with_state(|state| !state.published.is_empty())
    })
    .await;
    let call_id = backend.with_state(|state| state.published[0].2.call_id.clone());
    let claim = channel
        .call(
            "claimAppToolCall",
            call_args(call_params_json("tok-1", 1, &call_id)),
        )
        .await
        .unwrap();
    assert!(get_bool(&claim, "accepted"));
    let error = tokio::time::timeout(Duration::from_secs(2), invoked)
        .await
        .unwrap()
        .unwrap()
        .unwrap_err();
    assert_eq!(
        rpc_error(&error).message,
        "App tool echo timed out after 40 ms"
    );
    backend.with_state(|state| {
        let (_, _, call) = state.published.last().unwrap();
        assert_eq!(call.call_id, call_id);
        assert_eq!(call.cancelled, Some(true));
    });
    let resolve = channel
        .call(
            "resolveAppToolCall",
            call_args(resolve_params_json(
                "tok-1",
                1,
                &call_id,
                json!({"result": {"content": []}}),
            )),
        )
        .await
        .unwrap();
    assert!(!get_bool(&resolve, "accepted"));
    // Instance is still registered after a call timeout.
    let removed = channel
        .call(
            "unregisterAppTools",
            call_args(instance_params_json("tok-1", 1)),
        )
        .await
        .unwrap();
    assert_eq!(get_i64(&removed, "removed"), 1);

    // Cancellation via host token (after admission, before claim and after claim).
    let harness = Harness::new().await;
    let backend = MockAppToolsBackend::new();
    let service = Arc::new(PluginUiAppToolsService::with_backend(backend.clone()));
    witcode_plugin_ui::register_plugin_ui_app_tools_channel(&harness.server, Arc::clone(&service));
    let channel = harness.channel("plugin-ui-app-tools");
    channel
        .call(
            "registerAppTools",
            call_args(register_params_json(
                "tok-1",
                1,
                "srv",
                vec![tool_json("echo")],
            )),
        )
        .await
        .unwrap();

    let source = CancellationTokenSource::new();
    let token = source.token();
    let invoked = tokio::spawn({
        let service = Arc::clone(&service);
        async move {
            service
                .invoke_tool_call(invocation("tok-1", "echo", Map::new()), token)
                .await
        }
    });
    wait_until(Duration::from_secs(2), || {
        backend.with_state(|state| state.published.len() == 1)
    })
    .await;
    let call_id = backend.with_state(|state| state.published[0].2.call_id.clone());
    source.cancel();
    let error = tokio::time::timeout(Duration::from_secs(2), invoked)
        .await
        .unwrap()
        .unwrap()
        .unwrap_err();
    assert_eq!(rpc_error(&error).message, "App tool call was cancelled");
    backend.with_state(|state| {
        assert_eq!(state.published.len(), 2);
        let (_, _, call) = &state.published[1];
        assert_eq!(call.call_id, call_id);
        assert_eq!(call.cancelled, Some(true));
    });
    let claim = channel
        .call(
            "claimAppToolCall",
            call_args(call_params_json("tok-1", 1, &call_id)),
        )
        .await
        .unwrap();
    assert!(!get_bool(&claim, "accepted"));

    // Cancel after claim.
    let source = CancellationTokenSource::new();
    let token = source.token();
    let invoked = tokio::spawn({
        let service = Arc::clone(&service);
        async move {
            service
                .invoke_tool_call(invocation("tok-1", "echo", Map::new()), token)
                .await
        }
    });
    wait_until(Duration::from_secs(2), || {
        backend.with_state(|state| state.published.len() == 3)
    })
    .await;
    let call_id = backend.with_state(|state| state.published[2].2.call_id.clone());
    let claim = channel
        .call(
            "claimAppToolCall",
            call_args(call_params_json("tok-1", 1, &call_id)),
        )
        .await
        .unwrap();
    assert!(get_bool(&claim, "accepted"));
    source.cancel();
    let error = tokio::time::timeout(Duration::from_secs(2), invoked)
        .await
        .unwrap()
        .unwrap()
        .unwrap_err();
    assert_eq!(rpc_error(&error).message, "App tool call was cancelled");
    let resolve = channel
        .call(
            "resolveAppToolCall",
            call_args(resolve_params_json(
                "tok-1",
                1,
                &call_id,
                json!({"result": {"content": []}}),
            )),
        )
        .await
        .unwrap();
    assert!(!get_bool(&resolve, "accepted"));

    // Pre-cancelled token never publishes.
    let source = CancellationTokenSource::new();
    source.cancel();
    let before = backend.with_state(|state| state.published.len());
    let error = service
        .invoke_tool_call(invocation("tok-1", "echo", Map::new()), source.token())
        .await
        .unwrap_err();
    assert_eq!(rpc_error(&error).message, "App tool call was cancelled");
    assert_eq!(backend.with_state(|state| state.published.len()), before);
}
