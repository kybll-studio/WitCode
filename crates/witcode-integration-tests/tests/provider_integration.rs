//! Provider adapter integration tests: real `ProviderClient` + local mock
//! HTTP/SSE server, verifying streaming deltas, tool-call parsing and event
//! forwarding into the agent `ModelProvider` contract.

use std::sync::{Arc, Mutex};

use futures_util::StreamExt;
use serde_json::json;

use witcode_agent::cancel::CancelToken;
use witcode_agent::provider::{ModelProvider, ModelRequest, ModelStreamEvent, ProviderCallContext};
use witcode_agent::types::{ModelInputMessage, ModelToolCall, ModelToolContract};
use witcode_integration_tests::mock_server::{
    anthropic_text_sse, anthropic_tool_use_sse, openai_chat_sse, sse_response, AnthropicToolUse,
    MockServer, OpenAiToolCall,
};
use witcode_integration_tests::provider_adapter::ProviderAdapter;
use witcode_integration_tests::test_support::{build_provider_client, TEST_MODEL, TEST_PROVIDER};
use witcode_provider::ApiType;

fn read_tool_contract() -> ModelToolContract {
    ModelToolContract::simple(
        "Read",
        "Read a file from disk",
        json!({
            "type": "object",
            "properties": {"file_path": {"type": "string"}},
            "required": ["file_path"]
        }),
    )
}

fn collect_events() -> (
    Arc<Mutex<Vec<ModelStreamEvent>>>,
    impl Fn(ModelStreamEvent) + Send + Sync,
) {
    let events = Arc::new(Mutex::new(Vec::new()));
    let capture = events.clone();
    let on_event = move |event: ModelStreamEvent| {
        capture
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push(event);
    };
    (events, on_event)
}

#[tokio::test]
async fn anthropic_stream_text_deltas_are_forwarded_to_agent_context() {
    let chunks = anthropic_text_sse(&["Hel", "lo ", "world"], 7, 3);
    let server = MockServer::spawn(vec![sse_response(chunks)]).await;
    let client = build_provider_client(
        ApiType::AnthropicMessages,
        &server.base_url,
        TEST_MODEL,
        "session-provider",
    );
    let adapter = ProviderAdapter::new(client);

    let mut request = ModelRequest::new(
        TEST_PROVIDER,
        TEST_MODEL,
        vec![ModelInputMessage::user("hi")],
    );
    request.tools = vec![read_tool_contract()];
    request.max_tokens = Some(256);

    let (events, on_event) = collect_events();
    let cancel = CancelToken::new();
    let ctx = ProviderCallContext {
        session_id: "session-provider",
        turn_id: "turn-1",
        trace_id: "trace-1",
        cancel: &cancel,
        on_event: &on_event,
    };
    let result = adapter
        .stream_text(request, ctx)
        .await
        .expect("anthropic stream should succeed");

    assert_eq!(result.text, "Hello world");
    assert_eq!(result.finish_reason, "stop");
    assert_eq!(result.usage.input_tokens, Some(7));
    assert_eq!(result.usage.output_tokens, Some(3));
    assert_eq!(result.usage.total_tokens, Some(10));
    assert!(result.tool_calls.is_none());

    let forwarded = events
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone();
    assert!(forwarded.contains(&ModelStreamEvent::Start));
    assert!(forwarded
        .iter()
        .any(|event| matches!(event, ModelStreamEvent::TextStart { .. })));
    let text: String = forwarded
        .iter()
        .filter_map(|event| match event {
            ModelStreamEvent::TextDelta { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(text, "Hello world");
    assert_eq!(
        forwarded
            .iter()
            .filter(|event| matches!(event, ModelStreamEvent::TextDelta { .. }))
            .count(),
        3,
        "each SSE text delta should be forwarded individually"
    );
    assert!(forwarded
        .iter()
        .any(|event| matches!(event, ModelStreamEvent::TextEnd { .. })));
    match forwarded.last().expect("finish event forwarded") {
        ModelStreamEvent::Finish {
            finish_reason,
            usage,
            ..
        } => {
            assert_eq!(finish_reason, "stop");
            assert_eq!(usage.total_tokens, Some(10));
        }
        other => panic!("expected finish event, got {other:?}"),
    }

    let requests = server.finish().await;
    assert_eq!(requests.len(), 1);
    let captured = &requests[0];
    assert_eq!(captured.method, "POST");
    assert_eq!(captured.path, "/v1/messages");
    assert_eq!(captured.header("x-api-key"), Some("integration-test-key"));
    assert_eq!(captured.header("anthropic-version"), Some("2023-06-01"));
    assert_eq!(captured.body["model"], json!(TEST_MODEL));
    assert_eq!(captured.body["stream"], json!(true));
    assert_eq!(captured.body["max_tokens"], json!(256));
    assert_eq!(
        captured.body["messages"],
        json!([{"role": "user", "content": [{"type": "text", "text": "hi"}]}])
    );
    assert_eq!(captured.body["tools"][0]["name"], json!("Read"));
    assert_eq!(
        captured.body["tools"][0]["input_schema"]["required"],
        json!(["file_path"])
    );
    assert_eq!(
        captured.body["thinking"],
        json!({"type": "adaptive"}),
        "client option maps must be applied"
    );
}

#[tokio::test]
async fn anthropic_tool_use_is_parsed_and_forwarded_as_tool_events() {
    let chunks = anthropic_tool_use_sse(
        &["Checking the file."],
        &[AnthropicToolUse::new(
            "toolu_1",
            "Read",
            json!({"file_path": "/tmp/example.txt"}),
        )],
        11,
        5,
    );
    let server = MockServer::spawn(vec![sse_response(chunks)]).await;
    let client = build_provider_client(
        ApiType::AnthropicMessages,
        &server.base_url,
        TEST_MODEL,
        "session-tools",
    );
    let adapter = ProviderAdapter::new(client);

    let mut request = ModelRequest::new(
        TEST_PROVIDER,
        TEST_MODEL,
        vec![ModelInputMessage::user("read /tmp/example.txt")],
    );
    request.tools = vec![read_tool_contract()];

    let (events, on_event) = collect_events();
    let cancel = CancelToken::new();
    let ctx = ProviderCallContext {
        session_id: "session-tools",
        turn_id: "turn-2",
        trace_id: "trace-2",
        cancel: &cancel,
        on_event: &on_event,
    };
    let result = adapter
        .stream_text(request, ctx)
        .await
        .expect("anthropic tool_use stream should succeed");

    assert_eq!(result.text, "Checking the file.");
    assert_eq!(result.finish_reason, "tool-calls");
    let tool_calls = result.tool_calls.expect("tool calls parsed");
    assert_eq!(tool_calls.len(), 1);
    assert_eq!(tool_calls[0].id, "toolu_1");
    assert_eq!(tool_calls[0].name, "Read");
    assert_eq!(
        tool_calls[0].input,
        json!({"file_path": "/tmp/example.txt"})
    );
    assert_eq!(result.usage.input_tokens, Some(11));
    assert_eq!(result.usage.output_tokens, Some(5));

    let forwarded = events
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone();
    assert!(forwarded.iter().any(|event| matches!(
        event,
        ModelStreamEvent::ToolInputStart {
            id,
            tool_name,
            ..
        } if id == "toolu_1" && tool_name == "Read"
    )));
    let input_delta_count = forwarded
        .iter()
        .filter(
            |event| matches!(event, ModelStreamEvent::ToolInputDelta { id, .. } if id == "toolu_1"),
        )
        .count();
    assert!(
        input_delta_count >= 2,
        "fragmented input_json_delta frames should be forwarded individually"
    );
    assert!(forwarded.iter().any(|event| matches!(
        event,
        ModelStreamEvent::ToolInputEnd { id } if id == "toolu_1"
    )));
    assert!(forwarded.iter().any(|event| matches!(
        event,
        ModelStreamEvent::ToolCall { tool_call }
            if tool_call.id == "toolu_1" && tool_call.name == "Read"
    )));

    let requests = server.finish().await;
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].path, "/v1/messages");
    assert_eq!(requests[0].body["stream"], json!(true));
}

#[tokio::test]
async fn openai_chat_stream_parses_fragmented_tool_call() {
    let chunks = openai_chat_sse(
        &["Running ", "command"],
        &[OpenAiToolCall::new(
            "call_1",
            "Bash",
            json!({"command": "echo ok"}),
        )],
        9,
        4,
    );
    let server = MockServer::spawn(vec![sse_response(chunks)]).await;
    let client = build_provider_client(
        ApiType::OpenAiChatCompletions,
        &server.base_url,
        TEST_MODEL,
        "session-openai",
    );
    let adapter = ProviderAdapter::new(client);

    let mut request = ModelRequest::new(
        TEST_PROVIDER,
        TEST_MODEL,
        vec![ModelInputMessage::user("say ok")],
    );
    request.tools = vec![ModelToolContract::simple(
        "Bash",
        "Run a shell command",
        json!({"type": "object", "properties": {"command": {"type": "string"}}}),
    )];

    let (events, on_event) = collect_events();
    let cancel = CancelToken::new();
    let ctx = ProviderCallContext {
        session_id: "session-openai",
        turn_id: "turn-3",
        trace_id: "trace-3",
        cancel: &cancel,
        on_event: &on_event,
    };
    let result = adapter
        .stream_text(request, ctx)
        .await
        .expect("openai chat stream should succeed");

    assert_eq!(result.text, "Running command");
    assert_eq!(result.finish_reason, "tool-calls");
    let tool_calls = result.tool_calls.expect("tool calls parsed");
    assert_eq!(tool_calls.len(), 1);
    assert_eq!(tool_calls[0].id, "call_1");
    assert_eq!(tool_calls[0].name, "Bash");
    assert_eq!(tool_calls[0].input, json!({"command": "echo ok"}));
    assert_eq!(result.usage.input_tokens, Some(9));
    assert_eq!(result.usage.output_tokens, Some(4));
    assert_eq!(result.usage.total_tokens, Some(13));

    let forwarded = events
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone();
    assert!(forwarded.iter().any(|event| matches!(
        event,
        ModelStreamEvent::ToolInputStart { tool_name, .. } if tool_name == "Bash"
    )));
    assert!(forwarded.iter().any(|event| matches!(
        event,
        ModelStreamEvent::ToolCall { tool_call: ModelToolCall { id, name, .. } }
            if id == "call_1" && name == "Bash"
    )));

    let requests = server.finish().await;
    assert_eq!(requests.len(), 1);
    let captured = &requests[0];
    assert_eq!(captured.method, "POST");
    assert_eq!(captured.path, "/v1/chat/completions");
    assert_eq!(
        captured.header("authorization"),
        Some("Bearer integration-test-key")
    );
    assert_eq!(captured.body["model"], json!(TEST_MODEL));
    assert_eq!(captured.body["stream"], json!(true));
    assert_eq!(
        captured.body["stream_options"],
        json!({"include_usage": true})
    );
    assert_eq!(captured.body["tools"][0]["function"]["name"], json!("Bash"));
}

#[tokio::test]
async fn provider_client_honors_chat_request_max_output_tokens_field() {
    let chunks = anthropic_text_sse(&["ok"], 1, 1);
    let server = MockServer::spawn(vec![sse_response(chunks)]).await;
    let client = build_provider_client(
        ApiType::AnthropicMessages,
        &server.base_url,
        TEST_MODEL,
        "session-max-tokens",
    );
    let request = witcode_provider::ChatRequest {
        model: TEST_MODEL.to_string(),
        messages: vec![witcode_provider::ModelInputMessage::user("hi")],
        tools: Vec::new(),
        tool_choice: None,
        temperature: None,
        max_output_tokens: Some(256),
        top_p: None,
        top_k: None,
        presence_penalty: None,
        frequency_penalty: None,
        stop_sequences: Vec::new(),
        seed: None,
        response_json_schema: None,
        options: witcode_provider::ModelOptions::default(),
        stream: true,
        session_id: Some("session-max-tokens".to_string()),
        request_id: None,
        trace_id: None,
    };
    let mut stream = client.stream(&request).await.expect("stream starts");
    while let Some(event) = stream.next().await {
        event.expect("stream event");
    }
    let requests = server.finish().await;
    assert_eq!(requests.len(), 1);
    // Explicit `ChatRequest.max_output_tokens` takes precedence over
    // `request.options` and the client default option (1024).
    assert_eq!(requests[0].body["max_tokens"], json!(256));
}
