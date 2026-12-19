//! G6: `sendConversationCommandV4` `sendText` trusted `botGroupSource`
//! propagation + strict rejection of malformed/invalid values.

mod common;

use std::time::Duration;

use common::mock_server::{anthropic_text_sse, sse_response, MockServer};
use common::{
    args, call_json, call_raw, recv_json, text_provider_resolver, ServiceHarness, TestDir,
    TEST_MODEL, TEST_PROVIDER,
};
use serde_json::{json, Value as Json};

fn valid_bot_group_source() -> Json {
    json!({
        "botId": "bot-1",
        "provider": "feishu",
        "chatId": "chat-1",
        "threadId": "thread-1",
        "authorizationId": "auth-1",
        "senderId": "sender-1",
        "senderName": "Alice",
        "messageId": "msg-1",
        "mentionedBot": true
    })
}

async fn create_legacy_session(channel: &witcode_rpc::Channel, ws: &str, session_id: &str) {
    let created = call_json(
        channel,
        "createSession",
        json!({
            "workspacePath": ws,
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

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn send_text_propagates_bot_group_source_into_turn_intent_and_projection() {
    let dir = TestDir::new("g6-bot-group-source");
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let ws = workspace.to_string_lossy().to_string();
    let session_id = "ses-g6-bot-group-source";

    let server = MockServer::spawn(vec![sse_response(anthropic_text_sse(
        &["bot ", "reply"],
        15,
        5,
    ))])
    .await;
    let resolver = text_provider_resolver(&server.base_url, session_id);
    let harness = ServiceHarness::new(&dir, Some(resolver)).await;
    let channel = harness.agent();
    create_legacy_session(&channel, &ws, session_id).await;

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

    let source = valid_bot_group_source();
    let command_id = "cmd-g6-bot-source";
    let send_ack = call_json(
        &channel,
        "sendConversationCommandV4",
        json!({
            "workspacePath": ws,
            "envelope": {
                "commandId": command_id,
                "type": "sendText",
                "sessionId": session_id,
                "payload": {
                    "text": "hello from bot",
                    "botGroupSource": source
                }
            }
        }),
    )
    .await;
    assert_eq!(send_ack["commandId"], json!(command_id));
    assert_eq!(send_ack["status"], json!("accepted"));
    assert_eq!(send_ack["result"]["type"], json!("inputAccepted"));

    let mut events: Vec<Json> = Vec::new();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(25);
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        assert!(
            !remaining.is_zero(),
            "timed out waiting for turn.completed; events so far: {events:?}"
        );
        let payload = recv_json(&mut session_sub, remaining)
            .await
            .expect("session event before turn.completed");
        assert_eq!(payload["type"], json!("session.event"));
        let event = payload["event"].clone();
        let done = event["type"] == json!("turn.completed");
        events.push(event);
        if done {
            break;
        }
    }

    assert!(
        events
            .iter()
            .any(|event| event["type"] == json!("turn.started")),
        "turn.started event missing: {events:?}"
    );

    // The host writes `turn_started.intent.{sourceCommandId,botGroupSource}`
    // into the V4 projection; the snapshot user-input row must expose both
    // (trusted input intent survives for topic authorization and restore).
    let snapshot = harness
        .service
        .v4_runtime()
        .snapshot(session_id)
        .await
        .expect("v4 snapshot");
    let snapshot_value = serde_json::to_value(&snapshot).expect("snapshot json");
    let rows = snapshot_value
        .pointer("/rows/window")
        .and_then(Json::as_array)
        .unwrap_or_else(|| panic!("missing rows window: {snapshot_value}"));
    let row = rows
        .iter()
        .find(|row| {
            row["kind"] == json!("userInput") && row["sourceCommandId"] == json!(command_id)
        })
        .unwrap_or_else(|| panic!("missing user input row for {command_id}: {snapshot_value}"));
    assert_eq!(row["botGroupSource"]["botId"], json!("bot-1"));
    assert_eq!(row["botGroupSource"]["provider"], json!("feishu"));
    assert_eq!(row["botGroupSource"]["chatId"], json!("chat-1"));
    assert_eq!(row["botGroupSource"]["threadId"], json!("thread-1"));
    assert_eq!(row["botGroupSource"]["authorizationId"], json!("auth-1"));
    assert_eq!(row["botGroupSource"]["messageId"], json!("msg-1"));
    assert_eq!(row["text"], json!("hello from bot"));

    let captured = server.finish().await;
    assert_eq!(captured.len(), 1, "one provider request for the turn");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn invalid_bot_group_source_is_rejected_with_invalid_params_before_side_effects() {
    let dir = TestDir::new("g6-bot-group-source-invalid");
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let ws = workspace.to_string_lossy().to_string();
    let session_id = "ses-g6-bot-group-source-invalid";

    let harness = ServiceHarness::new(&dir, None).await;
    let channel = harness.agent();
    create_legacy_session(&channel, &ws, session_id).await;

    let valid = valid_bot_group_source();
    let mut unknown_field = valid.clone();
    unknown_field["unexpectedField"] = json!(true);
    let mut empty_chat_id = valid.clone();
    empty_chat_id["chatId"] = json!("");
    let mut missing_required = valid.clone();
    missing_required
        .as_object_mut()
        .unwrap()
        .remove("messageId");
    let mut whitespace_chat_id = valid.clone();
    whitespace_chat_id["chatId"] = json!("   ");
    let mut whitespace_bot_id = valid.clone();
    whitespace_bot_id["botId"] = json!("\t\n ");
    let mut missing_thread_id = valid.clone();
    missing_thread_id
        .as_object_mut()
        .unwrap()
        .remove("threadId");
    let mut missing_authorization_id = valid.clone();
    missing_authorization_id
        .as_object_mut()
        .unwrap()
        .remove("authorizationId");
    let mut whitespace_authorization_id = valid.clone();
    whitespace_authorization_id["authorizationId"] = json!("   ");
    let mut oversized_content_parts = valid.clone();
    oversized_content_parts["contentParts"] = json!([{
        "type": "text",
        "text": "x".repeat(300_000)
    }]);
    let mut topic_messages = Vec::new();
    for index in 0..100 {
        topic_messages.push(json!({
            "id": format!("topic-msg-{index}"),
            "chatId": "chat-1",
            "threadId": "thread-1",
            "padding": "y".repeat(4_000)
        }));
    }
    let mut oversized_topic_context = valid.clone();
    oversized_topic_context["topicContext"] = json!({
        "checkpoint": "msg-1",
        "hasGap": false,
        "messages": topic_messages
    });

    let mut cases: Vec<(&str, &str, Json)> = vec![
        (
            "cmd-g6-missing-required",
            "sendText",
            json!({"text": "hi", "botGroupSource": missing_required}),
        ),
        (
            "cmd-g6-unknown-field",
            "sendText",
            json!({"text": "hi", "botGroupSource": unknown_field}),
        ),
        (
            "cmd-g6-bad-provider",
            "sendText",
            json!({
                "text": "hi",
                "botGroupSource": {
                    "botId": "bot-1",
                    "provider": "telegram",
                    "chatId": "chat-1",
                    "threadId": "thread-1",
                    "authorizationId": "auth-1",
                    "senderId": "sender-1",
                    "senderName": "Alice",
                    "messageId": "msg-1"
                }
            }),
        ),
        (
            "cmd-g6-semantic-invalid",
            "sendText",
            json!({"text": "hi", "botGroupSource": empty_chat_id}),
        ),
        (
            "cmd-g6-whitespace-chat-id",
            "sendText",
            json!({"text": "hi", "botGroupSource": whitespace_chat_id}),
        ),
        (
            "cmd-g6-whitespace-bot-id",
            "sendText",
            json!({"text": "hi", "botGroupSource": whitespace_bot_id}),
        ),
        (
            "cmd-g6-missing-thread-id",
            "sendText",
            json!({"text": "hi", "botGroupSource": missing_thread_id}),
        ),
        (
            "cmd-g6-missing-authorization-id",
            "sendText",
            json!({"text": "hi", "botGroupSource": missing_authorization_id}),
        ),
        (
            "cmd-g6-whitespace-authorization-id",
            "sendText",
            json!({"text": "hi", "botGroupSource": whitespace_authorization_id}),
        ),
        (
            "cmd-g6-oversized-content-parts",
            "sendText",
            json!({"text": "hi", "botGroupSource": oversized_content_parts}),
        ),
        (
            "cmd-g6-oversized-topic-context",
            "sendText",
            json!({"text": "hi", "botGroupSource": oversized_topic_context}),
        ),
        (
            "cmd-g6-explicit-null",
            "sendText",
            json!({"text": "hi", "botGroupSource": null}),
        ),
        (
            "cmd-g6-wrong-type",
            "sendText",
            json!({"text": "hi", "botGroupSource": "feishu"}),
        ),
        (
            "cmd-g6-goal-rejected",
            "sendGoalCommand",
            json!({"text": "goal", "botGroupSource": valid.clone()}),
        ),
        (
            "cmd-g6-compact-rejected",
            "compact",
            json!({"botGroupSource": valid.clone()}),
        ),
    ];

    for (command_id, command_type, payload) in cases.drain(..) {
        let Err(message) = call_raw(
            &channel,
            "sendConversationCommandV4",
            json!({
                "workspacePath": ws,
                "envelope": {
                    "commandId": command_id,
                    "type": command_type,
                    "sessionId": session_id,
                    "payload": payload
                }
            }),
        )
        .await
        else {
            panic!("{command_id} must be rejected");
        };
        assert!(
            message.contains("invalidParams"),
            "{command_id}: expected invalidParams error, got `{message}`"
        );
        assert!(
            message.contains("botGroupSource"),
            "{command_id}: error must name botGroupSource, got `{message}`"
        );
    }

    // createSession.firstInput must not smuggle botGroupSource either; the
    // command is rejected before any session is created.
    let first_input_error = call_raw(
        &channel,
        "sendConversationCommandV4",
        json!({
            "workspacePath": ws,
            "envelope": {
                "commandId": "cmd-g6-create-first-input",
                "type": "createSession",
                "sessionId": null,
                "payload": {
                    "sessionId": "ses-g6-rejected-first-input",
                    "config": {"mode": "build"},
                    "firstInput": {
                        "text": "hello",
                        "botGroupSource": valid.clone()
                    }
                }
            }
        }),
    )
    .await
    .expect_err("createSession.firstInput.botGroupSource must be rejected");
    assert!(
        first_input_error.contains("invalidParams")
            && first_input_error.contains("botGroupSource")
            && first_input_error.contains("firstInput"),
        "unexpected createSession error: {first_input_error}"
    );
    assert!(
        harness
            .service
            .v4_runtime()
            .snapshot("ses-g6-rejected-first-input")
            .await
            .is_none(),
        "rejected createSession must not create a session projection"
    );

    // Rejection happens before session resume / draft promotion / turn spawn:
    // no user-input row is projected and no rejected origin leaks into the
    // snapshot.
    if let Some(snapshot) = harness.service.v4_runtime().snapshot(session_id).await {
        let snapshot_value = serde_json::to_value(&snapshot).expect("snapshot json");
        let rows = snapshot_value
            .pointer("/rows/window")
            .and_then(Json::as_array)
            .cloned()
            .unwrap_or_default();
        for row in &rows {
            let source_command_id = row.get("sourceCommandId").and_then(Json::as_str);
            assert!(
                !source_command_id.is_some_and(|id| id.starts_with("cmd-g6-")),
                "rejected command projected into snapshot: {row}"
            );
            assert!(
                row.get("botGroupSource").is_none(),
                "rejected botGroupSource projected into snapshot: {row}"
            );
        }
    }
}
