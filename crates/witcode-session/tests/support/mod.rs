#![allow(dead_code)]

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{json, Map, Number, Value as Json};
use tokio::sync::{mpsc, Notify};
use tokio::task::JoinHandle;
use witcode_rpc::{BoxFuture, Channel, ChannelClient, ChannelServer, Error, FrameSink, Value};
use witcode_session::provider_headers::{
    ProviderRequestAuth, ProviderRuntimeHeadersRequest, ProviderRuntimeHeadersResponder,
    ProviderRuntimeHeadersResponderResponse,
};
use witcode_session::{
    register_witcode_session_channel, InMemoryV4Bridge, ModelCatalog, V4HostBridge,
    WitCodeSessionService, WitCodeSessionServiceOptions,
};
use witcode_storage::paths::WitcodePaths;
use witcode_v4::runtime::InMemoryRuntime;

/// Builds the positional-argument array for a channel `call`.
pub fn args(values: Vec<Json>) -> Value {
    Value::from(Json::Array(values))
}

/// Converts a wire value to JSON for assertions.
pub fn to_json(value: &Value) -> Json {
    match value {
        Value::Undefined | Value::Null => Json::Null,
        Value::Bool(inner) => Json::Bool(*inner),
        Value::Int(inner) => Json::Number(Number::from(*inner)),
        Value::Float(inner) => {
            // VQL transmits non-int32 JS numbers as floats; normalize integral
            // values (timestamps, revisions above int32) to JSON integers.
            if inner.is_finite() && inner.fract() == 0.0 && inner.abs() <= 9_007_199_254_740_991.0 {
                Json::Number(Number::from(*inner as i64))
            } else {
                Number::from_f64(*inner)
                    .map(Json::Number)
                    .unwrap_or(Json::Null)
            }
        }
        Value::String(inner) => Json::String(inner.clone()),
        Value::Buffer(bytes) | Value::VSBuffer(bytes) => Json::Array(
            bytes
                .iter()
                .map(|byte| Json::Number(Number::from(*byte)))
                .collect(),
        ),
        Value::Array(items) => Json::Array(items.iter().map(to_json).collect()),
        Value::Object(entries) => {
            let mut object = Map::new();
            for (key, value) in entries {
                object.insert(key.clone(), to_json(value));
            }
            Json::Object(object)
        }
    }
}

pub fn rpc_code(error: &Error) -> Option<String> {
    error.as_rpc()?.code.as_ref().map(|value| match value {
        Value::Int(inner) => inner.to_string(),
        Value::Float(inner) => inner.to_string(),
        Value::String(inner) => inner.clone(),
        other => to_json(other).to_string(),
    })
}

pub fn rpc_data(error: &Error) -> Option<Json> {
    error.as_rpc()?.data.as_ref().map(to_json)
}

#[track_caller]
pub fn assert_code(error: &Error, expected: &str) {
    assert_eq!(
        rpc_code(error).as_deref(),
        Some(expected),
        "unexpected rpc code for `{}`",
        error.message()
    );
}

/// Unique temp directory under `std::env::temp_dir()` cleaned up on drop.
pub struct TestDir {
    path: PathBuf,
}

impl TestDir {
    pub fn new() -> Self {
        let path = std::env::temp_dir().join(format!(
            "witcode-session-test-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&path).expect("create unique temp dir");
        Self { path }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn join(&self, relative: &str) -> PathBuf {
        self.path.join(relative)
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        for _ in 0..200 {
            match std::fs::remove_dir_all(&self.path) {
                Ok(()) => return,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => return,
                Err(_) => std::thread::sleep(Duration::from_millis(10)),
            }
        }
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

/// Wires a real `ChannelClient` <-> `ChannelServer` pair through frame queues,
/// registering the `witcode-session` channel on the server.
pub struct TestEnv {
    pub client: ChannelClient,
    pub service: Arc<WitCodeSessionService>,
    pub paths: WitcodePaths,
    server: ChannelServer<String>,
    tasks: Vec<JoinHandle<()>>,
}

impl TestEnv {
    pub async fn new(
        root: &Path,
        configure: impl FnOnce(&mut WitCodeSessionServiceOptions),
    ) -> Self {
        let paths = WitcodePaths::with_base_dir(root);
        let mut options = WitCodeSessionServiceOptions::new(paths.clone());
        configure(&mut options);
        let service = Arc::new(WitCodeSessionService::new(options));
        Self::with_service_and_paths(service, paths).await
    }

    pub async fn with_service_and_paths(
        service: Arc<WitCodeSessionService>,
        paths: WitcodePaths,
    ) -> Self {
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
            Duration::from_millis(200),
            false,
        );
        register_witcode_session_channel(&server, Arc::clone(&service));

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
            service,
            paths,
            server,
            tasks: vec![server_pump, client_pump],
        }
    }

    pub fn channel(&self) -> Channel {
        self.client.get_channel("witcode-session")
    }

    /// Calls a `witcode-session` method with one params object and returns JSON.
    pub async fn call(&self, command: &str, params: Json) -> Result<Json, Error> {
        let value = self.channel().call(command, args(vec![params])).await?;
        Ok(to_json(&value))
    }

    /// Calls a method and returns the raw wire value (for `void` checks).
    pub async fn call_raw(&self, command: &str, params: Json) -> Result<Value, Error> {
        self.channel().call(command, args(vec![params])).await
    }
}

impl Drop for TestEnv {
    fn drop(&mut self) {
        for task in &self.tasks {
            task.abort();
        }
    }
}

/// Test provider catalog exposing two models and thought levels for `witcode/glm-4.6`.
pub struct TestCatalog;

pub const MODEL_PRIMARY: (&str, &str) = ("witcode", "glm-4.6");
pub const MODEL_SECONDARY: (&str, &str) = ("witcode", "glm-4.6-air");

impl ModelCatalog for TestCatalog {
    fn model_options(&self) -> Vec<Json> {
        vec![
            json!({
                "providerId": MODEL_PRIMARY.0,
                "modelId": MODEL_PRIMARY.1,
                "label": "GLM 4.6",
                "available": true,
                "ref": { "providerId": MODEL_PRIMARY.0, "modelId": MODEL_PRIMARY.1 }
            }),
            json!({
                "providerId": MODEL_SECONDARY.0,
                "modelId": MODEL_SECONDARY.1,
                "label": "GLM 4.6 Air",
                "available": true,
                "ref": { "providerId": MODEL_SECONDARY.0, "modelId": MODEL_SECONDARY.1 }
            }),
        ]
    }

    fn thought_levels(&self, selection: &Json) -> Vec<String> {
        if selection.get("modelId").and_then(Json::as_str) == Some(MODEL_PRIMARY.1) {
            vec!["low".to_string(), "medium".to_string(), "high".to_string()]
        } else {
            Vec::new()
        }
    }

    fn default_thought_level(&self, selection: &Json) -> Option<String> {
        if selection.get("modelId").and_then(Json::as_str) == Some(MODEL_PRIMARY.1) {
            Some("medium".to_string())
        } else {
            None
        }
    }
}

pub fn model_selection(provider: &str, model: &str, level: Option<&str>) -> Json {
    let mut selection = json!({ "providerId": provider, "modelId": model });
    if let Some(level) = level {
        selection["options"] = json!({ "reasoningLevel": level });
    }
    selection
}

pub fn task_target(workspace_path: &str, session_id: &str) -> Json {
    json!({ "workspacePath": workspace_path, "sessionId": session_id })
}

pub fn identity_target(workspace_path: &str, workspace_identity: &str, session_id: &str) -> Json {
    json!({
        "workspacePath": workspace_path,
        "workspaceIdentity": workspace_identity,
        "sessionId": session_id
    })
}

pub fn with_bridge() -> (Arc<InMemoryV4Bridge>, Arc<InMemoryRuntime>) {
    let bridge = Arc::new(InMemoryV4Bridge::new());
    let runtime = Arc::clone(bridge.runtime());
    (bridge, runtime)
}

pub fn bridge_option(bridge: &Arc<InMemoryV4Bridge>) -> Option<Arc<dyn V4HostBridge>> {
    Some(Arc::clone(bridge) as Arc<dyn V4HostBridge>)
}

pub async fn runtime_snapshot_json(runtime: &InMemoryRuntime, session_id: &str) -> Option<Json> {
    runtime
        .snapshot(session_id)
        .await
        .map(|snapshot| serde_json::to_value(snapshot).expect("serialize v4 snapshot"))
}

pub fn open_session_db(paths: &WitcodePaths) -> rusqlite::Connection {
    rusqlite::Connection::open(paths.session_db_path()).expect("open session sqlite db")
}

/// Recording provider headers responder with injectable auth resolution,
/// delivery failure, and an optional async gate for concurrency tests.
#[derive(Default)]
pub struct MockResponder {
    pub auth: Mutex<Option<Result<Option<ProviderRequestAuth>, String>>>,
    pub responses: Mutex<Vec<ProviderRuntimeHeadersResponderResponse>>,
    pub requests: Mutex<Vec<ProviderRuntimeHeadersRequest>>,
    pub delivery_error: Mutex<Option<String>>,
    pub entered: Mutex<Option<Arc<Notify>>>,
    pub release: Mutex<Option<Arc<Notify>>>,
}

impl MockResponder {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn set_auth(&self, auth: Result<Option<ProviderRequestAuth>, String>) {
        *self.auth.lock().unwrap() = Some(auth);
    }

    pub fn set_delivery_error(&self, message: Option<&str>) {
        *self.delivery_error.lock().unwrap() = message.map(str::to_string);
    }

    pub fn set_gate(&self, entered: Arc<Notify>, release: Arc<Notify>) {
        *self.entered.lock().unwrap() = Some(entered);
        *self.release.lock().unwrap() = Some(release);
    }

    pub fn recorded_responses(&self) -> Vec<ProviderRuntimeHeadersResponderResponse> {
        self.responses.lock().unwrap().clone()
    }

    pub fn recorded_requests(&self) -> Vec<ProviderRuntimeHeadersRequest> {
        self.requests.lock().unwrap().clone()
    }
}

impl ProviderRuntimeHeadersResponder for MockResponder {
    fn resolve_account_request_auth<'a>(
        &'a self,
        _request: &'a ProviderRuntimeHeadersRequest,
    ) -> BoxFuture<'a, Result<Option<ProviderRequestAuth>, String>> {
        Box::pin(async move {
            let entered = self.entered.lock().unwrap().clone();
            if let Some(entered) = entered {
                entered.notify_one();
            }
            let release = self.release.lock().unwrap().clone();
            if let Some(release) = release {
                release.notified().await;
            }
            match self.auth.lock().unwrap().clone() {
                None => Ok(None),
                Some(result) => result,
            }
        })
    }

    fn respond<'a>(
        &'a self,
        request: &'a ProviderRuntimeHeadersRequest,
        response: ProviderRuntimeHeadersResponderResponse,
    ) -> BoxFuture<'a, Result<(), String>> {
        Box::pin(async move {
            self.requests.lock().unwrap().push(request.clone());
            self.responses.lock().unwrap().push(response);
            match self.delivery_error.lock().unwrap().clone() {
                Some(message) => Err(message),
                None => Ok(()),
            }
        })
    }
}
