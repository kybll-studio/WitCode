//! Real service-level compaction tests.
//!
//! Both the V4 `compact` command (`sendConversationCommandV4`) and the legacy
//! `compactSession` RPC drive `WorkspaceAgentRuntime::run_compact` against a
//! recording resolver and scripted model provider: the summary request must
//! use the frozen model selection, no tools and the compaction output cap,
//! and the replacement history must replace the stored messages. Duplicate
//! commands are rejected with the upstream `compactOperationLock` /
//! `already_running` semantics, a missing session is rejected, and a running
//! turn is reported as `activeTurn` (the native runtime has no operation
//! queue) instead of being silently dropped.

mod common;

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{json, Value as Json};
use tokio::sync::{oneshot, Semaphore};

use witcode_agent::error::CoreError;
use witcode_agent::provider::{ModelProvider, ModelRequest, ProviderCallContext};
use witcode_agent::runtime::ContextStore;
use witcode_agent::types::{
    model_message_content_to_text, ModelInputMessage, ModelTextResult, ModelUsage,
};
use witcode_agent::BoxFuture;

use witcode_host::{
    AgentProviderRequest, AgentProviderResolver, ResolvedAgentProvider,
    COMPACT_SUMMARY_MAX_OUTPUT_TOKENS,
};
use witcode_rpc::Channel;

use common::{call_json, call_raw, ServiceHarness, TestDir, TEST_MODEL, TEST_PROVIDER};

fn text_result(text: &str) -> ModelTextResult {
    ModelTextResult {
        text: text.to_string(),
        text_blocks: None,
        finish_reason: "stop".to_string(),
        usage: ModelUsage {
            input_tokens: Some(10),
            output_tokens: Some(5),
            total_tokens: Some(15),
            cache_read_tokens: None,
            cache_write_tokens: None,
            reasoning_tokens: None,
            server_tool_use: None,
        },
        reasoning: None,
        tool_calls: None,
        sources: None,
        provider_metadata: None,
        signed_reasoning_reset: false,
    }
}

fn message_text(message: &ModelInputMessage) -> String {
    model_message_content_to_text(&message.content)
}

// ---------------------------------------------------------------------------
// Providers
// ---------------------------------------------------------------------------

/// Provider that answers every request from a script and records requests.
struct ScriptedProvider {
    responses: Mutex<VecDeque<ModelTextResult>>,
    requests: Mutex<Vec<ModelRequest>>,
}

impl ScriptedProvider {
    fn new(responses: Vec<ModelTextResult>) -> Arc<Self> {
        Arc::new(Self {
            responses: Mutex::new(responses.into()),
            requests: Mutex::new(Vec::new()),
        })
    }

    fn requests(&self) -> Vec<ModelRequest> {
        self.requests.lock().unwrap().clone()
    }
}

impl ModelProvider for ScriptedProvider {
    fn stream_text<'a>(
        &'a self,
        request: ModelRequest,
        _ctx: ProviderCallContext<'a>,
    ) -> BoxFuture<'a, Result<ModelTextResult, CoreError>> {
        Box::pin(async move {
            self.requests.lock().unwrap().push(request);
            Ok(self
                .responses
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or_else(|| text_result("unscripted")))
        })
    }
}

/// Provider that signals when a request starts and then blocks until the test
/// releases the gate, keeping a compaction operation in flight.
struct GatedProvider {
    started: Mutex<Option<oneshot::Sender<()>>>,
    gate: Arc<Semaphore>,
    response: String,
    requests: Mutex<Vec<ModelRequest>>,
}

impl GatedProvider {
    fn new(response: &str) -> (Arc<Self>, oneshot::Receiver<()>, Arc<Semaphore>) {
        let (sender, receiver) = oneshot::channel();
        let gate = Arc::new(Semaphore::new(0));
        let provider = Arc::new(Self {
            started: Mutex::new(Some(sender)),
            gate: Arc::clone(&gate),
            response: response.to_string(),
            requests: Mutex::new(Vec::new()),
        });
        (provider, receiver, gate)
    }

    fn requests(&self) -> Vec<ModelRequest> {
        self.requests.lock().unwrap().clone()
    }
}

impl ModelProvider for GatedProvider {
    fn stream_text<'a>(
        &'a self,
        request: ModelRequest,
        _ctx: ProviderCallContext<'a>,
    ) -> BoxFuture<'a, Result<ModelTextResult, CoreError>> {
        Box::pin(async move {
            self.requests.lock().unwrap().push(request);
            if let Some(sender) = self.started.lock().unwrap().take() {
                let _ = sender.send(());
            }
            let permit = self.gate.acquire().await.expect("gate open");
            permit.forget();
            Ok(text_result(&self.response))
        })
    }
}

// ---------------------------------------------------------------------------
// Recording resolver
// ---------------------------------------------------------------------------

/// Resolver that echoes the requested provider/model (defaulting to the test
/// model) and records every [`AgentProviderRequest`] the service/host makes.
struct RecordingResolver {
    provider: Arc<dyn ModelProvider>,
    requests: Mutex<Vec<AgentProviderRequest>>,
}

impl RecordingResolver {
    fn new(provider: Arc<dyn ModelProvider>) -> Arc<Self> {
        Arc::new(Self {
            provider,
            requests: Mutex::new(Vec::new()),
        })
    }

    fn requests(&self) -> Vec<AgentProviderRequest> {
        self.requests.lock().unwrap().clone()
    }
}

impl AgentProviderResolver for RecordingResolver {
    fn resolve<'a>(
        &'a self,
        request: &'a AgentProviderRequest,
    ) -> BoxFuture<'a, Result<ResolvedAgentProvider, CoreError>> {
        Box::pin(async move {
            self.requests.lock().unwrap().push(request.clone());
            Ok(ResolvedAgentProvider {
                provider: Arc::clone(&self.provider),
                provider_id: request
                    .provider_id
                    .clone()
                    .unwrap_or_else(|| TEST_PROVIDER.to_string()),
                model_id: request
                    .model_id
                    .clone()
                    .unwrap_or_else(|| TEST_MODEL.to_string()),
                reasoning_level: None,
            })
        })
    }
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

async fn bootstrap(channel: &Channel) {
    let hello = call_json(channel, "helloConversationV4", json!({})).await;
    assert_eq!(hello["kind"], json!("hello"));
    let initialized = call_raw(
        channel,
        "initializeConversationV4",
        json!({
            "kind": "clientHello",
            "protocolVersion": 3,
            "clientId": "compact-test-client",
            "appVersion": "4.2.0",
            "clientKind": "desktop",
            "capabilities": {"workflowRunDeltas": false}
        }),
    )
    .await;
    assert_eq!(initialized, Ok(Json::Null));
}

async fn create_session(channel: &Channel, workspace: &str, session_id: &str) {
    let created = call_json(
        channel,
        "createSession",
        json!({
            "workspacePath": workspace,
            "sessionId": session_id,
            "mode": "build",
            "model": {"providerId": TEST_PROVIDER, "modelId": TEST_MODEL}
        }),
    )
    .await;
    assert_eq!(
        created.pointer("/session/sessionId").and_then(Json::as_str),
        Some(session_id)
    );
}

fn seeded_history() -> Vec<ModelInputMessage> {
    vec![
        ModelInputMessage::user("old question"),
        ModelInputMessage::assistant("old answer"),
        ModelInputMessage::user("latest question"),
    ]
}

/// Seeds the host agent's real SQLite context store. Two assistant-started
/// rounds are required by `has_enough_messages_to_compact`; the last round
/// (assistant answer + pending user input) is preserved by compaction.
async fn seed_history(
    harness: &ServiceHarness,
    workspace: &str,
    session_id: &str,
) -> Vec<ModelInputMessage> {
    let messages = seeded_history();
    let store = harness.host.agent.store();
    store
        .register_session(session_id, workspace)
        .expect("register session");
    let context_store: Arc<dyn ContextStore> = store.clone();
    for message in messages.clone() {
        context_store
            .append_message(session_id, message)
            .await
            .expect("seed message");
    }
    messages
}

async fn wait_for_compacted_history(
    harness: &ServiceHarness,
    session_id: &str,
) -> Vec<ModelInputMessage> {
    let store: Arc<dyn ContextStore> = harness.host.agent.store().clone();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    loop {
        let messages = store
            .load_messages(session_id)
            .await
            .expect("load messages");
        if messages
            .first()
            .map(|message| message_text(message).starts_with("This session is being continued"))
            .unwrap_or(false)
        {
            return messages;
        }
        if tokio::time::Instant::now() >= deadline {
            let texts: Vec<String> = messages.iter().map(message_text).collect();
            panic!("timed out waiting for compacted history; current messages: {texts:?}");
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

async fn wait_for_messages(
    harness: &ServiceHarness,
    session_id: &str,
    expected: usize,
) -> Vec<ModelInputMessage> {
    let store: Arc<dyn ContextStore> = harness.host.agent.store().clone();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    loop {
        let messages = store
            .load_messages(session_id)
            .await
            .expect("load messages");
        if messages.len() == expected {
            return messages;
        }
        if tokio::time::Instant::now() >= deadline {
            let texts: Vec<String> = messages.iter().map(message_text).collect();
            panic!("timed out waiting for {expected} messages; current messages: {texts:?}");
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

// ---------------------------------------------------------------------------
// V4 `compact`
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn v4_compact_command_runs_real_summary_with_frozen_model() {
    let dir = TestDir::new("compact-v4");
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let ws = workspace.to_string_lossy().to_string();
    let session_id = "ses-v4-compact";

    let provider = ScriptedProvider::new(vec![text_result("<summary>compacted summary</summary>")]);
    let recording = RecordingResolver::new(provider.clone());
    let resolver: Arc<dyn AgentProviderResolver> = recording.clone();
    let harness = ServiceHarness::new(&dir, Some(Arc::clone(&resolver))).await;
    let channel = harness.agent();
    bootstrap(&channel).await;
    create_session(&channel, &ws, session_id).await;
    let seeded = seed_history(&harness, &ws, session_id).await;

    let ack = call_json(
        &channel,
        "sendConversationCommandV4",
        json!({
            "workspacePath": ws,
            "envelope": {
                "commandId": "cmd-compact-v4-1",
                "type": "compact",
                "sessionId": session_id,
                "payload": {
                    "modelSelection": {
                        "providerId": "frozen-provider",
                        "modelId": "frozen-model"
                    }
                }
            }
        }),
    )
    .await;
    assert_eq!(ack["commandId"], json!("cmd-compact-v4-1"));
    assert_eq!(ack["status"], json!("accepted"));
    assert!(ack["revisionAtDecision"].as_i64().is_some());

    let compacted = wait_for_compacted_history(&harness, session_id).await;
    // Replacement = summary message + the preserved assistant-started round.
    assert_eq!(compacted.len(), 3);
    assert!(message_text(&compacted[0]).contains("compacted summary"));
    assert_eq!(compacted[1], seeded[1]);
    assert_eq!(compacted[2], seeded[2]);

    // The summary request really ran on the model frozen by the command
    // payload, with no tools and the dedicated compaction output cap.
    let requests = provider.requests();
    assert_eq!(requests.len(), 1);
    let request = &requests[0];
    assert_eq!(request.provider_id, "frozen-provider");
    assert_eq!(request.model_id, "frozen-model");
    assert_eq!(request.max_tokens, Some(COMPACT_SUMMARY_MAX_OUTPUT_TOKENS));
    assert!(request.tools.is_empty());
    assert_eq!(
        request
            .metadata
            .as_ref()
            .and_then(|value| value["purpose"].as_str()),
        Some("context_compaction")
    );
    assert_eq!(
        request
            .metadata
            .as_ref()
            .and_then(|value| value["trigger"].as_str()),
        Some("manual")
    );
    assert_eq!(request.messages.len(), seeded.len() + 1);
    assert_eq!(&request.messages[..seeded.len()], &seeded[..]);
    let prompt = message_text(&request.messages[seeded.len()]);
    assert!(prompt.contains("Your task is to create a detailed summary of the conversation so far"));
    assert!(prompt.contains("Do NOT call any tools"));

    // Both the preflight (`resolve_model`) and the runtime resolution used the
    // frozen selection from the command payload.
    let resolved = recording.requests();
    assert!(resolved.iter().any(|request| {
        request.provider_id.as_deref() == Some("frozen-provider")
            && request.model_id.as_deref() == Some("frozen-model")
    }));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn v4_compact_rejects_duplicate_command_with_operation_lock() {
    let dir = TestDir::new("compact-lock");
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let ws = workspace.to_string_lossy().to_string();
    let session_id = "ses-v4-compact-lock";

    let (provider, started, gate) = GatedProvider::new("<summary>gated summary</summary>");
    let resolver: Arc<dyn AgentProviderResolver> = RecordingResolver::new(provider.clone());
    let harness = ServiceHarness::new(&dir, Some(Arc::clone(&resolver))).await;
    let channel = harness.agent();
    bootstrap(&channel).await;
    create_session(&channel, &ws, session_id).await;
    seed_history(&harness, &ws, session_id).await;

    let first = call_json(
        &channel,
        "sendConversationCommandV4",
        json!({
            "workspacePath": ws,
            "envelope": {
                "commandId": "cmd-compact-lock-1",
                "type": "compact",
                "sessionId": session_id,
                "payload": {"modelSelection": {"providerId": TEST_PROVIDER, "modelId": TEST_MODEL}}
            }
        }),
    )
    .await;
    assert_eq!(first["status"], json!("accepted"));

    tokio::time::timeout(Duration::from_secs(10), started)
        .await
        .expect("first compaction should start its summary request")
        .expect("summary request started");

    // A second V4 compact while the first is in flight is rejected with the
    // upstream reason code; nothing is queued.
    let second = call_json(
        &channel,
        "sendConversationCommandV4",
        json!({
            "workspacePath": ws,
            "envelope": {
                "commandId": "cmd-compact-lock-2",
                "type": "compact",
                "sessionId": session_id,
                "payload": {}
            }
        }),
    )
    .await;
    assert_eq!(second["commandId"], json!("cmd-compact-lock-2"));
    assert_eq!(second["status"], json!("rejected"));
    assert_eq!(second["reasonCode"], json!("compactOperationLock"));
    assert_eq!(
        second["message"],
        json!("Compact is already running or queued")
    );

    // `compactSession` reports the same condition through its own schema.
    let via_rpc = call_json(&channel, "compactSession", json!({"sessionId": session_id})).await;
    assert_eq!(
        via_rpc.pointer("/compact/state").and_then(Json::as_str),
        Some("already_running")
    );
    assert_eq!(
        via_rpc.get("response").and_then(Json::as_str),
        Some("Context compaction is already running.")
    );
    assert!(via_rpc
        .pointer("/compact/operationId")
        .and_then(Json::as_str)
        .is_some_and(|value| value.starts_with("compact_")));

    // Only the accepted compaction runs and replaces history.
    gate.add_permits(1);
    let compacted = wait_for_compacted_history(&harness, session_id).await;
    assert_eq!(compacted.len(), 3);
    assert!(message_text(&compacted[0]).contains("gated summary"));
    assert_eq!(provider.requests().len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn v4_compact_rejects_unknown_session() {
    let dir = TestDir::new("compact-nosession");
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let ws = workspace.to_string_lossy().to_string();

    let provider = ScriptedProvider::new(vec![]);
    let resolver: Arc<dyn AgentProviderResolver> = RecordingResolver::new(provider.clone());
    let harness = ServiceHarness::new(&dir, Some(Arc::clone(&resolver))).await;
    let channel = harness.agent();
    bootstrap(&channel).await;

    let ack = call_json(
        &channel,
        "sendConversationCommandV4",
        json!({
            "workspacePath": ws,
            "envelope": {
                "commandId": "cmd-compact-missing-session",
                "type": "compact",
                "sessionId": "ses-compact-missing",
                "payload": {}
            }
        }),
    )
    .await;
    assert_eq!(ack["status"], json!("rejected"));
    assert_eq!(ack["reasonCode"], json!("proto.sessionNotFound"));
    assert_eq!(ack["revisionAtDecision"], json!(0));

    // `compactSession` fails closed for an unknown session as well.
    let error = call_raw(
        &channel,
        "compactSession",
        json!({"sessionId": "ses-compact-missing"}),
    )
    .await
    .expect_err("compacting an unknown session must fail");
    assert!(
        error.contains("Session not found"),
        "unexpected error: {error}"
    );
    assert!(provider.requests().is_empty());
}

// ---------------------------------------------------------------------------
// `compactSession`
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn compact_session_runs_real_summary_with_custom_instructions() {
    let dir = TestDir::new("compact-rpc");
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let ws = workspace.to_string_lossy().to_string();
    let session_id = "ses-rpc-compact";

    let provider = ScriptedProvider::new(vec![text_result(
        "<summary>rpc compacted summary</summary>",
    )]);
    let resolver: Arc<dyn AgentProviderResolver> = RecordingResolver::new(provider.clone());
    let harness = ServiceHarness::new(&dir, Some(Arc::clone(&resolver))).await;
    let channel = harness.agent();
    bootstrap(&channel).await;
    create_session(&channel, &ws, session_id).await;
    let seeded = seed_history(&harness, &ws, session_id).await;

    // The contract params carry no `workspacePath`; the service resolves the
    // directory from the recorded session workspace / persisted session row.
    let result = call_json(
        &channel,
        "compactSession",
        json!({
            "sessionId": session_id,
            "instructions": "keep decisions",
            "modelSelection": {"providerId": "frozen-provider", "modelId": "frozen-model"}
        }),
    )
    .await;
    assert_eq!(
        result.get("response").and_then(Json::as_str),
        Some("Context compaction started.")
    );
    assert_eq!(
        result.pointer("/compact/state").and_then(Json::as_str),
        Some("accepted")
    );
    assert!(result
        .pointer("/compact/operationId")
        .and_then(Json::as_str)
        .is_some_and(|value| value.starts_with("compact_")));
    assert!(result
        .pointer("/snapshot/session/sessionId")
        .and_then(Json::as_str)
        .is_some_and(|value| value == session_id));

    let compacted = wait_for_compacted_history(&harness, session_id).await;
    assert_eq!(compacted.len(), 3);
    assert!(message_text(&compacted[0]).contains("rpc compacted summary"));
    assert_eq!(compacted[1], seeded[1]);
    assert_eq!(compacted[2], seeded[2]);

    let requests = provider.requests();
    assert_eq!(requests.len(), 1);
    let request = &requests[0];
    assert_eq!(request.provider_id, "frozen-provider");
    assert_eq!(request.model_id, "frozen-model");
    assert_eq!(request.max_tokens, Some(COMPACT_SUMMARY_MAX_OUTPUT_TOKENS));
    assert!(request.tools.is_empty());
    let prompt = message_text(request.messages.last().expect("prompt message"));
    assert!(prompt.contains("Additional Instructions:\nkeep decisions"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn compaction_is_rejected_while_a_turn_is_running() {
    let dir = TestDir::new("compact-busy");
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let ws = workspace.to_string_lossy().to_string();
    let session_id = "ses-compact-busy";

    let (provider, started, gate) = GatedProvider::new("turn reply");
    let resolver: Arc<dyn AgentProviderResolver> = RecordingResolver::new(provider.clone());
    let harness = ServiceHarness::new(&dir, Some(Arc::clone(&resolver))).await;
    let channel = harness.agent();
    bootstrap(&channel).await;
    create_session(&channel, &ws, session_id).await;

    let send = call_json(
        &channel,
        "sendConversationCommandV4",
        json!({
            "workspacePath": ws,
            "envelope": {
                "commandId": "cmd-turn-before-compact",
                "type": "sendText",
                "sessionId": session_id,
                "payload": {"text": "hello"}
            }
        }),
    )
    .await;
    assert_eq!(send["status"], json!("accepted"));

    tokio::time::timeout(Duration::from_secs(10), started)
        .await
        .expect("turn should start its model request")
        .expect("turn request started");

    // The native runtime has no command queue: a running turn is reported as
    // an explicit `activeTurn` rejection, never silently dropped.
    let ack = call_json(
        &channel,
        "sendConversationCommandV4",
        json!({
            "workspacePath": ws,
            "envelope": {
                "commandId": "cmd-compact-while-busy",
                "type": "compact",
                "sessionId": session_id,
                "payload": {}
            }
        }),
    )
    .await;
    assert_eq!(ack["status"], json!("rejected"));
    assert_eq!(ack["reasonCode"], json!("activeTurn"));
    assert_eq!(
        ack["message"],
        json!("Cannot compact while a turn is running")
    );

    let error = call_raw(&channel, "compactSession", json!({"sessionId": session_id}))
        .await
        .expect_err("compacting a running session must fail");
    assert!(error.contains("activeTurn"), "unexpected error: {error}");

    // Release the turn; it persists the user + assistant messages and no
    // summary request was ever issued.
    gate.add_permits(1);
    let messages = wait_for_messages(&harness, session_id, 2).await;
    let texts: Vec<String> = messages.iter().map(message_text).collect();
    assert!(texts.iter().any(|text| text == "hello"), "texts: {texts:?}");
    assert!(
        texts.iter().any(|text| text == "turn reply"),
        "texts: {texts:?}"
    );
    assert_eq!(provider.requests().len(), 1);
}
