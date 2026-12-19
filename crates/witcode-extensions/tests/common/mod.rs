#![allow(dead_code)]

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::{json, Map, Value as Json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use witcode_extensions::{
    ExtensionHostBackend, ExtensionHostError, ExtensionHostState, ExtensionHostStatus,
    ExtensionSandboxRegistrar, HostSubscription, MentionToolBackend, MentionToolRequest,
    MentionToolResponse,
};
use witcode_rpc::{
    ChannelClient, ChannelServer, Error, EventSubscription, FrameSink, ServerChannel, Value,
};
use witcode_storage::paths::WitcodePaths;

pub type TestServer = ChannelServer<String>;

/// Unique temporary directory under the OS temp dir, removed on drop.
pub struct TempDir {
    path: PathBuf,
}

impl TempDir {
    pub fn new(prefix: &str) -> Self {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or(0);
        let counter = COUNTER.fetch_add(1, Ordering::SeqCst);
        let path = std::env::temp_dir().join(format!(
            "witcode-extensions-test-{prefix}-{}-{nanos}-{counter}",
            std::process::id()
        ));
        std::fs::create_dir_all(&path).expect("create temp dir");
        Self { path }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn join(&self, relative: &str) -> PathBuf {
        self.path.join(relative)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

/// Wires a Rust `ChannelClient` and `ChannelServer` through two async frame queues.
pub struct Harness {
    pub client: ChannelClient,
    pub server: TestServer,
    tasks: Vec<JoinHandle<()>>,
}

impl Harness {
    pub async fn new(timeout: Duration) -> Self {
        let (client_to_server_tx, mut client_to_server_rx) = mpsc::unbounded_channel::<Vec<u8>>();
        let (server_to_client_tx, mut server_to_client_rx) = mpsc::unbounded_channel::<Vec<u8>>();

        let client_sink: FrameSink = Arc::new(move |frame: Vec<u8>| {
            let _ = client_to_server_tx.send(frame);
        });
        let client = ChannelClient::new(client_sink);

        let server_sink: FrameSink = Arc::new(move |frame: Vec<u8>| {
            let _ = server_to_client_tx.send(frame);
        });
        let server = ChannelServer::<String>::with_options(
            server_sink,
            "test-ctx".to_owned(),
            timeout,
            false,
        );

        let server_for_pump = server.clone();
        let server_pump = tokio::spawn(async move {
            while let Some(frame) = client_to_server_rx.recv().await {
                if let Err(error) = server_for_pump.handle_message(&frame) {
                    eprintln!("harness server decode error: {error}");
                }
            }
        });
        let client_for_pump = client.clone();
        let client_pump = tokio::spawn(async move {
            while let Some(frame) = server_to_client_rx.recv().await {
                if let Err(error) = client_for_pump.handle_message(&frame) {
                    eprintln!("harness client decode error: {error}");
                }
            }
        });

        client
            .wait_initialized()
            .await
            .expect("client should receive Initialize");

        Self {
            client,
            server,
            tasks: vec![server_pump, client_pump],
        }
    }
}

impl Drop for Harness {
    fn drop(&mut self) {
        for task in &self.tasks {
            task.abort();
        }
    }
}

pub fn args(values: Vec<Json>) -> Value {
    Value::from(Json::Array(values))
}

pub fn to_json(value: &Value) -> Json {
    witcode_extensions::wire::value_to_json(value)
}

pub fn read_json(path: &Path) -> Json {
    let text = std::fs::read_to_string(path)
        .unwrap_or_else(|error| panic!("unable to read {}: {error}", path.display()));
    serde_json::from_str(&text)
        .unwrap_or_else(|error| panic!("invalid json in {}: {error}", path.display()))
}

pub fn write_json(path: &Path, value: &Json) {
    write_text(
        path,
        &format!(
            "{}\n",
            serde_json::to_string_pretty(value).expect("serialize fixture")
        ),
    );
}

pub fn write_text(path: &Path, content: &str) {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).expect("create parent directories");
    }
    std::fs::write(path, content).expect("write fixture file");
}

pub fn error_message(error: &Error) -> String {
    error.message()
}

pub fn error_code(error: &Error) -> Option<String> {
    error
        .as_rpc()
        .and_then(|rpc| rpc.code.as_ref())
        .and_then(|code| code.as_str())
        .map(ToOwned::to_owned)
}

pub async fn call_json(channel: &witcode_rpc::Channel, method: &str, params: Json) -> Json {
    let result = channel
        .call(method, args(vec![params]))
        .await
        .unwrap_or_else(|error| panic!("{method} failed: {error}"));
    to_json(&result)
}

pub async fn call_void(channel: &witcode_rpc::Channel, method: &str, params: Json) {
    let result = channel
        .call(method, args(vec![params]))
        .await
        .unwrap_or_else(|error| panic!("{method} failed: {error}"));
    assert!(
        matches!(result, Value::Undefined),
        "{method} should return void"
    );
}

pub async fn call_error(channel: &witcode_rpc::Channel, method: &str, params: Json) -> Error {
    channel
        .call(method, args(vec![params]))
        .await
        .err()
        .unwrap_or_else(|| panic!("{method} should fail"))
}

pub async fn recv_json(subscription: &mut EventSubscription) -> Json {
    let value = tokio::time::timeout(Duration::from_secs(5), subscription.recv())
        .await
        .expect("timed out waiting for event")
        .expect("event stream closed");
    to_json(&value)
}

pub async fn expect_no_event(subscription: &mut EventSubscription, ms: u64) {
    if let Ok(Some(value)) =
        tokio::time::timeout(Duration::from_millis(ms), subscription.recv()).await
    {
        panic!("unexpected event: {}", to_json(&value));
    }
}

/// Invokes `ServerChannel::listen` directly. `ChannelClient::listen` always resolves once the
/// `EventListen` frame is sent (server-side failures arrive later as `EventError` frames), so
/// unknown-event error text has to be asserted against the server channel implementation.
pub fn direct_listen(
    channel: &impl ServerChannel<String>,
    event: &str,
    arg: Value,
) -> Result<witcode_rpc::Subscription, Error> {
    let listener: witcode_rpc::EventListener = Arc::new(|_| {});
    channel.listen(Arc::new("direct-ctx".to_owned()), event, arg, listener)
}

pub fn direct_listen_error(channel: &impl ServerChannel<String>, event: &str, arg: Value) -> Error {
    match direct_listen(channel, event, arg) {
        Ok(_) => panic!("listen({event}) should be rejected"),
        Err(error) => error,
    }
}

// ── plugin fixtures ──────────────────────────────────────────────────────────

pub fn set_user_plugin_dirs(paths: &WitcodePaths, dirs: &[PathBuf]) {
    let config_path = paths.cli_config_file();
    let mut config = if config_path.exists() {
        read_json(&config_path)
    } else {
        json!({})
    };
    let object = config.as_object_mut().expect("config object");
    let plugins = object
        .entry("plugins".to_owned())
        .or_insert_with(|| json!({}));
    plugins["dirs"] = json!(dirs
        .iter()
        .map(|dir| dir.to_string_lossy().into_owned())
        .collect::<Vec<_>>());
    write_json(&config_path, &config);
}

pub fn write_plugin_manifest(root: &Path, manifest: &Json) {
    write_json(&root.join(".witcode-plugin").join("plugin.json"), manifest);
}

pub fn command_markdown(name: &str, description: &str) -> String {
    format!("---\nname: {name}\ndescription: {description}\n---\n\nDo something.\n")
}

pub fn demo_manifest(name: &str, version: &str, description: &str) -> Json {
    json!({
        "name": name,
        "version": version,
        "description": description,
        "author": { "name": "WitCode", "url": "https://example.invalid/witcode" },
        "homepage": "https://example.invalid/demo",
        "userConfig": {
            "apiKey": { "type": "string", "sensitive": true, "title": "API Key" },
            "greeting": { "type": "string", "default": "hi", "title": "Greeting" }
        },
        "mcpServers": { "weather": { "command": "node", "args": ["server.js"] } }
    })
}

/// Creates `<market_dir>` as a local marketplace with `demo` and `app` (depends on `demo`).
pub fn create_demo_marketplace(market_dir: &Path) {
    let demo_dir = market_dir.join("plugins").join("demo");
    let app_dir = market_dir.join("plugins").join("app");
    write_plugin_manifest(&demo_dir, &demo_manifest("demo", "1.0.0", "Demo plugin"));
    write_text(
        &demo_dir.join("commands").join("hello.md"),
        &command_markdown("hello", "Say hello"),
    );
    write_text(
        &demo_dir.join("skills").join("greet").join("SKILL.md"),
        "---\nname: greet\ndescription: Greet skill\n---\nBody\n",
    );
    write_plugin_manifest(
        &app_dir,
        &json!({
            "name": "app",
            "version": "0.2.0",
            "description": "App plugin depending on demo",
            "commands": "commands"
        }),
    );
    write_text(
        &app_dir.join("commands").join("run.md"),
        &command_markdown("run", "Run app"),
    );
    write_json(
        &market_dir.join("marketplace.json"),
        &json!({
            "name": "local-test",
            "description": "Local test marketplace",
            "plugins": [
                {
                    "name": "demo",
                    "source": "./plugins/demo",
                    "version": "1.0.0",
                    "description": "Demo plugin",
                    "displayName": "Demo Plugin",
                    "icon": "sparkles",
                    "componentTypes": ["command", "skill", "mcp"]
                },
                {
                    "name": "app",
                    "source": "./plugins/app",
                    "version": "0.2.0",
                    "description": "App plugin depending on demo",
                    "dependencies": ["demo"],
                    "displayName": "App Plugin",
                    "componentTypes": ["command"]
                }
            ]
        }),
    );
}

pub fn extension_manifest() -> Json {
    json!({
        "name": "demo-ext",
        "version": "1.2.0",
        "description": "Demo extension plugin",
        "author": { "name": "WitCode", "url": "https://example.invalid/witcode" },
        "homepage": "https://example.invalid/demo-ext",
        "commands": "commands",
        "skills": "skills",
        "mcpServers": { "weather": { "command": "node", "args": ["server.js"] } },
        "hooks": {
            "PreToolUse": [
                {
                    "matcher": "Bash",
                    "hooks": [{ "type": "command", "command": "echo hi" }]
                }
            ]
        },
        "extension": {
            "engines": { "witcode": "^1.4.0" },
            "main": "dist/main.js",
            "activationEvents": ["onAvailable"],
            "grants": ["sessions.read", "sessions.write", "notifications"],
            "protocols": { "sessions": 1, "rows": 4 },
            "contributes": {
                "commands": [
                    { "id": "hello", "title": "Hello" },
                    { "id": "status", "title": { "en": "Status", "zh-CN": "状态" } }
                ],
                "views": [
                    { "id": "panel", "title": "Panel", "icon": "layout-panel-left" },
                    { "id": "app-view", "title": "App View", "scope": "app" }
                ]
            }
        },
        "slots": {
            "composer.status": [
                { "id": "status-item", "target": { "command": "status" }, "title": "Status" }
            ],
            "composer.mention": [
                { "id": "mention-cmd", "target": { "command": "hello" } },
                { "id": "mention-tool", "target": { "tool": "lookup" } }
            ],
            "sidePane.launcher": [
                { "id": "open-panel", "target": { "view": "panel" }, "order": 5 }
            ],
            "file.viewer": [
                {
                    "id": "file-viewer",
                    "target": { "view": "panel" },
                    "fileExtensions": [".TXT", ".md", ".txt"]
                }
            ],
            "unknown.slot": [
                { "id": "x", "target": { "tool": "t" } }
            ]
        }
    })
}

/// Creates `<base>/plugins/demo-ext` with the extension manifest and registers it in the user
/// plugin `dirs` config. Returns the plugin directory.
pub fn setup_extension_plugin(base: &Path, paths: &WitcodePaths) -> PathBuf {
    let plugin_dir = base.join("plugins").join("demo-ext");
    write_plugin_manifest(&plugin_dir, &extension_manifest());
    write_text(
        &plugin_dir.join("commands").join("hello.md"),
        &command_markdown("hello", "Say hello"),
    );
    write_text(
        &plugin_dir.join("skills").join("greet").join("SKILL.md"),
        "---\nname: greet\ndescription: Greet skill\n---\nBody\n",
    );
    set_user_plugin_dirs(paths, std::slice::from_ref(&plugin_dir));
    plugin_dir
}

/// Creates another extension plugin directory with a minimal extension manifest.
pub fn create_minimal_extension_plugin(root: &Path, name: &str, version: &str) {
    write_json(
        &root.join(".witcode-plugin").join("plugin.json"),
        &json!({
            "name": name,
            "version": version,
            "description": "Minimal extension",
            "extension": {
                "engines": { "witcode": "^1.4.0" },
                "main": "dist/main.js",
                "grants": ["sessions.read"],
                "contributes": {
                    "commands": [{ "id": "ping", "title": "Ping" }],
                    "views": [{ "id": "mini", "title": "Mini" }]
                }
            }
        }),
    );
}

// ── fake extension host backend ──────────────────────────────────────────────

type StatusListener = Arc<dyn Fn(ExtensionHostStatus) + Send + Sync>;
type JsonCallback = Arc<dyn Fn(Json) + Send + Sync>;
type LogsCallback = Arc<dyn Fn(Vec<Json>) + Send + Sync>;

pub struct TestHostState {
    pub status: ExtensionHostStatus,
    pub contribution_snapshot: Option<Json>,
    pub execute_result: Option<Result<Json, ExtensionHostError>>,
    pub execute_commands: Vec<Json>,
    pub open_view_result: Option<Result<Json, ExtensionHostError>>,
    pub open_view_inputs: Vec<Json>,
    pub view_request_result: Option<Result<Json, ExtensionHostError>>,
    pub view_requests: Vec<Json>,
    pub close_view_error: Option<ExtensionHostError>,
    pub closed_views: Vec<String>,
    pub get_logs_result: Option<Result<Json, ExtensionHostError>>,
    pub get_logs_calls: Vec<Option<u64>>,
    pub reloads: usize,
    pub declarations: Vec<Json>,
}

pub struct TestHostBackend {
    pub state: Mutex<TestHostState>,
    status_listeners: Arc<Mutex<Vec<(u64, StatusListener)>>>,
    contribution_listeners: Arc<Mutex<Vec<(u64, JsonCallback)>>>,
    logs_listeners: Arc<Mutex<Vec<(u64, LogsCallback)>>>,
    notification_listeners: Arc<Mutex<Vec<(u64, JsonCallback)>>>,
    next_id: AtomicU64,
}

impl TestHostBackend {
    pub fn running(gen: u32) -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(TestHostState {
                status: ExtensionHostStatus::running(gen),
                contribution_snapshot: None,
                execute_result: None,
                execute_commands: Vec::new(),
                open_view_result: None,
                open_view_inputs: Vec::new(),
                view_request_result: None,
                view_requests: Vec::new(),
                close_view_error: None,
                closed_views: Vec::new(),
                get_logs_result: None,
                get_logs_calls: Vec::new(),
                reloads: 0,
                declarations: Vec::new(),
            }),
            status_listeners: Arc::new(Mutex::new(Vec::new())),
            contribution_listeners: Arc::new(Mutex::new(Vec::new())),
            logs_listeners: Arc::new(Mutex::new(Vec::new())),
            notification_listeners: Arc::new(Mutex::new(Vec::new())),
            next_id: AtomicU64::new(0),
        })
    }

    fn next(&self) -> u64 {
        self.next_id.fetch_add(1, Ordering::SeqCst) + 1
    }

    pub fn emit_status(&self, status: ExtensionHostStatus) {
        self.state.lock().unwrap().status = status.clone();
        let listeners: Vec<StatusListener> = self
            .status_listeners
            .lock()
            .unwrap()
            .iter()
            .map(|(_, listener)| Arc::clone(listener))
            .collect();
        for listener in listeners {
            listener(status.clone());
        }
    }

    pub fn emit_contribution(&self, message: Json) {
        let listeners: Vec<JsonCallback> = self
            .contribution_listeners
            .lock()
            .unwrap()
            .iter()
            .map(|(_, listener)| Arc::clone(listener))
            .collect();
        for listener in listeners {
            listener(message.clone());
        }
    }

    pub fn emit_logs(&self, entries: Vec<Json>) {
        let listeners: Vec<LogsCallback> = self
            .logs_listeners
            .lock()
            .unwrap()
            .iter()
            .map(|(_, listener)| Arc::clone(listener))
            .collect();
        for listener in listeners {
            listener(entries.clone());
        }
    }

    pub fn emit_view_notification(&self, instance_id: &str, method: &str, params: Option<Json>) {
        let mut payload = Map::new();
        payload.insert("instanceId".to_owned(), json!(instance_id));
        payload.insert("method".to_owned(), json!(method));
        if let Some(params) = params {
            payload.insert("params".to_owned(), params);
        }
        let payload = Json::Object(payload);
        let listeners: Vec<JsonCallback> = self
            .notification_listeners
            .lock()
            .unwrap()
            .iter()
            .map(|(_, listener)| Arc::clone(listener))
            .collect();
        for listener in listeners {
            listener(payload.clone());
        }
    }
}

impl ExtensionHostBackend for TestHostBackend {
    fn status(&self) -> ExtensionHostStatus {
        self.state.lock().unwrap().status.clone()
    }

    fn contribution_snapshot(&self) -> Option<Json> {
        self.state.lock().unwrap().contribution_snapshot.clone()
    }

    fn execute_command(&self, invocation: &Json) -> Result<Json, ExtensionHostError> {
        let mut state = self.state.lock().unwrap();
        state.execute_commands.push(invocation.clone());
        match &state.execute_result {
            Some(result) => result.clone(),
            None => Ok(Json::Null),
        }
    }

    fn open_view(&self, input: &Json) -> Result<Json, ExtensionHostError> {
        let mut state = self.state.lock().unwrap();
        state.open_view_inputs.push(input.clone());
        match &state.open_view_result {
            Some(result) => result.clone(),
            None => Ok(json!({ "contents": [] })),
        }
    }

    fn view_request(&self, input: &Json) -> Result<Json, ExtensionHostError> {
        let mut state = self.state.lock().unwrap();
        state.view_requests.push(input.clone());
        match &state.view_request_result {
            Some(result) => result.clone(),
            None => Ok(json!({})),
        }
    }

    fn close_view(&self, instance_id: &str) -> Result<(), ExtensionHostError> {
        let mut state = self.state.lock().unwrap();
        state.closed_views.push(instance_id.to_owned());
        match &state.close_view_error {
            Some(error) => Err(error.clone()),
            None => Ok(()),
        }
    }

    fn get_logs(&self, since_seq: Option<u64>) -> Result<Json, ExtensionHostError> {
        let mut state = self.state.lock().unwrap();
        state.get_logs_calls.push(since_seq);
        match &state.get_logs_result {
            Some(result) => result.clone(),
            None => Ok(json!({ "entries": [], "lastSeq": 0 })),
        }
    }

    fn reload(&self) -> Result<(), ExtensionHostError> {
        self.state.lock().unwrap().reloads += 1;
        Ok(())
    }

    fn set_declarations(&self, declarations: &Json) -> Result<(), ExtensionHostError> {
        self.state
            .lock()
            .unwrap()
            .declarations
            .push(declarations.clone());
        Ok(())
    }

    fn subscribe_status(&self, listener: StatusListener) -> HostSubscription {
        let id = self.next();
        self.status_listeners
            .lock()
            .unwrap()
            .push((id, Arc::clone(&listener)));
        let listeners = Arc::clone(&self.status_listeners);
        HostSubscription::new(move || {
            listeners
                .lock()
                .unwrap()
                .retain(|(entry_id, _)| *entry_id != id);
        })
    }

    fn subscribe_contributions(&self, listener: JsonCallback) -> HostSubscription {
        let id = self.next();
        self.contribution_listeners
            .lock()
            .unwrap()
            .push((id, Arc::clone(&listener)));
        let listeners = Arc::clone(&self.contribution_listeners);
        HostSubscription::new(move || {
            listeners
                .lock()
                .unwrap()
                .retain(|(entry_id, _)| *entry_id != id);
        })
    }

    fn subscribe_logs(&self, listener: LogsCallback) -> HostSubscription {
        let id = self.next();
        self.logs_listeners
            .lock()
            .unwrap()
            .push((id, Arc::clone(&listener)));
        let listeners = Arc::clone(&self.logs_listeners);
        HostSubscription::new(move || {
            listeners
                .lock()
                .unwrap()
                .retain(|(entry_id, _)| *entry_id != id);
        })
    }

    fn subscribe_view_notifications(&self, listener: JsonCallback) -> HostSubscription {
        let id = self.next();
        self.notification_listeners
            .lock()
            .unwrap()
            .push((id, Arc::clone(&listener)));
        let listeners = Arc::clone(&self.notification_listeners);
        HostSubscription::new(move || {
            listeners
                .lock()
                .unwrap()
                .retain(|(entry_id, _)| *entry_id != id);
        })
    }
}

/// Fake sandbox registrar recording every registration input.
pub struct TestSandboxRegistrar {
    pub inputs: Mutex<Vec<Json>>,
    pub result: Mutex<Option<Result<Json, ExtensionHostError>>>,
}

impl TestSandboxRegistrar {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            inputs: Mutex::new(Vec::new()),
            result: Mutex::new(None),
        })
    }
}

impl ExtensionSandboxRegistrar for TestSandboxRegistrar {
    fn register_sandbox(&self, input: &Json) -> Result<Json, ExtensionHostError> {
        self.inputs.lock().unwrap().push(input.clone());
        match &*self.result.lock().unwrap() {
            Some(result) => result.clone(),
            None => Ok(json!({
                "sandboxId": "sbx-1",
                "initId": "init-1",
                "shellUrl": "https://sandbox.invalid/shell",
                "partition": "persist:plugin",
            })),
        }
    }
}

/// Fake mention tool backend.
pub struct TestMentionTools {
    pub requests: Mutex<Vec<MentionToolRequest>>,
    pub result: Mutex<Result<MentionToolResponse, ExtensionHostError>>,
}

impl TestMentionTools {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            requests: Mutex::new(Vec::new()),
            result: Mutex::new(Ok(MentionToolResponse {
                supported: true,
                items: json!([]),
            })),
        })
    }
}

impl MentionToolBackend for TestMentionTools {
    fn call_mention_tool(
        &self,
        request: &MentionToolRequest,
    ) -> Result<MentionToolResponse, ExtensionHostError> {
        self.requests.lock().unwrap().push(request.clone());
        self.result.lock().unwrap().clone()
    }
}

/// Minimal local HTTP server used to exercise injected marketplace base URLs (no real network).
pub async fn spawn_http_server(
    responses: HashMap<String, (u16, String)>,
) -> (String, JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind local server");
    let address = listener.local_addr().expect("local addr");
    let responses = Arc::new(responses);
    let handle = tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                break;
            };
            let responses = Arc::clone(&responses);
            tokio::spawn(async move {
                let mut buffer = Vec::new();
                let mut chunk = [0u8; 1024];
                loop {
                    let Ok(read) = socket.read(&mut chunk).await else {
                        return;
                    };
                    if read == 0 {
                        break;
                    }
                    buffer.extend_from_slice(&chunk[..read]);
                    if buffer.windows(4).any(|window| window == b"\r\n\r\n") {
                        break;
                    }
                    if buffer.len() > 16 * 1024 {
                        break;
                    }
                }
                let request = String::from_utf8_lossy(&buffer);
                let path = request
                    .lines()
                    .next()
                    .and_then(|line| line.split_whitespace().nth(1))
                    .unwrap_or("/");
                let path = path.split('?').next().unwrap_or("/").to_owned();
                let (status, body) = responses
                    .get(&path)
                    .cloned()
                    .unwrap_or_else(|| (404, "{\"error\":\"not found\"}".to_owned()));
                let reason = match status {
                    200 => "OK",
                    404 => "Not Found",
                    500 => "Internal Server Error",
                    _ => "Status",
                };
                let response = format!(
                    "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = socket.write_all(response.as_bytes()).await;
                let _ = socket.shutdown().await;
            });
        }
    });
    (format!("http://{address}"), handle)
}

pub fn json_response_map(entries: Vec<(&str, Json)>) -> HashMap<String, (u16, String)> {
    entries
        .into_iter()
        .map(|(path, value)| (path.to_owned(), (200, value.to_string())))
        .collect()
}

pub fn host_extension_status(
    state: ExtensionHostState,
    gen: u32,
    reason: Option<&str>,
) -> ExtensionHostStatus {
    ExtensionHostStatus {
        state,
        gen,
        reason: reason.map(ToOwned::to_owned),
    }
}
