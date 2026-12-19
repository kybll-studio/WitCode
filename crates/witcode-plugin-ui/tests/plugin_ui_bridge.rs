mod common;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use common::{call_args, get_bool, get_i64, get_str, obj, rpc_error, s, wait_until, Harness};
use serde_json::json;
use witcode_plugin_ui::{
    assert_ui_read_resource_size, bridge_error, normalize_csp_origin,
    normalize_mcp_app_resource_meta, pick_html_content, pick_html_resource, McpAppInstance,
    McpReadResourceResult, McpResourceContent, PluginSandboxHandle, PluginSandboxRegisterInput,
    PluginUiBridgeBackend, PluginUiBridgeOptions, PluginUiBridgeService, PluginUiCallToolParams,
    PluginUiCallToolResult, PluginUiCancelCallResult, PluginUiCancelToolCallParams, PluginUiFuture,
    PluginUiListResourceTemplatesResult, PluginUiListResourcesParams, PluginUiListResourcesResult,
    PluginUiPluginScope, PluginUiPrepareSandboxParams, PluginUiReadMcpResourceParams,
    PluginUiReadResourceParams, PluginUiReadResourceResult, PluginUiResourceSubscriptionParams,
    PluginUiSurfaceEntry, PluginUiWorkspaceTarget, MCP_APPS_HTML_MAX_BYTES,
    MCP_APPS_UI_READ_RESOURCE_MAX_BYTES,
};
use witcode_rpc::{CancellationToken, Error, ServerChannel, Value};

fn instance_json(token: &str) -> Value {
    obj(vec![
        ("runtimeId", s("runtime-1")),
        ("generation", Value::Int(1)),
        ("appIdentity", s(&"a".repeat(64))),
        ("token", s(token)),
    ])
}

fn scope_json(token: &str) -> Value {
    obj(vec![
        ("workspacePath", s("/ws")),
        ("instance", instance_json(token)),
        ("sessionId", s("sess-1")),
        ("pluginId", s("plugin-1")),
        ("serverName", s("server-1")),
    ])
}

fn prepare_params_json(uri: &str) -> Value {
    obj(vec![
        ("workspacePath", s("/ws")),
        ("sessionId", s("sess-1")),
        ("pluginId", s("plugin-1")),
        ("serverName", s("server-1")),
        ("scopeId", s("tool:call-1")),
        ("resourceUri", s(uri)),
        ("ownerWebContentsId", Value::Int(7)),
        (
            "csp",
            obj(vec![(
                "connectDomains",
                Value::Array(vec![s("https://tool.example.com")]),
            )]),
        ),
        ("prefersBorder", Value::Bool(false)),
    ])
}

fn call_tool_params_json(token: &str, call_id: &str) -> Value {
    let Value::Object(mut entries) = scope_json(token) else {
        unreachable!()
    };
    entries.extend([
        ("toolName".to_owned(), s("echo")),
        ("arguments".to_owned(), obj(vec![("text", s("hi"))])),
        ("callId".to_owned(), s(call_id)),
    ]);
    Value::Object(entries)
}

fn cancel_params_json(token: &str, call_id: &str) -> Value {
    let Value::Object(mut entries) = scope_json(token) else {
        unreachable!()
    };
    entries.push(("callId".to_owned(), s(call_id)));
    Value::Object(entries)
}

#[derive(Clone)]
enum CallMode {
    Success(PluginUiCallToolResult),
    Error(String),
    WaitCancel,
    SleepIgnoreCancel(Duration),
}

struct MockState {
    open_count: usize,
    validate_count: usize,
    close_count: usize,
    recycle_count: usize,
    recycle_result: bool,
    read_count: usize,
    read_delay: Duration,
    read_result: Result<McpReadResourceResult, Error>,
    register_count: usize,
    register_inputs: Vec<PluginSandboxRegisterInput>,
    register_error: Option<String>,
    list_resources_result: Result<PluginUiListResourcesResult, Error>,
    call_count: usize,
    call_params: Vec<PluginUiCallToolParams>,
    call_started: bool,
    call_mode: CallMode,
    cancel_call_count: usize,
    cancel_call_params: Vec<PluginUiCancelToolCallParams>,
    read_ui_result: PluginUiReadResourceResult,
    list_templates_result: PluginUiListResourceTemplatesResult,
    subscribe_count: usize,
    unsubscribe_count: usize,
    surfaces: Vec<PluginUiSurfaceEntry>,
    surfaces_error: Option<String>,
}

impl MockState {
    fn new() -> Self {
        let instance = McpAppInstance {
            runtime_id: "runtime-1".to_owned(),
            generation: 1,
            app_identity: "a".repeat(64),
            token: "tok-1".to_owned(),
        };
        let meta = json!({
            "ui": {
                "csp": {"resourceDomains": ["https://cdn.example.com", "http://evil.example.com"]},
                "prefersBorder": true,
                "permissions": {"camera": {}, "clipboardWrite": {}},
                "backgroundRetention": true
            },
            "witcode/csp": {"unsafeEval": true, "wasmUnsafeEval": false},
            "openai/widgetHeightHint": 120.4,
            "openai/widgetMinFrameHeight": 60
        });
        let _ = instance;
        Self {
            open_count: 0,
            validate_count: 0,
            close_count: 0,
            recycle_count: 0,
            recycle_result: true,
            read_count: 0,
            read_delay: Duration::ZERO,
            read_result: Ok(McpReadResourceResult {
                contents: vec![
                    McpResourceContent {
                        uri: "ui://other".to_owned(),
                        mime_type: Some("text/plain".to_owned()),
                        text: Some("not html".to_owned()),
                        blob: None,
                        meta: None,
                    },
                    McpResourceContent {
                        uri: "ui://fixture".to_owned(),
                        mime_type: Some("text/html; charset=utf-8".to_owned()),
                        text: Some("<div>hi</div>".to_owned()),
                        blob: None,
                        meta: meta.as_object().cloned(),
                    },
                ],
            }),
            register_count: 0,
            register_inputs: Vec::new(),
            register_error: None,
            list_resources_result: Ok(PluginUiListResourcesResult {
                resources: vec![witcode_plugin_ui::PluginUiResourceDescriptor {
                    uri: "ui://fixture/a".to_owned(),
                    name: Some("A".to_owned()),
                    title: None,
                    description: None,
                    mime_type: Some("text/plain".to_owned()),
                    meta: None,
                }],
                next_cursor: Some("next-1".to_owned()),
            }),
            call_count: 0,
            call_params: Vec::new(),
            call_started: false,
            call_mode: CallMode::Success(PluginUiCallToolResult {
                content: vec![json!({"type": "text", "text": "ok"})
                    .as_object()
                    .unwrap()
                    .clone()],
                structured_content: Some(json!({"value": 42})),
                is_error: Some(false),
                meta: Some(json!({"fixture": true}).as_object().unwrap().clone()),
            }),
            cancel_call_count: 0,
            cancel_call_params: Vec::new(),
            read_ui_result: PluginUiReadResourceResult {
                contents: vec![witcode_plugin_ui::PluginUiResourceContent {
                    uri: "ui://fixture/data.json".to_owned(),
                    mime_type: Some("application/json".to_owned()),
                    text: Some("{\"ok\":true}".to_owned()),
                    blob: None,
                }],
            },
            list_templates_result: PluginUiListResourceTemplatesResult {
                resource_templates: vec![witcode_plugin_ui::PluginUiResourceTemplateDescriptor {
                    uri_template: "ui://fixture/{id}".to_owned(),
                    name: Some("template".to_owned()),
                    title: None,
                    description: None,
                    mime_type: None,
                }],
                next_cursor: None,
            },
            subscribe_count: 0,
            unsubscribe_count: 0,
            surfaces: vec![PluginUiSurfaceEntry {
                plugin_id: "plugin-1".to_owned(),
                plugin_name: "Fixture Plugin".to_owned(),
                id: "board".to_owned(),
                title: witcode_plugin_ui::SurfaceTitle::Text("Board".to_owned()),
                icon: Some("icon.png".to_owned()),
                server: "plugin:fixture:server".to_owned(),
                resource_uri: "ui://fixture/board".to_owned(),
                availability: "session".to_owned(),
            }],
            surfaces_error: None,
        }
    }
}

struct MockBackend {
    state: Arc<Mutex<MockState>>,
}

impl MockBackend {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            state: Arc::new(Mutex::new(MockState::new())),
        })
    }

    fn with_state<T>(&self, run: impl FnOnce(&mut MockState) -> T) -> T {
        let mut guard = self.state.lock().unwrap();
        run(&mut guard)
    }
}

impl PluginUiBridgeBackend for MockBackend {
    fn open_instance(
        &self,
        _params: &PluginUiPrepareSandboxParams,
    ) -> PluginUiFuture<'_, McpAppInstance> {
        let state = Arc::clone(&self.state);
        Box::pin(async move {
            let mut guard = state.lock().unwrap();
            guard.open_count += 1;
            Ok(McpAppInstance {
                runtime_id: "runtime-1".to_owned(),
                generation: 1,
                app_identity: "a".repeat(64),
                token: "tok-1".to_owned(),
            })
        })
    }

    fn validate_instance(&self, _params: &PluginUiPluginScope) -> PluginUiFuture<'_, ()> {
        let state = Arc::clone(&self.state);
        Box::pin(async move {
            state.lock().unwrap().validate_count += 1;
            Ok(())
        })
    }

    fn close_instance(&self, _params: &PluginUiPluginScope) -> PluginUiFuture<'_, ()> {
        let state = Arc::clone(&self.state);
        Box::pin(async move {
            state.lock().unwrap().close_count += 1;
            Ok(())
        })
    }

    fn recycle_instance(&self, _params: &PluginUiPluginScope) -> PluginUiFuture<'_, bool> {
        let state = Arc::clone(&self.state);
        Box::pin(async move {
            let mut guard = state.lock().unwrap();
            guard.recycle_count += 1;
            Ok(guard.recycle_result)
        })
    }

    fn read_mcp_resource(
        &self,
        _params: PluginUiReadMcpResourceParams,
    ) -> PluginUiFuture<'_, McpReadResourceResult> {
        let state = Arc::clone(&self.state);
        Box::pin(async move {
            let (delay, result) = {
                let mut guard = state.lock().unwrap();
                guard.read_count += 1;
                (guard.read_delay, guard.read_result.clone())
            };
            if !delay.is_zero() {
                tokio::time::sleep(delay).await;
            }
            result
        })
    }

    fn register_sandbox(
        &self,
        input: PluginSandboxRegisterInput,
    ) -> PluginUiFuture<'_, PluginSandboxHandle> {
        let state = Arc::clone(&self.state);
        Box::pin(async move {
            let mut guard = state.lock().unwrap();
            guard.register_count += 1;
            guard.register_inputs.push(input.clone());
            if let Some(message) = git_register_error(&guard) {
                return Err(Error::new(message));
            }
            let partition = format!(
                "persist:{}",
                input.server_name.as_deref().unwrap_or("gen-ui")
            );
            Ok(PluginSandboxHandle {
                instance: input.instance.clone(),
                sandbox_id: format!("sandbox-{}", guard.register_count),
                init_id: 7,
                shell_url: "app://plugin-sandbox/shell".to_owned(),
                partition,
                resource_meta: Some(json!({"prefersBorder": true})),
            })
        })
    }

    fn call_mcp_tool_for_ui(
        &self,
        params: PluginUiCallToolParams,
        cancellation: CancellationToken,
    ) -> PluginUiFuture<'_, PluginUiCallToolResult> {
        let state = Arc::clone(&self.state);
        Box::pin(async move {
            let mode = {
                let mut guard = state.lock().unwrap();
                guard.call_count += 1;
                guard.call_params.push(params);
                guard.call_started = true;
                guard.call_mode.clone()
            };
            match mode {
                CallMode::Success(result) => Ok(result),
                CallMode::Error(message) => Err(Error::new(message)),
                CallMode::WaitCancel => {
                    tokio::select! {
                        _ = cancellation.cancelled() => Err(Error::named("AbortError", "backend cancelled")),
                        _ = tokio::time::sleep(Duration::from_secs(30)) => Ok(PluginUiCallToolResult {
                            content: Vec::new(),
                            structured_content: None,
                            is_error: None,
                            meta: None,
                        }),
                    }
                }
                CallMode::SleepIgnoreCancel(duration) => {
                    tokio::time::sleep(duration).await;
                    Ok(PluginUiCallToolResult {
                        content: Vec::new(),
                        structured_content: None,
                        is_error: None,
                        meta: None,
                    })
                }
            }
        })
    }

    fn cancel_mcp_tool_call_for_ui(
        &self,
        params: &PluginUiCancelToolCallParams,
    ) -> PluginUiFuture<'_, PluginUiCancelCallResult> {
        let state = Arc::clone(&self.state);
        let params = params.clone();
        Box::pin(async move {
            let mut guard = state.lock().unwrap();
            guard.cancel_call_count += 1;
            guard.cancel_call_params.push(params);
            Ok(PluginUiCancelCallResult { cancelled: false })
        })
    }

    fn read_mcp_resource_for_ui(
        &self,
        _params: &PluginUiReadResourceParams,
    ) -> PluginUiFuture<'_, PluginUiReadResourceResult> {
        let state = Arc::clone(&self.state);
        Box::pin(async move { Ok(state.lock().unwrap().read_ui_result.clone()) })
    }

    fn list_mcp_resources_for_ui(
        &self,
        _params: &PluginUiListResourcesParams,
    ) -> PluginUiFuture<'_, PluginUiListResourcesResult> {
        let state = Arc::clone(&self.state);
        Box::pin(async move { state.lock().unwrap().list_resources_result.clone() })
    }

    fn list_mcp_resource_templates_for_ui(
        &self,
        _params: &PluginUiListResourcesParams,
    ) -> PluginUiFuture<'_, PluginUiListResourceTemplatesResult> {
        let state = Arc::clone(&self.state);
        Box::pin(async move { Ok(state.lock().unwrap().list_templates_result.clone()) })
    }

    fn subscribe_mcp_resource_for_ui(
        &self,
        _params: &PluginUiResourceSubscriptionParams,
    ) -> PluginUiFuture<'_, ()> {
        let state = Arc::clone(&self.state);
        Box::pin(async move {
            state.lock().unwrap().subscribe_count += 1;
            Ok(())
        })
    }

    fn unsubscribe_mcp_resource_for_ui(
        &self,
        _params: &PluginUiResourceSubscriptionParams,
    ) -> PluginUiFuture<'_, ()> {
        let state = Arc::clone(&self.state);
        Box::pin(async move {
            state.lock().unwrap().unsubscribe_count += 1;
            Ok(())
        })
    }

    fn list_plugin_ui_surfaces(
        &self,
        _params: &PluginUiWorkspaceTarget,
    ) -> PluginUiFuture<'_, Vec<PluginUiSurfaceEntry>> {
        let state = Arc::clone(&self.state);
        Box::pin(async move {
            let guard = state.lock().unwrap();
            if let Some(message) = &guard.surfaces_error {
                return Err(Error::new(message.clone()));
            }
            Ok(guard.surfaces.clone())
        })
    }
}

fn git_register_error(state: &MockState) -> Option<String> {
    state.register_error.clone()
}

#[tokio::test]
async fn bridge_without_backend_fails_explicitly_and_unknown_methods_events() {
    let harness = Harness::new().await;
    let service = Arc::new(PluginUiBridgeService::new());
    witcode_plugin_ui::register_plugin_ui_bridge_channel(&harness.server, Arc::clone(&service));
    let channel = harness.channel("plugin-ui-bridge");

    let error = channel
        .call(
            "prepareSandbox",
            call_args(prepare_params_json("ui://fixture")),
        )
        .await
        .unwrap_err();
    let rpc = rpc_error(&error);
    assert_eq!(
        rpc.message,
        "Plugin UI instance identity are unavailable in this runtime"
    );
    assert_eq!(rpc.code, Some(Value::String("unavailable".to_owned())));

    let error = channel
        .call("callTool", call_args(call_tool_params_json("tok-1", "c1")))
        .await
        .unwrap_err();
    assert_eq!(
        rpc_error(&error).message,
        "Plugin UI tool calls are unavailable in this runtime"
    );

    let read_params = {
        let Value::Object(mut entries) = scope_json("tok-1") else {
            unreachable!()
        };
        entries.push(("uri".to_owned(), s("ui://fixture/a")));
        Value::Object(entries)
    };
    let error = channel
        .call("readResource", call_args(read_params.clone()))
        .await
        .unwrap_err();
    assert_eq!(
        rpc_error(&error).message,
        "Plugin UI resource reads are unavailable in this runtime"
    );

    let error = channel
        .call("listResources", call_args(read_params))
        .await
        .unwrap_err();
    assert_eq!(
        rpc_error(&error).message,
        "Plugin UI resource listing are unavailable in this runtime"
    );

    let subscription_params = {
        let Value::Object(mut entries) = scope_json("tok-1") else {
            unreachable!()
        };
        entries.extend([
            ("scopeId".to_owned(), s("scope-1")),
            ("generation".to_owned(), Value::Int(1)),
            ("uri".to_owned(), s("ui://fixture/a")),
        ]);
        Value::Object(entries)
    };
    let error = channel
        .call("subscribeResource", call_args(subscription_params))
        .await
        .unwrap_err();
    assert_eq!(
        rpc_error(&error).message,
        "Plugin UI resource subscriptions are unavailable in this runtime"
    );

    let error = channel
        .call("validateInstance", call_args(scope_json("tok-1")))
        .await
        .unwrap_err();
    assert_eq!(
        rpc_error(&error).message,
        "Plugin UI instance validation is unavailable in this runtime"
    );

    let cancelled = channel
        .call(
            "cancelToolCall",
            call_args(cancel_params_json("tok-1", "c1")),
        )
        .await
        .unwrap();
    assert!(!get_bool(&cancelled, "cancelled"));

    let error = channel
        .call(
            "listSurfaces",
            call_args(obj(vec![("workspacePath", s("/ws"))])),
        )
        .await
        .unwrap_err();
    assert_eq!(
        rpc_error(&error).message,
        "Plugin UI surfaces are unavailable in this runtime"
    );

    let error = channel
        .call("doesNotExist", call_args(obj(vec![])))
        .await
        .unwrap_err();
    assert_eq!(rpc_error(&error).message, "Method not found: doesNotExist");

    let listen_error = witcode_plugin_ui::PluginUiBridgeChannel::new(service)
        .listen(
            Arc::new("ctx".to_owned()),
            "onSomething",
            Value::Undefined,
            Arc::new(|_| {}),
        )
        .err()
        .expect("unknown event rejects");
    assert_eq!(
        rpc_error(&listen_error).message,
        "Event not found: onSomething"
    );
}

#[tokio::test]
async fn prepare_sandbox_picks_html_merges_meta_and_coalesces_concurrent_calls() {
    let harness = Harness::new().await;
    let backend = MockBackend::new();
    let service = Arc::new(PluginUiBridgeService::with_backend(backend.clone()));
    witcode_plugin_ui::register_plugin_ui_bridge_channel(&harness.server, Arc::clone(&service));
    let channel = harness.channel("plugin-ui-bridge");

    let handle = channel
        .call(
            "prepareSandbox",
            call_args(prepare_params_json("ui://fixture")),
        )
        .await
        .unwrap();
    assert_eq!(get_str(&handle, "sandboxId"), "sandbox-1");
    assert_eq!(get_i64(&handle, "initId"), 7);
    assert_eq!(get_str(&handle, "shellUrl"), "app://plugin-sandbox/shell");
    assert_eq!(get_str(&handle, "partition"), "persist:server-1");
    assert_eq!(
        get_str(handle.get("instance").unwrap(), "runtimeId"),
        "runtime-1"
    );
    assert!(get_bool(
        handle.get("resourceMeta").unwrap(),
        "prefersBorder"
    ));

    let registered = backend.with_state(|state| {
        assert_eq!(state.open_count, 1);
        assert_eq!(state.read_count, 1);
        assert_eq!(state.register_count, 1);
        state.register_inputs[0].clone()
    });
    assert_eq!(registered.html, "<div>hi</div>");
    assert_eq!(registered.owner_web_contents_id, 7);
    assert_eq!(registered.scope_id, "tool:call-1");
    assert_eq!(registered.plugin_id.as_deref(), Some("plugin-1"));
    assert_eq!(registered.server_name.as_deref(), Some("server-1"));
    assert!(registered.content_kind.is_none());
    assert!(registered.workspace_identity.is_none());
    let csp = registered.csp.as_ref().expect("resource-level csp wins");
    assert_eq!(
        csp.resource_domains.as_deref(),
        Some(&["https://cdn.example.com".to_owned()][..])
    );
    assert!(csp.connect_domains.is_none());
    assert_eq!(registered.prefers_border, Some(true));
    assert_eq!(registered.height_hint, Some(120));
    assert_eq!(registered.min_frame_height, Some(60));
    assert_eq!(registered.show_inline, None);
    assert_eq!(registered.background_retention, Some(true));
    let relaxations = registered.csp_relaxations.as_ref().unwrap();
    assert_eq!(relaxations.unsafe_eval, Some(true));
    assert_eq!(relaxations.wasm_unsafe_eval, None);
    assert_eq!(
        registered.permissions.as_deref(),
        Some(&["camera".to_owned(), "clipboardWrite".to_owned()][..])
    );

    // Concurrent prepare calls with the same credential + URI merge the HTML
    // read and sandbox registration, returning the same handle.
    backend.with_state(|state| {
        state.read_count = 0;
        state.register_count = 0;
        state.register_inputs.clear();
        state.read_delay = Duration::from_millis(60);
    });
    let channel_a = channel.clone();
    let channel_b = channel.clone();
    let call_a = tokio::spawn(async move {
        channel_a
            .call(
                "prepareSandbox",
                call_args(prepare_params_json("ui://fixture")),
            )
            .await
    });
    let call_b = tokio::spawn(async move {
        channel_b
            .call(
                "prepareSandbox",
                call_args(prepare_params_json("ui://fixture")),
            )
            .await
    });
    let handle_a = call_a.await.unwrap().unwrap();
    let handle_b = call_b.await.unwrap().unwrap();
    assert_eq!(
        get_str(&handle_a, "sandboxId"),
        get_str(&handle_b, "sandboxId")
    );
    assert_eq!(get_i64(&handle_a, "initId"), get_i64(&handle_b, "initId"));
    let (reads, registers, opens) = backend.with_state(|state| {
        assert_eq!(state.register_count, 1);
        (state.read_count, state.register_count, state.open_count)
    });
    assert_eq!(reads, 1);
    assert_eq!(registers, 1);
    assert_eq!(opens, 3);

    // Sequential re-prepare reads fresh HTML again.
    let handle_c = channel
        .call(
            "prepareSandbox",
            call_args(prepare_params_json("ui://fixture")),
        )
        .await
        .unwrap();
    assert_eq!(get_str(&handle_c, "sandboxId"), "sandbox-2");
    backend.with_state(|state| {
        assert_eq!(state.read_count, 2);
        assert_eq!(state.register_count, 2);
    });
}

#[tokio::test]
async fn prepare_sandbox_validation_errors_close_instance_and_list_meta_fallback() {
    let harness = Harness::new().await;
    let backend = MockBackend::new();
    let service = Arc::new(PluginUiBridgeService::with_backend(backend.clone()));
    witcode_plugin_ui::register_plugin_ui_bridge_channel(&harness.server, Arc::clone(&service));
    let channel = harness.channel("plugin-ui-bridge");

    // Missing resource-level _meta falls back to resources/list entry meta.
    backend.with_state(|state| {
        let Ok(McpReadResourceResult { contents }) = &mut state.read_result else {
            unreachable!()
        };
        contents[1].meta = None;
        state.list_resources_result = Ok(PluginUiListResourcesResult {
            resources: vec![witcode_plugin_ui::PluginUiResourceDescriptor {
                uri: "ui://fixture".to_owned(),
                name: None,
                title: None,
                description: None,
                mime_type: None,
                meta: json!({
                    "ui": {"prefersBorder": true, "csp": {"resourceDomains": ["https://list.example.com"]}}
                })
                .as_object()
                .cloned(),
            }],
            next_cursor: None,
        });
    });
    channel
        .call(
            "prepareSandbox",
            call_args(prepare_params_json("ui://fixture")),
        )
        .await
        .unwrap();
    let registered = backend.with_state(|state| state.register_inputs.last().unwrap().clone());
    assert_eq!(registered.prefers_border, Some(true));
    assert_eq!(
        registered.csp.as_ref().unwrap().resource_domains.as_deref(),
        Some(&["https://list.example.com".to_owned()][..])
    );

    // resources/list failure is non-fatal: tool-level declarations apply.
    backend.with_state(|state| {
        let Ok(McpReadResourceResult { contents }) = &mut state.read_result else {
            unreachable!()
        };
        contents[1].meta = None;
        state.list_resources_result = Err(Error::new("list failed"));
        state.close_count = 0;
    });
    let handle = channel
        .call(
            "prepareSandbox",
            call_args(prepare_params_json("ui://fixture")),
        )
        .await
        .unwrap();
    assert_eq!(get_str(&handle, "sandboxId"), "sandbox-2");
    let registered = backend.with_state(|state| state.register_inputs.last().unwrap().clone());
    assert_eq!(registered.prefers_border, Some(false));
    assert_eq!(
        registered.csp.as_ref().unwrap().connect_domains.as_deref(),
        Some(&["https://tool.example.com".to_owned()][..])
    );
    assert_eq!(backend.with_state(|state| state.close_count), 0);

    // Read failure closes the opened instance once and propagates the error.
    backend.with_state(|state| {
        state.read_result = Err(Error::new("read failed"));
    });
    let error = channel
        .call(
            "prepareSandbox",
            call_args(prepare_params_json("ui://fixture")),
        )
        .await
        .unwrap_err();
    assert_eq!(rpc_error(&error).message, "read failed");
    assert_eq!(backend.with_state(|state| state.close_count), 1);

    // Empty contents -> resource_not_found (and close).
    backend.with_state(|state| {
        state.read_result = Ok(McpReadResourceResult {
            contents: Vec::new(),
        });
    });
    let error = channel
        .call(
            "prepareSandbox",
            call_args(prepare_params_json("ui://fixture")),
        )
        .await
        .unwrap_err();
    let rpc = rpc_error(&error);
    assert_eq!(rpc.message, "MCP resource has no contents: ui://fixture");
    assert_eq!(
        rpc.code,
        Some(Value::String("resource_not_found".to_owned()))
    );
    assert_eq!(backend.with_state(|state| state.close_count), 2);

    // Non-HTML mimeType -> unsupported_mime_type.
    backend.with_state(|state| {
        state.read_result = Ok(McpReadResourceResult {
            contents: vec![McpResourceContent {
                uri: "ui://fixture".to_owned(),
                mime_type: Some("image/png".to_owned()),
                text: Some("x".to_owned()),
                blob: None,
                meta: None,
            }],
        });
    });
    let error = channel
        .call(
            "prepareSandbox",
            call_args(prepare_params_json("ui://fixture")),
        )
        .await
        .unwrap_err();
    let rpc = rpc_error(&error);
    assert_eq!(rpc.message, "MCP resource mimeType is not HTML: image/png");
    assert_eq!(
        rpc.code,
        Some(Value::String("unsupported_mime_type".to_owned()))
    );
    assert_eq!(backend.with_state(|state| state.close_count), 3);

    // HTML returned as blob is rejected, not decoded.
    backend.with_state(|state| {
        state.read_result = Ok(McpReadResourceResult {
            contents: vec![McpResourceContent {
                uri: "ui://fixture".to_owned(),
                mime_type: Some("text/html".to_owned()),
                text: None,
                blob: Some("PGh0bWw+".to_owned()),
                meta: None,
            }],
        });
    });
    let error = channel
        .call(
            "prepareSandbox",
            call_args(prepare_params_json("ui://fixture")),
        )
        .await
        .unwrap_err();
    assert_eq!(
        rpc_error(&error).message,
        "MCP resource must return HTML as text, blob is not accepted"
    );
    assert_eq!(backend.with_state(|state| state.close_count), 4);

    // Register failure also closes the opened instance.
    backend.with_state(|state| {
        state.read_result = Ok(mock_default_read());
        state.register_error = Some("register failed".to_owned());
    });
    let error = channel
        .call(
            "prepareSandbox",
            call_args(prepare_params_json("ui://fixture")),
        )
        .await
        .unwrap_err();
    assert_eq!(rpc_error(&error).message, "register failed");
    assert_eq!(backend.with_state(|state| state.close_count), 5);

    // Invalid params are rejected before touching the backend.
    let mut bad = prepare_params_json("ui://fixture");
    if let Value::Object(entries) = &mut bad {
        entries.retain(|(key, _)| key != "workspacePath");
    }
    let error = channel
        .call("prepareSandbox", call_args(bad))
        .await
        .unwrap_err();
    assert!(rpc_error(&error)
        .message
        .contains("Invalid params for prepareSandbox"));
}

fn mock_default_read() -> McpReadResourceResult {
    McpReadResourceResult {
        contents: vec![McpResourceContent {
            uri: "ui://fixture".to_owned(),
            mime_type: Some("text/html".to_owned()),
            text: Some("<div>default</div>".to_owned()),
            blob: None,
            meta: None,
        }],
    }
}

#[test]
fn html_selection_size_guards_and_meta_normalization() {
    let empty = pick_html_resource(
        &McpReadResourceResult {
            contents: Vec::new(),
        },
        "ui://x",
    )
    .unwrap_err();
    assert_eq!(
        rpc_error(&empty).code,
        Some(Value::String("resource_not_found".to_owned()))
    );

    let first_html = pick_html_resource(
        &McpReadResourceResult {
            contents: vec![
                McpResourceContent {
                    uri: "ui://other".to_owned(),
                    mime_type: Some("text/html; profile=mcp-app".to_owned()),
                    text: Some("<b>fallback</b>".to_owned()),
                    blob: None,
                    meta: None,
                },
                McpResourceContent {
                    uri: "ui://x".to_owned(),
                    mime_type: Some("application/json".to_owned()),
                    text: Some("{}".to_owned()),
                    blob: None,
                    meta: None,
                },
            ],
        },
        "ui://x",
    )
    .unwrap();
    assert_eq!(first_html.html, "<b>fallback</b>");
    assert_eq!(
        pick_html_content(
            &McpReadResourceResult {
                contents: vec![McpResourceContent {
                    uri: "ui://x".to_owned(),
                    mime_type: Some("text/html;charset=utf-8".to_owned()),
                    text: Some("<i>ok</i>".to_owned()),
                    blob: None,
                    meta: None,
                }],
            },
            "ui://x",
        )
        .unwrap(),
        "<i>ok</i>"
    );

    let oversized = pick_html_resource(
        &McpReadResourceResult {
            contents: vec![McpResourceContent {
                uri: "ui://x".to_owned(),
                mime_type: Some("text/html".to_owned()),
                text: Some("a".repeat(MCP_APPS_HTML_MAX_BYTES + 1)),
                blob: None,
                meta: None,
            }],
        },
        "ui://x",
    )
    .unwrap_err();
    let rpc = rpc_error(&oversized);
    assert_eq!(
        rpc.code,
        Some(Value::String("resource_too_large".to_owned()))
    );
    assert!(rpc.message.contains("exceeds"));

    let too_large = assert_ui_read_resource_size(
        &PluginUiReadResourceResult {
            contents: vec![witcode_plugin_ui::PluginUiResourceContent {
                uri: "ui://x".to_owned(),
                mime_type: Some("text/plain".to_owned()),
                text: Some("a".repeat(MCP_APPS_UI_READ_RESOURCE_MAX_BYTES + 1)),
                blob: None,
            }],
        },
        "ui://x",
    )
    .unwrap_err();
    let rpc = rpc_error(&too_large);
    assert_eq!(
        rpc.code,
        Some(Value::String("resource_too_large".to_owned()))
    );
    assert!(rpc.message.contains("exceeding the 8388608 byte limit"));

    // Blob base64 decoded length: 4 chars = 3 bytes; >> 8 MiB rejects.
    let big_blob = "A".repeat(((MCP_APPS_UI_READ_RESOURCE_MAX_BYTES / 3) + 2) * 4);
    let too_large = assert_ui_read_resource_size(
        &PluginUiReadResourceResult {
            contents: vec![witcode_plugin_ui::PluginUiResourceContent {
                uri: "ui://x".to_owned(),
                mime_type: Some("application/octet-stream".to_owned()),
                text: None,
                blob: Some(big_blob),
            }],
        },
        "ui://x",
    )
    .unwrap_err();
    assert_eq!(
        rpc_error(&too_large).code,
        Some(Value::String("resource_too_large".to_owned()))
    );

    // CSP origin normalization.
    assert_eq!(
        normalize_csp_origin(&json!("https://Example.COM:443/")),
        Some("https://example.com".to_owned())
    );
    assert_eq!(
        normalize_csp_origin(&json!("http://127.0.0.1:8080")),
        Some("http://127.0.0.1:8080".to_owned())
    );
    assert_eq!(
        normalize_csp_origin(&json!("ws://127.0.0.1:9000")),
        Some("ws://127.0.0.1:9000".to_owned())
    );
    assert_eq!(normalize_csp_origin(&json!("http://localhost:8080")), None);
    assert_eq!(normalize_csp_origin(&json!("http://example.com")), None);
    assert_eq!(
        normalize_csp_origin(&json!("https://user@example.com")),
        None
    );
    assert_eq!(
        normalize_csp_origin(&json!("https://example.com/path")),
        None
    );
    assert_eq!(
        normalize_csp_origin(&json!("https://example.com?x=1")),
        None
    );
    assert_eq!(
        normalize_csp_origin(&json!("https://example.com#hash")),
        None
    );

    // Resource meta normalization (modern + legacy aliases).
    let meta = json!({
        "ui": {
            "csp": {
                "connectDomains": ["wss://ws.example.com", "not a url", "wss://ws.example.com"],
                "frameDomains": []
            },
            "prefersBorder": true,
            "showInline": true,
            "backgroundRetention": false,
            "permissions": {"camera": {}, "microphone": false, "geolocation": {}, "unknown": {}}
        },
        "openai/widgetHeightHint": 99.6,
        "openai/widgetMinFrameHeight": 40,
        "openai/widgetCSP": {"resource_domains": ["https://legacy.example.com"]},
        "witcode/csp": {"unsafeEval": true, "wasmUnsafeEval": true}
    });
    let normalized = normalize_mcp_app_resource_meta(meta.as_object()).expect("meta present");
    let csp = normalized.csp.as_ref().unwrap();
    assert_eq!(
        csp.connect_domains.as_deref(),
        Some(&["wss://ws.example.com".to_owned()][..])
    );
    assert_eq!(csp.frame_domains, Some(Vec::new()));
    assert_eq!(normalized.prefers_border, Some(true));
    assert_eq!(normalized.show_inline, Some(true));
    assert_eq!(normalized.background_retention, Some(false));
    assert_eq!(normalized.height_hint, Some(100));
    assert_eq!(normalized.min_frame_height, Some(40));
    assert_eq!(
        normalized.permissions.as_deref(),
        Some(&["camera".to_owned(), "geolocation".to_owned()][..])
    );
    let relaxations = normalized.csp_relaxations.as_ref().unwrap();
    assert_eq!(relaxations.unsafe_eval, Some(true));
    assert_eq!(relaxations.wasm_unsafe_eval, Some(true));

    let legacy = normalize_mcp_app_resource_meta(
        json!({
            "openai/widgetPrefersBorder": true,
            "openai/widgetCSP": {"resource_domains": ["https://legacy.example.com", "bad"]}
        })
        .as_object(),
    )
    .unwrap();
    assert_eq!(legacy.prefers_border, Some(true));
    assert_eq!(
        legacy.csp.unwrap().resource_domains.as_deref(),
        Some(&["https://legacy.example.com".to_owned()][..])
    );

    assert!(normalize_mcp_app_resource_meta(json!({}).as_object()).is_none());
    assert!(normalize_mcp_app_resource_meta(None).is_none());
}

#[tokio::test]
async fn call_tool_success_duplicate_and_failure() {
    let harness = Harness::new().await;
    let backend = MockBackend::new();
    let service = Arc::new(PluginUiBridgeService::with_backend(backend.clone()));
    witcode_plugin_ui::register_plugin_ui_bridge_channel(&harness.server, Arc::clone(&service));
    let channel = harness.channel("plugin-ui-bridge");

    let result = channel
        .call("callTool", call_args(call_tool_params_json("tok-1", "c1")))
        .await
        .unwrap();
    let content = result.get("content").unwrap().as_array().unwrap();
    assert_eq!(get_str(&content[0], "text"), "ok");
    assert_eq!(
        get_i64(result.get("structuredContent").unwrap(), "value"),
        42
    );
    assert!(!get_bool(&result, "isError"));
    assert!(get_bool(result.get("_meta").unwrap(), "fixture"));
    assert_eq!(service.pending_tool_call_count(), 0);

    // Duplicate callId is rejected while pending and after completion.
    backend.with_state(|state| {
        state.call_mode = CallMode::WaitCancel;
        state.call_started = false;
    });
    let channel_a = channel.clone();
    let pending_call = tokio::spawn(async move {
        channel_a
            .call("callTool", call_args(call_tool_params_json("tok-1", "c2")))
            .await
    });
    wait_until(Duration::from_secs(2), || {
        backend.with_state(|state| state.call_started)
    })
    .await;
    let duplicate = channel
        .call("callTool", call_args(call_tool_params_json("tok-1", "c2")))
        .await
        .unwrap_err();
    assert_eq!(rpc_error(&duplicate).message, "Duplicate MCP App callId");
    let cancelled = channel
        .call(
            "cancelToolCall",
            call_args(cancel_params_json("tok-1", "c2")),
        )
        .await
        .unwrap();
    assert!(get_bool(&cancelled, "cancelled"));
    let pending_result = pending_call.await.unwrap().unwrap_err();
    assert_eq!(
        rpc_error(&pending_result).message,
        "MCP App tool call was cancelled"
    );
    assert_eq!(rpc_error(&pending_result).name, "AbortError");
    let duplicate_after = channel
        .call("callTool", call_args(call_tool_params_json("tok-1", "c2")))
        .await
        .unwrap_err();
    assert_eq!(
        rpc_error(&duplicate_after).message,
        "Duplicate MCP App callId"
    );

    // Backend failure propagates unchanged and cleans up pending state.
    backend.with_state(|state| {
        state.call_mode = CallMode::Error("mcp tool exploded".to_owned());
    });
    let error = channel
        .call("callTool", call_args(call_tool_params_json("tok-1", "c3")))
        .await
        .unwrap_err();
    assert_eq!(rpc_error(&error).message, "mcp tool exploded");
    assert_eq!(service.pending_tool_call_count(), 0);

    // Invalid params error.
    let error = channel
        .call("callTool", call_args(obj(vec![("toolName", s("echo"))])))
        .await
        .unwrap_err();
    assert!(rpc_error(&error)
        .message
        .contains("Invalid params for callTool"));
}

#[tokio::test]
async fn call_tool_cancel_before_admission_and_during_call() {
    let harness = Harness::new().await;
    let backend = MockBackend::new();
    let service = Arc::new(PluginUiBridgeService::with_backend(backend.clone()));
    witcode_plugin_ui::register_plugin_ui_bridge_channel(&harness.server, Arc::clone(&service));
    let channel = harness.channel("plugin-ui-bridge");

    // Cancel before admission returns false and retires the callId.
    let cancelled = channel
        .call(
            "cancelToolCall",
            call_args(cancel_params_json("tok-1", "pre")),
        )
        .await
        .unwrap();
    assert!(!get_bool(&cancelled, "cancelled"));
    let error = channel
        .call("callTool", call_args(call_tool_params_json("tok-1", "pre")))
        .await
        .unwrap_err();
    assert_eq!(rpc_error(&error).message, "Duplicate MCP App callId");
    assert_eq!(backend.with_state(|state| state.call_count), 0);

    // Cancel during admission aborts the waiting call and reports true once.
    backend.with_state(|state| {
        state.call_mode = CallMode::WaitCancel;
        state.call_started = false;
    });
    let channel_for_call = channel.clone();
    let call_task = tokio::spawn(async move {
        channel_for_call
            .call(
                "callTool",
                call_args(call_tool_params_json("tok-1", "c-mid")),
            )
            .await
    });
    wait_until(Duration::from_secs(2), || {
        backend.with_state(|state| state.call_started)
    })
    .await;
    let first = channel
        .call(
            "cancelToolCall",
            call_args(cancel_params_json("tok-1", "c-mid")),
        )
        .await
        .unwrap();
    assert!(get_bool(&first, "cancelled"));
    let second = channel
        .call(
            "cancelToolCall",
            call_args(cancel_params_json("tok-1", "c-mid")),
        )
        .await
        .unwrap();
    assert!(!get_bool(&second, "cancelled"));
    let call_result = call_task.await.unwrap().unwrap_err();
    assert_eq!(rpc_error(&call_result).name, "AbortError");
    assert_eq!(
        rpc_error(&call_result).message,
        "MCP App tool call was cancelled"
    );
    let (cancel_calls, last_cancel_id) = backend.with_state(|state| {
        (
            state.cancel_call_count,
            state
                .cancel_call_params
                .last()
                .map(|params| params.call_id.clone()),
        )
    });
    // Upstream forwards every cancelToolCall to the agent-side backend, including
    // cancels for calls that are not (or no longer) pending locally.
    assert_eq!(cancel_calls, 3);
    assert_eq!(last_cancel_id.as_deref(), Some("c-mid"));
    assert_eq!(service.pending_tool_call_count(), 0);
}

#[tokio::test]
async fn call_tool_timeout_and_instance_lifecycle() {
    let harness = Harness::new().await;
    let backend = MockBackend::new();
    let service = Arc::new(PluginUiBridgeService::with_options(PluginUiBridgeOptions {
        backend: Some(backend.clone()),
        tool_call_timeout: Some(Duration::from_millis(40)),
    }));
    witcode_plugin_ui::register_plugin_ui_bridge_channel(&harness.server, Arc::clone(&service));
    let channel = harness.channel("plugin-ui-bridge");

    backend.with_state(|state| {
        state.call_mode = CallMode::SleepIgnoreCancel(Duration::from_secs(5));
    });
    let error = channel
        .call(
            "callTool",
            call_args(call_tool_params_json("tok-1", "timeout-1")),
        )
        .await
        .unwrap_err();
    let rpc = rpc_error(&error);
    assert_eq!(rpc.name, "TimeoutError");
    assert_eq!(rpc.code, Some(Value::String("timeout".to_owned())));
    assert_eq!(
        rpc.message,
        "Plugin UI tool call timeout-1 timed out after 40 ms"
    );
    assert_eq!(service.pending_tool_call_count(), 0);
    let (cancel_calls, cancel_id) = backend.with_state(|state| {
        (
            state.cancel_call_count,
            state
                .cancel_call_params
                .last()
                .map(|params| params.call_id.clone()),
        )
    });
    assert_eq!(cancel_calls, 1);
    assert_eq!(cancel_id.as_deref(), Some("timeout-1"));

    // validateInstance / recycleInstance passthrough.
    let validated = channel
        .call("validateInstance", call_args(scope_json("tok-1")))
        .await
        .unwrap();
    assert_eq!(validated, Value::Undefined);
    assert_eq!(backend.with_state(|state| state.validate_count), 1);
    let recycled = channel
        .call("recycleInstance", call_args(scope_json("tok-1")))
        .await
        .unwrap();
    assert_eq!(recycled, Value::Bool(true));
    backend.with_state(|state| state.recycle_result = false);
    let recycled = channel
        .call("recycleInstance", call_args(scope_json("tok-1")))
        .await
        .unwrap();
    assert_eq!(recycled, Value::Bool(false));
    assert_eq!(backend.with_state(|state| state.recycle_count), 2);

    // closeInstance aborts pending calls for that instance and calls backend.
    service.set_tool_call_timeout(None);
    backend.with_state(|state| {
        state.call_mode = CallMode::WaitCancel;
        state.call_started = false;
    });
    let channel_for_call = channel.clone();
    let pending = tokio::spawn(async move {
        channel_for_call
            .call(
                "callTool",
                call_args(call_tool_params_json("tok-1", "close-1")),
            )
            .await
    });
    wait_until(Duration::from_secs(2), || {
        backend.with_state(|state| state.call_started)
    })
    .await;
    assert_eq!(service.pending_tool_call_count(), 1);
    let closed = channel
        .call("closeInstance", call_args(scope_json("tok-1")))
        .await
        .unwrap();
    assert_eq!(closed, Value::Undefined);
    assert_eq!(backend.with_state(|state| state.close_count), 1);
    let pending_result = pending.await.unwrap().unwrap_err();
    assert_eq!(rpc_error(&pending_result).name, "AbortError");
    assert_eq!(service.pending_tool_call_count(), 0);
    let after_close_cancel = channel
        .call(
            "cancelToolCall",
            call_args(cancel_params_json("tok-1", "close-1")),
        )
        .await
        .unwrap();
    assert!(!get_bool(&after_close_cancel, "cancelled"));
}

#[tokio::test]
async fn resource_proxy_methods_surfaces_and_validation() {
    let harness = Harness::new().await;
    let backend = MockBackend::new();
    let service = Arc::new(PluginUiBridgeService::with_backend(backend.clone()));
    witcode_plugin_ui::register_plugin_ui_bridge_channel(&harness.server, Arc::clone(&service));
    let channel = harness.channel("plugin-ui-bridge");

    let read_params = {
        let Value::Object(mut entries) = scope_json("tok-1") else {
            unreachable!()
        };
        entries.push(("uri".to_owned(), s("ui://fixture/data.json")));
        Value::Object(entries)
    };
    let result = channel
        .call("readResource", call_args(read_params.clone()))
        .await
        .unwrap();
    let contents = result.get("contents").unwrap().as_array().unwrap();
    assert_eq!(get_str(&contents[0], "uri"), "ui://fixture/data.json");
    assert_eq!(get_str(&contents[0], "mimeType"), "application/json");
    assert!(contents[0].get("_meta").is_none());

    let list = channel
        .call("listResources", call_args(read_params.clone()))
        .await
        .unwrap();
    let resources = list.get("resources").unwrap().as_array().unwrap();
    assert_eq!(get_str(&resources[0], "uri"), "ui://fixture/a");
    assert_eq!(get_str(&list, "nextCursor"), "next-1");

    let templates = channel
        .call("listResourceTemplates", call_args(read_params.clone()))
        .await
        .unwrap();
    let resource_templates = templates
        .get("resourceTemplates")
        .unwrap()
        .as_array()
        .unwrap();
    assert_eq!(
        get_str(&resource_templates[0], "uriTemplate"),
        "ui://fixture/{id}"
    );

    let subscription = {
        let Value::Object(mut entries) = scope_json("tok-1") else {
            unreachable!()
        };
        entries.extend([
            ("scopeId".to_owned(), s("scope-1")),
            ("generation".to_owned(), Value::Int(1)),
            ("uri".to_owned(), s("ui://fixture/a")),
        ]);
        Value::Object(entries)
    };
    let subscribed = channel
        .call("subscribeResource", call_args(subscription.clone()))
        .await
        .unwrap();
    assert_eq!(subscribed, Value::Undefined);
    let unsubscribed = channel
        .call("unsubscribeResource", call_args(subscription))
        .await
        .unwrap();
    assert_eq!(unsubscribed, Value::Undefined);
    backend.with_state(|state| {
        assert_eq!(state.subscribe_count, 1);
        assert_eq!(state.unsubscribe_count, 1);
    });

    let surfaces = channel
        .call(
            "listSurfaces",
            call_args(obj(vec![
                ("workspacePath", s("/ws")),
                ("workspaceIdentity", s(" identity-1 ")),
            ])),
        )
        .await
        .unwrap();
    let list = surfaces.as_array().unwrap();
    assert_eq!(list.len(), 1);
    assert_eq!(get_str(&list[0], "pluginId"), "plugin-1");
    assert_eq!(get_str(&list[0], "title"), "Board");
    assert_eq!(get_str(&list[0], "availability"), "session");

    backend.with_state(|state| state.surfaces_error = Some("surfaces failed".to_owned()));
    let error = channel
        .call(
            "listSurfaces",
            call_args(obj(vec![("workspacePath", s("/ws"))])),
        )
        .await
        .unwrap_err();
    assert_eq!(rpc_error(&error).message, "surfaces failed");

    // Cancellation result struct passes through.
    let _ = PluginUiCancelCallResult { cancelled: true };
    // Response error with a custom bridge code keeps name/code fields.
    let custom = bridge_error("invalid_server_uri", "bad uri");
    assert_eq!(
        rpc_error(&custom).code,
        Some(Value::String("invalid_server_uri".to_owned()))
    );
}
