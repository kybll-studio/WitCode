//! End-to-end off-peak execution controller tests over the real service
//! channel + host runtime + tasks-index.sqlite.

mod common;

use std::path::Path;
use std::time::Duration;

use common::mock_server::{
    anthropic_text_sse, delayed_sse_response, sse_response, MockServer, SseChunk,
};
use common::{
    args, call_json, call_raw, recv_json, text_provider_resolver, ServiceHarness, TestDir,
    TEST_MODEL, TEST_PROVIDER,
};
use serde_json::{json, Value as Json};
use witcode_storage::sqlite::tasks_index::{TasksIndexDatabase, TasksIndexOptions};

const PROMPT: &str = "Summarize the workspace";

fn ensure_tasks_db(db_path: &Path) {
    TasksIndexDatabase::open(db_path, TasksIndexOptions::default())
        .expect("migrate tasks-index.sqlite");
}

fn insert_off_peak_task(
    db_path: &Path,
    task_id: &str,
    ticket_id: &str,
    session_id: &str,
    workspace_path: &str,
    workspace_identity: Option<&str>,
    now: i64,
) {
    let conn = rusqlite::Connection::open(db_path).expect("open tasks-index");
    conn.busy_timeout(Duration::from_secs(2))
        .expect("busy timeout");
    let workspace_key = workspace_identity.unwrap_or(workspace_path);
    let model_selection = json!({"providerId": TEST_PROVIDER, "modelId": TEST_MODEL}).to_string();
    conn.execute(
        "INSERT INTO off_peak_tasks (
            off_peak_task_id, server_ticket_id, title, conversation_id, session_id, prompt,
            permission_mode, model, model_selection, workspace_key, workspace_path,
            workspace_identity, status, queued_at, schedulable, created_at, updated_at
         ) VALUES (
            ?1, ?2, 'Off-peak task', ?3, ?4, ?5, 'build', ?6, ?7, ?8, ?9, ?10, 'queued',
            ?11, 1, ?11, ?11
         )",
        rusqlite::params![
            task_id,
            ticket_id,
            format!("conv-{task_id}"),
            session_id,
            PROMPT,
            TEST_MODEL,
            model_selection,
            workspace_key,
            workspace_path,
            workspace_identity,
            now,
        ],
    )
    .expect("insert off_peak_tasks row");
}

#[derive(Debug)]
struct TaskRow {
    status: String,
    failure_reason: Option<String>,
    session_id: Option<String>,
    conversation_id: Option<String>,
    ticket_id: Option<String>,
    ended_at: Option<i64>,
}

fn read_task_row(db_path: &Path, task_id: &str) -> TaskRow {
    let conn = rusqlite::Connection::open(db_path).expect("open tasks-index");
    conn.busy_timeout(Duration::from_secs(2))
        .expect("busy timeout");
    conn.query_row(
        "SELECT status, failure_reason, session_id, conversation_id, server_ticket_id, ended_at \
         FROM off_peak_tasks WHERE off_peak_task_id = ?1",
        rusqlite::params![task_id],
        |row| {
            Ok(TaskRow {
                status: row.get(0)?,
                failure_reason: row.get(1)?,
                session_id: row.get(2)?,
                conversation_id: row.get(3)?,
                ticket_id: row.get(4)?,
                ended_at: row.get(5)?,
            })
        },
    )
    .expect("read off_peak_tasks row")
}

async fn wait_task_status(db_path: &Path, task_id: &str, expected: &str) -> TaskRow {
    for _ in 0..250 {
        let row = read_task_row(db_path, task_id);
        if row.status == expected {
            return row;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!(
        "timed out waiting for task {task_id} status {expected}; last row: {:?}",
        read_task_row(db_path, task_id)
    );
}

fn assert_lifecycle_event_shape(event: &Json, expected_type: &str) {
    let object = event.as_object().expect("lifecycle event object");
    assert!(
        event.get("workspaceKey").is_none(),
        "strict lifecycle events must not include workspaceKey: {event}"
    );
    assert_eq!(
        event.get("type").and_then(Json::as_str),
        Some(expected_type),
        "unexpected lifecycle event type: {event}"
    );
    assert!(event
        .get("sessionId")
        .and_then(Json::as_str)
        .is_some_and(|value| !value.is_empty()));
    assert!(event
        .get("executionId")
        .and_then(Json::as_str)
        .is_some_and(|value| value.starts_with("offpeak_")));
    assert!(event
        .get("offPeakTaskId")
        .and_then(Json::as_str)
        .is_some_and(|value| !value.is_empty()));
    let mut allowed = vec!["sessionId", "executionId", "offPeakTaskId", "type"];
    match expected_type {
        "state_changed" => {
            allowed.push("state");
            assert!(matches!(
                event.get("state").and_then(Json::as_str),
                Some("running_idle" | "waiting_ticket" | "completed" | "cancelled")
            ));
        }
        "ticket_needed" => {
            allowed.push("renewalId");
            allowed.push("expiredTicketId");
            assert!(event
                .get("renewalId")
                .and_then(Json::as_i64)
                .is_some_and(|value| value > 0));
            assert!(event
                .get("expiredTicketId")
                .and_then(Json::as_str)
                .is_some_and(|value| !value.is_empty()));
        }
        "ticket_released" => {
            allowed.push("ticketId");
            assert!(event
                .get("ticketId")
                .and_then(Json::as_str)
                .is_some_and(|value| !value.is_empty()));
        }
        "completed" => {
            allowed.push("outcome");
            assert!(matches!(
                event.get("outcome").and_then(Json::as_str),
                Some("succeeded" | "failed" | "stopped")
            ));
        }
        other => panic!("unexpected lifecycle event type: {other}"),
    }
    assert_eq!(
        object.len(),
        allowed.len(),
        "unexpected lifecycle event fields: {event}"
    );
    for key in object.keys() {
        assert!(
            allowed.contains(&key.as_str()),
            "unexpected lifecycle event key {key}: {event}"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn off_peak_task_runs_real_turn_and_emits_workspace_filtered_events() {
    let dir = TestDir::new("offpeak-lifecycle");
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let ws = workspace.to_string_lossy().to_string();
    let other_workspace = dir.path().join("other-workspace");
    std::fs::create_dir_all(&other_workspace).unwrap();
    let other_ws = other_workspace.to_string_lossy().to_string();
    let identity = "remote-offpeak-identity";
    let session_id = "ses-offpeak-lifecycle";
    let task_id = "task-offpeak-lifecycle";
    let ticket_id = "ticket-offpeak-lifecycle";
    let now = 1_700_000_000_000_i64;

    let server = MockServer::spawn(vec![sse_response(anthropic_text_sse(
        &["Off-peak ", "done."],
        25,
        6,
    ))])
    .await;
    let resolver = text_provider_resolver(&server.base_url, session_id);
    let harness = ServiceHarness::new(&dir, Some(resolver)).await;
    harness.host.misc_services.off_peak_task.stop_sync();
    let channel = harness.agent();

    let db_path = harness.service.paths().tasks_index_db_path();
    ensure_tasks_db(&db_path);
    insert_off_peak_task(
        &db_path,
        task_id,
        ticket_id,
        session_id,
        &ws,
        Some(identity),
        now,
    );

    let mut lifecycle_sub = channel
        .listen(
            "onDynamicOffPeakLifecycle",
            args(vec![json!({
                "workspacePath": ws,
                "workspaceIdentity": identity,
            })]),
        )
        .await
        .expect("listen lifecycle");
    let mut other_sub = channel
        .listen(
            "onDynamicOffPeakLifecycle",
            args(vec![json!({"workspacePath": other_ws})]),
        )
        .await
        .expect("listen other workspace lifecycle");

    assert_eq!(harness.service.tick_off_peak_scheduler(now), 1);

    let mut events = Vec::new();
    for _ in 0..4 {
        let event = recv_json(&mut lifecycle_sub, Duration::from_secs(10))
            .await
            .expect("off-peak lifecycle event");
        events.push(event);
    }
    assert_lifecycle_event_shape(&events[0], "state_changed");
    assert_eq!(events[0]["state"], json!("running_idle"));
    assert_eq!(events[0]["sessionId"], json!(session_id));
    assert_eq!(events[0]["offPeakTaskId"], json!(task_id));
    let execution_id = events[0]["executionId"]
        .as_str()
        .expect("executionId")
        .to_string();
    assert_lifecycle_event_shape(&events[1], "state_changed");
    assert_eq!(events[1]["state"], json!("completed"));
    assert_lifecycle_event_shape(&events[2], "ticket_released");
    assert_eq!(events[2]["ticketId"], json!(ticket_id));
    assert_lifecycle_event_shape(&events[3], "completed");
    assert_eq!(events[3]["outcome"], json!("succeeded"));
    for event in &events {
        assert_eq!(event["sessionId"], json!(session_id));
        assert_eq!(event["executionId"], json!(execution_id));
        assert_eq!(event["offPeakTaskId"], json!(task_id));
    }

    let row = wait_task_status(&db_path, task_id, "completed").await;
    assert_eq!(row.failure_reason, None);
    assert_eq!(row.session_id.as_deref(), Some(session_id));
    assert_eq!(row.conversation_id, Some(format!("conv-{task_id}")));
    assert_eq!(row.ticket_id.as_deref(), Some(ticket_id));
    assert!(row.ended_at.is_some());

    assert!(
        recv_json(&mut other_sub, Duration::from_millis(300))
            .await
            .is_none(),
        "wrong workspace subscription must not receive off-peak lifecycle events"
    );

    let requests = server.finish().await;
    assert_eq!(requests.len(), 1, "expected exactly one provider request");
    assert_eq!(requests[0].method, "POST");
    let body = serde_json::to_string(&requests[0].body).expect("serialize request body");
    assert!(
        body.contains(PROMPT),
        "provider request must carry the off-peak prompt: {body}"
    );
    assert!(
        body.contains(TEST_MODEL),
        "provider request must carry the off-peak model selection: {body}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn control_off_peak_execution_v4_validates_params_and_reports_unmatched_execution() {
    let dir = TestDir::new("offpeak-control");
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let ws = workspace.to_string_lossy().to_string();
    let harness = ServiceHarness::new(&dir, None).await;
    harness.host.misc_services.off_peak_task.stop_sync();
    let channel = harness.agent();

    let error = call_raw(
        &channel,
        "controlOffPeakExecutionV4",
        json!({"control": {"action": "cancel", "sessionId": "s", "executionId": "e"}}),
    )
    .await
    .expect_err("missing workspacePath must fail");
    assert!(
        error.contains("workspacePath"),
        "unexpected missing workspace error: {error}"
    );

    let error = call_raw(
        &channel,
        "controlOffPeakExecutionV4",
        json!({"workspacePath": ws}),
    )
    .await
    .expect_err("missing control must fail");
    assert!(
        error.contains("control must be an object"),
        "unexpected missing control error: {error}"
    );

    let error = call_raw(
        &channel,
        "controlOffPeakExecutionV4",
        json!({
            "workspacePath": ws,
            "control": {"action": "replace_ticket", "executionId": "offpeak_x"}
        }),
    )
    .await
    .expect_err("missing sessionId must fail");
    assert!(
        error.contains("control.sessionId"),
        "unexpected missing sessionId error: {error}"
    );

    let error = call_raw(
        &channel,
        "controlOffPeakExecutionV4",
        json!({
            "workspacePath": ws,
            "control": {
                "sessionId": "s",
                "executionId": "offpeak_x",
                "action": "replace_ticket",
                "renewalId": 1,
                "ticketId": "ticket-2",
                "requestAuth": null
            }
        }),
    )
    .await
    .expect_err("null requestAuth must fail");
    assert!(
        error.contains("requestAuth"),
        "unexpected null requestAuth error: {error}"
    );

    let nested = call_json(
        &channel,
        "controlOffPeakExecutionV4",
        json!({
            "workspacePath": ws,
            "control": {"action": "cancel", "sessionId": "s", "executionId": "offpeak_missing"}
        }),
    )
    .await;
    assert_eq!(nested, json!({"accepted": false}));

    let flat = call_json(
        &channel,
        "controlOffPeakExecutionV4",
        json!({
            "workspacePath": ws,
            "action": "cancel",
            "sessionId": "s",
            "executionId": "offpeak_missing"
        }),
    )
    .await;
    assert_eq!(flat, json!({"accepted": false}));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn control_off_peak_execution_v4_cancels_running_execution_and_emits_stopped() {
    let dir = TestDir::new("offpeak-cancel");
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let ws = workspace.to_string_lossy().to_string();
    let identity = "remote-offpeak-cancel-identity";
    let session_id = "ses-offpeak-cancel";
    let task_id = "task-offpeak-cancel";
    let ticket_id = "ticket-offpeak-cancel";
    let now = 1_700_000_000_100_i64;

    let chunks = anthropic_text_sse(&["slow response"], 25, 6);
    let response = delayed_sse_response(
        chunks
            .into_iter()
            .map(|chunk| SseChunk::delayed(chunk, 3_000))
            .collect(),
    );
    let server = MockServer::spawn(vec![response]).await;
    let resolver = text_provider_resolver(&server.base_url, session_id);
    let harness = ServiceHarness::new(&dir, Some(resolver)).await;
    harness.host.misc_services.off_peak_task.stop_sync();
    let channel = harness.agent();

    let db_path = harness.service.paths().tasks_index_db_path();
    ensure_tasks_db(&db_path);
    insert_off_peak_task(
        &db_path,
        task_id,
        ticket_id,
        session_id,
        &ws,
        Some(identity),
        now,
    );

    let mut lifecycle_sub = channel
        .listen(
            "onDynamicOffPeakLifecycle",
            args(vec![json!({
                "workspacePath": ws,
                "workspaceIdentity": identity,
            })]),
        )
        .await
        .expect("listen lifecycle");

    assert_eq!(harness.service.tick_off_peak_scheduler(now), 1);
    let first = recv_json(&mut lifecycle_sub, Duration::from_secs(5))
        .await
        .expect("running_idle event");
    assert_lifecycle_event_shape(&first, "state_changed");
    assert_eq!(first["state"], json!("running_idle"));
    let execution_id = first["executionId"]
        .as_str()
        .expect("executionId")
        .to_string();

    let cancel = json!({
        "workspacePath": ws,
        "workspaceIdentity": identity,
        "control": {
            "action": "cancel",
            "sessionId": session_id,
            "executionId": execution_id,
        }
    });
    let accepted = call_json(&channel, "controlOffPeakExecutionV4", cancel.clone()).await;
    assert_eq!(accepted, json!({"accepted": true}));
    assert_eq!(harness.service.off_peak_execution_count(), 0);

    let mut terminal_events = Vec::new();
    for _ in 0..3 {
        let event = recv_json(&mut lifecycle_sub, Duration::from_secs(5))
            .await
            .expect("terminal off-peak lifecycle event");
        terminal_events.push(event);
    }
    assert_lifecycle_event_shape(&terminal_events[0], "state_changed");
    assert_eq!(terminal_events[0]["state"], json!("cancelled"));
    assert_lifecycle_event_shape(&terminal_events[1], "ticket_released");
    assert_eq!(terminal_events[1]["ticketId"], json!(ticket_id));
    assert_lifecycle_event_shape(&terminal_events[2], "completed");
    assert_eq!(terminal_events[2]["outcome"], json!("stopped"));
    for event in &terminal_events {
        assert_eq!(event["executionId"], json!(execution_id));
        assert_eq!(event["offPeakTaskId"], json!(task_id));
    }

    let row = wait_task_status(&db_path, task_id, "cancelled").await;
    assert_eq!(row.failure_reason, None);
    assert_eq!(row.ticket_id.as_deref(), Some(ticket_id));
    assert!(row.ended_at.is_some());

    let repeat = call_json(&channel, "controlOffPeakExecutionV4", cancel).await;
    assert_eq!(repeat, json!({"accepted": false}));

    server.abort();
    assert!(
        recv_json(&mut lifecycle_sub, Duration::from_millis(200))
            .await
            .is_none(),
        "cancelled execution must not emit late lifecycle events"
    );
}
