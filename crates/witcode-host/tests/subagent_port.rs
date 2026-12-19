//! Production `SubagentPort` (`HostSubagentPort` + `SubagentRegistry`) tests.
//!
//! Coverage:
//! 1. Foreground end-to-end subagent launch, V4 projection, parent link,
//!    event order and no leftover Running projection.
//! 2. Parent ∩ child tool scope blocking with `tool_not_found` before approval.
//! 3. Registry depth/concurrency limits (20 → 21 rejected) and port mapping.
//! 4. Child failure returns a tool error and settles `failed`.
//! 5. `stop_subagent`, `cancel_subagents_for_session` and dropped parent
//!    futures settle exactly one `subagent_stopped`.
//! 6. Child approvals route/mirror to the root session (never auto-allowed);
//!    approval gate forwards `RuntimeScope::Subagent`.
//! 7. Fail-closed configuration: `send_message`, unknown and disabled
//!    subagent types. Background launch coverage lives in
//!    `subagent_background.rs`.
//! 8. `subagent_spawned` → `subagent_stopped` ordering and no Running ghost
//!    (asserted across the dedicated tests).

mod common;

use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use common::mock_server::{
    anthropic_text_sse, anthropic_tool_use_sse, delayed_sse_response, json_response, sse_response,
    AnthropicToolUse, CapturedRequest, MockResponse, MockServer, SseChunk,
};
use common::{
    build_provider_client, BrokerDecision, ManualBrokerHarness, TEST_MODEL, TEST_PROVIDER,
};
use serde_json::{json, Value};
use witcode_agent::events::{SessionEvent, SessionEventType};
use witcode_agent::permission::{ApprovalGate, PermissionCapability, PermissionRequest};
use witcode_agent::runtime::ModelRetryPolicy;
use witcode_agent::turn::TurnResultType;
use witcode_agent::types::CollaborationMode;
use witcode_assets::{AgentSetEnabledParams, SubagentsListParams};
use witcode_host::{
    AgentProviderResolver, AgentRuntimeUpdate, AgentTurnRequest, HostOptions, HostServices,
    ProviderAdapter, StaticProviderResolver, SubagentRegistry, SubagentRegistryError,
    SubagentReservation, ToolScope, ToolsBackend,
};
use witcode_provider::ApiType;
use witcode_tools::{
    CancelToken, CoreErrorType, DenyPriority, PermissionBroker, RiskLevel, RuntimeScope,
    SideEffectScope, SubagentLaunchRequest, ToolContext, ToolError, ToolHandler, ToolMetadata,
    ToolPermissionSpec, ToolRegistry, ToolRuntimePermissionCapability, ToolSpec,
};
use witcode_v4::rows::{ConversationRow, SubagentStatus};
use witcode_v4::snapshot::EndedSubagentStatus;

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
) -> Arc<HostServices> {
    let client = build_provider_client(
        ApiType::AnthropicMessages,
        &server.base_url,
        TEST_MODEL,
        "ses-subagent-provider",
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

fn agent_tool_use(
    tool_call_id: &str,
    description: &str,
    prompt: &str,
    subagent_type: Option<&str>,
    run_in_background: Option<bool>,
) -> AnthropicToolUse {
    let mut input = json!({
        "description": description,
        "prompt": prompt,
    });
    if let Some(subagent_type) = subagent_type {
        input["subagent_type"] = json!(subagent_type);
    }
    if let Some(run_in_background) = run_in_background {
        input["run_in_background"] = json!(run_in_background);
    }
    AnthropicToolUse::new(tool_call_id, "Agent", input)
}

fn agent_tool_use_reply(tool_call_id: &str, description: &str, prompt: &str) -> MockResponse {
    sse_response(anthropic_tool_use_sse(
        &["Delegating to a subagent."],
        &[agent_tool_use(
            tool_call_id,
            description,
            prompt,
            None,
            None,
        )],
        20,
        8,
    ))
}

/// SSE response whose first chunks (through the text delta) flush immediately
/// and whose remaining chunks are delayed, keeping the provider stream open so
/// tests can observe/cancel a running child.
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

async fn wait_for_child_stream_delta(
    collector: &EventCollector,
    child_session_id: &str,
    timeout: Duration,
) {
    collector
        .wait_until(timeout, |events| {
            events.iter().any(|event| {
                event.session_id == child_session_id
                    && event.event_type == SessionEventType::ModelStreaming
                    && event.payload.get("delta").and_then(Value::as_str) == Some("working")
            })
        })
        .await;
}

async fn wait_until_registry_empty(services: &HostServices, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    loop {
        if services.agent.subagent_registry().is_empty() {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "subagent registry did not drain (len={})",
            services.agent.subagent_registry().len()
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

fn reservation(
    id: &str,
    parent_session_id: &str,
    child_session_id: &str,
    tools: Option<Vec<String>>,
) -> SubagentReservation {
    SubagentReservation {
        agent_id: format!("agent_{id}"),
        task_id: format!("agent_{id}"),
        execution_id: format!("exec_{id}"),
        parent_session_id: parent_session_id.to_string(),
        child_session_id: child_session_id.to_string(),
        agent_type: "general-purpose".to_string(),
        description: "reserved test subagent".to_string(),
        tools,
        disallowed_tools: Vec::new(),
        cancel: CancelToken::new(),
    }
}

// ---------------------------------------------------------------------------
// ① Foreground end-to-end
// ---------------------------------------------------------------------------

#[tokio::test]
async fn foreground_subagent_runs_real_child_session_emits_ordered_events_and_projects() {
    let dir = tempfile::tempdir().expect("tempdir");
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let workspace_text = path_text(&workspace);
    let parent_session = "ses-parent-e2e";

    let broker = ManualBrokerHarness::allow_all();
    let server = MockServer::spawn(vec![
        sse_response(anthropic_tool_use_sse(
            &["Delegating."],
            &[agent_tool_use(
                "toolu_agent_1",
                "Compute child report",
                "Reply with child-report-42",
                Some("General-Purpose"),
                None,
            )],
            20,
            8,
        )),
        sse_response(anthropic_text_sse(&["child-report-42"], 11, 7)),
        text_reply("Parent got the child report."),
    ])
    .await;
    let services = build_host(&dir, &server, broker.broker_trait());
    let collector = EventCollector::new(&services);

    let result = services
        .agent
        .run_turn(
            AgentTurnRequest::new(workspace.clone(), parent_session, "delegate this")
                .with_model(TEST_PROVIDER, TEST_MODEL)
                .with_mode(CollaborationMode::Build),
        )
        .await
        .expect("parent turn should succeed");

    assert_eq!(result.outcome.result_type, TurnResultType::Success);
    assert_eq!(result.outcome.response, "Parent got the child report.");
    assert_eq!(result.outcome.steps, 2);
    assert_eq!(result.outcome.tool_call_count, 1);
    assert!(services.agent.has_subagent_port());
    assert!(services.agent.subagent_port().is_some());
    assert!(broker.requests().is_empty(), "no approval expected");

    let requests = server.finish().await;
    assert_eq!(requests.len(), 3, "parent → child → parent provider calls");
    assert!(
        requests[1]
            .body
            .to_string()
            .contains("Reply with child-report-42"),
        "child provider request must carry the prompt"
    );
    let parent_tool_results = tool_result_texts(&requests, 2);
    assert_eq!(parent_tool_results.len(), 1);
    let parent_tool_result = &parent_tool_results[0];
    assert!(
        parent_tool_result.contains("Subagent hand-back"),
        "unexpected Agent tool result: {parent_tool_result}"
    );
    assert!(parent_tool_result.contains("child-report-42"));
    assert!(parent_tool_result.contains("agentId: agent_"));
    assert!(
        parent_tool_result.contains("subagent_tokens: 18"),
        "expected child usage tokens in result: {parent_tool_result}"
    );

    // ---- Listener events: subagent_spawned → … → subagent_stopped ----
    let events = collector.all();
    let spawned: Vec<SessionEvent> = events
        .iter()
        .filter(|event| event.event_type == SessionEventType::SubagentSpawned)
        .cloned()
        .collect();
    let stopped: Vec<SessionEvent> = events
        .iter()
        .filter(|event| event.event_type == SessionEventType::SubagentStopped)
        .cloned()
        .collect();
    assert_eq!(spawned.len(), 1);
    assert_eq!(stopped.len(), 1);
    let spawned_index = events
        .iter()
        .position(|event| event.event_type == SessionEventType::SubagentSpawned)
        .unwrap();
    let stopped_index = events
        .iter()
        .position(|event| event.event_type == SessionEventType::SubagentStopped)
        .unwrap();
    assert!(
        spawned_index < stopped_index,
        "subagent_spawned must precede subagent_stopped"
    );
    let spawned = &spawned[0];
    let stopped = &stopped[0];
    assert_eq!(spawned.session_id, parent_session);
    assert_eq!(stopped.session_id, parent_session);
    let agent_id = spawned.payload["agentId"].as_str().expect("agentId");
    assert!(agent_id.starts_with("agent_"));
    assert_eq!(spawned.payload["taskId"].as_str(), Some(agent_id));
    let execution_id = spawned.payload["executionId"]
        .as_str()
        .expect("executionId");
    assert!(execution_id.starts_with("exec_"));
    let child_session_id = spawned.payload["childSessionId"]
        .as_str()
        .expect("childSessionId");
    assert!(child_session_id.starts_with("subagent_"));
    assert_eq!(
        spawned.payload["parentToolCallId"].as_str(),
        Some("toolu_agent_1")
    );
    assert_eq!(
        spawned.payload["parentSessionId"].as_str(),
        Some(parent_session)
    );
    assert_eq!(
        spawned.payload["description"].as_str(),
        Some("Compute child report")
    );
    assert_eq!(
        spawned.payload["agentType"].as_str(),
        Some("general-purpose")
    );
    assert_eq!(spawned.payload["background"].as_bool(), Some(false));
    assert_eq!(spawned.payload["depth"].as_u64(), Some(1));
    assert!(
        spawned.payload["generation"]
            .as_u64()
            .is_some_and(|generation| generation > 0),
        "subagent_spawned must expose a real positive generation: {}",
        spawned.payload
    );
    assert_eq!(stopped.payload["agentId"].as_str(), Some(agent_id));
    assert_eq!(stopped.payload["taskId"].as_str(), Some(agent_id));
    assert_eq!(stopped.payload["executionId"].as_str(), Some(execution_id));
    assert_eq!(
        stopped.payload["childSessionId"].as_str(),
        Some(child_session_id)
    );
    assert_eq!(stopped.payload["status"].as_str(), Some("completed"));
    assert_eq!(stopped.payload["summary"].as_str(), Some("child-report-42"));
    assert_eq!(
        stopped.payload["parentToolCallId"].as_str(),
        Some("toolu_agent_1")
    );

    // ---- V4 projection: ended Success, no Running ghost ----
    let snapshot = services
        .v4_runtime
        .snapshot(parent_session)
        .await
        .expect("parent V4 snapshot");
    let subagents = snapshot
        .subagents
        .as_ref()
        .expect("parent must have subagent projection state");
    assert!(
        subagents.running.is_empty(),
        "no Running subagent may remain: {:?}",
        subagents.running
    );
    assert_eq!(subagents.ended_total, 1);
    let ended = subagents.ended.as_ref().expect("ended subagents");
    assert_eq!(ended.len(), 1);
    assert_eq!(ended[0].status, EndedSubagentStatus::Success);
    assert_eq!(ended[0].summary.as_deref(), Some("child-report-42"));
    assert_eq!(ended[0].child_session_id, child_session_id);
    assert_eq!(ended[0].tool_call_id.as_deref(), Some("toolu_agent_1"));
    let subagent_row = snapshot
        .rows
        .window
        .iter()
        .find_map(|row| match row {
            ConversationRow::Subagent(subagent) => Some(subagent),
            _ => None,
        })
        .expect("subagent row in parent projection");
    assert_eq!(subagent_row.status, SubagentStatus::Success);
    assert_eq!(
        subagent_row.parent_tool_call_id.as_deref(),
        Some("toolu_agent_1")
    );
    assert_eq!(subagent_row.subagent_type, "general-purpose");

    // ---- Child session is a real V4 session with parent_session_id link ----
    assert!(
        services
            .v4_runtime
            .snapshot(child_session_id)
            .await
            .is_some(),
        "child V4 session should exist"
    );
    let listed = services
        .session_service
        .list_sessions(&json!({ "workspacePath": workspace_text }))
        .await
        .expect("list sessions");
    let listed_text = listed.to_string();
    assert!(
        listed_text.contains(child_session_id),
        "child session must be listed: {listed_text}"
    );
    assert!(
        listed_text.contains("\"parentSessionId\":\"ses-parent-e2e\""),
        "child session must persist parentSessionId: {listed_text}"
    );

    // ---- Registry settled/removed ----
    assert!(services.agent.subagent_registry().is_empty());
    assert_eq!(
        services
            .agent
            .subagent_registry()
            .depth_of_session(child_session_id),
        0
    );
}

#[tokio::test]
async fn launch_exposes_real_strictly_increasing_generation() {
    let dir = tempfile::tempdir().expect("tempdir");
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let parent_session = "ses-parent-generation";

    let broker = ManualBrokerHarness::allow_all();
    let server = MockServer::spawn(vec![
        text_reply("seed parent"),
        text_reply("first-child-report"),
        text_reply("second-child-report"),
        text_reply("third-child-report"),
    ])
    .await;
    let services = build_host(&dir, &server, broker.broker_trait());
    let collector = EventCollector::new(&services);
    services
        .agent
        .run_turn(
            AgentTurnRequest::new(workspace.clone(), parent_session, "seed parent")
                .with_model(TEST_PROVIDER, TEST_MODEL),
        )
        .await
        .expect("seed parent turn should succeed");
    let port = services
        .agent
        .subagent_port()
        .expect("subagent port attached")
        .clone();
    let context = ToolContext::new(workspace.clone(), workspace.clone(), parent_session);

    let first = port
        .launch(
            SubagentLaunchRequest {
                description: "First generation".to_string(),
                prompt: "Reply with first-child-report".to_string(),
                ..Default::default()
            },
            &context,
        )
        .await
        .expect("first foreground launch");
    assert_eq!(first["status"], json!("completed"));
    let first_generation = first["generation"]
        .as_u64()
        .expect("first launch must return generation");
    assert!(first_generation > 0, "generation must be positive");

    let second = port
        .launch(
            SubagentLaunchRequest {
                description: "Second generation".to_string(),
                prompt: "Reply with second-child-report".to_string(),
                ..Default::default()
            },
            &context,
        )
        .await
        .expect("second foreground launch");
    assert_eq!(second["status"], json!("completed"));
    let second_generation = second["generation"]
        .as_u64()
        .expect("second launch must return generation");
    assert!(
        second_generation > first_generation,
        "each spawn must advance the generation ({first_generation} -> {second_generation})"
    );

    let third = port
        .launch(
            SubagentLaunchRequest {
                description: "Third background generation".to_string(),
                prompt: "Reply with third-child-report".to_string(),
                run_in_background: true,
                ..Default::default()
            },
            &context,
        )
        .await
        .expect("background launch");
    assert_eq!(third["status"], json!("async_launched"));
    let third_generation = third["generation"]
        .as_u64()
        .expect("background launch must return generation");
    assert!(
        third_generation > second_generation,
        "background spawn must advance the generation ({second_generation} -> {third_generation})"
    );
    wait_until_registry_empty(&services, Duration::from_secs(5)).await;

    // The spawned event carries the same real generation as the tool value.
    let events = collector
        .wait_until(Duration::from_secs(5), |events| {
            events_of_type(events, parent_session, SessionEventType::SubagentSpawned).len() == 3
        })
        .await;
    let spawned = events_of_type(&events, parent_session, SessionEventType::SubagentSpawned);
    assert_eq!(spawned.len(), 3);
    for (value, expected_generation) in [
        (&first, first_generation),
        (&second, second_generation),
        (&third, third_generation),
    ] {
        let agent_id = value["agentId"].as_str().expect("agentId");
        let event = spawned
            .iter()
            .find(|event| event.payload["agentId"].as_str() == Some(agent_id))
            .expect("spawned event for launched agent");
        assert_eq!(
            event.payload["generation"].as_u64(),
            Some(expected_generation),
            "subagent_spawned generation must match the tool value"
        );
    }
    assert!(services.agent.subagent_registry().is_empty());
}

// ---------------------------------------------------------------------------
// ② Parent ∩ child tool scope, blocked before approval
// ---------------------------------------------------------------------------

#[tokio::test]
async fn subagent_scope_intersection_blocks_disallowed_tool_as_tool_not_found_without_approval() {
    let dir = tempfile::tempdir().expect("tempdir");
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let target = workspace.join("blocked-by-scope.txt");
    let target_text = path_text(&target);
    let parent_session = "ses-parent-scope";

    let broker = ManualBrokerHarness::allow_all();
    let server = MockServer::spawn(vec![
        sse_response(anthropic_tool_use_sse(
            &["Delegating."],
            &[agent_tool_use(
                "toolu_agent_scope",
                "Scoped child",
                "Try to write a file",
                None,
                None,
            )],
            20,
            8,
        )),
        sse_response(anthropic_tool_use_sse(
            &["Trying to write."],
            &[AnthropicToolUse::new(
                "toolu_child_write",
                "Write",
                json!({ "file_path": target_text, "content": "must not be written" }),
            )],
            12,
            6,
        )),
        sse_response(anthropic_text_sse(&["child could not write"], 9, 4)),
        text_reply("parent done"),
    ])
    .await;
    let services = build_host(&dir, &server, broker.broker_trait());
    let collector = EventCollector::new(&services);

    // Parent allows only Agent + Read; the child's general-purpose (`*`) scope
    // must be intersected with the parent scope, so Write is blocked even
    // though Write normally requires approval in Build mode.
    let result = services
        .agent
        .run_turn(
            AgentTurnRequest::new(workspace.clone(), parent_session, "delegate scoped")
                .with_model(TEST_PROVIDER, TEST_MODEL)
                .with_mode(CollaborationMode::Build)
                .with_allowed_tools(Some(vec!["Agent".to_string(), "Read".to_string()])),
        )
        .await
        .expect("parent turn should succeed");

    assert_eq!(result.outcome.result_type, TurnResultType::Success);
    assert_eq!(result.outcome.response, "parent done");
    assert!(!target.exists(), "out-of-scope Write must never execute");
    assert!(
        broker.requests().is_empty(),
        "out-of-scope tool must be intercepted before approval, got {:?}",
        broker.requests()
    );

    let requests = server.finish().await;
    assert_eq!(requests.len(), 4);
    let child_tool_results = tool_result_texts(&requests, 2);
    assert_eq!(child_tool_results.len(), 1);
    assert!(
        child_tool_results[0].contains("Tool not found: Write"),
        "expected tool_not_found result, got {}",
        child_tool_results[0]
    );

    let events = collector.all();
    let spawned = events_of_type(&events, parent_session, SessionEventType::SubagentSpawned);
    assert_eq!(spawned.len(), 1);
    let child_session_id = spawned[0].payload["childSessionId"]
        .as_str()
        .expect("childSessionId");
    let child_errors = events_of_type(&events, child_session_id, SessionEventType::ToolCallError);
    assert_eq!(child_errors.len(), 1, "child tool call should emit error");
    assert_eq!(
        child_errors[0].payload["error"]["type"].as_str(),
        Some("tool_not_found")
    );
    assert_eq!(
        child_errors[0].payload["error"]["message"].as_str(),
        Some("Tool not found: Write")
    );
    assert!(
        events_of_type(
            &events,
            child_session_id,
            SessionEventType::PermissionRequested
        )
        .is_empty(),
        "blocked tool must not raise a permission request"
    );
    let stopped = events_of_type(&events, parent_session, SessionEventType::SubagentStopped);
    assert_eq!(stopped.len(), 1);
    assert_eq!(stopped[0].payload["status"].as_str(), Some("completed"));
    assert!(services.agent.subagent_registry().is_empty());
}

#[test]
fn tool_scope_parent_child_intersection_and_depth_guard() {
    let parent = ToolScope::from_lists(
        Some(&["Agent".to_string(), "Read".to_string(), "Bash".to_string()]),
        &["Bash".to_string()],
    );
    assert!(parent.allows("Agent"));
    assert!(parent.allows("Read"));
    assert!(parent.allows("read"));
    assert!(!parent.allows("Bash"));
    assert!(!parent.allows("Write"));

    let child = ToolScope::for_subagent(Some(&["*".to_string()]), &[], &parent, 1, 3);
    assert!(child.allows("Read"));
    assert!(child.allows("Agent"));
    assert!(!child.allows("Write"));
    assert!(!child.allows("Bash"));

    let restricted_definition = ToolScope::for_subagent(
        Some(&["Read".to_string(), "Write".to_string()]),
        &["Write".to_string()],
        &ToolScope::default(),
        1,
        3,
    );
    assert!(restricted_definition.allows("Read"));
    assert!(!restricted_definition.allows("Write"));
    assert!(!restricted_definition.allows("Bash"));
    assert!(!restricted_definition.allows("Agent"));

    let depth_guarded =
        ToolScope::for_subagent(Some(&["*".to_string()]), &[], &ToolScope::default(), 3, 3);
    assert!(!depth_guarded.allows("Agent"));
    assert!(!depth_guarded.allows("Task"));
    assert!(depth_guarded.allows("Read"));

    let default_tools = ToolScope::for_subagent(None, &[], &ToolScope::default(), 1, 3);
    assert!(default_tools.allows("Write"));
    assert!(!default_tools.is_restricted());
}

// ---------------------------------------------------------------------------
// ③ Depth / concurrency limits
// ---------------------------------------------------------------------------

#[test]
fn subagent_registry_enforces_depth_and_concurrency_limits() {
    let registry = SubagentRegistry::default();
    assert_eq!(registry.max_depth(), 3);
    assert_eq!(registry.max_per_session(), 20);

    // 20 running entries under one root session succeed; the 21st fails.
    for index in 0..20 {
        let reserved = registry
            .try_reserve(reservation(
                &format!("c{index}"),
                "ses-root",
                &format!("child-{index}"),
                Some(vec!["*".to_string()]),
            ))
            .expect("reservation within concurrency limit");
        assert_eq!(reserved.depth, 1);
        assert_eq!(reserved.root_session_id, "ses-root");
    }
    let error = registry
        .try_reserve(reservation(
            "c20",
            "ses-root",
            "child-20",
            Some(vec!["*".to_string()]),
        ))
        .expect_err("21st concurrent subagent must be rejected");
    assert_eq!(
        error,
        SubagentRegistryError::ConcurrencyLimit {
            running: 20,
            max_per_session: 20,
        }
    );
    assert_eq!(error.code(), "subagent_concurrency_limit");
    assert!(error.message().contains("subagent_concurrency_limit"));
    assert_eq!(registry.active_count_for_root("ses-root"), 20);

    // Finish is idempotent and matched by task_id + execution_id.
    assert!(!registry.finish("agent_c1", "exec_c0"));
    assert!(registry.finish("agent_c0", "exec_c0"));
    assert!(!registry.finish("agent_c0", "exec_c0"));
    assert_eq!(registry.len(), 19);
    registry
        .try_reserve(reservation(
            "c20",
            "ses-root",
            "child-20",
            Some(vec!["*".to_string()]),
        ))
        .expect("slot freed by finish is reusable");
    assert_eq!(registry.len(), 20);
    assert_eq!(registry.remove_for_sessions(&["ses-root".to_string()]), 20);
    assert!(registry.is_empty());

    // Depth chain: root(0) → d1 → d2 → d3 allowed, depth 4 rejected; the
    // depth-limit child loses Agent/Task.
    let registry = SubagentRegistry::new(3, 20);
    let root_scope = ToolScope::from_lists(
        Some(&["Agent".to_string(), "Task".to_string(), "Read".to_string()]),
        &[],
    );
    registry.set_active_scope("root", root_scope);
    let token_d1 = CancelToken::new();
    let token_d2 = CancelToken::new();
    let token_d3 = CancelToken::new();
    let res_d1 = SubagentReservation {
        cancel: token_d1.clone(),
        ..reservation("d1", "root", "child-d1", Some(vec!["*".to_string()]))
    };
    let d1 = registry.try_reserve(res_d1).expect("depth 1");
    assert_eq!(d1.depth, 1);
    assert!(d1.tool_scope.allows("Agent"));
    assert!(d1.tool_scope.allows("Read"));
    assert!(!d1.tool_scope.allows("Write"));
    let res_d2 = SubagentReservation {
        cancel: token_d2.clone(),
        ..reservation("d2", "child-d1", "child-d2", Some(vec!["*".to_string()]))
    };
    let d2 = registry.try_reserve(res_d2).expect("depth 2");
    assert_eq!(d2.depth, 2);
    let res_d3 = SubagentReservation {
        cancel: token_d3.clone(),
        ..reservation("d3", "child-d2", "child-d3", Some(vec!["*".to_string()]))
    };
    let d3 = registry.try_reserve(res_d3).expect("depth 3");
    assert_eq!(d3.depth, 3);
    assert!(!d3.tool_scope.allows("Agent"));
    assert!(!d3.tool_scope.allows("Task"));
    assert!(d3.tool_scope.allows("Read"));
    let depth_error = registry
        .try_reserve(reservation(
            "d4",
            "child-d3",
            "child-d4",
            Some(vec!["*".to_string()]),
        ))
        .expect_err("depth 4 must be rejected");
    assert_eq!(
        depth_error,
        SubagentRegistryError::DepthLimit {
            depth: 4,
            max_depth: 3,
        }
    );
    assert_eq!(depth_error.code(), "subagent_depth_limit");
    assert_eq!(registry.depth_of_session("root"), 0);
    assert_eq!(registry.depth_of_session("child-d3"), 3);
    assert_eq!(registry.root_of_self("child-d3"), "root");
    assert_eq!(registry.root_of_self("root"), "root");
    assert_eq!(registry.root_of_self("unknown"), "unknown");
    assert!(registry
        .tool_scope_for_session("child-d3")
        .is_some_and(|scope| !scope.allows("Agent")));

    // Cancelling child-d2 stops it and its descendants, not ancestors.
    assert_eq!(registry.request_cancel_by_session("child-d2"), 2);
    assert!(!token_d1.is_cancelled());
    assert!(token_d2.is_cancelled());
    assert!(token_d3.is_cancelled());
    assert_eq!(registry.remove_for_sessions(&["child-d2".to_string()]), 2);
    assert_eq!(registry.len(), 1);
    assert!(registry.tool_scope_for_session("child-d3").is_none());
}

#[tokio::test]
async fn agent_tool_maps_concurrency_limit_failure_before_spawning() {
    let dir = tempfile::tempdir().expect("tempdir");
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let parent_session = "ses-parent-full";

    let broker = ManualBrokerHarness::allow_all();
    let server = MockServer::spawn(vec![
        agent_tool_use_reply("toolu_agent_full", "Full child", "do work"),
        text_reply("parent saw concurrency limit"),
    ])
    .await;
    let services = build_host(&dir, &server, broker.broker_trait());
    let registry = Arc::clone(services.agent.subagent_registry());
    for index in 0..20 {
        registry
            .try_reserve(reservation(
                &format!("dummy{index}"),
                parent_session,
                &format!("dummy-child-{index}"),
                Some(vec!["*".to_string()]),
            ))
            .expect("seed running subagent");
    }
    let collector = EventCollector::new(&services);

    let result = services
        .agent
        .run_turn(
            AgentTurnRequest::new(workspace.clone(), parent_session, "delegate")
                .with_model(TEST_PROVIDER, TEST_MODEL),
        )
        .await
        .expect("parent turn continues after rejected launch");
    assert_eq!(result.outcome.result_type, TurnResultType::Success);
    assert_eq!(result.outcome.response, "parent saw concurrency limit");

    let requests = server.finish().await;
    assert_eq!(requests.len(), 2, "no child provider request may be sent");
    let results = tool_result_texts(&requests, 1);
    assert_eq!(results.len(), 1);
    assert!(
        results[0].contains("subagent_concurrency_limit"),
        "unexpected tool result: {}",
        results[0]
    );
    let events = collector.all();
    assert!(events_of_type(&events, parent_session, SessionEventType::SubagentSpawned).is_empty());
    assert!(events_of_type(&events, parent_session, SessionEventType::SubagentStopped).is_empty());
    assert_eq!(registry.active_count_for_root(parent_session), 20);
    assert_eq!(
        registry.remove_for_sessions(&[parent_session.to_string()]),
        20
    );
}

#[tokio::test]
async fn agent_tool_maps_depth_limit_failure_before_spawning() {
    let dir = tempfile::tempdir().expect("tempdir");
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let parent_session = "ses-parent-depth";

    let broker = ManualBrokerHarness::allow_all();
    let server = MockServer::spawn(vec![
        agent_tool_use_reply("toolu_agent_depth", "Too deep", "do work"),
        text_reply("parent saw depth limit"),
    ])
    .await;
    let services = build_host(&dir, &server, broker.broker_trait());
    let registry = Arc::clone(services.agent.subagent_registry());
    // Seed a depth-3 entry for the parent session: root → d1 → d2 → parent.
    registry
        .try_reserve(reservation(
            "d1",
            "root-depth",
            "depth-child-1",
            Some(vec!["*".to_string()]),
        ))
        .expect("depth 1");
    registry
        .try_reserve(reservation(
            "d2",
            "depth-child-1",
            "depth-child-2",
            Some(vec!["*".to_string()]),
        ))
        .expect("depth 2");
    registry
        .try_reserve(reservation(
            "d3",
            "depth-child-2",
            parent_session,
            Some(vec!["*".to_string()]),
        ))
        .expect("depth 3");
    let collector = EventCollector::new(&services);

    let result = services
        .agent
        .run_turn(
            AgentTurnRequest::new(workspace.clone(), parent_session, "delegate")
                .with_model(TEST_PROVIDER, TEST_MODEL),
        )
        .await
        .expect("parent turn continues after rejected launch");
    assert_eq!(result.outcome.result_type, TurnResultType::Success);

    let requests = server.finish().await;
    assert_eq!(requests.len(), 2);
    let results = tool_result_texts(&requests, 1);
    assert_eq!(results.len(), 1);
    assert!(
        results[0].contains("subagent_depth_limit"),
        "unexpected tool result: {}",
        results[0]
    );
    let events = collector.all();
    assert!(events_of_type(&events, parent_session, SessionEventType::SubagentSpawned).is_empty());
    assert_eq!(registry.len(), 3);
    assert_eq!(registry.remove_for_sessions(&["root-depth".to_string()]), 3);
}

// ---------------------------------------------------------------------------
// ④ Child failure returns Err and settles failed
// ---------------------------------------------------------------------------

#[tokio::test]
async fn failed_child_returns_tool_error_settles_failed_and_leaves_no_running_ghost() {
    let dir = tempfile::tempdir().expect("tempdir");
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let parent_session = "ses-parent-fail";

    let broker = ManualBrokerHarness::allow_all();
    let server = MockServer::spawn(vec![
        agent_tool_use_reply("toolu_agent_fail", "Failing child", "fail please"),
        json_response(
            500,
            json!({"type": "error", "error": {"type": "api_error", "message": "child boom"}}),
        ),
        text_reply("parent handled child failure"),
    ])
    .await;
    let services = build_host(&dir, &server, broker.broker_trait());
    let collector = EventCollector::new(&services);

    let result = services
        .agent
        .run_turn(
            AgentTurnRequest::new(workspace.clone(), parent_session, "delegate failing")
                .with_model(TEST_PROVIDER, TEST_MODEL),
        )
        .await
        .expect("parent turn should continue after child failure");
    assert_eq!(result.outcome.result_type, TurnResultType::Success);
    assert_eq!(result.outcome.response, "parent handled child failure");

    let requests = server.finish().await;
    assert_eq!(requests.len(), 3);
    let parent_tool_results = tool_result_texts(&requests, 2);
    assert_eq!(parent_tool_results.len(), 1);
    assert!(
        parent_tool_results[0].contains("Subagent failed:"),
        "unexpected tool result for failed child: {}",
        parent_tool_results[0]
    );

    let events = collector.all();
    let stopped = events_of_type(&events, parent_session, SessionEventType::SubagentStopped);
    assert_eq!(stopped.len(), 1);
    assert_eq!(stopped[0].payload["status"].as_str(), Some("failed"));
    let summary = stopped[0].payload["summary"].as_str().expect("summary");
    assert!(!summary.is_empty());
    assert!(
        summary.chars().count() <= witcode_host::SUBAGENT_STOPPED_SUMMARY_MAX_CHARS,
        "summary too long: {summary}"
    );
    let parent_tool_results_events =
        events_of_type(&events, parent_session, SessionEventType::ToolCallResult);
    let failed_call = parent_tool_results_events
        .iter()
        .find(|event| event.payload["toolCallId"].as_str() == Some("toolu_agent_fail"))
        .expect("parent Agent tool result event");
    assert_eq!(
        failed_call.payload["result"]["success"].as_bool(),
        Some(false)
    );
    assert_eq!(
        failed_call.payload["result"]["error"]["type"].as_str(),
        Some("tool_execution_failed")
    );
    assert_eq!(
        failed_call.payload["result"]["error"]["code"].as_str(),
        Some("subagent_failed")
    );

    let snapshot = services
        .v4_runtime
        .snapshot(parent_session)
        .await
        .expect("parent snapshot");
    let subagents = snapshot.subagents.as_ref().expect("subagent projection");
    assert!(subagents.running.is_empty());
    assert_eq!(subagents.ended_total, 1);
    let ended = subagents.ended.as_ref().expect("ended");
    assert_eq!(ended[0].status, EndedSubagentStatus::Failed);
    assert_eq!(ended[0].summary.as_deref(), Some(summary));
    assert!(services.agent.subagent_registry().is_empty());
}

// ---------------------------------------------------------------------------
// ⑤ Cancellation / stop / drop settlement
// ---------------------------------------------------------------------------

#[tokio::test]
async fn stop_subagent_cancels_child_settles_once_and_parent_continues() {
    let dir = tempfile::tempdir().expect("tempdir");
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let parent_session = "ses-parent-stop";

    let broker = ManualBrokerHarness::allow_all();
    let server = MockServer::spawn(vec![
        agent_tool_use_reply("toolu_agent_stop", "Stoppable child", "work slowly"),
        slow_text_reply("working"),
        text_reply("parent after stop"),
    ])
    .await;
    let services = build_host(&dir, &server, broker.broker_trait());
    let collector = EventCollector::new(&services);

    let agent = Arc::clone(&services.agent);
    let workspace_for_task = workspace.clone();
    let parent_turn = tokio::spawn(async move {
        agent
            .run_turn(
                AgentTurnRequest::new(workspace_for_task, parent_session, "delegate slow")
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
    wait_for_child_stream_delta(&collector, &child_session_id, Duration::from_secs(5)).await;

    assert!(
        services.agent.stop_subagent(&task_id, &execution_id).await,
        "stop_subagent should find the running child"
    );
    // Once stop_subagent returns true the settlement task has emitted
    // subagent_stopped and released the registry entry.
    assert!(services.agent.subagent_registry().is_empty());

    let result = parent_turn
        .await
        .expect("parent task should not panic")
        .expect("parent turn should complete after child stop");
    assert_eq!(result.outcome.result_type, TurnResultType::Success);
    assert_eq!(result.outcome.response, "parent after stop");

    let requests = server.finish().await;
    assert_eq!(requests.len(), 3, "parent resumes with its third response");
    let tool_results = tool_result_texts(&requests, 2);
    assert_eq!(tool_results.len(), 1);
    assert!(
        tool_results[0].contains("Subagent was cancelled."),
        "unexpected tool result after stop: {}",
        tool_results[0]
    );

    let events = collector.all();
    let spawned_events = events_of_type(&events, parent_session, SessionEventType::SubagentSpawned);
    let stopped_events = events_of_type(&events, parent_session, SessionEventType::SubagentStopped);
    assert_eq!(spawned_events.len(), 1);
    assert_eq!(stopped_events.len(), 1, "exactly one subagent_stopped");
    assert!(
        stopped_events[0]
            .payload
            .get("status")
            .and_then(Value::as_str)
            == Some("cancelled")
    );
    assert_eq!(
        stopped_events[0].payload["agentId"].as_str(),
        spawned_events[0].payload["agentId"].as_str()
    );

    // Repeated stop after settlement is idempotent false.
    assert!(!services.agent.stop_subagent(&task_id, &execution_id).await);
    assert!(
        !services
            .agent
            .stop_subagent("agent_unknown", "exec_unknown")
            .await
    );
    assert!(
        !services
            .agent
            .stop_subagent(&task_id, "exec_mismatch")
            .await
    );

    let snapshot = services
        .v4_runtime
        .snapshot(parent_session)
        .await
        .expect("parent snapshot");
    let subagents = snapshot.subagents.as_ref().expect("subagent projection");
    assert!(subagents.running.is_empty(), "no Running ghost after stop");
    assert_eq!(subagents.ended_total, 1);
    assert_eq!(
        subagents.ended.as_ref().expect("ended")[0].status,
        EndedSubagentStatus::Cancelled
    );
}

#[tokio::test]
async fn cancel_subagents_for_session_cancels_running_child_and_settles_once() {
    let dir = tempfile::tempdir().expect("tempdir");
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let parent_session = "ses-parent-cancel-session";

    let broker = ManualBrokerHarness::allow_all();
    let server = MockServer::spawn(vec![
        agent_tool_use_reply("toolu_agent_cancel", "Cancellable child", "work slowly"),
        slow_text_reply("working"),
        text_reply("parent after session cancel"),
    ])
    .await;
    let services = build_host(&dir, &server, broker.broker_trait());
    let collector = EventCollector::new(&services);

    let agent = Arc::clone(&services.agent);
    let workspace_for_task = workspace.clone();
    let parent_turn = tokio::spawn(async move {
        agent
            .run_turn(
                AgentTurnRequest::new(workspace_for_task, parent_session, "delegate slow")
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
    let child_session_id = spawned.payload["childSessionId"]
        .as_str()
        .expect("childSessionId")
        .to_string();
    wait_for_child_stream_delta(&collector, &child_session_id, Duration::from_secs(5)).await;

    assert_eq!(
        services.agent.cancel_subagents_for_session(parent_session),
        1
    );
    assert_eq!(
        services.agent.cancel_subagents_for_session("ses-unknown"),
        0
    );
    wait_until_registry_empty(&services, Duration::from_secs(5)).await;
    assert_eq!(
        services.agent.cancel_subagents_for_session(parent_session),
        0,
        "entry is removed once settled"
    );

    let result = parent_turn
        .await
        .expect("parent task should not panic")
        .expect("parent turn should complete after session cancel");
    assert_eq!(result.outcome.result_type, TurnResultType::Success);
    assert_eq!(result.outcome.response, "parent after session cancel");
    let _ = server.finish().await;

    let events = collector.all();
    let stopped = events_of_type(&events, parent_session, SessionEventType::SubagentStopped);
    assert_eq!(stopped.len(), 1);
    assert_eq!(stopped[0].payload["status"].as_str(), Some("cancelled"));

    let snapshot = services
        .v4_runtime
        .snapshot(parent_session)
        .await
        .expect("parent snapshot");
    let subagents = snapshot.subagents.as_ref().expect("subagent projection");
    assert!(subagents.running.is_empty());
    assert_eq!(subagents.ended_total, 1);
    assert_eq!(
        subagents.ended.as_ref().expect("ended")[0].status,
        EndedSubagentStatus::Cancelled
    );
}

#[tokio::test]
async fn dropping_parent_turn_future_still_settles_cancelled_exactly_once() {
    let dir = tempfile::tempdir().expect("tempdir");
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let parent_session = "ses-parent-drop";

    let broker = ManualBrokerHarness::allow_all();
    let server = MockServer::spawn(vec![
        agent_tool_use_reply("toolu_agent_drop", "Dropped child", "work slowly"),
        slow_text_reply("working"),
    ])
    .await;
    let services = build_host(&dir, &server, broker.broker_trait());
    let collector = EventCollector::new(&services);

    let agent = Arc::clone(&services.agent);
    let workspace_for_task = workspace.clone();
    let parent_turn = tokio::spawn(async move {
        agent
            .run_turn(
                AgentTurnRequest::new(workspace_for_task, parent_session, "delegate slow")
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
    let child_session_id = spawned.payload["childSessionId"]
        .as_str()
        .expect("childSessionId")
        .to_string();
    wait_for_child_stream_delta(&collector, &child_session_id, Duration::from_secs(5)).await;

    // Dropping the parent turn future drops the Agent tool future; the
    // cancellation bridge must cancel the child and still emit exactly one
    // subagent_stopped through the detached settlement task.
    parent_turn.abort();
    let _ = parent_turn.await;

    collector
        .wait_until(Duration::from_secs(5), |events| {
            events
                .iter()
                .any(|event| event.event_type == SessionEventType::SubagentStopped)
        })
        .await;
    wait_until_registry_empty(&services, Duration::from_secs(5)).await;

    // Give any accidental duplicate event a chance to surface.
    tokio::time::sleep(Duration::from_millis(50)).await;
    let events = collector.all();
    let stopped = events_of_type(&events, parent_session, SessionEventType::SubagentStopped);
    assert_eq!(stopped.len(), 1, "exactly one subagent_stopped after drop");
    assert_eq!(stopped[0].payload["status"].as_str(), Some("cancelled"));
    assert_eq!(
        stopped[0].payload["summary"].as_str(),
        Some("Subagent was cancelled.")
    );
    let spawned_events = events_of_type(&events, parent_session, SessionEventType::SubagentSpawned);
    assert_eq!(spawned_events.len(), 1);

    let snapshot = services
        .v4_runtime
        .snapshot(parent_session)
        .await
        .expect("parent snapshot");
    let subagents = snapshot.subagents.as_ref().expect("subagent projection");
    assert!(subagents.running.is_empty(), "no Running ghost after drop");
    assert_eq!(subagents.ended_total, 1);
    assert_eq!(
        subagents.ended.as_ref().expect("ended")[0].status,
        EndedSubagentStatus::Cancelled
    );
    let _ = server.finish().await;
}

// ---------------------------------------------------------------------------
// ⑥ Approvals are not auto-allowed; runtime scope reaches the gate
// ---------------------------------------------------------------------------

#[tokio::test]
async fn child_write_is_not_auto_allowed_and_denial_creates_no_file() {
    let dir = tempfile::tempdir().expect("tempdir");
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let target = workspace.join("denied-write.txt");
    let target_text = path_text(&target);
    let parent_session = "ses-parent-approval";

    let broker = ManualBrokerHarness::scripted(
        vec![BrokerDecision::Deny("write denied by test".to_string())],
        BrokerDecision::Deny("write denied by test".to_string()),
    );
    let server = MockServer::spawn(vec![
        agent_tool_use_reply("toolu_agent_approval", "Approval child", "Try to write"),
        sse_response(anthropic_tool_use_sse(
            &["Trying to write."],
            &[AnthropicToolUse::new(
                "toolu_child_denied_write",
                "Write",
                json!({ "file_path": target_text, "content": "must not be written" }),
            )],
            12,
            6,
        )),
        sse_response(anthropic_text_sse(&["write was denied"], 9, 4)),
        text_reply("parent saw denied write"),
    ])
    .await;
    let services = build_host(&dir, &server, broker.broker_trait());
    let collector = EventCollector::new(&services);

    let result = services
        .agent
        .run_turn(
            AgentTurnRequest::new(workspace.clone(), parent_session, "delegate write")
                .with_model(TEST_PROVIDER, TEST_MODEL)
                .with_mode(CollaborationMode::Build),
        )
        .await
        .expect("parent turn should succeed");
    assert_eq!(result.outcome.result_type, TurnResultType::Success);
    assert_eq!(result.outcome.response, "parent saw denied write");
    assert!(!target.exists(), "denied Write must not create the file");

    let requests = broker.requests();
    assert_eq!(requests.len(), 1, "exactly one approval prompt for Write");
    let approval = &requests[0];
    assert_eq!(approval.tool_name, "Write");
    assert_eq!(
        approval.session_id, parent_session,
        "approval must be routed to the parent/root session"
    );
    assert_eq!(
        approval.args_hash,
        witcode_tools::canonical_args_hash(&approval.input),
        "args_hash binding must stay canonical"
    );
    let events = collector.all();
    let spawned = events_of_type(&events, parent_session, SessionEventType::SubagentSpawned);
    assert_eq!(spawned.len(), 1);
    let spawned = &spawned[0];
    let agent_id = spawned.payload["agentId"].as_str().expect("agentId");
    let child_session_id = spawned.payload["childSessionId"]
        .as_str()
        .expect("childSessionId");
    assert!(child_session_id.starts_with("subagent_"));
    let expected_tool_call_id = format!("tool_subagent_{agent_id}_toolu_child_denied_write");
    assert_eq!(approval.tool_call_id, expected_tool_call_id);
    let origin_value = approval
        .origin
        .clone()
        .expect("approval must carry a subagent origin");
    let origin: witcode_v4::model::InteractionRequestOrigin =
        serde_json::from_value(origin_value.clone()).expect("strict interaction origin");
    assert_eq!(
        origin.kind,
        witcode_v4::model::InteractionOriginKind::Subagent
    );
    assert_eq!(origin.agent_id, agent_id);
    assert_eq!(origin.agent_type, "general-purpose");
    assert_eq!(origin.child_session_id, child_session_id);
    assert_eq!(origin.description.as_deref(), Some("Approval child"));
    assert_eq!(origin.parent_session_id, parent_session);
    assert_eq!(
        origin.parent_tool_call_id.as_deref(),
        Some("toolu_agent_approval")
    );
    assert!(
        origin
            .child_turn_id
            .as_deref()
            .is_some_and(|id| !id.is_empty()),
        "childTurnId must identify the child turn: {origin_value}"
    );
    assert!(
        origin
            .parent_turn_id
            .as_deref()
            .is_some_and(|id| !id.is_empty()),
        "parentTurnId must identify the parent turn: {origin_value}"
    );

    // Child's own ledger events stay in the child session.
    let requested = events_of_type(
        &events,
        child_session_id,
        SessionEventType::PermissionRequested,
    );
    assert_eq!(requested.len(), 1);
    assert_eq!(requested[0].payload["toolName"].as_str(), Some("Write"));
    let resolved = events_of_type(
        &events,
        child_session_id,
        SessionEventType::PermissionResolved,
    );
    assert_eq!(resolved.len(), 1);
    assert_eq!(resolved[0].payload["decision"].as_str(), Some("deny"));

    // Mirrored interaction events are projected on the parent/root session.
    let requested_mirror = events_of_type(
        &events,
        parent_session,
        SessionEventType::PermissionRequested,
    );
    assert_eq!(requested_mirror.len(), 1);
    assert_eq!(
        requested_mirror[0].payload["toolCallId"].as_str(),
        Some(expected_tool_call_id.as_str())
    );
    assert_eq!(
        requested_mirror[0].payload["childSessionId"].as_str(),
        Some(child_session_id)
    );
    assert_eq!(requested_mirror[0].payload["origin"], origin_value);
    assert!(requested_mirror[0].payload.get("source").is_none());
    assert!(requested_mirror[0].payload.get("forcedDecision").is_none());
    assert!(requested_mirror[0].payload.get("forced_decision").is_none());
    let resolved_mirror = events_of_type(
        &events,
        parent_session,
        SessionEventType::PermissionResolved,
    );
    assert_eq!(resolved_mirror.len(), 1);
    assert_eq!(
        resolved_mirror[0].payload["toolCallId"].as_str(),
        Some(expected_tool_call_id.as_str())
    );
    assert_eq!(
        resolved_mirror[0].payload["childSessionId"].as_str(),
        Some(child_session_id)
    );
    assert_eq!(
        resolved_mirror[0].payload["decision"].as_str(),
        Some("deny")
    );
    assert!(resolved_mirror[0].payload.get("origin").is_none());
    assert!(resolved_mirror[0].payload.get("source").is_none());

    let stopped = events_of_type(&events, parent_session, SessionEventType::SubagentStopped);
    assert_eq!(stopped.len(), 1);
    assert_eq!(stopped[0].payload["status"].as_str(), Some("completed"));
    let snapshot = services
        .agent
        .conversation_snapshot(parent_session)
        .await
        .expect("parent V4 snapshot");
    assert!(
        snapshot.pending_interactions.is_empty(),
        "denied subagent approval must not leave a pending interaction: {:?}",
        snapshot.pending_interactions
    );
    let _ = server.finish().await;
    assert!(services.agent.subagent_registry().is_empty());
}

struct NoopHandler;

#[async_trait]
impl ToolHandler for NoopHandler {
    async fn handle(&self, _input: Value, _context: &ToolContext) -> Result<Value, ToolError> {
        Ok(json!({ "ok": true }))
    }
}

fn probe_gate_runtime_scope(runtime_scope: Option<RuntimeScope>) -> Option<RuntimeScope> {
    let seen: Arc<Mutex<Option<RuntimeScope>>> = Arc::new(Mutex::new(None));
    let seen_in_resolver = Arc::clone(&seen);
    let metadata = ToolMetadata::new(
        "ScopeProbe",
        true,
        false,
        true,
        SideEffectScope::Session,
        RiskLevel::Low,
        false,
    );
    let permission = ToolPermissionSpec {
        permission: "scope_probe".to_string(),
        reason: "scope probe".to_string(),
        risk_level: RiskLevel::Low,
        side_effect_scope: SideEffectScope::Session,
        needs_approval: false,
        pattern_sources: Vec::new(),
        always_allow_pattern_sources: Vec::new(),
        deny_priority: DenyPriority::BeforeAsk,
        always_ask: None,
        ask_options: None,
        confirmation_handled_by_tool: None,
    };
    let mut spec = ToolSpec::new(
        metadata,
        "ScopeProbe",
        permission,
        Arc::new(NoopHandler),
        json!({ "type": "object" }),
    );
    spec.resolve_permission_capability = Some(Arc::new(move |_input, runtime_context| {
        *seen_in_resolver
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(runtime_context.runtime_scope);
        Some(ToolRuntimePermissionCapability {
            user_approval_rule: None,
            allowed_in_plan_mode: None,
            destructive: None,
            needs_approval: Some(false),
            read_only: Some(true),
            requires_user_interaction: None,
            risk_level: Some(RiskLevel::Low),
            side_effect_scope: Some(SideEffectScope::Session),
            permission: None,
        })
    }));
    let mut registry = ToolRegistry::new();
    registry.register(Arc::new(spec));
    let mut backend = ToolsBackend::builtin();
    backend.registry = Arc::new(registry);
    if let Some(scope) = runtime_scope {
        backend = backend.with_turn_runtime(scope, None, false, false);
    }
    let backend = Arc::new(backend);
    let workspace = std::env::temp_dir();
    let gate = backend.approval_gate(
        workspace.clone(),
        workspace,
        witcode_tools::CollaborationMode::Build,
    );
    let request = PermissionRequest::new(
        "ses-scope-probe",
        "trace-scope-probe",
        "call-scope-probe",
        "ScopeProbe",
        json!({}),
        CollaborationMode::Build,
        PermissionCapability::default(),
    );
    let _ = gate.check_permission(&request);
    let recorded = *seen.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    recorded
}

#[test]
fn approval_gate_forwards_runtime_scope_to_capability_resolver() {
    assert_eq!(probe_gate_runtime_scope(None), Some(RuntimeScope::Main));
    assert_eq!(
        probe_gate_runtime_scope(Some(RuntimeScope::Subagent)),
        Some(RuntimeScope::Subagent)
    );
}

#[tokio::test]
async fn approval_gate_short_circuits_out_of_scope_tool_without_prompting() {
    let mut backend = ToolsBackend::builtin();
    let workspace = std::env::temp_dir();
    backend = backend
        .with_tool_scope(ToolScope::from_lists(None, &["Write".to_string()]))
        .with_turn_runtime(RuntimeScope::Subagent, None, false, false);
    let backend = Arc::new(backend);
    let gate = backend.approval_gate(
        workspace.clone(),
        workspace,
        witcode_tools::CollaborationMode::Build,
    );
    let request = PermissionRequest::new(
        "ses-out-of-scope",
        "trace-out-of-scope",
        "call-out-of-scope",
        "Write",
        json!({ "file_path": "x.txt", "content": "nope" }),
        CollaborationMode::Build,
        PermissionCapability::default(),
    );
    let check = gate.check_permission(&request);
    assert!(check.allowed);
    assert_eq!(check.rule_id, "tool_scope.outside_scope");
    let error = gate
        .request_permission(request)
        .await
        .expect_err("out-of-scope request must fail as tool_not_found");
    assert_eq!(
        error.error_type,
        witcode_agent::error::CoreErrorType::ToolNotFound
    );
}

// ---------------------------------------------------------------------------
// ⑦ Fail-closed configuration
// ---------------------------------------------------------------------------

#[tokio::test]
async fn send_message_fails_closed_through_port_and_tool() {
    let dir = tempfile::tempdir().expect("tempdir");
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();

    let broker = ManualBrokerHarness::allow_all();
    let server = MockServer::spawn(vec![
        sse_response(anthropic_tool_use_sse(
            &["Messaging."],
            &[AnthropicToolUse::new(
                "toolu_send_message",
                "SendMessage",
                json!({ "to": "agent_other", "summary": "hello", "message": "hello there" }),
            )],
            20,
            8,
        )),
        text_reply("parent saw send message rejection"),
    ])
    .await;
    let services = build_host(&dir, &server, broker.broker_trait());

    // Direct port call.
    let port = services
        .agent
        .subagent_port()
        .expect("HostServices must attach the subagent port");
    let context = ToolContext::new(workspace.clone(), workspace.clone(), "ses-parent-msg");
    let error = port
        .send_message("agent_other", "hello", Some("hello"), &context)
        .await
        .expect_err("send_message must fail closed");
    assert_eq!(error.error_type, CoreErrorType::ConfigurationError);
    assert_eq!(error.code.as_deref(), Some("unknown_recipient"));
    assert!(
        error
            .message
            .contains("SendMessage rejected (unknown_recipient)"),
        "unexpected error message: {}",
        error.message
    );

    // Through the model tool pipeline.
    let result = services
        .agent
        .run_turn(
            AgentTurnRequest::new(workspace.clone(), "ses-parent-msg", "send a message")
                .with_model(TEST_PROVIDER, TEST_MODEL),
        )
        .await
        .expect("parent turn should continue");
    assert_eq!(result.outcome.result_type, TurnResultType::Success);
    let requests = server.finish().await;
    assert_eq!(requests.len(), 2);
    let results = tool_result_texts(&requests, 1);
    assert_eq!(results.len(), 1);
    assert!(
        results[0].contains("SendMessage rejected (unknown_recipient)"),
        "unexpected tool result: {}",
        results[0]
    );
    assert!(services.agent.subagent_registry().is_empty());
}

#[tokio::test]
async fn unknown_subagent_type_fails_closed_with_explicit_code() {
    let dir = tempfile::tempdir().expect("tempdir");
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let parent_session = "ses-parent-unknown";

    let broker = ManualBrokerHarness::allow_all();
    let server = MockServer::spawn(vec![
        sse_response(anthropic_tool_use_sse(
            &["Delegating."],
            &[agent_tool_use(
                "toolu_agent_unknown",
                "Unknown child",
                "do work",
                Some("no-such-agent"),
                None,
            )],
            20,
            8,
        )),
        text_reply("parent saw unknown type"),
    ])
    .await;
    let services = build_host(&dir, &server, broker.broker_trait());
    let collector = EventCollector::new(&services);

    let result = services
        .agent
        .run_turn(
            AgentTurnRequest::new(workspace.clone(), parent_session, "delegate unknown")
                .with_model(TEST_PROVIDER, TEST_MODEL),
        )
        .await
        .expect("parent turn should continue");
    assert_eq!(result.outcome.result_type, TurnResultType::Success);
    let requests = server.finish().await;
    assert_eq!(requests.len(), 2);
    let results = tool_result_texts(&requests, 1);
    assert_eq!(results.len(), 1);
    assert!(
        results[0].contains("subagent_type_not_found"),
        "unexpected tool result: {}",
        results[0]
    );
    assert!(results[0].contains("no-such-agent"));
    let events = collector.all();
    assert!(events_of_type(&events, parent_session, SessionEventType::SubagentSpawned).is_empty());
    assert!(services.agent.subagent_registry().is_empty());
}

#[tokio::test]
async fn disabled_user_subagent_type_fails_closed_with_explicit_code() {
    let dir = tempfile::tempdir().expect("tempdir");
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let workspace_text = path_text(&workspace);

    // Create a valid user agent definition on disk.
    let agents_dir = dir.path().join(".witcode").join("agents");
    std::fs::create_dir_all(&agents_dir).unwrap();
    std::fs::write(
        agents_dir.join("disabled-agent.md"),
        "---\nname: disabled-agent\ndescription: Disabled agent for tests\n---\nYou are a disabled helper.\n",
    )
    .unwrap();

    let broker = ManualBrokerHarness::allow_all();
    let server = MockServer::spawn(vec![
        sse_response(anthropic_tool_use_sse(
            &["Delegating."],
            &[agent_tool_use(
                "toolu_agent_disabled",
                "Disabled child",
                "do work",
                Some("disabled-agent"),
                None,
            )],
            20,
            8,
        )),
        text_reply("parent saw disabled type"),
    ])
    .await;
    let services = build_host(&dir, &server, broker.broker_trait());

    let listed = services
        .subagents_service
        .list(SubagentsListParams {
            workspace_path: workspace_text,
            workspace_identity: None,
            provider: None,
            mode: Some("allRuntimeScopes".to_string()),
        })
        .expect("list subagents");
    let agent = listed
        .agents
        .iter()
        .find(|agent| agent.name == "disabled-agent")
        .expect("user agent definition should be discovered");
    assert!(agent.enabled);
    services
        .subagents_service
        .set_enabled(AgentSetEnabledParams {
            agent_id: agent.id.clone(),
            enabled: false,
        })
        .expect("disable user agent");

    let collector = EventCollector::new(&services);
    let result = services
        .agent
        .run_turn(
            AgentTurnRequest::new(
                workspace.clone(),
                "ses-parent-disabled",
                "delegate disabled",
            )
            .with_model(TEST_PROVIDER, TEST_MODEL),
        )
        .await
        .expect("parent turn should continue");
    assert_eq!(result.outcome.result_type, TurnResultType::Success);
    let requests = server.finish().await;
    assert_eq!(requests.len(), 2);
    let results = tool_result_texts(&requests, 1);
    assert_eq!(results.len(), 1);
    assert!(
        results[0].contains("subagent_type_disabled"),
        "unexpected tool result: {}",
        results[0]
    );
    assert!(results[0].contains("disabled-agent"));
    let events = collector.all();
    assert!(events_of_type(
        &events,
        "ses-parent-disabled",
        SessionEventType::SubagentSpawned
    )
    .is_empty());
    assert!(services.agent.subagent_registry().is_empty());
}

#[tokio::test]
async fn custom_subagent_definition_prompt_is_wired_into_child_turn() {
    let dir = tempfile::tempdir().expect("tempdir");
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();

    let agents_dir = dir.path().join(".witcode").join("agents");
    std::fs::create_dir_all(&agents_dir).unwrap();
    std::fs::write(
        agents_dir.join("custom-helper.md"),
        "---\nname: custom-helper\ndescription: Custom helper for tests\ntools: Read, Glob\n---\nYou are the custom helper prompt.\n",
    )
    .unwrap();

    let broker = ManualBrokerHarness::allow_all();
    let server = MockServer::spawn(vec![
        sse_response(anthropic_tool_use_sse(
            &["Delegating."],
            &[agent_tool_use(
                "toolu_agent_custom",
                "Custom child",
                "custom task",
                Some("Custom-Helper"),
                None,
            )],
            20,
            8,
        )),
        text_reply("custom helper report"),
        text_reply("parent got custom report"),
    ])
    .await;
    let services = build_host(&dir, &server, broker.broker_trait());
    let result = services
        .agent
        .run_turn(
            AgentTurnRequest::new(workspace.clone(), "ses-parent-custom", "delegate custom")
                .with_model(TEST_PROVIDER, TEST_MODEL),
        )
        .await
        .expect("parent turn should succeed");
    assert_eq!(result.outcome.result_type, TurnResultType::Success);
    assert_eq!(result.outcome.response, "parent got custom report");

    let requests = server.finish().await;
    assert_eq!(requests.len(), 3);
    let child_body = requests[1].body.to_string();
    assert!(
        child_body.contains("You are the custom helper prompt."),
        "child request must carry the definition system prompt: {child_body}"
    );
    if let Some(tools) = requests[1].body["tools"].as_array() {
        let names: Vec<&str> = tools
            .iter()
            .filter_map(|tool| tool.get("name").and_then(Value::as_str))
            .collect();
        assert!(
            names.contains(&"Read"),
            "definition tools missing Read: {names:?}"
        );
        assert!(
            !names.contains(&"Write"),
            "definition tool allowlist must exclude Write: {names:?}"
        );
        assert!(
            !names.contains(&"Agent"),
            "definition tool allowlist must exclude Agent: {names:?}"
        );
    }
    assert!(services.agent.subagent_registry().is_empty());
}
