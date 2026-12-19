//! Usage observability integration tests.
//!
//! The settings usage panel reads `model_usage` / `turn_usage` / `tool_usage`
//! through `query_app_usage`. These tests drive the real service event
//! pipeline (one live model turn and one direct event injection batch) and
//! assert the rows exist with real values, and that replaying the same events
//! does not double-count.

mod common;

use std::time::Duration;

use chrono::Utc;
use common::mock_server::{anthropic_text_sse, sse_response, MockServer};
use common::{
    args, call_json, call_raw, recv_json, text_provider_resolver, ServiceHarness, TestDir,
    TEST_MODEL, TEST_PROVIDER,
};
use rusqlite::{Connection, OpenFlags};
use serde_json::{json, Value as Json};
use witcode_agent::events::{SessionEvent, SessionEventType};
use witcode_client_services::usage_stats::app_usage::query_app_usage;
use witcode_client_services::usage_stats::UsageRequest;
use witcode_host::WitcodePaths;
use witcode_rpc::Channel;
use witcode_v4::projection::SessionEvent as V4SessionEvent;
use witcode_v4::snapshot::SessionPhase;

const SESSION_ID: &str = "ses-usage-observability";

fn open_session_db(dir: &TestDir) -> Connection {
    let paths = WitcodePaths::with_base_dir(dir.path().join("data"));
    let db_path = paths.session_db_path();
    assert!(
        db_path.is_file(),
        "session db must exist at {}",
        db_path.display()
    );
    let connection = Connection::open_with_flags(
        &db_path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .expect("open session db");
    connection
        .busy_timeout(Duration::from_secs(5))
        .expect("busy timeout");
    connection
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn live_turn_writes_model_and_turn_usage_rows() {
    let dir = TestDir::new("usage-live-turn");
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let ws = workspace.to_string_lossy().to_string();

    let server = MockServer::spawn(vec![sse_response(anthropic_text_sse(
        &["usage ", "reply"],
        25,
        6,
    ))])
    .await;
    let resolver = text_provider_resolver(&server.base_url, SESSION_ID);
    let harness = ServiceHarness::new(&dir, Some(resolver)).await;
    let channel = harness.agent();

    let created = call_json(
        &channel,
        "createSession",
        json!({
            "workspacePath": ws,
            "sessionId": SESSION_ID,
            "mode": "build",
            "model": {"providerId": TEST_PROVIDER, "modelId": TEST_MODEL}
        }),
    )
    .await;
    assert_eq!(
        created.pointer("/session/sessionId").and_then(Json::as_str),
        Some(SESSION_ID)
    );

    let mut session_sub = channel
        .listen(
            "onDynamicSessionEvent",
            args(vec![json!({
                "workspacePath": ws,
                "sessionId": SESSION_ID,
                "includeSnapshot": true
            })]),
        )
        .await
        .expect("listen session events");
    let snapshot = recv_json(&mut session_sub, Duration::from_secs(5))
        .await
        .expect("session snapshot replay");
    assert_eq!(snapshot["type"], json!("snapshot"));

    let prompt = call_json(
        &channel,
        "sendPrompt",
        json!({
            "workspacePath": ws,
            "sessionId": SESSION_ID,
            "content": "record usage"
        }),
    )
    .await;
    assert_eq!(prompt["accepted"], json!(true));

    let deadline = tokio::time::Instant::now() + Duration::from_secs(25);
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        assert!(!remaining.is_zero(), "timed out waiting for turn.completed");
        let payload = recv_json(&mut session_sub, remaining)
            .await
            .expect("session event before turn.completed");
        if payload["type"] == json!("session.event")
            && payload.pointer("/event/type") == Some(&json!("turn.completed"))
        {
            break;
        }
    }

    let connection = open_session_db(&dir);
    let usage = query_app_usage(&connection, 0, i64::MAX, 0).expect("query app usage");
    assert_eq!(usage.totals.model_request_count, 1.0);
    assert_eq!(usage.totals.model_error_count, 0.0);
    assert_eq!(usage.totals.input_tokens, 25.0);
    assert_eq!(usage.totals.output_tokens, 6.0);
    assert_eq!(usage.totals.total_tokens, 31.0);
    assert_eq!(usage.turn_totals.total_turns, 1.0);
    assert_eq!(usage.turn_totals.total_sessions, 1.0);
    assert_eq!(usage.models.len(), 1);
    assert_eq!(usage.models[0].model_id.as_deref(), Some(TEST_MODEL));

    let (model_status, provider_id, model_id): (String, String, String) = connection
        .query_row(
            "select status, provider_id, model_id from model_usage where session_id = ?1",
            [SESSION_ID],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .expect("model usage row");
    assert_eq!(model_status, "completed");
    assert_eq!(provider_id, TEST_PROVIDER);
    assert_eq!(model_id, TEST_MODEL);

    let (turn_status, requests, tools, tokens, duration, started_at): (
        String,
        i64,
        i64,
        i64,
        i64,
        i64,
    ) = connection
        .query_row(
            "select status, model_request_count, tool_call_count, computed_total_tokens, \
                    duration_ms, started_at \
             from turn_usage where session_id = ?1",
            [SESSION_ID],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                ))
            },
        )
        .expect("turn usage row");
    assert_eq!(
        (turn_status.as_str(), requests, tools, tokens),
        ("completed", 1, 0, 31)
    );
    assert!(duration >= 0);
    assert!(started_at > 1_600_000_000_000);

    // The settings panel path: the same database through the public usage
    // snapshot builder.
    let snapshot = harness
        .host
        .usage_stats_service
        .get_app_usage_snapshot(&UsageRequest::default())
        .await
        .expect("app usage snapshot");
    assert_eq!(snapshot["source"], json!("agent-db"));
    assert!(
        snapshot
            .pointer("/summary/totalTokens")
            .and_then(Json::as_f64)
            .unwrap_or(0.0)
            >= 31.0
    );
    assert!(
        snapshot
            .pointer("/summary/totalTurns")
            .and_then(Json::as_f64)
            .unwrap_or(0.0)
            >= 1.0
    );
    assert!(snapshot["models"].as_array().is_some_and(|models| models
        .iter()
        .any(|model| model["modelId"] == json!(TEST_MODEL))));

    let captured = server.finish().await;
    assert_eq!(captured.len(), 1, "one scripted provider response");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn injected_events_write_tool_and_model_usage_once() {
    let dir = TestDir::new("usage-injected");
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let ws = workspace.to_string_lossy().to_string();
    let harness = ServiceHarness::new(&dir, None).await;
    let channel = harness.agent();

    let created = call_json(
        &channel,
        "createSession",
        json!({
            "workspacePath": ws,
            "sessionId": SESSION_ID,
            "mode": "build",
            "model": {"providerId": TEST_PROVIDER, "modelId": TEST_MODEL}
        }),
    )
    .await;
    assert_eq!(
        created.pointer("/session/sessionId").and_then(Json::as_str),
        Some(SESSION_ID)
    );

    let started_at = Utc::now();
    let started_at_ms = started_at.timestamp_millis();
    let turn_id = "turn-usage".to_string();
    let event = |event_type: SessionEventType, timestamp, payload: Json| {
        SessionEvent::from_value(
            SESSION_ID.to_string(),
            Some(turn_id.clone()),
            event_type,
            "trace-usage",
            0,
            timestamp,
            payload,
        )
    };

    let turn_started = event(
        SessionEventType::TurnStarted,
        started_at,
        json!({"turnNumber": 1, "input": "inject usage"}),
    );
    let model_request = event(
        SessionEventType::ModelRequest,
        started_at,
        json!({
            "messages": [],
            "providerId": TEST_PROVIDER,
            "modelId": TEST_MODEL,
            "querySource": "main_turn"
        }),
    );
    let model_complete = event(
        SessionEventType::ModelComplete,
        started_at,
        json!({
            "content": "hi",
            "stopReason": "end_turn",
            "usage": {"inputTokens": 10, "outputTokens": 5, "totalTokens": 15},
            "querySource": "main_turn",
            "toolCallCount": 1
        }),
    );
    let tool_started = event(
        SessionEventType::ToolCallStarted,
        started_at,
        json!({
            "toolCallId": "toolu-usage-1",
            "toolName": "Read",
            "startedAt": started_at_ms,
            "readOnly": true,
            "sideEffectScope": "none"
        }),
    );
    let tool_result = event(
        SessionEventType::ToolCallResult,
        started_at + chrono::Duration::milliseconds(42),
        json!({
            "toolCallId": "toolu-usage-1",
            "result": {"success": true, "content": "output", "returnedBytes": 6},
            "duration": 42
        }),
    );
    let turn_complete = event(
        SessionEventType::TurnComplete,
        started_at + chrono::Duration::milliseconds(50),
        json!({
            "response": "hi",
            "tokenCount": 15,
            "toolCallCount": 1,
            "duration": 50,
            "resultType": "success"
        }),
    );

    // Replay every event twice: writes must stay idempotent.
    for _ in 0..2 {
        harness
            .service
            .ingest_agent_session_event_for_test(&turn_started);
        harness
            .service
            .ingest_agent_session_event_for_test(&model_request);
        harness
            .service
            .ingest_agent_session_event_for_test(&model_complete);
        harness
            .service
            .ingest_agent_session_event_for_test(&tool_started);
        harness
            .service
            .ingest_agent_session_event_for_test(&tool_result);
        harness
            .service
            .ingest_agent_session_event_for_test(&turn_complete);
    }

    let connection = open_session_db(&dir);
    let usage = query_app_usage(&connection, 0, i64::MAX, 0).expect("query app usage");
    assert_eq!(usage.totals.model_request_count, 1.0);
    assert_eq!(usage.totals.total_tokens, 15.0);
    assert_eq!(usage.tool_totals.tool_call_count, 1.0);
    assert_eq!(usage.tool_totals.tool_error_count, 0.0);
    assert_eq!(usage.turn_totals.total_turns, 1.0);
    assert_eq!(usage.tools.len(), 1);
    assert_eq!(usage.tools[0].tool_name, "Read");
    assert_eq!(usage.tools[0].avg_duration_ms, Some(42.0));

    let (model_rows, model_status, input_tokens): (i64, String, i64) = connection
        .query_row(
            "select count(*), max(status), max(input_tokens) from model_usage",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .expect("model usage rows");
    assert_eq!(
        (model_rows, model_status.as_str(), input_tokens),
        (1, "completed", 10)
    );

    let (tool_rows, tool_status, tool_duration, tool_read_only): (i64, String, i64, i64) =
        connection
            .query_row(
                "select count(*), max(status), max(duration_ms), max(read_only) from tool_usage",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .expect("tool usage rows");
    assert_eq!(
        (tool_rows, tool_status.as_str(), tool_duration),
        (1, "completed", 42)
    );
    assert_eq!(tool_read_only, 1);

    let (turn_rows, turn_status, requests, tools, tokens): (i64, String, i64, i64, i64) =
        connection
            .query_row(
                "select count(*), max(status), max(model_request_count), \
                        max(tool_call_count), max(computed_total_tokens) \
                 from turn_usage",
                [],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                    ))
                },
            )
            .expect("turn usage rows");
    assert_eq!(
        (turn_rows, turn_status.as_str(), requests, tools, tokens),
        (1, "completed", 1, 1, 15)
    );
}

// ── settlement of interrupted turns / retried requests ────────────────────

async fn create_session(channel: &Channel, ws: &str, session_id: &str) {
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

async fn handshake(channel: &Channel, client_id: &str) {
    let hello = call_json(channel, "helloConversationV4", json!({})).await;
    assert_eq!(hello["kind"], json!("hello"));
    let initialized = call_raw(
        channel,
        "initializeConversationV4",
        json!({
            "kind": "clientHello",
            "protocolVersion": 3,
            "clientId": client_id,
            "appVersion": "4.2.0",
            "clientKind": "desktop",
            "capabilities": {"workflowRunDeltas": true}
        }),
    )
    .await;
    assert_eq!(initialized, Ok(Json::Null));
}

async fn dispatch_command(
    channel: &Channel,
    ws: &str,
    command_id: &str,
    command_type: &str,
    session_id: &str,
    payload: Json,
) -> Json {
    call_json(
        channel,
        "sendConversationCommandV4",
        json!({
            "workspacePath": ws,
            "envelope": {
                "commandId": command_id,
                "type": command_type,
                "sessionId": session_id,
                "payload": payload,
            }
        }),
    )
    .await
}

fn event_for(
    session_id: &str,
    turn_id: &str,
    event_type: SessionEventType,
    timestamp: chrono::DateTime<Utc>,
    payload: Json,
) -> SessionEvent {
    SessionEvent::from_value(
        session_id.to_string(),
        Some(turn_id.to_string()),
        event_type,
        "trace-settlement",
        0,
        timestamp,
        payload,
    )
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancelled_turn_cancels_running_tool_usage() {
    let dir = TestDir::new("usage-cancelled-tool");
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let harness = ServiceHarness::new(&dir, None).await;
    let channel = harness.agent();
    create_session(&channel, &workspace.to_string_lossy(), SESSION_ID).await;

    let started_at = Utc::now();
    let turn_id = "turn-cancelled";
    let tool_started_at = started_at.timestamp_millis();
    let turn_finished_at = started_at + chrono::Duration::milliseconds(50);
    let turn_started = event_for(
        SESSION_ID,
        turn_id,
        SessionEventType::TurnStarted,
        started_at,
        json!({"turnNumber": 1, "input": "cancel me"}),
    );
    let tool_started = event_for(
        SESSION_ID,
        turn_id,
        SessionEventType::ToolCallStarted,
        started_at,
        json!({
            "toolCallId": "toolu-cancelled",
            "toolName": "Bash",
            "startedAt": tool_started_at,
            "readOnly": false
        }),
    );
    let turn_complete = event_for(
        SESSION_ID,
        turn_id,
        SessionEventType::TurnComplete,
        turn_finished_at,
        json!({"resultType": "cancelled", "response": "", "duration": 50}),
    );

    for _ in 0..2 {
        harness
            .service
            .ingest_agent_session_event_for_test(&turn_started);
        harness
            .service
            .ingest_agent_session_event_for_test(&tool_started);
        harness
            .service
            .ingest_agent_session_event_for_test(&turn_complete);
    }

    let connection = open_session_db(&dir);
    let (tool_status, tool_completed, tool_duration): (String, i64, i64) = connection
        .query_row(
            "select status, completed_at, duration_ms from tool_usage \
             where session_id = ?1 and tool_call_id = 'toolu-cancelled'",
            [SESSION_ID],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .expect("cancelled tool row");
    let finished_at_ms = turn_finished_at.timestamp_millis();
    assert_eq!(
        (tool_status.as_str(), tool_completed, tool_duration),
        ("cancelled", finished_at_ms, 50),
        "a tool left running when the turn is cancelled must be settled"
    );
    let (turn_status, tool_calls, tool_errors): (String, i64, i64) = connection
        .query_row(
            "select status, tool_call_count, tool_error_count from turn_usage \
             where session_id = ?1 and turn_id = ?2",
            rusqlite::params![SESSION_ID, turn_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .expect("cancelled turn row");
    assert_eq!(
        (turn_status.as_str(), tool_calls, tool_errors),
        ("cancelled", 1, 0)
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn failed_turn_marks_running_tool_usage_error() {
    let dir = TestDir::new("usage-failed-tool");
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let harness = ServiceHarness::new(&dir, None).await;
    let channel = harness.agent();
    create_session(&channel, &workspace.to_string_lossy(), SESSION_ID).await;

    let started_at = Utc::now();
    let turn_id = "turn-failed";
    let failed_at = started_at + chrono::Duration::milliseconds(80);
    let turn_started = event_for(
        SESSION_ID,
        turn_id,
        SessionEventType::TurnStarted,
        started_at,
        json!({"turnNumber": 1, "input": "fail me"}),
    );
    let tool_started = event_for(
        SESSION_ID,
        turn_id,
        SessionEventType::ToolCallStarted,
        started_at,
        json!({
            "toolCallId": "toolu-failed",
            "toolName": "Bash",
            "startedAt": started_at.timestamp_millis(),
            "readOnly": false
        }),
    );
    let turn_error = event_for(
        SESSION_ID,
        turn_id,
        SessionEventType::TurnError,
        failed_at,
        json!({
            "error": {"type": "provider_error", "message": "boom", "retryable": true},
            "turnPhase": "tool"
        }),
    );

    for _ in 0..2 {
        harness
            .service
            .ingest_agent_session_event_for_test(&turn_started);
        harness
            .service
            .ingest_agent_session_event_for_test(&tool_started);
        harness
            .service
            .ingest_agent_session_event_for_test(&turn_error);
    }

    let connection = open_session_db(&dir);
    let (tool_status, tool_completed): (String, i64) = connection
        .query_row(
            "select status, completed_at from tool_usage where tool_call_id = 'toolu-failed'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .expect("failed tool row");
    assert_eq!(
        (tool_status.as_str(), tool_completed),
        ("error", failed_at.timestamp_millis())
    );
    let (turn_status, tool_errors): (String, i64) = connection
        .query_row(
            "select status, tool_error_count from turn_usage where turn_id = ?1",
            [turn_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .expect("failed turn row");
    assert_eq!((turn_status.as_str(), tool_errors), ("error", 1));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn completed_turn_settles_residual_running_tool_usage() {
    let dir = TestDir::new("usage-residual-tool");
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let harness = ServiceHarness::new(&dir, None).await;
    let channel = harness.agent();
    create_session(&channel, &workspace.to_string_lossy(), SESSION_ID).await;

    let started_at = Utc::now();
    let turn_id = "turn-residual";
    let turn_started = event_for(
        SESSION_ID,
        turn_id,
        SessionEventType::TurnStarted,
        started_at,
        json!({"turnNumber": 1, "input": "residual"}),
    );
    let tool_started = event_for(
        SESSION_ID,
        turn_id,
        SessionEventType::ToolCallStarted,
        started_at,
        json!({
            "toolCallId": "toolu-residual",
            "toolName": "Read",
            "startedAt": started_at.timestamp_millis(),
            "readOnly": true
        }),
    );
    let turn_complete = event_for(
        SESSION_ID,
        turn_id,
        SessionEventType::TurnComplete,
        started_at + chrono::Duration::milliseconds(20),
        json!({"resultType": "success", "response": "done", "duration": 20}),
    );

    harness
        .service
        .ingest_agent_session_event_for_test(&turn_started);
    harness
        .service
        .ingest_agent_session_event_for_test(&tool_started);
    harness
        .service
        .ingest_agent_session_event_for_test(&turn_complete);

    let connection = open_session_db(&dir);
    let tool_status: String = connection
        .query_row(
            "select status from tool_usage where tool_call_id = 'toolu-residual'",
            [],
            |row| row.get(0),
        )
        .expect("residual tool row");
    assert_eq!(tool_status, "completed");
}

fn model_request_event(
    session_id: &str,
    turn_id: &str,
    timestamp: chrono::DateTime<Utc>,
) -> SessionEvent {
    event_for(
        session_id,
        turn_id,
        SessionEventType::ModelRequest,
        timestamp,
        json!({
            "messages": [],
            "providerId": TEST_PROVIDER,
            "modelId": TEST_MODEL,
            "querySource": "main_turn"
        }),
    )
}

fn model_error_event(
    session_id: &str,
    turn_id: &str,
    timestamp: chrono::DateTime<Utc>,
) -> SessionEvent {
    event_for(
        session_id,
        turn_id,
        SessionEventType::ModelError,
        timestamp,
        json!({
            "error": {
                "type": "overloaded_error",
                "code": "overloaded",
                "message": "provider overloaded",
                "retryable": true
            },
            "retryable": true
        }),
    )
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn retried_request_records_one_completed_model_usage_row() {
    let dir = TestDir::new("usage-retry-success");
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let harness = ServiceHarness::new(&dir, None).await;
    let channel = harness.agent();
    create_session(&channel, &workspace.to_string_lossy(), SESSION_ID).await;

    let started_at = Utc::now();
    let turn_id = "turn-retry-success";
    let turn_started = event_for(
        SESSION_ID,
        turn_id,
        SessionEventType::TurnStarted,
        started_at,
        json!({"turnNumber": 1, "input": "retry"}),
    );
    let model_request = model_request_event(
        SESSION_ID,
        turn_id,
        started_at + chrono::Duration::milliseconds(1),
    );
    let first_error = model_error_event(
        SESSION_ID,
        turn_id,
        started_at + chrono::Duration::milliseconds(10),
    );
    let second_error = model_error_event(
        SESSION_ID,
        turn_id,
        started_at + chrono::Duration::milliseconds(20),
    );
    let model_complete = event_for(
        SESSION_ID,
        turn_id,
        SessionEventType::ModelComplete,
        started_at + chrono::Duration::milliseconds(30),
        json!({
            "content": "ok",
            "stopReason": "end_turn",
            "usage": {"inputTokens": 10, "outputTokens": 5, "totalTokens": 15},
            "querySource": "main_turn",
            "toolCallCount": 0
        }),
    );
    let turn_complete = event_for(
        SESSION_ID,
        turn_id,
        SessionEventType::TurnComplete,
        started_at + chrono::Duration::milliseconds(40),
        json!({"resultType": "success", "response": "ok", "duration": 40}),
    );

    for _ in 0..2 {
        for event in [
            &turn_started,
            &model_request,
            &first_error,
            &second_error,
            &model_complete,
            &turn_complete,
        ] {
            harness.service.ingest_agent_session_event_for_test(event);
        }
    }

    let connection = open_session_db(&dir);
    let (rows, status, retry_count, attempt_index, input_tokens, output_tokens, raw_usage): (
        i64,
        String,
        i64,
        i64,
        i64,
        i64,
        Option<String>,
    ) = connection
        .query_row(
            "select count(*), max(status), max(retry_count), max(attempt_index), \
                    max(input_tokens), max(output_tokens), max(raw_usage_json) \
             from model_usage",
            [],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                    row.get(6)?,
                ))
            },
        )
        .expect("retried model row");
    assert_eq!(
        (
            rows,
            status.as_str(),
            retry_count,
            attempt_index,
            input_tokens,
            output_tokens
        ),
        (1, "completed", 2, 2, 10, 5),
        "a retried logical request must settle as one completed row"
    );
    assert!(raw_usage.is_some(), "raw usage must survive the retry");

    let usage = query_app_usage(&connection, 0, i64::MAX, 0).expect("query app usage");
    assert_eq!(usage.totals.model_request_count, 1.0);
    assert_eq!(usage.totals.model_error_count, 0.0);
    assert_eq!(usage.totals.total_tokens, 15.0);

    let (turn_requests, turn_retries): (i64, i64) = connection
        .query_row(
            "select model_request_count, model_retry_count from turn_usage where turn_id = ?1",
            [turn_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .expect("retried turn row");
    assert_eq!((turn_requests, turn_retries), (1, 2));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn exhausted_retries_record_one_error_model_usage_row() {
    let dir = TestDir::new("usage-retry-failure");
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let harness = ServiceHarness::new(&dir, None).await;
    let channel = harness.agent();
    create_session(&channel, &workspace.to_string_lossy(), SESSION_ID).await;

    let started_at = Utc::now();
    let turn_id = "turn-retry-failure";
    let turn_started = event_for(
        SESSION_ID,
        turn_id,
        SessionEventType::TurnStarted,
        started_at,
        json!({"turnNumber": 1, "input": "retry fails"}),
    );
    let model_request = model_request_event(
        SESSION_ID,
        turn_id,
        started_at + chrono::Duration::milliseconds(1),
    );
    let first_error = model_error_event(
        SESSION_ID,
        turn_id,
        started_at + chrono::Duration::milliseconds(10),
    );
    let second_error = model_error_event(
        SESSION_ID,
        turn_id,
        started_at + chrono::Duration::milliseconds(20),
    );
    let turn_error = event_for(
        SESSION_ID,
        turn_id,
        SessionEventType::TurnError,
        started_at + chrono::Duration::milliseconds(30),
        json!({
            "error": {"type": "overloaded_error", "code": "overloaded", "message": "boom"},
            "turnPhase": "model"
        }),
    );

    for _ in 0..2 {
        for event in [
            &turn_started,
            &model_request,
            &first_error,
            &second_error,
            &turn_error,
        ] {
            harness.service.ingest_agent_session_event_for_test(event);
        }
    }

    let connection = open_session_db(&dir);
    let (rows, status, retry_count): (i64, String, i64) = connection
        .query_row(
            "select count(*), max(status), max(retry_count) from model_usage",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .expect("exhausted retry row");
    assert_eq!((rows, status.as_str(), retry_count), (1, "error", 2));

    let usage = query_app_usage(&connection, 0, i64::MAX, 0).expect("query app usage");
    assert_eq!(usage.totals.model_request_count, 1.0);
    assert_eq!(usage.totals.model_error_count, 1.0);

    let turn_status: String = connection
        .query_row(
            "select status from turn_usage where turn_id = ?1",
            [turn_id],
            |row| row.get(0),
        )
        .expect("failed turn row");
    assert_eq!(turn_status, "error");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn synthetic_interrupted_settlement_cancels_running_tool_usage() {
    let dir = TestDir::new("usage-synthetic-interrupted");
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let ws = workspace.to_string_lossy().to_string();
    let harness = ServiceHarness::new(&dir, None).await;
    let channel = harness.agent();
    handshake(&channel, "usage-synthetic-client").await;
    create_session(&channel, &ws, SESSION_ID).await;

    // An orphan Running projection + a tool row still running, i.e. what a
    // process killed mid-tool leaves behind.
    let turn_id = "turn_synthetic_1";
    let timestamp = Utc::now().timestamp_millis();
    harness
        .service
        .v4_runtime()
        .ingest_event_auto(V4SessionEvent {
            id: "evt-synthetic-turn-started".to_string(),
            session_id: SESSION_ID.to_string(),
            turn_id: Some(turn_id.to_string()),
            event_type: "turn_started".to_string(),
            timestamp,
            trace_id: "trace-synthetic".to_string(),
            sequence_number: 0,
            payload: json!({
                "input": "interrupted tool turn",
                "turnNumber": 1,
                "inputId": "input-synthetic",
                "messageId": "msg-synthetic",
                "foregroundExecutionId": "fg-synthetic",
                "executionStartedAt": timestamp,
                "mode": "build",
                "planEnabled": false,
            }),
        })
        .await
        .expect("inject synthetic turn_started");
    let tool_started = event_for(
        SESSION_ID,
        turn_id,
        SessionEventType::ToolCallStarted,
        Utc::now(),
        json!({
            "toolCallId": "toolu-synthetic",
            "toolName": "Bash",
            "startedAt": timestamp,
            "readOnly": false
        }),
    );
    harness
        .service
        .ingest_agent_session_event_for_test(&tool_started);

    let ack = dispatch_command(
        &channel,
        &ws,
        "cmd-synthetic-stop",
        "stop",
        SESSION_ID,
        json!({}),
    )
    .await;
    assert_eq!(ack["status"], json!("accepted"), "stop ack: {ack}");

    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let snapshot = harness.service.v4_runtime().snapshot(SESSION_ID).await;
        if snapshot
            .as_ref()
            .is_some_and(|snapshot| snapshot.control.phase == SessionPhase::CompletedInterrupted)
        {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "stop must settle the orphan projection"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    let connection = open_session_db(&dir);
    let (tool_status, tool_completed): (String, i64) = connection
        .query_row(
            "select status, completed_at from tool_usage where tool_call_id = 'toolu-synthetic'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .expect("synthetic tool row");
    assert_eq!(
        tool_status, "cancelled",
        "synthetic Interrupted settlement must cancel the running tool"
    );
    assert!(tool_completed > 0);
    let (turn_status, tool_calls): (String, i64) = connection
        .query_row(
            "select status, tool_call_count from turn_usage where turn_id = ?1",
            [turn_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .expect("synthetic turn row");
    assert_eq!((turn_status.as_str(), tool_calls), ("cancelled", 1));

    // A repeated stop must not move the settlement timestamps or add rows.
    let again = dispatch_command(
        &channel,
        &ws,
        "cmd-synthetic-stop-again",
        "stop",
        SESSION_ID,
        json!({}),
    )
    .await;
    assert_eq!(again["status"], json!("accepted"));
    tokio::time::sleep(Duration::from_millis(150)).await;
    let connection = open_session_db(&dir);
    let (status_after, completed_after, rows): (String, i64, i64) = connection
        .query_row(
            "select max(status), max(completed_at), count(*) from tool_usage \
             where tool_call_id = 'toolu-synthetic'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .expect("synthetic tool row after repeated stop");
    assert_eq!(
        (status_after.as_str(), completed_after, rows),
        ("cancelled", tool_completed, 1)
    );
}
