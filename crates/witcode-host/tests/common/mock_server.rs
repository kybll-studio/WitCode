#![allow(dead_code)]

//! Local in-process HTTP/SSE mock server used by provider and agent tests.
//!
//! No external network access: the server binds `127.0.0.1:0` and serves a
//! scripted list of responses in order while capturing every HTTP request.

use std::collections::BTreeMap;
use std::time::Duration;

use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinHandle;

/// A request captured by the mock server.
#[derive(Debug, Clone)]
pub struct CapturedRequest {
    pub method: String,
    pub path: String,
    pub headers: BTreeMap<String, String>,
    pub body: Value,
}

impl CapturedRequest {
    /// Case-insensitive header lookup.
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .get(&name.to_ascii_lowercase())
            .map(String::as_str)
    }
}

/// One SSE payload chunk and the optional delay before sending it.
#[derive(Debug, Clone)]
pub struct SseChunk {
    pub text: String,
    pub delay_before_ms: u64,
}

impl SseChunk {
    pub fn now(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            delay_before_ms: 0,
        }
    }

    pub fn delayed(text: impl Into<String>, delay_before_ms: u64) -> Self {
        Self {
            text: text.into(),
            delay_before_ms,
        }
    }
}

/// Scripted response served by [`MockServer`].
#[derive(Debug, Clone)]
pub enum MockResponse {
    Json { status: u16, body: Value },
    Sse { chunks: Vec<SseChunk> },
}

/// Build a JSON response with the given HTTP status.
pub fn json_response(status: u16, body: Value) -> MockResponse {
    MockResponse::Json { status, body }
}

/// Build an SSE response that flushes all chunks immediately.
pub fn sse_response(chunks: Vec<String>) -> MockResponse {
    MockResponse::Sse {
        chunks: chunks.into_iter().map(SseChunk::now).collect(),
    }
}

/// Build an SSE response with explicit per-chunk delays.
pub fn delayed_sse_response(chunks: Vec<SseChunk>) -> MockResponse {
    MockResponse::Sse { chunks }
}

/// A running mock HTTP server. Dropping it aborts the accept loop.
pub struct MockServer {
    pub base_url: String,
    handle: Option<JoinHandle<Vec<CapturedRequest>>>,
}

impl MockServer {
    /// Bind a local port and start serving the scripted responses.
    pub async fn spawn(responses: Vec<MockResponse>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind mock provider server");
        let address = listener.local_addr().expect("mock server address");
        let handle = tokio::spawn(async move {
            let mut captured = Vec::new();
            for response in responses {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                let request = read_http_request(&mut socket).await;
                captured.push(request);
                write_response(&mut socket, response).await;
            }
            captured
        });
        Self {
            base_url: format!("http://{address}"),
            handle: Some(handle),
        }
    }

    /// Wait for the scripted responses to be consumed and return captured requests.
    pub async fn finish(mut self) -> Vec<CapturedRequest> {
        let handle = self.handle.take().expect("mock server handle");
        tokio::time::timeout(Duration::from_secs(5), handle)
            .await
            .expect("mock server did not finish in time")
            .expect("mock server task panicked")
    }

    /// Abort the server without waiting for remaining responses.
    pub fn abort(mut self) {
        if let Some(handle) = self.handle.take() {
            handle.abort();
        }
    }
}

impl Drop for MockServer {
    fn drop(&mut self) {
        if let Some(handle) = self.handle.take() {
            handle.abort();
        }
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
                match socket.read(&mut temp).await {
                    Ok(0) | Err(_) => break,
                    Ok(read) => buffer.extend_from_slice(&temp[..read]),
                }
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
        match socket.read(&mut temp).await {
            Ok(0) | Err(_) => break,
            Ok(read) => buffer.extend_from_slice(&temp[..read]),
        }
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

async fn write_response(socket: &mut TcpStream, response: MockResponse) {
    match response {
        MockResponse::Json { status, body } => {
            let body = body.to_string();
            let reason = match status {
                200 => "OK",
                400 => "Bad Request",
                401 => "Unauthorized",
                404 => "Not Found",
                429 => "Too Many Requests",
                500 => "Internal Server Error",
                529 => "Overloaded",
                _ => "ERR",
            };
            let head = format!(
                "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = socket.write_all(head.as_bytes()).await;
            let _ = socket.write_all(body.as_bytes()).await;
            let _ = socket.flush().await;
            let _ = socket.shutdown().await;
        }
        MockResponse::Sse { chunks } => {
            let head = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-cache\r\nConnection: close\r\n\r\n";
            if socket.write_all(head.as_bytes()).await.is_err() {
                return;
            }
            if socket.flush().await.is_err() {
                return;
            }
            for chunk in chunks {
                if chunk.delay_before_ms > 0 {
                    tokio::time::sleep(Duration::from_millis(chunk.delay_before_ms)).await;
                }
                if socket.write_all(chunk.text.as_bytes()).await.is_err() {
                    return;
                }
                if socket.flush().await.is_err() {
                    return;
                }
            }
            let _ = socket.shutdown().await;
        }
    }
}

fn sse_data(value: Value) -> String {
    format!("data: {value}\n\n")
}

fn split_json_chunks(input: &Value) -> Vec<String> {
    let compact = input.to_string();
    let chars: Vec<char> = compact.chars().collect();
    let chunk_size = 12usize;
    chars
        .chunks(chunk_size)
        .map(|chunk| chunk.iter().collect())
        .collect()
}

/// Scripted Anthropic `tool_use` content block.
#[derive(Debug, Clone)]
pub struct AnthropicToolUse {
    pub id: String,
    pub name: String,
    pub input: Value,
}

impl AnthropicToolUse {
    pub fn new(id: impl Into<String>, name: impl Into<String>, input: Value) -> Self {
        Self {
            id: id.into(),
            name: name.into(),
            input,
        }
    }
}

/// Scripted OpenAI chat `tool_calls` entry.
#[derive(Debug, Clone)]
pub struct OpenAiToolCall {
    pub id: String,
    pub name: String,
    pub input: Value,
}

impl OpenAiToolCall {
    pub fn new(id: impl Into<String>, name: impl Into<String>, input: Value) -> Self {
        Self {
            id: id.into(),
            name: name.into(),
            input,
        }
    }
}

/// Anthropic Messages SSE stream containing text deltas only.
pub fn anthropic_text_sse(
    text_deltas: &[&str],
    input_tokens: u64,
    output_tokens: u64,
) -> Vec<String> {
    anthropic_tool_use_sse(text_deltas, &[], input_tokens, output_tokens)
}

/// Anthropic Messages SSE stream with optional text and `tool_use` blocks.
pub fn anthropic_tool_use_sse(
    text_deltas: &[&str],
    tool_uses: &[AnthropicToolUse],
    input_tokens: u64,
    output_tokens: u64,
) -> Vec<String> {
    let mut chunks = Vec::new();
    chunks.push(sse_data(json!({
        "type": "message_start",
        "message": { "usage": { "input_tokens": input_tokens, "output_tokens": 0 } }
    })));
    let mut next_index = 0u32;
    if !text_deltas.is_empty() {
        let index = next_index;
        next_index += 1;
        chunks.push(sse_data(json!({
            "type": "content_block_start",
            "index": index,
            "content_block": { "type": "text", "text": "" }
        })));
        for delta in text_deltas {
            chunks.push(sse_data(json!({
                "type": "content_block_delta",
                "index": index,
                "delta": { "type": "text_delta", "text": delta }
            })));
        }
        chunks.push(sse_data(json!({
            "type": "content_block_stop",
            "index": index
        })));
    }
    for tool_use in tool_uses {
        let index = next_index;
        next_index += 1;
        chunks.push(sse_data(json!({
            "type": "content_block_start",
            "index": index,
            "content_block": {
                "type": "tool_use",
                "id": tool_use.id,
                "name": tool_use.name,
                "input": {}
            }
        })));
        for part in split_json_chunks(&tool_use.input) {
            chunks.push(sse_data(json!({
                "type": "content_block_delta",
                "index": index,
                "delta": { "type": "input_json_delta", "partial_json": part }
            })));
        }
        chunks.push(sse_data(json!({
            "type": "content_block_stop",
            "index": index
        })));
    }
    let stop_reason = if tool_uses.is_empty() {
        "end_turn"
    } else {
        "tool_use"
    };
    chunks.push(sse_data(json!({
        "type": "message_delta",
        "delta": { "stop_reason": stop_reason },
        "usage": { "output_tokens": output_tokens }
    })));
    chunks.push(sse_data(json!({ "type": "message_stop" })));
    chunks
}

/// OpenAI Chat Completions SSE stream with optional text and tool calls.
pub fn openai_chat_sse(
    text_deltas: &[&str],
    tool_calls: &[OpenAiToolCall],
    prompt_tokens: u64,
    completion_tokens: u64,
) -> Vec<String> {
    let mut chunks = Vec::new();
    for delta in text_deltas {
        chunks.push(sse_data(json!({
            "choices": [{
                "index": 0,
                "delta": { "content": delta },
                "finish_reason": null
            }]
        })));
    }
    for (index, tool_call) in tool_calls.iter().enumerate() {
        let parts = split_json_chunks(&tool_call.input);
        let (first, rest) = parts
            .split_first()
            .expect("tool input serializes to at least one char");
        chunks.push(sse_data(json!({
            "choices": [{
                "index": 0,
                "delta": {
                    "tool_calls": [{
                        "index": index,
                        "id": tool_call.id,
                        "type": "function",
                        "function": { "name": tool_call.name, "arguments": first }
                    }]
                },
                "finish_reason": null
            }]
        })));
        for part in rest {
            chunks.push(sse_data(json!({
                "choices": [{
                    "index": 0,
                    "delta": {
                        "tool_calls": [{
                            "index": index,
                            "function": { "arguments": part }
                        }]
                    },
                    "finish_reason": null
                }]
            })));
        }
    }
    let finish_reason = if tool_calls.is_empty() {
        "stop"
    } else {
        "tool_calls"
    };
    chunks.push(sse_data(json!({
        "choices": [{
            "index": 0,
            "delta": {},
            "finish_reason": finish_reason
        }]
    })));
    chunks.push(sse_data(json!({
        "choices": [],
        "usage": {
            "prompt_tokens": prompt_tokens,
            "completion_tokens": completion_tokens,
            "total_tokens": prompt_tokens + completion_tokens
        }
    })));
    chunks.push("data: [DONE]\n\n".to_string());
    chunks
}
