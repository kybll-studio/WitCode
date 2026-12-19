//! End-to-end turn test through the real cross-crate stack:
//! mock Anthropic SSE -> `witcode-provider` -> provider adapter -> `witcode-agent`
//! runtime -> tools approval adapter -> `witcode-tools` execution in a tempdir ->
//! tool result fed back to the model -> SQLite persistence via `witcode-storage`.

use std::sync::Arc;

use serde_json::json;

use witcode_agent::events::{SessionEvent, SessionEventType};
use witcode_agent::runtime::{ContextStore, EventSink, TurnRequest};
use witcode_agent::turn::TurnResultType;
use witcode_agent::types::{CollaborationMode, ModelRole};
use witcode_integration_tests::mock_server::{
    anthropic_text_sse, anthropic_tool_use_sse, sse_response, AnthropicToolUse, MockServer,
};
use witcode_integration_tests::provider_adapter::ProviderAdapter;
use witcode_integration_tests::storage_adapter::SqliteContextStore;
use witcode_integration_tests::test_support::{
    agent_config, build_provider_client, build_runtime, message_text, EventCollector,
    ManualBrokerHarness, TEST_MODEL,
};
use witcode_integration_tests::tools_backend::ToolsBackend;
use witcode_provider::ApiType;
use witcode_storage::paths::WitcodePaths;
use witcode_tools::CollaborationMode as ToolsCollaborationMode;

fn path_text(path: &std::path::Path) -> String {
    path.to_string_lossy().to_string()
}

#[tokio::test]
async fn full_turn_with_approval_writes_file_feeds_result_back_and_persists_history() {
    let dir = tempfile::tempdir().expect("tempdir");
    let workspace = dir.path().to_path_buf();
    let session_id = "ses-e2e";
    let target = workspace.join("hello.txt");
    let target_text = path_text(&target);

    let store_paths = WitcodePaths::with_base_dir(dir.path());
    let store = Arc::new(
        SqliteContextStore::open_with_paths(&store_paths).expect("open sqlite context store"),
    );

    let harness = ManualBrokerHarness::allow_all();
    let backend = Arc::new(ToolsBackend::with_broker(harness.broker_trait()));

    let first_response = anthropic_tool_use_sse(
        &["I will write the file."],
        &[AnthropicToolUse::new(
            "toolu_write_1",
            "Write",
            json!({"file_path": target_text, "content": "hello from integration\n"}),
        )],
        20,
        8,
    );
    let second_response = anthropic_text_sse(&["Done ", "writing hello.txt."], 30, 6);
    let server = MockServer::spawn(vec![
        sse_response(first_response),
        sse_response(second_response),
    ])
    .await;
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
    let runtime = build_runtime(provider, tools, approval, sink, Some(store.clone()), config);

    let outcome = runtime
        .run_turn(TurnRequest::new("Write hello.txt"))
        .await
        .expect("turn should succeed");

    // ---- Turn outcome and real filesystem side effect ----
    assert_eq!(outcome.result_type, TurnResultType::Success);
    assert_eq!(outcome.response, "Done writing hello.txt.");
    assert_eq!(outcome.steps, 2);
    assert_eq!(outcome.tool_call_count, 1);
    assert!(outcome.error.is_none());
    assert_eq!(
        std::fs::read_to_string(&target).expect("Write actually created the file"),
        "hello from integration\n"
    );
    let usage = outcome.usage.expect("aggregated usage summary");
    assert_eq!(usage.model_request_count, 2);
    assert_eq!(usage.input_tokens, 50);
    assert_eq!(usage.output_tokens, 14);
    assert_eq!(usage.total_tokens, 64);
    assert_eq!(outcome.usage_total_tokens, 64);

    // ---- Event stream: ordering, sequence continuity and payloads ----
    let events: Vec<SessionEvent> = collector.events();
    for (index, event) in events.iter().enumerate() {
        assert_eq!(
            event.sequence_number, index as u64,
            "agent event sequence must be contiguous from 0"
        );
        assert_eq!(event.session_id, session_id);
        assert_eq!(event.trace_id, outcome.trace_id);
        assert_eq!(event.turn_id.as_deref(), Some(outcome.turn_id.as_str()));
    }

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
            SessionEventType::ToolCallStarted,
            SessionEventType::ToolCallResult,
            SessionEventType::ToolBatchComplete,
            SessionEventType::ModelRequest,
            SessionEventType::ModelComplete,
            SessionEventType::AssistantMessage,
            SessionEventType::TurnComplete,
        ]
    );

    let streaming = collector.of_type(SessionEventType::ModelStreaming);
    assert!(streaming.iter().any(|event| {
        event.payload["kind"] == json!("text_delta")
            && event.payload["delta"] == json!("I will write the file.")
    }));
    assert!(streaming.iter().any(|event| {
        event.payload["kind"] == json!("tool_call")
            && event.payload["toolCallId"] == json!("toolu_write_1")
            && event.payload["toolName"] == json!("Write")
            && event.payload["input"]["file_path"] == json!(target_text)
    }));
    assert!(streaming
        .iter()
        .any(|event| event.payload["kind"] == json!("tool_input_delta")));
    assert!(streaming.iter().any(|event| {
        event.payload["kind"] == json!("text_delta")
            && event.payload["delta"] == json!("writing hello.txt.")
    }));

    let permission_requested = collector
        .of_type(SessionEventType::PermissionRequested)
        .pop()
        .expect("PermissionRequested event");
    assert_eq!(
        permission_requested.payload["toolCallId"],
        json!("toolu_write_1")
    );
    assert_eq!(permission_requested.payload["toolName"], json!("Write"));
    assert_eq!(permission_requested.payload["riskLevel"], json!("medium"));
    assert!(permission_requested.payload["requestId"].is_string());
    assert_eq!(
        permission_requested.payload["input"]["file_path"],
        json!(target_text)
    );

    let permission_resolved = collector
        .of_type(SessionEventType::PermissionResolved)
        .pop()
        .expect("PermissionResolved event");
    assert_eq!(permission_resolved.payload["decision"], json!("allow"));
    assert_eq!(
        permission_resolved.payload["toolCallId"],
        json!("toolu_write_1")
    );

    let started = collector
        .of_type(SessionEventType::ToolCallStarted)
        .pop()
        .expect("ToolCallStarted event");
    assert_eq!(started.payload["toolCallId"], json!("toolu_write_1"));
    assert_eq!(started.payload["readOnly"], json!(false));
    assert_eq!(started.payload["sideEffectScope"], json!("workspace"));

    let result = collector
        .of_type(SessionEventType::ToolCallResult)
        .pop()
        .expect("ToolCallResult event");
    assert_eq!(result.payload["toolCallId"], json!("toolu_write_1"));
    assert_eq!(result.payload["result"]["success"], json!(true));
    let result_content = result.payload["result"]["content"]
        .as_str()
        .expect("tool result content string");
    assert!(
        result_content.contains("File created successfully"),
        "unexpected tool result content: {result_content}"
    );
    assert!(result.payload["result"].get("error").is_none());

    let batch = collector
        .of_type(SessionEventType::ToolBatchComplete)
        .pop()
        .expect("ToolBatchComplete event");
    assert_eq!(batch.payload["successCount"], json!(1));
    assert_eq!(batch.payload["errorCount"], json!(0));

    let turn_complete = collector
        .of_type(SessionEventType::TurnComplete)
        .pop()
        .expect("TurnComplete event");
    assert_eq!(
        turn_complete.payload["response"],
        json!("Done writing hello.txt.")
    );
    assert_eq!(turn_complete.payload["resultType"], json!("success"));
    assert_eq!(turn_complete.payload["toolCallCount"], json!(1));
    assert_eq!(turn_complete.payload["historyRoundCount"], json!(2));
    assert_eq!(turn_complete.payload["tokenCount"], json!(64));
    assert_eq!(turn_complete.payload["usage"]["totalTokens"], json!(64));

    // ---- Provider requests: tool declarations and tool-result feedback ----
    let requests = server.finish().await;
    assert_eq!(requests.len(), 2);
    let first = &requests[0];
    assert_eq!(first.method, "POST");
    assert_eq!(first.path, "/v1/messages");
    assert_eq!(first.body["model"], json!(TEST_MODEL));
    assert_eq!(first.body["stream"], json!(true));
    let declared_tools = first.body["tools"]
        .as_array()
        .expect("tools declared in first request");
    let tool_names: Vec<&str> = declared_tools
        .iter()
        .filter_map(|tool| tool["name"].as_str())
        .collect();
    for expected in ["Read", "Write", "Edit", "Bash"] {
        assert!(
            tool_names.contains(&expected),
            "missing declared tool {expected}"
        );
    }
    let first_messages = first.body["messages"].as_array().expect("first messages");
    assert_eq!(first_messages.len(), 1);
    assert_eq!(first_messages[0]["role"], json!("user"));
    assert_eq!(
        first_messages[0]["content"],
        json!([{"type": "text", "text": "Write hello.txt"}])
    );

    let second = &requests[1];
    assert_eq!(second.path, "/v1/messages");
    let messages = second.body["messages"]
        .as_array()
        .expect("second request messages");
    assert_eq!(
        messages.len(),
        3,
        "user, assistant tool_use, user tool_result"
    );
    assert_eq!(messages[0]["role"], json!("user"));
    assert_eq!(messages[1]["role"], json!("assistant"));
    let assistant_blocks = messages[1]["content"].as_array().expect("assistant blocks");
    assert!(assistant_blocks.iter().any(|block| {
        block["type"] == json!("text") && block["text"] == json!("I will write the file.")
    }));
    assert!(assistant_blocks.iter().any(|block| {
        block["type"] == json!("tool_use")
            && block["id"] == json!("toolu_write_1")
            && block["name"] == json!("Write")
            && block["input"]["content"] == json!("hello from integration\n")
    }));
    assert_eq!(messages[2]["role"], json!("user"));
    let tool_result = messages[2]["content"]
        .as_array()
        .expect("tool_result blocks")
        .iter()
        .find(|block| block["type"] == json!("tool_result"))
        .expect("tool_result block fed back to the model");
    assert_eq!(tool_result["tool_use_id"], json!("toolu_write_1"));
    let fed_back = tool_result["content"]
        .as_str()
        .expect("tool_result content string");
    assert!(
        fed_back.contains("File created successfully"),
        "tool result fed back to model: {fed_back}"
    );
    assert!(
        tool_result.get("is_error").is_none(),
        "successful tool result must not be marked is_error"
    );

    // ---- Approval: one authorization source, one broker ask ----
    // The agent gate resolves policy through the shared witcode-tools
    // PermissionService/PermissionBroker; the resolved approval is handed to
    // ToolExecutor so it re-validates the same call without asking again.
    let broker_requests = harness.requests();
    assert_eq!(
        broker_requests.len(),
        1,
        "Build-mode Write must trigger exactly one broker approval request"
    );
    for request in &broker_requests {
        assert_eq!(request.tool_name, "Write");
        assert_eq!(request.session_id, session_id);
        assert_eq!(request.turn_id.as_deref(), Some(outcome.turn_id.as_str()));
        assert_eq!(
            request.args_hash,
            witcode_tools::canonical_args_hash(&request.input)
        );
        assert_eq!(
            request.approval_scope,
            Some(witcode_tools::ApprovalScope::Project)
        );
        assert!(!request.suggested_permission_updates.is_empty());
    }

    // ---- SQLite persistence: messages were appended through the real DB ----
    let stored = store
        .load_messages(session_id)
        .await
        .expect("load persisted messages");
    assert_eq!(stored.len(), 4);
    assert_eq!(stored[0].role, ModelRole::User);
    assert_eq!(message_text(&stored[0].content), "Write hello.txt");
    assert_eq!(stored[1].role, ModelRole::Assistant);
    let stored_calls = stored[1].tool_calls.as_ref().expect("persisted tool_calls");
    assert_eq!(stored_calls.len(), 1);
    assert_eq!(stored_calls[0].id, "toolu_write_1");
    assert_eq!(stored_calls[0].name, "Write");
    assert_eq!(stored_calls[0].input["file_path"], json!(target_text));
    assert_eq!(stored[2].role, ModelRole::Tool);
    assert_eq!(stored[2].tool_call_id.as_deref(), Some("toolu_write_1"));
    assert!(message_text(&stored[2].content).contains("File created successfully"));
    assert_eq!(stored[3].role, ModelRole::Assistant);
    assert_eq!(message_text(&stored[3].content), "Done writing hello.txt.");
    assert_eq!(store.message_count(session_id).expect("message count"), 4);
    assert_eq!(
        store
            .sequence_values(session_id)
            .expect("message sequences"),
        vec![Some(0), Some(1), Some(2), Some(3)]
    );
}
