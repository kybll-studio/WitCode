#![allow(dead_code)]

//! Local TCP mock server implementing Streamable HTTP MCP for integration tests.
//! Handles HTTP/1.1 requests with `Connection: close`, JSON responses, chunked SSE
//! responses, `mcp-session-id` validation, session expiry and DELETE session cleanup.

use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, HashSet};
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::oneshot;
use tokio::task::JoinHandle;

#[derive(Debug, Clone)]
pub struct MockHttpBehavior {
    pub protocol_version: String,
    pub sse_progress_tool: bool,
    pub expire_first_tool_call: bool,
    /// HTTP status used when `expire_first_tool_call` triggers (404 or 400).
    pub expire_status: u16,
    pub unauthorized: bool,
    pub require_session: bool,
}

impl Default for MockHttpBehavior {
    fn default() -> Self {
        Self {
            protocol_version: "2025-11-25".to_string(),
            sse_progress_tool: true,
            expire_first_tool_call: false,
            expire_status: 404,
            unauthorized: false,
            require_session: true,
        }
    }
}

#[derive(Debug, Clone)]
pub struct RecordedRequest {
    pub method: String,
    pub path: String,
    pub headers: BTreeMap<String, String>,
    pub body_text: String,
    pub body: Option<Value>,
}

#[derive(Debug)]
pub struct MockHttpState {
    pub behavior: MockHttpBehavior,
    pub requests: Vec<RecordedRequest>,
    pub session_counter: usize,
    pub active_session: Option<String>,
    pub deleted_sessions: Vec<String>,
    pub expire_triggered: bool,
    pub expired_sessions: HashSet<String>,
}

impl MockHttpState {
    pub fn requests_for(&self, method: &str, rpc_method: &str) -> Vec<&RecordedRequest> {
        self.requests
            .iter()
            .filter(|request| {
                request.method == method
                    && request
                        .body
                        .as_ref()
                        .and_then(|body| body.get("method"))
                        .and_then(Value::as_str)
                        == Some(rpc_method)
            })
            .collect()
    }
}

pub struct MockHttpServer {
    pub addr: SocketAddr,
    pub state: Arc<Mutex<MockHttpState>>,
    shutdown: Option<oneshot::Sender<()>>,
    task: JoinHandle<()>,
}

impl MockHttpServer {
    pub async fn start(behavior: MockHttpBehavior) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let state = Arc::new(Mutex::new(MockHttpState {
            behavior,
            requests: Vec::new(),
            session_counter: 0,
            active_session: None,
            deleted_sessions: Vec::new(),
            expire_triggered: false,
            expired_sessions: HashSet::new(),
        }));
        let (shutdown_tx, mut shutdown_rx) = oneshot::channel::<()>();
        let state_clone = state.clone();
        let task = tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = &mut shutdown_rx => break,
                    accepted = listener.accept() => {
                        let Ok((mut stream, _)) = accepted else { break; };
                        let state = state_clone.clone();
                        tokio::spawn(async move {
                            if let Some(request) = read_request(&mut stream).await {
                                handle_request(&mut stream, request, state).await;
                            }
                        });
                    }
                }
            }
        });
        Self {
            addr,
            state,
            shutdown: Some(shutdown_tx),
            task,
        }
    }

    pub fn url(&self) -> String {
        format!("http://{}/mcp", self.addr)
    }
}

impl Drop for MockHttpServer {
    fn drop(&mut self) {
        if let Some(shutdown) = self.shutdown.take() {
            let _ = shutdown.send(());
        }
        self.task.abort();
    }
}

struct HttpRequest {
    method: String,
    path: String,
    headers: BTreeMap<String, String>,
    body: Vec<u8>,
}

async fn read_request(stream: &mut TcpStream) -> Option<HttpRequest> {
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        if let Some(header_end) = find_header_end(&buffer) {
            let header_text = String::from_utf8_lossy(&buffer[..header_end]).to_string();
            let mut lines = header_text.split("\r\n");
            let request_line = lines.next()?;
            let mut parts = request_line.split_whitespace();
            let method = parts.next()?.to_string();
            let path = parts.next()?.to_string();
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
                let read = stream.read(&mut chunk).await.ok()?;
                if read == 0 {
                    break;
                }
                buffer.extend_from_slice(&chunk[..read]);
            }
            let body_end = (body_start + content_length).min(buffer.len());
            let body = buffer[body_start..body_end].to_vec();
            return Some(HttpRequest {
                method,
                path,
                headers,
                body,
            });
        }
        let read = stream.read(&mut chunk).await.ok()?;
        if read == 0 {
            return None;
        }
        buffer.extend_from_slice(&chunk[..read]);
        if buffer.len() > 2 * 1024 * 1024 {
            return None;
        }
    }
}

fn find_header_end(buffer: &[u8]) -> Option<usize> {
    buffer.windows(4).position(|window| window == b"\r\n\r\n")
}

async fn handle_request(
    stream: &mut TcpStream,
    request: HttpRequest,
    state: Arc<Mutex<MockHttpState>>,
) {
    let body_json: Option<Value> = serde_json::from_slice(&request.body).ok();
    {
        let mut guard = state.lock().unwrap();
        guard.requests.push(RecordedRequest {
            method: request.method.clone(),
            path: request.path.clone(),
            headers: request.headers.clone(),
            body_text: String::from_utf8_lossy(&request.body).to_string(),
            body: body_json.clone(),
        });
    }
    if request.method == "DELETE" {
        let session_id = request.headers.get("mcp-session-id").cloned();
        {
            let mut guard = state.lock().unwrap();
            if let Some(session_id) = session_id.clone() {
                guard.deleted_sessions.push(session_id.clone());
                if guard.active_session.as_deref() == Some(session_id.as_str()) {
                    guard.active_session = None;
                }
            }
        }
        let _ = write_response(stream, 204, "No Content", &[], &[]).await;
        return;
    }
    if request.method != "POST" {
        let _ = write_response(
            stream,
            405,
            "Method Not Allowed",
            &[],
            b"method not allowed",
        )
        .await;
        return;
    }

    let unauthorized = state.lock().unwrap().behavior.unauthorized;
    if unauthorized {
        let _ = write_response(
            stream,
            401,
            "Unauthorized",
            &[
                ("Content-Type".to_string(), "application/json".to_string()),
                ("WWW-Authenticate".to_string(), "Bearer".to_string()),
            ],
            br#"{"error":"unauthorized"}"#,
        )
        .await;
        return;
    }

    let Some(body) = body_json else {
        let _ = write_response(stream, 400, "Bad Request", &[], b"invalid json").await;
        return;
    };
    let rpc_method = body
        .get("method")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let rpc_id = body.get("id").cloned();

    if rpc_method == "initialize" {
        let (session_id, protocol_version) = {
            let mut guard = state.lock().unwrap();
            guard.session_counter += 1;
            let session_id = format!("session-{}", guard.session_counter);
            guard.active_session = Some(session_id.clone());
            guard.expired_sessions.clear();
            let protocol_version = guard.behavior.protocol_version.clone();
            (session_id, protocol_version)
        };
        let response = json!({
            "jsonrpc": "2.0",
            "id": rpc_id.unwrap_or(Value::Null),
            "result": {
                "protocolVersion": protocol_version,
                "capabilities": {
                    "tools": {"listChanged": true},
                    "resources": {"subscribe": true, "listChanged": true},
                    "prompts": {"listChanged": true},
                    "logging": {}
                },
                "serverInfo": {"name": "mock-http-mcp", "version": "1.0.0"},
                "instructions": "Mock HTTP MCP server"
            }
        });
        let headers = vec![
            ("Content-Type".to_string(), "application/json".to_string()),
            ("Mcp-Session-Id".to_string(), session_id),
        ];
        let _ = write_response(
            stream,
            200,
            "OK",
            &headers,
            &serde_json::to_vec(&response).unwrap(),
        )
        .await;
        return;
    }

    // Session validation for non-initialize messages.
    let validation_error = {
        let guard = state.lock().unwrap();
        let header_session = request.headers.get("mcp-session-id").cloned();
        if !guard.behavior.require_session {
            None
        } else if let Some(active) = guard.active_session.clone() {
            if header_session.as_deref() != Some(active.as_str())
                || guard.expired_sessions.contains(&active)
            {
                Some((404u16, "Session not found"))
            } else {
                None
            }
        } else if header_session.is_some() {
            Some((404u16, "Session not found"))
        } else if rpc_method == "notifications/initialized" {
            Some((400u16, "Server not initialized"))
        } else {
            Some((400u16, "Mcp-Session-Id header is required"))
        }
    };
    if let Some((status, body_text)) = validation_error {
        let reason = if status == 404 {
            "Not Found"
        } else {
            "Bad Request"
        };
        let _ = write_response(stream, status, reason, &[], body_text.as_bytes()).await;
        return;
    }

    let Some(id) = rpc_id else {
        // Notification accepted.
        let _ = write_response(stream, 202, "Accepted", &[], &[]).await;
        return;
    };

    match rpc_method.as_str() {
        "ping" => {
            let response = json!({"jsonrpc": "2.0", "id": id, "result": {}});
            let _ = write_json(stream, &response).await;
        }
        "tools/list" => {
            let response = json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": {
                    "tools": [
                        {
                            "name": "echo",
                            "description": "HTTP echo",
                            "inputSchema": {"type": "object", "properties": {"text": {"type": "string"}}}
                        },
                        {
                            "name": "progress",
                            "description": "HTTP SSE progress tool",
                            "inputSchema": {"type": "object", "properties": {"text": {"type": "string"}}},
                            "_meta": {"ui": {"resourceUri": "ui://http/widget.html", "visibility": ["model"]}}
                        },
                        {
                            "name": "fail",
                            "description": "HTTP isError tool",
                            "inputSchema": {"type": "object"}
                        }
                    ]
                }
            });
            let _ = write_json(stream, &response).await;
        }
        "resources/list" => {
            let response = json!({"jsonrpc": "2.0", "id": id, "result": {"resources": []}});
            let _ = write_json(stream, &response).await;
        }
        "prompts/list" => {
            let response = json!({"jsonrpc": "2.0", "id": id, "result": {"prompts": []}});
            let _ = write_json(stream, &response).await;
        }
        "tools/call" => {
            let params = body.get("params").cloned().unwrap_or_else(|| json!({}));
            let name = params.get("name").and_then(Value::as_str).unwrap_or("");
            let arguments = params
                .get("arguments")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            let trigger_expire = {
                let mut guard = state.lock().unwrap();
                if guard.behavior.expire_first_tool_call && !guard.expire_triggered {
                    guard.expire_triggered = true;
                    if let Some(active) = guard.active_session.clone() {
                        guard.expired_sessions.insert(active);
                    }
                    Some(guard.behavior.expire_status)
                } else {
                    None
                }
            };
            if let Some(status) = trigger_expire {
                let body_text = if status == 400 {
                    "Server not initialized"
                } else {
                    "Session not found"
                };
                let reason = if status == 400 {
                    "Bad Request"
                } else {
                    "Not Found"
                };
                let _ = write_response(stream, status, reason, &[], body_text.as_bytes()).await;
                return;
            }
            match name {
                "echo" => {
                    let text = arguments
                        .get("text")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    let response = json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "content": [{"type": "text", "text": format!("http:{text}")}],
                            "structuredContent": {"echo": text},
                            "_meta": {"transport": "http"},
                            "passthrough": {"custom": true}
                        }
                    });
                    let _ = write_json(stream, &response).await;
                }
                "fail" => {
                    let response = json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "content": [{"type": "text", "text": "http failure"}],
                            "isError": true
                        }
                    });
                    let _ = write_json(stream, &response).await;
                }
                "progress" => {
                    let want_sse = {
                        let guard = state.lock().unwrap();
                        guard.behavior.sse_progress_tool
                    };
                    if want_sse {
                        let progress_token = params
                            .get("_meta")
                            .and_then(|meta| meta.get("progressToken"))
                            .cloned();
                        let _ = write_sse_progress(stream, id, progress_token).await;
                    } else {
                        let response = json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {
                                "content": [{"type": "text", "text": "progress json"}]
                            }
                        });
                        let _ = write_json(stream, &response).await;
                    }
                }
                other => {
                    let response = json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "error": {"code": -32602, "message": format!("Unknown tool: {other}")}
                    });
                    let _ = write_json(stream, &response).await;
                }
            }
        }
        other => {
            let response = json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": {"code": -32601, "message": format!("Method not found: {other}")}
            });
            let _ = write_json(stream, &response).await;
        }
    }
}

async fn write_response(
    stream: &mut TcpStream,
    status: u16,
    reason: &str,
    headers: &[(String, String)],
    body: &[u8],
) -> std::io::Result<()> {
    let mut head = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Length: {}\r\nConnection: close\r\n",
        body.len()
    );
    for (name, value) in headers {
        head.push_str(&format!("{name}: {value}\r\n"));
    }
    head.push_str("\r\n");
    stream.write_all(head.as_bytes()).await?;
    if !body.is_empty() {
        stream.write_all(body).await?;
    }
    stream.flush().await?;
    Ok(())
}

async fn write_json(stream: &mut TcpStream, value: &Value) -> std::io::Result<()> {
    let body = serde_json::to_vec(value).unwrap_or_default();
    write_response(
        stream,
        200,
        "OK",
        &[("Content-Type".to_string(), "application/json".to_string())],
        &body,
    )
    .await
}

async fn write_chunk(stream: &mut TcpStream, data: &str) -> std::io::Result<()> {
    let bytes = data.as_bytes();
    stream
        .write_all(format!("{:x}\r\n", bytes.len()).as_bytes())
        .await?;
    stream.write_all(bytes).await?;
    stream.write_all(b"\r\n").await?;
    stream.flush().await?;
    Ok(())
}

async fn write_sse_progress(
    stream: &mut TcpStream,
    id: Value,
    progress_token: Option<Value>,
) -> std::io::Result<()> {
    let head = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-cache\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n";
    stream.write_all(head.as_bytes()).await?;
    stream.flush().await?;
    write_chunk(stream, ": keep-alive\n\n").await?;
    if let Some(token) = progress_token {
        let progress_one = json!({
            "jsonrpc": "2.0",
            "method": "notifications/progress",
            "params": {
                "progressToken": token,
                "progress": 1,
                "total": 2,
                "message": "sse step 1"
            }
        });
        let event_one = format!(
            "event: message\nid: 1\ndata: {}\n\n",
            serde_json::to_string(&progress_one).unwrap()
        );
        write_chunk(stream, &event_one).await?;
        tokio::time::sleep(Duration::from_millis(60)).await;
        let progress_two = json!({
            "jsonrpc": "2.0",
            "method": "notifications/progress",
            "params": {
                "progressToken": token,
                "progress": 2,
                "total": 2,
                "message": "sse step 2"
            }
        });
        let event_two = format!(
            "event: message\nid: 2\ndata: {}\n\n",
            serde_json::to_string(&progress_two).unwrap()
        );
        write_chunk(stream, &event_two).await?;
        tokio::time::sleep(Duration::from_millis(40)).await;
    }
    let result = json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": {
            "content": [{"type": "text", "text": "sse done"}],
            "structuredContent": {"via": "sse"}
        }
    });
    // Multi-line SSE data to exercise SSE concatenation.
    let serialized = serde_json::to_string(&result).unwrap();
    let split_at = serialized
        .find(",\"result\"")
        .unwrap_or(serialized.len() / 2);
    let first = &serialized[..split_at + 1];
    let second = &serialized[split_at + 1..];
    let result_event = format!("event: message\ndata: {first}\ndata: {second}\n\n");
    write_chunk(stream, &result_event).await?;
    write_chunk(stream, "0\r\n\r\n").await?;
    Ok(())
}

// Helper used by tests that want to construct an argument map concisely.
pub fn json_args(value: Value) -> Map<String, Value> {
    value.as_object().cloned().unwrap_or_default()
}
