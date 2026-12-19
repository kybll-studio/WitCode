#![allow(dead_code)]

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{json, Map, Number, Value as Json};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use witcode_agent::error::CoreError;
use witcode_agent::provider::{ModelProvider, ModelRequest, ModelStreamEvent, ProviderCallContext};
use witcode_agent::types::{ModelTextResult, ModelToolCall, ModelUsage};
use witcode_host::StaticProviderResolver;
use witcode_rpc::{ChannelClient, ChannelServer, Error, EventSubscription, FrameSink, Value};
use witcode_storage::paths::WitcodePaths;
use witcode_task_service::{
    BotAttachmentUploader, SessionMessageDeliveryPort, WitCodeTaskService,
    WitCodeTaskServiceOptions,
};

static NEXT_TEMP_ID: AtomicU64 = AtomicU64::new(0);

/// Unique temporary directory under `std::env::temp_dir()` cleaned up on drop.
pub struct TempDir {
    path: PathBuf,
}

impl TempDir {
    pub fn new(prefix: &str) -> Self {
        let id = NEXT_TEMP_ID.fetch_add(1, Ordering::SeqCst);
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or(0);
        let path = std::env::temp_dir().join(format!(
            "witcode-task-service-{prefix}-{}-{nanos}-{id}",
            std::process::id()
        ));
        std::fs::create_dir_all(&path).expect("create unique temp dir");
        Self { path }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn join(&self, name: &str) -> PathBuf {
        self.path.join(name)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        for _ in 0..20 {
            match std::fs::remove_dir_all(&self.path) {
                Ok(()) => return,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => return,
                Err(_) => std::thread::sleep(Duration::from_millis(25)),
            }
        }
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

/// Wires a real `ChannelClient` <-> `ChannelServer` pair with the `witcode-task`
/// channel registered.
pub struct Harness {
    pub client: ChannelClient,
    pub server: ChannelServer<String>,
    tasks: Vec<JoinHandle<()>>,
    channel: witcode_rpc::Channel,
}

impl Harness {
    pub async fn new(service: WitCodeTaskService, timeout: Duration) -> Self {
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
            "witcode-task-test-ctx".to_owned(),
            timeout,
            true,
        );
        witcode_task_service::register_witcode_task_channel(&server, service);

        let server_for_pump = server.clone();
        let server_pump = tokio::spawn(async move {
            while let Some(frame) = client_to_server_rx.recv().await {
                let _ = server_for_pump.handle_message(&frame);
            }
        });
        let client_for_pump = client.clone();
        let client_pump = tokio::spawn(async move {
            while let Some(frame) = server_to_client_rx.recv().await {
                let _ = client_for_pump.handle_message(&frame);
            }
        });

        server.ready();
        client
            .wait_initialized()
            .await
            .expect("client should receive Initialize");
        let channel = client.get_channel("witcode-task");
        Self {
            client,
            server,
            tasks: vec![server_pump, client_pump],
            channel,
        }
    }

    pub async fn call_raw(&self, method: &str, params: Json) -> Result<Json, Error> {
        let result = self.channel.call(method, args(vec![params])).await?;
        Ok(to_json(&result))
    }

    pub async fn call_ok(&self, method: &str, params: Json) -> Json {
        self.call_raw(method, params)
            .await
            .unwrap_or_else(|error| panic!("{method} failed: {}", error.message()))
    }

    pub async fn call_no_args(&self, method: &str) -> Result<Json, Error> {
        let result = self.channel.call(method, args(vec![])).await?;
        Ok(to_json(&result))
    }

    pub async fn listen(&self, event: &str, arg: Json) -> EventSubscription {
        self.channel
            .listen(event, Value::from(arg))
            .await
            .unwrap_or_else(|error| panic!("listen {event} failed: {}", error.message()))
    }
}

impl Drop for Harness {
    fn drop(&mut self) {
        for task in &self.tasks {
            task.abort();
        }
    }
}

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

pub async fn recv_until<F>(
    subscription: &mut EventSubscription,
    mut predicate: F,
    timeout: Duration,
) -> Option<Json>
where
    F: FnMut(&Json) -> bool,
{
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return None;
        }
        match tokio::time::timeout(remaining, subscription.recv()).await {
            Ok(Some(value)) => {
                let json = to_json(&value);
                if predicate(&json) {
                    return Some(json);
                }
            }
            Ok(None) => return None,
            Err(_) => return None,
        }
    }
}

pub async fn recv_within(subscription: &mut EventSubscription, timeout: Duration) -> Option<Json> {
    recv_until(subscription, |_| true, timeout).await
}

// ---------------------------------------------------------------------------
// Scripted mock ModelProvider
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub enum MockStep {
    Text {
        text: String,
        reasoning: Option<String>,
        chunks: Option<Vec<String>>,
        delay_ms: u64,
    },
    ToolCall {
        id: String,
        name: String,
        input: Json,
        text: Option<String>,
    },
    Error {
        message: String,
    },
}

impl MockStep {
    pub fn text(text: impl Into<String>) -> Self {
        Self::Text {
            text: text.into(),
            reasoning: None,
            chunks: None,
            delay_ms: 0,
        }
    }

    pub fn delayed_text(text: impl Into<String>, delay_ms: u64) -> Self {
        Self::Text {
            text: text.into(),
            reasoning: None,
            chunks: None,
            delay_ms,
        }
    }

    pub fn streamed(text: impl Into<String>, reasoning: Option<&str>, chunks: Vec<&str>) -> Self {
        Self::Text {
            text: text.into(),
            reasoning: reasoning.map(str::to_string),
            chunks: Some(chunks.into_iter().map(str::to_string).collect()),
            delay_ms: 0,
        }
    }

    pub fn tool_call(id: &str, name: &str, input: Json) -> Self {
        Self::ToolCall {
            id: id.to_string(),
            name: name.to_string(),
            input,
            text: None,
        }
    }

    pub fn error(message: impl Into<String>) -> Self {
        Self::Error {
            message: message.into(),
        }
    }
}

pub struct ScriptedProvider {
    steps: Mutex<VecDeque<MockStep>>,
    calls: AtomicUsize,
    stream_texts: Mutex<Vec<String>>,
}

impl ScriptedProvider {
    pub fn new(steps: Vec<MockStep>) -> Arc<Self> {
        Arc::new(Self {
            steps: Mutex::new(steps.into()),
            calls: AtomicUsize::new(0),
            stream_texts: Mutex::new(Vec::new()),
        })
    }

    pub fn text(text: &str) -> Arc<Self> {
        Self::new(vec![MockStep::text(text)])
    }

    pub fn call_count(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }

    pub fn push_step(&self, step: MockStep) {
        self.steps
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push_back(step);
    }

    /// Message texts observed by each `stream_text` call, in order.
    pub fn stream_texts(&self) -> Vec<String> {
        self.stream_texts
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }
}

fn usage() -> ModelUsage {
    ModelUsage {
        input_tokens: Some(10),
        output_tokens: Some(2),
        total_tokens: Some(12),
        cache_read_tokens: None,
        cache_write_tokens: None,
        reasoning_tokens: None,
        server_tool_use: None,
    }
}

impl ModelProvider for ScriptedProvider {
    fn stream_text<'a>(
        &'a self,
        request: ModelRequest,
        ctx: ProviderCallContext<'a>,
    ) -> witcode_agent::BoxFuture<'a, Result<ModelTextResult, CoreError>> {
        Box::pin(async move {
            self.calls.fetch_add(1, Ordering::SeqCst);
            {
                let mut recorded = self
                    .stream_texts
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                recorded.push(
                    request
                        .messages
                        .iter()
                        .map(|message| match &message.content {
                            witcode_agent::types::MessageContent::Text(text) => text.clone(),
                            witcode_agent::types::MessageContent::Blocks(blocks) => blocks
                                .iter()
                                .filter_map(|block| match block {
                                    witcode_agent::types::ContentBlock::Text { text, .. } => {
                                        Some(text.clone())
                                    }
                                    _ => None,
                                })
                                .collect::<Vec<_>>()
                                .join("\n"),
                        })
                        .collect::<Vec<_>>()
                        .join("\n"),
                );
            }
            let step = self
                .steps
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .pop_front()
                .unwrap_or_else(|| MockStep::text("mock reply"));
            match step {
                MockStep::Error { message } => Err(CoreError::model_error(message, false)),
                MockStep::Text {
                    text,
                    reasoning,
                    chunks,
                    delay_ms,
                } => {
                    if delay_ms > 0 {
                        let ticks = delay_ms.div_ceil(10);
                        for _ in 0..ticks {
                            if ctx.cancel.is_cancelled() {
                                return Err(CoreError::turn_cancelled());
                            }
                            tokio::time::sleep(Duration::from_millis(10)).await;
                        }
                    }
                    if ctx.cancel.is_cancelled() {
                        return Err(CoreError::turn_cancelled());
                    }
                    if let Some(reasoning) = reasoning {
                        (ctx.on_event)(ModelStreamEvent::ReasoningStart {
                            id: "r1".to_string(),
                            provider_metadata: None,
                        });
                        for chunk in reasoning.split_inclusive(' ') {
                            (ctx.on_event)(ModelStreamEvent::ReasoningDelta {
                                id: Some("r1".to_string()),
                                text: chunk.to_string(),
                                provider_metadata: None,
                            });
                        }
                        (ctx.on_event)(ModelStreamEvent::ReasoningEnd {
                            id: "r1".to_string(),
                            provider_metadata: None,
                        });
                    }
                    (ctx.on_event)(ModelStreamEvent::TextStart {
                        id: "t1".to_string(),
                        provider_replay: None,
                    });
                    let parts = chunks.unwrap_or_else(|| vec![text.clone()]);
                    for chunk in parts {
                        if ctx.cancel.is_cancelled() {
                            return Err(CoreError::turn_cancelled());
                        }
                        (ctx.on_event)(ModelStreamEvent::TextDelta {
                            id: Some("t1".to_string()),
                            text: chunk,
                            provider_replay: None,
                        });
                    }
                    (ctx.on_event)(ModelStreamEvent::TextEnd {
                        id: "t1".to_string(),
                        provider_replay: None,
                    });
                    Ok(ModelTextResult {
                        text,
                        text_blocks: None,
                        finish_reason: "stop".to_string(),
                        usage: usage(),
                        reasoning: None,
                        tool_calls: None,
                        sources: None,
                        provider_metadata: None,
                        signed_reasoning_reset: false,
                    })
                }
                MockStep::ToolCall {
                    id,
                    name,
                    input,
                    text,
                } => {
                    if let Some(text) = text.as_ref() {
                        (ctx.on_event)(ModelStreamEvent::TextStart {
                            id: "t1".to_string(),
                            provider_replay: None,
                        });
                        (ctx.on_event)(ModelStreamEvent::TextDelta {
                            id: Some("t1".to_string()),
                            text: text.clone(),
                            provider_replay: None,
                        });
                        (ctx.on_event)(ModelStreamEvent::TextEnd {
                            id: "t1".to_string(),
                            provider_replay: None,
                        });
                    }
                    Ok(ModelTextResult {
                        text: text.unwrap_or_default(),
                        text_blocks: None,
                        finish_reason: "tool_use".to_string(),
                        usage: usage(),
                        reasoning: None,
                        tool_calls: Some(vec![ModelToolCall::new(id, name, input)]),
                        sources: None,
                        provider_metadata: None,
                        signed_reasoning_reset: false,
                    })
                }
            }
        })
    }
}

pub fn paths_for(temp: &TempDir) -> WitcodePaths {
    WitcodePaths::with_base_dir(temp.path())
}

/// Creates `<temp>/<name>` and returns its canonicalized path string.
pub fn workspace_dir(temp: &TempDir, name: &str) -> String {
    let dir = temp.join(name);
    std::fs::create_dir_all(&dir).expect("create workspace dir");
    dir.to_string_lossy().to_string()
}

pub fn service_with_resolver(
    paths: WitcodePaths,
    provider_id: &str,
    model_id: &str,
    provider: Arc<dyn ModelProvider>,
) -> WitCodeTaskService {
    let mut options = WitCodeTaskServiceOptions::new(paths);
    options.provider_resolver = Some(Arc::new(StaticProviderResolver::new(
        provider,
        provider_id,
        model_id,
    )));
    WitCodeTaskService::with_options(options).expect("build task service")
}

pub fn mock_step_for_compact(summary: &str) -> MockStep {
    MockStep::text(summary)
}

pub fn assert_json_contains(haystack: &str, needle: &str) {
    assert!(
        haystack.contains(needle),
        "expected `{haystack}` to contain `{needle}`"
    );
}

pub fn json_string(value: &Json, key: &str) -> String {
    value
        .get(key)
        .and_then(Json::as_str)
        .unwrap_or_else(|| panic!("missing string key `{key}` in {value}"))
        .to_string()
}

pub fn json_i64(value: &Json, key: &str) -> i64 {
    value
        .get(key)
        .and_then(Json::as_i64)
        .unwrap_or_else(|| panic!("missing integer key `{key}` in {value}"))
}

pub fn compact_step_hint() -> Json {
    json!({ "ok": true })
}

// ---------------------------------------------------------------------------
// Injectable bot/session mailbox test ports
// ---------------------------------------------------------------------------

pub struct RecordingTransport {
    pub calls: AtomicUsize,
    pub requests: Mutex<Vec<Json>>,
    pub fail: bool,
}

impl RecordingTransport {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            calls: AtomicUsize::new(0),
            requests: Mutex::new(Vec::new()),
            fail: false,
        })
    }

    pub fn failing() -> Arc<Self> {
        Arc::new(Self {
            calls: AtomicUsize::new(0),
            requests: Mutex::new(Vec::new()),
            fail: true,
        })
    }

    pub fn call_count(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

impl SessionMessageDeliveryPort for RecordingTransport {
    fn deliver<'a>(
        &'a self,
        request: &'a Json,
    ) -> witcode_agent::BoxFuture<'a, Result<Json, String>> {
        Box::pin(async move {
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.requests
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .push(request.clone());
            if self.fail {
                return Err("transport unavailable".to_string());
            }
            Ok(json!({
                "status": "success",
                "messageId": "delivered-msg-1",
                "sessionId": request.get("toSessionId").cloned().unwrap_or(Json::Null),
            }))
        })
    }
}

pub struct RecordingUploader {
    pub calls: AtomicUsize,
}

impl RecordingUploader {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            calls: AtomicUsize::new(0),
        })
    }

    pub fn call_count(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

impl BotAttachmentUploader for RecordingUploader {
    fn upload<'a>(
        &'a self,
        attachment: &'a Json,
        source: &'a Json,
    ) -> witcode_agent::BoxFuture<'a, Result<Json, String>> {
        Box::pin(async move {
            self.calls.fetch_add(1, Ordering::SeqCst);
            let mut object = attachment.as_object().cloned().unwrap_or_default();
            object.insert("uploaded".to_string(), Json::Bool(true));
            object.insert(
                "sourceBotId".to_string(),
                source.get("botId").cloned().unwrap_or(Json::Null),
            );
            Ok(Json::Object(object))
        })
    }
}

pub async fn create_mock_task(harness: &Harness, workspace: &str) -> Json {
    harness
        .call_ok(
            "createTask",
            json!({
                "workspacePath": workspace,
                "mode": "build",
                "modelSelection": { "providerId": "mock", "modelId": "mock-model" },
            }),
        )
        .await
}

pub async fn create_task_with_provider(
    harness: &Harness,
    workspace: &str,
    provider_id: &str,
    model_id: &str,
) -> Json {
    harness
        .call_ok(
            "createTask",
            json!({
                "workspacePath": workspace,
                "mode": "build",
                "modelSelection": { "providerId": provider_id, "modelId": model_id },
            }),
        )
        .await
}
