mod support {
    #[path = "common.rs"]
    pub mod common;
}

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use serde_json::{json, Map, Value};
use witcode_agent::cancel::CancelToken as AgentCancelToken;
use witcode_agent::error::CoreError as AgentCoreError;
use witcode_agent::tool::{ToolCallContext, ToolExecutionOutput, ToolExecutor, ToolInvocation};
use witcode_agent::types::{
    ContentBlock, MessageContent, RiskLevel as AgentRiskLevel, ToolPermissionDenyPriority,
    ToolPermissionPatternSource as AgentPatternSource, ToolSideEffectScope as AgentSideEffectScope,
};
use witcode_mcp::{
    CallToolResult, McpAppsToolVisibility, McpServerStatusKind, McpToolDescriptor, ServerConfig,
    ToolAnnotations,
};
use witcode_mcp_runtime::{
    format_mcp_output_value, format_mcp_result_text, mcp_tool_output_schema,
    model_content_from_result, normalize_mcp_input_schema, McpCallOptions, McpRuntime,
    McpRuntimeOptions, McpToolBridge, MCP_TOOL_TIMEOUT_MS,
};
use witcode_tools::{
    CoreError as ToolsCoreError, PermissionBroker, PermissionBrokerRequest,
    PermissionBrokerRequestOptions, PermissionBrokerResult, RiskLevel as ToolsRiskLevel,
    SideEffectScope as ToolsSideEffectScope, ToolCall, ToolContext, ToolExecutor as ToolsExecutor,
    ToolExecutorOptions, ToolRegistry,
};

use support::common::{mock_stdio_config, read_log, wait_for_log, TempDir};

async fn started_runtime(temp: &TempDir, log_path: &std::path::Path) -> McpRuntime {
    let runtime = McpRuntime::load(
        McpRuntimeOptions::new()
            .with_working_directory(temp.path().to_path_buf())
            .with_server(
                "mock",
                ServerConfig::Stdio(mock_stdio_config(log_path, &[])),
            ),
    )
    .expect("build runtime");
    let status = runtime.start_server("mock").await.expect("start mock");
    assert_eq!(status.status, McpServerStatusKind::Connected);
    runtime
}

fn synthetic_descriptor() -> McpToolDescriptor {
    McpToolDescriptor {
        server_name: "srv".to_string(),
        tool_name: "ui_tool".to_string(),
        name: "mcp__srv__ui_tool".to_string(),
        description: Some("UI only tool".to_string()),
        input_schema: json!({"properties": {"query": {"type": "string"}}, "required": ["query"]}),
        output_schema: None,
        annotations: Some(ToolAnnotations {
            read_only_hint: Some(true),
            destructive_hint: None,
            idempotent_hint: None,
            open_world_hint: None,
            extra: Map::new(),
        }),
        timeout_ms: None,
        always_load: true,
        search_hint: Some("search ui".to_string()),
        visibility: vec![McpAppsToolVisibility::App],
        ui: None,
        raw_meta: None,
    }
}

#[test]
fn formats_mcp_results_and_schemas_like_upstream() {
    let text_result = CallToolResult {
        content: vec![
            json!({"type": "text", "text": "hello"}),
            json!({"type": "text", "text": ""}),
            json!({"type": "text", "text": "world"}),
        ],
        ..CallToolResult::default()
    };
    assert_eq!(format_mcp_result_text(&text_result), "hello\n\nworld");
    assert_eq!(
        model_content_from_result(&text_result),
        MessageContent::Text("hello\n\nworld".to_string())
    );

    let error_result = CallToolResult {
        content: vec![json!({"type": "text", "text": "boom"})],
        is_error: Some(true),
        ..CallToolResult::default()
    };
    assert_eq!(
        format_mcp_result_text(&error_result),
        "MCP tool returned an error:\nboom"
    );

    let mut meta = Map::new();
    meta.insert(
        "witcode/errorPresentation".to_string(),
        Value::String("message-only".to_string()),
    );
    let message_only = CallToolResult {
        meta: Some(meta),
        ..error_result.clone()
    };
    assert_eq!(format_mcp_result_text(&message_only), "boom");

    let structured = CallToolResult {
        structured_content: Some(json!({"answer": 42})),
        ..CallToolResult::default()
    };
    assert_eq!(
        format_mcp_result_text(&structured),
        "Structured content:\n{\n  \"answer\": 42\n}"
    );

    let mixed = CallToolResult {
        content: vec![
            json!({"type": "text", "text": "image follows"}),
            json!({"type": "image", "mimeType": "image/png", "data": "iVBORw0KGgo="}),
            json!({"type": "audio", "mimeType": "audio/wav", "data": "AAAA"}),
            json!({"type": "resource", "resource": {"uri": "mock://x", "text": "res"}}),
        ],
        ..CallToolResult::default()
    };
    let content = model_content_from_result(&mixed);
    match content {
        MessageContent::Blocks(blocks) => {
            assert_eq!(blocks.len(), 4);
            match &blocks[0] {
                ContentBlock::Text { text, .. } => assert_eq!(text, "image follows"),
                other => panic!("expected text, got {other:?}"),
            }
            match &blocks[1] {
                ContentBlock::Image {
                    media_type,
                    data_url,
                    ..
                } => {
                    assert_eq!(media_type, "image/png");
                    assert_eq!(data_url, "data:image/png;base64,iVBORw0KGgo=");
                }
                other => panic!("expected image, got {other:?}"),
            }
            match &blocks[2] {
                ContentBlock::Text { text, .. } => {
                    assert_eq!(text, "[MCP audio content omitted: audio/wav]")
                }
                other => panic!("expected audio placeholder, got {other:?}"),
            }
            match &blocks[3] {
                ContentBlock::Text { text, .. } => {
                    assert!(text.contains("MCP resource content:\n"), "{text}");
                    assert!(text.contains("mock://x"), "{text}");
                }
                other => panic!("expected resource text, got {other:?}"),
            }
        }
        other => panic!("expected blocks, got {other:?}"),
    }

    let image_without_mime = CallToolResult {
        content: vec![json!({"type": "image", "data": "abc"})],
        ..CallToolResult::default()
    };
    assert_eq!(
        format_mcp_result_text(&image_without_mime),
        "[MCP image content omitted: unknown]"
    );

    // format_mcp_output_value accepts serialized CallToolResult or falls back to raw/pretty JSON.
    assert_eq!(
        format_mcp_output_value(&json!({"content": [{"type": "text", "text": "ok"}]})),
        "ok"
    );
    assert_eq!(format_mcp_output_value(&json!("plain")), "plain");
    assert_eq!(
        format_mcp_output_value(&json!({"foo": 1})),
        "{\n  \"foo\": 1\n}"
    );
    assert_eq!(
        format_mcp_output_value(
            &json!({"content": [{"type": "text", "text": "x"}], "isError": true})
        ),
        "MCP tool returned an error:\nx"
    );

    // Schema normalization.
    let normalized = normalize_mcp_input_schema(&json!({
        "type": "string",
        "required": ["query"],
        "properties": {"query": {"type": "string"}}
    }));
    assert_eq!(normalized["type"], "object");
    assert_eq!(normalized["properties"]["query"]["type"], "string");
    assert_eq!(normalized["required"], json!(["query"]));
    let fallback = normalize_mcp_input_schema(&json!("not-a-schema"));
    assert_eq!(
        fallback,
        json!({"type": "object", "properties": {}, "additionalProperties": true})
    );
    let output_schema = mcp_tool_output_schema();
    assert_eq!(output_schema["type"], "object");
    assert_eq!(output_schema["required"], json!(["content"]));
    assert_eq!(output_schema["properties"]["content"]["type"], "array");
    assert_eq!(output_schema["properties"]["isError"]["type"], "boolean");
    assert_eq!(output_schema["additionalProperties"], true);
}

#[tokio::test]
async fn converts_descriptors_to_agent_contracts_and_tool_specs() {
    let temp = TempDir::new("bridge-convert");
    let runtime = McpRuntime::load(
        McpRuntimeOptions::new().with_working_directory(temp.path().to_path_buf()),
    )
    .expect("empty runtime");
    let bridge = McpToolBridge::new(runtime.clone());
    let descriptor = synthetic_descriptor();

    let contract = bridge.contract_for(&descriptor);
    assert_eq!(contract.name, "mcp__srv__ui_tool");
    assert_eq!(contract.description.as_deref(), Some("UI only tool"));
    assert_eq!(contract.input_schema["type"], "object");
    assert_eq!(
        contract.input_schema["properties"]["query"]["type"],
        "string"
    );
    assert_eq!(contract.output_schema, Some(mcp_tool_output_schema()));
    assert_eq!(
        contract.capability.as_deref(),
        Some("MCP tool exposed by srv: ui_tool")
    );
    assert_eq!(contract.read_only, Some(true));
    assert_eq!(contract.destructive, Some(false));
    assert_eq!(contract.concurrent_safe, Some(true));
    assert_eq!(contract.timeout_ms, Some(MCP_TOOL_TIMEOUT_MS));
    assert_eq!(contract.defer_loading, Some(false));
    assert_eq!(contract.needs_approval, Some(true));
    assert_eq!(
        contract.side_effect_scope,
        Some(AgentSideEffectScope::Network)
    );
    let permission = contract.permission.as_ref().expect("permission");
    assert_eq!(permission.permission, "mcp");
    assert_eq!(
        permission.reason,
        "MCP tool srv/ui_tool executes through an external server"
    );
    assert_eq!(permission.risk_level, AgentRiskLevel::Low);
    assert_eq!(permission.side_effect_scope, AgentSideEffectScope::Network);
    assert!(permission.needs_approval);
    assert_eq!(
        permission.pattern_sources,
        vec![
            AgentPatternSource::ToolName,
            AgentPatternSource::Input,
            AgentPatternSource::Network,
        ]
    );
    assert_eq!(
        permission.deny_priority,
        Some(ToolPermissionDenyPriority::BeforeAsk)
    );
    assert_eq!(permission.always_ask, None);

    let spec = bridge.tool_spec_for(&descriptor);
    assert_eq!(spec.metadata.name, "mcp__srv__ui_tool");
    assert_eq!(spec.metadata.description.as_deref(), Some("UI only tool"));
    assert!(spec.metadata.read_only);
    assert!(!spec.metadata.destructive);
    assert!(spec.metadata.concurrent_safe);
    assert!(spec.metadata.needs_approval);
    assert_eq!(spec.metadata.risk_level, ToolsRiskLevel::Low);
    assert_eq!(
        spec.metadata.side_effect_scope,
        ToolsSideEffectScope::Network
    );
    assert_eq!(spec.metadata.timeout_ms, Some(MCP_TOOL_TIMEOUT_MS));
    assert_eq!(spec.metadata.should_defer, Some(false));
    assert_eq!(spec.metadata.provider_visible, Some(false));
    assert_eq!(spec.metadata.search_hint.as_deref(), Some("search ui"));
    assert_eq!(spec.capability, "MCP tool exposed by srv: ui_tool");
    assert_eq!(spec.output_schema, Some(mcp_tool_output_schema()));
    assert_eq!(
        spec.cancellation.user_visible_message,
        "MCP tool mcp__srv__ui_tool was cancelled"
    );
    let tools_permission = spec.permission.as_ref().expect("permission");
    assert_eq!(tools_permission.permission, "mcp");
    assert_eq!(tools_permission.risk_level, ToolsRiskLevel::Low);
    assert_eq!(
        tools_permission.side_effect_scope,
        ToolsSideEffectScope::Network
    );
    assert!(tools_permission.needs_approval);

    // App-only tools are registered but hidden from provider contracts.
    let mut registry = ToolRegistry::new();
    registry.register(Arc::new(spec));
    assert!(registry.has("mcp__srv__ui_tool"));
    assert!(registry.to_contracts().is_empty());

    // Destructive tools map to high risk in both adapters.
    let mut destructive = synthetic_descriptor();
    destructive.annotations = Some(ToolAnnotations {
        read_only_hint: None,
        destructive_hint: Some(true),
        idempotent_hint: None,
        open_world_hint: None,
        extra: Map::new(),
    });
    destructive.visibility = vec![McpAppsToolVisibility::Model, McpAppsToolVisibility::App];
    destructive.always_load = false;
    let destructive_contract = bridge.contract_for(&destructive);
    assert_eq!(destructive_contract.destructive, Some(true));
    assert_eq!(destructive_contract.read_only, Some(false));
    assert_eq!(destructive_contract.concurrent_safe, Some(false));
    assert_eq!(destructive_contract.defer_loading, Some(true));
    assert_eq!(
        destructive_contract.permission.as_ref().unwrap().risk_level,
        AgentRiskLevel::High
    );
    let destructive_spec = bridge.tool_spec_for(&destructive);
    assert_eq!(destructive_spec.metadata.risk_level, ToolsRiskLevel::High);
    assert_eq!(destructive_spec.metadata.provider_visible, None);
    assert_eq!(
        destructive_spec.permission.as_ref().unwrap().risk_level,
        ToolsRiskLevel::High
    );

    runtime.shutdown().await;
}

struct AllowBroker;

#[async_trait]
impl PermissionBroker for AllowBroker {
    async fn request_permission(
        &self,
        _request: PermissionBrokerRequest,
        _options: PermissionBrokerRequestOptions,
    ) -> Result<PermissionBrokerResult, ToolsCoreError> {
        Ok(PermissionBrokerResult::allow())
    }
}

#[tokio::test]
async fn agent_tool_executor_bridge_executes_and_reports_failures() {
    let temp = TempDir::new("bridge-agent");
    let log_path = temp.join("mock.log");
    let runtime = started_runtime(&temp, &log_path).await;
    let bridge = McpToolBridge::new(runtime.clone());

    let contracts = bridge.tools();
    assert_eq!(contracts.len(), 13);
    let echo = contracts
        .iter()
        .find(|contract| contract.name == "mcp__mock__echo")
        .expect("echo contract");
    assert_eq!(echo.read_only, Some(true));
    assert_eq!(echo.destructive, Some(false));
    assert_eq!(echo.concurrent_safe, Some(true));
    assert_eq!(echo.needs_approval, Some(true));
    assert_eq!(echo.timeout_ms, Some(MCP_TOOL_TIMEOUT_MS));
    assert_eq!(
        echo.permission.as_ref().map(|p| p.permission.as_str()),
        Some("mcp")
    );
    assert_eq!(
        echo.capability.as_deref(),
        Some("MCP tool exposed by mock: echo")
    );
    let add = contracts
        .iter()
        .find(|contract| contract.name == "mcp__mock__add")
        .expect("add contract");
    assert_eq!(add.timeout_ms, Some(15_000));
    let delete = contracts
        .iter()
        .find(|contract| contract.name == "mcp__mock__delete")
        .expect("delete contract");
    assert_eq!(delete.destructive, Some(true));
    assert_eq!(
        delete.permission.as_ref().map(|p| p.risk_level),
        Some(AgentRiskLevel::High)
    );

    let context = |cancel: AgentCancelToken| ToolCallContext {
        session_id: "session-agent".to_string(),
        turn_id: "turn-1".to_string(),
        trace_id: "trace-1".to_string(),
        cancel,
    };

    // Success path.
    let output: ToolExecutionOutput = bridge
        .execute(
            ToolInvocation {
                tool_call_id: "call-1".to_string(),
                name: "mcp__mock__echo".to_string(),
                input: json!({"text": "agent"}),
            },
            context(AgentCancelToken::new()),
        )
        .await
        .expect("echo execute");
    assert!(output.success);
    assert!(output.error.is_none());
    assert_eq!(
        output.content,
        MessageContent::Text("agent\n\necho-tail".to_string())
    );
    let metadata = output.metadata.as_ref().expect("metadata");
    assert_eq!(metadata["toolName"], "mcp__mock__echo");
    assert_eq!(metadata["toolCallId"], "call-1");
    assert_eq!(metadata["serverName"], "mock");
    assert_eq!(metadata["mcpToolName"], "echo");
    assert_eq!(metadata["isError"], false);
    assert_eq!(metadata["output"]["content"].as_array().unwrap().len(), 2);

    // Structured-only result formatting through the bridge.
    let structured = bridge
        .execute(
            ToolInvocation {
                tool_call_id: "call-2".to_string(),
                name: "mcp__mock__structured".to_string(),
                input: json!({}),
            },
            context(AgentCancelToken::new()),
        )
        .await
        .expect("structured execute");
    assert!(structured.success);
    assert_eq!(
        structured.content,
        MessageContent::Text("Structured content:\n{\n  \"answer\": 42\n}".to_string())
    );

    // MCP isError results are successful tool executions with error-prefixed content.
    let tool_error = bridge
        .execute(
            ToolInvocation {
                tool_call_id: "call-3".to_string(),
                name: "mcp__mock__fail".to_string(),
                input: json!({}),
            },
            context(AgentCancelToken::new()),
        )
        .await
        .expect("fail execute");
    assert!(tool_error.success);
    assert_eq!(
        tool_error.content,
        MessageContent::Text("MCP tool returned an error:\nboom".to_string())
    );
    assert_eq!(tool_error.metadata.as_ref().unwrap()["isError"], true);

    // Missing tool becomes a failed ToolExecutionOutput (never a fake success).
    let missing = bridge
        .execute(
            ToolInvocation {
                tool_call_id: "call-4".to_string(),
                name: "mcp__mock__missing".to_string(),
                input: json!({}),
            },
            context(AgentCancelToken::new()),
        )
        .await
        .expect("missing returns output");
    assert!(!missing.success);
    let payload = missing.error.as_ref().expect("error payload");
    assert_eq!(payload.error_type, "tool_not_found");
    assert!(
        payload.message.contains("mcp__mock__missing"),
        "{payload:?}"
    );
    match &missing.content {
        MessageContent::Text(text) => {
            assert!(text.starts_with("<tool_use_error>"), "{text}");
            assert!(text.contains("mcp__mock__missing"), "{text}");
        }
        other => panic!("expected text content, got {other:?}"),
    }
    assert_eq!(missing.metadata.as_ref().unwrap()["success"], false);

    // Invalid arguments become an invalid_input failure.
    let invalid = bridge
        .execute(
            ToolInvocation {
                tool_call_id: "call-5".to_string(),
                name: "mcp__mock__echo".to_string(),
                input: json!(["bad"]),
            },
            context(AgentCancelToken::new()),
        )
        .await
        .expect("invalid returns output");
    assert!(!invalid.success);
    assert_eq!(invalid.error.as_ref().unwrap().error_type, "invalid_input");

    // JSON-RPC failure becomes tool_execution_failed.
    let rpc_failure = bridge
        .execute(
            ToolInvocation {
                tool_call_id: "call-6".to_string(),
                name: "mcp__mock__rpc_error".to_string(),
                input: json!({}),
            },
            context(AgentCancelToken::new()),
        )
        .await
        .expect("rpc error returns output");
    assert!(!rpc_failure.success);
    let rpc_payload = rpc_failure.error.as_ref().unwrap();
    assert_eq!(rpc_payload.error_type, "tool_execution_failed");
    assert!(rpc_payload.message.contains("mock rpc failure"));
    assert_eq!(rpc_payload.code.as_deref(), Some("-32000"));
    match &rpc_failure.content {
        MessageContent::Text(text) => assert!(text.starts_with("<tool_use_error>")),
        other => panic!("expected text content, got {other:?}"),
    }

    // Cancellation returns a cancellation CoreError (agent runtime treats turn as cancelled).
    let cancel = AgentCancelToken::new();
    let cancel_handle = cancel.clone();
    let runtime_for_task = runtime.clone();
    let task = tokio::spawn(async move {
        let bridge = McpToolBridge::new(runtime_for_task);
        bridge
            .execute(
                ToolInvocation {
                    tool_call_id: "call-cancel".to_string(),
                    name: "mcp__mock__slow".to_string(),
                    input: json!({"ms": 5000}),
                },
                ToolCallContext {
                    session_id: "session-agent".to_string(),
                    turn_id: "turn-1".to_string(),
                    trace_id: "trace-1".to_string(),
                    cancel: cancel_handle,
                },
            )
            .await
    });
    tokio::time::sleep(Duration::from_millis(150)).await;
    cancel.cancel();
    let result = tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .expect("cancel resolves")
        .expect("join");
    let error: AgentCoreError = result.expect_err("cancelled call must error");
    assert!(error.is_cancellation(), "{error:?}");
    assert_eq!(
        error.error_type,
        witcode_agent::error::CoreErrorType::ToolCancelled
    );
    assert!(
        wait_for_log(&log_path, "notifications/cancelled", Duration::from_secs(3)).await,
        "expected server cancellation notification: {}",
        read_log(&log_path)
    );

    // Pre-cancelled context fails before contacting the server.
    let pre_cancelled = AgentCancelToken::new();
    pre_cancelled.cancel();
    let pre_error = bridge
        .execute(
            ToolInvocation {
                tool_call_id: "call-pre".to_string(),
                name: "mcp__mock__echo".to_string(),
                input: json!({"text": "never"}),
            },
            context(pre_cancelled),
        )
        .await
        .expect_err("pre-cancelled must error");
    assert!(pre_error.is_cancellation());

    // Bridge convenience call.
    let result = bridge
        .call_tool(
            "mcp__mock__echo",
            json!({"text": "direct"}),
            McpCallOptions::default(),
        )
        .await
        .expect("bridge call");
    assert_eq!(result.text_contents(), vec!["direct", "echo-tail"]);

    runtime.shutdown().await;
}

#[tokio::test]
async fn tools_registry_bridge_requires_approval_and_executes_when_allowed() {
    let temp = TempDir::new("bridge-tools");
    let log_path = temp.join("mock.log");
    let runtime = started_runtime(&temp, &log_path).await;
    let bridge = McpToolBridge::new(runtime.clone());

    // Registry + contracts metadata.
    let mut registry = ToolRegistry::new();
    let registered = bridge.register_tools(&mut registry);
    assert_eq!(registered.len(), 13);
    assert!(registry.has("mcp__mock__echo"));
    assert!(registry.has("mcp__mock__add"));
    let echo_metadata = registry.get_metadata("mcp__mock__echo").unwrap();
    assert!(echo_metadata.read_only);
    assert!(!echo_metadata.destructive);
    assert!(echo_metadata.concurrent_safe);
    assert!(echo_metadata.needs_approval);
    assert_eq!(echo_metadata.risk_level, ToolsRiskLevel::Low);
    assert_eq!(
        echo_metadata.side_effect_scope,
        ToolsSideEffectScope::Network
    );
    assert_eq!(echo_metadata.timeout_ms, Some(MCP_TOOL_TIMEOUT_MS));
    let add_metadata = registry.get_metadata("mcp__mock__add").unwrap();
    assert_eq!(add_metadata.timeout_ms, Some(15_000));
    let delete_metadata = registry.get_metadata("mcp__mock__delete").unwrap();
    assert!(delete_metadata.destructive);
    assert_eq!(delete_metadata.risk_level, ToolsRiskLevel::High);
    let contracts = registry.to_contracts();
    assert_eq!(contracts.len(), 13);
    let echo_contract = contracts
        .iter()
        .find(|contract| contract.name == "mcp__mock__echo")
        .unwrap();
    assert!(echo_contract.needs_approval);
    let permission = echo_contract.permission.as_ref().unwrap();
    assert_eq!(permission.permission, "mcp");
    assert_eq!(
        permission.pattern_sources,
        vec![
            witcode_tools::ToolPermissionPatternSource::ToolName,
            witcode_tools::ToolPermissionPatternSource::Input,
            witcode_tools::ToolPermissionPatternSource::Network,
        ]
    );
    assert_eq!(
        permission.deny_priority,
        witcode_tools::DenyPriority::BeforeAsk
    );
    let permission_json = serde_json::to_value(permission).unwrap();
    assert_eq!(permission_json["permission"], "mcp");
    assert_eq!(permission_json["needsApproval"], true);
    assert_eq!(permission_json["sideEffectScope"], "network");

    // Default executor uses DenyPermissionBroker (fail-closed): the MCP tool must not run.
    let base_context = ToolContext::new(temp.path(), temp.path(), "session-tools");
    let deny_executor = ToolsExecutor::new(registry, ToolExecutorOptions::new(base_context));
    let denied = deny_executor
        .execute(ToolCall::new(
            "tools-call-1",
            "mcp__mock__echo",
            json!({"text": "denied"}),
        ))
        .await;
    assert!(!denied.success);
    let denied_error = denied.error.as_ref().expect("denial error");
    assert!(
        denied_error.error_type.contains("permission")
            || denied_error.message.contains("permission"),
        "{denied_error:?}"
    );
    assert!(
        !read_log(&log_path).contains("tools/call echo"),
        "denied tool must not reach MCP server: {}",
        read_log(&log_path)
    );

    // With an explicit allow broker, the tool runs through the real MCP runtime.
    let mut registry = ToolRegistry::new();
    bridge.register_tools(&mut registry);
    let context = ToolContext::new(temp.path(), temp.path(), "session-allow");
    let options = ToolExecutorOptions::new(context).with_permission_broker(Arc::new(AllowBroker));
    let executor = ToolsExecutor::new(registry, options);
    let allowed = executor
        .execute(ToolCall::new(
            "tools-call-2",
            "mcp__mock__echo",
            json!({"text": "allowed"}),
        ))
        .await;
    assert!(allowed.success, "{allowed:?}");
    assert!(allowed.error.is_none());
    assert_eq!(
        allowed.model_content.as_deref(),
        Some("allowed\n\necho-tail")
    );
    let output = allowed.output.as_ref().expect("output value");
    let result: CallToolResult = serde_json::from_value(output.clone()).expect("CallToolResult");
    assert!(!result.is_error());
    assert_eq!(result.text_contents(), vec!["allowed", "echo-tail"]);
    assert!(
        wait_for_log(&log_path, "tools/call echo", Duration::from_secs(2)).await,
        "expected MCP server to receive the call"
    );

    // MCP isError remains a successful tool result with the error prefix in model content.
    let failed_result = executor
        .execute(ToolCall::new("tools-call-3", "mcp__mock__fail", json!({})))
        .await;
    assert!(failed_result.success, "{failed_result:?}");
    assert_eq!(
        failed_result.model_content.as_deref(),
        Some("MCP tool returned an error:\nboom")
    );

    // Handler failure (JSON-RPC error) is reported as a failed tool result.
    let rpc_failure = executor
        .execute(ToolCall::new(
            "tools-call-4",
            "mcp__mock__rpc_error",
            json!({}),
        ))
        .await;
    assert!(!rpc_failure.success);
    let rpc_error = rpc_failure.error.as_ref().expect("error");
    assert!(
        rpc_error.message.contains("mock rpc failure"),
        "{rpc_error:?}"
    );
    assert!(rpc_failure
        .model_content
        .as_deref()
        .unwrap_or("")
        .contains("<tool_use_error>"));

    // Invalid tool input is rejected by witcode-tools schema validation before the handler.
    let invalid_input = executor
        .execute(ToolCall::new(
            "tools-call-5",
            "mcp__mock__echo",
            json!({"text": 123}),
        ))
        .await;
    assert!(!invalid_input.success);

    // Cancellation through the witcode-tools cancel token.
    let cancel = witcode_tools::CancelToken::new();
    let mut context = ToolContext::new(temp.path(), temp.path(), "session-cancel");
    context.cancel = cancel.clone();
    let mut registry = ToolRegistry::new();
    bridge.register_tools(&mut registry);
    let options = ToolExecutorOptions::new(context).with_permission_broker(Arc::new(AllowBroker));
    let cancel_executor = Arc::new(ToolsExecutor::new(registry, options));
    let executor_clone = Arc::clone(&cancel_executor);
    let task = tokio::spawn(async move {
        executor_clone
            .execute(ToolCall::new(
                "tools-call-6",
                "mcp__mock__slow",
                json!({"ms": 5000}),
            ))
            .await
    });
    tokio::time::sleep(Duration::from_millis(150)).await;
    cancel.cancel();
    let cancelled = tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .expect("cancellation resolves")
        .expect("join");
    assert!(!cancelled.success);
    assert_eq!(
        cancelled.error_type(),
        Some("tool_cancelled"),
        "{cancelled:?}"
    );
    let cancelled_error = cancelled.error.as_ref().expect("cancellation error");
    assert!(
        cancelled_error.message.contains("cancelled"),
        "{cancelled_error:?}"
    );
    assert!(cancelled.output.is_none());

    runtime.shutdown().await;
}
