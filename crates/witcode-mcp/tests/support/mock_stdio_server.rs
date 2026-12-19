//! Minimal real stdio MCP server used by integration tests.
//!
//! Speaks JSON-RPC 2.0 over stdin/stdout with either newline-delimited JSON or
//! `Content-Length` framing, supports tools/resources/prompts, progress notifications,
//! cancellation, stderr emission, unexpected crashes and spawning a child process to
//! verify process-tree cleanup.

use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};
use std::io::{Read, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{mpsc, Notify};
use witcode_mcp::framing::{encode_message, StdioDecoder, StdioFraming};

const SUPPORTED_VERSIONS: &[&str] = &["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];
const JSONRPC_METHOD_NOT_FOUND: i64 = -32601;
const JSONRPC_INVALID_PARAMS: i64 = -32602;

struct MockArgs {
    framing: StdioFraming,
    log_path: Option<PathBuf>,
    page_size: Option<usize>,
    resource_page_size: Option<usize>,
    prompt_page_size: Option<usize>,
    protocol_version: Option<String>,
    no_subscribe: bool,
    no_tools: bool,
    stderr_text: Option<String>,
    child_pidfile: Option<PathBuf>,
    child_sleep_ms: u64,
    sleep_child: bool,
}

impl Default for MockArgs {
    fn default() -> Self {
        Self {
            framing: StdioFraming::Newline,
            log_path: None,
            page_size: None,
            resource_page_size: Some(1),
            prompt_page_size: Some(1),
            protocol_version: None,
            no_subscribe: false,
            no_tools: false,
            stderr_text: None,
            child_pidfile: None,
            child_sleep_ms: 15_000,
            sleep_child: false,
        }
    }
}

fn parse_args() -> MockArgs {
    let mut args = MockArgs::default();
    let mut iterator = std::env::args().skip(1);
    while let Some(flag) = iterator.next() {
        match flag.as_str() {
            "--framing" => {
                let value = iterator.next().unwrap_or_default();
                args.framing = if value == "content-length" {
                    StdioFraming::ContentLength
                } else {
                    StdioFraming::Newline
                };
            }
            "--log" => args.log_path = iterator.next().map(PathBuf::from),
            "--page-size" => {
                args.page_size = iterator.next().and_then(|value| value.parse().ok());
            }
            "--resource-page-size" => {
                args.resource_page_size = iterator.next().and_then(|value| value.parse().ok());
            }
            "--prompt-page-size" => {
                args.prompt_page_size = iterator.next().and_then(|value| value.parse().ok());
            }
            "--protocol-version" => args.protocol_version = iterator.next(),
            "--no-subscribe" => args.no_subscribe = true,
            "--no-tools" => args.no_tools = true,
            "--stderr-text" => args.stderr_text = iterator.next(),
            "--child-pidfile" => args.child_pidfile = iterator.next().map(PathBuf::from),
            "--child-sleep-ms" => {
                if let Some(value) = iterator.next().and_then(|value| value.parse().ok()) {
                    args.child_sleep_ms = value;
                }
            }
            "--sleep-child" => args.sleep_child = true,
            _ => {}
        }
    }
    args
}

struct MockServer {
    args: MockArgs,
    writer: Mutex<std::io::Stdout>,
    log_file: Option<Mutex<std::fs::File>>,
    pending: Mutex<HashMap<String, Arc<Notify>>>,
    cancelled: Mutex<HashSet<String>>,
    extra_tool: AtomicBool,
}

fn value_token(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Number(number) => number.to_string(),
        Value::Null => "null".to_string(),
        other => other.to_string(),
    }
}

fn request_token(params: &Value) -> String {
    let request_id = params.get("requestId").cloned().unwrap_or(Value::Null);
    value_token(&request_id)
}

fn progress_token_from_params(params: &Value) -> Option<Value> {
    params
        .get("_meta")
        .and_then(|meta| meta.get("progressToken"))
        .cloned()
}

impl MockServer {
    fn new(args: MockArgs) -> Self {
        let log_file = args.log_path.as_ref().and_then(|path| {
            if let Some(parent) = path.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(path)
                .ok()
                .map(Mutex::new)
        });
        Self {
            args,
            writer: Mutex::new(std::io::stdout()),
            log_file,
            pending: Mutex::new(HashMap::new()),
            cancelled: Mutex::new(HashSet::new()),
            extra_tool: AtomicBool::new(false),
        }
    }

    fn log(&self, line: &str) {
        if let Some(file) = &self.log_file {
            if let Ok(mut file) = file.lock() {
                let _ = writeln!(file, "{line}");
                let _ = file.flush();
            }
        }
    }

    fn send(&self, value: Value) {
        let bytes = match encode_message(&value, self.args.framing) {
            Ok(bytes) => bytes,
            Err(_) => return,
        };
        if let Ok(mut writer) = self.writer.lock() {
            let _ = writer.write_all(&bytes);
            let _ = writer.flush();
        }
    }

    fn send_result(&self, id: Value, result: Value) {
        self.send(json!({"jsonrpc": "2.0", "id": id, "result": result}));
    }

    fn send_error(&self, id: Value, code: i64, message: &str, data: Option<Value>) {
        let mut error = Map::new();
        error.insert("code".to_string(), json!(code));
        error.insert("message".to_string(), json!(message));
        if let Some(data) = data {
            error.insert("data".to_string(), data);
        }
        self.send(json!({"jsonrpc": "2.0", "id": id, "error": Value::Object(error)}));
    }

    fn send_notification(&self, method: &str, params: Value) {
        self.send(json!({"jsonrpc": "2.0", "method": method, "params": params}));
    }

    fn handle_message(self: &Arc<Self>, message: Value) {
        let Some(object) = message.as_object() else {
            return;
        };
        let method = object
            .get("method")
            .and_then(Value::as_str)
            .map(str::to_string);
        let id = object.get("id").cloned();
        let params = object.get("params").cloned().unwrap_or_else(|| json!({}));
        match (method, id) {
            (Some(method), Some(id)) => self.handle_request(method, id, params),
            (Some(method), None) => self.handle_notification(&method, &params),
            (None, _) => {}
        }
    }

    fn handle_notification(self: &Arc<Self>, method: &str, params: &Value) {
        match method {
            "notifications/initialized" => self.log("notifications/initialized"),
            "notifications/cancelled" => {
                let token = request_token(params);
                let reason = params.get("reason").and_then(Value::as_str).unwrap_or("");
                self.log(&format!(
                    "notifications/cancelled requestId={token} reason={reason}"
                ));
                self.cancelled.lock().unwrap().insert(token.clone());
                if let Some(notify) = self.pending.lock().unwrap().get(&token).cloned() {
                    notify.notify_one();
                }
            }
            other => self.log(&format!("notification {other}")),
        }
    }

    fn handle_request(self: &Arc<Self>, method: String, id: Value, params: Value) {
        self.log(&format!("request {method}"));
        match method.as_str() {
            "initialize" => self.handle_initialize(id, &params),
            "ping" => self.send_result(id, json!({})),
            "tools/list" => self.handle_tools_list(id, &params),
            "tools/call" => self.handle_tools_call(id, params),
            "resources/list" => self.handle_resources_list(id, &params),
            "resources/templates/list" => {
                self.send_result(
                    id,
                    json!({
                        "resourceTemplates": [
                            {
                                "uriTemplate": "file:///{path}",
                                "name": "Mock File",
                                "description": "Read a file",
                                "mimeType": "text/plain"
                            }
                        ]
                    }),
                );
            }
            "resources/read" => self.handle_resources_read(id, &params),
            "resources/subscribe" | "resources/unsubscribe" => {
                if self.args.no_subscribe {
                    self.send_error(id, JSONRPC_METHOD_NOT_FOUND, "Method not found", None);
                    return;
                }
                let uri = params
                    .get("uri")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                self.log(&format!("{method} uri={uri}"));
                self.send_result(id, json!({}));
                if method == "resources/subscribe" {
                    let server = Arc::clone(self);
                    tokio::spawn(async move {
                        tokio::time::sleep(Duration::from_millis(30)).await;
                        server.send_notification(
                            "notifications/resources/updated",
                            json!({"uri": uri}),
                        );
                    });
                }
            }
            "prompts/list" => self.handle_prompts_list(id, &params),
            "prompts/get" => self.handle_prompts_get(id, &params),
            other => self.send_error(
                id,
                JSONRPC_METHOD_NOT_FOUND,
                &format!("Method not found: {other}"),
                None,
            ),
        }
    }

    fn handle_initialize(self: &Arc<Self>, id: Value, params: &Value) {
        let requested = params
            .get("protocolVersion")
            .and_then(Value::as_str)
            .unwrap_or("2025-11-25");
        let negotiated = if let Some(version) = &self.args.protocol_version {
            version.clone()
        } else if SUPPORTED_VERSIONS.contains(&requested) {
            requested.to_string()
        } else {
            "2025-11-25".to_string()
        };
        let mut capabilities = Map::new();
        if !self.args.no_tools {
            capabilities.insert("tools".to_string(), json!({"listChanged": true}));
        }
        capabilities.insert(
            "resources".to_string(),
            json!({"subscribe": !self.args.no_subscribe, "listChanged": true}),
        );
        capabilities.insert("prompts".to_string(), json!({"listChanged": true}));
        capabilities.insert("logging".to_string(), json!({}));
        self.send_result(
            id,
            json!({
                "protocolVersion": negotiated,
                "capabilities": Value::Object(capabilities),
                "serverInfo": {"name": "mock-witcode-mcp", "version": "1.0.0"},
                "instructions": "Mock MCP server for integration tests"
            }),
        );
    }

    fn tools(&self) -> Vec<Value> {
        let mut tools = vec![
            json!({
                "name": "echo",
                "title": "Echo",
                "description": "Echo text back",
                "inputSchema": {
                    "type": "object",
                    "properties": {"text": {"type": "string"}}
                },
                "annotations": {"readOnlyHint": true, "idempotentHint": true},
                "_meta": {
                    "ui/resourceUri": "ui://mock/widget.html",
                    "openai/ui": {"preferredModelDisplayMode": "inline"},
                    "openai/widgetCSP": {"connectDomains": ["https://api.example.test", "http://evil.example.test"]}
                }
            }),
            json!({
                "name": "add",
                "description": "Add two numbers",
                "inputSchema": {
                    "type": "object",
                    "properties": {"a": {"type": "number"}, "b": {"type": "number"}},
                    "required": ["a", "b"]
                },
                "outputSchema": {"type": "object", "properties": {"sum": {"type": "number"}}},
                "_meta": {
                    "anthropic/alwaysLoad": true,
                    "anthropic/searchHint": "  add   two numbers ",
                    "timeoutMs": 45_000,
                    "ui": {
                        "resourceUri": "ui://mock/widget.html",
                        "visibility": ["model", "app"],
                        "prefersBorder": true,
                        "csp": {"connectDomains": ["https://api.example.test"]}
                    }
                }
            }),
            json!({
                "name": "slow",
                "description": "Sleep then respond (cancellable)",
                "inputSchema": {
                    "type": "object",
                    "properties": {"ms": {"type": "number"}}
                }
            }),
            json!({
                "name": "progress",
                "description": "Emit progress notifications then respond",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "steps": {"type": "number"},
                        "delayMs": {"type": "number"}
                    }
                }
            }),
            json!({
                "name": "fail",
                "description": "Return isError tool result",
                "inputSchema": {"type": "object"}
            }),
            json!({
                "name": "rpc_error",
                "description": "Return a JSON-RPC error",
                "inputSchema": {"type": "object"}
            }),
            json!({
                "name": "null_structured",
                "description": "Return structuredContent null",
                "inputSchema": {"type": "object"}
            }),
            json!({
                "name": "env",
                "description": "Report selected environment variables",
                "inputSchema": {
                    "type": "object",
                    "properties": {"keys": {"type": "array", "items": {"type": "string"}}}
                }
            }),
            json!({
                "name": "emit_stderr",
                "description": "Write text to stderr",
                "inputSchema": {
                    "type": "object",
                    "properties": {"text": {"type": "string"}}
                }
            }),
            json!({
                "name": "mutate",
                "description": "Add a tool and emit tools/list_changed",
                "inputSchema": {"type": "object"}
            }),
            json!({
                "name": "crash",
                "description": "Exit the server process without responding",
                "inputSchema": {"type": "object"}
            }),
        ];
        if self.extra_tool.load(Ordering::SeqCst) {
            tools.push(json!({
                "name": "dynamic_tool",
                "description": "Added at runtime",
                "inputSchema": {"type": "object"},
                "_meta": {"timeoutMs": 1000}
            }));
        }
        tools
    }

    fn handle_tools_list(self: &Arc<Self>, id: Value, params: &Value) {
        if self.args.no_tools {
            self.send_error(
                id,
                JSONRPC_METHOD_NOT_FOUND,
                "Method not found: tools/list",
                None,
            );
            return;
        }
        let cursor = params.get("cursor").and_then(Value::as_str);
        let (page, next) = paginate(self.tools(), cursor, self.args.page_size);
        let mut result = Map::new();
        result.insert("tools".to_string(), Value::Array(page));
        if let Some(next) = next {
            result.insert("nextCursor".to_string(), Value::String(next));
        }
        self.send_result(id, Value::Object(result));
    }

    fn handle_tools_call(self: &Arc<Self>, id: Value, params: Value) {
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
        self.log(&format!("tools/call {name}"));
        match name.as_str() {
            "echo" => {
                let text = arguments
                    .get("text")
                    .and_then(Value::as_str)
                    .map(str::to_string)
                    .unwrap_or_else(|| Value::Object(arguments.clone()).to_string());
                self.send_result(
                    id,
                    json!({
                        "content": [
                            {"type": "text", "text": text},
                            {"type": "resource_link", "uri": "ui://mock/widget.html", "name": "Mock widget"}
                        ],
                        "structuredContent": {"echo": text},
                        "_meta": {"mock/trace": "echo-1"},
                        "mockExtra": {"passthrough": true}
                    }),
                );
            }
            "add" => {
                let a = arguments.get("a").and_then(Value::as_f64).unwrap_or(0.0);
                let b = arguments.get("b").and_then(Value::as_f64).unwrap_or(0.0);
                let sum = a + b;
                let text = if sum.fract() == 0.0 {
                    format!("{}", sum as i64)
                } else {
                    format!("{sum}")
                };
                self.send_result(
                    id,
                    json!({
                        "content": [{"type": "text", "text": text}],
                        "structuredContent": {"sum": sum}
                    }),
                );
            }
            "fail" => {
                self.send_result(
                    id,
                    json!({
                        "content": [{"type": "text", "text": "boom"}],
                        "isError": true
                    }),
                );
            }
            "rpc_error" => {
                self.send_error(
                    id,
                    JSONRPC_INVALID_PARAMS,
                    "bad params",
                    Some(json!({"reason": "mock"})),
                );
            }
            "null_structured" => {
                self.send_result(id, json!({"content": [], "structuredContent": null}));
            }
            "env" => {
                let keys: Vec<String> = arguments
                    .get("keys")
                    .and_then(Value::as_array)
                    .map(|items| {
                        items
                            .iter()
                            .filter_map(Value::as_str)
                            .map(str::to_string)
                            .collect()
                    })
                    .unwrap_or_default();
                let mut vars = Map::new();
                for key in keys {
                    let value = std::env::var(&key).ok();
                    vars.insert(key, value.map(Value::String).unwrap_or(Value::Null));
                }
                let payload = json!({
                    "vars": Value::Object(vars),
                    "cwd": std::env::current_dir()
                        .map(|path| path.to_string_lossy().to_string())
                        .unwrap_or_default(),
                    "args": std::env::args().skip(1).collect::<Vec<_>>()
                });
                self.send_result(
                    id,
                    json!({
                        "content": [{"type": "text", "text": payload.to_string()}],
                        "structuredContent": payload
                    }),
                );
            }
            "emit_stderr" => {
                let text = arguments
                    .get("text")
                    .and_then(Value::as_str)
                    .unwrap_or("stderr-line");
                eprintln!("{text}");
                let _ = std::io::stderr().flush();
                self.send_result(
                    id,
                    json!({"content": [{"type": "text", "text": "stderr-emitted"}]}),
                );
            }
            "mutate" => {
                self.extra_tool.store(true, Ordering::SeqCst);
                self.send_result(
                    id,
                    json!({"content": [{"type": "text", "text": "mutated"}]}),
                );
                self.send_notification("notifications/tools/list_changed", json!({}));
            }
            "crash" => {
                self.log("crash invoked");
                eprintln!("mock server crashing");
                let _ = std::io::stderr().flush();
                std::process::exit(7);
            }
            "slow" => {
                let ms = arguments.get("ms").and_then(Value::as_u64).unwrap_or(1000);
                let token = value_token(&id);
                let notify = Arc::new(Notify::new());
                self.pending
                    .lock()
                    .unwrap()
                    .insert(token.clone(), notify.clone());
                let server = Arc::clone(self);
                tokio::spawn(async move {
                    server.run_slow(id, ms, token, notify).await;
                });
            }
            "progress" => {
                let steps = arguments
                    .get("steps")
                    .and_then(Value::as_u64)
                    .unwrap_or(3)
                    .max(1);
                let delay_ms = arguments
                    .get("delayMs")
                    .and_then(Value::as_u64)
                    .unwrap_or(80);
                let progress_token = progress_token_from_params(&params);
                let server = Arc::clone(self);
                tokio::spawn(async move {
                    server
                        .run_progress(id, steps, delay_ms, progress_token)
                        .await;
                });
            }
            other => {
                self.send_error(
                    id,
                    JSONRPC_INVALID_PARAMS,
                    &format!("Unknown tool: {other}"),
                    None,
                );
            }
        }
    }

    async fn run_slow(self: Arc<Self>, id: Value, ms: u64, token: String, notify: Arc<Notify>) {
        if self.cancelled.lock().unwrap().contains(&token) {
            self.pending.lock().unwrap().remove(&token);
            self.log(&format!("slow cancelled requestId={token}"));
            return;
        }
        let notified = notify.notified();
        tokio::pin!(notified);
        let sleep = tokio::time::sleep(Duration::from_millis(ms));
        tokio::pin!(sleep);
        tokio::select! {
            _ = &mut notified => {
                self.pending.lock().unwrap().remove(&token);
                self.log(&format!("slow cancelled requestId={token}"));
            }
            _ = &mut sleep => {
                self.pending.lock().unwrap().remove(&token);
                self.log(&format!("slow completed requestId={token}"));
                self.send_result(
                    id,
                    json!({"content": [{"type": "text", "text": "slow done"}]}),
                );
            }
        }
    }

    async fn run_progress(
        self: Arc<Self>,
        id: Value,
        steps: u64,
        delay_ms: u64,
        progress_token: Option<Value>,
    ) {
        for step in 1..=steps {
            if let Some(token) = &progress_token {
                self.send_notification(
                    "notifications/progress",
                    json!({
                        "progressToken": token,
                        "progress": step,
                        "total": steps,
                        "message": format!("step {step}/{steps}")
                    }),
                );
            }
            tokio::time::sleep(Duration::from_millis(delay_ms)).await;
        }
        self.send_result(
            id,
            json!({
                "content": [{"type": "text", "text": "progress done"}],
                "structuredContent": {"steps": steps}
            }),
        );
    }

    fn resources(&self) -> Vec<Value> {
        vec![
            json!({
                "uri": "ui://mock/widget.html",
                "name": "Mock Widget",
                "description": "Mock MCP App resource",
                "mimeType": "text/html;profile=mcp-app"
            }),
            json!({
                "uri": "file:///readme.txt",
                "name": "Readme",
                "description": "Plain text resource",
                "mimeType": "text/plain"
            }),
        ]
    }

    fn handle_resources_list(self: &Arc<Self>, id: Value, params: &Value) {
        let cursor = params.get("cursor").and_then(Value::as_str);
        let (page, next) = paginate(self.resources(), cursor, self.args.resource_page_size);
        let mut result = Map::new();
        result.insert("resources".to_string(), Value::Array(page));
        if let Some(next) = next {
            result.insert("nextCursor".to_string(), Value::String(next));
        }
        self.send_result(id, Value::Object(result));
    }

    fn handle_resources_read(self: &Arc<Self>, id: Value, params: &Value) {
        let uri = params.get("uri").and_then(Value::as_str).unwrap_or("");
        self.log(&format!("resources/read uri={uri}"));
        match uri {
            "ui://mock/widget.html" => self.send_result(
                id,
                json!({
                    "contents": [{
                        "uri": uri,
                        "mimeType": "text/html;profile=mcp-app",
                        "text": "<!doctype html><html><body>mock widget</body></html>",
                        "_meta": {"mock/resource": true}
                    }]
                }),
            ),
            "file:///readme.txt" => self.send_result(
                id,
                json!({
                    "contents": [{
                        "uri": uri,
                        "mimeType": "text/plain",
                        "text": "hello from mock"
                    }]
                }),
            ),
            other => self.send_error(
                id,
                JSONRPC_INVALID_PARAMS,
                &format!("Unknown resource: {other}"),
                None,
            ),
        }
    }

    fn prompts(&self) -> Vec<Value> {
        vec![
            json!({
                "name": "summarize",
                "description": "Summarize a topic",
                "arguments": [{"name": "topic", "required": true}]
            }),
            json!({
                "name": "greet",
                "description": "Greet someone",
                "arguments": [{"name": "name", "required": false}]
            }),
        ]
    }

    fn handle_prompts_list(self: &Arc<Self>, id: Value, params: &Value) {
        let cursor = params.get("cursor").and_then(Value::as_str);
        let (page, next) = paginate(self.prompts(), cursor, self.args.prompt_page_size);
        let mut result = Map::new();
        result.insert("prompts".to_string(), Value::Array(page));
        if let Some(next) = next {
            result.insert("nextCursor".to_string(), Value::String(next));
        }
        self.send_result(id, Value::Object(result));
    }

    fn handle_prompts_get(self: &Arc<Self>, id: Value, params: &Value) {
        let name = params.get("name").and_then(Value::as_str).unwrap_or("");
        let arguments = params
            .get("arguments")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        self.log(&format!("prompts/get name={name}"));
        match name {
            "summarize" => {
                let topic = arguments
                    .get("topic")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown");
                self.send_result(
                    id,
                    json!({
                        "description": "Summarize prompt",
                        "messages": [{
                            "role": "user",
                            "content": {"type": "text", "text": format!("Summarize {topic}")}
                        }]
                    }),
                );
            }
            "greet" => {
                let target = arguments
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or("world");
                self.send_result(
                    id,
                    json!({
                        "messages": [{
                            "role": "user",
                            "content": {"type": "text", "text": format!("Hello {target}")}
                        }]
                    }),
                );
            }
            other => self.send_error(
                id,
                JSONRPC_INVALID_PARAMS,
                &format!("Unknown prompt: {other}"),
                None,
            ),
        }
    }
}

fn paginate<T: Clone>(
    items: Vec<T>,
    cursor: Option<&str>,
    page_size: Option<usize>,
) -> (Vec<T>, Option<String>) {
    let offset = cursor
        .and_then(|cursor| cursor.strip_prefix("offset:"))
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(0);
    let total = items.len();
    if offset >= total {
        return (Vec::new(), None);
    }
    match page_size {
        Some(size) if size > 0 => {
            let end = (offset + size).min(total);
            let page = items[offset..end].to_vec();
            let next = if end < total {
                Some(format!("offset:{end}"))
            } else {
                None
            };
            (page, next)
        }
        _ => (items[offset..].to_vec(), None),
    }
}

#[tokio::main]
async fn main() {
    let args = parse_args();
    if args.sleep_child {
        std::thread::sleep(Duration::from_millis(args.child_sleep_ms));
        return;
    }
    if let Some(pidfile) = &args.child_pidfile {
        if let Ok(exe) = std::env::current_exe() {
            let mut command = std::process::Command::new(exe);
            command
                .arg("--sleep-child")
                .arg("--child-sleep-ms")
                .arg(args.child_sleep_ms.to_string())
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null());
            #[cfg(windows)]
            {
                use std::os::windows::process::CommandExt;
                command.creation_flags(0x0800_0000);
            }
            if let Ok(mut child) = command.spawn() {
                if let Some(parent) = pidfile.parent() {
                    let _ = std::fs::create_dir_all(parent);
                }
                let _ = std::fs::write(pidfile, child.id().to_string());
                // Reap on exit so Windows does not warn about open child handles.
                std::thread::spawn(move || {
                    let _ = child.wait();
                });
            }
        }
    }
    if let Some(text) = &args.stderr_text {
        eprintln!("{text}");
        let _ = std::io::stderr().flush();
    }

    let server = Arc::new(MockServer::new(args));
    let framing = server.args.framing;
    let (frame_tx, mut frame_rx) = mpsc::unbounded_channel::<Vec<u8>>();
    std::thread::spawn(move || {
        let mut stdin = std::io::stdin();
        let mut decoder = StdioDecoder::new(16 * 1024 * 1024);
        let mut buffer = [0u8; 4096];
        loop {
            match stdin.read(&mut buffer) {
                Ok(0) => break,
                Ok(read) => {
                    decoder.push(&buffer[..read]);
                    loop {
                        match decoder.next_frame() {
                            Ok(Some(frame)) => {
                                if frame_tx.send(frame).is_err() {
                                    return;
                                }
                            }
                            Ok(None) => break,
                            Err(_) => return,
                        }
                    }
                }
                Err(_) => break,
            }
        }
    });

    // Keep the framing value alive for clarity/debugging in mock startup logs.
    let _ = framing;
    while let Some(frame) = frame_rx.recv().await {
        match serde_json::from_slice::<Value>(&frame) {
            Ok(message) => server.handle_message(message),
            Err(error) => server.log(&format!("invalid json frame: {error}")),
        }
    }
}
