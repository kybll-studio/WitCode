mod support {
    #[path = "common.rs"]
    pub mod common;
    #[path = "mock_http.rs"]
    pub mod mock_http;
}

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::json;
use tokio::sync::broadcast;
use witcode_mcp::{
    FailureKind, McpAppsToolVisibility, McpError, McpServerStatusKind, ProgressNotification,
    ServerConfig,
};
use witcode_mcp_runtime::{
    McpCallOptions, McpRuntime, McpRuntimeError, McpRuntimeEvent, McpRuntimeOptions,
};

use support::common::{mock_stdio_config, read_log, wait_for_log, wait_until, TempDir};

const MOCK_TOOL_COUNT: usize = 13;

type ProgressRecord = (f64, Option<f64>, Option<String>);
type ProgressLog = Arc<Mutex<Vec<ProgressRecord>>>;

async fn started_mock_runtime(temp: &TempDir, log_path: &std::path::Path) -> McpRuntime {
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

async fn expect_event<F>(
    events: &mut broadcast::Receiver<McpRuntimeEvent>,
    mut predicate: F,
    label: &str,
) -> McpRuntimeEvent
where
    F: FnMut(&McpRuntimeEvent) -> bool,
{
    let deadline = tokio::time::Instant::now() + Duration::from_secs(6);
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            panic!("timed out waiting for event: {label}");
        }
        match tokio::time::timeout(remaining, events.recv()).await {
            Ok(Ok(event)) => {
                if predicate(&event) {
                    return event;
                }
            }
            Ok(Err(broadcast::error::RecvError::Lagged(_))) => continue,
            Ok(Err(broadcast::error::RecvError::Closed)) => {
                panic!("event stream closed while waiting for {label}")
            }
            Err(_) => panic!("timed out waiting for event: {label}"),
        }
    }
}

#[tokio::test]
async fn lists_qualified_tools_with_schema_and_annotation_metadata() {
    let temp = TempDir::new("tools-list");
    let log_path = temp.join("mock.log");
    let runtime = started_mock_runtime(&temp, &log_path).await;

    let tools = runtime.list_tools();
    assert_eq!(tools.len(), MOCK_TOOL_COUNT);
    let names: Vec<&str> = tools.iter().map(|tool| tool.name.as_str()).collect();
    for expected in [
        "mcp__mock__echo",
        "mcp__mock__add",
        "mcp__mock__delete",
        "mcp__mock__slow",
        "mcp__mock__progress",
        "mcp__mock__image",
    ] {
        assert!(names.contains(&expected), "missing {expected} in {names:?}");
    }
    assert_eq!(runtime.list_model_tools().len(), MOCK_TOOL_COUNT);
    assert_eq!(runtime.server_tools("mock").len(), MOCK_TOOL_COUNT);
    assert!(runtime.server_tools("missing").is_empty());

    let echo = runtime
        .find_tool("mcp__mock__echo")
        .expect("echo descriptor");
    assert_eq!(echo.server_name, "mock");
    assert_eq!(echo.tool_name, "echo");
    assert_eq!(echo.name, "mcp__mock__echo");
    assert_eq!(echo.description.as_deref(), Some("Echo text back"));
    assert_eq!(echo.input_schema["type"], "object");
    assert_eq!(echo.input_schema["properties"]["text"]["type"], "string");
    assert_eq!(
        echo.visibility,
        vec![McpAppsToolVisibility::Model, McpAppsToolVisibility::App]
    );
    let annotations = echo.annotations.as_ref().expect("annotations");
    assert_eq!(annotations.read_only_hint, Some(true));
    assert_eq!(annotations.idempotent_hint, Some(true));
    assert_eq!(annotations.destructive_hint, None);

    let add = runtime.find_tool("mcp__mock__add").expect("add descriptor");
    assert_eq!(add.timeout_ms, Some(15_000));
    assert_eq!(add.input_schema["required"], json!(["a", "b"]));
    assert!(add.output_schema.is_some());

    let delete = runtime
        .find_tool("mcp__mock__delete")
        .expect("delete descriptor");
    let delete_annotations = delete.annotations.as_ref().expect("annotations");
    assert_eq!(delete_annotations.destructive_hint, Some(true));
    assert_eq!(delete_annotations.read_only_hint, None);

    // JSON serialization uses camelCase fields aligned with witcode-mcp descriptors.
    let value = serde_json::to_value(&echo).unwrap();
    assert_eq!(value["serverName"], "mock");
    assert_eq!(value["toolName"], "echo");
    assert_eq!(value["inputSchema"]["type"], "object");
    assert_eq!(value["annotations"]["readOnlyHint"], true);

    runtime.shutdown().await;
}

#[tokio::test]
async fn call_tool_forwards_results_and_reports_explicit_errors() {
    let temp = TempDir::new("tools-call");
    let log_path = temp.join("mock.log");
    let runtime = started_mock_runtime(&temp, &log_path).await;

    let result = runtime
        .call_tool("mcp__mock__echo", json!({"text": "hello"}), None)
        .await
        .expect("echo call");
    assert!(!result.is_error());
    assert_eq!(result.content.len(), 2);
    assert_eq!(result.text_contents(), vec!["hello", "echo-tail"]);
    assert_eq!(result.structured_content, Some(json!({"echo": "hello"})));
    assert_eq!(
        result.meta.as_ref().and_then(|meta| meta.get("mock/trace")),
        Some(&json!("echo-1"))
    );

    let add = runtime
        .call_tool("mcp__mock__add", json!({"a": 2, "b": 3}), None)
        .await
        .expect("add call");
    assert_eq!(add.text_contents(), vec!["5"]);
    assert_eq!(
        add.structured_content
            .as_ref()
            .and_then(|value| value.get("sum"))
            .and_then(serde_json::Value::as_f64),
        Some(5.0)
    );

    // Null arguments are treated as an empty object.
    let null_args = runtime
        .call_tool("mcp__mock__echo", serde_json::Value::Null, None)
        .await
        .expect("null args call");
    assert_eq!(null_args.text_contents(), vec!["{}", "echo-tail"]);

    let via_on = runtime
        .call_tool_on(
            "mock",
            "echo",
            json!({"text": "via-on"}),
            McpCallOptions::default(),
        )
        .await
        .expect("call_tool_on");
    assert_eq!(via_on.text_contents(), vec!["via-on", "echo-tail"]);

    // Non-object arguments fail explicitly without reaching the server.
    let error = runtime
        .call_tool("mcp__mock__echo", json!(["not", "an", "object"]), None)
        .await
        .unwrap_err();
    assert!(
        matches!(error, McpRuntimeError::InvalidArguments { ref tool, .. } if tool == "mcp__mock__echo"),
        "{error:?}"
    );

    // Unknown tool / invalid name / unknown server errors.
    let error = runtime
        .call_tool("mcp__mock__missing", json!({}), None)
        .await
        .unwrap_err();
    assert!(
        matches!(&error, McpRuntimeError::ToolNotFound(name) if name == "mcp__mock__missing"),
        "{error:?}"
    );
    let error = runtime
        .call_tool("bogus_tool", json!({}), None)
        .await
        .unwrap_err();
    assert!(
        matches!(error, McpRuntimeError::InvalidToolName(_)),
        "{error:?}"
    );
    let error = runtime
        .call_tool("mcp__unknown__echo", json!({}), None)
        .await
        .unwrap_err();
    assert!(
        matches!(&error, McpRuntimeError::ServerNotFound(name) if name == "unknown"),
        "{error:?}"
    );
    for malformed in ["mcp__mock", "mcp__mock__", "mcp__mock__a__b"] {
        let error = runtime
            .call_tool(malformed, json!({}), None)
            .await
            .unwrap_err();
        assert!(
            matches!(error, McpRuntimeError::InvalidToolName(_)),
            "{malformed}: {error:?}"
        );
    }

    // MCP isError is a real tool result (not a transport failure).
    let failed = runtime
        .call_tool("mcp__mock__fail", json!({}), None)
        .await
        .expect("isError result is still returned");
    assert!(failed.is_error());
    assert_eq!(failed.is_error, Some(true));
    assert_eq!(failed.text_contents(), vec!["boom"]);

    // JSON-RPC server errors surface as errors with code/message preserved.
    let error = runtime
        .call_tool("mcp__mock__rpc_error", json!({}), None)
        .await
        .unwrap_err();
    match error {
        McpRuntimeError::Mcp(McpError::JsonRpc(rpc)) => {
            assert_eq!(rpc.code, -32000);
            assert!(rpc.message.contains("mock rpc failure"));
            assert_eq!(rpc.data, Some(json!({"reason": "mock"})));
        }
        other => panic!("expected JsonRpc error, got {other:?}"),
    }

    runtime.shutdown().await;
}

#[tokio::test]
async fn call_tool_timeout_fails_and_notifies_server() {
    let temp = TempDir::new("tools-timeout");
    let log_path = temp.join("mock.log");
    let runtime = started_mock_runtime(&temp, &log_path).await;

    // Timeout: explicit override shorter than the tool's sleep.
    let started = std::time::Instant::now();
    let error = runtime
        .call_tool_with_options(
            "mcp__mock__slow",
            json!({"ms": 3000}),
            McpCallOptions::default().with_timeout_ms(80),
        )
        .await
        .unwrap_err();
    assert!(
        matches!(&error, McpRuntimeError::Timeout { tool, timeout_ms } if tool == "mcp__mock__slow" && *timeout_ms == 80),
        "{error:?}"
    );
    assert!(error.is_timeout());
    assert!(started.elapsed() < Duration::from_millis(1500));
    assert!(
        wait_for_log(&log_path, "notifications/cancelled", Duration::from_secs(3)).await,
        "expected cancellation notification after timeout: {}",
        read_log(&log_path)
    );
    let log = read_log(&log_path);
    assert!(log.contains("reason=timeout"), "{log}");
    assert!(
        wait_for_log(&log_path, "slow cancelled", Duration::from_secs(3)).await,
        "{log}"
    );

    runtime.shutdown().await;
}

#[tokio::test]
async fn call_tool_cancellation_and_progress_callbacks() {
    let temp = TempDir::new("tools-cancel-progress");
    let log_path = temp.join("mock.log");
    let runtime = started_mock_runtime(&temp, &log_path).await;

    let cancel = witcode_mcp::CancelToken::new();
    let cancel_handle = cancel.clone();
    let call_runtime = runtime.clone();
    let call_task = tokio::spawn(async move {
        let options = McpCallOptions::default().with_cancel(cancel_handle);
        call_runtime
            .call_tool_with_options("mcp__mock__slow", json!({"ms": 5000}), options)
            .await
    });
    tokio::time::sleep(Duration::from_millis(120)).await;
    cancel.cancel(Some("user stop".to_string()));
    let error = tokio::time::timeout(Duration::from_secs(5), call_task)
        .await
        .expect("cancel resolves promptly")
        .expect("task join")
        .unwrap_err();
    assert!(
        matches!(&error, McpRuntimeError::Cancelled { tool, reason } if tool == "mcp__mock__slow" && reason.as_deref() == Some("user stop")),
        "{error:?}"
    );
    assert!(error.is_cancelled());
    assert!(
        wait_for_log(&log_path, "reason=user stop", Duration::from_secs(3)).await,
        "expected cancelled notification with reason: {}",
        read_log(&log_path)
    );
    assert!(
        wait_for_log(&log_path, "slow cancelled", Duration::from_secs(3)).await,
        "expected mock to observe cancellation: {}",
        read_log(&log_path)
    );

    // Progress notifications are delivered to the callback and the call still succeeds.
    let progress_events: ProgressLog = Arc::new(Mutex::new(Vec::new()));
    let progress_count = Arc::new(AtomicUsize::new(0));
    let collected = Arc::clone(&progress_events);
    let counter = Arc::clone(&progress_count);
    let callback: witcode_mcp::ProgressCallback =
        Arc::new(move |notification: ProgressNotification| {
            counter.fetch_add(1, Ordering::SeqCst);
            collected.lock().unwrap().push((
                notification.progress,
                notification.total,
                notification.message,
            ));
        });
    let options = McpCallOptions {
        on_progress: Some(callback),
        ..McpCallOptions::default()
    };
    let result = runtime
        .call_tool_with_options(
            "mcp__mock__progress",
            json!({"steps": 3, "delayMs": 15}),
            options,
        )
        .await
        .expect("progress call");
    assert_eq!(result.text_contents(), vec!["progress done"]);
    assert_eq!(progress_count.load(Ordering::SeqCst), 3);
    let collected = progress_events.lock().unwrap().clone();
    assert_eq!(collected.len(), 3);
    assert_eq!(collected[0].0, 1.0);
    assert_eq!(collected[0].1, Some(3.0));
    assert_eq!(collected[0].2.as_deref(), Some("step 1/3"));
    assert_eq!(collected[2].0, 3.0);

    runtime.shutdown().await;
}

#[tokio::test]
async fn resources_and_prompts_work_and_capability_gaps_are_explicit() {
    let temp = TempDir::new("resources");
    let log_path = temp.join("mock.log");
    let nores_log = temp.join("nores.log");
    let runtime = McpRuntime::load(
        McpRuntimeOptions::new()
            .with_working_directory(temp.path().to_path_buf())
            .with_server(
                "mock",
                ServerConfig::Stdio(mock_stdio_config(&log_path, &[])),
            )
            .with_server(
                "nores",
                ServerConfig::Stdio(mock_stdio_config(&nores_log, &["--no-resources"])),
            ),
    )
    .expect("runtime");
    let outcome = runtime.start_all().await.expect("start_all");
    assert!(outcome.errors.is_empty(), "{:?}", outcome.errors);
    assert_eq!(
        runtime.server_status("nores").unwrap().status,
        McpServerStatusKind::Connected
    );

    let resources = runtime
        .list_resources("mock")
        .await
        .expect("list resources");
    assert_eq!(resources.len(), 2);
    let readme = resources
        .iter()
        .find(|resource| resource.uri == "mock://alpha/readme")
        .expect("readme resource");
    assert_eq!(readme.name.as_deref(), Some("Alpha Readme"));
    assert_eq!(readme.mime_type.as_deref(), Some("text/plain"));
    assert_eq!(
        readme.description.as_deref(),
        Some("Plain text mock resource")
    );

    let page = runtime
        .list_resources_page("mock", None)
        .await
        .expect("resources page");
    assert_eq!(page.resources.len(), 2);
    assert!(page.next_cursor.is_none());

    let templates = runtime
        .list_resource_templates("mock")
        .await
        .expect("templates");
    assert_eq!(templates.len(), 1);
    assert_eq!(templates[0].uri_template, "mock://alpha/{path}");
    assert_eq!(templates[0].name.as_deref(), Some("Alpha Resource"));

    let read = runtime
        .read_resource("mock", "mock://alpha/readme")
        .await
        .expect("read text resource");
    assert_eq!(read.contents.len(), 1);
    assert_eq!(read.contents[0].uri, "mock://alpha/readme");
    assert_eq!(read.contents[0].mime_type.as_deref(), Some("text/plain"));
    assert_eq!(
        read.contents[0].text.as_deref(),
        Some("# Alpha\nhello from mock resource")
    );
    assert!(read.contents[0].blob.is_none());

    let binary = runtime
        .read_resource("mock", "mock://alpha/data")
        .await
        .expect("read blob resource");
    assert_eq!(binary.contents.len(), 1);
    assert_eq!(binary.contents[0].blob.as_deref(), Some("eyJvayI6dHJ1ZX0="));
    assert_eq!(
        binary.contents[0].mime_type.as_deref(),
        Some("application/json")
    );

    let error = runtime
        .read_resource("mock", "mock://alpha/missing")
        .await
        .unwrap_err();
    match error {
        McpRuntimeError::Mcp(McpError::JsonRpc(rpc)) => {
            assert_eq!(rpc.code, -32602);
            assert!(rpc.message.contains("Unknown resource URI"));
        }
        other => panic!("expected JsonRpc error, got {other:?}"),
    }

    // Errors for unknown / disconnected / untrusted servers are explicit.
    let error = runtime.list_resources("missing").await.unwrap_err();
    assert!(
        matches!(error, McpRuntimeError::ServerNotFound(_)),
        "{error:?}"
    );
    let error = runtime
        .read_resource("missing", "mock://alpha/readme")
        .await
        .unwrap_err();
    assert!(
        matches!(error, McpRuntimeError::ServerNotFound(_)),
        "{error:?}"
    );

    // A server without the resources capability reports Unsupported rather than pretending.
    let error = runtime.list_resources("nores").await.unwrap_err();
    assert!(
        matches!(&error, McpRuntimeError::Unsupported(message) if message.contains("resources")),
        "{error:?}"
    );
    let error = runtime
        .read_resource("nores", "mock://alpha/readme")
        .await
        .unwrap_err();
    assert!(
        matches!(error, McpRuntimeError::Unsupported(_)),
        "{error:?}"
    );
    let error = runtime.list_resource_templates("nores").await.unwrap_err();
    assert!(
        matches!(error, McpRuntimeError::Unsupported(_)),
        "{error:?}"
    );
    // Tools still work on that server.
    assert!(!runtime.server_tools("nores").is_empty());

    let prompts = runtime.list_prompts("mock").await.expect("list prompts");
    assert_eq!(prompts.len(), 1);
    assert_eq!(prompts[0].name, "greet");
    assert_eq!(prompts[0].description.as_deref(), Some("Greeting prompt"));
    let mut arguments = BTreeMap::new();
    arguments.insert("name".to_string(), "Ada".to_string());
    let prompt = runtime
        .get_prompt("mock", "greet", Some(arguments))
        .await
        .expect("get prompt");
    assert_eq!(prompt.description.as_deref(), Some("Greeting prompt"));
    assert_eq!(prompt.messages.len(), 1);
    assert_eq!(prompt.messages[0].role, "user");
    assert_eq!(prompt.messages[0].content["type"], "text");
    assert_eq!(prompt.messages[0].content["text"], "Hello Ada");
    let error = runtime
        .get_prompt("mock", "unknown", None)
        .await
        .unwrap_err();
    assert!(
        matches!(error, McpRuntimeError::Mcp(McpError::JsonRpc(_))),
        "{error:?}"
    );

    // Ping works against a connected server and errors on unknown servers.
    runtime.ping("mock").await.expect("ping");
    assert!(matches!(
        runtime.ping("missing").await.unwrap_err(),
        McpRuntimeError::ServerNotFound(_)
    ));

    runtime.shutdown().await;
}

#[tokio::test]
async fn forwards_tools_resources_logging_and_status_events() {
    let temp = TempDir::new("events");
    let log_path = temp.join("mock.log");
    let runtime = started_mock_runtime(&temp, &log_path).await;
    let mut events = runtime.subscribe_events();

    // mutate adds a tool server-side and emits notifications/tools/list_changed.
    let mutated = runtime
        .call_tool("mcp__mock__mutate", json!({}), None)
        .await
        .expect("mutate");
    assert_eq!(mutated.text_contents(), vec!["mutated"]);
    let event = expect_event(
        &mut events,
        |event| matches!(event, McpRuntimeEvent::ToolsChanged { name, tool_count: 14, .. } if name == "mock"),
        "tools changed to 14 tools",
    )
    .await;
    let event_kind = event.kind();
    match event {
        McpRuntimeEvent::ToolsChanged {
            name,
            tool_count,
            tools,
        } => {
            assert_eq!(name, "mock");
            assert_eq!(tool_count, 14);
            assert_eq!(tools.len(), 14);
            assert!(tools
                .iter()
                .any(|tool| tool.name == "mcp__mock__dynamic_tool"));
        }
        other => panic!("unexpected event {other:?}"),
    }
    assert_eq!(event_kind, "tools_changed");
    assert!(
        wait_until(Duration::from_secs(3), || {
            runtime.find_tool("mcp__mock__dynamic_tool").is_some()
        })
        .await
    );
    assert_eq!(runtime.server_status("mock").unwrap().tool_count, 14);
    // The dynamically added tool is actually callable.
    let dynamic = runtime
        .call_tool("mcp__mock__dynamic_tool", json!({}), None)
        .await
        .unwrap_err();
    assert!(
        matches!(dynamic, McpRuntimeError::Mcp(McpError::JsonRpc(_))),
        "{dynamic:?}"
    );

    runtime
        .call_tool(
            "mcp__mock__notify_resource",
            json!({"uri": "mock://alpha/readme"}),
            None,
        )
        .await
        .expect("notify_resource");
    let event = expect_event(
        &mut events,
        |event| matches!(event, McpRuntimeEvent::ResourceUpdated { name, uri } if name == "mock" && uri == "mock://alpha/readme"),
        "resource updated",
    )
    .await;
    assert_eq!(event.server_name(), Some("mock"));

    runtime
        .call_tool("mcp__mock__log_message", json!({}), None)
        .await
        .expect("log_message");
    let event = expect_event(
        &mut events,
        |event| matches!(event, McpRuntimeEvent::LoggingMessage { name, level, logger, data } if name == "mock" && level == "info" && logger.as_deref() == Some("mock") && data["message"] == "hello"),
        "logging message",
    )
    .await;
    assert_eq!(event.kind(), "logging_message");

    // Status events carry the enriched descriptor.
    runtime.stop_server("mock").await.expect("stop");
    let event = expect_event(
        &mut events,
        |event| matches!(event, McpRuntimeEvent::ServerStatusChanged { name, status, .. } if name == "mock" && status.status == McpServerStatusKind::Disconnected),
        "disconnected status",
    )
    .await;
    match event {
        McpRuntimeEvent::ServerStatusChanged {
            name, descriptor, ..
        } => {
            assert_eq!(name, "mock");
            assert_eq!(descriptor.name, "mock");
            assert_eq!(descriptor.transport, witcode_mcp::TransportKind::Stdio);
        }
        other => panic!("unexpected event {other:?}"),
    }

    runtime.start_server("mock").await.expect("restart");
    let event = expect_event(
        &mut events,
        |event| matches!(event, McpRuntimeEvent::ServerStatusChanged { name, status, descriptor } if name == "mock" && status.status == McpServerStatusKind::Connected && descriptor.tool_count == MOCK_TOOL_COUNT),
        "connected status with descriptor",
    )
    .await;
    match event {
        McpRuntimeEvent::ServerStatusChanged { status, .. } => {
            assert_eq!(status.tool_count, MOCK_TOOL_COUNT);
            assert!(status.pid.is_some());
            assert_eq!(
                status.server_info.as_ref().map(|info| info.name.as_str()),
                Some("mock-runtime-mcp")
            );
        }
        other => panic!("unexpected event {other:?}"),
    }

    // Unexpected server crash: call fails, status becomes Failed with UnexpectedDisconnect.
    let crash_error = runtime
        .call_tool("mcp__mock__crash", json!({}), None)
        .await
        .unwrap_err();
    assert!(!crash_error.is_timeout(), "{crash_error:?}");
    assert!(
        wait_until(Duration::from_secs(5), || {
            runtime
                .server_status("mock")
                .map(|status| status.status == McpServerStatusKind::Failed)
                .unwrap_or(false)
        })
        .await,
        "expected Failed status after crash: {:?}",
        runtime.server_status("mock")
    );
    let status = runtime.server_status("mock").unwrap();
    assert_eq!(status.failure_kind, Some(FailureKind::UnexpectedDisconnect));
    assert_eq!(status.tool_count, 0);
    assert!(status
        .error
        .as_deref()
        .unwrap_or("")
        .contains("connection lost"));
    assert!(runtime.list_tools().is_empty());
    let event = expect_event(
        &mut events,
        |event| matches!(event, McpRuntimeEvent::ServerStatusChanged { name, status, .. } if name == "mock" && status.status == McpServerStatusKind::Failed),
        "failed status event",
    )
    .await;
    assert_eq!(event.kind(), "server_status_changed");
    // Failed server tools are unavailable with an explicit error.
    let error = runtime
        .call_tool("mcp__mock__echo", json!({"text": "x"}), None)
        .await
        .unwrap_err();
    assert!(
        matches!(&error, McpRuntimeError::ServerNotConnected { server, status } if server == "mock" && status == "failed"),
        "{error:?}"
    );
    // Recover by restarting after the crash.
    let restarted = runtime
        .start_server("mock")
        .await
        .expect("restart after crash");
    assert_eq!(restarted.status, McpServerStatusKind::Connected);
    assert!(runtime
        .call_tool("mcp__mock__echo", json!({"text": "recovered"}), None)
        .await
        .is_ok());

    // Shutdown event.
    runtime.shutdown().await;
    expect_event(
        &mut events,
        |event| matches!(event, McpRuntimeEvent::Shutdown),
        "shutdown event",
    )
    .await;
}
