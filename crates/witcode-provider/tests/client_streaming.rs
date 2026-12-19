//! End-to-end streaming/retry tests against a local TCP HTTP/SSE mock server
//! (hand-written HTTP responses, no external network access).

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinHandle;
use witcode_provider::{
    ApiType, ChatRequest, LlmError, ModelConfig, ModelFailureReason, ModelInputMessage,
    ModelOptions, ProviderClient, ProviderRuntimeHeadersOutcome, ProviderRuntimeHeadersRequest,
    ProviderRuntimeHeadersResolver, ResolvedAiSdkModelRetryOptions, ResolvedProviderRuntimeHeaders,
    RuntimeAccountAccess, RuntimeHeadersFuture, StreamEvent, ZhipuAccountMode, ZhipuAccountType,
};

#[derive(Debug)]
struct CapturedRequest {
    method: String,
    path: String,
    headers: BTreeMap<String, String>,
    body: Value,
}

impl CapturedRequest {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .get(&name.to_ascii_lowercase())
            .map(String::as_str)
    }
}

enum MockResponse {
    Full {
        status: u16,
        content_type: String,
        extra_headers: Vec<(String, String)>,
        body: String,
    },
    Stream {
        content_type: String,
        chunks: Vec<String>,
        delay_ms: u64,
    },
    Stall {
        delay_ms: u64,
    },
}

fn json_response(status: u16, body: Value) -> MockResponse {
    MockResponse::Full {
        status,
        content_type: "application/json".into(),
        extra_headers: Vec::new(),
        body: body.to_string(),
    }
}

fn sse_response(chunks: Vec<String>, split_chunks: bool) -> MockResponse {
    let chunks = if split_chunks {
        // Split each chunk at an arbitrary byte boundary to exercise
        // cross-network-chunk SSE framing.
        chunks
            .into_iter()
            .flat_map(|chunk| {
                let mid = chunk.len() / 2;
                if mid == 0 {
                    vec![chunk]
                } else {
                    vec![chunk[..mid].to_string(), chunk[mid..].to_string()]
                }
            })
            .collect()
    } else {
        chunks
    };
    MockResponse::Stream {
        content_type: "text/event-stream".into(),
        chunks,
        delay_ms: 4,
    }
}

async fn read_http_request(socket: &mut TcpStream) -> CapturedRequest {
    let mut buffer = Vec::new();
    let mut temp = [0u8; 4096];
    loop {
        if let Some(header_end) = find_subslice(&buffer, b"\r\n\r\n") {
            let head = String::from_utf8_lossy(&buffer[..header_end]).to_string();
            let mut lines = head.split("\r\n");
            let request_line = lines.next().unwrap_or("");
            let mut parts = request_line.split_whitespace();
            let method = parts.next().unwrap_or("").to_string();
            let path = parts.next().unwrap_or("").to_string();
            let mut headers = BTreeMap::new();
            for line in lines {
                if let Some((name, value)) = line.split_once(':') {
                    headers.insert(name.trim().to_ascii_lowercase(), value.trim().to_string());
                }
            }
            let content_length = headers
                .get("content-length")
                .and_then(|value| value.parse::<usize>().ok())
                .unwrap_or(0);
            let body_start = header_end + 4;
            while buffer.len() < body_start + content_length {
                let read = socket.read(&mut temp).await.unwrap();
                if read == 0 {
                    break;
                }
                buffer.extend_from_slice(&temp[..read]);
            }
            let body_bytes = &buffer[body_start..buffer.len().min(body_start + content_length)];
            let body = serde_json::from_slice(body_bytes).unwrap_or(Value::Null);
            return CapturedRequest {
                method,
                path,
                headers,
                body,
            };
        }
        let read = socket.read(&mut temp).await.unwrap();
        if read == 0 {
            break;
        }
        buffer.extend_from_slice(&temp[..read]);
    }
    CapturedRequest {
        method: String::new(),
        path: String::new(),
        headers: BTreeMap::new(),
        body: Value::Null,
    }
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

async fn mock_server(responses: Vec<MockResponse>) -> (String, JoinHandle<Vec<CapturedRequest>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let handle = tokio::spawn(async move {
        let mut captured = Vec::new();
        for response in responses {
            let (mut socket, _) = listener.accept().await.unwrap();
            let request = read_http_request(&mut socket).await;
            captured.push(request);
            match response {
                MockResponse::Full {
                    status,
                    content_type,
                    extra_headers,
                    body,
                } => {
                    let mut head = format!(
                        "HTTP/1.1 {status} {}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n",
                        if status == 200 { "OK" } else { "ERR" },
                        body.len()
                    );
                    for (name, value) in extra_headers {
                        head.push_str(&format!("{name}: {value}\r\n"));
                    }
                    head.push_str("\r\n");
                    socket.write_all(head.as_bytes()).await.unwrap();
                    socket.write_all(body.as_bytes()).await.unwrap();
                    socket.flush().await.unwrap();
                    socket.shutdown().await.unwrap();
                }
                MockResponse::Stream {
                    content_type,
                    chunks,
                    delay_ms,
                } => {
                    let head = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nConnection: close\r\n\r\n"
                    );
                    socket.write_all(head.as_bytes()).await.unwrap();
                    socket.flush().await.unwrap();
                    for chunk in chunks {
                        socket.write_all(chunk.as_bytes()).await.unwrap();
                        socket.flush().await.unwrap();
                        if delay_ms > 0 {
                            tokio::time::sleep(Duration::from_millis(delay_ms)).await;
                        }
                    }
                    socket.shutdown().await.unwrap();
                }
                MockResponse::Stall { delay_ms } => {
                    let head =
                        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n";
                    socket.write_all(head.as_bytes()).await.unwrap();
                    socket.flush().await.unwrap();
                    tokio::time::sleep(Duration::from_millis(delay_ms)).await;
                    let _ = socket.shutdown().await;
                }
            }
        }
        captured
    });
    (format!("http://{address}"), handle)
}

async fn finish_server(handle: JoinHandle<Vec<CapturedRequest>>) -> Vec<CapturedRequest> {
    tokio::time::timeout(Duration::from_secs(5), handle)
        .await
        .expect("mock server did not finish")
        .expect("mock server task panicked")
}

fn base_config(api_type: ApiType) -> ModelConfig {
    let (reasoning_map, max_map) = match api_type {
        ApiType::AnthropicMessages => (
            r#"{"thinking":{"type":"adaptive"},"output_config":{"effort":reasoningLevel}}"#,
            r#"{"max_tokens":maxOutputTokens}"#,
        ),
        ApiType::OpenAiChatCompletions => (
            r#"{"reasoning_effort":reasoningLevel}"#,
            r#"{"max_tokens":maxOutputTokens}"#,
        ),
        ApiType::OpenAiResponses => (
            r#"{"reasoning":{"effort":reasoningLevel}}"#,
            r#"{"max_output_tokens":maxOutputTokens}"#,
        ),
        ApiType::GoogleGenerativeAi => (
            r#"{"generationConfig":{"thinkingConfig":{"thinkingLevel":reasoningLevel}}}"#,
            r#"{"generationConfig":{"maxOutputTokens":maxOutputTokens}}"#,
        ),
        ApiType::GoogleInteractions => (
            r#"{"generation_config":{"thinking_level":reasoningLevel}}"#,
            r#"{"generation_config":{"max_output_tokens":maxOutputTokens}}"#,
        ),
    };
    serde_json::from_value(json!({
        "enabled": true,
        "properties": {
            "supportsToolCall": true,
            "supportsJsonSchemaOutput": true,
            "inputFormat": {"supportsText": true, "supportsImage": true},
            "outputFormat": {"supportsText": true}
        },
        "optionSpecs": {
            "reasoningLevel": {"values": ["low", "high"], "map": reasoning_map},
            "maxOutputTokens": {"max": 4096, "map": max_map}
        }
    }))
    .unwrap()
}

fn no_delay_retry(max_attempts: u32) -> ResolvedAiSdkModelRetryOptions {
    ResolvedAiSdkModelRetryOptions {
        max_attempts,
        base_delay_ms: 0,
        backoff_factor: 2.0,
        max_delay_ms: 0,
        jitter: false,
    }
}

#[tokio::test]
async fn client_streams_anthropic_sse_over_http_and_captures_request() {
    let sse_body = [
        "data: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":2,\"output_tokens\":0}}}\n\n",
        "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
        "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"Hi \"}}\n\n",
        "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"back\"}}\n\n",
        "data: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
        "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":3}}\n\n",
        "data: {\"type\":\"message_stop\"}\n\n",
    ]
    .into_iter()
    .map(str::to_string)
    .collect();
    let (base, handle) = mock_server(vec![sse_response(sse_body, true)]).await;
    let client = ProviderClient::new(
        ApiType::AnthropicMessages,
        "claude-test",
        format!("{base}/v1"),
        base_config(ApiType::AnthropicMessages),
    )
    .with_api_key("client-secret")
    .with_options(ModelOptions {
        reasoning_level: Some("high".into()),
        max_output_tokens: Some(1024),
    })
    .with_session_id("sess_client-session")
    .with_stream_idle_timeout_ms(2_000);
    let request = ChatRequest::new("claude-test", vec![ModelInputMessage::user("Hi")]);
    let stream = client.stream(&request).await.unwrap();
    let events = stream.collect_events().await.unwrap();
    assert_eq!(events[0], StreamEvent::Start);
    let text: String = events
        .iter()
        .filter_map(|event| match event {
            StreamEvent::TextDelta { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(text, "Hi back");
    match events.last().unwrap() {
        StreamEvent::Finish {
            finish_reason,
            usage,
            ..
        } => {
            assert_eq!(finish_reason, "stop");
            assert_eq!(usage.input_tokens, Some(2));
            assert_eq!(usage.output_tokens, Some(3));
            assert_eq!(usage.total_tokens, Some(5));
        }
        other => panic!("unexpected {other:?}"),
    }
    let requests = finish_server(handle).await;
    assert_eq!(requests.len(), 1);
    let captured = &requests[0];
    assert_eq!(captured.method, "POST");
    assert_eq!(captured.path, "/v1/messages");
    assert_eq!(captured.header("x-api-key"), Some("client-secret"));
    assert_eq!(
        captured.header("authorization"),
        Some("Bearer client-secret")
    );
    assert_eq!(captured.header("anthropic-version"), Some("2023-06-01"));
    assert_eq!(captured.header("x-session-id"), Some("client-session"));
    assert!(captured.header("x-request-id").is_some());
    assert_eq!(captured.body["model"], "claude-test");
    assert_eq!(captured.body["max_tokens"], 1024);
    assert_eq!(captured.body["thinking"], json!({"type": "adaptive"}));
    assert_eq!(captured.body["stream"], true);
    assert_eq!(
        captured.body["messages"],
        json!([{"role":"user","content":[{"type":"text","text":"Hi"}]}])
    );
}

#[tokio::test]
async fn client_completes_openai_chat_and_retries_429() {
    let (base, handle) = mock_server(vec![
        MockResponse::Full {
            status: 429,
            content_type: "application/json".into(),
            extra_headers: vec![("Retry-After-Ms".into(), "0".into())],
            body: json!({"error":{"message":"rate limited"}}).to_string(),
        },
        json_response(
            200,
            json!({
                "id": "chatcmpl-1",
                "object": "chat.completion",
                "created": 1,
                "model": "gpt-test",
                "choices": [{
                    "index": 0,
                    "message": {"role": "assistant", "content": "ok"},
                    "finish_reason": "stop"
                }],
                "usage": {"prompt_tokens": 4, "completion_tokens": 1, "total_tokens": 5}
            }),
        ),
    ])
    .await;
    let client = ProviderClient::new(
        ApiType::OpenAiChatCompletions,
        "gpt-test",
        format!("{base}/v1/"),
        base_config(ApiType::OpenAiChatCompletions),
    )
    .with_api_key("chat-key")
    .with_options(ModelOptions {
        reasoning_level: Some("low".into()),
        max_output_tokens: Some(512),
    })
    .with_retry(no_delay_retry(3));
    let request = ChatRequest::new("gpt-test", vec![ModelInputMessage::user("hello")]);
    let response = client.complete_with_retry(&request).await.unwrap();
    assert_eq!(response.text, "ok");
    assert_eq!(response.finish_reason, "stop");
    assert_eq!(response.usage.input_tokens, Some(4));
    assert_eq!(response.usage.output_tokens, Some(1));
    assert_eq!(response.usage.total_tokens, Some(5));
    let requests = finish_server(handle).await;
    assert_eq!(requests.len(), 2);
    for request in &requests {
        assert_eq!(request.path, "/v1/chat/completions");
        assert_eq!(request.header("authorization"), Some("Bearer chat-key"));
        assert_eq!(request.body["model"], "gpt-test");
        assert_eq!(request.body["max_tokens"], 512);
        assert_eq!(request.body["reasoning_effort"], "low");
        assert!(request.body.get("stream").is_none());
        assert!(request.body.get("stream_options").is_none());
    }
}

#[tokio::test]
async fn client_surfaces_google_error_body_without_retrying() {
    let (base, handle) = mock_server(vec![json_response(
        400,
        json!({
            "error": {
                "code": 400,
                "status": "INVALID_ARGUMENT",
                "message": "Function call is missing a thought_signature"
            }
        }),
    )])
    .await;
    let client = ProviderClient::new(
        ApiType::GoogleGenerativeAi,
        "gemini-4-argon",
        format!("{base}/v1beta"),
        base_config(ApiType::GoogleGenerativeAi),
    )
    .with_api_key("google-key")
    .with_options(ModelOptions {
        reasoning_level: Some("high".into()),
        max_output_tokens: Some(2048),
    })
    .with_retry(no_delay_retry(3));
    let request = ChatRequest::new("gemini-4-argon", vec![ModelInputMessage::user("hello")]);
    let error = client.complete_with_retry(&request).await.unwrap_err();
    assert!(error
        .message
        .contains("Function call is missing a thought_signature"));
    assert!(!error.is_retryable());
    assert_eq!(error.status_code, Some(400));
    let requests = finish_server(handle).await;
    assert_eq!(requests.len(), 1);
    let captured = &requests[0];
    assert_eq!(
        captured.path,
        "/v1beta/models/gemini-4-argon:generateContent"
    );
    assert_eq!(captured.header("x-goog-api-key"), Some("google-key"));
    assert_eq!(
        captured.body["generationConfig"],
        json!({"thinkingConfig":{"thinkingLevel":"high"},"maxOutputTokens":2048})
    );
}

#[tokio::test]
async fn client_maps_sse_error_frame_to_normalized_error() {
    let sse = "event: error\ndata: {\"type\":\"error\",\"error\":{\"type\":\"overloaded_error\",\"message\":\"Overloaded now\"}}\n\n";
    let (base, handle) = mock_server(vec![sse_response(vec![sse.to_string()], false)]).await;
    let client = ProviderClient::new(
        ApiType::AnthropicMessages,
        "claude-test",
        format!("{base}/v1"),
        base_config(ApiType::AnthropicMessages),
    )
    .with_api_key("client-secret")
    .with_options(ModelOptions {
        reasoning_level: Some("high".into()),
        max_output_tokens: Some(1024),
    });
    let request = ChatRequest::new("claude-test", vec![ModelInputMessage::user("Hi")]);
    let stream = client.stream(&request).await.unwrap();
    let error: LlmError = stream.collect_events().await.unwrap_err();
    assert!(error.message.contains("Overloaded now"));
    assert!(error.is_retryable());
    let requests = finish_server(handle).await;
    assert_eq!(requests.len(), 1);
}

#[tokio::test]
async fn client_reports_stream_idle_timeout_with_metadata() {
    let (base, handle) = mock_server(vec![MockResponse::Stall { delay_ms: 400 }]).await;
    let client = ProviderClient::new(
        ApiType::OpenAiChatCompletions,
        "gpt-test",
        format!("{base}/v1"),
        base_config(ApiType::OpenAiChatCompletions),
    )
    .with_api_key("chat-key")
    .with_options(ModelOptions {
        reasoning_level: Some("low".into()),
        max_output_tokens: Some(64),
    })
    .with_stream_idle_timeout_ms(80);
    let request = ChatRequest::new("gpt-test", vec![ModelInputMessage::user("hello")]);
    let stream = client.stream(&request).await.unwrap();
    let error = stream.collect_events().await.unwrap_err();
    assert_eq!(error.reason, ModelFailureReason::StreamIdleTimeout);
    assert_eq!(error.idle_ms, Some(80));
    assert_eq!(error.timeout_ms, Some(80));
    assert!(error.is_retryable());
    handle.abort();
}

#[tokio::test]
async fn client_streams_openai_responses_encrypted_reasoning_over_http() {
    let frames = [
        json!({"type":"response.created","response":{"id":"resp_1"}}),
        json!({"type":"response.output_item.added","output_index":0,"item":{"type":"message","id":"msg_1"}}),
        json!({"type":"response.output_text.delta","item_id":"msg_1","delta":"done"}),
        json!({"type":"response.output_item.done","output_index":0,"item":{"type":"message","id":"msg_1"}}),
        json!({"type":"response.completed","response":{"status":"completed","usage":{"input_tokens":3,"output_tokens":1,"total_tokens":4}}}),
    ];
    let sse_body = frames
        .iter()
        .map(|frame| format!("data: {frame}\n\n"))
        .collect::<Vec<_>>();
    let (base, handle) = mock_server(vec![sse_response(sse_body, true)]).await;
    let client = ProviderClient::new(
        ApiType::OpenAiResponses,
        "gpt-5.4",
        format!("{base}/v1"),
        base_config(ApiType::OpenAiResponses),
    )
    .with_api_key("responses-key")
    .with_options(ModelOptions {
        reasoning_level: Some("high".into()),
        max_output_tokens: Some(1000),
    });
    let mut assistant = ModelInputMessage::assistant("");
    assistant.content =
        witcode_provider::MessageContent::Blocks(vec![witcode_provider::ContentBlock::Reasoning {
            text: "summary".into(),
            provider_options: Some(json!({
                "openai": {"itemId": "rs_1", "reasoningEncryptedContent": "ENC"}
            })),
            block_index: Some(0),
        }]);
    assistant.tool_calls = Some(vec![witcode_provider::ModelToolCall {
        block_index: Some(1),
        ..witcode_provider::ModelToolCall::new("call_1", "Read", json!({"path": "a"}))
    }]);
    assistant.provider_id = Some("fixture".into());
    assistant.model_id = Some("gpt-5.4".into());
    let request = ChatRequest::new(
        "gpt-5.4",
        vec![
            ModelInputMessage::user("go"),
            assistant,
            ModelInputMessage::tool("ok", "call_1", "Read"),
        ],
    );
    let stream = client.stream(&request).await.unwrap();
    let events = stream.collect_events().await.unwrap();
    let text: String = events
        .iter()
        .filter_map(|event| match event {
            StreamEvent::TextDelta { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(text, "done");
    match events.last().unwrap() {
        StreamEvent::Finish {
            finish_reason,
            usage,
            ..
        } => {
            assert_eq!(finish_reason, "stop");
            assert_eq!(usage.total_tokens, Some(4));
        }
        other => panic!("unexpected {other:?}"),
    }
    let requests = finish_server(handle).await;
    assert_eq!(requests.len(), 1);
    let captured = &requests[0];
    assert_eq!(captured.path, "/v1/responses");
    assert_eq!(
        captured.header("authorization"),
        Some("Bearer responses-key")
    );
    assert_eq!(captured.body["store"], false);
    assert_eq!(
        captured.body["include"],
        json!(["reasoning.encrypted_content"])
    );
    let replay = captured.body["input"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["type"] == "reasoning")
        .unwrap();
    assert_eq!(replay["id"], "rs_1");
    assert_eq!(replay["encrypted_content"], "ENC");
}

fn minimal_anthropic_sse() -> Vec<String> {
    [
        "data: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":1,\"output_tokens\":0}}}\n\n",
        "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
        "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"ok\"}}\n\n",
        "data: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
        "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":1}}\n\n",
        "data: {\"type\":\"message_stop\"}\n\n",
    ]
    .into_iter()
    .map(str::to_string)
    .collect()
}

#[tokio::test]
async fn client_max_output_tokens_precedence_over_client_defaults_and_request_options() {
    let (base, handle) = mock_server(vec![
        sse_response(minimal_anthropic_sse(), false),
        sse_response(minimal_anthropic_sse(), false),
        sse_response(minimal_anthropic_sse(), false),
    ])
    .await;
    let client = ProviderClient::new(
        ApiType::AnthropicMessages,
        "claude-test",
        format!("{base}/v1"),
        base_config(ApiType::AnthropicMessages),
    )
    .with_api_key("client-secret")
    .with_options(ModelOptions {
        reasoning_level: Some("high".into()),
        max_output_tokens: Some(1024),
    });

    // Explicit ChatRequest.max_output_tokens wins over request.options and client default.
    let mut explicit = ChatRequest::new("claude-test", vec![ModelInputMessage::user("Hi")]);
    explicit.max_output_tokens = Some(256);
    explicit.options = ModelOptions {
        reasoning_level: None,
        max_output_tokens: Some(2048),
    };
    let stream = client.stream(&explicit).await.unwrap();
    stream.collect_events().await.unwrap();

    // request.options.max_output_tokens wins over client default.
    let mut option_override = ChatRequest::new("claude-test", vec![ModelInputMessage::user("Hi")]);
    option_override.options = ModelOptions {
        reasoning_level: None,
        max_output_tokens: Some(512),
    };
    let stream = client.stream(&option_override).await.unwrap();
    stream.collect_events().await.unwrap();

    // Client default is used when neither request field is present.
    let default_request = ChatRequest::new("claude-test", vec![ModelInputMessage::user("Hi")]);
    let stream = client.stream(&default_request).await.unwrap();
    stream.collect_events().await.unwrap();

    let requests = finish_server(handle).await;
    assert_eq!(requests.len(), 3);
    assert_eq!(requests[0].body["max_tokens"], 256);
    assert_eq!(requests[1].body["max_tokens"], 512);
    assert_eq!(requests[2].body["max_tokens"], 1024);
}

#[tokio::test]
async fn client_max_output_tokens_invalid_values_return_invalid_request() {
    let client = ProviderClient::new(
        ApiType::AnthropicMessages,
        "claude-test",
        "http://127.0.0.1:1/v1",
        base_config(ApiType::AnthropicMessages),
    )
    .with_api_key("client-secret")
    .with_options(ModelOptions {
        reasoning_level: Some("high".into()),
        max_output_tokens: Some(1024),
    });

    let mut zero = ChatRequest::new("claude-test", vec![ModelInputMessage::user("Hi")]);
    zero.max_output_tokens = Some(0);
    let error = client.stream(&zero).await.unwrap_err();
    assert_eq!(error.code.as_str(), "invalid_model_request");
    assert!(
        error.message.contains("maxOutputTokens 0"),
        "unexpected error: {}",
        error.message
    );

    let mut too_large = ChatRequest::new("claude-test", vec![ModelInputMessage::user("Hi")]);
    too_large.max_output_tokens = Some(5000);
    let error = client.stream(&too_large).await.unwrap_err();
    assert_eq!(error.code.as_str(), "invalid_model_request");
    assert!(
        error.message.contains("maxOutputTokens 5000") && error.message.contains("4096"),
        "unexpected error: {}",
        error.message
    );
}

// ---------------------------------------------------------------------------
// Provider runtime headers / account credential injection
// ---------------------------------------------------------------------------

struct RecordingResolver {
    outcome: ProviderRuntimeHeadersOutcome,
    captured: Mutex<Option<ProviderRuntimeHeadersRequest>>,
}

impl RecordingResolver {
    fn new(outcome: ProviderRuntimeHeadersOutcome) -> Self {
        Self {
            outcome,
            captured: Mutex::new(None),
        }
    }

    fn captured(&self) -> ProviderRuntimeHeadersRequest {
        self.captured
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
            .expect("resolver should have been called")
    }
}

impl ProviderRuntimeHeadersResolver for RecordingResolver {
    fn resolve<'a>(
        &'a self,
        request: &'a ProviderRuntimeHeadersRequest,
    ) -> RuntimeHeadersFuture<'a, Result<ProviderRuntimeHeadersOutcome, LlmError>> {
        *self
            .captured
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(request.clone());
        let outcome = self.outcome.clone();
        Box::pin(async move { Ok(outcome) })
    }
}

fn anthropic_sse_body() -> Vec<String> {
    [
        "data: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":2,\"output_tokens\":0}}}\n\n",
        "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
        "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"ok\"}}\n\n",
        "data: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
        "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":1}}\n\n",
        "data: {\"type\":\"message_stop\"}\n\n",
    ]
    .into_iter()
    .map(str::to_string)
    .collect()
}

fn account_client(
    base_url: &str,
    resolver: Arc<dyn ProviderRuntimeHeadersResolver>,
) -> ProviderClient {
    ProviderClient::new(
        ApiType::AnthropicMessages,
        "glm-test",
        format!("{base_url}/v1"),
        base_config(ApiType::AnthropicMessages),
    )
    .with_provider_id("account:zai-individual-coding-plan")
    .with_session_id("session-1")
    .with_turn_id("turn-1")
    .with_workspace("/work/project", "/work/project")
    .with_options(ModelOptions {
        reasoning_level: Some("high".to_string()),
        max_output_tokens: Some(1024),
    })
    .with_account_access(RuntimeAccountAccess::new(
        ZhipuAccountType::Zai,
        ZhipuAccountMode::IndividualCodingPlan,
        true,
    ))
    .with_runtime_headers_resolver(resolver)
    .with_stream_idle_timeout_ms(2_000)
}

#[tokio::test]
async fn client_applies_resolved_runtime_headers_and_oauth_access_token() {
    let (base, handle) = mock_server(vec![sse_response(anthropic_sse_body(), false)]).await;
    let resolver = Arc::new(RecordingResolver::new(
        ProviderRuntimeHeadersOutcome::Applied(ResolvedProviderRuntimeHeaders {
            api_key: Some("oauth-access-token".to_string()),
            api_key_id: None,
            account_scope: Some("a".repeat(64)),
            headers: BTreeMap::from([("x-request-verification".to_string(), "proof".to_string())]),
        }),
    ));
    let client = account_client(&base, resolver.clone());
    let request = ChatRequest::new("glm-test", vec![ModelInputMessage::user("Hi")]);

    let events = client
        .stream(&request)
        .await
        .expect("resolved request should stream")
        .collect_events()
        .await
        .expect("stream events");
    assert!(matches!(events.last(), Some(StreamEvent::Finish { .. })));

    let captured = resolver.captured();
    assert_eq!(captured.session_id, "session-1");
    assert_eq!(captured.turn_id.as_deref(), Some("turn-1"));
    assert_eq!(captured.workspace_path, "/work/project");
    assert_eq!(captured.workspace_key, "/work/project");
    assert_eq!(captured.provider_id, "account:zai-individual-coding-plan");
    assert_eq!(captured.reason.as_str(), "model-request");
    assert_eq!(
        captured.model_selection.provider_id,
        "account:zai-individual-coding-plan"
    );
    let access = captured.account_access.expect("account access");
    assert_eq!(access.account_type, ZhipuAccountType::Zai);
    assert_eq!(access.mode, ZhipuAccountMode::IndividualCodingPlan);
    assert!(access.entitled);

    let requests = finish_server(handle).await;
    assert_eq!(requests.len(), 1);
    let wire = &requests[0];
    assert_eq!(wire.header("x-api-key"), Some("oauth-access-token"));
    assert_eq!(
        wire.header("authorization"),
        Some("Bearer oauth-access-token")
    );
    assert_eq!(wire.header("x-request-verification"), Some("proof"));
}

#[tokio::test]
async fn client_fails_closed_without_sending_when_headers_not_applied() {
    let (base, handle) = mock_server(Vec::new()).await;
    let resolver = Arc::new(RecordingResolver::new(
        ProviderRuntimeHeadersOutcome::not_applied("Provider request auth is missing"),
    ));
    let client = account_client(&base, resolver);
    let request = ChatRequest::new("glm-test", vec![ModelInputMessage::user("Hi")]);

    let error = client
        .stream(&request)
        .await
        .expect_err("not-applied headers must abort the attempt");
    assert_eq!(error.code.as_str(), "model_request_auth_missing");
    assert_eq!(error.message, "Provider request auth is missing");
    assert_eq!(error.reason.as_str(), "auth_failed");
    assert!(!error.is_retryable());
    // No scripted response was consumed: the request never reached the wire.
    assert!(finish_server(handle).await.is_empty());
}

#[tokio::test]
async fn client_fails_closed_when_applied_material_is_empty() {
    let (base, handle) = mock_server(Vec::new()).await;
    let resolver = Arc::new(RecordingResolver::new(
        ProviderRuntimeHeadersOutcome::Applied(ResolvedProviderRuntimeHeaders::default()),
    ));
    let client = account_client(&base, resolver);
    let request = ChatRequest::new("glm-test", vec![ModelInputMessage::user("Hi")]);

    let error = client
        .stream(&request)
        .await
        .expect_err("empty applied material must abort the attempt");
    assert_eq!(error.code.as_str(), "model_request_auth_missing");
    assert_eq!(error.message, "Provider request auth is missing.");
    assert!(finish_server(handle).await.is_empty());
}

#[tokio::test]
async fn client_max_output_tokens_maps_to_every_protocol_request_field() {
    for api_type in [
        ApiType::AnthropicMessages,
        ApiType::OpenAiChatCompletions,
        ApiType::OpenAiResponses,
        ApiType::GoogleGenerativeAi,
        ApiType::GoogleInteractions,
    ] {
        let response_body = match api_type {
            ApiType::AnthropicMessages => json!({
                "content": [{"type": "text", "text": "ok"}],
                "stop_reason": "end_turn",
                "usage": {"input_tokens": 1, "output_tokens": 1}
            }),
            ApiType::OpenAiChatCompletions => json!({
                "choices": [{
                    "message": {"role": "assistant", "content": "ok"},
                    "finish_reason": "stop"
                }],
                "usage": {"prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2}
            }),
            ApiType::OpenAiResponses => json!({
                "status": "completed",
                "output": [{"type": "message", "content": [{"type": "output_text", "text": "ok"}]}],
                "usage": {"input_tokens": 1, "output_tokens": 1, "total_tokens": 2}
            }),
            ApiType::GoogleGenerativeAi => json!({
                "candidates": [{
                    "content": {"parts": [{"text": "ok"}]},
                    "finishReason": "STOP"
                }],
                "usageMetadata": {"promptTokenCount": 1, "candidatesTokenCount": 1}
            }),
            ApiType::GoogleInteractions => json!({
                "status": "completed",
                "steps": [{"type": "model_output", "content": [{"type": "text", "text": "ok"}]}]
            }),
        };
        let (base, handle) = mock_server(vec![json_response(200, response_body)]).await;
        let client = ProviderClient::new(
            api_type,
            "test-model",
            format!("{base}/v1"),
            base_config(api_type),
        )
        .with_api_key("client-secret")
        .with_options(ModelOptions {
            reasoning_level: Some("high".into()),
            max_output_tokens: Some(1024),
        });
        let mut request = ChatRequest::new("test-model", vec![ModelInputMessage::user("Hi")]);
        request.max_output_tokens = Some(256);
        request.options = ModelOptions {
            reasoning_level: Some("low".into()),
            max_output_tokens: Some(2048),
        };
        let response = client.complete(&request).await.unwrap();
        assert_eq!(response.text, "ok", "protocol {api_type:?}");
        let requests = finish_server(handle).await;
        assert_eq!(requests.len(), 1, "protocol {api_type:?}");
        let body = &requests[0].body;
        match api_type {
            ApiType::AnthropicMessages => {
                assert_eq!(body["max_tokens"], 256, "anthropic max_tokens");
            }
            ApiType::OpenAiChatCompletions => {
                assert_eq!(body["max_tokens"], 256, "openai chat max_tokens");
            }
            ApiType::OpenAiResponses => {
                assert_eq!(
                    body["max_output_tokens"], 256,
                    "openai responses max_output_tokens"
                );
            }
            ApiType::GoogleGenerativeAi => {
                assert_eq!(
                    body["generationConfig"]["maxOutputTokens"], 256,
                    "google generateContent maxOutputTokens"
                );
            }
            ApiType::GoogleInteractions => {
                assert_eq!(
                    body["generation_config"]["max_output_tokens"], 256,
                    "google interactions max_output_tokens"
                );
            }
        }
    }
}
