//! End-to-end `SendMessage` delivery tests (SPEC §8.3).
//!
//! Covers real delivery into the running agent's model context (both
//! parent→child and model-driven child→parent), structured acks, dedup,
//! `subagent_message` projection, participant termination and fail-closed
//! rejection for unknown / cross-session / unauthorized / stopped targets.

mod common;

use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use common::mock_server::{
    anthropic_text_sse, anthropic_tool_use_sse, delayed_sse_response, sse_response,
    AnthropicToolUse, CapturedRequest, MockResponse, MockServer, SseChunk,
};
use common::{build_provider_client, ManualBrokerHarness, TEST_MODEL, TEST_PROVIDER};
use serde_json::{json, Value};
use witcode_agent::events::{SessionEvent, SessionEventType};
use witcode_agent::runtime::{ContextStore, ModelRetryPolicy};
use witcode_agent::turn::TurnResultType;
use witcode_host::agent::subagent_message::ParticipantState;
use witcode_host::{
    AgentProviderResolver, AgentRuntimeUpdate, AgentTurnRequest, HostOptions, HostServices,
    ProviderAdapter, StaticProviderResolver,
};
use witcode_provider::ApiType;
use witcode_tools::tool::handlers::SendMessageHandler;
use witcode_tools::tool::spec::ToolHandler;
use witcode_tools::{CoreErrorType, PermissionBroker, ToolContext, ToolError};
use witcode_v4::rows::ConversationRow;

fn fast_retry() -> ModelRetryPolicy {
    ModelRetryPolicy {
        max_attempts: 1,
        initial_delay_ms: 0,
        max_delay_ms: 0,
    }
}

fn build_host(
    dir: &tempfile::TempDir,
    server: &MockServer,
    broker: Arc<dyn PermissionBroker>,
) -> Arc<HostServices> {
    let client = build_provider_client(
        ApiType::AnthropicMessages,
        &server.base_url,
        TEST_MODEL,
        "ses-send-message-provider",
    );
    let resolver: Arc<dyn AgentProviderResolver> = Arc::new(StaticProviderResolver::new(
        Arc::new(ProviderAdapter::new(client)),
        TEST_PROVIDER,
        TEST_MODEL,
    ));
    let options = HostOptions::new(common::foreground_subagent_test_paths(dir.path()))
        .with_provider_resolver(resolver)
        .with_approval_broker(broker)
        .with_permission_timeout_ms(Some(5_000))
        .with_model_retry(fast_retry());
    Arc::new(HostServices::with_options(options).expect("host services should start"))
}

fn text_reply(text: &str) -> MockResponse {
    sse_response(anthropic_text_sse(&[text], 10, 5))
}

fn slow_text_reply(text: &str) -> MockResponse {
    let chunks = anthropic_text_sse(&[text], 10, 5);
    let mut sse_chunks = Vec::new();
    for (index, chunk) in chunks.into_iter().enumerate() {
        if index < 3 {
            sse_chunks.push(SseChunk::now(chunk));
        } else {
            sse_chunks.push(SseChunk::delayed(chunk, 300));
        }
    }
    delayed_sse_response(sse_chunks)
}

/// SSE tool-use response whose text delta flushes immediately while the rest
/// of the stream is delayed, leaving a deterministic window to send a message
/// while the receiver is still mid-stream.
fn slow_tool_use_reply(prefix_text: &str, tool: AnthropicToolUse) -> MockResponse {
    let chunks = anthropic_tool_use_sse(&[prefix_text], &[tool], 20, 8);
    let mut sse_chunks = Vec::new();
    for (index, chunk) in chunks.into_iter().enumerate() {
        if index <= 2 {
            sse_chunks.push(SseChunk::now(chunk));
        } else {
            sse_chunks.push(SseChunk::delayed(chunk, 250));
        }
    }
    delayed_sse_response(sse_chunks)
}

fn agent_tool_use(
    tool_call_id: &str,
    description: &str,
    prompt: &str,
    subagent_type: Option<&str>,
) -> AnthropicToolUse {
    let mut input = json!({
        "description": description,
        "prompt": prompt,
    });
    if let Some(subagent_type) = subagent_type {
        input["subagent_type"] = json!(subagent_type);
    }
    AnthropicToolUse::new(tool_call_id, "Agent", input)
}

fn agent_tool_use_reply(tool_call_id: &str, description: &str, prompt: &str) -> MockResponse {
    sse_response(anthropic_tool_use_sse(
        &["Delegating."],
        &[agent_tool_use(tool_call_id, description, prompt, None)],
        20,
        8,
    ))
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
                "timed out waiting for {:?} on session {}",
                event_type,
                session_id
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    async fn wait_until(
        &self,
        timeout: Duration,
        mut predicate: impl FnMut(&[SessionEvent]) -> bool,
    ) -> Vec<SessionEvent> {
        let deadline = Instant::now() + timeout;
        loop {
            let events = self.all();
            if predicate(&events) {
                return events;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for event condition ({} events observed)",
                events.len()
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }
}

async fn wait_for_stream_delta(
    collector: &EventCollector,
    session_id: &str,
    delta: &str,
    timeout: Duration,
) {
    collector
        .wait_until(timeout, |events| {
            events.iter().any(|event| {
                event.session_id == session_id
                    && event.event_type == SessionEventType::ModelStreaming
                    && event.payload.get("delta").and_then(Value::as_str) == Some(delta)
            })
        })
        .await;
}

fn parent_send_context(workspace: &Path, parent_session: &str) -> ToolContext {
    let mut context = ToolContext::new(workspace, workspace, parent_session);
    context.turn_id = Some("turn-parent-send".to_string());
    context.trace_id = "trace-parent-send".to_string();
    context
}

#[tokio::test]
async fn send_message_to_running_child_is_delivered_to_next_model_call_and_projected() {
    let dir = tempfile::tempdir().expect("tempdir");
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    std::fs::write(workspace.join("note.txt"), "child read note\n").unwrap();
    let note_path = workspace.join("note.txt").to_string_lossy().to_string();
    let parent_session = "ses-parent-send";

    let broker = ManualBrokerHarness::allow_all();
    let server = MockServer::spawn(vec![
        agent_tool_use_reply("toolu_agent_msg", "Messaged child", "work while receiving"),
        slow_tool_use_reply(
            "working",
            AnthropicToolUse::new(
                "toolu_child_read",
                "Read",
                json!({ "file_path": note_path }),
            ),
        ),
        text_reply("child-received-message"),
        slow_text_reply("parent-final"),
    ])
    .await;
    let services = build_host(&dir, &server, broker.broker_trait());
    let collector = EventCollector::new(&services);

    let agent = Arc::clone(&services.agent);
    let workspace_for_task = workspace.clone();
    let parent_session_owned = parent_session.to_string();
    let parent_turn = tokio::spawn(async move {
        agent
            .run_turn(
                AgentTurnRequest::new(workspace_for_task, parent_session_owned, "delegate")
                    .with_model(TEST_PROVIDER, TEST_MODEL),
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
    let agent_id = spawned.payload["agentId"]
        .as_str()
        .expect("agentId")
        .to_string();
    let child_session_id = spawned.payload["childSessionId"]
        .as_str()
        .expect("childSessionId")
        .to_string();
    assert!(agent_id.starts_with("agent_"));
    assert!(child_session_id.starts_with("subagent_"));

    // Wait until the child is actively streaming its first (tool-calling)
    // response, then deliver a message from the parent through the real
    // `SendMessage` tool handler.
    wait_for_stream_delta(
        &collector,
        &child_session_id,
        "working",
        Duration::from_secs(5),
    )
    .await;

    let port = services
        .agent
        .subagent_port()
        .expect("subagent port attached")
        .clone();
    let mut context = parent_send_context(&workspace, parent_session);
    context.ports.subagent = Some(port.clone());

    let output = SendMessageHandler
        .handle(
            json!({
                "to": agent_id,
                "summary": "steer the child",
                "message": "URGENT-CHILD-MESSAGE-42",
            }),
            &context,
        )
        .await
        .expect("send to running child should be accepted");
    assert_eq!(output["status"], json!("success"));
    assert_eq!(output["delivery"], json!("queued"));
    assert_eq!(output["deliveryPoint"], json!("after_tool_batch"));
    assert_eq!(output["agentId"], json!(agent_id));
    assert_eq!(output["fromAgentId"], json!(parent_session));
    assert_eq!(output["seq"], json!(0));
    let message_id = output["messageId"].as_str().expect("messageId").to_string();
    assert!(message_id.starts_with("msg_"));
    assert_eq!(output["ack"]["status"], json!("queued"));
    assert_eq!(output["ack"]["seq"], json!(0));
    assert_eq!(output["ack"]["message_id"], json!(message_id));

    // Repeating the same tool call (same stable message id) is rejected as a
    // duplicate and does not enqueue a second copy.
    let duplicate = SendMessageHandler
        .handle(
            json!({
                "to": agent_id,
                "summary": "steer the child",
                "message": "URGENT-CHILD-MESSAGE-42",
            }),
            &context,
        )
        .await
        .expect_err("duplicate send must fail closed");
    match duplicate {
        ToolError::Core(error) => {
            assert_eq!(error.error_type, CoreErrorType::ConfigurationError);
            assert_eq!(error.code.as_deref(), Some("duplicate"));
        }
        other => panic!("expected core error, got {other:?}"),
    }

    // Wait for the parent's final (slow) response to start streaming. The
    // parent turn is still active while the child is already settled, so a
    // late send to the terminated child must fail with `agent_stopped`.
    wait_for_stream_delta(
        &collector,
        parent_session,
        "parent-final",
        Duration::from_secs(5),
    )
    .await;
    let late = port
        .send_message(
            &agent_id,
            "late message after settlement",
            Some("late"),
            &context,
        )
        .await
        .expect_err("late send to terminated child must fail closed");
    assert_eq!(late.error_type, CoreErrorType::ConfigurationError);
    assert_eq!(late.code.as_deref(), Some("agent_stopped"));

    let result = parent_turn
        .await
        .expect("parent task should not panic")
        .expect("parent turn should succeed");
    assert_eq!(result.outcome.result_type, TurnResultType::Success);
    assert_eq!(result.outcome.response, "parent-final");

    let requests = server.finish().await;
    assert_eq!(
        requests.len(),
        4,
        "parent → child(tool) → child(message) → parent"
    );
    let child_second_request = requests[2].body.to_string();
    assert!(
        child_second_request.contains("URGENT-CHILD-MESSAGE-42"),
        "child's next model call must contain the delivered message: {child_second_request}"
    );
    assert!(
        child_second_request
            .contains("Another WitCode session sent a message while you were working"),
        "delivered message should use the incoming-message framing: {child_second_request}"
    );
    assert!(
        child_second_request.contains(&format!("From agent `{parent_session}`")),
        "delivered message should identify the sender: {child_second_request}"
    );
    assert_eq!(
        child_second_request
            .matches("URGENT-CHILD-MESSAGE-42")
            .count(),
        1,
        "duplicate was rejected so the message appears exactly once"
    );
    let parent_tool_results = tool_result_texts(&requests, 3);
    assert_eq!(parent_tool_results.len(), 1);
    assert!(
        parent_tool_results[0].contains("child-received-message"),
        "unexpected parent tool result: {}",
        parent_tool_results[0]
    );

    // Visible `subagent_message` event and V4 projection summary.
    let events = collector.all();
    let message_events = events_of_type(&events, parent_session, SessionEventType::SubagentMessage);
    assert_eq!(
        message_events.len(),
        1,
        "exactly one accepted message event"
    );
    let payload = &message_events[0].payload;
    assert_eq!(payload["messageId"], json!(message_id));
    assert_eq!(payload["agentId"], json!(agent_id));
    assert_eq!(payload["fromAgentId"], json!(parent_session));
    assert_eq!(payload["toAgentId"], json!(agent_id));
    assert_eq!(payload["summaryText"], json!("steer the child"));
    assert_eq!(payload["text"], json!("URGENT-CHILD-MESSAGE-42"));
    assert_eq!(payload["status"], json!("queued"));
    let snapshot = services
        .v4_runtime
        .snapshot(parent_session)
        .await
        .expect("parent snapshot");
    let subagent_row = snapshot
        .rows
        .window
        .iter()
        .find_map(|row| match row {
            ConversationRow::Subagent(subagent) => Some(subagent),
            _ => None,
        })
        .expect("subagent row in parent projection");
    assert!(
        subagent_row.summary_text.contains("steer the child"),
        "subagent row summary should show the message: {}",
        subagent_row.summary_text
    );
    let child_history = services
        .agent
        .store()
        .load_messages(&child_session_id)
        .await
        .expect("child history loads");
    assert!(
        child_history
            .iter()
            .any(|message| message.text().contains("URGENT-CHILD-MESSAGE-42")),
        "delivered message should be persisted in the child transcript"
    );

    // Participant lifecycle: child settled as Finished, inbox drained, parent
    // inactive after turn end.
    let broker_snapshot = services.agent.subagent_registry().messages().snapshot();
    let child_participant = broker_snapshot
        .participants
        .iter()
        .find(|participant| participant.address.agent_id == agent_id)
        .expect("child participant registered");
    assert_eq!(child_participant.state, ParticipantState::Finished);
    assert!(!child_participant.has_active_turn);
    assert_eq!(
        services
            .agent
            .subagent_registry()
            .messages()
            .inbox_len(&agent_id),
        0
    );
    let parent_participant = broker_snapshot
        .participants
        .iter()
        .find(|participant| participant.address.agent_id == parent_session)
        .expect("parent participant registered");
    assert_eq!(parent_participant.state, ParticipantState::Running);
    assert!(!parent_participant.has_active_turn);
    assert!(services.agent.subagent_registry().is_empty());
}

#[tokio::test]
async fn child_send_message_tool_reaches_parent_next_model_call() {
    let dir = tempfile::tempdir().expect("tempdir");
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let parent_session = "ses-parent-child-to-parent";

    let broker = ManualBrokerHarness::allow_all();
    let server = MockServer::spawn(vec![
        agent_tool_use_reply("toolu_agent_child_msg", "Child replies", "reply to parent"),
        sse_response(anthropic_tool_use_sse(
            &["sending"],
            &[AnthropicToolUse::new(
                "toolu_child_send_parent",
                "SendMessage",
                json!({
                    "to": parent_session,
                    "summary": "child status",
                    "message": "CHILD-TO-PARENT-MSG-77",
                }),
            )],
            20,
            8,
        )),
        text_reply("child-done"),
        text_reply("parent-saw-child-message"),
    ])
    .await;
    let services = build_host(&dir, &server, broker.broker_trait());
    let collector = EventCollector::new(&services);

    let result = services
        .agent
        .run_turn(
            AgentTurnRequest::new(workspace.clone(), parent_session, "delegate reply")
                .with_model(TEST_PROVIDER, TEST_MODEL),
        )
        .await
        .expect("parent turn should succeed");
    assert_eq!(result.outcome.result_type, TurnResultType::Success);
    assert_eq!(result.outcome.response, "parent-saw-child-message");
    assert!(
        broker.requests().is_empty(),
        "SendMessage must not prompt for approval or widen permissions: {:?}",
        broker.requests()
    );

    let requests = server.finish().await;
    assert_eq!(requests.len(), 4);
    let child_tool_results = tool_result_texts(&requests, 2);
    assert_eq!(child_tool_results.len(), 1);
    assert!(
        child_tool_results[0].contains("was queued for local agent"),
        "SendMessage tool result should report the queued ack: {}",
        child_tool_results[0]
    );
    let parent_second_request = requests[3].body.to_string();
    assert!(
        parent_second_request.contains("CHILD-TO-PARENT-MSG-77"),
        "parent's next model call must contain the child's message: {parent_second_request}"
    );
    assert!(
        parent_second_request
            .contains("Another WitCode session sent a message while you were working"),
        "child message should use incoming-message framing: {parent_second_request}"
    );
    let spawned = collector
        .all()
        .into_iter()
        .find(|event| event.event_type == SessionEventType::SubagentSpawned)
        .expect("subagent_spawned event");
    let child_agent_id = spawned.payload["agentId"]
        .as_str()
        .expect("agentId")
        .to_string();
    assert!(
        parent_second_request.contains(&format!("From agent `{child_agent_id}`")),
        "parent should see the sending child agent id: {parent_second_request}"
    );
    assert_eq!(
        parent_second_request
            .matches("CHILD-TO-PARENT-MSG-77")
            .count(),
        1
    );

    let events = collector.all();
    let message_events = events_of_type(&events, parent_session, SessionEventType::SubagentMessage);
    assert_eq!(message_events.len(), 1);
    assert_eq!(message_events[0].payload["agentId"], json!(child_agent_id));
    assert_eq!(
        message_events[0].payload["toAgentId"],
        json!(parent_session)
    );
    assert_eq!(
        message_events[0].payload["summaryText"],
        json!("child status")
    );
    let snapshot = services
        .v4_runtime
        .snapshot(parent_session)
        .await
        .expect("parent snapshot");
    let subagent_row = snapshot
        .rows
        .window
        .iter()
        .find_map(|row| match row {
            ConversationRow::Subagent(subagent) => Some(subagent),
            _ => None,
        })
        .expect("subagent row");
    assert!(subagent_row.summary_text.contains("child status"));

    let broker_snapshot = services.agent.subagent_registry().messages().snapshot();
    let child_participant = broker_snapshot
        .participants
        .iter()
        .find(|participant| participant.address.agent_id == child_agent_id)
        .expect("child participant");
    assert_eq!(child_participant.state, ParticipantState::Finished);
    let root_participant = broker_snapshot
        .participants
        .iter()
        .find(|participant| participant.address.agent_id == parent_session)
        .expect("root participant");
    assert_eq!(root_participant.state, ParticipantState::Running);
    assert!(!root_participant.has_active_turn);
}

#[tokio::test]
async fn send_message_rejects_unknown_cross_session_unauthorized_and_invalid_targets() {
    let dir = tempfile::tempdir().expect("tempdir");
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    std::fs::write(workspace.join("note.txt"), "note\n").unwrap();
    let note_path = workspace.join("note.txt").to_string_lossy().to_string();
    let parent_session = "ses-parent-rejections";
    let other_session = "ses-other-rejections";

    let broker = ManualBrokerHarness::allow_all();
    let server = MockServer::spawn(vec![
        // First turn: session B completes and keeps its participant identity
        // registered (inactive) for the cross-session check below.
        text_reply("session-b-done"),
        agent_tool_use_reply("toolu_agent_rejections", "Rejection child", "stay alive"),
        slow_tool_use_reply(
            "working",
            AnthropicToolUse::new(
                "toolu_child_rejections_read",
                "Read",
                json!({ "file_path": note_path }),
            ),
        ),
        text_reply("child-rejections-done"),
        text_reply("parent-rejections-done"),
    ])
    .await;
    let services = build_host(&dir, &server, broker.broker_trait());
    let collector = EventCollector::new(&services);

    let other_result = services
        .agent
        .run_turn(
            AgentTurnRequest::new(workspace.clone(), other_session, "other session")
                .with_model(TEST_PROVIDER, TEST_MODEL),
        )
        .await
        .expect("other session turn should succeed");
    assert_eq!(other_result.outcome.result_type, TurnResultType::Success);

    let agent = Arc::clone(&services.agent);
    let workspace_for_task = workspace.clone();
    let parent_session_owned = parent_session.to_string();
    let parent_turn = tokio::spawn(async move {
        agent
            .run_turn(
                AgentTurnRequest::new(workspace_for_task, parent_session_owned, "delegate")
                    .with_model(TEST_PROVIDER, TEST_MODEL),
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
    let agent_id = spawned.payload["agentId"]
        .as_str()
        .expect("agentId")
        .to_string();
    let child_session_id = spawned.payload["childSessionId"]
        .as_str()
        .expect("childSessionId")
        .to_string();
    wait_for_stream_delta(
        &collector,
        &child_session_id,
        "working",
        Duration::from_secs(5),
    )
    .await;

    let port = services
        .agent
        .subagent_port()
        .expect("subagent port attached")
        .clone();
    let mut parent_context = parent_send_context(&workspace, parent_session);
    parent_context.ports.subagent = Some(port.clone());
    let mut other_context = ToolContext::new(workspace.clone(), workspace.clone(), other_session);
    other_context.ports.subagent = Some(port.clone());
    let unknown_context = ToolContext::new(workspace.clone(), workspace.clone(), "ses-unknown");

    // Unknown target -> unknown_recipient.
    let unknown_target = port
        .send_message("agent_missing", "hello", None, &parent_context)
        .await
        .expect_err("unknown target must fail closed");
    assert_eq!(unknown_target.error_type, CoreErrorType::ConfigurationError);
    assert_eq!(unknown_target.code.as_deref(), Some("unknown_recipient"));
    assert_eq!(
        unknown_target
            .context
            .as_ref()
            .and_then(|value| value["reason"].as_str()),
        Some("unknown_recipient")
    );

    // Another session targeting this child -> cross_session.
    let cross_session = port
        .send_message(&agent_id, "cross session", None, &other_context)
        .await
        .expect_err("cross-session delivery must fail closed");
    assert_eq!(cross_session.code.as_deref(), Some("cross_session"));

    // Never-registered sender session -> not_allowed.
    let unauthorized = port
        .send_message(&agent_id, "intruder", None, &unknown_context)
        .await
        .expect_err("unauthorized sender must fail closed");
    assert_eq!(unauthorized.code.as_deref(), Some("not_allowed"));

    // Invalid/blank message -> invalid_envelope before queueing.
    let invalid = port
        .send_message(&agent_id, "   ", None, &parent_context)
        .await
        .expect_err("blank message must fail closed");
    assert_eq!(invalid.code.as_deref(), Some("invalid_envelope"));

    // Also through the tool handler (keeps the real handler error mapping).
    let handler_cross = SendMessageHandler
        .handle(
            json!({ "to": agent_id, "message": "handler cross session" }),
            &other_context,
        )
        .await
        .expect_err("tool handler cross-session must fail closed");
    match handler_cross {
        ToolError::Core(error) => assert_eq!(error.code.as_deref(), Some("cross_session")),
        other => panic!("expected core error, got {other:?}"),
    }

    let result = parent_turn
        .await
        .expect("parent task should not panic")
        .expect("parent turn should succeed");
    assert_eq!(result.outcome.result_type, TurnResultType::Success);
    assert_eq!(result.outcome.response, "parent-rejections-done");
    let requests = server.finish().await;
    assert_eq!(requests.len(), 5);
    let child_second_request = requests[3].body.to_string();
    assert!(
        !child_second_request.contains("cross session")
            && !child_second_request.contains("intruder")
            && !child_second_request.contains("hello"),
        "rejected messages must never reach the child model: {child_second_request}"
    );

    let events = collector.all();
    assert!(
        events_of_type(&events, parent_session, SessionEventType::SubagentMessage).is_empty(),
        "rejected sends must not emit subagent_message events"
    );
    let snapshot = services.agent.subagent_registry().messages().snapshot();
    let child_participant = snapshot
        .participants
        .iter()
        .find(|participant| participant.address.agent_id == agent_id)
        .expect("child participant");
    assert_eq!(child_participant.state, ParticipantState::Finished);
    assert_eq!(
        services
            .agent
            .subagent_registry()
            .messages()
            .inbox_len(&agent_id),
        0
    );
    assert!(services.agent.subagent_registry().is_empty());
}

#[tokio::test]
async fn stopped_subagent_participant_is_marked_killed() {
    let dir = tempfile::tempdir().expect("tempdir");
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let parent_session = "ses-parent-stopped-message";

    let broker = ManualBrokerHarness::allow_all();
    let server = MockServer::spawn(vec![
        agent_tool_use_reply("toolu_agent_stop_msg", "Stopped child", "work slowly"),
        slow_text_reply("working"),
        text_reply("parent-after-stop"),
    ])
    .await;
    let services = build_host(&dir, &server, broker.broker_trait());
    let collector = EventCollector::new(&services);

    let agent = Arc::clone(&services.agent);
    let workspace_for_task = workspace.clone();
    let parent_session_owned = parent_session.to_string();
    let parent_turn = tokio::spawn(async move {
        agent
            .run_turn(
                AgentTurnRequest::new(workspace_for_task, parent_session_owned, "delegate slow")
                    .with_model(TEST_PROVIDER, TEST_MODEL),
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
    let agent_id = spawned.payload["agentId"]
        .as_str()
        .expect("agentId")
        .to_string();
    let task_id = spawned.payload["taskId"]
        .as_str()
        .expect("taskId")
        .to_string();
    let execution_id = spawned.payload["executionId"]
        .as_str()
        .expect("executionId")
        .to_string();
    let child_session_id = spawned.payload["childSessionId"]
        .as_str()
        .expect("childSessionId")
        .to_string();
    wait_for_stream_delta(
        &collector,
        &child_session_id,
        "working",
        Duration::from_secs(5),
    )
    .await;

    let port = services
        .agent
        .subagent_port()
        .expect("subagent port attached")
        .clone();
    let mut context = parent_send_context(&workspace, parent_session);
    context.ports.subagent = Some(port.clone());
    let output = SendMessageHandler
        .handle(
            json!({
                "to": agent_id,
                "summary": "before stop",
                "message": "NEVER-DELIVERED-AFTER-STOP",
            }),
            &context,
        )
        .await
        .expect("send while child running should queue");
    assert_eq!(output["delivery"], json!("queued"));
    let queued_message_id = output["messageId"].as_str().expect("messageId").to_string();

    assert!(
        services.agent.stop_subagent(&task_id, &execution_id).await,
        "stop_subagent should find the running child"
    );
    let result = parent_turn
        .await
        .expect("parent task should not panic")
        .expect("parent turn should succeed after stop");
    assert_eq!(result.outcome.result_type, TurnResultType::Success);
    assert_eq!(result.outcome.response, "parent-after-stop");

    let requests = server.finish().await;
    assert_eq!(
        requests.len(),
        3,
        "stopped child makes no second model call"
    );
    assert!(
        !requests[2]
            .body
            .to_string()
            .contains("NEVER-DELIVERED-AFTER-STOP"),
        "message queued for a stopped child must not leak into the parent"
    );

    let snapshot = services.agent.subagent_registry().messages().snapshot();
    let child_participant = snapshot
        .participants
        .iter()
        .find(|participant| participant.address.agent_id == agent_id)
        .expect("child participant");
    assert_eq!(child_participant.state, ParticipantState::Killed);
    assert!(!child_participant.has_active_turn);
    assert_eq!(
        services
            .agent
            .subagent_registry()
            .messages()
            .inbox_len(&agent_id),
        0,
        "termination must drain undelivered messages out of the inbox"
    );
    let dead_letter = services
        .agent
        .subagent_registry()
        .messages()
        .dead_letters()
        .into_iter()
        .find(|dead| dead.message_id == queued_message_id)
        .expect("undelivered message moved to dead letters");
    assert_eq!(
        dead_letter.reason,
        witcode_host::agent::subagent_message::RejectReason::AgentStopped
    );
    assert!(services.agent.subagent_registry().is_empty());
}
