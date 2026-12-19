mod common;

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use common::mock_server::{anthropic_text_sse, sse_response, MockServer};
use common::{
    args, call_json, call_raw, recv_json, text_provider_resolver, ServiceHarness, TestDir,
    TEST_MODEL, TEST_PROVIDER,
};
use serde_json::{json, Value as Json};
use witcode_agent_service::WitCodeAgentChannel;
use witcode_rpc::{EventListener, ServerChannel};

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn conversation_v4_main_chain_streams_frames_events_and_persists_history() {
    let dir = TestDir::new("e2e-main");
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let ws = workspace.to_string_lossy().to_string();
    let session_id = "ses-e2e-main";

    let response = anthropic_text_sse(&["Hello ", "native world."], 25, 6);
    let server = MockServer::spawn(vec![sse_response(response)]).await;
    let resolver = text_provider_resolver(&server.base_url, session_id);
    let harness = ServiceHarness::new(&dir, Some(resolver)).await;
    let channel = harness.agent();

    // 1. Handshake.
    let hello = call_json(&channel, "helloConversationV4", json!({})).await;
    assert_eq!(hello["kind"], json!("hello"));
    assert_eq!(hello["protocolVersion"], json!(3));
    assert_eq!(hello["deliveryProfile"], json!("continuous"));
    assert!(hello["connectionId"]
        .as_str()
        .is_some_and(|value| !value.is_empty()));
    let initialized = call_raw(
        &channel,
        "initializeConversationV4",
        json!({
            "kind": "clientHello",
            "protocolVersion": 3,
            "clientId": "test-client",
            "appVersion": "4.2.0",
            "clientKind": "desktop",
            "capabilities": {"workflowRunDeltas": true}
        }),
    )
    .await;
    assert_eq!(initialized, Ok(Json::Null));

    // 2. Create the session through the native session service.
    let created = call_json(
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
    assert_eq!(
        created.pointer("/session/sessionId").and_then(Json::as_str),
        Some(session_id)
    );

    // 3. Subscribe to events before starting the turn.
    let mut frame_sub = channel
        .listen(
            "onDynamicConversationFrame",
            args(vec![json!({"workspacePath": ws})]),
        )
        .await
        .expect("listen conversation frames");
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
    let mut lifecycle_sub = channel
        .listen(
            "onDynamicSessionLifecycle",
            args(vec![json!({"workspacePath": ws})]),
        )
        .await
        .expect("listen session lifecycle");
    let mut context_sub = channel
        .listen(
            "onDynamicContextCompositionChanged",
            args(vec![json!({"workspacePath": ws})]),
        )
        .await
        .expect("listen context composition");

    // Initial snapshot replay for an active session.
    let replay = recv_json(&mut session_sub, Duration::from_secs(5))
        .await
        .expect("session snapshot replay");
    assert_eq!(replay["type"], json!("snapshot"));
    assert_eq!(
        replay
            .pointer("/snapshot/session/sessionId")
            .and_then(Json::as_str),
        Some(session_id)
    );

    // 4. Subscribe to the conversation topic; the initial frame arrives via the frame event.
    let ack = call_json(
        &channel,
        "subscribeConversationV4",
        json!({
            "workspacePath": ws,
            "sessionId": session_id,
            "connectionId": "conn-e2e",
            "clientMode": "desktop-continuous"
        }),
    )
    .await;
    assert_eq!(ack["ack"]["mode"], json!("snapshot"));
    let subscription_id = ack["ack"]["subscriptionId"]
        .as_str()
        .expect("subscriptionId")
        .to_string();
    assert!(!subscription_id.is_empty());
    assert!(ack.get("ack").is_some() && ack.as_object().map(|obj| obj.len()) == Some(1));

    let initial = recv_json(&mut frame_sub, Duration::from_secs(5))
        .await
        .expect("initial conversation frame");
    assert_eq!(initial["kind"], json!("complete"));
    assert_eq!(initial["wireVersion"], json!(3));
    assert_eq!(initial["deliveryKind"], json!("initial"));
    assert_eq!(
        initial["topic"],
        json!(format!("conversation/{session_id}"))
    );
    assert_eq!(initial["subscriptionId"], json!(subscription_id));
    let first_ordinal = initial["logicalFrameOrdinal"].as_i64().expect("ordinal");
    assert!(first_ordinal >= 1);
    assert_eq!(
        initial.pointer("/frame/payload/kind"),
        Some(&json!("snapshot"))
    );
    let mut frames: Vec<Json> = vec![initial];

    // 5. Send a prompt through the V4 command path.
    let command_id = "cmd-e2e-send-1";
    let send_ack = call_json(
        &channel,
        "sendConversationCommandV4",
        json!({
            "workspacePath": ws,
            "envelope": {
                "commandId": command_id,
                "type": "sendText",
                "sessionId": session_id,
                "payload": {"text": "Say hello"}
            }
        }),
    )
    .await;
    assert_eq!(send_ack["commandId"], json!(command_id));
    assert_eq!(send_ack["status"], json!("accepted"));
    assert_eq!(send_ack["result"]["type"], json!("inputAccepted"));
    assert_eq!(send_ack["result"]["delivery"], json!("startNow"));
    assert!(send_ack["result"]["inputId"]
        .as_str()
        .is_some_and(|value| !value.is_empty()));

    // 6. Collect session events until the turn completes.
    let mut events: Vec<Json> = Vec::new();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(25);
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            let types: Vec<_> = events.iter().map(|event| event["type"].clone()).collect();
            panic!("timed out waiting for turn.completed; event types so far: {types:?}");
        }
        let payload = recv_json(&mut session_sub, remaining)
            .await
            .expect("session event before turn.completed");
        assert_eq!(payload["type"], json!("session.event"));
        let event = payload["event"].clone();
        assert_eq!(event["sessionId"], json!(session_id));
        assert!(event["eventId"]
            .as_str()
            .is_some_and(|value| !value.is_empty()));
        assert!(event["seq"].as_i64().is_some_and(|value| value >= 0));
        assert!(event["timestamp"]
            .as_i64()
            .is_some_and(|value| value > 1_600_000_000_000));
        let event_type = event["type"].as_str().unwrap_or("").to_string();
        assert!(
            event_type.contains('.'),
            "session event type must be a dotted protocol type, got `{event_type}`"
        );
        assert!(
            event["payload"].is_object(),
            "payload must be an object: {event}"
        );
        let done = event_type == "turn.completed";
        events.push(event);
        if done {
            break;
        }
    }
    let types: Vec<String> = events
        .iter()
        .filter_map(|event| event["type"].as_str().map(str::to_string))
        .collect();
    assert!(
        types.contains(&"turn.started".to_string()),
        "types: {types:?}"
    );
    assert!(
        types.contains(&"model.streaming".to_string()),
        "types: {types:?}"
    );
    assert!(
        types.contains(&"turn.completed".to_string()),
        "types: {types:?}"
    );
    let started = events
        .iter()
        .find(|event| event["type"] == "turn.started")
        .unwrap();
    assert_eq!(started.pointer("/payload/turnNumber"), Some(&json!(1)));
    assert_eq!(started.pointer("/payload/input"), Some(&json!("Say hello")));
    let streamed_text: String = events
        .iter()
        .filter(|event| event["type"] == "model.streaming")
        .filter_map(|event| event.pointer("/payload/delta").and_then(Json::as_str))
        .collect();
    assert!(
        streamed_text.contains("Hello ") || streamed_text.contains("native world."),
        "streamed text deltas missing: `{streamed_text}`"
    );
    let completed = events
        .iter()
        .find(|event| event["type"] == "turn.completed")
        .unwrap();
    assert_eq!(
        completed.pointer("/payload/resultType"),
        Some(&json!("success"))
    );
    assert_eq!(
        completed.pointer("/payload/response"),
        Some(&json!("Hello native world."))
    );
    assert_eq!(completed.pointer("/payload/toolCallCount"), Some(&json!(0)));
    assert!(completed
        .pointer("/payload/tokenCount")
        .and_then(Json::as_u64)
        .is_some());

    // 7. Drain live conversation frames delivered through onDynamicConversationFrame.
    let mut idle_window = Duration::from_millis(500);
    while let Some(frame) = recv_json(&mut frame_sub, idle_window).await {
        assert_eq!(frame["kind"], json!("complete"));
        assert_eq!(frame["wireVersion"], json!(3));
        assert_eq!(frame["topic"], json!(format!("conversation/{session_id}")));
        assert_eq!(frame["subscriptionId"], json!(subscription_id));
        let ordinal = frame["logicalFrameOrdinal"]
            .as_i64()
            .expect("logicalFrameOrdinal");
        let previous = frames.last().unwrap()["logicalFrameOrdinal"]
            .as_i64()
            .unwrap();
        assert!(
            ordinal > previous,
            "logicalFrameOrdinal must strictly increase: {previous} -> {ordinal}"
        );
        assert!(
            matches!(frame["deliveryKind"].as_str(), Some("online" | "recovery")),
            "unexpected delivery kind: {}",
            frame["deliveryKind"]
        );
        frames.push(frame);
        idle_window = Duration::from_millis(180);
    }
    assert!(
        frames.len() >= 2,
        "expected online delta frames after the initial snapshot, got {} frame(s)",
        frames.len()
    );
    assert!(frames
        .iter()
        .any(|frame| frame.pointer("/frame/payload/kind") == Some(&json!("deltas"))));
    let frames_blob = frames
        .iter()
        .map(Json::to_string)
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        frames_blob.contains("Hello native world.")
            || (frames_blob.contains("Hello ") && frames_blob.contains("native world.")),
        "conversation frames should carry the streamed assistant text"
    );

    // 8. Lifecycle + context composition events.
    let mut lifecycles = Vec::new();
    while let Some(payload) = recv_json(&mut lifecycle_sub, Duration::from_millis(200)).await {
        lifecycles.push(payload);
    }
    assert!(
        lifecycles
            .iter()
            .any(|payload| payload["state"] == "starting" && payload["sessionId"] == session_id),
        "lifecycles: {lifecycles:#?}"
    );
    assert!(
        lifecycles
            .iter()
            .any(|payload| payload["state"] == "ready" && payload["sessionId"] == session_id),
        "lifecycles: {lifecycles:#?}"
    );
    for payload in &lifecycles {
        assert!(payload["generation"].is_i64(), "generation: {payload}");
        assert!(payload["revision"].is_i64(), "revision: {payload}");
        assert!(payload.get("lastError").is_some(), "lastError: {payload}");
    }
    let composition_event = recv_json(&mut context_sub, Duration::from_secs(3))
        .await
        .expect("context composition changed event");
    assert_eq!(composition_event["sessionId"], json!(session_id));
    assert!(composition_event["revision"].as_i64().unwrap_or(-1) >= 0);

    // 9. V4 queries and persisted history.
    let rows = call_json(
        &channel,
        "conversationRowsRangeV4",
        json!({"workspacePath": ws, "sessionId": session_id, "limit": 100}),
    )
    .await;
    assert!(rows["rows"].is_array(), "rows: {rows}");
    assert_eq!(rows["hasMore"], json!(false));
    assert!(rows["atSeq"].as_i64().unwrap_or(0) >= 1);
    let rows_blob = rows.to_string();
    assert!(
        rows_blob.contains("Hello native world."),
        "rows range should expose assistant text: {rows_blob}"
    );
    assert!(
        rows_blob.contains("Say hello"),
        "rows range should expose the user input: {rows_blob}"
    );

    let plans = call_json(
        &channel,
        "conversationPlansV4",
        json!({"workspacePath": ws, "sessionId": session_id}),
    )
    .await;
    assert!(plans["plans"].is_array(), "plans: {plans}");

    let composition = call_json(
        &channel,
        "getContextComposition",
        json!({"workspacePath": ws, "sessionId": session_id}),
    )
    .await;
    assert_eq!(composition["composition"]["sessionId"], json!(session_id));
    assert_eq!(
        composition["composition"]["tokenMethod"],
        json!("estimated")
    );
    let categories = composition["composition"]["categories"]
        .as_array()
        .expect("categories");
    assert_eq!(categories.len(), 11);
    assert!(composition["composition"]["estimatedTokens"]
        .as_u64()
        .is_some_and(|tokens| tokens > 0));
    assert_eq!(
        composition["composition"]["model"]["providerId"],
        json!(TEST_PROVIDER)
    );
    assert_eq!(
        composition["composition"]["model"]["modelId"],
        json!(TEST_MODEL)
    );
    assert_eq!(composition["composition"]["providerInputTokens"], json!(25));
    assert!(composition["composition"]["providerContextTokens"]
        .as_u64()
        .is_some_and(|tokens| tokens >= 31));
    let category_tokens: u64 = categories
        .iter()
        .filter_map(|category| category["tokens"].as_u64())
        .sum();
    assert_eq!(
        Some(category_tokens),
        composition["composition"]["estimatedTokens"].as_u64()
    );
    let messages = categories
        .iter()
        .find(|category| category["id"] == "messages")
        .expect("messages category");
    assert!(messages["tokens"].as_u64().is_some_and(|tokens| tokens > 0));
    assert!(
        categories
            .iter()
            .any(|category| category["id"] == "system_prompt"
                && category["tokens"].as_u64().is_some_and(|tokens| tokens > 0)),
        "system prompt should be accounted: {categories:#?}"
    );

    let usage = call_json(
        &channel,
        "getTaskTokenUsage",
        json!({"workspacePath": ws, "sessionId": session_id}),
    )
    .await;
    assert_eq!(usage["sessionId"], json!(session_id));
    assert!(usage["modelRequestCount"].as_u64().unwrap_or(0) >= 1);
    assert!(usage["inputTokens"].as_u64().unwrap_or(0) >= 25);
    assert!(usage["outputTokens"].as_u64().unwrap_or(0) >= 6);
    assert_eq!(usage["inputBaselineBySource"]["main_turn"], json!(25));
    assert!(usage["totalTokens"].as_u64().unwrap_or(0) >= 31);

    let debug = call_json(
        &channel,
        "readSessionDebug",
        json!({"workspacePath": ws, "sessionId": session_id}),
    )
    .await;
    assert_eq!(debug["sessionId"], json!(session_id));
    let rounds = debug["rounds"].as_array().expect("debug rounds");
    assert!(!rounds.is_empty(), "debug rounds: {debug}");
    let round = &rounds[rounds.len() - 1];
    assert_eq!(round["usage"]["inputTokens"], json!(25));
    assert_eq!(round["usage"]["outputTokens"], json!(6));
    assert_eq!(round["usage"]["totalTokens"], json!(31));
    assert!(round["requestIndex"].as_i64().is_some());
    let network = debug["networkEntries"].as_array().expect("network entries");
    assert!(
        network
            .iter()
            .any(|entry| entry["statusType"] == "model_request_started"),
        "network: {network:#?}"
    );
    assert!(
        network
            .iter()
            .any(|entry| entry["statusType"] == "model_request_completed"),
        "network: {network:#?}"
    );
    assert!(network.iter().all(|entry| {
        entry["requestHeaders"].is_object()
            && entry["responseHeaders"].is_object()
            && entry["requestHeaderCount"].is_number()
            && entry["responseHeaderCount"].is_number()
    }));
    assert_eq!(debug["cache"]["hitRateRequestCount"], json!(1));
    assert_eq!(debug["cache"]["totalInputTokens"], json!(25));
    assert_eq!(debug["cache"]["totalCacheReadTokens"], json!(0));
    assert_eq!(debug["cache"]["hitRate"].as_f64(), Some(0.0));

    let sessions = call_json(&channel, "listSessions", json!({"workspacePath": ws})).await;
    let session_list = sessions
        .as_array()
        .expect("listSessions must return an array");
    assert!(
        session_list
            .iter()
            .any(|item| item.to_string().contains(session_id)),
        "listSessions must include the created session: {sessions}"
    );

    let snapshot = call_json(
        &channel,
        "readSession",
        json!({"workspacePath": ws, "sessionId": session_id}),
    )
    .await;
    assert_eq!(
        snapshot
            .pointer("/session/sessionId")
            .and_then(Json::as_str),
        Some(session_id)
    );

    let messages = call_json(
        &channel,
        "readSessionMessages",
        json!({"workspacePath": ws, "sessionId": session_id}),
    )
    .await;
    let message_list = messages
        .as_array()
        .expect("readSessionMessages must return an array");
    assert!(!message_list.is_empty(), "messages: {messages}");
    let messages_blob = messages.to_string();
    assert!(
        messages_blob.contains("Say hello"),
        "persisted user message should be readable back: {messages_blob}"
    );

    let lifecycle = call_json(
        &channel,
        "getSessionLifecycle",
        json!({"workspacePath": ws, "sessionId": session_id}),
    )
    .await;
    assert_eq!(lifecycle["sessionId"], json!(session_id));
    assert_eq!(lifecycle["state"], json!("ready"));

    // 10. Unsubscribe + close.
    let unsubscribed = call_raw(
        &channel,
        "unsubscribeConversationV4",
        json!({"subscriptionId": subscription_id}),
    )
    .await;
    assert_eq!(unsubscribed, Ok(Json::Null));
    let closed = call_json(
        &channel,
        "closeSession",
        json!({"workspacePath": ws, "sessionId": session_id}),
    )
    .await;
    assert_eq!(closed, json!(true));

    let captured = server.finish().await;
    assert_eq!(
        captured.len(),
        1,
        "the mock provider should receive one request"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn session_event_subscription_replays_then_streams_live_and_cancels() {
    let dir = TestDir::new("e2e-replay");
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let ws = workspace.to_string_lossy().to_string();
    let session_id = "ses-e2e-replay";

    let server = MockServer::spawn(vec![
        sse_response(anthropic_text_sse(&["first reply"], 10, 2)),
        sse_response(anthropic_text_sse(&["second reply"], 12, 3)),
    ])
    .await;
    let resolver = text_provider_resolver(&server.base_url, session_id);
    let harness = ServiceHarness::new(&dir, Some(resolver)).await;
    let channel = harness.agent();

    let created = call_json(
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
    assert_eq!(
        created.pointer("/session/sessionId").and_then(Json::as_str),
        Some(session_id)
    );

    // Turn 1 through the synchronous `sendPrompt` RPC (also covers its result shape).
    let prompt_result = call_json(
        &channel,
        "sendPrompt",
        json!({
            "workspacePath": ws,
            "sessionId": session_id,
            "content": "first prompt"
        }),
    )
    .await;
    assert_eq!(prompt_result["sessionId"], json!(session_id));
    assert_eq!(prompt_result["accepted"], json!(true));
    assert!(prompt_result["stateRevision"].as_i64().is_some());

    // A fresh subscriber receives the snapshot plus replayed persisted events.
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
    let replay_snapshot = recv_json(&mut session_sub, Duration::from_secs(5))
        .await
        .expect("snapshot replay");
    assert_eq!(replay_snapshot["type"], json!("snapshot"));
    let mut replayed: Vec<Json> = Vec::new();
    while let Some(payload) = recv_json(&mut session_sub, Duration::from_millis(300)).await {
        if payload.get("type").and_then(Json::as_str) == Some("session.event") {
            replayed.push(payload["event"].clone());
        }
    }
    assert!(!replayed.is_empty(), "expected replayed persisted events");
    let replay_types: Vec<&str> = replayed
        .iter()
        .filter_map(|event| event["type"].as_str())
        .collect();
    assert!(
        replay_types.contains(&"turn.completed"),
        "replayed types: {replay_types:?}"
    );
    for event in &replayed {
        assert_eq!(event["sessionId"], json!(session_id));
    }
    let replay_max_seq = replayed
        .iter()
        .filter_map(|event| event["seq"].as_i64())
        .max()
        .unwrap_or(0);

    // Turn 2 runs live; the existing subscriber receives newly emitted events.
    let _ = call_json(
        &channel,
        "sendPrompt",
        json!({
            "workspacePath": ws,
            "sessionId": session_id,
            "content": "second prompt"
        }),
    )
    .await;
    let mut live_events: Vec<Json> = Vec::new();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while tokio::time::Instant::now() < deadline {
        let Some(payload) = recv_json(&mut session_sub, Duration::from_millis(250)).await else {
            continue;
        };
        if payload.get("type").and_then(Json::as_str) == Some("session.event") {
            let event = payload["event"].clone();
            assert_eq!(event["sessionId"], json!(session_id));
            assert!(
                event["seq"].as_i64().unwrap_or(-1) >= replay_max_seq,
                "live event seq {} should not precede replay {}",
                event["seq"],
                replay_max_seq
            );
            let is_completed = event["type"] == "turn.completed";
            live_events.push(event);
            if is_completed {
                break;
            }
        }
    }
    assert!(
        live_events
            .iter()
            .any(|event| event["type"] == "turn.completed"),
        "expected live turn.completed, got: {live_events:#?}"
    );
    session_sub.dispose();

    // Cancellation: a direct ServerChannel listener stops receiving after dispose.
    let channel_impl = WitCodeAgentChannel::new(Arc::clone(&harness.service));
    let ctx = Arc::new("test-ctx".to_string());
    let counter = Arc::new(AtomicUsize::new(0));
    let counter_for_listener = Arc::clone(&counter);
    let listener: EventListener = Arc::new(move |_| {
        counter_for_listener.fetch_add(1, Ordering::SeqCst);
    });
    let subscription = ServerChannel::<String>::listen(
        &channel_impl,
        Arc::clone(&ctx),
        "onDynamicSessionLifecycle",
        args(vec![json!({"workspacePath": ws})]),
        listener,
    )
    .expect("listen lifecycle directly");
    assert_eq!(counter.load(Ordering::SeqCst), 0);

    // ensureSessionReady emits `starting` then `ready`.
    let _ = call_json(
        &channel,
        "ensureSessionReady",
        json!({"workspacePath": ws, "sessionId": session_id}),
    )
    .await;
    let wait_deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while counter.load(Ordering::SeqCst) < 2 && tokio::time::Instant::now() < wait_deadline {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let after_live = counter.load(Ordering::SeqCst);
    assert!(
        after_live >= 2,
        "expected lifecycle events before dispose, got {after_live}"
    );

    subscription.dispose();
    let _ = call_json(
        &channel,
        "ensureSessionReady",
        json!({"workspacePath": ws, "sessionId": session_id}),
    )
    .await;
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert_eq!(
        counter.load(Ordering::SeqCst),
        after_live,
        "disposed subscription must not receive further events"
    );

    let captured = server.finish().await;
    assert_eq!(
        captured.len(),
        2,
        "two turns should hit the mock provider twice"
    );
}
