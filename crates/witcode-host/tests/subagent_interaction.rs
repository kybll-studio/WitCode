//! Subagent approval / `AskUserQuestion` interaction bus and root-session
//! mirroring tests (SPEC §8.2 / §8.4).
//!
//! Covers:
//! 1. Foreground approval routed to the root session with namespaced tool call
//!    id + strict `origin`; parent V4 pending interaction + `Waiting` subagent
//!    status; `allow` resumes the child (real Write) and clears the pending.
//! 2. Child `AskUserQuestion` mirrored as `UserInput` with `origin`; answers
//!    resolve through the root session / namespaced tool call id and reach the
//!    child tool; child session / raw tool id resolution fails closed.
//! 3. Permission timeout fails closed (no file write, no pending residue,
//!    mirrored `permission_denied`).
//! 4. Stopping a subagent while approval is pending clears the mirrored
//!    interaction via the settlement safety net.
//! 5. Stopping a subagent while `AskUserQuestion` is pending cleans the root
//!    elicitation slot (no leak).

mod common;

use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use common::mock_server::{
    anthropic_text_sse, anthropic_tool_use_sse, delayed_sse_response, sse_response,
    AnthropicToolUse, CapturedRequest, MockResponse, MockServer, SseChunk,
};
use common::{build_provider_client, TEST_MODEL, TEST_PROVIDER};
use serde_json::{json, Value};
use witcode_agent::error::CoreError;
use witcode_agent::events::{SessionEvent, SessionEventType};
use witcode_agent::provider::ModelProvider;
use witcode_agent::runtime::ModelRetryPolicy;
use witcode_agent::turn::TurnResultType;
use witcode_agent::types::CollaborationMode;
use witcode_agent::BoxFuture;
use witcode_host::{
    AgentProviderRequest, AgentProviderResolver, AgentRuntimeUpdate, AgentTurnRequest, HostOptions,
    HostServices, ProviderAdapter, ResolvedAgentProvider, StaticProviderResolver,
    SUBAGENT_INTERACTION_CLEANUP_REASON,
};
use witcode_provider::ApiType;
use witcode_tools::{
    ManualPermissionBroker, PermissionBroker, PermissionBrokerRequest, PermissionBrokerResult,
};
use witcode_v4::model::{InteractionOriginKind, InteractionRequestOrigin};
use witcode_v4::snapshot::{
    ConversationSnapshot, EndedSubagentStatus, InteractionKind, InteractionPayload,
    RunningSubagentStatus,
};

fn fast_retry() -> ModelRetryPolicy {
    ModelRetryPolicy {
        max_attempts: 1,
        initial_delay_ms: 0,
        max_delay_ms: 0,
    }
}

fn path_text(path: &Path) -> String {
    path.to_string_lossy().to_string()
}

fn build_host(
    dir: &tempfile::TempDir,
    server: &MockServer,
    broker: Arc<dyn PermissionBroker>,
    permission_timeout_ms: Option<u64>,
) -> Arc<HostServices> {
    let client = build_provider_client(
        ApiType::AnthropicMessages,
        &server.base_url,
        TEST_MODEL,
        "ses-subagent-interaction-provider",
    );
    let resolver: Arc<dyn AgentProviderResolver> = Arc::new(StaticProviderResolver::new(
        Arc::new(ProviderAdapter::new(client)),
        TEST_PROVIDER,
        TEST_MODEL,
    ));
    let options = HostOptions::new(common::foreground_subagent_test_paths(dir.path()))
        .with_provider_resolver(resolver)
        .with_approval_broker(broker)
        .with_permission_timeout_ms(permission_timeout_ms)
        .with_model_retry(fast_retry());
    Arc::new(HostServices::with_options(options).expect("host services should start"))
}

fn text_reply(text: &str) -> MockResponse {
    sse_response(anthropic_text_sse(&[text], 10, 5))
}

fn background_agent_tool_use_reply(
    tool_call_id: &str,
    description: &str,
    prompt: &str,
) -> MockResponse {
    let tool = AnthropicToolUse::new(
        tool_call_id,
        "Agent",
        json!({
            "description": description,
            "prompt": prompt,
            "run_in_background": true,
        }),
    );
    sse_response(anthropic_tool_use_sse(
        &["Launching in background."],
        &[tool],
        20,
        8,
    ))
}

struct SessionSplitResolver {
    parent: Arc<dyn ModelProvider>,
    child: Arc<dyn ModelProvider>,
}

impl AgentProviderResolver for SessionSplitResolver {
    fn resolve<'a>(
        &'a self,
        request: &'a AgentProviderRequest,
    ) -> BoxFuture<'a, Result<ResolvedAgentProvider, CoreError>> {
        Box::pin(async move {
            let provider = if request.session_id.starts_with("subagent_") {
                Arc::clone(&self.child)
            } else {
                Arc::clone(&self.parent)
            };
            Ok(ResolvedAgentProvider {
                provider,
                provider_id: TEST_PROVIDER.to_string(),
                model_id: TEST_MODEL.to_string(),
                reasoning_level: None,
            })
        })
    }
}

fn provider_adapter(base_url: &str, session_id: &str) -> Arc<dyn ModelProvider> {
    Arc::new(ProviderAdapter::new(build_provider_client(
        ApiType::AnthropicMessages,
        base_url,
        TEST_MODEL,
        session_id,
    )))
}

fn build_split_host(
    dir: &tempfile::TempDir,
    parent_server: &MockServer,
    child_server: &MockServer,
    broker: Arc<dyn PermissionBroker>,
    permission_timeout_ms: Option<u64>,
) -> Arc<HostServices> {
    let resolver: Arc<dyn AgentProviderResolver> = Arc::new(SessionSplitResolver {
        parent: provider_adapter(&parent_server.base_url, "ses-interaction-parent-provider"),
        child: provider_adapter(&child_server.base_url, "ses-interaction-child-provider"),
    });
    let options = HostOptions::new(common::foreground_subagent_test_paths(dir.path()))
        .with_provider_resolver(resolver)
        .with_approval_broker(broker)
        .with_permission_timeout_ms(permission_timeout_ms)
        .with_model_retry(fast_retry());
    Arc::new(HostServices::with_options(options).expect("host services should start"))
}

fn agent_tool_use_reply(tool_call_id: &str, description: &str, prompt: &str) -> MockResponse {
    let tool = AnthropicToolUse::new(
        tool_call_id,
        "Agent",
        json!({
            "description": description,
            "prompt": prompt,
        }),
    );
    sse_response(anthropic_tool_use_sse(
        &["Delegating to a subagent."],
        &[tool],
        20,
        8,
    ))
}

fn tool_use_reply(
    tool_call_id: &str,
    tool_name: &str,
    input: Value,
    text_token_count: u64,
    output_token_count: u64,
) -> MockResponse {
    sse_response(anthropic_tool_use_sse(
        &["Working."],
        &[AnthropicToolUse::new(tool_call_id, tool_name, input)],
        text_token_count,
        output_token_count,
    ))
}

fn delayed_text_reply(text: &str, delay_ms: u64) -> MockResponse {
    let chunks: Vec<SseChunk> = anthropic_text_sse(&[text], 9, 4)
        .into_iter()
        .map(|chunk| SseChunk::delayed(chunk, delay_ms))
        .collect();
    delayed_sse_response(chunks)
}

fn tool_result_texts(requests: &[CapturedRequest], index: usize) -> Vec<String> {
    let request = requests
        .get(index)
        .unwrap_or_else(|| panic!("missing provider request at index {index}"));
    request.body["messages"]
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

fn events_of_type(
    events: &[SessionEvent],
    session_id: &str,
    event_type: SessionEventType,
) -> Vec<SessionEvent> {
    events
        .iter()
        .filter(|event| event.session_id == session_id && event.event_type == event_type)
        .cloned()
        .collect()
}

#[derive(Clone)]
struct EventCollector {
    events: Arc<Mutex<Vec<SessionEvent>>>,
}

impl EventCollector {
    fn new(services: &HostServices) -> Self {
        let events = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&events);
        services.agent.subscribe_updates(Arc::new(move |update| {
            if let AgentRuntimeUpdate::AgentEvent(event) = update {
                sink.lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .push(event.clone());
            }
        }));
        Self { events }
    }

    fn all(&self) -> Vec<SessionEvent> {
        self.events
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    async fn wait_for_event(
        &self,
        session_id: &str,
        event_type: SessionEventType,
        timeout: Duration,
    ) -> SessionEvent {
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(event) = self
                .all()
                .into_iter()
                .find(|event| event.session_id == session_id && event.event_type == event_type)
            {
                return event;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for {event_type:?} on session {session_id}"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }
}

/// A manual broker whose requests are recorded but never auto-resolved.
fn gated_broker() -> (
    Arc<ManualPermissionBroker>,
    Arc<Mutex<Vec<PermissionBrokerRequest>>>,
) {
    let requests = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&requests);
    let broker = Arc::new(ManualPermissionBroker::with_on_request(Arc::new(
        move |request: &PermissionBrokerRequest| {
            sink.lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .push(request.clone());
        },
    )));
    (broker, requests)
}

async fn wait_for_recorded_request(
    requests: &Arc<Mutex<Vec<PermissionBrokerRequest>>>,
    timeout: Duration,
) -> PermissionBrokerRequest {
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(request) = requests
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .first()
            .cloned()
        {
            return request;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for a broker permission request"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

async fn wait_for_snapshot<F>(
    services: &HostServices,
    session_id: &str,
    timeout: Duration,
    mut predicate: F,
) -> ConversationSnapshot
where
    F: FnMut(&ConversationSnapshot) -> bool,
{
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(snapshot) = services.agent.conversation_snapshot(session_id).await {
            if predicate(&snapshot) {
                return snapshot;
            }
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for snapshot condition on {session_id}"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

fn parse_origin(value: &Value) -> InteractionRequestOrigin {
    serde_json::from_value(value.clone()).expect("strict InteractionRequestOrigin")
}

fn assert_origin_fields(
    origin: &InteractionRequestOrigin,
    agent_id: &str,
    child_session_id: &str,
    parent_session_id: &str,
    description: &str,
    parent_tool_call_id: &str,
) {
    assert_eq!(origin.kind, InteractionOriginKind::Subagent);
    assert_eq!(origin.agent_id, agent_id);
    assert_eq!(origin.agent_type, "general-purpose");
    assert_eq!(origin.child_session_id, child_session_id);
    assert_eq!(origin.description.as_deref(), Some(description));
    assert_eq!(origin.parent_session_id, parent_session_id);
    assert_eq!(
        origin.parent_tool_call_id.as_deref(),
        Some(parent_tool_call_id)
    );
    assert!(
        origin
            .child_turn_id
            .as_deref()
            .is_some_and(|value| !value.is_empty()),
        "childTurnId must be populated: {origin:?}"
    );
    assert!(
        origin
            .parent_turn_id
            .as_deref()
            .is_some_and(|value| !value.is_empty()),
        "parentTurnId must be populated: {origin:?}"
    );
}

fn spawned_ids(spawned: &SessionEvent) -> (String, String, String, String) {
    (
        spawned.payload["agentId"]
            .as_str()
            .expect("agentId")
            .to_string(),
        spawned.payload["taskId"]
            .as_str()
            .expect("taskId")
            .to_string(),
        spawned.payload["executionId"]
            .as_str()
            .expect("executionId")
            .to_string(),
        spawned.payload["childSessionId"]
            .as_str()
            .expect("childSessionId")
            .to_string(),
    )
}

// ---------------------------------------------------------------------------
// 1. Foreground approval mirror + allow resume
// ---------------------------------------------------------------------------

#[tokio::test]
async fn foreground_approval_mirrors_to_root_and_resolves_allow() {
    let dir = tempfile::tempdir().expect("tempdir");
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let target = workspace.join("approved-write.txt");
    let target_text = path_text(&target);
    let parent_session = "ses-parent-mirror-allow";

    let (broker, recorded) = gated_broker();
    let server = MockServer::spawn(vec![
        agent_tool_use_reply("toolu_agent_mirror", "Mirrored child", "Write the file"),
        tool_use_reply(
            "toolu_child_write_mirror",
            "Write",
            json!({ "file_path": target_text, "content": "approved content" }),
            12,
            6,
        ),
        delayed_text_reply("wrote the file", 200),
        text_reply("parent saw child write"),
    ])
    .await;
    let services = build_host(&dir, &server, broker.clone(), Some(5_000));
    let collector = EventCollector::new(&services);

    let agent = Arc::clone(&services.agent);
    let run = tokio::spawn(async move {
        agent
            .run_turn(
                AgentTurnRequest::new(workspace.clone(), parent_session, "delegate write")
                    .with_model(TEST_PROVIDER, TEST_MODEL)
                    .with_mode(CollaborationMode::Build),
            )
            .await
    });

    let spawned = collector
        .wait_for_event(
            parent_session,
            SessionEventType::SubagentSpawned,
            Duration::from_secs(5),
        )
        .await;
    let (agent_id, _task_id, _execution_id, child_session_id) = spawned_ids(&spawned);
    let expected_tool_call_id = format!("tool_subagent_{agent_id}_toolu_child_write_mirror");

    let request = wait_for_recorded_request(&recorded, Duration::from_secs(5)).await;
    assert_eq!(request.tool_name, "Write");
    assert_eq!(
        request.session_id, parent_session,
        "approval request must route to the root session"
    );
    assert_eq!(request.tool_call_id, expected_tool_call_id);
    assert_eq!(
        request.args_hash,
        witcode_tools::canonical_args_hash(&request.input)
    );
    let origin_value = request
        .origin
        .clone()
        .expect("approval request must carry origin");
    let origin = parse_origin(&origin_value);
    assert_origin_fields(
        &origin,
        &agent_id,
        &child_session_id,
        parent_session,
        "Mirrored child",
        "toolu_agent_mirror",
    );

    let pending_snapshot = wait_for_snapshot(
        &services,
        parent_session,
        Duration::from_secs(5),
        |snapshot| !snapshot.pending_interactions.is_empty(),
    )
    .await;
    assert_eq!(pending_snapshot.pending_interactions.len(), 1);
    let pending = &pending_snapshot.pending_interactions[0];
    assert_eq!(pending.kind, InteractionKind::Permission);
    assert_eq!(pending.interaction_id, request.request_id);
    match &pending.payload {
        InteractionPayload::Permission(payload) => {
            assert_eq!(payload.tool_call_id, expected_tool_call_id);
            assert_eq!(payload.tool_name, "Write");
            let pending_origin = payload.origin.as_ref().expect("pending origin");
            assert_eq!(pending_origin.kind, InteractionOriginKind::Subagent);
            assert_eq!(pending_origin.agent_id, agent_id);
            assert_eq!(pending_origin.child_session_id, child_session_id);
            assert_eq!(pending_origin.parent_session_id, parent_session);
            assert_eq!(
                pending_origin.parent_tool_call_id.as_deref(),
                Some("toolu_agent_mirror")
            );
        }
        other => panic!("expected permission pending interaction, got {other:?}"),
    }
    let subagents = pending_snapshot
        .subagents
        .as_ref()
        .expect("subagent projection");
    assert_eq!(subagents.running.len(), 1);
    assert_eq!(subagents.running[0].child_session_id, child_session_id);
    assert_eq!(subagents.running[0].status, RunningSubagentStatus::Waiting);

    // Mirrored parent event gets its own event id/seq and strict payload; the
    // child's original event stays untouched in the child session.
    let events = collector.all();
    let child_requested = events_of_type(
        &events,
        &child_session_id,
        SessionEventType::PermissionRequested,
    );
    let root_requested = events_of_type(
        &events,
        parent_session,
        SessionEventType::PermissionRequested,
    );
    assert_eq!(child_requested.len(), 1);
    assert_eq!(root_requested.len(), 1);
    assert_ne!(child_requested[0].id, root_requested[0].id);
    assert_ne!(
        child_requested[0].sequence_number,
        root_requested[0].sequence_number
    );
    assert_eq!(root_requested[0].payload["origin"], origin_value);
    assert_eq!(
        root_requested[0].payload["childSessionId"],
        json!(child_session_id)
    );
    assert_eq!(
        root_requested[0].payload["toolCallId"],
        json!(expected_tool_call_id)
    );
    assert_eq!(root_requested[0].payload["toolName"], json!("Write"));
    assert!(root_requested[0].payload.get("source").is_none());
    assert!(root_requested[0].payload.get("forcedDecision").is_none());
    assert!(root_requested[0].payload.get("forced_decision").is_none());

    assert!(
        broker
            .resolve_permission(&request.request_id, PermissionBrokerResult::allow(),)
            .await,
        "allow resolution must wake the waiting broker"
    );

    // Right after resolution the pending interaction is gone and the running
    // subagent is restored to Running (its final response is delayed).
    let resumed = wait_for_snapshot(
        &services,
        parent_session,
        Duration::from_secs(3),
        |snapshot| {
            snapshot.pending_interactions.is_empty()
                && snapshot.subagents.as_ref().is_some_and(|subagents| {
                    subagents
                        .running
                        .iter()
                        .any(|entry| entry.status == RunningSubagentStatus::Running)
                })
        },
    )
    .await;
    assert!(resumed.pending_interactions.is_empty());

    let result = run
        .await
        .expect("join")
        .expect("parent turn should succeed");
    assert_eq!(result.outcome.result_type, TurnResultType::Success);
    assert_eq!(result.outcome.response, "parent saw child write");
    assert_eq!(
        std::fs::read_to_string(&target).expect("allowed Write must create the file"),
        "approved content"
    );

    let final_snapshot = wait_for_snapshot(
        &services,
        parent_session,
        Duration::from_secs(5),
        |snapshot| {
            snapshot.pending_interactions.is_empty()
                && snapshot.subagents.as_ref().is_some_and(|subagents| {
                    subagents.running.is_empty() && subagents.ended_total == 1
                })
        },
    )
    .await;
    let ended = final_snapshot
        .subagents
        .as_ref()
        .and_then(|subagents| subagents.ended.as_ref())
        .expect("ended subagents");
    assert_eq!(ended.len(), 1);
    assert_eq!(ended[0].status, EndedSubagentStatus::Success);
    assert_eq!(ended[0].child_session_id, child_session_id);

    let events = collector.all();
    let root_resolved = events_of_type(
        &events,
        parent_session,
        SessionEventType::PermissionResolved,
    );
    assert_eq!(root_resolved.len(), 1);
    assert_eq!(
        root_resolved[0].payload["toolCallId"],
        json!(expected_tool_call_id)
    );
    assert_eq!(root_resolved[0].payload["decision"], json!("allow"));
    assert_eq!(
        root_resolved[0].payload["childSessionId"],
        json!(child_session_id)
    );
    assert!(root_resolved[0].payload.get("origin").is_none());
    assert!(root_resolved[0].payload.get("source").is_none());
    let stopped = events_of_type(&events, parent_session, SessionEventType::SubagentStopped);
    assert_eq!(stopped.len(), 1);
    assert_eq!(stopped[0].payload["status"], json!("completed"));
    assert!(services.agent.subagent_registry().is_empty());
    let requests = server.finish().await;
    assert_eq!(requests.len(), 4);
}

// ---------------------------------------------------------------------------
// 2. AskUserQuestion mirror + resolution through the root session
// ---------------------------------------------------------------------------

#[tokio::test]
async fn subagent_ask_user_question_mirrors_user_input_and_resolves_through_root() {
    let dir = tempfile::tempdir().expect("tempdir");
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let parent_session = "ses-parent-mirror-ask";
    let question = "Which library?";
    let questions_input = json!({
        "questions": [{
            "question": question,
            "header": "Library",
            "options": [
                {"label": "Rust", "description": "Use Rust"},
                {"label": "Go", "description": "Use Go"}
            ]
        }]
    });

    let (broker, recorded) = gated_broker();
    let server = MockServer::spawn(vec![
        agent_tool_use_reply("toolu_agent_ask", "Questioning child", "Ask the user"),
        tool_use_reply("toolu_child_ask", "AskUserQuestion", questions_input, 12, 6),
        text_reply("child got the answer"),
        text_reply("parent done ask"),
    ])
    .await;
    let services = build_host(&dir, &server, broker.clone(), Some(5_000));
    let collector = EventCollector::new(&services);

    let agent = Arc::clone(&services.agent);
    let run = tokio::spawn(async move {
        agent
            .run_turn(
                AgentTurnRequest::new(workspace.clone(), parent_session, "delegate ask")
                    .with_model(TEST_PROVIDER, TEST_MODEL)
                    .with_mode(CollaborationMode::Build),
            )
            .await
    });

    let spawned = collector
        .wait_for_event(
            parent_session,
            SessionEventType::SubagentSpawned,
            Duration::from_secs(5),
        )
        .await;
    let (agent_id, _task_id, _execution_id, child_session_id) = spawned_ids(&spawned);
    let expected_tool_call_id = format!("tool_subagent_{agent_id}_toolu_child_ask");

    let request = wait_for_recorded_request(&recorded, Duration::from_secs(5)).await;
    assert_eq!(request.tool_name, "AskUserQuestion");
    assert_eq!(request.session_id, parent_session);
    assert_eq!(request.tool_call_id, expected_tool_call_id);
    let origin_value = request.origin.clone().expect("origin");
    let origin = parse_origin(&origin_value);
    assert_origin_fields(
        &origin,
        &agent_id,
        &child_session_id,
        parent_session,
        "Questioning child",
        "toolu_agent_ask",
    );

    let pending_snapshot = wait_for_snapshot(
        &services,
        parent_session,
        Duration::from_secs(5),
        |snapshot| !snapshot.pending_interactions.is_empty(),
    )
    .await;
    assert_eq!(pending_snapshot.pending_interactions.len(), 1);
    let pending = &pending_snapshot.pending_interactions[0];
    assert_eq!(pending.kind, InteractionKind::UserInput);
    assert_eq!(pending.interaction_id, request.request_id);
    match &pending.payload {
        InteractionPayload::UserInput(payload) => {
            assert_eq!(
                payload.tool_call_id.as_deref(),
                Some(expected_tool_call_id.as_str())
            );
            assert_eq!(payload.tool_name.as_deref(), Some("AskUserQuestion"));
            let questions = payload.questions.as_ref().expect("structured questions");
            assert_eq!(questions.len(), 1);
            assert_eq!(questions[0].question, question);
            assert_eq!(questions[0].header, "Library");
            assert_eq!(questions[0].options.len(), 2);
            assert_eq!(questions[0].options[0].value, "Rust");
            let pending_origin = payload.origin.as_ref().expect("user input origin");
            assert_eq!(pending_origin.kind, InteractionOriginKind::Subagent);
            assert_eq!(pending_origin.agent_id, agent_id);
            assert_eq!(pending_origin.child_session_id, child_session_id);
        }
        other => panic!("expected userInput pending interaction, got {other:?}"),
    }
    let subagents = pending_snapshot
        .subagents
        .as_ref()
        .expect("subagent projection");
    assert_eq!(subagents.running.len(), 1);
    assert_eq!(subagents.running[0].status, RunningSubagentStatus::Waiting);

    // The elicitation slot lives on the root session under the namespaced tool
    // call id; the child session/raw tool call id never holds a slot.
    let elicitation = services.agent.elicitation_broker();
    let root_pending = elicitation.pending_for_session(parent_session);
    assert_eq!(root_pending.len(), 1);
    assert_eq!(root_pending[0].request_id, request.request_id);
    assert_eq!(root_pending[0].tool_call_id, expected_tool_call_id);
    assert!(
        elicitation
            .pending_for_session(&child_session_id)
            .is_empty(),
        "child raw permission event must not register a child elicitation slot"
    );
    let answers = json!({ question: "Rust" });

    // Wrong session or raw child tool call id must fail closed.
    assert!(!elicitation.resolve_answers(
        &child_session_id,
        Some(&request.request_id),
        &expected_tool_call_id,
        answers.clone(),
    ));
    assert!(!elicitation.resolve_answers(
        parent_session,
        Some(&request.request_id),
        "toolu_child_ask",
        answers.clone(),
    ));
    assert!(elicitation.pending_for_session(parent_session).len() == 1);

    // Root-session resolution (same order as resolveInteraction: answers, then
    // the permission decision).
    assert!(elicitation.resolve_answers(
        parent_session,
        Some(&request.request_id),
        &expected_tool_call_id,
        answers,
    ));
    assert!(
        broker
            .resolve_permission(&request.request_id, PermissionBrokerResult::allow())
            .await
    );

    let result = run
        .await
        .expect("join")
        .expect("parent turn should succeed");
    assert_eq!(result.outcome.result_type, TurnResultType::Success);
    assert_eq!(result.outcome.response, "parent done ask");
    assert!(
        elicitation.pending_for_session(parent_session).is_empty(),
        "resolved elicitation slot must be consumed"
    );

    let requests = server.finish().await;
    assert_eq!(requests.len(), 4);
    let child_tool_results = tool_result_texts(&requests, 2);
    assert_eq!(child_tool_results.len(), 1);
    assert!(
        child_tool_results[0].contains("Rust"),
        "child AskUserQuestion tool result must carry the root answers: {}",
        child_tool_results[0]
    );

    let final_snapshot = wait_for_snapshot(
        &services,
        parent_session,
        Duration::from_secs(5),
        |snapshot| {
            snapshot.pending_interactions.is_empty()
                && snapshot.subagents.as_ref().is_some_and(|subagents| {
                    subagents.running.is_empty() && subagents.ended_total == 1
                })
        },
    )
    .await;
    assert!(final_snapshot.pending_interactions.is_empty());
    let events = collector.all();
    let root_requested = events_of_type(
        &events,
        parent_session,
        SessionEventType::PermissionRequested,
    );
    assert_eq!(root_requested.len(), 1);
    assert_eq!(
        root_requested[0].payload["toolName"],
        json!("AskUserQuestion")
    );
    assert_eq!(
        root_requested[0].payload["toolCallId"],
        json!(expected_tool_call_id)
    );
    assert_eq!(root_requested[0].payload["origin"], origin_value);
    assert!(root_requested[0].payload.get("source").is_none());
    let stopped = events_of_type(&events, parent_session, SessionEventType::SubagentStopped);
    assert_eq!(stopped.len(), 1);
    assert_eq!(stopped[0].payload["status"], json!("completed"));
    assert!(services.agent.subagent_registry().is_empty());
}

// ---------------------------------------------------------------------------
// 3. Permission timeout fails closed with no pending residue
// ---------------------------------------------------------------------------

#[tokio::test]
async fn permission_timeout_fails_closed_and_clears_mirrored_pending() {
    let dir = tempfile::tempdir().expect("tempdir");
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let target = workspace.join("timeout-write.txt");
    let target_text = path_text(&target);
    let parent_session = "ses-parent-mirror-timeout";

    let (broker, recorded) = gated_broker();
    let server = MockServer::spawn(vec![
        agent_tool_use_reply("toolu_agent_timeout", "Timeout child", "Try to write"),
        tool_use_reply(
            "toolu_child_timeout_write",
            "Write",
            json!({ "file_path": target_text, "content": "must not be written" }),
            12,
            6,
        ),
        text_reply("after timeout"),
        text_reply("parent after timeout"),
    ])
    .await;
    let services = build_host(&dir, &server, broker.clone(), Some(800));
    let collector = EventCollector::new(&services);

    let agent = Arc::clone(&services.agent);
    let run = tokio::spawn(async move {
        agent
            .run_turn(
                AgentTurnRequest::new(workspace.clone(), parent_session, "delegate timeout")
                    .with_model(TEST_PROVIDER, TEST_MODEL)
                    .with_mode(CollaborationMode::Build),
            )
            .await
    });

    let spawned = collector
        .wait_for_event(
            parent_session,
            SessionEventType::SubagentSpawned,
            Duration::from_secs(5),
        )
        .await;
    let (agent_id, _task_id, _execution_id, child_session_id) = spawned_ids(&spawned);
    let expected_tool_call_id = format!("tool_subagent_{agent_id}_toolu_child_timeout_write");

    let request = wait_for_recorded_request(&recorded, Duration::from_secs(5)).await;
    assert_eq!(request.session_id, parent_session);
    assert_eq!(request.tool_call_id, expected_tool_call_id);
    let origin = parse_origin(request.origin.as_ref().expect("origin"));
    assert_origin_fields(
        &origin,
        &agent_id,
        &child_session_id,
        parent_session,
        "Timeout child",
        "toolu_agent_timeout",
    );

    let pending_snapshot = wait_for_snapshot(
        &services,
        parent_session,
        Duration::from_secs(1),
        |snapshot| !snapshot.pending_interactions.is_empty(),
    )
    .await;
    assert_eq!(pending_snapshot.pending_interactions.len(), 1);
    assert_eq!(
        pending_snapshot
            .subagents
            .as_ref()
            .expect("subagents")
            .running[0]
            .status,
        RunningSubagentStatus::Waiting
    );

    let result = run
        .await
        .expect("join")
        .expect("parent turn should succeed");
    assert_eq!(result.outcome.result_type, TurnResultType::Success);
    assert_eq!(result.outcome.response, "parent after timeout");
    assert!(!target.exists(), "timed-out Write must not create the file");
    assert!(broker.list_pending_requests().await.is_empty());

    let final_snapshot = wait_for_snapshot(
        &services,
        parent_session,
        Duration::from_secs(5),
        |snapshot| {
            snapshot.pending_interactions.is_empty()
                && snapshot.subagents.as_ref().is_some_and(|subagents| {
                    subagents.running.is_empty() && subagents.ended_total == 1
                })
        },
    )
    .await;
    assert!(final_snapshot.pending_interactions.is_empty());

    let events = collector.all();
    let root_denied = events_of_type(&events, parent_session, SessionEventType::PermissionDenied);
    assert_eq!(root_denied.len(), 1);
    assert_eq!(
        root_denied[0].payload["toolCallId"],
        json!(expected_tool_call_id)
    );
    assert_eq!(
        root_denied[0].payload["childSessionId"],
        json!(child_session_id)
    );
    assert!(
        root_denied[0].payload["reason"]
            .as_str()
            .is_some_and(|reason| reason.contains("timed out")),
        "expected timeout denial reason, got {}",
        root_denied[0].payload
    );
    assert!(root_denied[0].payload.get("origin").is_none());
    assert!(root_denied[0].payload.get("source").is_none());
    let stopped = events_of_type(&events, parent_session, SessionEventType::SubagentStopped);
    assert_eq!(stopped.len(), 1);
    assert_eq!(stopped[0].payload["status"], json!("completed"));
    assert!(services.agent.subagent_registry().is_empty());
    let requests = server.finish().await;
    assert_eq!(requests.len(), 4);
}

// ---------------------------------------------------------------------------
// 4. Stopping a subagent with a pending approval clears the mirror
// ---------------------------------------------------------------------------

#[tokio::test]
async fn stop_subagent_while_approval_pending_cleans_root_pending_interaction() {
    let dir = tempfile::tempdir().expect("tempdir");
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let target = workspace.join("stopped-write.txt");
    let target_text = path_text(&target);
    let parent_session = "ses-parent-mirror-stop";

    let (broker, recorded) = gated_broker();
    let server = MockServer::spawn(vec![
        agent_tool_use_reply("toolu_agent_stop", "Stopped child", "Try to write"),
        tool_use_reply(
            "toolu_child_stop_write",
            "Write",
            json!({ "file_path": target_text, "content": "must not be written" }),
            12,
            6,
        ),
        text_reply("parent continued after stop"),
    ])
    .await;
    let services = build_host(&dir, &server, broker.clone(), Some(5_000));
    let collector = EventCollector::new(&services);

    let agent = Arc::clone(&services.agent);
    let run = tokio::spawn(async move {
        agent
            .run_turn(
                AgentTurnRequest::new(workspace.clone(), parent_session, "delegate stop")
                    .with_model(TEST_PROVIDER, TEST_MODEL)
                    .with_mode(CollaborationMode::Build),
            )
            .await
    });

    let spawned = collector
        .wait_for_event(
            parent_session,
            SessionEventType::SubagentSpawned,
            Duration::from_secs(5),
        )
        .await;
    let (agent_id, task_id, execution_id, child_session_id) = spawned_ids(&spawned);
    let expected_tool_call_id = format!("tool_subagent_{agent_id}_toolu_child_stop_write");

    let request = wait_for_recorded_request(&recorded, Duration::from_secs(5)).await;
    assert_eq!(request.tool_call_id, expected_tool_call_id);
    let pending_snapshot = wait_for_snapshot(
        &services,
        parent_session,
        Duration::from_secs(5),
        |snapshot| !snapshot.pending_interactions.is_empty(),
    )
    .await;
    assert_eq!(
        pending_snapshot
            .subagents
            .as_ref()
            .expect("subagents")
            .running[0]
            .status,
        RunningSubagentStatus::Waiting
    );

    assert!(
        services.agent.stop_subagent(&task_id, &execution_id).await,
        "stop_subagent must match the running entry"
    );
    let result = run
        .await
        .expect("join")
        .expect("parent turn should succeed");
    assert_eq!(result.outcome.result_type, TurnResultType::Success);
    assert_eq!(result.outcome.response, "parent continued after stop");
    assert!(!target.exists(), "stopped Write must not create the file");
    assert!(broker.list_pending_requests().await.is_empty());

    let final_snapshot = wait_for_snapshot(
        &services,
        parent_session,
        Duration::from_secs(5),
        |snapshot| {
            snapshot.pending_interactions.is_empty()
                && snapshot.subagents.as_ref().is_some_and(|subagents| {
                    subagents.running.is_empty() && subagents.ended_total == 1
                })
        },
    )
    .await;
    assert!(final_snapshot.pending_interactions.is_empty());
    assert!(services.agent.subagent_registry().is_empty());

    let events = collector.all();
    let root_requested = events_of_type(
        &events,
        parent_session,
        SessionEventType::PermissionRequested,
    );
    assert_eq!(root_requested.len(), 1);
    let root_denied = events_of_type(&events, parent_session, SessionEventType::PermissionDenied);
    assert_eq!(
        root_denied.len(),
        1,
        "settlement safety net must emit exactly one cleanup denial"
    );
    assert_eq!(
        root_denied[0].payload["toolCallId"],
        json!(expected_tool_call_id)
    );
    assert_eq!(
        root_denied[0].payload["reason"],
        json!(SUBAGENT_INTERACTION_CLEANUP_REASON)
    );
    assert_eq!(
        root_denied[0].payload["childSessionId"],
        json!(child_session_id)
    );
    assert!(root_denied[0].payload.get("origin").is_none());
    assert!(root_denied[0].payload.get("source").is_none());
    let stopped = events_of_type(&events, parent_session, SessionEventType::SubagentStopped);
    assert_eq!(stopped.len(), 1);
    assert_eq!(stopped[0].payload["status"], json!("cancelled"));
    let requests = server.finish().await;
    assert_eq!(requests.len(), 3);
}

// ---------------------------------------------------------------------------
// 5. Stopping a subagent with a pending AskUserQuestion cleans the slot
// ---------------------------------------------------------------------------

#[tokio::test]
async fn stop_subagent_while_ask_user_question_pending_cleans_root_elicitation() {
    let dir = tempfile::tempdir().expect("tempdir");
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let parent_session = "ses-parent-mirror-stop-ask";

    let (broker, recorded) = gated_broker();
    let server = MockServer::spawn(vec![
        agent_tool_use_reply("toolu_agent_stop_ask", "Stopped ask child", "Ask then stop"),
        tool_use_reply(
            "toolu_child_stop_ask",
            "AskUserQuestion",
            json!({
                "questions": [{
                    "question": "Still there?",
                    "header": "Check",
                    "options": [
                        {"label": "Yes", "description": "Continue"},
                        {"label": "No", "description": "Stop"}
                    ]
                }]
            }),
            12,
            6,
        ),
        text_reply("parent after ask stop"),
    ])
    .await;
    let services = build_host(&dir, &server, broker.clone(), Some(5_000));
    let collector = EventCollector::new(&services);

    let agent = Arc::clone(&services.agent);
    let run = tokio::spawn(async move {
        agent
            .run_turn(
                AgentTurnRequest::new(workspace.clone(), parent_session, "delegate stop ask")
                    .with_model(TEST_PROVIDER, TEST_MODEL)
                    .with_mode(CollaborationMode::Build),
            )
            .await
    });

    let spawned = collector
        .wait_for_event(
            parent_session,
            SessionEventType::SubagentSpawned,
            Duration::from_secs(5),
        )
        .await;
    let (agent_id, task_id, execution_id, child_session_id) = spawned_ids(&spawned);
    let expected_tool_call_id = format!("tool_subagent_{agent_id}_toolu_child_stop_ask");

    let request = wait_for_recorded_request(&recorded, Duration::from_secs(5)).await;
    assert_eq!(request.tool_name, "AskUserQuestion");
    assert_eq!(request.tool_call_id, expected_tool_call_id);
    let pending_snapshot = wait_for_snapshot(
        &services,
        parent_session,
        Duration::from_secs(5),
        |snapshot| !snapshot.pending_interactions.is_empty(),
    )
    .await;
    assert_eq!(
        pending_snapshot.pending_interactions[0].kind,
        InteractionKind::UserInput
    );
    let elicitation = services.agent.elicitation_broker();
    assert_eq!(elicitation.pending_for_session(parent_session).len(), 1);
    assert_eq!(
        elicitation.pending_for_session(parent_session)[0].tool_call_id,
        expected_tool_call_id
    );

    assert!(services.agent.stop_subagent(&task_id, &execution_id).await);
    let result = run
        .await
        .expect("join")
        .expect("parent turn should succeed");
    assert_eq!(result.outcome.response, "parent after ask stop");
    assert!(broker.list_pending_requests().await.is_empty());
    assert!(
        elicitation.pending_for_session(parent_session).is_empty(),
        "stopped child must not leak root elicitation slots"
    );
    assert!(elicitation
        .pending_for_session(&child_session_id)
        .is_empty());

    let final_snapshot = wait_for_snapshot(
        &services,
        parent_session,
        Duration::from_secs(5),
        |snapshot| {
            snapshot.pending_interactions.is_empty()
                && snapshot.subagents.as_ref().is_some_and(|subagents| {
                    subagents.running.is_empty() && subagents.ended_total == 1
                })
        },
    )
    .await;
    assert!(final_snapshot.pending_interactions.is_empty());
    assert!(services.agent.subagent_registry().is_empty());

    let events = collector.all();
    let root_denied = events_of_type(&events, parent_session, SessionEventType::PermissionDenied);
    assert_eq!(root_denied.len(), 1);
    assert_eq!(
        root_denied[0].payload["toolCallId"],
        json!(expected_tool_call_id)
    );
    assert_eq!(root_denied[0].payload["toolName"], json!("AskUserQuestion"));
    assert_eq!(
        root_denied[0].payload["reason"],
        json!(SUBAGENT_INTERACTION_CLEANUP_REASON)
    );
    assert_eq!(
        root_denied[0].payload["childSessionId"],
        json!(child_session_id)
    );
    let stopped = events_of_type(&events, parent_session, SessionEventType::SubagentStopped);
    assert_eq!(stopped.len(), 1);
    assert_eq!(stopped[0].payload["status"], json!("cancelled"));
    let requests = server.finish().await;
    assert_eq!(requests.len(), 3);
}

// ---------------------------------------------------------------------------
// 6. Background approval pending after the parent turn ends
// ---------------------------------------------------------------------------

#[tokio::test]
async fn background_child_approval_pending_survives_parent_turn_and_resolves_allow() {
    let dir = tempfile::tempdir().expect("tempdir");
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let target = workspace.join("background-approved.txt");
    let target_text = path_text(&target);
    let parent_session = "ses-parent-bg-mirror";

    let (broker, recorded) = gated_broker();
    let parent_server = MockServer::spawn(vec![
        background_agent_tool_use_reply(
            "toolu_bg_mirror_spawn",
            "Background mirrored child",
            "Write the file",
        ),
        text_reply("parent finished before child approval"),
    ])
    .await;
    let child_server = MockServer::spawn(vec![
        tool_use_reply(
            "toolu_bg_mirror_write",
            "Write",
            json!({ "file_path": target_text, "content": "background approved content" }),
            12,
            6,
        ),
        text_reply("background child wrote file"),
    ])
    .await;
    let services = build_split_host(
        &dir,
        &parent_server,
        &child_server,
        broker.clone(),
        Some(5_000),
    );
    let collector = EventCollector::new(&services);

    let result = services
        .agent
        .run_turn(
            AgentTurnRequest::new(
                workspace.clone(),
                parent_session,
                "delegate background write",
            )
            .with_model(TEST_PROVIDER, TEST_MODEL)
            .with_mode(CollaborationMode::Build),
        )
        .await
        .expect("parent turn should succeed");
    assert_eq!(result.outcome.result_type, TurnResultType::Success);
    assert_eq!(
        result.outcome.response,
        "parent finished before child approval"
    );

    let spawned = collector
        .wait_for_event(
            parent_session,
            SessionEventType::SubagentSpawned,
            Duration::from_secs(5),
        )
        .await;
    let (agent_id, _task_id, _execution_id, child_session_id) = spawned_ids(&spawned);
    let expected_tool_call_id = format!("tool_subagent_{agent_id}_toolu_bg_mirror_write");

    let request = wait_for_recorded_request(&recorded, Duration::from_secs(5)).await;
    assert_eq!(request.session_id, parent_session);
    assert_eq!(request.tool_call_id, expected_tool_call_id);
    assert_eq!(request.tool_name, "Write");
    let origin = parse_origin(request.origin.as_ref().expect("origin"));
    assert_origin_fields(
        &origin,
        &agent_id,
        &child_session_id,
        parent_session,
        "Background mirrored child",
        "toolu_bg_mirror_spawn",
    );

    let pending_snapshot = wait_for_snapshot(
        &services,
        parent_session,
        Duration::from_secs(5),
        |snapshot| !snapshot.pending_interactions.is_empty(),
    )
    .await;
    assert_eq!(pending_snapshot.pending_interactions.len(), 1);
    let subagents = pending_snapshot
        .subagents
        .as_ref()
        .expect("subagent projection");
    assert_eq!(subagents.running.len(), 1);
    assert_eq!(subagents.running[0].child_session_id, child_session_id);
    assert_eq!(
        subagents.running[0].status,
        RunningSubagentStatus::Waiting,
        "background child waiting for approval must project as Waiting"
    );

    let events = collector.all();
    let root_requested = events_of_type(
        &events,
        parent_session,
        SessionEventType::PermissionRequested,
    );
    assert_eq!(root_requested.len(), 1);
    assert_eq!(
        root_requested[0].payload["toolCallId"],
        json!(expected_tool_call_id)
    );
    assert_eq!(
        root_requested[0].payload["childSessionId"],
        json!(child_session_id)
    );
    assert_eq!(root_requested[0].payload["background"], json!(true));
    assert_eq!(
        root_requested[0].payload["origin"],
        serde_json::to_value(&origin).unwrap()
    );
    assert!(root_requested[0].payload.get("source").is_none());

    assert!(
        broker
            .resolve_permission(&request.request_id, PermissionBrokerResult::allow())
            .await
    );
    let stopped = collector
        .wait_for_event(
            parent_session,
            SessionEventType::SubagentStopped,
            Duration::from_secs(5),
        )
        .await;
    assert_eq!(stopped.payload["status"], json!("completed"));
    assert_eq!(
        stopped.payload["summary"],
        json!("background child wrote file")
    );
    assert_eq!(
        std::fs::read_to_string(&target).expect("allowed background Write must create file"),
        "background approved content"
    );

    let final_snapshot = wait_for_snapshot(
        &services,
        parent_session,
        Duration::from_secs(5),
        |snapshot| {
            snapshot.pending_interactions.is_empty()
                && snapshot
                    .subagents
                    .as_ref()
                    .is_some_and(|subagents| subagents.running.is_empty())
        },
    )
    .await;
    assert!(final_snapshot.pending_interactions.is_empty());
    assert_eq!(
        services
            .agent
            .subagent_registry()
            .pending_background_notifications(parent_session),
        1,
        "background completion notice must be queued for the parent"
    );
    assert!(services.agent.subagent_registry().is_empty());

    let events = collector.all();
    let root_resolved = events_of_type(
        &events,
        parent_session,
        SessionEventType::PermissionResolved,
    );
    assert_eq!(root_resolved.len(), 1);
    assert_eq!(
        root_resolved[0].payload["toolCallId"],
        json!(expected_tool_call_id)
    );
    assert_eq!(
        root_resolved[0].payload["childSessionId"],
        json!(child_session_id)
    );
    assert_eq!(root_resolved[0].payload["background"], json!(true));
    assert_eq!(root_resolved[0].payload["decision"], json!("allow"));
    let _ = parent_server.finish().await;
    let child_requests = child_server.finish().await;
    assert_eq!(child_requests.len(), 2);
}

// ---------------------------------------------------------------------------
// 7. Nested depth-2 grandchild approval routes to the root with deepest origin
// ---------------------------------------------------------------------------

#[tokio::test]
async fn nested_grandchild_approval_routes_to_root_with_deepest_origin() {
    let dir = tempfile::tempdir().expect("tempdir");
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let target = workspace.join("nested-write.txt");
    let target_text = path_text(&target);
    let root_session = "ses-root-mirror-nested";

    let (broker, recorded) = gated_broker();
    let server = MockServer::spawn(vec![
        agent_tool_use_reply("toolu_root_spawn", "Root child", "Spawn a child"),
        agent_tool_use_reply("toolu_child_spawn", "Grandchild", "Write the nested file"),
        tool_use_reply(
            "toolu_grandchild_write",
            "Write",
            json!({ "file_path": target_text, "content": "nested content" }),
            12,
            6,
        ),
        text_reply("grandchild wrote"),
        text_reply("child done"),
        text_reply("root done"),
    ])
    .await;
    let services = build_host(&dir, &server, broker.clone(), Some(5_000));
    let collector = EventCollector::new(&services);

    let agent = Arc::clone(&services.agent);
    let run = tokio::spawn(async move {
        agent
            .run_turn(
                AgentTurnRequest::new(workspace.clone(), root_session, "delegate nested")
                    .with_model(TEST_PROVIDER, TEST_MODEL)
                    .with_mode(CollaborationMode::Build),
            )
            .await
    });

    let root_spawned = collector
        .wait_for_event(
            root_session,
            SessionEventType::SubagentSpawned,
            Duration::from_secs(5),
        )
        .await;
    let (child_agent_id, _child_task, _child_exec, child_session_id) = spawned_ids(&root_spawned);
    let grandchild_spawned = collector
        .wait_for_event(
            &child_session_id,
            SessionEventType::SubagentSpawned,
            Duration::from_secs(5),
        )
        .await;
    let (grandchild_agent_id, _gc_task, _gc_exec, grandchild_session_id) =
        spawned_ids(&grandchild_spawned);
    let expected_tool_call_id =
        format!("tool_subagent_{grandchild_agent_id}_toolu_grandchild_write");

    let request = wait_for_recorded_request(&recorded, Duration::from_secs(5)).await;
    assert_eq!(
        request.session_id, root_session,
        "nested approval must route to the root session"
    );
    assert_eq!(request.tool_call_id, expected_tool_call_id);
    let origin = parse_origin(request.origin.as_ref().expect("origin"));
    assert_eq!(origin.kind, InteractionOriginKind::Subagent);
    assert_eq!(
        origin.agent_id, grandchild_agent_id,
        "origin must identify the deepest (real) requester, not the intermediate child"
    );
    assert_ne!(origin.agent_id, child_agent_id);
    assert_eq!(origin.agent_type, "general-purpose");
    assert_eq!(origin.child_session_id, grandchild_session_id);
    assert_eq!(
        origin.parent_session_id, child_session_id,
        "origin.parentSessionId is the direct parent (intermediate child session)"
    );
    assert_eq!(
        origin.parent_tool_call_id.as_deref(),
        Some("toolu_child_spawn")
    );
    assert_eq!(origin.description.as_deref(), Some("Grandchild"));
    assert!(origin
        .child_turn_id
        .as_deref()
        .is_some_and(|value| !value.is_empty()));
    assert!(origin
        .parent_turn_id
        .as_deref()
        .is_some_and(|value| !value.is_empty()));

    let pending_snapshot = wait_for_snapshot(
        &services,
        root_session,
        Duration::from_secs(5),
        |snapshot| !snapshot.pending_interactions.is_empty(),
    )
    .await;
    assert_eq!(pending_snapshot.pending_interactions.len(), 1);
    match &pending_snapshot.pending_interactions[0].payload {
        InteractionPayload::Permission(payload) => {
            assert_eq!(payload.tool_call_id, expected_tool_call_id);
            let pending_origin = payload.origin.as_ref().expect("pending origin");
            assert_eq!(pending_origin.agent_id, grandchild_agent_id);
            assert_eq!(pending_origin.child_session_id, grandchild_session_id);
            assert_eq!(pending_origin.parent_session_id, child_session_id);
        }
        other => panic!("expected permission pending interaction, got {other:?}"),
    }

    assert!(
        broker
            .resolve_permission(&request.request_id, PermissionBrokerResult::allow())
            .await
    );
    let result = run.await.expect("join").expect("root turn should succeed");
    assert_eq!(result.outcome.result_type, TurnResultType::Success);
    assert_eq!(result.outcome.response, "root done");
    assert_eq!(
        std::fs::read_to_string(&target).expect("allowed grandchild Write must create file"),
        "nested content"
    );
    let final_snapshot = wait_for_snapshot(
        &services,
        root_session,
        Duration::from_secs(5),
        |snapshot| {
            snapshot.pending_interactions.is_empty()
                && snapshot.subagents.as_ref().is_some_and(|subagents| {
                    subagents.running.is_empty() && subagents.ended_total == 1
                })
        },
    )
    .await;
    assert!(final_snapshot.pending_interactions.is_empty());
    assert!(services.agent.subagent_registry().is_empty());

    let events = collector.all();
    let root_requested =
        events_of_type(&events, root_session, SessionEventType::PermissionRequested);
    assert_eq!(root_requested.len(), 1);
    assert_eq!(
        root_requested[0].payload["toolCallId"],
        json!(expected_tool_call_id)
    );
    assert_eq!(
        root_requested[0].payload["origin"],
        serde_json::to_value(&origin).unwrap()
    );
    assert_eq!(
        events_of_type(&events, root_session, SessionEventType::SubagentStopped).len(),
        1
    );
    assert_eq!(
        events_of_type(
            &events,
            &child_session_id,
            SessionEventType::SubagentStopped
        )
        .len(),
        1
    );
    let requests = server.finish().await;
    assert_eq!(requests.len(), 6);
}
