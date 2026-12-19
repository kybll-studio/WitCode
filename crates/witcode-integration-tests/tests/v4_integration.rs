//! V4 protocol integration: real agent runtime events are bridged into an
//! `InMemoryRuntime` session created via a V4 `createSession` command envelope,
//! consumed through a reserved conversation subscription, projected into
//! snapshot rows, flushed as a deltas topic frame, and reflected in the
//! sessions-index snapshot.

use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::json;

use witcode_agent::runtime::{EventSink, TurnRequest};
use witcode_agent::turn::TurnResultType;
use witcode_agent::types::CollaborationMode;
use witcode_integration_tests::mock_server::{
    anthropic_text_sse, anthropic_tool_use_sse, sse_response, AnthropicToolUse, MockServer,
};
use witcode_integration_tests::provider_adapter::ProviderAdapter;
use witcode_integration_tests::test_support::{
    agent_config, build_provider_client, build_runtime, EventCollector, ManualBrokerHarness,
    TEST_MODEL,
};
use witcode_integration_tests::tools_backend::ToolsBackend;
use witcode_integration_tests::v4_bridge::AgentEventBridge;
use witcode_provider::ApiType;
use witcode_tools::CollaborationMode as ToolsCollaborationMode;
use witcode_v4::command::{parse_command_envelope, CommandAckStatus, CommandResult, CommandType};
use witcode_v4::constants::{conversation_topic, DeliveryProfileName};
use witcode_v4::delta::apply_conversation_deltas;
use witcode_v4::model::SubmissionMode;
use witcode_v4::projection::{ConversationProjection, SessionEvent as V4SessionEvent};
use witcode_v4::rows::{
    AssistantTextState, ConversationRow, ExecutionKind, ToolCallStatus, TurnHeaderOrigin,
    TurnHeaderState,
};
use witcode_v4::runtime::{ConversationSubscribeRequest, InMemoryRuntime, RuntimeFrame};
use witcode_v4::sessions_index::SessionLastOutcome;
use witcode_v4::snapshot::SessionPhase;
use witcode_v4::transport::{ConversationFramePayload, SubscribeMode};
use witcode_v4::wire::TopicFrameDeliveryKind;

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("system clock after epoch")
        .as_millis() as i64
}

fn path_text(path: &std::path::Path) -> String {
    path.to_string_lossy().to_string()
}

#[tokio::test]
async fn agent_turn_events_flow_through_v4_command_topic_projection_and_index() {
    let dir = tempfile::tempdir().expect("tempdir");
    let workspace_dir = dir.path().to_path_buf();
    let workspace_id = "ws-int";
    let session_id = "v4-ses-1";
    let target = workspace_dir.join("v4.txt");
    let target_text = path_text(&target);

    // ---- V4 command envelope validation + createSession ----
    let now = now_ms();
    let create_raw = json!({
        "commandId": "cmd-create-v4",
        "clientId": "client-v4",
        "sessionId": null,
        "issuedAt": now,
        "type": "createSession",
        "payload": {
            "sessionId": session_id,
            "workspaceId": workspace_id,
            "cwd": path_text(&workspace_dir)
        }
    });
    let parsed = parse_command_envelope(create_raw.clone()).expect("valid command envelope");
    assert_eq!(parsed.command_id, "cmd-create-v4");
    assert_eq!(parsed.client_id, "client-v4");
    assert_eq!(parsed.command_type, CommandType::CreateSession);
    assert!(parsed.session_id.is_none());

    let invalid = json!({
        "commandId": "cmd-invalid",
        "clientId": "client-v4",
        "issuedAt": now,
        "type": "createSession",
        "payload": { "workspaceId": workspace_id }
    });
    assert!(
        parse_command_envelope(invalid).is_err(),
        "envelope missing sessionId must be rejected"
    );

    let v4 = InMemoryRuntime::with_defaults();
    v4.ensure_workspace(workspace_id);

    let ack = v4.dispatch_command(create_raw).await;
    assert_eq!(ack.command_id, "cmd-create-v4");
    assert_eq!(ack.status, CommandAckStatus::Accepted);
    match ack.result {
        Some(CommandResult::CreateSession {
            session_id: created_id,
            input,
        }) => {
            assert_eq!(created_id, session_id);
            assert!(input.is_none(), "createSession had no firstInput");
        }
        other => panic!("expected createSession result, got {other:?}"),
    }

    // ---- Reserved conversation subscription: initial snapshot frame ----
    let subscribed = v4
        .subscribe_conversation_reserved(
            ConversationSubscribeRequest::new(session_id, "conn-v4")
                .with_profile(DeliveryProfileName::Continuous),
        )
        .await
        .expect("subscribe reserved");
    assert_eq!(subscribed.mode(), SubscribeMode::Snapshot);
    let subscription_id = subscribed.subscription_id().to_string();
    let reservation = subscribed
        .reservation
        .expect("initial snapshot reservation");
    assert_eq!(reservation.delivery_kind, TopicFrameDeliveryKind::Initial);
    assert_eq!(reservation.subscription_id, subscription_id);
    assert_eq!(reservation.frame.topic, conversation_topic(session_id));
    assert_eq!(reservation.frame.subscription_id, subscription_id);
    assert_eq!(reservation.frame.from_seq, 0);
    reservation.frame.validate().expect("valid snapshot frame");
    let initial_seq = reservation.frame.to_seq;
    let initial_snapshot = match &reservation.frame.payload {
        ConversationFramePayload::Snapshot { snapshot } => snapshot.clone(),
        other => panic!("expected snapshot payload, got {other:?}"),
    };
    assert_eq!(initial_snapshot.session_id, session_id);
    assert_eq!(initial_snapshot.seq, initial_seq);
    assert!(initial_snapshot.rows.window.is_empty());
    assert!(v4
        .commit_conversation_reservation(session_id, &reservation)
        .expect("commit reservation"));

    // ---- Run a real agent turn (mock Anthropic SSE + real tools + approval) ----
    let harness = ManualBrokerHarness::allow_all();
    let backend = Arc::new(ToolsBackend::with_broker(harness.broker_trait()));
    let first = anthropic_tool_use_sse(
        &["I will write v4.txt."],
        &[AnthropicToolUse::new(
            "toolu_v4_1",
            "Write",
            json!({"file_path": target_text, "content": "v4 projection content\n"}),
        )],
        20,
        8,
    );
    let second = anthropic_text_sse(&["Done ", "writing v4.txt."], 30, 6);
    let server = MockServer::spawn(vec![sse_response(first), sse_response(second)]).await;
    let client = build_provider_client(
        ApiType::AnthropicMessages,
        &server.base_url,
        TEST_MODEL,
        session_id,
    );
    let provider = Arc::new(ProviderAdapter::new(client));
    let tools = Arc::new(backend.tool_adapter(
        workspace_dir.clone(),
        workspace_dir.clone(),
        session_id,
        ToolsCollaborationMode::Build,
    ));
    let approval = Arc::new(backend.approval_gate(
        workspace_dir.clone(),
        workspace_dir.clone(),
        ToolsCollaborationMode::Build,
    ));
    let collector = EventCollector::new();
    let sink: Arc<dyn EventSink> = collector.clone();
    let config = agent_config(session_id, &workspace_dir, CollaborationMode::Build);
    let runtime = build_runtime(provider, tools, approval, sink, None, config);

    let outcome = runtime
        .run_turn(TurnRequest::new("Write v4.txt"))
        .await
        .expect("agent turn succeeds");
    assert_eq!(outcome.result_type, TurnResultType::Success);
    assert_eq!(outcome.response, "Done writing v4.txt.");
    assert_eq!(
        std::fs::read_to_string(&target).expect("Write created target"),
        "v4 projection content\n"
    );
    let agent_events = collector.events();
    assert!(!agent_events.is_empty());

    // ---- Bridge agent events to V4 sequence numbers after the snapshot ----
    let mut bridge = AgentEventBridge::after_snapshot(initial_seq);
    let mut v4_events: Vec<V4SessionEvent> = Vec::with_capacity(agent_events.len());
    for event in &agent_events {
        let converted = bridge.convert(event);
        assert_eq!(converted.session_id, session_id);
        assert_eq!(converted.event_type, event.event_type.as_str());
        assert_eq!(converted.session_id, event.session_id);
        v4_events.push(converted);
    }
    let expected_last_seq = initial_seq + agent_events.len() as i64;
    assert_eq!(bridge.next_sequence(), expected_last_seq + 1);
    assert_eq!(
        v4_events.first().map(|event| event.sequence_number),
        Some(initial_seq + 1)
    );
    assert_eq!(
        v4_events.last().map(|event| event.sequence_number),
        Some(expected_last_seq)
    );
    // The bridge fills the upstream `TurnStartedPayload` shape (intent + defaults)
    // that the agent runtime does not emit directly.
    let converted_turn_started = v4_events
        .iter()
        .find(|event| event.event_type == "turn_started")
        .expect("turn_started event bridged");
    assert_eq!(converted_turn_started.payload["inputSource"], "real_user");
    assert_eq!(
        converted_turn_started.payload["inputVisibility"],
        "user-visible"
    );
    assert_eq!(converted_turn_started.payload["executionKind"], "agent");
    assert_eq!(converted_turn_started.payload["intent"]["kind"], "sendText");
    assert_eq!(
        converted_turn_started.payload["intent"]["text"],
        "Write v4.txt"
    );
    assert_eq!(converted_turn_started.payload["intent"]["mode"], "build");
    assert_eq!(
        converted_turn_started.payload["intent"]["planEnabled"],
        false
    );
    let turn_started_message_id = converted_turn_started.payload["messageId"]
        .as_str()
        .map(str::to_string);
    assert!(turn_started_message_id.is_some());

    let mut ingested_deltas = 0usize;
    for event in &v4_events {
        let deltas = v4
            .ingest_event(event.clone())
            .await
            .expect("v4 runtime ingests bridged agent event");
        ingested_deltas += deltas.len();
    }
    assert!(ingested_deltas > 0, "events must project into deltas");

    // ---- Standalone projection: every bridged agent event is handled ----
    // `user_message`, `assistant_message`, `model_request` and `tool_batch_complete`
    // are legacy/telemetry carrier events that upstream V4 explicitly ignores
    // (`product-projection.ts` reduce default `[]`); the corresponding product state
    // is produced by `turn_started`, `model_streaming`/`model_complete` and
    // `tool_call_*`. They are now recognized no-ops instead of "unhandled".
    let mut projection = ConversationProjection::new(initial_snapshot.clone());
    for event in &v4_events {
        projection.project_event(event);
    }
    let unhandled: Vec<&str> = projection
        .unhandled_event_types
        .iter()
        .map(String::as_str)
        .collect();
    assert!(
        unhandled.is_empty(),
        "bridged agent events must all be handled or explicitly no-op: {unhandled:?}"
    );

    // ---- Runtime snapshot assertions ----
    let snapshot = v4
        .snapshot(session_id)
        .await
        .expect("v4 session snapshot after ingest");
    assert_eq!(snapshot.session_id, session_id);
    assert_eq!(snapshot.seq, expected_last_seq);
    assert_eq!(snapshot.control.phase, SessionPhase::CompletedSuccess);
    assert!(snapshot.control.active_works.is_empty());
    assert!(snapshot.pending_interactions.is_empty());
    // `model_complete` projects each model round trip's usage into the session
    // cumulative totals: (20 + 30) input tokens and (8 + 6) output tokens.
    assert_eq!(snapshot.usage.cumulative.input_tokens, 50.0);
    assert_eq!(snapshot.usage.cumulative.output_tokens, 14.0);
    assert_eq!(snapshot.usage.cumulative.cache_read_tokens, 0.0);
    assert_eq!(snapshot.usage.cumulative.cache_write_tokens, 0.0);
    // Agent `ModelCompletePayload` carries `contextWindow: null` and the
    // bridged session has no `session_created` max-token capacity, so the
    // nullable V4 `usage.contextWindow` stays null per the upstream contract
    // (used tokens are still accumulated into `cumulative`).
    assert!(snapshot.usage.context_window.is_none());
    assert_eq!(snapshot.config.mode, "build");
    assert_eq!(snapshot.config.plan_enabled, Some(false));
    snapshot.validate().expect("snapshot valid after ingest");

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
    assert_eq!(turn_headers.len(), 1, "one turn header expected");
    let header = turn_headers[0];
    assert_eq!(header.state, TurnHeaderState::CompletedSuccess);
    assert_eq!(header.history_round_count, Some(2));
    assert_eq!(header.output_tokens, Some(14));
    assert!(header.ended_at.is_some());
    assert_eq!(header.origin, TurnHeaderOrigin::UserInput);
    assert_eq!(header.execution_kind, Some(ExecutionKind::Agent));
    // Agent `TurnStartedPayload` carries no `sourceCommandId`/`clientId` and the bridge
    // refuses to fabricate identities, so these fields stay absent (safe default).
    assert!(header.source_command_id.is_none());

    assert_eq!(
        user_inputs.len(),
        1,
        "turn_started payload creates the only user row (user_message is a no-op)"
    );
    assert_eq!(user_inputs[0].text, "Write v4.txt");
    assert!(user_inputs[0].source_command_id.is_none());
    assert!(user_inputs[0].client_id.is_none());
    assert_eq!(user_inputs[0].mode, Some(SubmissionMode::Build));
    assert_eq!(user_inputs[0].plan_enabled, Some(false));
    assert_eq!(user_inputs[0].base.entity_id, turn_started_message_id);

    assert_eq!(
        assistant_texts.len(),
        2,
        "assistant_message must not duplicate model_streaming text rows"
    );
    assert!(assistant_texts
        .iter()
        .any(|row| row.text == "I will write v4.txt."));
    assert!(assistant_texts
        .iter()
        .any(|row| row.text == "Done writing v4.txt."));
    assert!(assistant_texts
        .iter()
        .all(|row| row.state == AssistantTextState::Complete));
    assert!(assistant_texts
        .iter()
        .all(|row| row.assistant_response_id.is_some() && row.base.entity_id.is_some()));

    assert_eq!(tool_calls.len(), 1);
    let tool = tool_calls[0];
    assert_eq!(tool.tool_call_id, "toolu_v4_1");
    assert_eq!(tool.tool_name, "Write");
    assert_eq!(tool.status, ToolCallStatus::Success);
    assert!(
        tool.started_at.is_some(),
        "tool_call_started must record startedAt from the event timestamp"
    );
    assert!(
        tool.started_at <= tool.ended_at,
        "startedAt must not be after endedAt"
    );
    assert!(tool.ended_at.is_some());
    let tool_output = tool.output.as_ref().expect("tool output recorded");
    assert!(
        tool_output.text.contains("File created successfully"),
        "unexpected tool output: {}",
        tool_output.text
    );
    assert!(tool.error.is_none());
    assert_eq!(
        tool.input
            .as_ref()
            .and_then(|input| input.get("file_path"))
            .and_then(|value| value.as_str()),
        Some(target_text.as_str())
    );

    // ---- Topic flush: deltas frame + replay equivalence ----
    let frame = v4.flush(&subscription_id).expect("buffered deltas frame");
    let RuntimeFrame::Conversation(frame) = frame else {
        panic!("expected conversation runtime frame");
    };
    assert_eq!(frame.topic, conversation_topic(session_id));
    assert_eq!(frame.subscription_id, subscription_id);
    assert_eq!(frame.from_seq, initial_seq);
    assert_eq!(frame.to_seq, snapshot.seq);
    frame.validate().expect("valid deltas frame");
    let ConversationFramePayload::Deltas { deltas } = &frame.payload else {
        panic!("expected deltas payload");
    };
    assert!(!deltas.is_empty());

    let mut replayed = apply_conversation_deltas(initial_snapshot.clone(), deltas);
    replayed.seq = frame.to_seq;
    assert_eq!(replayed.rows.window, snapshot.rows.window);
    assert_eq!(replayed.control.phase, SessionPhase::CompletedSuccess);
    assert_eq!(replayed.config.mode, snapshot.config.mode);
    assert_eq!(replayed.config.plan_enabled, snapshot.config.plan_enabled);
    assert_eq!(replayed.usage.cumulative, snapshot.usage.cumulative);
    assert!(
        v4.flush(&subscription_id).is_none(),
        "no more buffered deltas after flush"
    );

    // ---- Sessions index projection ----
    let index = v4
        .sessions_index_snapshot(workspace_id)
        .await
        .expect("sessions index snapshot");
    assert_eq!(index.workspace_id, workspace_id);
    assert_eq!(index.sessions.len(), 1);
    let summary = &index.sessions[0];
    assert_eq!(summary.session_id, session_id);
    assert_eq!(summary.phase, SessionPhase::CompletedSuccess);
    assert_eq!(summary.last_outcome, Some(SessionLastOutcome::Completed));
    assert_eq!(
        summary.last_assistant_preview.as_deref(),
        Some("Done writing v4.txt.")
    );
}
