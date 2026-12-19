//! Cold-start V4 conversation projection restore.
//!
//! Simulates a desktop restart by running turns through one `ServiceHarness`,
//! dropping the whole host (and therefore the in-memory V4 runtime), then
//! opening a fresh harness over the same data directory. Subscribing to the
//! persisted session must deliver a conversation snapshot whose rows contain
//! the historical user/assistant messages and tool call rows.

mod common;

use std::time::Duration;

use common::mock_server::{
    anthropic_text_sse, anthropic_tool_use_sse, sse_response, AnthropicToolUse, MockServer,
};
use common::{args, call_json, recv_json, text_provider_resolver, ServiceHarness, TestDir};
use serde_json::{json, Value as Json};

fn text_of(value: &Json) -> String {
    value.to_string()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn restart_restores_history_rows_including_tool_calls() {
    let dir = TestDir::new("projection-restore");
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let ws = workspace.to_string_lossy().to_string();
    let session_id = "ses-projection-restore";
    let tool_target = workspace.join("restored.txt");

    // Turn 1: plain assistant text. Turn 2: one denied tool call (default
    // fail-closed broker) followed by the model's closing text.
    let server = MockServer::spawn(vec![
        sse_response(anthropic_text_sse(&["restart ", "reply"], 20, 6)),
        sse_response(anthropic_tool_use_sse(
            &["trying the tool."],
            &[AnthropicToolUse::new(
                "toolu_restore_1",
                "Write",
                json!({
                    "file_path": tool_target.to_string_lossy(),
                    "content": "must stay denied\n"
                }),
            )],
            20,
            8,
        )),
        sse_response(anthropic_text_sse(&["tool ", "denied as expected"], 25, 6)),
    ])
    .await;

    let resolver = text_provider_resolver(&server.base_url, session_id);
    {
        let harness = ServiceHarness::new(&dir, Some(resolver)).await;
        let channel = harness.agent();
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
        let created = call_json(
            &channel,
            "createSession",
            json!({
                "workspacePath": ws,
                "sessionId": session_id,
                "mode": "build",
                "model": {"providerId": common::TEST_PROVIDER, "modelId": common::TEST_MODEL}
            }),
        )
        .await;
        assert_eq!(
            created.pointer("/session/sessionId").and_then(Json::as_str),
            Some(session_id)
        );

        let first = call_json(
            &channel,
            "sendPrompt",
            json!({
                "workspacePath": ws,
                "sessionId": session_id,
                "content": "restart hello"
            }),
        )
        .await;
        assert_eq!(first["accepted"], json!(true));

        let second = call_json(
            &channel,
            "sendPrompt",
            json!({
                "workspacePath": ws,
                "sessionId": session_id,
                "content": "write restored.txt"
            }),
        )
        .await;
        assert_eq!(second["accepted"], json!(true));
        assert!(
            !tool_target.exists(),
            "the default broker must deny the historical tool call"
        );

        // Keep the mock server expectation honest: both turns hit the provider.
        let captured = server.finish().await;
        assert_eq!(captured.len(), 3, "one request per scripted response");

        // Wait until both turns have been persisted and completed. `sendPrompt`
        // only acknowledges the turn; the background task still writes events
        // and messages afterwards, and the session database must not be reopened
        // while that writer is active.
        let mut completed = 0;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
        while completed < 2 {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            assert!(
                !remaining.is_zero(),
                "timed out waiting for both turns to complete (saw {completed})"
            );
            let payload = recv_json(&mut session_sub, remaining)
                .await
                .expect("session event before turn.completed");
            if payload["type"] == json!("session.event")
                && payload.pointer("/event/type") == Some(&json!("turn.completed"))
            {
                completed += 1;
            }
        }
        wait_until_session_db_writable(&dir).await;
    }
    // `harness` (and its in-memory V4 runtime) is dropped here: process restart.

    let restarted = ServiceHarness::new(&dir, None).await;
    let channel = restarted.agent();
    let _ = call_json(&channel, "helloConversationV4", json!({})).await;
    let _ = chan_call_initialize(&channel).await;

    let mut frame_sub = channel
        .listen(
            "onDynamicConversationFrame",
            args(vec![json!({"workspacePath": ws})]),
        )
        .await
        .expect("listen conversation frames");

    let ack = call_json(
        &channel,
        "subscribeConversationV4",
        json!({
            "workspacePath": ws,
            "sessionId": session_id,
            "connectionId": "conn-restart",
            "clientMode": "desktop-continuous"
        }),
    )
    .await;
    assert_eq!(ack["ack"]["mode"], json!("snapshot"));

    let initial = recv_json(&mut frame_sub, Duration::from_secs(10))
        .await
        .expect("initial conversation frame after restart");
    assert_eq!(initial["kind"], json!("complete"));
    assert_eq!(
        initial.pointer("/frame/payload/kind"),
        Some(&json!("snapshot")),
        "a cold session must be restored before subscribing: {initial}"
    );
    let snapshot = &initial["frame"]["payload"]["snapshot"];
    assert_eq!(snapshot["sessionId"], json!(session_id));
    let rows = snapshot["rows"]["window"]
        .as_array()
        .expect("snapshot rows window");
    assert!(
        !rows.is_empty(),
        "restored conversation snapshot must not be empty: {snapshot}"
    );
    let blob = text_of(snapshot);
    assert!(
        blob.contains("restart hello"),
        "historical user message missing from restored snapshot: {blob}"
    );
    assert!(
        blob.contains("restart reply"),
        "historical assistant message missing from restored snapshot: {blob}"
    );
    assert!(
        blob.contains("toolu_restore_1") && blob.contains("Write"),
        "historical tool call missing from restored snapshot: {blob}"
    );
    let restored_seq = snapshot["seq"].as_i64().unwrap_or(0);
    assert!(
        restored_seq > 0,
        "restored snapshot seq must advance past zero: {snapshot}"
    );

    // Row-range queries use the same restored projection and must expose the
    // history without needing another live turn.
    let rows_range = call_json(
        &channel,
        "conversationRowsRangeV4",
        json!({"workspacePath": ws, "sessionId": session_id, "limit": 100}),
    )
    .await;
    let range_blob = text_of(&rows_range);
    assert!(rows_range["rows"].is_array(), "rows: {rows_range}");
    assert!(
        range_blob.contains("restart hello")
            && range_blob.contains("restart reply")
            && range_blob.contains("toolu_restore_1"),
        "rows range should expose restored history: {range_blob}"
    );
    assert!(
        rows_range["atSeq"].as_i64().unwrap_or(0) >= restored_seq,
        "rows range watermark {} should cover restored seq {restored_seq}",
        rows_range["atSeq"]
    );

    // Subscribing again must not duplicate rows or reset the watermark.
    let again = call_json(
        &channel,
        "subscribeConversationV4",
        json!({
            "workspacePath": ws,
            "sessionId": session_id,
            "connectionId": "conn-restart-2",
            "clientMode": "desktop-continuous"
        }),
    )
    .await;
    assert_eq!(again["ack"]["mode"], json!("snapshot"));
    let second_frame = recv_json(&mut frame_sub, Duration::from_secs(10))
        .await
        .expect("second conversation snapshot");
    let second_snapshot = &second_frame["frame"]["payload"]["snapshot"];
    assert_eq!(second_snapshot["seq"], json!(restored_seq));
    assert_eq!(
        second_snapshot["rows"]["window"].as_array().map(Vec::len),
        Some(rows.len()),
        "re-subscribing must not replay rows twice"
    );
}

/// Waits until the session SQLite database accepts a write transaction again.
/// Startup migrations use a fixed 25ms busy timeout, so the restarted host must
/// not race the previous harness's background turn writer.
async fn wait_until_session_db_writable(dir: &TestDir) {
    let paths = witcode_host::WitcodePaths::with_base_dir(dir.path().join("data"));
    let db_path = paths.session_db_path();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    loop {
        let writable = match rusqlite::Connection::open(&db_path) {
            Ok(conn) => {
                let _ = conn.busy_timeout(Duration::from_millis(0));
                conn.execute_batch("BEGIN IMMEDIATE; ROLLBACK;").is_ok()
            }
            Err(_) => false,
        };
        if writable {
            return;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "session database stayed locked after the turns completed"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

async fn chan_call_initialize(channel: &witcode_rpc::Channel) -> Result<Json, witcode_rpc::Error> {
    use common::args;
    let result = channel
        .call(
            "initializeConversationV4",
            args(vec![json!({
                "kind": "clientHello",
                "protocolVersion": 3,
                "clientId": "restart-test-client",
                "appVersion": "4.2.0",
                "clientKind": "desktop",
                "capabilities": {"workflowRunDeltas": true}
            })]),
        )
        .await?;
    Ok(common::to_json(&result))
}
