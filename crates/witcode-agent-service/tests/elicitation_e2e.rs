//! End-to-end elicitation flow: a real (mock) provider asks
//! `AskUserQuestion`, the V4 interaction is projected, the renderer resolves it
//! through `resolveInteraction`, and the tool receives the user's answers.

mod common;

use std::time::Duration;

use common::mock_server::{
    anthropic_text_sse, anthropic_tool_use_sse, sse_response, AnthropicToolUse, MockServer,
};
use common::{
    args, call_json, recv_json, text_provider_resolver, ServiceHarness, TestDir, TEST_MODEL,
    TEST_PROVIDER,
};
use serde_json::{json, Value as Json};
use witcode_v4::snapshot::InteractionPayload;

const QUESTION: &str = "Which language should the example use?";

fn ask_user_question_tool_use() -> AnthropicToolUse {
    AnthropicToolUse::new(
        "toolu_ask_1",
        "AskUserQuestion",
        json!({
            "questions": [{
                "question": QUESTION,
                "header": "Language",
                "options": [
                    {"label": "Rust", "description": "Rust implementation"},
                    {"label": "Go", "description": "Go implementation"}
                ]
            }]
        }),
    )
}

async fn wait_for_ask_user_question_interaction(
    service: &witcode_agent_service::WitCodeAgentService,
    session_id: &str,
) -> witcode_v4::snapshot::PendingInteraction {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while tokio::time::Instant::now() < deadline {
        if let Some(snapshot) = service.v4_runtime().snapshot(session_id).await {
            if let Some(pending) = snapshot.pending_interactions.iter().find(|item| {
                matches!(
                    &item.payload,
                    InteractionPayload::UserInput(payload)
                        if payload.tool_name.as_deref() == Some("AskUserQuestion")
                )
            }) {
                return pending.clone();
            }
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("AskUserQuestion interaction never became pending");
}

async fn collect_until_turn_completed(
    subscription: &mut witcode_rpc::EventSubscription,
) -> Vec<Json> {
    let mut events: Vec<Json> = Vec::new();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(25);
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        assert!(
            !remaining.is_zero(),
            "timed out waiting for turn.completed; types: {:?}",
            events
                .iter()
                .map(|event| event["type"].clone())
                .collect::<Vec<_>>()
        );
        let payload = recv_json(subscription, remaining)
            .await
            .expect("session event before turn.completed");
        assert_eq!(payload["type"], json!("session.event"));
        let event = payload["event"].clone();
        let event_type = event["type"].as_str().unwrap_or_default().to_string();
        events.push(event);
        if event_type == "turn.completed" {
            return events;
        }
    }
}

async fn boot_session(
    harness: &ServiceHarness,
    ws: &str,
    session_id: &str,
) -> witcode_rpc::EventSubscription {
    let channel = harness.agent();
    call_json(&channel, "helloConversationV4", json!({})).await;
    call_json(
        &channel,
        "initializeConversationV4",
        json!({
            "kind": "clientHello",
            "protocolVersion": 3,
            "clientId": "elicitation-test-client",
            "appVersion": "4.2.0",
            "clientKind": "desktop",
            "capabilities": {}
        }),
    )
    .await;
    call_json(
        &channel,
        "createSession",
        json!({
            "workspacePath": ws,
            "sessionId": session_id,
            "mode": "build",
            "model": {"providerId": TEST_PROVIDER, "modelId": TEST_MODEL}
        }),
    )
    .await;
    let mut session_sub = channel
        .listen(
            "onDynamicSessionEvent",
            args(vec![json!({
                "workspacePath": ws,
                "sessionId": session_id,
                "includeSnapshot": true
            })]),
        )
        .await
        .expect("listen session events");
    let replay = recv_json(&mut session_sub, Duration::from_secs(5))
        .await
        .expect("session snapshot replay");
    assert_eq!(replay["type"], json!("snapshot"));
    call_json(
        &channel,
        "subscribeConversationV4",
        json!({
            "workspacePath": ws,
            "sessionId": session_id,
            "connectionId": "conn-elicitation",
            "clientMode": "desktop-continuous"
        }),
    )
    .await;
    // Initial conversation frame (snapshot) is irrelevant here, but the
    // subscription itself must exist before the turn starts.
    session_sub
}

async fn send_text(harness: &ServiceHarness, ws: &str, session_id: &str, command_id: &str) {
    let channel = harness.agent();
    let ack = call_json(
        &channel,
        "sendConversationCommandV4",
        json!({
            "workspacePath": ws,
            "envelope": {
                "commandId": command_id,
                "type": "sendText",
                "sessionId": session_id,
                "payload": {"text": "Pick the implementation language"}
            }
        }),
    )
    .await;
    assert_eq!(ack["status"], json!("accepted"), "sendText: {ack}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ask_user_question_accept_resolves_tool_with_answers() {
    let dir = TestDir::new("e2e-elicitation-accept");
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let ws = workspace.to_string_lossy().to_string();
    let session_id = "ses-e2e-elicitation-accept";

    let server = MockServer::spawn(vec![
        sse_response(anthropic_tool_use_sse(
            &["I need a choice."],
            &[ask_user_question_tool_use()],
            30,
            8,
        )),
        sse_response(anthropic_text_sse(&["Using Rust as requested."], 40, 9)),
    ])
    .await;
    let resolver = text_provider_resolver(&server.base_url, session_id);
    let harness = ServiceHarness::with_interactive_broker(&dir, Some(resolver)).await;
    let channel = harness.agent();
    let mut session_sub = boot_session(&harness, &ws, session_id).await;

    send_text(&harness, &ws, session_id, "cmd-elicitation-send-1").await;
    let interaction = wait_for_ask_user_question_interaction(&harness.service, session_id).await;

    // The host bridge normalizes option `value = label` so the projection keeps
    // the structured questions (ElicitationDialog) instead of degrading to a
    // free-text prompt.
    let InteractionPayload::UserInput(user_input) = &interaction.payload else {
        panic!("expected a user-input interaction");
    };
    let questions = user_input.questions.as_ref().expect("projected questions");
    assert_eq!(questions.len(), 1);
    assert_eq!(questions[0].question, QUESTION);
    assert_eq!(questions[0].options.len(), 2);
    assert_eq!(questions[0].options[0].value, "Rust");
    assert_eq!(questions[0].options[0].label, "Rust");
    assert_eq!(
        user_input.tool_call_id.as_deref(),
        Some("toolu_ask_1"),
        "interaction must be bound to the tool call"
    );

    let resolve_ack = call_json(
        &channel,
        "sendConversationCommandV4",
        json!({
            "workspacePath": ws,
            "envelope": {
                "commandId": "cmd-elicitation-resolve-1",
                "type": "resolveInteraction",
                "sessionId": session_id,
                "payload": {
                    "interactionId": interaction.interaction_id,
                    "answer": {
                        "action": "accept",
                        "content": {"answers": {QUESTION: "Rust"}}
                    }
                }
            }
        }),
    )
    .await;
    assert_eq!(resolve_ack["status"], json!("accepted"), "{resolve_ack}");
    assert_eq!(
        resolve_ack.pointer("/result/type"),
        Some(&json!("resolveInteraction"))
    );

    let events = collect_until_turn_completed(&mut session_sub).await;
    let types: Vec<String> = events
        .iter()
        .filter_map(|event| event["type"].as_str().map(str::to_string))
        .collect();
    assert!(
        types
            .iter()
            .any(|event_type| event_type == "permission.resolved"),
        "permission resolution must be projected: {types:?}"
    );
    let completed = events
        .iter()
        .find(|event| event["type"] == "turn.completed")
        .expect("turn.completed");
    assert_eq!(
        completed.pointer("/payload/resultType"),
        Some(&json!("success"))
    );
    assert_eq!(
        completed.pointer("/payload/response"),
        Some(&json!("Using Rust as requested."))
    );
    assert_eq!(
        completed.pointer("/payload/toolCallCount"),
        Some(&json!(1)),
        "the AskUserQuestion tool call must have executed"
    );

    // The tool result fed to the second model round carries the answers.
    let captured = server.finish().await;
    assert_eq!(
        captured.len(),
        2,
        "the ask + follow-up model rounds must both reach the provider"
    );
    let second_round = captured[1].body.to_string();
    assert!(
        second_round.contains("Rust"),
        "second-round messages must include the tool result answers: {second_round}"
    );
    assert!(
        second_round.contains("answered your questions"),
        "the tool result must be the AskUserQuestion answers message: {second_round}"
    );

    let snapshot = harness
        .service
        .v4_runtime()
        .snapshot(session_id)
        .await
        .expect("snapshot");
    assert!(
        snapshot.pending_interactions.is_empty(),
        "resolved interaction must leave no pending state"
    );
    let rows = call_json(
        &channel,
        "conversationRowsRangeV4",
        json!({"workspacePath": ws, "sessionId": session_id, "limit": 100}),
    )
    .await;
    let rows_blob = rows.to_string();
    assert!(
        rows_blob.contains("AskUserQuestion"),
        "tool row must be projected: {rows_blob}"
    );
    assert!(
        rows_blob.contains("Which language") || rows_blob.contains(QUESTION),
        "question text should be visible in the conversation: {rows_blob}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ask_user_question_decline_fails_closed_and_continues() {
    let dir = TestDir::new("e2e-elicitation-decline");
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let ws = workspace.to_string_lossy().to_string();
    let session_id = "ses-e2e-elicitation-decline";

    let server = MockServer::spawn(vec![
        sse_response(anthropic_tool_use_sse(
            &["I need a choice."],
            &[ask_user_question_tool_use()],
            30,
            8,
        )),
        sse_response(anthropic_text_sse(&["Continuing without a choice."], 41, 7)),
    ])
    .await;
    let resolver = text_provider_resolver(&server.base_url, session_id);
    let harness = ServiceHarness::with_interactive_broker(&dir, Some(resolver)).await;
    let channel = harness.agent();
    let mut session_sub = boot_session(&harness, &ws, session_id).await;

    send_text(&harness, &ws, session_id, "cmd-elicitation-send-2").await;
    let interaction = wait_for_ask_user_question_interaction(&harness.service, session_id).await;

    let resolve_ack = call_json(
        &channel,
        "sendConversationCommandV4",
        json!({
            "workspacePath": ws,
            "envelope": {
                "commandId": "cmd-elicitation-resolve-2",
                "type": "resolveInteraction",
                "sessionId": session_id,
                "payload": {
                    "interactionId": interaction.interaction_id,
                    "answer": {"action": "decline"}
                }
            }
        }),
    )
    .await;
    assert_eq!(resolve_ack["status"], json!("accepted"), "{resolve_ack}");

    let events = collect_until_turn_completed(&mut session_sub).await;
    let completed = events
        .iter()
        .find(|event| event["type"] == "turn.completed")
        .expect("turn.completed");
    assert_eq!(
        completed.pointer("/payload/resultType"),
        Some(&json!("success")),
        "a declined elicitation must not fail the whole turn"
    );
    assert_eq!(
        completed.pointer("/payload/response"),
        Some(&json!("Continuing without a choice."))
    );

    let captured = server.finish().await;
    assert_eq!(captured.len(), 2);
    let second_round = captured[1].body.to_string();
    assert!(
        second_round.contains("denied") || second_round.contains("Declined"),
        "the tool result must report the denial: {second_round}"
    );

    let snapshot = harness
        .service
        .v4_runtime()
        .snapshot(session_id)
        .await
        .expect("snapshot");
    assert!(snapshot.pending_interactions.is_empty());
}
