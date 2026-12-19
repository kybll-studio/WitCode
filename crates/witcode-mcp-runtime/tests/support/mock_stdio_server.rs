//! Minimal self-contained stdio MCP server used by `witcode-mcp-runtime` integration tests.
//!
//! Speaks newline-delimited JSON-RPC 2.0 on stdin/stdout. Supports initialize (with optional
//! delay/failure), tools/list (+ dynamic tool), tools/call (echo/add/delete/fail/rpc_error/
//! slow/progress/image/structured/mutate/notify_resource/log_message/crash), resources
//! (list/templates/read), prompts (list/get) and cancellation notifications.

use serde_json::{json, Map, Value};
use std::collections::HashSet;
use std::io::{BufRead, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::mpsc;

const JSONRPC_METHOD_NOT_FOUND: i64 = -32601;
const JSONRPC_INVALID_PARAMS: i64 = -32602;
const SUPPORTED_VERSIONS: &[&str] = &["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];

#[derive(Default)]
struct MockArgs {
    log_path: Option<PathBuf>,
    init_delay_ms: u64,
    init_wait_file: Option<PathBuf>,
    init_error: bool,
    no_resources: bool,
}

fn parse_args() -> MockArgs {
    let mut args = MockArgs::default();
    let mut iterator = std::env::args().skip(1);
    while let Some(flag) = iterator.next() {
        match flag.as_str() {
            "--log" => args.log_path = iterator.next().map(PathBuf::from),
            "--init-delay-ms" => {
                args.init_delay_ms = iterator
                    .next()
                    .and_then(|value| value.parse().ok())
                    .unwrap_or(0);
            }
            "--init-wait-for-file" => args.init_wait_file = iterator.next().map(PathBuf::from),
            "--init-error" => args.init_error = true,
            "--no-resources" => args.no_resources = true,
            _ => {}
        }
    }
    args
}

struct MockServer {
    args: MockArgs,
    writer: Mutex<std::io::Stdout>,
    log_file: Option<Mutex<std::fs::File>>,
    cancelled: Mutex<HashSet<String>>,
    dynamic_tool: AtomicBool,
}

fn value_token(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Number(number) => number.to_string(),
        Value::Null => "null".to_string(),
        other => other.to_string(),
    }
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
            cancelled: Mutex::new(HashSet::new()),
            dynamic_tool: AtomicBool::new(false),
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
        let Ok(line) = serde_json::to_string(&value) else {
            return;
        };
        if let Ok(mut writer) = self.writer.lock() {
            let _ = writer.write_all(line.as_bytes());
            let _ = writer.write_all(b"\n");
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

    fn is_cancelled(&self, token: &str) -> bool {
        self.cancelled
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .contains(token)
    }

    async fn handle_message(self: Arc<Self>, message: Value) {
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
            (Some(method), Some(id)) => self.handle_request(method, id, params).await,
            (Some(method), None) => self.handle_notification(&method, &params),
            (None, _) => {}
        }
    }

    fn handle_notification(&self, method: &str, params: &Value) {
        match method {
            "notifications/initialized" => self.log("notifications/initialized"),
            "notifications/cancelled" => {
                let token = params
                    .get("requestId")
                    .map(value_token)
                    .unwrap_or_else(|| "null".to_string());
                let reason = params.get("reason").and_then(Value::as_str).unwrap_or("");
                self.log(&format!(
                    "notifications/cancelled requestId={token} reason={reason}"
                ));
                self.cancelled
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .insert(token);
            }
            other => self.log(&format!("notification {other}")),
        }
    }

    async fn handle_request(self: Arc<Self>, method: String, id: Value, params: Value) {
        self.log(&format!("request {method}"));
        match method.as_str() {
            "initialize" => self.handle_initialize(id, &params).await,
            "ping" => self.send_result(id, json!({})),
            "tools/list" => self.handle_tools_list(id),
            "tools/call" => self.handle_tools_call(id, params),
            "resources/list" => self.handle_resources_list(id),
            "resources/templates/list" => self.handle_resource_templates_list(id),
            "resources/read" => self.handle_resources_read(id, &params),
            "prompts/list" => self.handle_prompts_list(id),
            "prompts/get" => self.handle_prompts_get(id, &params),
            "logging/setLevel" => self.send_result(id, json!({})),
            other => self.send_error(
                id,
                JSONRPC_METHOD_NOT_FOUND,
                &format!("Method not found: {other}"),
                None,
            ),
        }
    }

    async fn handle_initialize(&self, id: Value, params: &Value) {
        if self.args.init_delay_ms > 0 {
            tokio::time::sleep(Duration::from_millis(self.args.init_delay_ms)).await;
        }
        if let Some(wait_file) = &self.args.init_wait_file {
            let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
            while !wait_file.exists() {
                if tokio::time::Instant::now() >= deadline {
                    self.send_error(id, -32000, "mock initialize gate timeout", None);
                    return;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }
        if self.args.init_error {
            self.send_error(id, -32000, "mock initialize failure", None);
            return;
        }
        let requested = params
            .get("protocolVersion")
            .and_then(Value::as_str)
            .unwrap_or("2025-11-25");
        let negotiated = if SUPPORTED_VERSIONS.contains(&requested) {
            requested.to_string()
        } else {
            "2025-11-25".to_string()
        };
        let mut capabilities = Map::new();
        capabilities.insert("tools".to_string(), json!({"listChanged": true}));
        if !self.args.no_resources {
            capabilities.insert(
                "resources".to_string(),
                json!({"subscribe": true, "listChanged": true}),
            );
        }
        capabilities.insert("prompts".to_string(), json!({"listChanged": true}));
        capabilities.insert("logging".to_string(), json!({}));
        self.send_result(
            id,
            json!({
                "protocolVersion": negotiated,
                "capabilities": Value::Object(capabilities),
                "serverInfo": {"name": "mock-runtime-mcp", "version": "0.1.0"},
                "instructions": "Mock MCP server for witcode-mcp-runtime tests"
            }),
        );
    }

    fn tools(&self) -> Vec<Value> {
        let mut tools = vec![
            json!({
                "name": "echo",
                "description": "Echo text back",
                "inputSchema": {
                    "type": "object",
                    "properties": {"text": {"type": "string"}}
                },
                "annotations": {"readOnlyHint": true, "idempotentHint": true}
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
                "_meta": {"timeoutMs": 15_000}
            }),
            json!({
                "name": "delete",
                "description": "Delete a record",
                "inputSchema": {
                    "type": "object",
                    "properties": {"id": {"type": "string"}},
                    "required": ["id"]
                },
                "annotations": {"destructiveHint": true}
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
                "name": "image",
                "description": "Return an image content block",
                "inputSchema": {"type": "object"}
            }),
            json!({
                "name": "structured",
                "description": "Return structured content without content blocks",
                "inputSchema": {"type": "object"}
            }),
            json!({
                "name": "mutate",
                "description": "Add a tool and emit tools/list_changed",
                "inputSchema": {"type": "object"}
            }),
            json!({
                "name": "notify_resource",
                "description": "Emit resources/updated notification",
                "inputSchema": {
                    "type": "object",
                    "properties": {"uri": {"type": "string"}}
                }
            }),
            json!({
                "name": "log_message",
                "description": "Emit a logging/message notification",
                "inputSchema": {"type": "object"}
            }),
            json!({
                "name": "crash",
                "description": "Exit the server process without responding",
                "inputSchema": {"type": "object"}
            }),
        ];
        if self.dynamic_tool.load(Ordering::SeqCst) {
            tools.push(json!({
                "name": "dynamic_tool",
                "description": "Added at runtime",
                "inputSchema": {"type": "object"},
                "_meta": {"timeoutMs": 1000}
            }));
        }
        tools
    }

    fn handle_tools_list(&self, id: Value) {
        self.send_result(id, json!({"tools": self.tools()}));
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
                            {"type": "text", "text": "echo-tail"}
                        ],
                        "structuredContent": {"echo": text},
                        "_meta": {"mock/trace": "echo-1"}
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
            "delete" => {
                let target = arguments
                    .get("id")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown");
                self.send_result(
                    id,
                    json!({
                        "content": [{"type": "text", "text": format!("deleted {target}")}]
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
                    -32000,
                    "mock rpc failure",
                    Some(json!({"reason": "mock"})),
                );
            }
            "image" => {
                self.send_result(
                    id,
                    json!({
                        "content": [
                            {"type": "text", "text": "image follows"},
                            {"type": "image", "mimeType": "image/png", "data": "iVBORw0KGgo="},
                            {"type": "audio", "mimeType": "audio/wav", "data": "AAAA"}
                        ]
                    }),
                );
            }
            "structured" => {
                self.send_result(
                    id,
                    json!({"content": [], "structuredContent": {"answer": 42}}),
                );
            }
            "slow" => {
                let ms = arguments.get("ms").and_then(Value::as_u64).unwrap_or(5000);
                let server = Arc::clone(self);
                tokio::spawn(async move {
                    server.run_slow(id, ms).await;
                });
            }
            "progress" => {
                let steps = arguments
                    .get("steps")
                    .and_then(Value::as_u64)
                    .unwrap_or(2)
                    .max(1);
                let delay_ms = arguments
                    .get("delayMs")
                    .and_then(Value::as_u64)
                    .unwrap_or(20);
                let progress_token = params
                    .get("_meta")
                    .and_then(|meta| meta.get("progressToken"))
                    .cloned();
                let server = Arc::clone(self);
                tokio::spawn(async move {
                    server
                        .run_progress(id, steps, delay_ms, progress_token)
                        .await;
                });
            }
            "mutate" => {
                self.dynamic_tool.store(true, Ordering::SeqCst);
                self.send_result(
                    id,
                    json!({"content": [{"type": "text", "text": "mutated"}]}),
                );
                self.send_notification("notifications/tools/list_changed", json!({}));
            }
            "notify_resource" => {
                let uri = arguments
                    .get("uri")
                    .and_then(Value::as_str)
                    .unwrap_or("mock://alpha/readme")
                    .to_string();
                self.send_result(
                    id,
                    json!({"content": [{"type": "text", "text": "notified"}]}),
                );
                self.send_notification("notifications/resources/updated", json!({"uri": uri}));
            }
            "log_message" => {
                self.send_result(id, json!({"content": [{"type": "text", "text": "logged"}]}));
                self.send_notification(
                    "notifications/message",
                    json!({"level": "info", "logger": "mock", "data": {"message": "hello"}}),
                );
            }
            "crash" => {
                self.log("crash invoked");
                let _ = std::io::stderr().flush();
                std::process::exit(7);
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

    async fn run_slow(self: Arc<Self>, id: Value, ms: u64) {
        let token = value_token(&id);
        let mut waited: u64 = 0;
        while waited < ms {
            if self.is_cancelled(&token) {
                self.log(&format!("slow cancelled requestId={token}"));
                return;
            }
            let step = 10.min(ms - waited);
            tokio::time::sleep(Duration::from_millis(step)).await;
            waited += step;
        }
        if self.is_cancelled(&token) {
            self.log(&format!("slow cancelled requestId={token}"));
            return;
        }
        self.log(&format!("slow completed requestId={token}"));
        self.send_result(
            id,
            json!({"content": [{"type": "text", "text": "slow done"}]}),
        );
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

    fn handle_resources_list(&self, id: Value) {
        if self.args.no_resources {
            self.send_error(
                id,
                JSONRPC_METHOD_NOT_FOUND,
                "Method not found: resources/list",
                None,
            );
            return;
        }
        self.send_result(
            id,
            json!({
                "resources": [
                    {
                        "uri": "mock://alpha/readme",
                        "name": "Alpha Readme",
                        "description": "Plain text mock resource",
                        "mimeType": "text/plain"
                    },
                    {
                        "uri": "mock://alpha/data",
                        "name": "Alpha Data",
                        "description": "JSON mock resource",
                        "mimeType": "application/json"
                    }
                ]
            }),
        );
    }

    fn handle_resource_templates_list(&self, id: Value) {
        if self.args.no_resources {
            self.send_error(
                id,
                JSONRPC_METHOD_NOT_FOUND,
                "Method not found: resources/templates/list",
                None,
            );
            return;
        }
        self.send_result(
            id,
            json!({
                "resourceTemplates": [{
                    "uriTemplate": "mock://alpha/{path}",
                    "name": "Alpha Resource",
                    "description": "Read an alpha resource",
                    "mimeType": "text/plain"
                }]
            }),
        );
    }

    fn handle_resources_read(&self, id: Value, params: &Value) {
        let uri = params.get("uri").and_then(Value::as_str).unwrap_or("");
        self.log(&format!("resources/read uri={uri}"));
        if self.args.no_resources {
            self.send_error(
                id,
                JSONRPC_METHOD_NOT_FOUND,
                "Method not found: resources/read",
                None,
            );
            return;
        }
        match uri {
            "mock://alpha/readme" => self.send_result(
                id,
                json!({
                    "contents": [{
                        "uri": uri,
                        "mimeType": "text/plain",
                        "text": "# Alpha\nhello from mock resource"
                    }]
                }),
            ),
            "mock://alpha/data" => self.send_result(
                id,
                json!({
                    "contents": [{
                        "uri": uri,
                        "mimeType": "application/json",
                        "blob": "eyJvayI6dHJ1ZX0="
                    }]
                }),
            ),
            // Plugin-UI 测试：HTML 资源（用于 openMcpUiInstance 的 sandbox 准备路径）。
            "mock://alpha/ui" => self.send_result(
                id,
                json!({
                    "contents": [{
                        "uri": uri,
                        "mimeType": "text/html",
                        "text": "<html><body><h1>Mock MCP App</h1></body></html>"
                    }]
                }),
            ),
            // Plugin-UI 测试：不在 MCP_APPS_UI_READ_RESOURCE_MIME_ALLOWLIST 内的 MIME。
            "mock://alpha/blocked" => self.send_result(
                id,
                json!({
                    "contents": [{
                        "uri": uri,
                        "mimeType": "application/x-msdownload",
                        "blob": "TVqQAAMAAAAEAAAA"
                    }]
                }),
            ),
            other => self.send_error(
                id,
                JSONRPC_INVALID_PARAMS,
                &format!("Unknown resource URI: {other}"),
                None,
            ),
        }
    }

    fn handle_prompts_list(&self, id: Value) {
        self.send_result(
            id,
            json!({
                "prompts": [{
                    "name": "greet",
                    "description": "Greeting prompt",
                    "arguments": [{"name": "name", "description": "Name", "required": true}]
                }]
            }),
        );
    }

    fn handle_prompts_get(&self, id: Value, params: &Value) {
        let name = params.get("name").and_then(Value::as_str).unwrap_or("");
        if name != "greet" {
            self.send_error(
                id,
                JSONRPC_INVALID_PARAMS,
                &format!("Unknown prompt: {name}"),
                None,
            );
            return;
        }
        let target = params
            .get("arguments")
            .and_then(|arguments| arguments.get("name"))
            .and_then(Value::as_str)
            .unwrap_or("world");
        self.send_result(
            id,
            json!({
                "description": "Greeting prompt",
                "messages": [{
                    "role": "user",
                    "content": {"type": "text", "text": format!("Hello {target}")}
                }]
            }),
        );
    }
}

#[tokio::main(flavor = "current_thread")]
async fn main() {
    let args = parse_args();
    let server = Arc::new(MockServer::new(args));
    let (tx, mut rx) = mpsc::unbounded_channel::<String>();
    std::thread::spawn(move || {
        let stdin = std::io::stdin();
        for line in stdin.lock().lines() {
            match line {
                Ok(line) => {
                    if tx.send(line).is_err() {
                        break;
                    }
                }
                Err(_) => break,
            }
        }
    });
    while let Some(line) = rx.recv().await {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(message) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };
        let server = Arc::clone(&server);
        tokio::spawn(async move {
            server.handle_message(message).await;
        });
    }
}
