mod common;

use std::path::Path;
use std::sync::{Arc, Mutex};

use common::mock_server::{
    anthropic_text_sse, anthropic_tool_use_sse, sse_response, AnthropicToolUse, MockServer,
};
use common::{
    build_provider_client, message_text, BrokerDecision, ManualBrokerHarness, TEST_MODEL,
    TEST_PROVIDER,
};
use serde_json::json;
use witcode_agent::events::SessionEventType;
use witcode_agent::runtime::{ContextStore, ModelRetryPolicy};
use witcode_agent::turn::TurnResultType;
use witcode_agent::types::{CollaborationMode, ModelRole};
use witcode_host::{
    AgentProviderResolver, AgentRuntimeUpdate, AgentTurnRequest, HostOptions, HostServices,
    ProviderAdapter, StaticProviderResolver, WitcodePaths, WorkspaceAgentRuntime,
    WorkspaceAgentRuntimeOptions,
};
use witcode_provider::ApiType;
use witcode_tools::{canonical_args_hash, DenyPermissionBroker, PermissionBroker};
use witcode_v4::rows::{AssistantTextState, ConversationRow, ToolCallStatus, TurnHeaderState};
use witcode_v4::runtime::InMemoryRuntime;
use witcode_v4::sessions_index::SessionLastOutcome;
use witcode_v4::snapshot::SessionPhase;
use witcode_v4::transport::ConversationFramePayload;

fn path_text(path: &Path) -> String {
    path.to_string_lossy().to_string()
}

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
    broker: Arc<dyn PermissionBroker>,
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

#[tokio::test]
async fn host_turn_runs_provider_tool_approval_write_result_second_round_v4_and_sqlite_history() {
    let dir = tempfile::tempdir().expect("tempdir");
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let workspace_text = path_text(&workspace);
    let session_id = "ses-host-e2e";
    let target = workspace.join("hello.txt");
    let target_text = path_text(&target);

    let broker_harness = ManualBrokerHarness::allow_all();
    let v4_runtime = Arc::new(InMemoryRuntime::with_defaults());

    let first_response = anthropic_tool_use_sse(
        &["I will write the file."],
        &[AnthropicToolUse::new(
            "toolu_write_1",
            "Write",
            json!({ "file_path": target_text, "content": "hello from witcode-host\n" }),
        )],
        20,
        8,
    );
    let second_response = anthropic_text_sse(&["Done ", "writing hello.txt."], 30, 6);
    let server = MockServer::spawn(vec![
        sse_response(first_response),
        sse_response(second_response),
    ])
    .await;

    let client = build_provider_client(
        ApiType::AnthropicMessages,
        &server.base_url,
        TEST_MODEL,
        session_id,
    );
    let resolver = Arc::new(StaticProviderResolver::new(
        Arc::new(ProviderAdapter::new(client)),
        TEST_PROVIDER,
        TEST_MODEL,
    ));
    let agent = build_agent_runtime(
        WitcodePaths::with_base_dir(dir.path()),
        Arc::clone(&v4_runtime),
        resolver,
        broker_harness.broker_trait(),
    );

    // Prepare session + subscriptions so live updates are observable.
    let opened = agent
        .open_session(
            workspace.clone(),
            None,
            session_id,
            CollaborationMode::Build,
        )
        .await
        .expect("open session");
    assert_eq!(opened.session_id, session_id);
    assert_eq!(opened.workspace_key, workspace_text);
    assert_eq!(
        opened.conversation_topic,
        format!("conversation/{session_id}")
    );
    assert_eq!(opened.snapshot_seq, 0);
    assert!(opened.conversation_subscription_id.starts_with("sub-"));

    let updates = Arc::new(Mutex::new(Vec::<AgentRuntimeUpdate>::new()));
    let updates_for_listener = Arc::clone(&updates);
    let listener_id = agent.subscribe_updates(Arc::new(move |update| {
        updates_for_listener
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push(update.clone());
    }));

    let result = agent
        .run_turn(
            AgentTurnRequest::new(workspace.clone(), session_id, "Write hello.txt")
                .with_model(TEST_PROVIDER, TEST_MODEL)
                .with_mode(CollaborationMode::Build),
        )
        .await
        .expect("turn should succeed");

    // ---- Turn outcome and real filesystem side effect ----
    assert_eq!(result.session_id, session_id);
    assert_eq!(result.workspace_key, workspace_text);
    assert_eq!(result.outcome.result_type, TurnResultType::Success);
    assert_eq!(result.outcome.response, "Done writing hello.txt.");
    assert_eq!(result.outcome.steps, 2);
    assert_eq!(result.outcome.tool_call_count, 1);
    assert!(result.outcome.error.is_none());
    assert_eq!(
        std::fs::read_to_string(&target).expect("Write must create the file"),
        "hello from witcode-host\n"
    );
    let usage = result.outcome.usage.expect("usage summary");
    assert_eq!(usage.model_request_count, 2);
    assert_eq!(usage.input_tokens, 50);
    assert_eq!(usage.output_tokens, 14);
    assert_eq!(usage.total_tokens, 64);
    assert_eq!(result.outcome.usage_total_tokens, 64);

    // ---- Agent events: contiguous sequence and expected milestones ----
    let agent_events = &result.agent_events;
    assert!(!agent_events.is_empty());
    for (index, event) in agent_events.iter().enumerate() {
        assert_eq!(event.sequence_number, index as u64);
        assert_eq!(event.session_id, session_id);
        assert_eq!(event.trace_id, result.outcome.trace_id);
        assert_eq!(
            event.turn_id.as_deref(),
            Some(result.outcome.turn_id.as_str())
        );
    }
    let milestones: Vec<SessionEventType> = agent_events
        .iter()
        .map(|event| event.event_type)
        .filter(|event_type| *event_type != SessionEventType::ModelStreaming)
        .collect();
    assert_eq!(
        milestones,
        vec![
            SessionEventType::TurnStarted,
            SessionEventType::UserMessage,
            SessionEventType::ModelRequest,
            SessionEventType::ModelComplete,
            SessionEventType::AssistantMessage,
            SessionEventType::ToolCallScheduled,
            SessionEventType::PermissionRequested,
            SessionEventType::PermissionResolved,
            SessionEventType::ToolCallStarted,
            SessionEventType::ToolCallResult,
            SessionEventType::ToolBatchComplete,
            SessionEventType::ModelRequest,
            SessionEventType::ModelComplete,
            SessionEventType::AssistantMessage,
            SessionEventType::TurnComplete,
        ]
    );
    let streaming = agent_events
        .iter()
        .filter(|event| event.event_type == SessionEventType::ModelStreaming)
        .collect::<Vec<_>>();
    assert!(streaming.iter().any(|event| {
        event.payload["kind"] == json!("tool_call")
            && event.payload["toolCallId"] == json!("toolu_write_1")
            && event.payload["toolName"] == json!("Write")
    }));

    // ---- V4 bridge: consecutive sequence numbers after the snapshot ----
    let v4_events = &result.v4_events;
    assert_eq!(v4_events.len(), agent_events.len());
    for (index, (agent_event, v4_event)) in agent_events.iter().zip(v4_events).enumerate() {
        assert_eq!(v4_event.sequence_number, index as i64 + 1);
        assert_eq!(v4_event.event_type, agent_event.event_type.as_str());
        assert_eq!(v4_event.session_id, session_id);
        assert_eq!(
            v4_event.turn_id.as_deref(),
            Some(result.outcome.turn_id.as_str())
        );
    }
    let first_v4 = v4_events.first().expect("first V4 event");
    assert_eq!(first_v4.event_type, "turn_started");
    assert_eq!(first_v4.payload["mode"], json!("build"));
    assert_eq!(first_v4.payload["planEnabled"], json!(false));

    // ---- V4 conversation frames: validated deltas reaching the final seq ----
    assert!(!result.conversation_frames.is_empty());
    for frame in &result.conversation_frames {
        frame.validate().expect("valid V4 conversation frame");
        assert_eq!(frame.subscription_id, opened.conversation_subscription_id);
        assert_eq!(frame.topic, format!("conversation/{session_id}"));
    }
    assert!(result
        .conversation_frames
        .iter()
        .any(|frame| matches!(frame.payload, ConversationFramePayload::Deltas { .. })));
    let last_snapshot_seq = result.snapshot.as_ref().expect("V4 snapshot").seq;
    assert_eq!(last_snapshot_seq, agent_events.len() as i64);
    assert_eq!(
        result
            .conversation_frames
            .last()
            .expect("last conversation frame")
            .to_seq,
        last_snapshot_seq
    );
    assert!(!result.sessions_index_frames.is_empty());
    for frame in &result.sessions_index_frames {
        frame.validate().expect("valid V4 sessions-index frame");
        assert_eq!(frame.subscription_id, opened.sessions_index_subscription_id);
    }

    // ---- V4 projected snapshot ----
    let snapshot = result.snapshot.as_ref().expect("V4 snapshot");
    snapshot.validate().expect("valid V4 snapshot");
    assert_eq!(snapshot.session_id, session_id);
    assert_eq!(snapshot.control.phase, SessionPhase::CompletedSuccess);
    assert_eq!(snapshot.config.mode, "build");
    assert_eq!(snapshot.config.plan_enabled, Some(false));
    assert_eq!(snapshot.usage.cumulative.input_tokens, 50.0);
    assert_eq!(snapshot.usage.cumulative.output_tokens, 14.0);

    let mut turn_headers = Vec::new();
    let mut user_inputs = Vec::new();
    let mut assistant_texts = Vec::new();
    let mut tool_calls = Vec::new();
    for row in &snapshot.rows.window {
        match row {
            ConversationRow::TurnHeader(row) => turn_headers.push(row),
            ConversationRow::UserInput(row) => user_inputs.push(row),
            ConversationRow::AssistantText(row) => assistant_texts.push(row),
            ConversationRow::ToolCall(row) => tool_calls.push(row),
            _ => {}
        }
    }
    assert_eq!(turn_headers.len(), 1);
    assert_eq!(turn_headers[0].state, TurnHeaderState::CompletedSuccess);
    assert_eq!(turn_headers[0].history_round_count, Some(2));
    assert_eq!(turn_headers[0].output_tokens, Some(14));
    assert_eq!(user_inputs.len(), 1);
    assert_eq!(user_inputs[0].text, "Write hello.txt");
    assert_eq!(
        user_inputs[0]
            .model_selection
            .as_ref()
            .map(|selection| { (selection.provider_id.as_str(), selection.model_id.as_str(),) }),
        Some((TEST_PROVIDER, TEST_MODEL))
    );
    assert_eq!(assistant_texts.len(), 2);
    assert!(assistant_texts
        .iter()
        .any(|row| row.text == "I will write the file."));
    assert!(assistant_texts
        .iter()
        .any(|row| row.text == "Done writing hello.txt."));
    assert!(assistant_texts
        .iter()
        .all(|row| row.state == AssistantTextState::Complete));
    assert_eq!(tool_calls.len(), 1);
    let tool = tool_calls[0];
    assert_eq!(tool.tool_call_id, "toolu_write_1");
    assert_eq!(tool.tool_name, "Write");
    assert_eq!(tool.status, ToolCallStatus::Success);
    let tool_output = tool.output.as_ref().expect("tool output recorded");
    assert!(
        tool_output.text.contains("File created successfully"),
        "unexpected tool output: {}",
        tool_output.text
    );
    assert!(tool.error.is_none());
    assert!(tool.started_at.is_some());
    assert!(tool.ended_at.is_some());

    // ---- V4 sessions-index snapshot ----
    let index = result
        .sessions_index_snapshot
        .as_ref()
        .expect("sessions index snapshot");
    assert_eq!(index.workspace_id, workspace_text);
    assert_eq!(index.sessions.len(), 1);
    let summary = &index.sessions[0];
    assert_eq!(summary.session_id, session_id);
    assert_eq!(summary.phase, SessionPhase::CompletedSuccess);
    assert_eq!(summary.last_outcome, Some(SessionLastOutcome::Completed));
    assert_eq!(
        summary.last_assistant_preview.as_deref(),
        Some("Done writing hello.txt.")
    );

    // ---- SQLite persistence ----
    assert_eq!(result.persisted_messages, 4);
    let stored = agent
        .store()
        .load_messages(session_id)
        .await
        .expect("load persisted messages");
    assert_eq!(stored.len(), 4);
    assert_eq!(stored[0].role, ModelRole::User);
    assert_eq!(message_text(&stored[0].content), "Write hello.txt");
    assert_eq!(stored[1].role, ModelRole::Assistant);
    let stored_calls = stored[1].tool_calls.as_ref().expect("persisted tool_calls");
    assert_eq!(stored_calls.len(), 1);
    assert_eq!(stored_calls[0].id, "toolu_write_1");
    assert_eq!(stored_calls[0].name, "Write");
    assert_eq!(stored_calls[0].input["file_path"], json!(target_text));
    assert_eq!(stored[2].role, ModelRole::Tool);
    assert_eq!(stored[2].tool_call_id.as_deref(), Some("toolu_write_1"));
    assert!(message_text(&stored[2].content).contains("File created successfully"));
    assert_eq!(stored[3].role, ModelRole::Assistant);
    assert_eq!(message_text(&stored[3].content), "Done writing hello.txt.");
    assert_eq!(agent.store().message_count(session_id).unwrap(), 4);
    assert_eq!(
        agent.store().sequence_values(session_id).unwrap(),
        vec![Some(0), Some(1), Some(2), Some(3)]
    );

    // ---- Approval: exactly one broker request, bound by canonical args_hash ----
    let broker_requests = broker_harness.requests();
    assert_eq!(broker_requests.len(), 1);
    let broker_request = &broker_requests[0];
    assert_eq!(broker_request.tool_name, "Write");
    assert_eq!(broker_request.session_id, session_id);
    assert_eq!(
        broker_request.turn_id.as_deref(),
        Some(result.outcome.turn_id.as_str())
    );
    assert_eq!(
        broker_request.args_hash,
        canonical_args_hash(&broker_request.input)
    );
    assert_eq!(
        broker_request.approval_scope,
        Some(witcode_tools::ApprovalScope::Project)
    );

    // ---- Live listener updates ----
    let recorded = updates
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone();
    let agent_updates = recorded
        .iter()
        .filter(|update| matches!(update, AgentRuntimeUpdate::AgentEvent(_)))
        .count();
    let conversation_updates = recorded
        .iter()
        .filter(|update| matches!(update, AgentRuntimeUpdate::ConversationFrame(_)))
        .count();
    let index_updates = recorded
        .iter()
        .filter(|update| matches!(update, AgentRuntimeUpdate::SessionsIndexFrame(_)))
        .count();
    assert_eq!(agent_updates, result.agent_events.len());
    assert_eq!(conversation_updates, result.conversation_frames.len());
    assert_eq!(index_updates, result.sessions_index_frames.len());
    assert!(conversation_updates > 0);
    assert!(index_updates > 0);
    agent.unsubscribe_updates(listener_id);

    // ---- Provider requests: tool declarations + tool-result feedback ----
    let requests = server.finish().await;
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0].path, "/v1/messages");
    let declared_tools = requests[0].body["tools"]
        .as_array()
        .expect("declared tools");
    let tool_names: Vec<&str> = declared_tools
        .iter()
        .filter_map(|tool| tool["name"].as_str())
        .collect();
    for expected in ["Read", "Write", "Edit", "Bash"] {
        assert!(tool_names.contains(&expected), "missing tool {expected}");
    }
    assert_eq!(
        requests[0].body["messages"][0]["content"],
        json!([{ "type": "text", "text": "Write hello.txt" }])
    );
    let second_messages = requests[1].body["messages"]
        .as_array()
        .expect("second messages");
    assert_eq!(second_messages.len(), 3);
    let tool_result = second_messages[2]["content"]
        .as_array()
        .expect("tool_result blocks")
        .iter()
        .find(|block| block["type"] == json!("tool_result"))
        .expect("tool_result block");
    assert_eq!(tool_result["tool_use_id"], json!("toolu_write_1"));
    assert!(tool_result["content"]
        .as_str()
        .is_some_and(|content| content.contains("File created successfully")));
}

#[tokio::test]
async fn default_deny_broker_fails_closed_and_never_writes_the_file() {
    let dir = tempfile::tempdir().expect("tempdir");
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let session_id = "ses-host-deny";
    let target = workspace.join("denied.txt");
    let target_text = path_text(&target);

    let first_response = anthropic_tool_use_sse(
        &["Trying to write."],
        &[AnthropicToolUse::new(
            "toolu_denied_1",
            "Write",
            json!({ "file_path": target_text, "content": "must not be written\n" }),
        )],
        20,
        8,
    );
    let second_response = anthropic_text_sse(&["I could not write the file."], 25, 6);
    let server = MockServer::spawn(vec![
        sse_response(first_response),
        sse_response(second_response),
    ])
    .await;
    let client = build_provider_client(
        ApiType::AnthropicMessages,
        &server.base_url,
        TEST_MODEL,
        session_id,
    );
    let resolver = Arc::new(StaticProviderResolver::new(
        Arc::new(ProviderAdapter::new(client)),
        TEST_PROVIDER,
        TEST_MODEL,
    ));
    // No UI interaction is wired: the product default broker must deny.
    let agent = build_agent_runtime(
        WitcodePaths::with_base_dir(dir.path()),
        Arc::new(InMemoryRuntime::with_defaults()),
        resolver,
        Arc::new(DenyPermissionBroker),
    );

    let result = agent
        .run_turn(
            AgentTurnRequest::new(workspace.clone(), session_id, "Write denied.txt")
                .with_model(TEST_PROVIDER, TEST_MODEL),
        )
        .await
        .expect("turn completes after the denied tool result is fed back");

    assert!(
        !target.exists(),
        "denied Write must not create the target file"
    );
    assert_eq!(result.outcome.result_type, TurnResultType::Success);
    assert_eq!(result.outcome.response, "I could not write the file.");

    let resolved = result
        .agent_events
        .iter()
        .filter(|event| event.event_type == SessionEventType::PermissionResolved)
        .collect::<Vec<_>>();
    assert_eq!(resolved.len(), 1);
    assert_eq!(resolved[0].payload["decision"], json!("deny"));

    let tool_results = result
        .agent_events
        .iter()
        .filter(|event| event.event_type == SessionEventType::ToolCallResult)
        .collect::<Vec<_>>();
    assert_eq!(tool_results.len(), 1);
    assert_eq!(tool_results[0].payload["result"]["success"], json!(false));
    assert_eq!(
        tool_results[0].payload["result"]["error"]["type"],
        json!("permission_denied")
    );

    let snapshot = result.snapshot.as_ref().expect("V4 snapshot");
    snapshot.validate().expect("valid V4 snapshot");
    let tool_rows = snapshot
        .rows
        .window
        .iter()
        .filter_map(|row| match row {
            ConversationRow::ToolCall(tool) => Some(tool),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(tool_rows.len(), 1);
    assert_eq!(tool_rows[0].tool_call_id, "toolu_denied_1");
    assert_ne!(tool_rows[0].status, ToolCallStatus::Success);
    assert!(tool_rows[0].error.is_some() || tool_rows[0].output.is_some());
}

#[tokio::test]
async fn scripted_broker_denial_also_fails_closed() {
    let dir = tempfile::tempdir().expect("tempdir");
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let session_id = "ses-host-scripted-deny";
    let target = workspace.join("scripted-denied.txt");
    let target_text = path_text(&target);

    let first_response = anthropic_tool_use_sse(
        &[],
        &[AnthropicToolUse::new(
            "toolu_scripted_1",
            "Write",
            json!({ "file_path": target_text, "content": "never\n" }),
        )],
        10,
        5,
    );
    let second_response = anthropic_text_sse(&["Denied as expected."], 10, 4);
    let server = MockServer::spawn(vec![
        sse_response(first_response),
        sse_response(second_response),
    ])
    .await;
    let broker = ManualBrokerHarness::scripted(
        vec![BrokerDecision::Deny(
            "user rejected in host test".to_string(),
        )],
        BrokerDecision::Deny("fallback deny".to_string()),
    );
    let client = build_provider_client(
        ApiType::AnthropicMessages,
        &server.base_url,
        TEST_MODEL,
        session_id,
    );
    let resolver = Arc::new(StaticProviderResolver::new(
        Arc::new(ProviderAdapter::new(client)),
        TEST_PROVIDER,
        TEST_MODEL,
    ));
    let agent = build_agent_runtime(
        WitcodePaths::with_base_dir(dir.path()),
        Arc::new(InMemoryRuntime::with_defaults()),
        resolver,
        broker.broker_trait(),
    );

    let result = agent
        .run_turn(
            AgentTurnRequest::new(workspace.clone(), session_id, "Write it")
                .with_model(TEST_PROVIDER, TEST_MODEL),
        )
        .await
        .expect("turn completes");
    assert!(!target.exists());
    assert_eq!(broker.requests().len(), 1);
    let resolved = result
        .agent_events
        .iter()
        .find(|event| event.event_type == SessionEventType::PermissionResolved)
        .expect("permission resolved event");
    assert_eq!(resolved.payload["decision"], json!("deny"));
    assert_eq!(
        resolved.payload["reason"],
        json!("user rejected in host test")
    );
}

#[tokio::test]
async fn host_default_agent_path_fails_explicitly_without_a_configured_provider() {
    let dir = tempfile::tempdir().expect("tempdir");
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let services =
        HostServices::with_options(HostOptions::new(WitcodePaths::with_base_dir(dir.path())))
            .expect("host services");

    let error = services
        .agent
        .run_turn(AgentTurnRequest::new(
            workspace.clone(),
            "ses-host-no-provider",
            "hello",
        ))
        .await
        .expect_err("no configured provider must fail explicitly");
    let message = error.to_string();
    assert!(!message.is_empty());
    assert!(
        message.contains("provider") || message.contains("model"),
        "unexpected error: {message}"
    );
    assert!(std::fs::read_dir(&workspace).unwrap().next().is_none());
}
