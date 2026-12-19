#![allow(dead_code)]

//! Minimal local Streamable HTTP MCP mock server for `witcode-mcp-runtime` tests.
//! Handles `initialize`, `tools/list`, `tools/call`, notifications (202), session header
//! validation and DELETE session cleanup; JSON responses with `Connection: close`.

use std::collections::{BTreeMap, HashSet};
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};

use serde_json::{json, Map, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::oneshot;
use tokio::task::JoinHandle;

#[derive(Debug, Clone)]
pub struct MockHttpBehavior {
    pub require_session: bool,
    pub unauthorized: bool,
}

impl Default for MockHttpBehavior {
    fn default() -> Self {
        Self {
            require_session: true,
            unauthorized: false,
        }
    }
}

#[derive(Debug, Clone)]
pub struct RecordedRequest {
    pub method: String,
    pub path: String,
    pub headers: BTreeMap<String, String>,
    pub body_text: String,
    pub rpc_method: Option<String>,
}

#[derive(Debug)]
pub struct MockHttpState {
    pub behavior: MockHttpBehavior,
    pub requests: Vec<RecordedRequest>,
    pub active_sessions: HashSet<String>,
    pub deleted_sessions: Vec<String>,
    pub session_counter: usize,
}

impl MockHttpState {
    pub fn requests_for(&self, rpc_method: &str) -> Vec<&RecordedRequest> {
        self.requests
            .iter()
            .filter(|request| request.rpc_method.as_deref() == Some(rpc_method))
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
            active_sessions: HashSet::new(),
            deleted_sessions: Vec::new(),
            session_counter: 0,
        }));
        let (shutdown_tx, mut shutdown_rx) = oneshot::channel::<()>();
        let state_clone = Arc::clone(&state);
        let task = tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = &mut shutdown_rx => break,
                    accepted = listener.accept() => {
                        let Ok((mut stream, _)) = accepted else { break; };
                        let state = Arc::clone(&state_clone);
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

    pub fn deleted_sessions(&self) -> Vec<String> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .deleted_sessions
            .clone()
    }

    pub fn request_count(&self, rpc_method: &str) -> usize {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .requests_for(rpc_method)
            .len()
    }

    pub fn requests(&self) -> Vec<RecordedRequest> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .requests
            .clone()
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

fn find_header_end(buffer: &[u8]) -> Option<usize> {
    buffer.windows(4).position(|window| window == b"\r\n\r\n")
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

async fn write_response(
    stream: &mut TcpStream,
    status: u16,
    reason: &str,
    headers: &[(&str, String)],
    body: &[u8],
) {
    let mut response = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Length: {}\r\nConnection: close\r\n",
        body.len()
    );
    for (name, value) in headers {
        response.push_str(name);
        response.push_str(": ");
        response.push_str(value);
        response.push_str("\r\n");
    }
    response.push_str("\r\n");
    let _ = stream.write_all(response.as_bytes()).await;
    if !body.is_empty() {
        let _ = stream.write_all(body).await;
    }
    let _ = stream.flush().await;
}

fn json_value(value: &Value) -> String {
    serde_json::to_string(value).unwrap()
}

async fn handle_request(
    stream: &mut TcpStream,
    request: HttpRequest,
    state: Arc<Mutex<MockHttpState>>,
) {
    let body_json: Option<Value> = serde_json::from_slice(&request.body).ok();
    let rpc_method = body_json
        .as_ref()
        .and_then(|body| body.get("method"))
        .and_then(Value::as_str)
        .map(str::to_string);
    {
        let mut guard = state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.requests.push(RecordedRequest {
            method: request.method.clone(),
            path: request.path.clone(),
            headers: request.headers.clone(),
            body_text: String::from_utf8_lossy(&request.body).to_string(),
            rpc_method: rpc_method.clone(),
        });
    }
    let unauthorized = state
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .behavior
        .unauthorized;
    if unauthorized {
        write_response(stream, 401, "Unauthorized", &[], b"unauthorized").await;
        return;
    }
    if request.method == "DELETE" {
        let session_id = request.headers.get("mcp-session-id").cloned();
        {
            let mut guard = state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if let Some(session_id) = session_id {
                guard.deleted_sessions.push(session_id.clone());
                guard.active_sessions.remove(&session_id);
            }
        }
        write_response(stream, 204, "No Content", &[], &[]).await;
        return;
    }
    if request.method != "POST" {
        write_response(
            stream,
            405,
            "Method Not Allowed",
            &[],
            b"method not allowed",
        )
        .await;
        return;
    }
    let Some(body) = body_json else {
        write_response(stream, 400, "Bad Request", &[], b"invalid json").await;
        return;
    };
    let id = body.get("id").cloned();
    let Some(id) = id else {
        // Notification.
        write_response(stream, 202, "Accepted", &[], &[]).await;
        return;
    };
    let method = body
        .get("method")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let params = body.get("params").cloned().unwrap_or_else(|| json!({}));

    if method == "initialize" {
        let session_id = {
            let mut guard = state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            guard.session_counter += 1;
            let session_id = format!("mock-http-session-{}", guard.session_counter);
            guard.active_sessions.insert(session_id.clone());
            session_id
        };
        let requested = params
            .get("protocolVersion")
            .and_then(Value::as_str)
            .unwrap_or("2025-11-25");
        let negotiated = if requested == "2026-07-28" {
            "2025-11-25"
        } else {
            requested
        };
        let result = json!({
            "protocolVersion": negotiated,
            "capabilities": {"tools": {"listChanged": true}},
            "serverInfo": {"name": "mock-http-mcp", "version": "0.1.0"},
            "instructions": "Mock HTTP MCP server"
        });
        let headers = [
            ("Content-Type", "application/json".to_string()),
            ("Mcp-Session-Id", session_id),
        ];
        write_response(
            stream,
            200,
            "OK",
            &headers,
            json_value(&json!({"jsonrpc": "2.0", "id": id, "result": result})).as_bytes(),
        )
        .await;
        return;
    }

    let (require_session, session_ok) = {
        let guard = state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let header = request.headers.get("mcp-session-id").cloned();
        let ok = matches!(header.as_ref(), Some(session_id) if guard.active_sessions.contains(session_id));
        (guard.behavior.require_session, ok)
    };
    if require_session && !session_ok {
        write_response(
            stream,
            400,
            "Bad Request",
            &[],
            b"missing or unknown session",
        )
        .await;
        return;
    }

    let (result, error) = match method.as_str() {
        "ping" => (Some(json!({})), None),
        "tools/list" => (
            Some(json!({
                "tools": [
                    {
                        "name": "http_echo",
                        "description": "Echo text over HTTP",
                        "inputSchema": {
                            "type": "object",
                            "properties": {"text": {"type": "string"}}
                        },
                        "annotations": {"readOnlyHint": true}
                    },
                    {
                        "name": "http_fail",
                        "description": "Return an isError result over HTTP",
                        "inputSchema": {"type": "object"}
                    }
                ]
            })),
            None,
        ),
        "tools/call" => {
            let name = params
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let arguments = params
                .get("arguments")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            match name.as_str() {
                "http_echo" => {
                    let text = arguments
                        .get("text")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    (
                        Some(json!({
                            "content": [{"type": "text", "text": format!("http:{text}")}],
                            "structuredContent": {"text": text}
                        })),
                        None,
                    )
                }
                "http_fail" => (
                    Some(json!({
                        "content": [{"type": "text", "text": "http boom"}],
                        "isError": true
                    })),
                    None,
                ),
                other => (
                    None,
                    Some(json!({
                        "code": -32602,
                        "message": format!("Unknown tool: {other}")
                    })),
                ),
            }
        }
        other => (
            None,
            Some(json!({
                "code": -32601,
                "message": format!("Method not found: {other}")
            })),
        ),
    };
    let mut response = Map::new();
    response.insert("jsonrpc".to_string(), json!("2.0"));
    response.insert("id".to_string(), id);
    if let Some(result) = result {
        response.insert("result".to_string(), result);
    }
    if let Some(error) = error {
        response.insert("error".to_string(), error);
    }
    let headers = [("Content-Type", "application/json".to_string())];
    write_response(
        stream,
        200,
        "OK",
        &headers,
        json_value(&Value::Object(response)).as_bytes(),
    )
    .await;
}
