//! G6 host tests: per-turn `HostSessionStorePort` trusted intent, managed
//! topic-resource artifacts, `ReadTopicResource` fail-closed rules and the
//! `run_turn` wiring (including `turn_started.intent.botGroupSource`).

#![allow(clippy::result_large_err)]

mod common;

use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use common::mock_server::{
    anthropic_text_sse, anthropic_tool_use_sse, sse_response, AnthropicToolUse, MockServer,
};
use common::{build_provider_client, ManualBrokerHarness, TEST_MODEL, TEST_PROVIDER};
use serde_json::{json, Value};
use witcode_agent::runtime::ModelRetryPolicy;
use witcode_agent::turn::TurnResultType;
use witcode_host::{
    AgentProviderResolver, AgentTurnRequest, HostOptions, HostServices, HostSessionStorePort,
    HostTopicResourcePort, ProviderAdapter, StaticProviderResolver, TopicResourceBackend,
    WitcodePaths, WorkspaceAgentRuntime, WorkspaceAgentRuntimeOptions, TOPIC_ATTACHMENT_MAX_BYTES,
};
use witcode_provider::ApiType;
use witcode_tools::tool::handlers::ReadTopicResourceHandler;
use witcode_tools::{
    CancelToken, CoreError, CoreErrorType, SessionStorePort, TodoItem, TodoPriority, TodoStatus,
    ToolContext, ToolError, ToolHandler, ToolPorts, TopicResourceOutput, TopicResourcePort,
    TopicResourceRequest,
};
use witcode_v4::rows::ConversationRow;
use witcode_v4::runtime::InMemoryRuntime;

const NO_AUTH: &str = "No admitted topic authorization is available for this input";
const NOT_INDEXED: &str = "Resource is not indexed in the selected history snapshot";

fn fast_retry() -> ModelRetryPolicy {
    ModelRetryPolicy {
        initial_delay_ms: 0,
        max_delay_ms: 0,
        ..ModelRetryPolicy::default()
    }
}

fn build_agent_runtime(
    paths: WitcodePaths,
    v4_runtime: Arc<InMemoryRuntime>,
    resolver: Arc<dyn AgentProviderResolver>,
    broker: Arc<dyn witcode_tools::PermissionBroker>,
) -> Arc<WorkspaceAgentRuntime> {
    WorkspaceAgentRuntime::new(WorkspaceAgentRuntimeOptions {
        paths,
        v4_runtime,
        provider_resolver: resolver,
        permission_broker: broker,
        permission_timeout_ms: Some(5_000),
        max_steps: 8,
        model_retry: fast_retry(),
        session_service: None,
        preinstalled_environment: None,
        settings: None,
        preferences_source: None,
        runtime_preferences: None,
    })
    .expect("agent runtime should open its SQLite store")
}

fn static_resolver(server: &MockServer, session_id: &str) -> Arc<dyn AgentProviderResolver> {
    let client = build_provider_client(
        ApiType::AnthropicMessages,
        &server.base_url,
        TEST_MODEL,
        session_id,
    );
    Arc::new(StaticProviderResolver::new(
        Arc::new(ProviderAdapter::new(client)),
        TEST_PROVIDER,
        TEST_MODEL,
    ))
}

fn tool_result_texts(requests: &[common::mock_server::CapturedRequest]) -> Vec<String> {
    let second = requests.get(1).expect("second provider request");
    second.body["messages"]
        .as_array()
        .expect("messages array")
        .iter()
        .flat_map(|message| message["content"].as_array().cloned().unwrap_or_default())
        .filter(|block| block["type"] == json!("tool_result"))
        .filter_map(|block| match block.get("content") {
            Some(Value::String(text)) => Some(text.clone()),
            Some(Value::Array(parts)) => Some(
                parts
                    .iter()
                    .filter_map(|part| part.get("text").and_then(Value::as_str))
                    .collect::<Vec<_>>()
                    .join("\n"),
            ),
            _ => None,
        })
        .collect()
}

/// Complete, valid V4 `BotGroupInputSource` JSON.
fn bot_group_source(resource_messages: Value, topic_context: Option<Value>) -> Value {
    let mut source = json!({
        "botId": "bot-1",
        "provider": "feishu",
        "chatId": "chat-1",
        "threadId": "thread-1",
        "authorizationId": "auth-1",
        "messageId": "msg-1",
        "senderId": "sender-1",
        "senderName": "Sender",
        "topicHistory": {
            "checkpoint": "msg-1",
            "hasGap": false,
            "messageCount": 1,
            "resourceMessages": resource_messages,
        }
    });
    if let Some(context) = topic_context {
        source["topicContext"] = context;
    }
    source
}

fn default_source() -> Value {
    bot_group_source(json!([{ "messageId": "msg-1", "count": 2 }]), None)
}

fn topic_context_snapshot() -> Value {
    json!({
        "checkpoint": "msg-1",
        "hasGap": false,
        "messages": [
            {
                "id": "msg-1",
                "chatId": "chat-1",
                "threadId": "thread-1",
                "attachments": [{ "a": 1 }]
            }
        ]
    })
}

#[derive(Default)]
struct FakeTopicBackend {
    validate_requests: Mutex<Vec<Value>>,
    read_requests: Mutex<Vec<Value>>,
    outcome: Mutex<Option<Result<Value, CoreError>>>,
    validate_error: Mutex<Option<CoreError>>,
    validate_calls: AtomicUsize,
    read_calls: AtomicUsize,
}

impl FakeTopicBackend {
    fn with_outcome(outcome: Value) -> Arc<Self> {
        let backend = Self::default();
        *backend.outcome.lock().unwrap() = Some(Ok(outcome));
        Arc::new(backend)
    }

    fn with_validate_error(error: CoreError) -> Arc<Self> {
        let backend = Self::default();
        *backend.validate_error.lock().unwrap() = Some(error);
        Arc::new(backend)
    }
}

#[async_trait]
impl TopicResourceBackend for FakeTopicBackend {
    async fn validate_topic_resource(&self, request: &Value) -> Result<(), CoreError> {
        self.validate_calls.fetch_add(1, Ordering::SeqCst);
        self.validate_requests.lock().unwrap().push(request.clone());
        if let Some(error) = self.validate_error.lock().unwrap().clone() {
            return Err(error);
        }
        Ok(())
    }

    async fn read_topic_resource(&self, request: &Value) -> Result<Value, CoreError> {
        self.read_calls.fetch_add(1, Ordering::SeqCst);
        self.read_requests.lock().unwrap().push(request.clone());
        self.outcome.lock().unwrap().clone().unwrap_or_else(|| {
            Err(CoreError::new(
                CoreErrorType::ToolExecutionFailed,
                "no outcome",
            ))
        })
    }
}

fn success_outcome(bytes_base64: &str, size_bytes: u64) -> Value {
    json!({
        "kind": "file",
        "filename": "note.txt",
        "mimeType": "text/plain",
        "sizeBytes": size_bytes,
        "dataBase64": bytes_base64,
    })
}

fn topic_request() -> TopicResourceRequest {
    TopicResourceRequest {
        task_id: "sess-1".into(),
        input_id: "cmd-1".into(),
        authorization_id: "auth-1".into(),
        bot_id: "bot-1".into(),
        chat_id: "chat-1".into(),
        thread_id: Some("thread-1".into()),
        message_id: "msg-1".into(),
        resource_index: 2,
        workspace_path: "/ctx/ws".into(),
        workspace_identity: Some("ctx-identity".into()),
        tool_call_id: "call-1".into(),
        trace_id: "trace-1".into(),
    }
}

fn tool_context(workspace: &Path, session_id: &str) -> ToolContext {
    ToolContext::new(workspace, workspace, session_id)
}

fn count_files(root: &Path) -> usize {
    fn walk(path: &Path, count: &mut usize) {
        let Ok(entries) = std::fs::read_dir(path) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                walk(&path, count);
            } else {
                *count += 1;
            }
        }
    }
    let mut count = 0;
    walk(root, &mut count);
    count
}

struct CountingTopicPort {
    calls: AtomicUsize,
    requests: Mutex<Vec<TopicResourceRequest>>,
    output: Mutex<Option<Result<TopicResourceOutput, CoreError>>>,
}

impl CountingTopicPort {
    fn ok(message_id: &str, index: i64) -> Arc<Self> {
        let port = Self {
            calls: AtomicUsize::new(0),
            requests: Mutex::new(Vec::new()),
            output: Mutex::new(None),
        };
        *port.output.lock().unwrap() = Some(Ok(TopicResourceOutput {
            status: "success".into(),
            path: "/managed/path.bin".into(),
            file_name: "note.txt".into(),
            mime: "text/plain".into(),
            bytes: 11,
            message_id: message_id.into(),
            index,
        }));
        Arc::new(port)
    }

    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

#[async_trait]
impl TopicResourcePort for CountingTopicPort {
    async fn read(
        &self,
        request: TopicResourceRequest,
        _context: &ToolContext,
    ) -> Result<TopicResourceOutput, CoreError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.requests.lock().unwrap().push(request);
        self.output.lock().unwrap().clone().unwrap_or_else(|| {
            Err(CoreError::new(
                CoreErrorType::ToolExecutionFailed,
                "no output",
            ))
        })
    }
}

struct FailingStore {
    error: CoreError,
}

impl SessionStorePort for FailingStore {
    fn read_todos(&self, _session_id: &str) -> Result<Vec<TodoItem>, CoreError> {
        Ok(Vec::new())
    }

    fn update_todos(&self, _session_id: &str, _todos: Vec<TodoItem>) -> Result<(), CoreError> {
        Ok(())
    }

    fn read_topic_input_intent(
        &self,
        _session_id: &str,
        _input_id: Option<&str>,
    ) -> Result<Option<witcode_tools::TopicInputIntent>, CoreError> {
        Err(self.error.clone())
    }
}

fn context_with_ports(
    workspace: &Path,
    store: Arc<dyn SessionStorePort>,
    port: Arc<dyn TopicResourcePort>,
) -> ToolContext {
    let ports = ToolPorts {
        topic_resource: Some(port),
        ..ToolPorts::default()
    };
    tool_context(workspace, "sess-1")
        .with_session_store(store)
        .with_ports(ports)
}

fn core_error(error: ToolError) -> CoreError {
    match error {
        ToolError::Core(core) => core,
        other => panic!("expected ToolError::Core, got {other:?}"),
    }
}

// H1 -------------------------------------------------------------------------

#[tokio::test]
async fn host_session_store_port_intent_todos_and_request_mapping() {
    let store =
        HostSessionStorePort::for_turn("s-1", Some("cmd-1".into()), Some(&default_source()));
    let intent = store
        .read_topic_input_intent("s-1", None)
        .unwrap()
        .expect("intent");
    assert_eq!(intent.source_command_id, "cmd-1");
    let source = intent.bot_group_source.expect("bot source");
    assert_eq!(source.bot_id, "bot-1");
    assert_eq!(source.chat_id, "chat-1");
    assert_eq!(source.thread_id.as_deref(), Some("thread-1"));
    assert_eq!(source.authorization_id.as_deref(), Some("auth-1"));
    assert_eq!(
        source.resource_messages.as_ref().unwrap()[0].message_id,
        "msg-1"
    );
    assert_eq!(source.resource_messages.as_ref().unwrap()[0].count, 2);
    assert!(source.topic_context_messages.is_none());

    // inputId filter and session scoping.
    assert!(store
        .read_topic_input_intent("s-1", Some("cmd-1"))
        .unwrap()
        .is_some());
    assert!(store
        .read_topic_input_intent("s-1", Some("other"))
        .unwrap()
        .is_none());
    assert!(store
        .read_topic_input_intent("s-2", None)
        .unwrap()
        .is_none());

    // Todos are in-memory per store; GoalRead reports no goal.
    let todo = TodoItem {
        content: "check topic".into(),
        status: TodoStatus::InProgress,
        priority: TodoPriority::High,
    };
    store.update_todos("s-1", vec![todo.clone()]).unwrap();
    assert_eq!(store.read_todos("s-1").unwrap(), vec![todo]);
    assert!(store.read_todos("other").unwrap().is_empty());
    assert!(store.read_goal("s-1").unwrap().is_none());

    // HostTopicResourcePort maps the scoped request into the BotsService JSON.
    let dir = tempfile::tempdir().unwrap();
    let data_root = dir.path().join("data");
    let backend = FakeTopicBackend::with_outcome(success_outcome("aGVsbG8gdG9waWM=", 11));
    let port = HostTopicResourcePort::with_backend(
        backend.clone(),
        data_root.clone(),
        "/ws/project",
        Some(" ws-identity ".into()),
    );
    let context = tool_context(dir.path(), "sess-1");
    let output = TopicResourcePort::read(&port, topic_request(), &context)
        .await
        .expect("port read");
    assert_eq!(output.status, "success");
    assert_eq!(output.file_name, "note.txt");
    assert_eq!(output.mime, "text/plain");
    assert_eq!(output.bytes, 11);
    assert_eq!(output.message_id, "msg-1");
    assert_eq!(output.index, 2);

    let captured = backend.validate_requests.lock().unwrap().clone();
    assert_eq!(captured.len(), 1);
    assert_eq!(captured[0], backend.read_requests.lock().unwrap()[0]);
    let request = &captured[0];
    assert_eq!(request["taskId"], json!("sess-1"));
    assert_eq!(request["inputId"], json!("cmd-1"));
    assert_eq!(request["authorizationId"], json!("auth-1"));
    assert_eq!(request["botId"], json!("bot-1"));
    assert_eq!(request["chatId"], json!("chat-1"));
    assert_eq!(request["workspacePath"], json!("/ws/project"));
    assert_eq!(request["workspaceIdentity"], json!("ws-identity"));
    assert_eq!(request["messageId"], json!("msg-1"));
    assert_eq!(request["resourceIndex"], json!(2));
}

// H2 -------------------------------------------------------------------------

#[tokio::test]
async fn host_topic_resource_writes_managed_artifact() {
    let dir = tempfile::tempdir().unwrap();
    let data_root = dir.path().join("data");
    let backend = FakeTopicBackend::with_outcome(success_outcome("aGVsbG8gdG9waWM=", 11));
    let port = HostTopicResourcePort::with_backend(
        backend,
        data_root.clone(),
        "/ws/project",
        Some("ws-identity".into()),
    );
    let context = tool_context(dir.path(), "sess-1");
    let output = TopicResourcePort::read(&port, topic_request(), &context)
        .await
        .expect("port read");

    let path = Path::new(&output.path);
    assert!(path.is_absolute());
    assert_eq!(std::fs::read(path).unwrap(), b"hello topic");
    assert_eq!(
        std::fs::metadata(path).unwrap().len(),
        output.bytes,
        "reported bytes must equal the written file length"
    );
    let components: Vec<String> = path
        .components()
        .map(|part| part.as_os_str().to_string_lossy().into_owned())
        .collect();
    let committed = path.parent().unwrap();
    assert_eq!(committed.file_name().unwrap(), "committed");
    let session_dir = committed.parent().unwrap();
    assert_eq!(session_dir.file_name().unwrap(), "sess-1");
    let hash_dir = session_dir.parent().unwrap();
    let hash = hash_dir.file_name().unwrap().to_string_lossy();
    assert_eq!(hash.len(), 64, "workspace hash must be sha256 hex");
    assert!(hash
        .chars()
        .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()));
    assert!(components.iter().any(|part| part == "agent-attachments"));
    let file_name = path.file_name().unwrap().to_string_lossy().to_string();
    assert!(file_name.starts_with("topic_") && file_name.ends_with(".bin"));

    let meta_path = path.with_extension("json");
    let meta: Value = serde_json::from_slice(&std::fs::read(&meta_path).unwrap()).unwrap();
    let upload_id = file_name.trim_end_matches(".bin");
    assert_eq!(meta["ref"], json!(format!("attachment://{upload_id}")));
    assert_eq!(meta["uploadId"], json!(upload_id));
    assert_eq!(meta["fileName"], json!("note.txt"));
    assert_eq!(meta["mime"], json!("text/plain"));
    assert_eq!(meta["totalBytes"], json!(11));
    assert_eq!(meta["storedFile"], json!(file_name));
    let checksum = meta["checksum"].as_str().unwrap();
    assert_eq!(checksum.len(), 64);
    assert!(checksum
        .chars()
        .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()));

    // Identity changes the managed hash directory (workspace key = identity).
    let dir2 = tempfile::tempdir().unwrap();
    let data_root2 = dir2.path().join("data");
    let backend = FakeTopicBackend::with_outcome(success_outcome("aGVsbG8gdG9waWM=", 11));
    let port2 = HostTopicResourcePort::with_backend(backend, data_root2, "/ws/project", None);
    let out2 = TopicResourcePort::read(&port2, topic_request(), &tool_context(dir2.path(), "s-1"))
        .await
        .unwrap();
    let hash2 = Path::new(&out2.path)
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .file_name()
        .unwrap()
        .to_string_lossy()
        .to_string();
    assert_ne!(hash.to_string(), hash2);
}

#[tokio::test]
async fn host_topic_resource_rejects_bad_outcomes_without_leaving_files() {
    let oversized = TOPIC_ATTACHMENT_MAX_BYTES + 1;
    let bad_outcomes = vec![
        (
            "unsupported kind",
            json!({
                "kind": "sticker",
                "filename": "s.bin",
                "mimeType": "application/octet-stream",
                "sizeBytes": 3,
                "dataBase64": "aGVsbG8="
            }),
        ),
        (
            "oversized declared bytes",
            json!({
                "kind": "file",
                "filename": "big.bin",
                "mimeType": "application/octet-stream",
                "sizeBytes": oversized,
                "dataBase64": "aGVsbG8="
            }),
        ),
        (
            // Declared size (5) != decoded length (11): bytes/length mismatch.
            "size mismatch",
            success_outcome("aGVsbG8gdG9waWM=", 5),
        ),
        ("invalid base64", success_outcome("not*base64!", 11)),
        (
            "non-canonical base64 padding",
            success_outcome("aGVsbG8gdG9waWM", 11),
        ),
        (
            "negative declared bytes",
            json!({
                "kind": "file",
                "filename": "note.txt",
                "mimeType": "text/plain",
                "sizeBytes": -1,
                "dataBase64": "aGVsbG8gdG9waWM="
            }),
        ),
        (
            "control char filename",
            json!({
                "kind": "file",
                "filename": "bad\nname.txt",
                "mimeType": "text/plain",
                "sizeBytes": 11,
                "dataBase64": "aGVsbG8gdG9waWM="
            }),
        ),
        (
            "invalid mime",
            json!({
                "kind": "file",
                "filename": "note.txt",
                "mimeType": "text/plain; charset=utf-8",
                "sizeBytes": 11,
                "dataBase64": "aGVsbG8gdG9waWM="
            }),
        ),
    ];

    for (label, outcome) in bad_outcomes {
        let dir = tempfile::tempdir().unwrap();
        let data_root = dir.path().join("data");
        let backend = FakeTopicBackend::with_outcome(outcome);
        let port =
            HostTopicResourcePort::with_backend(backend, data_root.clone(), "/ws/project", None);
        let error =
            TopicResourcePort::read(&port, topic_request(), &tool_context(dir.path(), "sess-1"))
                .await
                .expect_err(label);
        assert!(
            !error.message.is_empty(),
            "{label}: explicit error required"
        );
        assert_eq!(
            count_files(&data_root),
            0,
            "{label}: failed read must not leave artifact files behind"
        );
    }

    // Backend validate error is propagated without downloading or writing.
    let dir = tempfile::tempdir().unwrap();
    let data_root = dir.path().join("data");
    let backend = FakeTopicBackend::with_validate_error(CoreError::new(
        CoreErrorType::ToolExecutionFailed,
        "Topic resource authorization unavailable",
    ));
    let port = HostTopicResourcePort::with_backend(backend.clone(), data_root.clone(), "/ws", None);
    let error = TopicResourcePort::read(&port, topic_request(), &tool_context(dir.path(), "s"))
        .await
        .expect_err("validate must fail");
    assert_eq!(error.message, "Topic resource authorization unavailable");
    assert_eq!(backend.validate_calls.load(Ordering::SeqCst), 1);
    assert_eq!(backend.read_calls.load(Ordering::SeqCst), 0);
    assert_eq!(count_files(&data_root), 0);

    // Pre-cancelled turn: no backend work, no files.
    let cancel = CancelToken::new();
    cancel.cancel();
    let backend = FakeTopicBackend::with_outcome(success_outcome("aGVsbG8gdG9waWM=", 11));
    let dir = tempfile::tempdir().unwrap();
    let data_root = dir.path().join("data");
    let port = HostTopicResourcePort::with_backend(backend.clone(), data_root.clone(), "/ws", None);
    let error = TopicResourcePort::read(
        &port,
        topic_request(),
        &tool_context(dir.path(), "s").with_cancel(cancel),
    )
    .await
    .expect_err("cancelled");
    assert_eq!(error.error_type, CoreErrorType::TurnCancelled);
    assert_eq!(backend.validate_calls.load(Ordering::SeqCst), 0);
    assert_eq!(count_files(&data_root), 0);
}

// Coordinator review additions: strict store/port fail-closed -----------------

#[tokio::test]
async fn store_error_is_propagated_verbatim_and_port_is_not_called() {
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(FailingStore {
        error: CoreError::new(CoreErrorType::ToolExecutionFailed, "store exploded"),
    });
    let port = CountingTopicPort::ok("msg-1", 0);
    let context = context_with_ports(dir.path(), store, port.clone());
    let error = ReadTopicResourceHandler
        .handle(json!({"messageId": "msg-1"}), &context)
        .await
        .expect_err("store error must surface");
    let core = core_error(error);
    assert_eq!(core.error_type, CoreErrorType::ToolExecutionFailed);
    assert_eq!(core.message, "store exploded");
    assert_eq!(port.calls(), 0);
}

#[tokio::test]
async fn non_positive_resource_counts_are_rejected_and_port_not_called() {
    for count in [0i64, -1i64] {
        let source = bot_group_source(json!([{ "messageId": "msg-1", "count": count }]), None);
        let store = HostSessionStorePort::for_turn("sess-1", Some("cmd-1".into()), Some(&source));
        assert!(
            store
                .read_topic_input_intent("sess-1", None)
                .unwrap()
                .is_none(),
            "count={count} intent must be rejected"
        );

        let dir = tempfile::tempdir().unwrap();
        let port = CountingTopicPort::ok("msg-1", 0);
        let context = context_with_ports(dir.path(), Arc::new(store), port.clone());
        let error = ReadTopicResourceHandler
            .handle(json!({"inputId": "cmd-1", "messageId": "msg-1"}), &context)
            .await
            .expect_err("invalid count must fail closed");
        assert!(core_error(error).message.contains(NO_AUTH));
        assert_eq!(port.calls(), 0, "count={count}: port must not be called");

        // Also fail closed with no inputId (identity schema validation runs first).
        let store = HostSessionStorePort::for_turn("sess-1", Some("cmd-1".into()), Some(&source));
        let port = CountingTopicPort::ok("msg-1", 0);
        let context = context_with_ports(dir.path(), Arc::new(store), port.clone());
        let error = ReadTopicResourceHandler
            .handle(json!({"messageId": "msg-1"}), &context)
            .await
            .expect_err("invalid count without inputId must fail closed");
        assert!(core_error(error).message.contains(NO_AUTH));
        assert_eq!(port.calls(), 0);

        // Metadata scan rule: identitySchema failure on a botGroupSource entry stops.
        let metadata = json!({
            "conversationInputIntent": {
                "sourceCommandId": "cmd-1",
                "botGroupSource": {
                    "botId": "bot-1",
                    "chatId": "chat-1",
                    "threadId": "thread-1",
                    "authorizationId": "auth-1",
                    "topicHistory": {
                        "resourceMessages": [{ "messageId": "msg-1", "count": count }]
                    }
                }
            }
        });
        let store = HostSessionStorePort::from_metadata_entries("sess-1", vec![metadata]);
        assert!(store
            .read_topic_input_intent("sess-1", None)
            .unwrap()
            .is_none());
    }
}

#[tokio::test]
async fn empty_topic_history_with_input_id_is_not_indexed_and_does_not_fall_back() {
    let source = bot_group_source(json!([]), Some(topic_context_snapshot()));
    let store = HostSessionStorePort::for_turn("sess-1", Some("cmd-1".into()), Some(&source));
    let intent = store
        .read_topic_input_intent("sess-1", None)
        .unwrap()
        .expect("intent");
    let mapped = intent.bot_group_source.expect("source");
    assert_eq!(
        mapped.resource_messages,
        Some(Vec::new()),
        "present topicHistory with empty resourceMessages maps to Some([])"
    );
    assert!(mapped.topic_context_messages.is_some());

    let dir = tempfile::tempdir().unwrap();
    let port = CountingTopicPort::ok("msg-1", 0);
    let context = context_with_ports(dir.path(), Arc::new(store), port.clone());
    let error = ReadTopicResourceHandler
        .handle(
            json!({"inputId": "cmd-1", "messageId": "msg-1", "index": 0}),
            &context,
        )
        .await
        .expect_err("empty history snapshot must not fall back to topicContext");
    assert!(core_error(error).message.contains(NOT_INDEXED));
    assert_eq!(port.calls(), 0);
}

#[tokio::test]
async fn malformed_snapshot_and_scan_rules_fail_closed() {
    // 1. Malformed full botGroupSource with no inputId -> no intent, no port call.
    let mut malformed = default_source();
    malformed["topicHistory"]
        .as_object_mut()
        .unwrap()
        .remove("resourceMessages");
    let store = HostSessionStorePort::for_turn("sess-1", Some("cmd-1".into()), Some(&malformed));
    assert!(store
        .read_topic_input_intent("sess-1", None)
        .unwrap()
        .is_none());
    let dir = tempfile::tempdir().unwrap();
    let port = CountingTopicPort::ok("msg-1", 0);
    let context = context_with_ports(dir.path(), Arc::new(store), port.clone());
    let error = ReadTopicResourceHandler
        .handle(json!({"messageId": "msg-1"}), &context)
        .await
        .expect_err("malformed snapshot must fail closed");
    assert!(core_error(error).message.contains(NO_AUTH));
    assert_eq!(port.calls(), 0);

    // 2. Canonical malformed + older valid authorization -> stop (never fall back).
    let older_valid = json!({
        "conversationInputIntent": {
            "sourceCommandId": "cmd-old",
            "botGroupSource": {
                "botId": "bot-old",
                "chatId": "chat-old",
                "threadId": "thread-old",
                "authorizationId": "auth-old"
            }
        }
    });
    let newer_malformed = json!({
        "conversationInputIntent": {
            "sourceCommandId": "cmd-new",
            "botGroupSource": {
                "botId": "bot-new",
                "chatId": "chat-new",
                "threadId": "thread-new",
                "authorizationId": "auth-new",
                "topicHistory": { "resourceMessages": "not-an-array" }
            }
        }
    });
    let store = HostSessionStorePort::from_metadata_entries(
        "sess-1",
        vec![newer_malformed.clone(), older_valid.clone()],
    );
    assert!(
        store
            .read_topic_input_intent("sess-1", None)
            .unwrap()
            .is_none(),
        "malformed newer authorization must stop the scan"
    );
    // Also `botGroupSource: null` stops.
    let newer_null = json!({
        "conversationInputIntent": {
            "sourceCommandId": "cmd-new",
            "botGroupSource": null
        }
    });
    let store = HostSessionStorePort::from_metadata_entries(
        "sess-1",
        vec![newer_null, older_valid.clone()],
    );
    assert!(store
        .read_topic_input_intent("sess-1", None)
        .unwrap()
        .is_none());

    // 3. Canonical and legacy both present -> only canonical is used.
    let both = json!({
        "conversationInputIntent": {
            "sourceCommandId": "cmd-canonical",
            "botGroupSource": {
                "botId": "bot-c",
                "chatId": "chat-c",
                "threadId": "thread-c",
                "authorizationId": "auth-c"
            }
        },
        "inputIntent": {
            "sourceCommandId": "cmd-legacy",
            "botGroupSource": {
                "botId": "bot-l",
                "chatId": "chat-l",
                "threadId": "thread-l",
                "authorizationId": "auth-l"
            }
        }
    });
    let store = HostSessionStorePort::from_metadata_entries("sess-1", vec![both]);
    let intent = store
        .read_topic_input_intent("sess-1", None)
        .unwrap()
        .unwrap();
    assert_eq!(intent.source_command_id, "cmd-canonical");
    assert_eq!(intent.bot_group_source.unwrap().bot_id, "bot-c");

    // 4. Normal newest input without botGroupSource continues to the older
    //    valid authorization (upstream newest-first scan rule).
    let normal = json!({ "conversationInputIntent": { "sourceCommandId": "cmd-normal" } });
    let store = HostSessionStorePort::from_metadata_entries("sess-1", vec![normal, older_valid]);
    let intent = store
        .read_topic_input_intent("sess-1", None)
        .unwrap()
        .unwrap();
    assert_eq!(intent.source_command_id, "cmd-old");

    // 5. Per-turn store is intentionally stricter and never looks back at older
    //    turns: a normal turn has no intent even if a previous turn had one.
    let store = HostSessionStorePort::for_turn("sess-1", Some("cmd-normal".into()), None);
    assert!(store
        .read_topic_input_intent("sess-1", None)
        .unwrap()
        .is_none());
}

#[tokio::test]
async fn handler_forwards_scoped_request_and_validates_output() {
    let dir = tempfile::tempdir().unwrap();
    let store =
        HostSessionStorePort::for_turn("sess-1", Some("cmd-1".into()), Some(&default_source()));
    let port = CountingTopicPort::ok("msg-1", 1);
    let mut context = context_with_ports(dir.path(), Arc::new(store), port.clone());
    context.tool_call_id = "call-7".into();
    context.trace_id = "trace-7".into();
    let output = ReadTopicResourceHandler
        .handle(
            json!({"inputId": "cmd-1", "messageId": "msg-1", "index": 1}),
            &context,
        )
        .await
        .expect("handler success");
    assert_eq!(output["status"], json!("success"));
    assert_eq!(output["path"], json!("/managed/path.bin"));
    assert_eq!(output["fileName"], json!("note.txt"));
    assert_eq!(output["mime"], json!("text/plain"));
    assert_eq!(output["bytes"], json!(11));
    assert_eq!(output["messageId"], json!("msg-1"));
    assert_eq!(output["index"], json!(1));

    let requests = port.requests.lock().unwrap().clone();
    assert_eq!(requests.len(), 1);
    let request = &requests[0];
    assert_eq!(request.task_id, "sess-1");
    assert_eq!(request.input_id, "cmd-1");
    assert_eq!(request.authorization_id, "auth-1");
    assert_eq!(request.bot_id, "bot-1");
    assert_eq!(request.chat_id, "chat-1");
    assert_eq!(request.thread_id.as_deref(), Some("thread-1"));
    assert_eq!(request.message_id, "msg-1");
    assert_eq!(request.resource_index, 1);
    assert_eq!(request.tool_call_id, "call-7");
    assert_eq!(request.trace_id, "trace-7");

    // Output mismatch (messageId/index) is rejected by the handler.
    let bad_port = CountingTopicPort::ok("other-message", 1);
    let store =
        HostSessionStorePort::for_turn("sess-1", Some("cmd-1".into()), Some(&default_source()));
    let context = context_with_ports(dir.path(), Arc::new(store), bad_port.clone());
    let error = ReadTopicResourceHandler
        .handle(
            json!({"inputId": "cmd-1", "messageId": "msg-1", "index": 1}),
            &context,
        )
        .await
        .expect_err("mismatched output must fail");
    assert!(core_error(error)
        .message
        .contains("does not match the requested message"));
}

// H3/H5: run_turn wiring ------------------------------------------------------

#[tokio::test]
async fn run_turn_with_bot_group_source_exposes_trusted_intent_to_topic_tool() {
    let dir = tempfile::tempdir().unwrap();
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let session_id = "ses-topic-valid";

    let first = anthropic_tool_use_sse(
        &[],
        &[AnthropicToolUse::new(
            "toolu_topic_valid",
            "ReadTopicResource",
            json!({ "inputId": "cmd-1", "messageId": "msg-1", "index": 0 }),
        )],
        10,
        5,
    );
    let server = MockServer::spawn(vec![
        sse_response(first),
        sse_response(anthropic_text_sse(&["Topic tool reported."], 10, 4)),
    ])
    .await;
    let broker = ManualBrokerHarness::allow_all();
    let agent = build_agent_runtime(
        WitcodePaths::with_base_dir(dir.path()),
        Arc::new(InMemoryRuntime::with_defaults()),
        static_resolver(&server, session_id),
        broker.broker_trait(),
    );

    let result = agent
        .run_turn(
            AgentTurnRequest::new(workspace.clone(), session_id, "Read the topic file")
                .with_model(TEST_PROVIDER, TEST_MODEL)
                .with_source_command_id("cmd-1")
                .with_bot_group_source(default_source()),
        )
        .await
        .expect("turn should succeed");
    assert_eq!(result.outcome.result_type, TurnResultType::Success);

    let requests = server.finish().await;
    let results = tool_result_texts(&requests);
    assert_eq!(results.len(), 1);
    let joined = results.join("\n");
    // The trusted intent was accepted (no authorization error); without an
    // attached BotsService the port is absent and fails closed explicitly.
    assert!(
        joined.contains("Topic attachment retrieval is unavailable on this runtime"),
        "unexpected tool result: {joined}"
    );
    assert!(
        !joined.contains(NO_AUTH),
        "unexpected auth failure: {joined}"
    );
    assert!(
        !dir.path().join("agent-attachments").exists(),
        "no artifact must be written when the port is unavailable"
    );

    // turn_started.intent carries the validated botGroupSource into the V4 projection.
    let turn_started = result
        .v4_events
        .iter()
        .find(|event| event.event_type == "turn_started")
        .expect("turn_started event");
    let carried = &turn_started.payload["intent"]["botGroupSource"];
    assert_eq!(carried["botId"], json!("bot-1"));
    assert_eq!(carried["chatId"], json!("chat-1"));
    assert_eq!(carried["authorizationId"], json!("auth-1"));
    assert!(turn_started.payload["intent"]["sourceCommandId"] == json!("cmd-1"));
    let snapshot = result.snapshot.as_ref().expect("V4 snapshot");
    snapshot.validate().expect("valid V4 snapshot");
    let has_source = snapshot.rows.window.iter().any(|row| match row {
        ConversationRow::UserInput(input) => input.bot_group_source.is_some(),
        _ => false,
    });
    assert!(has_source, "V4 user input row must carry bot_group_source");
}

#[tokio::test]
async fn run_turn_without_or_with_malformed_bot_group_source_fails_closed() {
    for (label, source, set_command_id) in [
        ("missing", None, true),
        (
            "malformed",
            Some(bot_group_source(json!([]), Some(json!({"bad": true})))),
            true,
        ),
        ("no_command_id", Some(default_source()), false),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let workspace = dir.path().join("workspace");
        std::fs::create_dir_all(&workspace).unwrap();
        let session_id = format!("ses-topic-{label}");
        let first = anthropic_tool_use_sse(
            &[],
            &[AnthropicToolUse::new(
                "toolu_topic_denied",
                "ReadTopicResource",
                json!({ "messageId": "msg-1" }),
            )],
            10,
            5,
        );
        let server = MockServer::spawn(vec![
            sse_response(first),
            sse_response(anthropic_text_sse(&["Denied."], 10, 4)),
        ])
        .await;
        let broker = ManualBrokerHarness::allow_all();
        let agent = build_agent_runtime(
            WitcodePaths::with_base_dir(dir.path()),
            Arc::new(InMemoryRuntime::with_defaults()),
            static_resolver(&server, &session_id),
            broker.broker_trait(),
        );
        let mut request =
            AgentTurnRequest::new(workspace.clone(), &session_id, "Read the topic file")
                .with_model(TEST_PROVIDER, TEST_MODEL);
        if set_command_id {
            request = request.with_source_command_id("cmd-1");
        }
        if let Some(source) = source.clone() {
            request = request.with_bot_group_source(source);
        }
        let result = agent.run_turn(request).await.expect("turn completes");
        assert_eq!(
            result.outcome.result_type,
            TurnResultType::Success,
            "{label}"
        );
        let requests = server.finish().await;
        let joined = tool_result_texts(&requests).join("\n");
        assert!(
            joined.contains(NO_AUTH),
            "{label}: unexpected tool result: {joined}"
        );
        assert!(
            !dir.path().join("agent-attachments").exists(),
            "{label}: no files may be written"
        );

        // Malformed source must not be projected into turn_started.intent.
        let turn_started = result
            .v4_events
            .iter()
            .find(|event| event.event_type == "turn_started")
            .expect("turn_started event");
        assert!(
            turn_started.payload["intent"]
                .get("botGroupSource")
                .is_none(),
            "{label}: invalid botGroupSource must not be written into intent"
        );
        result
            .snapshot
            .as_ref()
            .expect("snapshot")
            .validate()
            .expect("snapshot remains deserializable/valid");
    }
}

// H4: TodoRead / TodoWrite / GoalRead ----------------------------------------

#[tokio::test]
async fn run_turn_injects_host_session_store_for_todo_and_goal() {
    let dir = tempfile::tempdir().unwrap();
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let session_id = "ses-todo-goal";
    let first = anthropic_tool_use_sse(
        &[],
        &[
            AnthropicToolUse::new(
                "toolu_todo_write",
                "TodoWrite",
                json!({"todos":[{"content":"write tests","status":"in_progress","priority":"high"}]}),
            ),
            AnthropicToolUse::new("toolu_goal_read", "GoalRead", json!({})),
        ],
        10,
        5,
    );
    let second = anthropic_tool_use_sse(
        &[],
        &[AnthropicToolUse::new(
            "toolu_todo_read",
            "TodoRead",
            json!({}),
        )],
        10,
        5,
    );
    let server = MockServer::spawn(vec![
        sse_response(first),
        sse_response(anthropic_text_sse(&["Todos handled."], 10, 4)),
        sse_response(second),
        sse_response(anthropic_text_sse(&["Todos read."], 10, 4)),
    ])
    .await;
    let broker = ManualBrokerHarness::allow_all();
    let agent = build_agent_runtime(
        WitcodePaths::with_base_dir(dir.path()),
        Arc::new(InMemoryRuntime::with_defaults()),
        static_resolver(&server, session_id),
        broker.broker_trait(),
    );

    let result = agent
        .run_turn(
            AgentTurnRequest::new(workspace.clone(), session_id, "Track todos")
                .with_model(TEST_PROVIDER, TEST_MODEL),
        )
        .await
        .expect("turn 1");
    assert_eq!(result.outcome.result_type, TurnResultType::Success);
    let result = agent
        .run_turn(
            AgentTurnRequest::new(workspace.clone(), session_id, "Read todos")
                .with_model(TEST_PROVIDER, TEST_MODEL),
        )
        .await
        .expect("turn 2");
    assert_eq!(result.outcome.result_type, TurnResultType::Success);
    let requests = server.finish().await;
    assert!(requests.len() >= 3);
    let tool_texts: Vec<String> = requests
        .iter()
        .filter(|request| request.body["messages"].is_array())
        .flat_map(|request| {
            request.body["messages"]
                .as_array()
                .unwrap()
                .iter()
                .flat_map(|message| message["content"].as_array().cloned().unwrap_or_default())
                .filter(|block| block["type"] == json!("tool_result"))
                .filter_map(|block| match block.get("content") {
                    Some(Value::String(text)) => Some(text.clone()),
                    Some(Value::Array(parts)) => Some(
                        parts
                            .iter()
                            .filter_map(|part| part.get("text").and_then(Value::as_str))
                            .collect::<Vec<_>>()
                            .join("\n"),
                    ),
                    _ => None,
                })
                .collect::<Vec<_>>()
        })
        .collect();
    let joined = tool_texts.join("\n---\n");
    assert!(
        !joined.contains("SessionStorePort is not configured"),
        "host must inject session store: {joined}"
    );
    assert!(
        joined.contains("write tests"),
        "missing todo item: {joined}"
    );
    assert!(
        joined.contains("\"goal\":null") || joined.contains("goal"),
        "missing goal output: {joined}"
    );
    assert!(
        joined.contains("\"todos\":[]") || joined.contains("todos"),
        "missing TodoRead output: {joined}"
    );
}

// H1/H2 integration through HostServices: WebSearch is unrelated here; only
// confirm HostServices attaches the bots service used by the topic port.
#[tokio::test]
async fn host_services_attaches_bots_service_for_topic_port() {
    let dir = tempfile::tempdir().unwrap();
    let services = HostServices::with_options(
        HostOptions::new(WitcodePaths::with_base_dir(dir.path()))
            .with_client_endpoint_origin("http://127.0.0.1:9"),
    )
    .expect("host services");
    assert!(services.agent.bots_service().is_some());
    assert!(services.agent.session_service().is_some());
}

// W5: idempotent artifact reuse, unsafe session components, cleanup ----------

#[tokio::test]
async fn host_topic_resource_reuses_artifact_idempotently_and_distinguishes_content() {
    let dir = tempfile::tempdir().unwrap();
    let data_root = dir.path().join("data");
    let backend = FakeTopicBackend::with_outcome(success_outcome("aGVsbG8gdG9waWM=", 11));
    let port = HostTopicResourcePort::with_backend(
        Arc::clone(&backend) as Arc<dyn TopicResourceBackend>,
        data_root.clone(),
        "/ws/project",
        Some("ws-identity".into()),
    );
    let context = tool_context(dir.path(), "sess-1");
    let first = TopicResourcePort::read(&port, topic_request(), &context)
        .await
        .expect("first read");
    let files_after_first = count_files(&data_root);
    assert_eq!(files_after_first, 2, "bin + meta committed");
    let committed = Path::new(&first.path).parent().unwrap().to_path_buf();
    let mut names: Vec<String> = std::fs::read_dir(&committed)
        .unwrap()
        .flatten()
        .map(|entry| entry.file_name().to_string_lossy().to_string())
        .collect();
    names.sort();
    assert!(
        names.iter().all(|name| !name.starts_with(".tmp-")),
        "no temporary files may remain: {names:?}"
    );

    // Repeated read of the same outcome reuses the committed pair.
    let second = TopicResourcePort::read(&port, topic_request(), &context)
        .await
        .expect("second read");
    assert_eq!(
        second.path, first.path,
        "same attachment must reuse same path"
    );
    assert_eq!(count_files(&data_root), files_after_first);
    let mut names_after: Vec<String> = std::fs::read_dir(&committed)
        .unwrap()
        .flatten()
        .map(|entry| entry.file_name().to_string_lossy().to_string())
        .collect();
    names_after.sort();
    assert_eq!(names_after, names);

    // Different content produces a different id/file and adds one pair only.
    *backend.outcome.lock().unwrap() = Some(Ok(json!({
        "kind": "file",
        "filename": "note.txt",
        "mimeType": "text/plain",
        "sizeBytes": 12,
        "dataBase64": "aGVsbG8gdG9waWMh",
    })));
    let third = TopicResourcePort::read(&port, topic_request(), &context)
        .await
        .expect("third read");
    assert_ne!(third.path, first.path);
    assert_eq!(count_files(&data_root), files_after_first + 2);
}

#[tokio::test]
async fn host_topic_resource_rejects_unsafe_session_ids_with_zero_files() {
    for bad in [
        "CON",
        "nul.txt",
        "COM1",
        "LPT9",
        "sess.",
        "sess ",
        "../escape",
    ] {
        let dir = tempfile::tempdir().unwrap();
        let data_root = dir.path().join("data");
        let backend = FakeTopicBackend::with_outcome(success_outcome("aGVsbG8gdG9waWM=", 11));
        let port = HostTopicResourcePort::with_backend(
            backend,
            data_root.clone(),
            "/ws/project",
            Some("ws-identity".into()),
        );
        let mut request = topic_request();
        request.task_id = bad.to_string();
        let error = TopicResourcePort::read(&port, request, &tool_context(dir.path(), "sess-1"))
            .await
            .expect_err(bad);
        assert_eq!(error.error_type, CoreErrorType::InvalidInput, "{bad}");
        assert_eq!(
            count_files(&data_root),
            0,
            "{bad}: rejected session id must not leave any file"
        );
        assert!(
            !data_root.join("agent-attachments").exists(),
            "{bad}: managed dir must not be created"
        );
    }
}

#[tokio::test]
async fn host_topic_resource_failure_leaves_no_temporary_or_partial_files() {
    let dir = tempfile::tempdir().unwrap();
    let data_root = dir.path().join("data");
    std::fs::create_dir_all(&data_root).unwrap();
    // Block the managed root with a regular file: materialization must fail
    // without touching the blocker or leaving temp files.
    let blocker = data_root.join("agent-attachments");
    std::fs::write(&blocker, b"blocker").unwrap();
    let backend = FakeTopicBackend::with_outcome(success_outcome("aGVsbG8gdG9waWM=", 11));
    let port = HostTopicResourcePort::with_backend(
        backend,
        data_root.clone(),
        "/ws/project",
        Some("ws-identity".into()),
    );
    let error =
        TopicResourcePort::read(&port, topic_request(), &tool_context(dir.path(), "sess-1"))
            .await
            .expect_err("blocked managed root");
    assert_eq!(error.error_type, CoreErrorType::ToolExecutionFailed);
    assert_eq!(std::fs::read(&blocker).unwrap(), b"blocker");
    assert_eq!(count_files(&data_root), 1, "only the blocker remains");

    // A plain file in place of the session directory is also rejected cleanly.
    let dir2 = tempfile::tempdir().unwrap();
    let data_root2 = dir2.path().join("data");
    let backend2 = FakeTopicBackend::with_outcome(success_outcome("aGVsbG8gdG9waWM=", 11));
    let port2 = HostTopicResourcePort::with_backend(
        backend2,
        data_root2.clone(),
        "/ws/project",
        Some("ws-identity".into()),
    );
    let first = TopicResourcePort::read(
        &port2,
        topic_request(),
        &tool_context(dir2.path(), "sess-1"),
    )
    .await
    .expect("baseline read");
    let committed = Path::new(&first.path).parent().unwrap();
    let session_dir = committed.parent().unwrap();
    // Replace the session directory contents with a single file named
    // `committed`, so `committed` is no longer a directory.
    std::fs::remove_file(&first.path).unwrap();
    std::fs::remove_file(Path::new(&first.path).with_extension("json")).unwrap();
    std::fs::remove_dir(committed).unwrap();
    std::fs::write(committed, b"not-a-dir").unwrap();
    let error = TopicResourcePort::read(
        &port2,
        topic_request(),
        &tool_context(dir2.path(), "sess-1"),
    )
    .await
    .expect_err("committed file collision");
    assert_eq!(error.error_type, CoreErrorType::ToolExecutionFailed);
    let mut remaining: Vec<String> = std::fs::read_dir(session_dir)
        .unwrap()
        .flatten()
        .map(|entry| entry.file_name().to_string_lossy().to_string())
        .collect();
    remaining.sort();
    assert_eq!(remaining, vec!["committed".to_string()]);
}

#[cfg(windows)]
fn create_dir_junction(link: &Path, target: &Path) -> bool {
    std::process::Command::new("cmd")
        .args(["/C", "mklink", "/J"])
        .arg(link)
        .arg(target)
        .status()
        .map(|status| status.success())
        .unwrap_or(false)
}

#[tokio::test]
async fn host_topic_resource_rejects_symlinked_or_reparse_managed_root() {
    let dir = tempfile::tempdir().unwrap();
    let data_root = dir.path().join("data");
    std::fs::create_dir_all(&data_root).unwrap();
    let outside = dir.path().join("outside");
    std::fs::create_dir_all(&outside).unwrap();
    let link = data_root.join("agent-attachments");

    let created = {
        #[cfg(windows)]
        {
            create_dir_junction(&link, &outside)
        }
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&outside, &link).is_ok()
        }
        #[cfg(not(any(windows, unix)))]
        {
            false
        }
    };
    if !created {
        // Environment cannot create links without extra privileges; the
        // symlink/reparse guard is still unit-tested via file blockers.
        return;
    }
    let backend = FakeTopicBackend::with_outcome(success_outcome("aGVsbG8gdG9waWM=", 11));
    let port = HostTopicResourcePort::with_backend(
        backend,
        data_root.clone(),
        "/ws/project",
        Some("ws-identity".into()),
    );
    let error =
        TopicResourcePort::read(&port, topic_request(), &tool_context(dir.path(), "sess-1"))
            .await
            .expect_err("symlink/reparse managed root must be rejected");
    assert_eq!(error.error_type, CoreErrorType::ToolExecutionFailed);
    assert_eq!(
        count_files(&outside),
        0,
        "artifact must never be written through a symlink/reparse point"
    );
    let _ = std::fs::remove_dir(&link);
}

fn dummy_resolver() -> Arc<dyn AgentProviderResolver> {
    let client = build_provider_client(
        ApiType::AnthropicMessages,
        "http://127.0.0.1:9",
        TEST_MODEL,
        "sess-dummy",
    );
    Arc::new(StaticProviderResolver::new(
        Arc::new(ProviderAdapter::new(client)),
        TEST_PROVIDER,
        TEST_MODEL,
    ))
}

#[tokio::test]
async fn close_and_release_sessions_remove_managed_topic_artifacts() {
    let dir = tempfile::tempdir().unwrap();
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let workspace_str = workspace.to_string_lossy().to_string();
    let paths = WitcodePaths::with_base_dir(dir.path());
    let data_root = paths.data_root_dir();
    let agent = build_agent_runtime(
        paths.clone(),
        Arc::new(InMemoryRuntime::with_defaults()),
        dummy_resolver(),
        Arc::new(witcode_tools::DenyPermissionBroker),
    );

    // 1. close_session removes the session's committed artifacts.
    let session_id = "sess-topic-close";
    agent
        .open_session(
            workspace.clone(),
            None,
            session_id,
            witcode_agent::types::CollaborationMode::Build,
        )
        .await
        .expect("open session");
    let backend = FakeTopicBackend::with_outcome(success_outcome("aGVsbG8gdG9waWM=", 11));
    let port = HostTopicResourcePort::with_backend(
        backend,
        data_root.clone(),
        workspace_str.clone(),
        None,
    );
    let mut request = topic_request();
    request.task_id = session_id.to_string();
    request.workspace_identity = None;
    request.workspace_path = workspace_str.clone();
    let output = TopicResourcePort::read(&port, request, &tool_context(dir.path(), session_id))
        .await
        .expect("write artifact");
    let artifact = Path::new(&output.path).to_path_buf();
    assert!(artifact.exists());
    assert!(agent.close_session(session_id));
    assert!(
        !artifact.exists(),
        "artifact must be removed on close_session"
    );
    assert!(
        !artifact.parent().unwrap().parent().unwrap().exists(),
        "session artifact directory must be removed"
    );

    // 2. release_sessions_under removes artifacts the same way.
    let release_id = "sess-topic-release";
    agent
        .open_session(
            workspace.clone(),
            None,
            release_id,
            witcode_agent::types::CollaborationMode::Build,
        )
        .await
        .expect("open release session");
    let backend2 = FakeTopicBackend::with_outcome(success_outcome("aGVsbG8gdG9waWM=", 11));
    let port2 = HostTopicResourcePort::with_backend(
        backend2,
        data_root.clone(),
        workspace_str.clone(),
        None,
    );
    let mut request = topic_request();
    request.task_id = release_id.to_string();
    request.workspace_identity = None;
    request.workspace_path = workspace_str.clone();
    let output = TopicResourcePort::read(&port2, request, &tool_context(dir.path(), release_id))
        .await
        .expect("write release artifact");
    let artifact = Path::new(&output.path).to_path_buf();
    assert!(artifact.exists());
    let (released, _busy) = agent.release_sessions_under(&workspace_str);
    assert!(released.contains(&release_id.to_string()));
    assert!(
        !artifact.exists(),
        "artifact must be removed on session release"
    );
}
