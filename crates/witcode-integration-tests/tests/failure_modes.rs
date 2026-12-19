//! Reject, cancel and provider-error scenarios through the real agent runtime
//! wired to provider adapter, tool adapter and approval adapter.

use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::json;

use witcode_agent::cancel::CancelToken;
use witcode_agent::error::CoreErrorType;
use witcode_agent::events::SessionEventType;
use witcode_agent::runtime::{EventSink, TurnRequest};
use witcode_agent::turn::TurnResultType;
use witcode_agent::types::CollaborationMode;
use witcode_integration_tests::mock_server::{
    anthropic_text_sse, anthropic_tool_use_sse, delayed_sse_response, json_response, sse_response,
    AnthropicToolUse, MockServer, SseChunk,
};
use witcode_integration_tests::provider_adapter::ProviderAdapter;
use witcode_integration_tests::test_support::{
    agent_config, build_provider_client, build_runtime, BrokerDecision, EventCollector,
    ManualBrokerHarness, TEST_MODEL,
};
use witcode_integration_tests::tools_backend::ToolsBackend;
use witcode_provider::ApiType;
use witcode_tools::{CollaborationMode as ToolsCollaborationMode, ManualPermissionBroker};

fn path_text(path: &std::path::Path) -> String {
    path.to_string_lossy().to_string()
}

struct TestStack {
    dir: tempfile::TempDir,
    collector: Arc<EventCollector>,
    runtime: witcode_agent::runtime::AgentRuntime,
    harness: Option<ManualBrokerHarness>,
}

async fn build_anthropic_stack(
    responses: Vec<witcode_integration_tests::mock_server::MockResponse>,
    session_id: &str,
    mode: CollaborationMode,
    harness: ManualBrokerHarness,
    retry_attempts: u32,
) -> (TestStack, MockServer) {
    let dir = tempfile::tempdir().expect("tempdir");
    let workspace = dir.path().to_path_buf();
    let server = MockServer::spawn(responses).await;
    let client = build_provider_client(
        ApiType::AnthropicMessages,
        &server.base_url,
        TEST_MODEL,
        session_id,
    );
    let provider = Arc::new(ProviderAdapter::new(client));
    let tools_mode = match mode {
        CollaborationMode::Build => ToolsCollaborationMode::Build,
        CollaborationMode::Yolo => ToolsCollaborationMode::Yolo,
        CollaborationMode::Plan => ToolsCollaborationMode::Plan,
        _ => ToolsCollaborationMode::Build,
    };
    let backend = Arc::new(ToolsBackend::with_broker(harness.broker_trait()));
    let tools = Arc::new(backend.tool_adapter(
        workspace.clone(),
        workspace.clone(),
        session_id,
        tools_mode,
    ));
    let approval =
        Arc::new(backend.approval_gate(workspace.clone(), workspace.clone(), tools_mode));
    let collector = EventCollector::new();
    let sink: Arc<dyn EventSink> = collector.clone();
    let mut config = agent_config(session_id, &workspace, mode);
    config.model_retry.max_attempts = retry_attempts;
    let runtime = build_runtime(provider, tools, approval, sink, None, config);
    (
        TestStack {
            dir,
            collector,
            runtime,
            harness: Some(harness),
        },
        server,
    )
}

#[tokio::test]
async fn approval_denial_skips_tool_execution_and_reports_denial_to_model() {
    let dir = tempfile::tempdir().expect("tempdir");
    let workspace = dir.path().to_path_buf();
    let target = workspace.join("denied.txt");
    let harness = ManualBrokerHarness::scripted(
        vec![BrokerDecision::Deny("denied by script".to_string())],
        BrokerDecision::Allow,
    );
    let backend = Arc::new(ToolsBackend::with_broker(harness.broker_trait()));
    let session_id = "ses-denied";
    let first = anthropic_tool_use_sse(
        &[],
        &[AnthropicToolUse::new(
            "toolu_denied_1",
            "Write",
            json!({"file_path": path_text(&target), "content": "must not exist\n"}),
        )],
        12,
        6,
    );
    let second = anthropic_text_sse(&["I could not write the file."], 25, 7);
    let server = MockServer::spawn(vec![sse_response(first), sse_response(second)]).await;
    let client = build_provider_client(
        ApiType::AnthropicMessages,
        &server.base_url,
        TEST_MODEL,
        session_id,
    );
    let provider = Arc::new(ProviderAdapter::new(client));
    let tools = Arc::new(backend.tool_adapter(
        workspace.clone(),
        workspace.clone(),
        session_id,
        ToolsCollaborationMode::Build,
    ));
    let approval = Arc::new(backend.approval_gate(
        workspace.clone(),
        workspace.clone(),
        ToolsCollaborationMode::Build,
    ));
    let collector = EventCollector::new();
    let sink: Arc<dyn EventSink> = collector.clone();
    let config = agent_config(session_id, &workspace, CollaborationMode::Build);
    let runtime = build_runtime(provider, tools, approval, sink, None, config);

    let outcome = runtime
        .run_turn(TurnRequest::new("write denied.txt"))
        .await
        .expect("denial is fed back to the model and the turn still succeeds");

    assert_eq!(outcome.result_type, TurnResultType::Success);
    assert_eq!(outcome.response, "I could not write the file.");
    assert_eq!(outcome.steps, 2);
    assert_eq!(outcome.tool_call_count, 1);
    assert!(!target.exists(), "denied Write must not create the file");

    let milestones: Vec<SessionEventType> = collector
        .types()
        .into_iter()
        .filter(|event_type| *event_type != SessionEventType::ModelStreaming)
        .collect();
    assert_eq!(
        milestones,
        vec![
            SessionEventType::TurnStarted,
            SessionEventType::UserMessage,
            SessionEventType::ModelRequest,
            SessionEventType::ModelComplete,
            SessionEventType::AssistantMessage,
            SessionEventType::ToolCallScheduled,
            SessionEventType::PermissionRequested,
            SessionEventType::PermissionResolved,
            SessionEventType::ToolCallResult,
            SessionEventType::ToolBatchComplete,
            SessionEventType::ModelRequest,
            SessionEventType::ModelComplete,
            SessionEventType::AssistantMessage,
            SessionEventType::TurnComplete,
        ],
        "ToolCallStarted must be absent when approval is denied"
    );

    let resolved = collector
        .of_type(SessionEventType::PermissionResolved)
        .pop()
        .expect("PermissionResolved event");
    assert_eq!(resolved.payload["decision"], json!("deny"));
    assert_eq!(resolved.payload["reason"], json!("denied by script"));

    let tool_result = collector
        .of_type(SessionEventType::ToolCallResult)
        .pop()
        .expect("ToolCallResult event");
    assert_eq!(tool_result.payload["toolCallId"], json!("toolu_denied_1"));
    assert_eq!(tool_result.payload["result"]["success"], json!(false));
    assert_eq!(
        tool_result.payload["result"]["content"],
        json!("denied by script")
    );
    assert_eq!(
        tool_result.payload["result"]["error"]["type"],
        json!("permission_denied")
    );
    assert_eq!(
        tool_result.payload["result"]["error"]["code"],
        json!("PERMISSION_DENIED")
    );

    let batch = collector
        .of_type(SessionEventType::ToolBatchComplete)
        .pop()
        .expect("ToolBatchComplete event");
    assert_eq!(batch.payload["successCount"], json!(0));
    assert_eq!(batch.payload["errorCount"], json!(1));

    let broker_requests = harness.requests();
    assert_eq!(
        broker_requests.len(),
        1,
        "only the agent ApprovalGate asks; the denied tool never reaches ToolExecutor"
    );
    assert_eq!(broker_requests[0].tool_name, "Write");

    let requests = server.finish().await;
    assert_eq!(requests.len(), 2);
    let feedback = requests[1].body["messages"]
        .as_array()
        .expect("second request messages")
        .iter()
        .flat_map(|message| message["content"].as_array().cloned().unwrap_or_default())
        .find(|block| block["type"] == json!("tool_result"))
        .expect("denied tool_result must be fed back");
    assert_eq!(feedback["tool_use_id"], json!("toolu_denied_1"));
    assert_eq!(feedback["content"], json!("denied by script"));
    assert_eq!(feedback["is_error"], json!(true));
}

#[tokio::test]
async fn cancel_during_model_stream_aborts_turn_without_model_error() {
    let frames = anthropic_text_sse(&["partial"], 5, 2);
    let mut chunks: Vec<SseChunk> = frames[..3].iter().cloned().map(SseChunk::now).collect();
    chunks.push(SseChunk::delayed(frames[3].clone(), 5_000));
    let harness = ManualBrokerHarness::allow_all();
    let (stack, server) = build_anthropic_stack(
        vec![delayed_sse_response(chunks)],
        "ses-cancel-stream",
        CollaborationMode::Build,
        harness,
        1,
    )
    .await;

    let cancel = CancelToken::new();
    let watcher_collector = stack.collector.clone();
    let watcher_cancel = cancel.clone();
    let watcher = tokio::spawn(async move {
        watcher_collector
            .wait_for(
                |event| {
                    event.event_type == SessionEventType::ModelStreaming
                        && event.payload["kind"] == json!("text_delta")
                        && event.payload["delta"] == json!("partial")
                },
                Duration::from_secs(5),
            )
            .await;
        watcher_cancel.cancel();
    });

    let outcome = tokio::time::timeout(
        Duration::from_secs(4),
        stack
            .runtime
            .run_turn(TurnRequest::new("hi").with_cancel(cancel)),
    )
    .await
    .expect("turn should abort promptly on cancellation")
    .expect("cancelled turn is a normal Ok outcome");
    watcher.await.expect("watcher task");

    assert_eq!(outcome.result_type, TurnResultType::Cancelled);
    assert!(outcome.response.is_empty());
    let types = stack.collector.types();
    assert!(types.contains(&SessionEventType::TurnComplete));
    assert!(
        !types.contains(&SessionEventType::ModelError),
        "cancellation must not be reported as a model error"
    );
    assert!(!types.contains(&SessionEventType::TurnError));
    let complete = stack
        .collector
        .of_type(SessionEventType::TurnComplete)
        .pop()
        .expect("TurnComplete event");
    assert_eq!(complete.payload["resultType"], json!("cancelled"));
    assert_eq!(complete.payload["response"], json!(""));

    server.abort();
}

#[tokio::test]
async fn cancel_during_approval_aborts_turn_and_cleans_pending_broker_request() {
    let dir = tempfile::tempdir().expect("tempdir");
    let workspace = dir.path().to_path_buf();
    let target = workspace.join("cancel-write.txt");
    let session_id = "ses-cancel-approval";

    let broker = Arc::new(ManualPermissionBroker::new(Default::default()));
    let backend = Arc::new(ToolsBackend::with_broker(broker.clone()));
    let first = anthropic_tool_use_sse(
        &[],
        &[AnthropicToolUse::new(
            "toolu_cancel_perm",
            "Write",
            json!({"file_path": path_text(&target), "content": "nope\n"}),
        )],
        10,
        4,
    );
    let server = MockServer::spawn(vec![sse_response(first)]).await;
    let client = build_provider_client(
        ApiType::AnthropicMessages,
        &server.base_url,
        TEST_MODEL,
        session_id,
    );
    let provider = Arc::new(ProviderAdapter::new(client));
    let tools = Arc::new(backend.tool_adapter(
        workspace.clone(),
        workspace.clone(),
        session_id,
        ToolsCollaborationMode::Build,
    ));
    let approval = Arc::new(backend.approval_gate(
        workspace.clone(),
        workspace.clone(),
        ToolsCollaborationMode::Build,
    ));
    let collector = EventCollector::new();
    let sink: Arc<dyn EventSink> = collector.clone();
    let config = agent_config(session_id, &workspace, CollaborationMode::Build);
    let runtime = build_runtime(provider, tools, approval, sink, None, config);

    let cancel = CancelToken::new();
    let watcher_collector = collector.clone();
    let watcher_cancel = cancel.clone();
    let watcher = tokio::spawn(async move {
        watcher_collector
            .wait_for_type(
                SessionEventType::PermissionRequested,
                Duration::from_secs(5),
            )
            .await;
        watcher_cancel.cancel();
    });

    let outcome = tokio::time::timeout(
        Duration::from_secs(4),
        runtime.run_turn(TurnRequest::new("write cancel-write.txt").with_cancel(cancel)),
    )
    .await
    .expect("turn should abort promptly while waiting for approval")
    .expect("cancelled turn is a normal Ok outcome");
    watcher.await.expect("watcher task");

    assert_eq!(outcome.result_type, TurnResultType::Cancelled);
    assert!(outcome.response.is_empty());
    assert!(
        !target.exists(),
        "cancelled approval must not execute Write"
    );
    let types = collector.types();
    assert!(types.contains(&SessionEventType::PermissionRequested));
    assert!(!types.contains(&SessionEventType::PermissionResolved));
    assert!(!types.contains(&SessionEventType::ToolCallStarted));
    assert!(!types.contains(&SessionEventType::ToolCallResult));
    assert!(!types.contains(&SessionEventType::TurnError));
    let complete = collector
        .of_type(SessionEventType::TurnComplete)
        .pop()
        .expect("TurnComplete event");
    assert_eq!(complete.payload["resultType"], json!("cancelled"));

    // The cancellation token is propagated to the broker request signal; the
    // cancelled approval must clean up its pending entry instead of leaving a
    // stale request behind.
    let pending = broker.list_pending_requests().await;
    assert!(
        pending.is_empty(),
        "cancelled approval must not leave stale broker pending requests: {pending:?}"
    );

    server.abort();
}

#[tokio::test]
async fn cancel_during_tool_execution_aborts_turn_promptly() {
    let tool_use = anthropic_tool_use_sse(
        &[],
        &[AnthropicToolUse::new(
            "toolu_sleep",
            "Bash",
            json!({"command": "sleep 5"}),
        )],
        10,
        4,
    );
    let harness = ManualBrokerHarness::allow_all();
    let (stack, server) = build_anthropic_stack(
        vec![sse_response(tool_use)],
        "ses-cancel-tool",
        CollaborationMode::Yolo,
        harness,
        1,
    )
    .await;

    let cancel = CancelToken::new();
    let watcher_collector = stack.collector.clone();
    let watcher_cancel = cancel.clone();
    let watcher = tokio::spawn(async move {
        watcher_collector
            .wait_for_type(SessionEventType::ToolCallStarted, Duration::from_secs(5))
            .await;
        watcher_cancel.cancel();
    });

    let started = Instant::now();
    let outcome = tokio::time::timeout(
        Duration::from_secs(4),
        stack
            .runtime
            .run_turn(TurnRequest::new("sleep").with_cancel(cancel)),
    )
    .await
    .expect("turn should cancel instead of waiting for `sleep 5`")
    .expect("cancelled turn is a normal Ok outcome");
    watcher.await.expect("watcher task");
    let elapsed = started.elapsed();

    assert_eq!(outcome.result_type, TurnResultType::Cancelled);
    assert!(outcome.response.is_empty());
    assert!(
        elapsed < Duration::from_secs(4),
        "cancellation must not wait for the Bash command: {elapsed:?}"
    );
    let types = stack.collector.types();
    assert!(types.contains(&SessionEventType::ToolCallStarted));
    assert!(!types.contains(&SessionEventType::ToolCallResult));
    assert!(!types.contains(&SessionEventType::ToolBatchComplete));
    assert!(!types.contains(&SessionEventType::TurnError));
    let complete = stack
        .collector
        .of_type(SessionEventType::TurnComplete)
        .pop()
        .expect("TurnComplete event");
    assert_eq!(complete.payload["resultType"], json!("cancelled"));

    // Yolo mode allows the tool without broker requests.
    assert!(stack
        .harness
        .as_ref()
        .expect("harness")
        .requests()
        .is_empty());
    server.finish().await;
    drop(stack.dir);
}

#[tokio::test]
async fn provider_http_400_is_normalized_to_non_retryable_model_error() {
    let harness = ManualBrokerHarness::allow_all();
    let (stack, server) = build_anthropic_stack(
        vec![json_response(
            400,
            json!({
                "type": "error",
                "error": {
                    "type": "invalid_request_error",
                    "message": "max_tokens: must be positive"
                }
            }),
        )],
        "ses-error-400",
        CollaborationMode::Build,
        harness,
        2,
    )
    .await;

    let error = stack
        .runtime
        .run_turn(TurnRequest::new("hi"))
        .await
        .expect_err("HTTP 400 must fail the turn");
    assert_eq!(error.error_type, CoreErrorType::ModelError);
    assert!(!error.retryable, "HTTP 400 must not be retryable");
    assert_eq!(
        error.context.as_ref().and_then(|c| c.get("statusCode")),
        Some(&json!(400))
    );
    assert_eq!(
        error.context.as_ref().and_then(|c| c.get("providerCode")),
        Some(&json!("invalid_model_request"))
    );
    assert!(
        error.message.contains("max_tokens")
            || error
                .context
                .as_ref()
                .and_then(|c| c.get("providerMessage"))
                .and_then(|value| value.as_str())
                .is_some_and(|message| message.contains("max_tokens")),
        "provider message should be preserved: {} / {:?}",
        error.message,
        error.context
    );

    let types = stack.collector.types();
    assert!(!types.contains(&SessionEventType::TurnComplete));
    assert!(types.contains(&SessionEventType::TurnError));
    let model_error = stack
        .collector
        .of_type(SessionEventType::ModelError)
        .pop()
        .expect("ModelError event");
    assert_eq!(model_error.payload["retryable"], json!(false));
    assert_eq!(model_error.payload["error"]["type"], json!("model_error"));
    assert_eq!(
        model_error.payload["error"]["data"]["statusCode"],
        json!(400)
    );
    let turn_error = stack
        .collector
        .of_type(SessionEventType::TurnError)
        .pop()
        .expect("TurnError event");
    assert_eq!(turn_error.payload["error"]["type"], json!("model_error"));

    // Non-retryable error: only one HTTP attempt despite max_attempts = 2.
    let requests = server.finish().await;
    assert_eq!(requests.len(), 1);
}

#[tokio::test]
async fn provider_retryable_500_is_retried_by_runtime_then_succeeds() {
    let harness = ManualBrokerHarness::allow_all();
    let success_sse = anthropic_text_sse(&["Recovered"], 4, 2);
    let (stack, server) = build_anthropic_stack(
        vec![
            json_response(
                500,
                json!({"type": "error", "error": {"type": "api_error", "message": "temporary overload"}}),
            ),
            sse_response(success_sse),
        ],
        "ses-retry",
        CollaborationMode::Build,
        harness,
        2,
    )
    .await;

    let outcome = stack
        .runtime
        .run_turn(TurnRequest::new("hi"))
        .await
        .expect("retry should recover");
    assert_eq!(outcome.result_type, TurnResultType::Success);
    assert_eq!(outcome.response, "Recovered");
    assert_eq!(outcome.steps, 1);
    let usage = outcome.usage.expect("usage summary");
    assert_eq!(
        usage.model_request_count, 1,
        "only successful requests counted"
    );
    assert_eq!(usage.input_tokens, 4);
    assert_eq!(usage.output_tokens, 2);

    let types = stack.collector.types();
    let model_error = stack
        .collector
        .of_type(SessionEventType::ModelError)
        .pop()
        .expect("retryable ModelError event");
    assert_eq!(model_error.payload["retryable"], json!(true));
    assert_eq!(model_error.payload["error"]["type"], json!("model_error"));
    assert_eq!(
        model_error.payload["error"]["data"]["statusCode"],
        json!(500)
    );
    assert!(types.contains(&SessionEventType::TurnComplete));
    assert!(!types.contains(&SessionEventType::TurnError));

    let requests = server.finish().await;
    assert_eq!(requests.len(), 2, "runtime retried the retryable 500 error");
}

#[tokio::test]
async fn provider_stream_error_frame_is_normalized_with_retryable_flag() {
    let error_chunk = "event: error\ndata: {\"type\":\"error\",\"error\":{\"type\":\"overloaded_error\",\"message\":\"Overloaded now\"}}\n\n".to_string();
    let harness = ManualBrokerHarness::allow_all();
    let (stack, server) = build_anthropic_stack(
        vec![sse_response(vec![error_chunk])],
        "ses-sse-error",
        CollaborationMode::Build,
        harness,
        1,
    )
    .await;

    let error = stack
        .runtime
        .run_turn(TurnRequest::new("hi"))
        .await
        .expect_err("SSE error frame must fail the turn");
    assert_eq!(error.error_type, CoreErrorType::ModelError);
    assert!(error.retryable, "overloaded stream error is retryable");

    let model_error = stack
        .collector
        .of_type(SessionEventType::ModelError)
        .pop()
        .expect("ModelError event");
    // Upstream semantics: `ModelErrorPayload.retryable` reports whether the
    // error itself is retryable (provider classification), not whether this
    // attempt will be retried. With max_attempts = 1 the retry budget is
    // already exhausted (the single captured request confirms no retry), yet
    // the payload still reports the error's own retryability.
    assert_eq!(model_error.payload["retryable"], json!(true));
    assert_eq!(model_error.payload["error"]["retryable"], json!(true));
    let types = stack.collector.types();
    assert!(types.contains(&SessionEventType::TurnError));
    assert!(!types.contains(&SessionEventType::TurnComplete));

    let requests = server.finish().await;
    assert_eq!(requests.len(), 1);
}
