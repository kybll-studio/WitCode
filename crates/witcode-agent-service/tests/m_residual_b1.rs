//! Residual B1 regression coverage: workspace ownership trust boundaries (F2),
//! workflow runs payload bounds (F5), resident-only / background ownership
//! (F7), token-count output bounds (F8) and legacy goal update timestamps /
//! delete failure rollback (F9).

mod common;

use std::time::Duration;

use common::mock_server::{anthropic_text_sse, sse_response, MockServer};
use common::{
    args, call_json, call_raw, recv_json, text_provider_resolver, ServiceHarness, TestDir,
    TEST_MODEL, TEST_PROVIDER,
};
use serde_json::{json, Value as Json};
use witcode_rpc::Channel;
use witcode_tools::BackgroundCommandSpec;

const MAX_SAFE_TOKEN: u64 = 9_007_199_254_740_991;

async fn create_session(channel: &Channel, workspace: &str, session_id: &str) {
    let created = call_json(
        channel,
        "createSession",
        json!({
            "workspacePath": workspace,
            "sessionId": session_id,
            "mode": "build",
            "model": {"providerId": TEST_PROVIDER, "modelId": TEST_MODEL}
        }),
    )
    .await;
    assert_eq!(
        created.pointer("/session/sessionId").and_then(Json::as_str),
        Some(session_id),
        "createSession failed: {created}"
    );
}

async fn create_session_with_identity(
    channel: &Channel,
    workspace: &str,
    identity: &str,
    session_id: &str,
) {
    let created = call_json(
        channel,
        "createSession",
        json!({
            "workspacePath": workspace,
            "workspaceIdentity": identity,
            "sessionId": session_id,
            "mode": "build",
            "model": {"providerId": TEST_PROVIDER, "modelId": TEST_MODEL}
        }),
    )
    .await;
    assert_eq!(
        created.pointer("/session/sessionId").and_then(Json::as_str),
        Some(session_id),
        "createSession failed: {created}"
    );
}

fn workspace_dirs(dir: &TestDir) -> (std::path::PathBuf, std::path::PathBuf, String, String) {
    let a = dir.path().join("workspace-a");
    let b = dir.path().join("workspace-b");
    std::fs::create_dir_all(&a).expect("create workspace a");
    std::fs::create_dir_all(&b).expect("create workspace b");
    (
        a.clone(),
        b.clone(),
        a.to_string_lossy().to_string(),
        b.to_string_lossy().to_string(),
    )
}

#[allow(clippy::too_many_arguments)]
fn insert_dwf_run(
    conn: &rusqlite::Connection,
    id: &str,
    parent: Option<&str>,
    cwd: &str,
    name: Option<&str>,
    script_text: Option<&str>,
    status: &str,
    result_json: Option<&str>,
    failure_json: Option<&str>,
    time_updated: i64,
) {
    conn.execute(
        "INSERT INTO dwf_run (id, parent_session_id, cwd, name, script_text, script_hash, args_json, tool_call_id, resumed_from, caps_max_concurrency, spent_tokens, status, result_json, failure_json, time_created, time_updated) \
         VALUES (?1, ?2, ?3, ?4, ?5, 'hash', '{}', NULL, NULL, 2, 0, ?6, ?7, ?8, 1000, ?9)",
        rusqlite::params![
            id,
            parent,
            cwd,
            name,
            script_text,
            status,
            result_json,
            failure_json,
            time_updated
        ],
    )
    .expect("insert dwf_run");
}

fn insert_dwf_event(
    conn: &rusqlite::Connection,
    run_id: &str,
    sequence: i64,
    event_type: &str,
    payload: &str,
) {
    conn.execute(
        "INSERT INTO dwf_event (run_id, sequence, type, payload_json, time_created) \
         VALUES (?1, ?2, ?3, ?4, ?5)",
        rusqlite::params![run_id, sequence, event_type, payload, 1000 + sequence],
    )
    .expect("insert dwf_event");
}

// ── F2 / F7: workspace ownership ───────────────────────────────────────────

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cross_workspace_calls_cannot_pollute_or_read_workflow_and_l4_data() {
    let dir = TestDir::new("m-b1-ownership");
    let (_a, _b, ws_a, ws_b) = workspace_dirs(&dir);
    let harness = ServiceHarness::new(&dir, None).await;
    let channel = harness.agent();
    let session_a = "ses-owned-a";
    create_session(&channel, &ws_a, session_a).await;
    let db_path = harness.service.paths().session_db_path();
    {
        let conn = rusqlite::Connection::open(&db_path).expect("open session db");
        insert_dwf_run(
            &conn,
            "run-a",
            Some(session_a),
            &ws_a,
            Some("Owned run"),
            Some("echo owned"),
            "completed",
            Some(r#"{"supersededBy":"run-old"}"#),
            None,
            1000,
        );
        insert_dwf_event(&conn, "run-a", 1, "run_started", r#"{"runId":"run-a"}"#);
    }

    // Every cross-workspace call that used to pre-write the session map must
    // now fail without recording a binding for workspace B.
    let cross_calls: Vec<(&str, Json)> = vec![
        (
            "readSessionMessages",
            json!({"workspacePath": ws_b, "sessionId": session_a}),
        ),
        (
            "readSessionEvents",
            json!({"workspacePath": ws_b, "sessionId": session_a}),
        ),
        (
            "getSessionLifecycle",
            json!({"workspacePath": ws_b, "sessionId": session_a}),
        ),
        (
            "readSession",
            json!({"workspacePath": ws_b, "sessionId": session_a}),
        ),
        (
            "setModel",
            json!({
                "workspacePath": ws_b,
                "sessionId": session_a,
                "model": {"providerId": TEST_PROVIDER, "modelId": TEST_MODEL}
            }),
        ),
        (
            "setMode",
            json!({"workspacePath": ws_b, "sessionId": session_a, "mode": "plan"}),
        ),
        (
            "setThoughtLevel",
            json!({"workspacePath": ws_b, "sessionId": session_a, "thoughtLevel": "high"}),
        ),
        (
            "sendPrompt",
            json!({"workspacePath": ws_b, "sessionId": session_a, "content": "cross"}),
        ),
        (
            "resumeSession",
            json!({"workspacePath": ws_b, "sessionId": session_a}),
        ),
        (
            "closeSession",
            json!({"workspacePath": ws_b, "sessionId": session_a}),
        ),
        (
            "ensureSessionReady",
            json!({"workspacePath": ws_b, "sessionId": session_a}),
        ),
        (
            "stopSessionRuntime",
            json!({"workspacePath": ws_b, "sessionId": session_a}),
        ),
        (
            "restartSessionRuntime",
            json!({"workspacePath": ws_b, "sessionId": session_a}),
        ),
    ];
    for (method, params) in cross_calls {
        let error = call_raw(&channel, method, params)
            .await
            .expect_err("cross-workspace session method must fail");
        assert!(
            error.contains("Session not found"),
            "{method}: unexpected error: {error}"
        );
    }

    // Even an unknown session id must not leave a workspace-B binding behind
    // when the (allowed) fallback path fails at the host.
    let unknown_id = "ses-unknown-polluted";
    let _ = call_raw(
        &channel,
        "readSessionMessages",
        json!({"workspacePath": ws_b, "sessionId": unknown_id}),
    )
    .await;
    let lifecycle_unknown = call_json(
        &channel,
        "getSessionLifecycle",
        json!({"workspacePath": ws_b, "sessionId": unknown_id}),
    )
    .await;
    assert_eq!(lifecycle_unknown, json!(null));
    let _ = call_raw(
        &channel,
        "setModel",
        json!({
            "workspacePath": ws_b,
            "sessionId": unknown_id,
            "model": {"providerId": TEST_PROVIDER, "modelId": TEST_MODEL}
        }),
    )
    .await;

    // Workflow journal and L4 reads must still reject for workspace B.
    for method in [
        "getContextComposition",
        "getTaskTokenUsage",
        "readSessionDebug",
        "listSessionSubagents",
        "conversationWorkflowRunsV4",
    ] {
        let error = call_raw(
            &channel,
            method,
            json!({"workspacePath": ws_b, "sessionId": session_a}),
        )
        .await
        .expect_err("cross-workspace read must fail");
        assert!(
            error.contains("Session not found"),
            "{method}: unexpected error: {error}"
        );
    }
    let events_error = call_raw(
        &channel,
        "conversationWorkflowRunEventsV4",
        json!({"workspacePath": ws_b, "sessionId": session_a, "runId": "run-a"}),
    )
    .await
    .expect_err("cross-workspace workflow events must fail");
    assert!(
        events_error.contains("Workflow run not found"),
        "unexpected error: {events_error}"
    );

    // The same methods from the owning workspace still work.
    let runs = call_json(
        &channel,
        "conversationWorkflowRunsV4",
        json!({"workspacePath": ws_a, "sessionId": session_a}),
    )
    .await;
    let run_list = runs["runs"].as_array().expect("runs array");
    assert_eq!(run_list.len(), 1);
    assert_eq!(run_list[0]["runId"], json!("run-a"));
    let events = call_json(
        &channel,
        "conversationWorkflowRunEventsV4",
        json!({"workspacePath": ws_a, "sessionId": session_a, "runId": "run-a"}),
    )
    .await;
    assert_eq!(events["events"].as_array().map(Vec::len), Some(1));
    for method in [
        "getContextComposition",
        "getTaskTokenUsage",
        "readSessionDebug",
        "listSessionSubagents",
    ] {
        let _ = call_json(
            &channel,
            method,
            json!({"workspacePath": ws_a, "sessionId": session_a}),
        )
        .await;
    }
    let lifecycle = call_json(
        &channel,
        "getSessionLifecycle",
        json!({"workspacePath": ws_a, "sessionId": session_a}),
    )
    .await;
    assert_eq!(lifecycle["sessionId"], json!(session_a));
    let _ = call_raw(
        &channel,
        "readSessionMessages",
        json!({"workspacePath": ws_a, "sessionId": session_a}),
    )
    .await
    .expect("owning workspace can read messages");
    let _ = call_raw(
        &channel,
        "readSessionEvents",
        json!({"workspacePath": ws_a, "sessionId": session_a}),
    )
    .await
    .expect("owning workspace can read events");

    // Unknown sessions fail closed for workflow/L4 reads, including after the
    // failed fallback calls above.
    for method in [
        "getContextComposition",
        "getTaskTokenUsage",
        "readSessionDebug",
        "listSessionSubagents",
        "conversationWorkflowRunsV4",
    ] {
        let error = call_raw(
            &channel,
            method,
            json!({"workspacePath": ws_b, "sessionId": unknown_id}),
        )
        .await
        .expect_err("unknown session must fail closed");
        assert!(
            error.contains("Session not found"),
            "{method}: unexpected error: {error}"
        );
    }
    let unknown_events = call_raw(
        &channel,
        "conversationWorkflowRunEventsV4",
        json!({"workspacePath": ws_b, "sessionId": unknown_id, "runId": "run-a"}),
    )
    .await
    .expect_err("unknown session must fail closed for workflow events");
    assert!(
        unknown_events.contains("Workflow run not found"),
        "unexpected error: {unknown_events}"
    );

    // A soft-deleted session row is not an owning binding: fail closed.
    let deleted_id = "ses-deleted-a";
    create_session(&channel, &ws_a, deleted_id).await;
    {
        let conn = rusqlite::Connection::open(&db_path).expect("open session db");
        conn.execute(
            "UPDATE session SET time_deleted = 1700000000000 WHERE id = ?1",
            rusqlite::params![deleted_id],
        )
        .expect("soft-delete session row");
    }
    for method in [
        "getContextComposition",
        "getTaskTokenUsage",
        "readSessionDebug",
        "listSessionSubagents",
        "conversationWorkflowRunsV4",
    ] {
        let error = call_raw(
            &channel,
            method,
            json!({"workspacePath": ws_a, "sessionId": deleted_id}),
        )
        .await
        .expect_err("deleted session must fail closed");
        assert!(
            error.contains("Session not found"),
            "{method}: unexpected error: {error}"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ownership_checks_workspace_identity_and_normalizes_legacy_paths() {
    let dir = TestDir::new("m-b1-identity");
    let (_a, _b, ws_a, _ws_b) = workspace_dirs(&dir);
    let harness = ServiceHarness::new(&dir, None).await;
    let channel = harness.agent();
    let session_id = "ses-identity-a";
    create_session_with_identity(&channel, &ws_a, "ws-id-a", session_id).await;
    let db_path = harness.service.paths().session_db_path();
    {
        let conn = rusqlite::Connection::open(&db_path).expect("open session db");
        insert_dwf_run(
            &conn,
            "run-identity",
            Some(session_id),
            &ws_a,
            Some("Identity run"),
            None,
            "completed",
            None,
            None,
            1000,
        );
    }

    // Same path + same identity is owned.
    let runs = call_json(
        &channel,
        "conversationWorkflowRunsV4",
        json!({
            "workspacePath": ws_a,
            "workspaceIdentity": "ws-id-a",
            "sessionId": session_id
        }),
    )
    .await;
    assert_eq!(runs["runs"].as_array().map(Vec::len), Some(1));
    let _ = call_json(
        &channel,
        "getTaskTokenUsage",
        json!({
            "workspacePath": ws_a,
            "workspaceIdentity": "ws-id-a",
            "sessionId": session_id
        }),
    )
    .await;

    // Same path but a different identity is rejected everywhere.
    for method in [
        "getContextComposition",
        "getTaskTokenUsage",
        "readSessionDebug",
        "listSessionSubagents",
        "conversationWorkflowRunsV4",
    ] {
        let error = call_raw(
            &channel,
            method,
            json!({
                "workspacePath": ws_a,
                "workspaceIdentity": "ws-id-b",
                "sessionId": session_id
            }),
        )
        .await
        .expect_err("different identity must be rejected");
        assert!(
            error.contains("Session not found"),
            "{method}: unexpected error: {error}"
        );
    }
    let events_error = call_raw(
        &channel,
        "conversationWorkflowRunEventsV4",
        json!({
            "workspacePath": ws_a,
            "workspaceIdentity": "ws-id-b",
            "sessionId": session_id,
            "runId": "run-identity"
        }),
    )
    .await
    .expect_err("different identity must be rejected for events");
    assert!(
        events_error.contains("Workflow run not found"),
        "unexpected error: {events_error}"
    );

    // Missing identity also conflicts with a row bound to an identity.
    let missing_identity = call_raw(
        &channel,
        "conversationWorkflowRunsV4",
        json!({"workspacePath": ws_a, "sessionId": session_id}),
    )
    .await
    .expect_err("missing identity must conflict with identity-bound row");
    assert!(
        missing_identity.contains("Session not found"),
        "unexpected error: {missing_identity}"
    );

    // Legacy rows without workspace_id accept equivalent path spellings
    // (case/separator/trailing-slash/`..` differences on Windows).
    let legacy_id = "ses-legacy-path";
    create_session(&channel, &ws_a, legacy_id).await;
    {
        let conn = rusqlite::Connection::open(&db_path).expect("open session db");
        insert_dwf_run(
            &conn,
            "run-legacy",
            Some(legacy_id),
            &ws_a,
            Some("Legacy run"),
            None,
            "completed",
            None,
            None,
            2000,
        );
    }
    let alt_path = if cfg!(windows) {
        format!("{}\\sub\\..\\", ws_a.to_uppercase())
    } else {
        format!("{ws_a}/sub/../")
    };
    let runs = call_json(
        &channel,
        "conversationWorkflowRunsV4",
        json!({"workspacePath": alt_path, "sessionId": legacy_id}),
    )
    .await;
    assert_eq!(runs["runs"].as_array().map(Vec::len), Some(1));
    let _ = call_json(
        &channel,
        "getTaskTokenUsage",
        json!({"workspacePath": alt_path, "sessionId": legacy_id}),
    )
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn resident_only_and_background_outputs_enforce_workspace_ownership() {
    let dir = TestDir::new("m-b1-resident-bg");
    let (workspace_a, _b, ws_a, ws_b) = workspace_dirs(&dir);
    let harness = ServiceHarness::new(&dir, None).await;
    let channel = harness.agent();
    let session_id = "ses-resident-a";
    create_session(&channel, &ws_a, session_id).await;
    // Materialize the V4 runtime snapshot for the persisted session.
    let _ = call_json(
        &channel,
        "goalSession",
        json!({"workspacePath": ws_a, "sessionId": session_id, "action": "show"}),
    )
    .await;

    let resident = call_json(
        &channel,
        "conversationRowsRangeV4",
        json!({
            "workspacePath": ws_a,
            "sessionId": session_id,
            "residency": "resident-only",
            "limit": 10
        }),
    )
    .await;
    assert!(resident["rows"].is_array(), "resident rows: {resident}");

    let cross = call_raw(
        &channel,
        "conversationRowsRangeV4",
        json!({
            "workspacePath": ws_b,
            "sessionId": session_id,
            "residency": "resident-only",
            "limit": 10
        }),
    )
    .await
    .expect_err("resident-only cross-workspace read must fail");
    assert!(
        cross.contains("Session not found"),
        "unexpected error: {cross}"
    );
    // The rejected cross-workspace call must not poison the map.
    let resident_again = call_json(
        &channel,
        "conversationRowsRangeV4",
        json!({
            "workspacePath": ws_a,
            "sessionId": session_id,
            "residency": "resident-only",
            "limit": 10
        }),
    )
    .await;
    assert!(resident_again["rows"].is_array());

    let missing = call_raw(
        &channel,
        "conversationRowsRangeV4",
        json!({
            "workspacePath": ws_a,
            "sessionId": "ses-resident-missing",
            "residency": "resident-only",
            "limit": 10
        }),
    )
    .await
    .expect_err("unknown resident-only session must fail");
    assert_eq!(
        missing,
        "session is not resident: ses-resident-missing (proto.sessionNotResident)"
    );

    // Background output: same workspace works, cross workspace is unavailable.
    let bg_session = "ses-bg-a";
    create_session(&channel, &ws_a, bg_session).await;
    let (program, program_args) = if cfg!(windows) {
        (
            "cmd".to_string(),
            vec!["/C".to_string(), "echo owner-bg-output".to_string()],
        )
    } else {
        (
            "sh".to_string(),
            vec!["-c".to_string(), "echo owner-bg-output".to_string()],
        )
    };
    let manager = harness.host.agent.background_tasks();
    let spawned = manager
        .spawn_command(BackgroundCommandSpec {
            program,
            args: program_args,
            working_directory: workspace_a.clone(),
            env: Vec::new(),
            command: "echo owner-bg-output".to_string(),
            description: Some("ownership background output".to_string()),
            task_type: "bash".to_string(),
            session_id: Some(bg_session.to_string()),
        })
        .expect("spawn background command");
    let work_id = spawned.task_id.clone();
    for _ in 0..200 {
        if manager
            .snapshot(&work_id)
            .map(|snapshot| snapshot.finished)
            .unwrap_or(false)
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    let cross_output = call_json(
        &channel,
        "backgroundBashOutputV4",
        json!({
            "workspacePath": ws_b,
            "sessionId": bg_session,
            "workId": work_id
        }),
    )
    .await;
    assert_eq!(cross_output["kind"], json!("unavailable"), "{cross_output}");
    assert_eq!(cross_output["code"], json!("session_mismatch"));

    let same_output = call_json(
        &channel,
        "backgroundBashOutputV4",
        json!({
            "workspacePath": ws_a,
            "sessionId": bg_session,
            "workId": work_id
        }),
    )
    .await;
    assert_eq!(same_output["kind"], json!("output"), "{same_output}");
    assert!(same_output["output"]
        .as_str()
        .unwrap_or("")
        .contains("owner-bg-output"));
}

// ── F5: workflow runs payload bounds ───────────────────────────────────────

fn huge_json_payload(key: &str) -> String {
    let mut payload = String::with_capacity(8 * 1024 * 1024 + 64);
    payload.push_str("{\"");
    payload.push_str(key);
    payload.push_str("\":\"");
    payload.push_str(&"x".repeat(8 * 1024 * 1024));
    payload.push_str("\"}");
    payload
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn workflow_runs_bound_oversized_fields_and_response_budget() {
    let dir = TestDir::new("m-b1-runs-bounds");
    let (_a, _b, ws_a, _ws_b) = workspace_dirs(&dir);
    let harness = ServiceHarness::new(&dir, None).await;
    let channel = harness.agent();
    let session_id = "ses-runs-bounds";
    create_session(&channel, &ws_a, session_id).await;

    let huge_result = huge_json_payload("blob");
    let huge_failure = huge_json_payload("message");
    let huge_script = "s".repeat(8 * 1024 * 1024);
    let db_path = harness.service.paths().session_db_path();
    {
        let conn = rusqlite::Connection::open(&db_path).expect("open session db");
        insert_dwf_run(
            &conn,
            "run-normal",
            Some(session_id),
            &ws_a,
            Some("Normal run"),
            Some("echo normal"),
            "completed",
            Some(r#"{"supersededBy":"run-old"}"#),
            None,
            4000,
        );
        insert_dwf_run(
            &conn,
            "run-big-result",
            Some(session_id),
            &ws_a,
            Some("Big result"),
            Some("echo result"),
            "completed",
            Some(&huge_result),
            None,
            3000,
        );
        insert_dwf_run(
            &conn,
            "run-big-failure",
            Some(session_id),
            &ws_a,
            Some("Big failure"),
            Some("echo failure"),
            "failed",
            None,
            Some(&huge_failure),
            2000,
        );
        insert_dwf_run(
            &conn,
            "run-big-script",
            Some(session_id),
            &ws_a,
            None,
            Some(&huge_script),
            "running",
            None,
            None,
            1000,
        );
    }

    let response = call_json(
        &channel,
        "conversationWorkflowRunsV4",
        json!({"workspacePath": ws_a, "sessionId": session_id, "limit": 10}),
    )
    .await;
    let serialized = serde_json::to_vec(&response).expect("serialize runs response");
    assert!(
        serialized.len() <= 4 * 1024 * 1024,
        "runs response must stay within 4 MiB, got {} bytes",
        serialized.len()
    );
    assert_eq!(response["truncated"], json!(true));
    let runs = response["runs"].as_array().expect("runs array");
    assert_eq!(runs.len(), 4);

    let find = |id: &str| -> Json {
        runs.iter()
            .find(|run| run["runId"] == json!(id))
            .unwrap_or_else(|| panic!("missing run {id}: {runs:?}"))
            .clone()
    };

    let normal = find("run-normal");
    assert!(
        normal.get("truncated").is_none(),
        "normal run must keep its existing shape: {normal}"
    );
    assert_eq!(normal["label"], json!("Normal run"));
    assert_eq!(normal["status"], json!("completed"));
    assert_eq!(normal["updatedAt"], json!(4000));
    assert_eq!(normal["supersededBy"], json!("run-old"));
    assert_eq!(normal["resumable"], json!(false));

    for (id, status) in [
        ("run-big-result", "completed"),
        ("run-big-failure", "errored"),
        ("run-big-script", "running"),
    ] {
        let run = find(id);
        assert_eq!(run["truncated"], json!(true), "{id}: {run}");
        assert_eq!(run["resumable"], json!(false), "{id}: {run}");
        assert_eq!(run["status"], json!(status), "{id}: {run}");
        let size = serde_json::to_vec(&run).expect("serialize run").len();
        assert!(
            size < 64 * 1024,
            "{id}: item escaped bounds with {size} bytes"
        );
    }
    let big_failure = find("run-big-failure");
    assert!(big_failure.get("failureMessage").is_none());
    let big_script = find("run-big-script");
    assert_eq!(
        big_script["label"].as_str().map(str::len),
        Some(160),
        "label must be truncated from the bounded script prefix"
    );
}

// ── F8: token-count outputs bounded by MAX_TOKEN_COUNT ─────────────────────

fn assert_numbers_within_safe_limit(value: &Json, max: u64, path: &str) {
    match value {
        Json::Number(number) => {
            if let Some(value) = number.as_u64() {
                assert!(
                    value <= max,
                    "numeric field {path} exceeds safe limit: {value} > {max}"
                );
            } else if let Some(value) = number.as_i64() {
                assert!(
                    value <= max as i64,
                    "numeric field {path} exceeds safe limit: {value} > {max}"
                );
            }
        }
        Json::Array(items) => {
            for (index, item) in items.iter().enumerate() {
                assert_numbers_within_safe_limit(item, max, &format!("{path}[{index}]"));
            }
        }
        Json::Object(object) => {
            for (key, item) in object {
                assert_numbers_within_safe_limit(item, max, &format!("{path}.{key}"));
            }
        }
        _ => {}
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn token_usage_outputs_are_clamped_to_safe_integer_limit() {
    let dir = TestDir::new("m-b1-token-bounds");
    let (_a, _b, ws_a, _ws_b) = workspace_dirs(&dir);
    let session_id = "ses-token-bounds";
    let server = MockServer::spawn(vec![sse_response(anthropic_text_sse(
        &["huge usage reply"],
        MAX_SAFE_TOKEN,
        MAX_SAFE_TOKEN,
    ))])
    .await;
    let resolver = text_provider_resolver(&server.base_url, session_id);
    let harness = ServiceHarness::new(&dir, Some(resolver)).await;
    let channel = harness.agent();
    create_session(&channel, &ws_a, session_id).await;

    let mut session_sub = channel
        .listen(
            "onDynamicSessionEvent",
            args(vec![json!({
                "workspacePath": ws_a,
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

    let ack = call_json(
        &channel,
        "sendConversationCommandV4",
        json!({
            "workspacePath": ws_a,
            "envelope": {
                "commandId": "cmd-token-bounds",
                "type": "sendText",
                "sessionId": session_id,
                "payload": {"text": "trigger huge usage"}
            }
        }),
    )
    .await;
    assert_eq!(ack["status"], json!("accepted"), "{ack}");

    let deadline = tokio::time::Instant::now() + Duration::from_secs(25);
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        assert!(
            !remaining.is_zero(),
            "timed out waiting for turn.completed with huge usage"
        );
        let payload = recv_json(&mut session_sub, remaining)
            .await
            .expect("session event before turn.completed");
        if payload["type"] == json!("session.event")
            && payload.pointer("/event/type") == Some(&json!("turn.completed"))
        {
            break;
        }
    }

    let usage = call_json(
        &channel,
        "getTaskTokenUsage",
        json!({"workspacePath": ws_a, "sessionId": session_id}),
    )
    .await;
    assert_numbers_within_safe_limit(&usage, MAX_SAFE_TOKEN, "usage");
    assert_eq!(usage["totalTokens"], json!(MAX_SAFE_TOKEN), "{usage}");
    assert_eq!(usage["inputTokens"], json!(MAX_SAFE_TOKEN), "{usage}");
    assert_eq!(usage["outputTokens"], json!(MAX_SAFE_TOKEN), "{usage}");

    let debug = call_json(
        &channel,
        "readSessionDebug",
        json!({"workspacePath": ws_a, "sessionId": session_id}),
    )
    .await;
    assert_numbers_within_safe_limit(&debug, MAX_SAFE_TOKEN, "debug");
    assert_eq!(debug["cache"]["totalInputTokens"], json!(MAX_SAFE_TOKEN));
    assert_eq!(debug["cache"]["totalCacheReadTokens"], json!(0));

    let composition = call_json(
        &channel,
        "getContextComposition",
        json!({"workspacePath": ws_a, "sessionId": session_id}),
    )
    .await;
    assert_numbers_within_safe_limit(&composition, MAX_SAFE_TOKEN, "composition");
    assert_eq!(
        composition["composition"]["providerInputTokens"],
        json!(MAX_SAFE_TOKEN),
        "{composition}"
    );
    assert_eq!(
        composition["composition"]["providerContextTokens"],
        json!(MAX_SAFE_TOKEN),
        "{composition}"
    );

    let _ = server.finish().await;
}

// ── F9: legacy goal timestamp + clear delete failure ───────────────────────

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn legacy_goal_keeps_original_updated_at_and_clear_failure_preserves_state() {
    let dir = TestDir::new("m-b1-goal-legacy");
    let (_a, _b, ws_a, _ws_b) = workspace_dirs(&dir);
    let harness = ServiceHarness::new(&dir, None).await;
    let channel = harness.agent();
    let session_id = "ses-goal-legacy";
    create_session(&channel, &ws_a, session_id).await;

    let _ = call_json(
        &channel,
        "goalSession",
        json!({
            "workspacePath": ws_a,
            "sessionId": session_id,
            "action": "set",
            "objective": "Legacy goal timestamp"
        }),
    )
    .await;
    let db_path = harness.service.paths().session_db_path();
    let goal_row = |conn: &rusqlite::Connection| -> (String, i64) {
        conn.query_row(
            "SELECT status, updated_at FROM witcode_agent_goals WHERE session_id = ?1",
            rusqlite::params![session_id],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?)),
        )
        .expect("goal row")
    };
    let original_updated_at = {
        let conn = rusqlite::Connection::open(&db_path).expect("open session db");
        let (status, updated_at) = goal_row(&conn);
        assert_eq!(status, "active");
        assert!(updated_at > 0);
        conn.execute(
            "DELETE FROM witcode_agent_goals WHERE session_id = ?1",
            rusqlite::params![session_id],
        )
        .expect("delete persisted row to simulate legacy goal");
        updated_at
    };

    // Show must not create a DB row and must keep the original goal visible.
    let show = call_json(
        &channel,
        "goalSession",
        json!({"workspacePath": ws_a, "sessionId": session_id, "action": "show"}),
    )
    .await;
    assert!(
        show["response"]
            .as_str()
            .unwrap_or("")
            .contains("Legacy goal timestamp"),
        "show: {show}"
    );
    {
        let conn = rusqlite::Connection::open(&db_path).expect("open session db");
        let count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM witcode_agent_goals WHERE session_id = ?1",
                rusqlite::params![session_id],
                |row| row.get(0),
            )
            .expect("count goals");
        assert_eq!(count, 0, "show must not create a persisted goal row");
    }

    // Pause persists the legacy original timestamp (never `0`).
    let pause = call_json(
        &channel,
        "goalSession",
        json!({"workspacePath": ws_a, "sessionId": session_id, "action": "pause"}),
    )
    .await;
    assert!(pause["response"].as_str().unwrap_or("").contains("paused"));
    {
        let conn = rusqlite::Connection::open(&db_path).expect("open session db");
        assert_eq!(goal_row(&conn), ("paused".to_string(), original_updated_at));
    }

    // A persisted row with `updated_at = 0` is also repaired from the preserved
    // projection timestamp instead of writing another `0`.
    {
        let conn = rusqlite::Connection::open(&db_path).expect("open session db");
        conn.execute(
            "UPDATE witcode_agent_goals SET status = 'active', updated_at = 0 WHERE session_id = ?1",
            rusqlite::params![session_id],
        )
        .expect("simulate zero-updated legacy row");
    }
    let _ = call_json(
        &channel,
        "goalSession",
        json!({"workspacePath": ws_a, "sessionId": session_id, "action": "pause"}),
    )
    .await;
    {
        let conn = rusqlite::Connection::open(&db_path).expect("open session db");
        assert_eq!(goal_row(&conn), ("paused".to_string(), original_updated_at));
        conn.execute(
            "UPDATE witcode_agent_goals SET status = 'active' WHERE session_id = ?1",
            rusqlite::params![session_id],
        )
        .expect("restore active row");
    }
    let snapshot = harness
        .host
        .v4_runtime
        .snapshot(session_id)
        .await
        .expect("v4 snapshot");
    assert_eq!(
        snapshot.goal.as_ref().expect("goal").status,
        witcode_v4::snapshot::GoalStatus::Paused
    );
    // Resume via RPC so the projection is active again before delete failure.
    let _ = call_json(
        &channel,
        "goalSession",
        json!({"workspacePath": ws_a, "sessionId": session_id, "action": "resume"}),
    )
    .await;
    let snapshot = harness
        .host
        .v4_runtime
        .snapshot(session_id)
        .await
        .expect("v4 snapshot");
    assert_eq!(
        snapshot.goal.as_ref().expect("goal").status,
        witcode_v4::snapshot::GoalStatus::Active
    );

    // Delete failure: clear must report the error and leave snapshot + row intact.
    {
        let conn = rusqlite::Connection::open(&db_path).expect("open session db");
        conn.execute_batch(
            "CREATE TRIGGER fail_goal_delete BEFORE DELETE ON witcode_agent_goals \
             BEGIN SELECT RAISE(ABORT, 'simulated goal delete failure'); END;",
        )
        .expect("create delete trigger");
    }
    let clear_failure = call_raw(
        &channel,
        "goalSession",
        json!({"workspacePath": ws_a, "sessionId": session_id, "action": "clear"}),
    )
    .await
    .expect_err("delete failure must be reported");
    assert!(
        clear_failure.contains("deleting persisted goal failed"),
        "unexpected error: {clear_failure}"
    );
    let snapshot = harness
        .host
        .v4_runtime
        .snapshot(session_id)
        .await
        .expect("v4 snapshot");
    assert_eq!(
        snapshot.goal.as_ref().expect("goal").status,
        witcode_v4::snapshot::GoalStatus::Active,
        "failed clear must not change the projection"
    );
    {
        let conn = rusqlite::Connection::open(&db_path).expect("open session db");
        assert_eq!(goal_row(&conn), ("active".to_string(), original_updated_at));
        conn.execute_batch("DROP TRIGGER fail_goal_delete;")
            .expect("drop delete trigger");
    }

    let cleared = call_json(
        &channel,
        "goalSession",
        json!({"workspacePath": ws_a, "sessionId": session_id, "action": "clear"}),
    )
    .await;
    assert_eq!(cleared["response"], json!("Goal cleared."));
    let snapshot = harness
        .host
        .v4_runtime
        .snapshot(session_id)
        .await
        .expect("v4 snapshot");
    assert!(snapshot.goal.is_none());
    {
        let conn = rusqlite::Connection::open(&db_path).expect("open session db");
        let count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM witcode_agent_goals WHERE session_id = ?1",
                rusqlite::params![session_id],
                |row| row.get(0),
            )
            .expect("count goals");
        assert_eq!(count, 0);
    }
}
