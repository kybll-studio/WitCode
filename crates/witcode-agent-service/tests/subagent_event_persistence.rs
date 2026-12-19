//! Persistence and cold-start replay for host-originated subagent events.
//!
//! `subagent_spawned` / `subagent_stopped` / `subagent_message` are projected
//! into V4 by the host runtime and then delivered to the service's runtime
//! update listener. The service must persist them into
//! `witcode_agent_session_events`, keep them off the strict legacy
//! `session.event` bus, and replay them back into the V4 projection on cold
//! start.

mod common;

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use common::{
    args, call_json, call_raw, recv_json, to_json, ServiceHarness, TestDir, TEST_MODEL,
    TEST_PROVIDER,
};
use serde_json::{json, Value as Json};
use tokio::sync::mpsc;
use witcode_agent::events::{SessionEvent as AgentSessionEvent, SessionEventType};
use witcode_agent_service::WitCodeAgentService;
use witcode_rpc::{Channel, EventListener, EventSubscription, Value};
use witcode_v4::projection::SessionEvent as V4SessionEvent;
use witcode_v4::rows::{ConversationRow, SubagentRow, SubagentStatus};
use witcode_v4::snapshot::{
    ConversationSnapshot, EndedSubagentStatus, RunningSubagentStatus, SubagentProjectionState,
};

// ── channel / projection helpers ───────────────────────────────────────────

async fn handshake(channel: &Channel, client_id: &str) {
    let hello = call_json(channel, "helloConversationV4", json!({})).await;
    assert_eq!(hello["kind"], json!("hello"));
    let initialized = call_json(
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
    assert_eq!(initialized, Json::Null);
}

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

async fn subscribe_conversation(
    channel: &Channel,
    ws: &str,
    session_id: &str,
    connection_id: &str,
) -> (EventSubscription, Json) {
    let mut frame_sub = channel
        .listen(
            "onDynamicConversationFrame",
            args(vec![json!({"workspacePath": ws})]),
        )
        .await
        .expect("listen conversation frames");
    let ack = call_json(
        channel,
        "subscribeConversationV4",
        json!({
            "workspacePath": ws,
            "sessionId": session_id,
            "connectionId": connection_id,
            "clientMode": "desktop-continuous"
        }),
    )
    .await;
    assert_eq!(
        ack["ack"]["mode"],
        json!("snapshot"),
        "subscribe ack: {ack}"
    );
    let initial = recv_json(&mut frame_sub, Duration::from_secs(10))
        .await
        .expect("initial conversation snapshot frame");
    assert_eq!(initial["kind"], json!("complete"));
    assert_eq!(
        initial.pointer("/frame/payload/kind"),
        Some(&json!("snapshot"))
    );
    (frame_sub, initial)
}

async fn wait_for_snapshot<F>(
    service: &WitCodeAgentService,
    session_id: &str,
    timeout: Duration,
    mut predicate: F,
) -> ConversationSnapshot
where
    F: FnMut(&ConversationSnapshot) -> bool,
{
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        if let Some(snapshot) = service.v4_runtime().snapshot(session_id).await {
            if predicate(&snapshot) {
                return snapshot;
            }
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for V4 snapshot condition for session `{session_id}`"
        );
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
}

async fn wait_for_frame<F>(sub: &mut EventSubscription, timeout: Duration, mut predicate: F) -> Json
where
    F: FnMut(&Json) -> bool,
{
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        assert!(
            !remaining.is_zero(),
            "timed out waiting for matching conversation frame"
        );
        let Some(frame) = recv_json(sub, remaining).await else {
            panic!("conversation frame stream ended while waiting");
        };
        if predicate(&frame) {
            return frame;
        }
    }
}

fn subagent_rows(snapshot: &ConversationSnapshot) -> Vec<SubagentRow> {
    snapshot
        .rows
        .window
        .iter()
        .filter_map(|row| match row {
            ConversationRow::Subagent(row) => Some(row.clone()),
            _ => None,
        })
        .collect()
}

fn subagent_row<'a>(snapshot: &'a ConversationSnapshot, agent_id: &str) -> Option<&'a SubagentRow> {
    snapshot.rows.window.iter().find_map(|row| match row {
        ConversationRow::Subagent(subagent)
            if subagent.base.entity_id.as_deref() == Some(agent_id) =>
        {
            Some(subagent)
        }
        _ => None,
    })
}

fn subagent_projection(snapshot: &ConversationSnapshot) -> &SubagentProjectionState {
    snapshot
        .subagents
        .as_ref()
        .expect("subagent projection present")
}

fn spawned_payload(
    parent_session_id: &str,
    agent_id: &str,
    child_session_id: &str,
    task_id: &str,
    execution_id: &str,
    agent_type: &str,
    description: &str,
) -> Json {
    json!({
        "agentId": agent_id,
        "taskId": task_id,
        "executionId": execution_id,
        "childSessionId": child_session_id,
        "parentSessionId": parent_session_id,
        "parentToolCallId": format!("tc-{agent_id}"),
        "agentType": agent_type,
        "description": description,
        "background": false,
        "depth": 1,
        "rootSessionId": parent_session_id,
    })
}

#[allow(clippy::too_many_arguments)]
fn stopped_payload(
    parent_session_id: &str,
    agent_id: &str,
    child_session_id: &str,
    task_id: &str,
    execution_id: &str,
    agent_type: &str,
    description: &str,
    status: &str,
    summary: &str,
) -> Json {
    json!({
        "agentId": agent_id,
        "taskId": task_id,
        "executionId": execution_id,
        "childSessionId": child_session_id,
        "parentSessionId": parent_session_id,
        "parentToolCallId": format!("tc-{agent_id}"),
        "agentType": agent_type,
        "description": description,
        "status": status,
        "summary": summary,
        "background": false,
        "depth": 1,
        "rootSessionId": parent_session_id,
        "totalDurationMs": 42,
        "totalTokens": 128,
        "totalToolUseCount": 2,
    })
}

/// Mirrors the host runtime's emission sequence for one subagent event:
/// project it into V4 first (`emit_subagent_event` calls
/// `ingest_event_auto`), then notify the service listener that persists it.
async fn emit_subagent_event(
    harness: &ServiceHarness,
    session_id: &str,
    turn_id: Option<&str>,
    event_type: SessionEventType,
    payload: &Json,
) -> AgentSessionEvent {
    let event = AgentSessionEvent::from_payload(
        session_id.to_string(),
        turn_id.map(str::to_string),
        event_type,
        "trace-subagent-test",
        0,
        chrono::Utc::now(),
        payload,
    );
    let v4_event = V4SessionEvent {
        id: event.id.clone(),
        session_id: session_id.to_string(),
        turn_id: event.turn_id.clone(),
        event_type: event.event_type.as_str().to_string(),
        timestamp: event.timestamp.timestamp_millis(),
        trace_id: event.trace_id.clone(),
        sequence_number: 0,
        payload: event.payload.clone(),
    };
    harness
        .service
        .v4_runtime()
        .ingest_event_auto(v4_event)
        .await
        .expect("ingest subagent event into V4 projection");
    harness.service.ingest_agent_session_event_for_test(&event);
    event
}

// ── sqlite helpers ─────────────────────────────────────────────────────────

#[derive(Debug)]
struct PersistedEventRow {
    seq: i64,
    event_id: String,
    turn_id: Option<String>,
    trace_id: Option<String>,
    timestamp: i64,
    event_type: String,
    payload: Json,
}

fn read_persisted_rows(db_path: &Path, session_id: &str) -> Vec<PersistedEventRow> {
    let conn = rusqlite::Connection::open(db_path).expect("open session db");
    let exists: i64 = conn
        .query_row(
            "select count(*) from sqlite_master \
             where type = 'table' and name = 'witcode_agent_session_events'",
            [],
            |row| row.get(0),
        )
        .expect("inspect session db");
    if exists == 0 {
        return Vec::new();
    }
    let mut statement = conn
        .prepare(
            "select seq, event_id, turn_id, trace_id, timestamp, type, payload \
             from witcode_agent_session_events where session_id = ?1 order by seq asc",
        )
        .expect("prepare persisted event query");
    let rows = statement
        .query_map([session_id], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, Option<String>>(2)?,
                row.get::<_, Option<String>>(3)?,
                row.get::<_, i64>(4)?,
                row.get::<_, String>(5)?,
                row.get::<_, Option<String>>(6)?,
            ))
        })
        .expect("query persisted events");
    rows.map(|row| {
        let (seq, event_id, turn_id, trace_id, timestamp, event_type, payload_text) =
            row.expect("persisted event row");
        let payload = payload_text
            .as_deref()
            .map(|text| serde_json::from_str::<Json>(text).expect("persisted payload json"))
            .unwrap_or(Json::Null);
        PersistedEventRow {
            seq,
            event_id,
            turn_id,
            trace_id,
            timestamp,
            event_type,
            payload,
        }
    })
    .collect()
}

fn assert_strictly_increasing(rows: &[PersistedEventRow]) {
    for pair in rows.windows(2) {
        assert!(
            pair[1].seq > pair[0].seq,
            "persisted event seqs must be strictly increasing: {} then {}",
            pair[0].seq,
            pair[1].seq
        );
    }
}

fn table_max_seq(db_path: &Path, table: &str, session_id: &str) -> i64 {
    let conn = rusqlite::Connection::open(db_path).expect("open session db");
    let exists: i64 = conn
        .query_row(
            "select count(*) from sqlite_master where type = 'table' and name = ?1",
            [table],
            |row| row.get(0),
        )
        .unwrap_or(0);
    if exists == 0 {
        return 0;
    }
    let sql = format!("select coalesce(max(seq), 0) from {table} where session_id = ?1");
    conn.query_row(&sql, [session_id], |row| row.get(0))
        .unwrap_or(0)
}

/// Writes one raw row into the agent event table so cold restore sees the
/// exact persisted envelope shape, without going through the normal ingest
/// pipeline. Must be called while the service/harness has released the DB.
fn seed_raw_persisted_event(
    db_path: &Path,
    session_id: &str,
    seq: i64,
    event_type: &str,
    payload: Json,
) {
    let conn = rusqlite::Connection::open(db_path).expect("open session db for seed");
    conn.execute_batch(
        "create table if not exists witcode_agent_session_events ( \
           session_id text not null, seq integer not null, event_id text not null, \
           turn_id text, trace_id text, timestamp integer not null, delivery_kind text, \
           type text not null, payload text, primary key (session_id, seq))",
    )
    .expect("provision agent event table for seed");
    conn.execute(
        "insert into witcode_agent_session_events \
         (session_id, seq, event_id, turn_id, trace_id, timestamp, type, payload) \
         values (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        rusqlite::params![
            session_id,
            seq,
            format!("evt-corrupt-{seq}"),
            Option::<String>::None,
            Option::<String>::None,
            1_700_000_000_000_i64,
            event_type,
            payload.to_string(),
        ],
    )
    .expect("seed persisted agent event");
}

fn restore_error_message(error: &str) -> &str {
    error
}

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
            "session database stayed locked"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

fn assert_no_legacy_subagent_session_events(rx: &mut mpsc::UnboundedReceiver<Json>) {
    while let Ok(payload) = rx.try_recv() {
        if payload.get("type").and_then(Json::as_str) != Some("session.event") {
            continue;
        }
        let event_type = payload
            .pointer("/event/type")
            .and_then(Json::as_str)
            .unwrap_or_default();
        assert!(
            !matches!(
                event_type,
                "subagent_spawned" | "subagent_stopped" | "subagent_message"
            ),
            "subagent events must not be broadcast on the strict legacy \
             session.event bus: {payload}"
        );
    }
}

// ── V4 cancellation helpers ────────────────────────────────────────────────

/// Sends one `stopSubagent` command through the real V4 command channel.
async fn stop_subagent(
    channel: &Channel,
    ws: &str,
    command_id: &str,
    session_id: &str,
    task_id: &str,
    execution_id: &str,
) -> Json {
    dispatch_stop_subagent(
        channel,
        ws,
        command_id,
        session_id,
        json!({"taskId": task_id, "executionId": execution_id}),
    )
    .await
}

async fn dispatch_stop_subagent(
    channel: &Channel,
    ws: &str,
    command_id: &str,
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
                "clientId": "test-client",
                "issuedAt": 1_700_000_000_000i64,
                "type": "stopSubagent",
                "sessionId": session_id,
                "payload": payload,
            }
        }),
    )
    .await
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
                "clientId": "test-client",
                "issuedAt": 1_700_000_000_000i64,
                "type": command_type,
                "sessionId": session_id,
                "payload": payload,
            }
        }),
    )
    .await
}

/// Registers a real host subagent reservation without spawning a child turn.
/// This drives the same registry used by `stop_subagent` and
/// `cancel_subagents_for_session` while keeping the V4 cancellation tests
/// deterministic (the single-stopped settlement is already covered in the
/// host's W4-A integration tests).
#[allow(clippy::too_many_arguments)]
fn reserve_running_subagent(
    harness: &ServiceHarness,
    task_id: &str,
    execution_id: &str,
    parent_session_id: &str,
    child_session_id: &str,
    root_session_id: &str,
) -> witcode_tools::CancelToken {
    use witcode_host::SubagentReservation;

    let cancel = witcode_tools::CancelToken::new();
    let reserved = harness
        .host
        .agent
        .subagent_registry()
        .try_reserve(SubagentReservation {
            agent_id: format!("agent-{task_id}"),
            task_id: task_id.to_string(),
            execution_id: execution_id.to_string(),
            parent_session_id: parent_session_id.to_string(),
            child_session_id: child_session_id.to_string(),
            agent_type: "explore".to_string(),
            description: "cancellation test".to_string(),
            tools: None,
            disallowed_tools: Vec::new(),
            cancel: cancel.clone(),
        })
        .expect("subagent reservation");
    assert_eq!(reserved.root_session_id, root_session_id);
    cancel
}

async fn wait_for_registry_empty(harness: &ServiceHarness, timeout: Duration) {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        if harness.host.agent.subagent_registry().is_empty() {
            return;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "host subagent registry still has running entries"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

// ── tests ──────────────────────────────────────────────────────────────────

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn subagent_lifecycle_persists_projects_and_skips_legacy_ui_event_bus() {
    let dir = TestDir::new("subagent-lifecycle");
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let ws = workspace.to_string_lossy().to_string();
    let session_id = "ses-subagent-lifecycle";
    let turn_id = "turn-subagent-1";
    let db_path =
        witcode_host::WitcodePaths::with_base_dir(dir.path().join("data")).session_db_path();

    let harness = ServiceHarness::new(&dir, None).await;
    let channel = harness.agent();
    handshake(&channel, "subagent-lifecycle-client").await;
    create_session(&channel, &ws, session_id).await;

    // Observe the legacy dynamic session event bus used by the UI.
    let (tx, mut session_event_rx) = mpsc::unbounded_channel::<Json>();
    let listener: EventListener = Arc::new(move |value: Value| {
        let _ = tx.send(to_json(&value));
    });
    let _session_event_sub =
        harness
            .service
            .subscribe_event("onDynamicSessionEvent", None, listener);

    let (mut frame_sub, _initial) =
        subscribe_conversation(&channel, &ws, session_id, "conn-subagent-lifecycle").await;
    let native_max_seq = table_max_seq(&db_path, "witcode_session_events", session_id);

    // ── subagent_spawned ──
    let spawned = spawned_payload(
        session_id,
        "agent-1",
        "child-1",
        "task-1",
        "exec-1",
        "explore",
        "Explore persistence",
    );
    let spawned_event = emit_subagent_event(
        &harness,
        session_id,
        Some(turn_id),
        SessionEventType::SubagentSpawned,
        &spawned,
    )
    .await;
    let running = wait_for_snapshot(
        &harness.service,
        session_id,
        Duration::from_secs(5),
        |snapshot| {
            snapshot
                .subagents
                .as_ref()
                .is_some_and(|subagents| subagents.running.len() == 1)
        },
    )
    .await;
    let projection = subagent_projection(&running);
    let summary = &projection.running[0];
    assert_eq!(summary.child_session_id, "child-1");
    assert_eq!(summary.agent_id.as_deref(), Some("agent-1"));
    assert_eq!(summary.subagent_type, "explore");
    assert_eq!(summary.title, "Explore persistence");
    assert_eq!(summary.status, RunningSubagentStatus::Running);
    assert_eq!(summary.tool_call_id.as_deref(), Some("tc-agent-1"));
    let stop_control = summary.stop_control.as_ref().expect("stop control");
    assert_eq!(stop_control.task_id, "task-1");
    assert_eq!(stop_control.execution_id, "exec-1");

    let rows = subagent_rows(&running);
    assert_eq!(rows.len(), 1);
    let row = &rows[0];
    assert_eq!(row.status, SubagentStatus::Running);
    assert_eq!(row.base.entity_id.as_deref(), Some("agent-1"));
    assert_eq!(row.base.turn_id, turn_id);
    assert_eq!(row.parent_tool_call_id.as_deref(), Some("tc-agent-1"));
    assert_eq!(row.subagent_type, "explore");
    assert_eq!(row.summary_text, "Explore persistence");
    assert_eq!(row.child_session_id.as_deref(), Some("child-1"));
    assert!(row.started_at.is_some());
    assert!(row.ended_at.is_none());

    let spawn_frame = wait_for_frame(&mut frame_sub, Duration::from_secs(5), |frame| {
        frame["deliveryKind"] == json!("online") && frame.to_string().contains("child-1")
    })
    .await;
    assert_eq!(
        spawn_frame.pointer("/frame/payload/kind"),
        Some(&json!("deltas"))
    );
    assert!(spawn_frame.to_string().contains("Explore persistence"));

    let persisted = read_persisted_rows(&db_path, session_id);
    assert_eq!(persisted.len(), 1);
    let spawned_row = &persisted[0];
    assert!(spawned_row.seq > native_max_seq);
    assert_eq!(spawned_row.event_id, spawned_event.id);
    assert_eq!(spawned_row.event_type, "subagent_spawned");
    assert_eq!(spawned_row.turn_id.as_deref(), Some(turn_id));
    assert_eq!(spawned_row.trace_id.as_deref(), Some("trace-subagent-test"));
    assert!(spawned_row.timestamp > 0);
    assert_eq!(spawned_row.payload, spawned);

    // ── subagent_message ──
    let message_payload = json!({
        "agentId": "agent-1",
        "taskId": "task-1",
        "executionId": "exec-1",
        "childSessionId": "child-1",
        "parentSessionId": session_id,
        "parentToolCallId": "tc-agent-1",
        "summaryText": "checking persisted events",
        "text": "checking persisted events",
    });
    let message_event = emit_subagent_event(
        &harness,
        session_id,
        Some(turn_id),
        SessionEventType::SubagentMessage,
        &message_payload,
    )
    .await;
    let with_message = wait_for_snapshot(
        &harness.service,
        session_id,
        Duration::from_secs(5),
        |snapshot| {
            subagent_row(snapshot, "agent-1")
                .is_some_and(|row| row.summary_text.contains("checking persisted events"))
        },
    )
    .await;
    let message_row = subagent_row(&with_message, "agent-1").expect("subagent row");
    assert_eq!(
        message_row.summary_text,
        "Explore persistencechecking persisted events"
    );
    assert_eq!(message_row.status, SubagentStatus::Running);
    let message_frame = wait_for_frame(&mut frame_sub, Duration::from_secs(5), |frame| {
        frame["deliveryKind"] == json!("online")
            && frame.to_string().contains("checking persisted events")
    })
    .await;
    assert_eq!(
        message_frame.pointer("/frame/payload/kind"),
        Some(&json!("deltas"))
    );

    let persisted = read_persisted_rows(&db_path, session_id);
    assert_eq!(persisted.len(), 2);
    assert_strictly_increasing(&persisted);
    let message_row = &persisted[1];
    assert_eq!(message_row.event_id, message_event.id);
    assert_eq!(message_row.event_type, "subagent_message");
    assert_eq!(message_row.turn_id.as_deref(), Some(turn_id));
    assert_eq!(message_row.payload, message_payload);

    // ── subagent_stopped (completed) ──
    let stopped = stopped_payload(
        session_id,
        "agent-1",
        "child-1",
        "task-1",
        "exec-1",
        "explore",
        "Explore persistence",
        "completed",
        "finished the exploration",
    );
    let stopped_event = emit_subagent_event(
        &harness,
        session_id,
        Some(turn_id),
        SessionEventType::SubagentStopped,
        &stopped,
    )
    .await;
    let settled = wait_for_snapshot(
        &harness.service,
        session_id,
        Duration::from_secs(5),
        |snapshot| {
            subagent_row(snapshot, "agent-1")
                .is_some_and(|row| row.status == SubagentStatus::Success)
        },
    )
    .await;
    let terminal_row = subagent_row(&settled, "agent-1").expect("subagent row");
    assert_eq!(terminal_row.status, SubagentStatus::Success);
    assert!(terminal_row.ended_at.is_some());
    assert_eq!(
        subagent_rows(&settled)
            .iter()
            .filter(|row| row.status == SubagentStatus::Running)
            .count(),
        0,
        "no Running ghost rows after subagent_stopped"
    );
    let projection = subagent_projection(&settled);
    assert!(projection.running.is_empty());
    assert_eq!(projection.ended_total, 1);
    let ended = projection
        .ended
        .as_ref()
        .and_then(|entries| entries.first())
        .expect("ended subagent summary");
    assert_eq!(ended.child_session_id, "child-1");
    assert_eq!(ended.agent_id.as_deref(), Some("agent-1"));
    assert_eq!(ended.status, EndedSubagentStatus::Success);
    assert_eq!(ended.summary.as_deref(), Some("finished the exploration"));
    let stop_frame = wait_for_frame(&mut frame_sub, Duration::from_secs(5), |frame| {
        frame["deliveryKind"] == json!("online")
            && frame.to_string().contains("finished the exploration")
    })
    .await;
    assert_eq!(
        stop_frame.pointer("/frame/payload/kind"),
        Some(&json!("deltas"))
    );

    let persisted = read_persisted_rows(&db_path, session_id);
    assert_eq!(persisted.len(), 3);
    assert_strictly_increasing(&persisted);
    let stopped_row = &persisted[2];
    assert_eq!(stopped_row.event_id, stopped_event.id);
    assert_eq!(stopped_row.event_type, "subagent_stopped");
    assert_eq!(stopped_row.turn_id.as_deref(), Some(turn_id));
    assert_eq!(stopped_row.payload, stopped);

    // Give any asynchronous delivery a chance, then verify the legacy UI bus
    // never carried the strict-schema-unsupported subagent events.
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert_no_legacy_subagent_session_events(&mut session_event_rx);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn subagent_stopped_statuses_project_terminal_rows_without_running_ghosts() {
    let dir = TestDir::new("subagent-statuses");
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let ws = workspace.to_string_lossy().to_string();
    let session_id = "ses-subagent-statuses";
    let db_path =
        witcode_host::WitcodePaths::with_base_dir(dir.path().join("data")).session_db_path();

    let harness = ServiceHarness::new(&dir, None).await;
    let channel = harness.agent();
    handshake(&channel, "subagent-statuses-client").await;
    create_session(&channel, &ws, session_id).await;
    let (_frame_sub, _initial) =
        subscribe_conversation(&channel, &ws, session_id, "conn-subagent-statuses").await;

    let agents = [
        ("agent-completed", "child-completed", "completed", "ok"),
        ("agent-cancelled", "child-cancelled", "cancelled", "stopped"),
        ("agent-failed", "child-failed", "failed", "boom"),
    ];
    let mut expected_persisted: Vec<(String, Json)> = Vec::new();
    for (agent_id, child_id, _status, _summary) in agents {
        let payload = spawned_payload(
            session_id,
            agent_id,
            child_id,
            &format!("task-{agent_id}"),
            &format!("exec-{agent_id}"),
            "general",
            &format!("work for {agent_id}"),
        );
        emit_subagent_event(
            &harness,
            session_id,
            None,
            SessionEventType::SubagentSpawned,
            &payload,
        )
        .await;
        expected_persisted.push(("subagent_spawned".to_string(), payload));
    }
    let _spawned = wait_for_snapshot(
        &harness.service,
        session_id,
        Duration::from_secs(5),
        |snapshot| {
            snapshot
                .subagents
                .as_ref()
                .is_some_and(|subagents| subagents.running.len() == agents.len())
        },
    )
    .await;

    for (agent_id, child_id, status, summary) in agents {
        let payload = stopped_payload(
            session_id,
            agent_id,
            child_id,
            &format!("task-{agent_id}"),
            &format!("exec-{agent_id}"),
            "general",
            &format!("work for {agent_id}"),
            status,
            summary,
        );
        emit_subagent_event(
            &harness,
            session_id,
            None,
            SessionEventType::SubagentStopped,
            &payload,
        )
        .await;
        expected_persisted.push(("subagent_stopped".to_string(), payload));
    }

    let settled = wait_for_snapshot(
        &harness.service,
        session_id,
        Duration::from_secs(5),
        |snapshot| {
            snapshot
                .subagents
                .as_ref()
                .is_some_and(|subagents| subagents.running.is_empty() && subagents.ended_total == 3)
        },
    )
    .await;

    assert_eq!(
        subagent_row(&settled, "agent-completed").map(|row| row.status),
        Some(SubagentStatus::Success)
    );
    assert_eq!(
        subagent_row(&settled, "agent-cancelled").map(|row| row.status),
        Some(SubagentStatus::Cancelled)
    );
    assert_eq!(
        subagent_row(&settled, "agent-failed").map(|row| row.status),
        Some(SubagentStatus::Failed)
    );
    for row in subagent_rows(&settled) {
        assert_ne!(
            row.status,
            SubagentStatus::Running,
            "no Running ghost may remain after every subagent stopped: {row:?}"
        );
        assert!(row.ended_at.is_some());
    }

    let projection = subagent_projection(&settled);
    assert!(projection.running.is_empty());
    assert_eq!(projection.ended_total, 3);
    let ended = projection.ended.as_ref().expect("ended subagent entries");
    let status_for = |agent_id: &str| {
        ended
            .iter()
            .find(|entry| entry.agent_id.as_deref() == Some(agent_id))
            .map(|entry| (entry.status, entry.summary.as_deref()))
    };
    assert_eq!(
        status_for("agent-completed"),
        Some((EndedSubagentStatus::Success, Some("ok")))
    );
    assert_eq!(
        status_for("agent-cancelled"),
        Some((EndedSubagentStatus::Cancelled, Some("stopped")))
    );
    assert_eq!(
        status_for("agent-failed"),
        Some((EndedSubagentStatus::Failed, Some("boom")))
    );

    let persisted = read_persisted_rows(&db_path, session_id);
    assert_eq!(persisted.len(), expected_persisted.len());
    assert_strictly_increasing(&persisted);
    for (row, (expected_type, expected_payload)) in persisted.iter().zip(expected_persisted.iter())
    {
        assert_eq!(&row.event_type, expected_type);
        assert_eq!(&row.payload, expected_payload);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cold_restore_replays_subagent_rows_and_messages() {
    let dir = TestDir::new("subagent-restore");
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let ws = workspace.to_string_lossy().to_string();
    let session_id = "ses-subagent-cold-restore";
    let turn_id = "turn-subagent-restore";
    let db_path =
        witcode_host::WitcodePaths::with_base_dir(dir.path().join("data")).session_db_path();

    let persisted_before_restart = {
        let harness = ServiceHarness::new(&dir, None).await;
        let channel = harness.agent();
        handshake(&channel, "subagent-cold-first").await;
        create_session(&channel, &ws, session_id).await;
        let (_frame_sub, _initial) =
            subscribe_conversation(&channel, &ws, session_id, "conn-subagent-cold-first").await;

        // Agent 1 stays Running with a streamed message across the restart.
        let spawned_running = spawned_payload(
            session_id,
            "agent-running",
            "child-running",
            "task-running",
            "exec-running",
            "explore",
            "Keep investigating",
        );
        emit_subagent_event(
            &harness,
            session_id,
            Some(turn_id),
            SessionEventType::SubagentSpawned,
            &spawned_running,
        )
        .await;
        let running_message = json!({
            "agentId": "agent-running",
            "taskId": "task-running",
            "executionId": "exec-running",
            "childSessionId": "child-running",
            "parentSessionId": session_id,
            "parentToolCallId": "tc-agent-running",
            "summaryText": " partial finding",
        });
        emit_subagent_event(
            &harness,
            session_id,
            Some(turn_id),
            SessionEventType::SubagentMessage,
            &running_message,
        )
        .await;

        // Agent 2 completes before the restart.
        let spawned_done = spawned_payload(
            session_id,
            "agent-done",
            "child-done",
            "task-done",
            "exec-done",
            "general",
            "Check the logs",
        );
        emit_subagent_event(
            &harness,
            session_id,
            Some(turn_id),
            SessionEventType::SubagentSpawned,
            &spawned_done,
        )
        .await;
        let done_message = json!({
            "agentId": "agent-done",
            "taskId": "task-done",
            "executionId": "exec-done",
            "childSessionId": "child-done",
            "parentSessionId": session_id,
            "parentToolCallId": "tc-agent-done",
            "summaryText": " logs checked",
        });
        emit_subagent_event(
            &harness,
            session_id,
            Some(turn_id),
            SessionEventType::SubagentMessage,
            &done_message,
        )
        .await;
        let stopped_done = stopped_payload(
            session_id,
            "agent-done",
            "child-done",
            "task-done",
            "exec-done",
            "general",
            "Check the logs",
            "completed",
            "all good",
        );
        emit_subagent_event(
            &harness,
            session_id,
            Some(turn_id),
            SessionEventType::SubagentStopped,
            &stopped_done,
        )
        .await;

        let live = wait_for_snapshot(
            &harness.service,
            session_id,
            Duration::from_secs(5),
            |snapshot| {
                subagent_row(snapshot, "agent-running")
                    .is_some_and(|row| row.status == SubagentStatus::Running)
                    && subagent_row(snapshot, "agent-done")
                        .is_some_and(|row| row.status == SubagentStatus::Success)
                    && subagent_row(snapshot, "agent-done")
                        .is_some_and(|row| row.summary_text.contains("logs checked"))
            },
        )
        .await;
        assert_eq!(
            subagent_projection(&live).running.len(),
            1,
            "only the running subagent may remain active before restart"
        );

        let persisted = read_persisted_rows(&db_path, session_id);
        assert_eq!(persisted.len(), 5);
        assert_strictly_increasing(&persisted);
        persisted
    };
    let max_seq_before_restart = persisted_before_restart
        .last()
        .map(|row| row.seq)
        .expect("persisted subagent events");
    wait_until_session_db_writable(&dir).await;

    // ── cold start: fresh service + host over the same data directory ──
    let harness = ServiceHarness::new(&dir, None).await;
    let channel = harness.agent();
    handshake(&channel, "subagent-cold-second").await;
    let (mut frame_sub, initial) =
        subscribe_conversation(&channel, &ws, session_id, "conn-subagent-cold-second").await;
    let snapshot_json = &initial["frame"]["payload"]["snapshot"];
    assert_eq!(snapshot_json["sessionId"], json!(session_id));
    let blob = snapshot_json.to_string();
    for needle in [
        "agent-running",
        "child-running",
        "Keep investigating",
        "partial finding",
        "agent-done",
        "child-done",
        "Check the logs",
        "logs checked",
        "all good",
        "interrupted",
    ] {
        assert!(
            blob.contains(needle),
            "restored subagent snapshot missing `{needle}`: {blob}"
        );
    }
    let restored_seq = snapshot_json["seq"].as_i64().unwrap_or(0);
    assert!(
        restored_seq >= max_seq_before_restart,
        "restored snapshot seq {restored_seq} must cover persisted seq {max_seq_before_restart}"
    );

    let restored = wait_for_snapshot(
        &harness.service,
        session_id,
        Duration::from_secs(5),
        |snapshot| subagent_rows(snapshot).len() == 2,
    )
    .await;
    // The subagent left Running across the restart must be settled as an
    // explicit interrupted/failed outcome, never a Running ghost or success.
    let interrupted_row =
        subagent_row(&restored, "agent-running").expect("restored interrupted row");
    assert_eq!(interrupted_row.status, SubagentStatus::Failed);
    assert_eq!(
        interrupted_row.child_session_id.as_deref(),
        Some("child-running")
    );
    assert_eq!(interrupted_row.subagent_type, "explore");
    assert_eq!(interrupted_row.base.turn_id, turn_id);
    assert_eq!(
        interrupted_row.summary_text,
        "Keep investigating partial finding"
    );
    assert!(interrupted_row.ended_at.is_some());

    let done_row = subagent_row(&restored, "agent-done").expect("restored done row");
    assert_eq!(done_row.status, SubagentStatus::Success);
    assert_eq!(done_row.child_session_id.as_deref(), Some("child-done"));
    assert_eq!(done_row.subagent_type, "general");
    assert_eq!(done_row.summary_text, "Check the logs logs checked");
    assert!(done_row.ended_at.is_some());

    let projection = subagent_projection(&restored);
    assert!(
        projection.running.is_empty(),
        "no Running ghost may remain after cold restore"
    );
    assert_eq!(projection.ended_total, 2);
    let ended_entries = projection.ended.as_ref().expect("restored ended subagents");
    assert_eq!(ended_entries.len(), 2);
    let ended_done = ended_entries
        .iter()
        .find(|entry| entry.agent_id.as_deref() == Some("agent-done"))
        .expect("restored done subagent");
    assert_eq!(ended_done.status, EndedSubagentStatus::Success);
    assert_eq!(ended_done.summary.as_deref(), Some("all good"));
    let ended_interrupted = ended_entries
        .iter()
        .find(|entry| entry.agent_id.as_deref() == Some("agent-running"))
        .expect("restored interrupted subagent");
    assert_eq!(ended_interrupted.status, EndedSubagentStatus::Failed);
    assert_eq!(
        ended_interrupted.summary.as_deref(),
        Some(witcode_host::SUBAGENT_INTERRUPTED_SUMMARY)
    );

    // Restored projection is also visible through the public RPC surface.
    let listed = call_json(
        &channel,
        "listSessionSubagents",
        json!({"workspacePath": ws, "sessionId": session_id}),
    )
    .await;
    assert_eq!(listed["running"], json!([]));
    assert_eq!(listed["ended"]["total"], json!(2));
    let listed_items = listed["ended"]["items"]
        .as_array()
        .expect("listed ended items");
    let listed_running = listed_items
        .iter()
        .find(|item| item["childSessionId"] == json!("child-running"))
        .expect("interrupted child listed as ended");
    assert_eq!(listed_running["status"], json!("failed"));
    assert_eq!(
        listed_running["summary"],
        json!(witcode_host::SUBAGENT_INTERRUPTED_SUMMARY)
    );
    let listed_done = listed_items
        .iter()
        .find(|item| item["childSessionId"] == json!("child-done"))
        .expect("completed child listed as ended");
    assert_eq!(listed_done["status"], json!("success"));
    assert_eq!(listed_done["summary"], json!("all good"));

    // Restore appends exactly one persisted synthetic interrupted stop event
    // and leaves all previously persisted history byte-for-byte intact.
    let after_restore = read_persisted_rows(&db_path, session_id);
    assert_eq!(after_restore.len(), persisted_before_restart.len() + 1);
    for (before, after) in persisted_before_restart.iter().zip(after_restore.iter()) {
        assert_eq!(before.seq, after.seq);
        assert_eq!(before.event_id, after.event_id);
        assert_eq!(before.event_type, after.event_type);
        assert_eq!(before.payload, after.payload);
    }
    let synthetic = after_restore.last().expect("synthetic stop row");
    assert_eq!(synthetic.event_type, "subagent_stopped");
    assert_eq!(synthetic.payload["agentId"], json!("agent-running"));
    assert_eq!(synthetic.payload["childSessionId"], json!("child-running"));
    assert_eq!(synthetic.payload["taskId"], json!("task-running"));
    assert_eq!(synthetic.payload["executionId"], json!("exec-running"));
    assert_eq!(synthetic.payload["status"], json!("interrupted"));
    assert_eq!(
        synthetic.payload["summary"],
        json!(witcode_host::SUBAGENT_INTERRUPTED_SUMMARY)
    );
    assert!(synthetic.seq > max_seq_before_restart);

    // New subagent events after the cold start continue above persisted seqs.
    let stopped_running = stopped_payload(
        session_id,
        "agent-running",
        "child-running",
        "task-running",
        "exec-running",
        "explore",
        "Keep investigating",
        "cancelled",
        "stopped after restore",
    );
    emit_subagent_event(
        &harness,
        session_id,
        Some(turn_id),
        SessionEventType::SubagentStopped,
        &stopped_running,
    )
    .await;
    let final_snapshot = wait_for_snapshot(
        &harness.service,
        session_id,
        Duration::from_secs(5),
        |snapshot| {
            subagent_row(snapshot, "agent-running")
                .is_some_and(|row| row.status == SubagentStatus::Cancelled)
        },
    )
    .await;
    let final_projection = subagent_projection(&final_snapshot);
    assert!(final_projection.running.is_empty());
    assert_eq!(final_projection.ended_total, 2);
    let persisted_after = read_persisted_rows(&db_path, session_id);
    assert_eq!(persisted_after.len(), persisted_before_restart.len() + 2);
    assert_strictly_increasing(&persisted_after);
    let new_row = persisted_after.last().expect("post-restore persisted row");
    assert_eq!(new_row.event_type, "subagent_stopped");
    assert_eq!(new_row.payload, stopped_running);
    assert!(
        new_row.seq > max_seq_before_restart,
        "post-restore event seq {} must continue above {max_seq_before_restart}",
        new_row.seq
    );
    let post_frame = wait_for_frame(&mut frame_sub, Duration::from_secs(5), |frame| {
        // The interrupted stop already ended the subagent in the projection,
        // so this late event updates the row in place (no new ended summary
        // containing the payload summary); the delta frame carries the row's
        // `cancelled` status for `agent-running`.
        frame["deliveryKind"] == json!("online")
            && frame.to_string().contains("agent-running")
            && frame.to_string().contains("cancelled")
    })
    .await;
    assert_eq!(
        post_frame.pointer("/frame/payload/kind"),
        Some(&json!("deltas"))
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cold_restore_rejects_corrupt_subagent_payloads_fail_closed() {
    for event_type in ["subagent_spawned", "subagent_stopped", "subagent_message"] {
        let dir = TestDir::new("subagent-corrupt");
        let workspace = dir.path().join("workspace");
        std::fs::create_dir_all(&workspace).unwrap();
        let ws = workspace.to_string_lossy().to_string();
        let session_id = "ses-subagent-corrupt";
        let db_path =
            witcode_host::WitcodePaths::with_base_dir(dir.path().join("data")).session_db_path();

        // First start provisions the native session and persisted event table.
        {
            let harness = ServiceHarness::new(&dir, None).await;
            let channel = harness.agent();
            handshake(&channel, "subagent-corrupt-first").await;
            create_session(&channel, &ws, session_id).await;
            let (_frame_sub, _initial) =
                subscribe_conversation(&channel, &ws, session_id, "conn-subagent-corrupt").await;
        }
        wait_until_session_db_writable(&dir).await;
        seed_raw_persisted_event(
            &db_path,
            session_id,
            1,
            event_type,
            json!(["not", "object"]),
        );

        // Cold start must fail the replay rather than silently dropping the
        // corrupt subagent event and presenting an incomplete timeline.
        let harness = ServiceHarness::new(&dir, None).await;
        let channel = harness.agent();
        handshake(&channel, "subagent-corrupt-second").await;
        let error = call_raw(
            &channel,
            "subscribeConversationV4",
            json!({
                "workspacePath": ws,
                "sessionId": session_id,
                "connectionId": "conn-subagent-corrupt-restore",
                "clientMode": "desktop-continuous"
            }),
        )
        .await
        .expect_err("corrupt persisted subagent payload must fail closed");
        let message = restore_error_message(&error);
        assert!(
            message.contains("failed to replay persisted events")
                && message.contains("payload must be an object"),
            "unexpected fail-closed error for {event_type}: {message}"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cold_restore_rejects_unknown_persisted_event_type_without_fabricating_projection() {
    let dir = TestDir::new("subagent-unknown");
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let ws = workspace.to_string_lossy().to_string();
    let session_id = "ses-subagent-unknown";
    let db_path =
        witcode_host::WitcodePaths::with_base_dir(dir.path().join("data")).session_db_path();

    {
        let harness = ServiceHarness::new(&dir, None).await;
        let channel = harness.agent();
        handshake(&channel, "subagent-unknown-first").await;
        create_session(&channel, &ws, session_id).await;
        let (_frame_sub, _initial) =
            subscribe_conversation(&channel, &ws, session_id, "conn-subagent-unknown").await;
    }
    wait_until_session_db_writable(&dir).await;
    seed_raw_persisted_event(
        &db_path,
        session_id,
        1,
        "subagent_future_event",
        json!({"agentId": "agent-future"}),
    );

    let harness = ServiceHarness::new(&dir, None).await;
    let channel = harness.agent();
    handshake(&channel, "subagent-unknown-second").await;
    let error = call_raw(
        &channel,
        "subscribeConversationV4",
        json!({
            "workspacePath": ws,
            "sessionId": session_id,
            "connectionId": "conn-subagent-unknown-restore",
            "clientMode": "desktop-continuous"
        }),
    )
    .await
    .expect_err("unknown future events must not fabricate projection input");
    let message = restore_error_message(&error);
    assert!(
        message.contains("contain no replayable projection events"),
        "unexpected fail-closed error for unknown event: {message}"
    );
    let snapshot = harness
        .service
        .v4_runtime()
        .snapshot(session_id)
        .await
        .expect("empty V4 snapshot");
    assert_eq!(snapshot.rows.window.len(), 0);
    assert!(
        subagent_rows(&snapshot).is_empty(),
        "unknown future subagent event must not create a row"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn v4_stop_subagent_command_cancels_only_the_matching_registration() {
    let dir = TestDir::new("v4-stop-subagent");
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let ws = workspace.to_string_lossy().to_string();
    let session_id = "ses-v4-stop-subagent";

    let harness = ServiceHarness::new(&dir, None).await;
    let channel = harness.agent();
    handshake(&channel, "v4-stop-subagent-client").await;
    create_session(&channel, &ws, session_id).await;

    let target_cancel = reserve_running_subagent(
        &harness,
        "task-target",
        "exec-target",
        session_id,
        "child-target",
        session_id,
    );
    let other_cancel = reserve_running_subagent(
        &harness,
        "task-other",
        "exec-other",
        session_id,
        "child-other",
        session_id,
    );

    // Unknown and mismatched pairs fail closed with a rejected ACK and cancel
    // nothing; the V4 runtime's synthetic event projection is not dispatched.
    let unknown = stop_subagent(
        &channel,
        &ws,
        "cmd-unknown",
        session_id,
        "task-unknown",
        "exec-unknown",
    )
    .await;
    assert_eq!(unknown["status"], json!("rejected"), "ack: {unknown}");
    assert_eq!(unknown["reasonCode"], json!("proto.subagentNotFound"));
    let mismatch = stop_subagent(
        &channel,
        &ws,
        "cmd-mismatch",
        session_id,
        "task-target",
        "exec-other",
    )
    .await;
    assert_eq!(mismatch["status"], json!("rejected"), "ack: {mismatch}");
    assert!(!target_cancel.is_cancelled());
    assert!(!other_cancel.is_cancelled());

    let accepted = stop_subagent(
        &channel,
        &ws,
        "cmd-stop-target",
        session_id,
        "task-target",
        "exec-target",
    )
    .await;
    assert_eq!(accepted["status"], json!("accepted"), "ack: {accepted}");
    assert!(target_cancel.is_cancelled());
    assert!(!other_cancel.is_cancelled());
    // The registry entry remains until the host's settlement task removes it.
    harness
        .host
        .agent
        .subagent_registry()
        .finish("task-target", "exec-target");
    harness
        .host
        .agent
        .subagent_registry()
        .finish("task-other", "exec-other");

    // Repeated stop after settlement is idempotently rejected, never a second
    // synthetic terminal event.
    let repeated = stop_subagent(
        &channel,
        &ws,
        "cmd-stop-again",
        session_id,
        "task-target",
        "exec-target",
    )
    .await;
    assert_eq!(repeated["status"], json!("rejected"), "ack: {repeated}");
    assert_eq!(repeated["reasonCode"], json!("proto.subagentNotFound"));

    let snapshot = harness
        .service
        .v4_runtime()
        .snapshot(session_id)
        .await
        .expect("parent snapshot after stopSubagent");
    assert!(
        snapshot.subagents.is_none()
            || snapshot
                .subagents
                .as_ref()
                .is_some_and(|subagents| subagents.running.is_empty()),
        "no synthetic Running ghost"
    );
    assert!(
        harness
            .service
            .v4_runtime()
            .snapshot(session_id)
            .await
            .is_some(),
        "parent session stays available"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn v4_stop_command_cancels_all_session_subagents_then_settles_parent() {
    let dir = TestDir::new("v4-stop-subagents");
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let ws = workspace.to_string_lossy().to_string();
    let session_id = "ses-v4-stop-subagents";

    let harness = ServiceHarness::new(&dir, None).await;
    let channel = harness.agent();
    handshake(&channel, "v4-stop-subagents-client").await;
    create_session(&channel, &ws, session_id).await;
    let (_frame_sub, _initial) =
        subscribe_conversation(&channel, &ws, session_id, "conn-v4-stop-subagents").await;

    let first = reserve_running_subagent(
        &harness,
        "task-first",
        "exec-first",
        session_id,
        "child-first",
        session_id,
    );
    let second = reserve_running_subagent(
        &harness,
        "task-second",
        "exec-second",
        "child-first",
        "child-second",
        session_id,
    );
    let unrelated = reserve_running_subagent(
        &harness,
        "task-unrelated",
        "exec-unrelated",
        "ses-other",
        "child-unrelated",
        "ses-other",
    );

    let ack = dispatch_command(
        &channel,
        &ws,
        "cmd-stop-session",
        "stop",
        session_id,
        json!({}),
    )
    .await;
    assert_eq!(ack["status"], json!("accepted"), "ack: {ack}");
    assert!(first.is_cancelled(), "direct child must be cancelled");
    assert!(second.is_cancelled(), "nested descendant must be cancelled");
    assert!(!unrelated.is_cancelled(), "other session is unaffected");

    assert!(harness
        .host
        .agent
        .subagent_registry()
        .finish("task-first", "exec-first"));
    assert!(harness
        .host
        .agent
        .subagent_registry()
        .finish("task-second", "exec-second"));
    assert!(harness
        .host
        .agent
        .subagent_registry()
        .finish("task-unrelated", "exec-unrelated"));
    wait_for_registry_empty(&harness, Duration::from_secs(5)).await;

    let snapshot = harness
        .service
        .v4_runtime()
        .snapshot(session_id)
        .await
        .expect("parent snapshot after stop");
    assert!(
        snapshot
            .subagents
            .as_ref()
            .is_none_or(|s| s.running.is_empty()),
        "stop must not leave Running subagent ghosts: {snapshot:?}"
    );
    let repeated = dispatch_command(
        &channel,
        &ws,
        "cmd-stop-again",
        "stop",
        session_id,
        json!({}),
    )
    .await;
    assert_eq!(repeated["status"], json!("accepted"));
    assert!(harness
        .service
        .v4_runtime()
        .snapshot(session_id)
        .await
        .is_some());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn v4_delete_session_command_cancels_session_subagents_before_delete() {
    let dir = TestDir::new("v4-delete-subagents");
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let ws = workspace.to_string_lossy().to_string();
    let session_id = "ses-v4-delete-subagents";

    let harness = ServiceHarness::new(&dir, None).await;
    let channel = harness.agent();
    handshake(&channel, "v4-delete-subagents-client").await;
    create_session(&channel, &ws, session_id).await;

    let child = reserve_running_subagent(
        &harness,
        "task-delete",
        "exec-delete",
        session_id,
        "child-delete",
        session_id,
    );
    let unrelated = reserve_running_subagent(
        &harness,
        "task-keep",
        "exec-keep",
        "ses-keep",
        "child-keep",
        "ses-keep",
    );

    let ack = dispatch_command(
        &channel,
        &ws,
        "cmd-delete-session",
        "deleteSession",
        session_id,
        json!({}),
    )
    .await;
    assert_eq!(ack["status"], json!("accepted"), "ack: {ack}");
    assert!(child.is_cancelled(), "delete must cancel session subagents");
    assert!(
        !unrelated.is_cancelled(),
        "delete must not cancel unrelated subagents"
    );

    assert!(harness
        .host
        .agent
        .subagent_registry()
        .finish("task-delete", "exec-delete"));
    assert!(harness
        .host
        .agent
        .subagent_registry()
        .finish("task-keep", "exec-keep"));
    wait_for_registry_empty(&harness, Duration::from_secs(5)).await;

    // Repeated delete is accepted as no-op; no stale registry entry is left.
    let repeated = dispatch_command(
        &channel,
        &ws,
        "cmd-delete-again",
        "deleteSession",
        session_id,
        json!({}),
    )
    .await;
    assert_eq!(
        repeated["status"],
        json!("rejected"),
        "second delete is a no-op rejection from V4: {repeated}"
    );
    assert_eq!(
        harness.host.agent.cancel_subagents_for_session(session_id),
        0
    );
}

// ── mirrored subagent interactions stay off legacy bus / persistence ────────

fn assert_no_legacy_mirrored_interaction_events(
    rx: &mut mpsc::UnboundedReceiver<Json>,
    session_id: &str,
) {
    while let Ok(payload) = rx.try_recv() {
        if payload.get("type").and_then(Json::as_str) != Some("session.event") {
            continue;
        }
        let event = &payload["event"];
        let event_type = event.get("type").and_then(Json::as_str).unwrap_or_default();
        assert!(
            !matches!(
                event_type,
                "permission_requested"
                    | "permission_resolved"
                    | "permission_denied"
                    | "permission.resolved"
            ),
            "mirrored subagent interactions must not be broadcast on the legacy \
             session.event bus: {payload}"
        );
        assert!(
            !event
                .get("payload")
                .map(Json::to_string)
                .unwrap_or_default()
                .contains("tool_subagent_"),
            "legacy session.event must never see namespaced subagent tool calls: {payload}"
        );
        assert_eq!(
            event.get("sessionId").and_then(Json::as_str),
            Some(session_id),
            "unexpected legacy session.event in parent session test: {payload}"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mirrored_subagent_interaction_events_are_live_projection_only() {
    let dir = TestDir::new("subagent-mirror-live-only");
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let ws = workspace.to_string_lossy().to_string();
    let session_id = "ses-subagent-mirror-live";
    let child_session_id = "child-mirror";
    let db_path =
        witcode_host::WitcodePaths::with_base_dir(dir.path().join("data")).session_db_path();

    let harness = ServiceHarness::new(&dir, None).await;
    let channel = harness.agent();
    handshake(&channel, "subagent-mirror-client").await;
    create_session(&channel, &ws, session_id).await;

    let (tx, mut session_event_rx) = mpsc::unbounded_channel::<Json>();
    let listener: EventListener = Arc::new(move |value: Value| {
        let _ = tx.send(to_json(&value));
    });
    let _session_event_sub =
        harness
            .service
            .subscribe_event("onDynamicSessionEvent", None, listener);

    let spawned = spawned_payload(
        session_id,
        "agent-mirror",
        child_session_id,
        "task-mirror",
        "exec-mirror",
        "general-purpose",
        "Mirror live only",
    );
    emit_subagent_event(
        &harness,
        session_id,
        Some("turn-parent"),
        SessionEventType::SubagentSpawned,
        &spawned,
    )
    .await;
    wait_for_snapshot(
        &harness.service,
        session_id,
        Duration::from_secs(5),
        |snapshot| {
            snapshot
                .subagents
                .as_ref()
                .is_some_and(|subagents| subagents.running.len() == 1)
        },
    )
    .await;

    let origin = json!({
        "kind": "subagent",
        "agentId": "agent-mirror",
        "agentType": "general-purpose",
        "childSessionId": child_session_id,
        "childTurnId": "turn-child-mirror",
        "description": "Mirror live only",
        "parentSessionId": session_id,
        "parentToolCallId": "tc-agent-mirror",
        "parentTurnId": "turn-parent"
    });
    let namespaced_tool_call_id = "tool_subagent_agent-mirror_toolu_write";
    let requested_payload = json!({
        "requestId": "perm_mirror_1",
        "approvalMode": "user-once",
        "toolCallId": namespaced_tool_call_id,
        "toolName": "Write",
        "riskLevel": "medium",
        "reason": "write file",
        "input": {"file_path": "x.txt", "content": "hi"},
        "childSessionId": child_session_id,
        "origin": origin
    });
    let requested_event = emit_subagent_event(
        &harness,
        session_id,
        Some("turn-parent"),
        SessionEventType::PermissionRequested,
        &requested_payload,
    )
    .await;
    let waiting = wait_for_snapshot(
        &harness.service,
        session_id,
        Duration::from_secs(5),
        |snapshot| {
            snapshot.pending_interactions.len() == 1
                && snapshot.subagents.as_ref().is_some_and(|subagents| {
                    subagents
                        .running
                        .iter()
                        .any(|entry| entry.status == RunningSubagentStatus::Waiting)
                })
        },
    )
    .await;
    let pending = &waiting.pending_interactions[0];
    assert_eq!(pending.interaction_id, "perm_mirror_1");
    match &pending.payload {
        witcode_v4::snapshot::InteractionPayload::Permission(payload) => {
            assert_eq!(payload.tool_call_id, namespaced_tool_call_id);
            assert_eq!(payload.tool_name, "Write");
            let pending_origin = payload.origin.as_ref().expect("pending origin");
            assert_eq!(pending_origin.agent_id, "agent-mirror");
            assert_eq!(pending_origin.child_session_id, child_session_id);
            assert_eq!(pending_origin.parent_session_id, session_id);
        }
        other => panic!("expected permission pending interaction, got {other:?}"),
    }
    assert_eq!(
        waiting.subagents.as_ref().expect("subagents").running[0].status,
        RunningSubagentStatus::Waiting
    );

    // The mirrored request was projected live but is neither persisted nor
    // broadcast on the legacy session.event bus.
    let persisted = read_persisted_rows(&db_path, session_id);
    assert_eq!(
        persisted.len(),
        1,
        "only subagent_spawned should be persisted, got {:?}",
        persisted
            .iter()
            .map(|row| (&row.event_type, &row.payload))
            .collect::<Vec<_>>()
    );
    assert_eq!(persisted[0].event_type, "subagent_spawned");
    assert!(!persisted[0].payload.to_string().contains("tool_subagent_"));
    assert!(persisted
        .iter()
        .all(|row| row.event_id != requested_event.id && row.event_type != "permission_requested"));
    assert_no_legacy_mirrored_interaction_events(&mut session_event_rx, session_id);

    // Mirroring the resolution clears the root pending/waiting state live and
    // still writes nothing to the parent persistence/legacy bus.
    let resolved_payload = json!({
        "requestId": "perm_mirror_1",
        "toolCallId": namespaced_tool_call_id,
        "toolName": "Write",
        "decision": "allow",
        "childSessionId": child_session_id
    });
    emit_subagent_event(
        &harness,
        session_id,
        Some("turn-parent"),
        SessionEventType::PermissionResolved,
        &resolved_payload,
    )
    .await;
    let resumed = wait_for_snapshot(
        &harness.service,
        session_id,
        Duration::from_secs(5),
        |snapshot| {
            snapshot.pending_interactions.is_empty()
                && snapshot.subagents.as_ref().is_some_and(|subagents| {
                    subagents
                        .running
                        .iter()
                        .any(|entry| entry.status == RunningSubagentStatus::Running)
                })
        },
    )
    .await;
    assert!(resumed.pending_interactions.is_empty());
    let persisted = read_persisted_rows(&db_path, session_id);
    assert_eq!(persisted.len(), 1);
    assert!(persisted
        .iter()
        .all(|row| row.event_type != "permission.resolved"
            && !row.payload.to_string().contains("tool_subagent_")));
    assert_no_legacy_mirrored_interaction_events(&mut session_event_rx, session_id);

    // The child's own original permission event still follows the normal
    // legacy persistence/broadcast path (only mirrored events are kept off it).
    let child_event = AgentSessionEvent::from_payload(
        child_session_id.to_string(),
        Some("turn-child-mirror".to_string()),
        SessionEventType::PermissionResolved,
        "trace-child-mirror",
        1,
        chrono::Utc::now(),
        &json!({
            "requestId": "perm_mirror_1",
            "toolCallId": "toolu_write",
            "toolName": "Write",
            "decision": "allow"
        }),
    );
    harness
        .service
        .ingest_agent_session_event_for_test(&child_event);
    let child_persisted = read_persisted_rows(&db_path, child_session_id);
    assert_eq!(child_persisted.len(), 1);
    assert_eq!(child_persisted[0].event_type, "permission.resolved");
    assert_eq!(
        child_persisted[0].payload["toolCallId"],
        json!("toolu_write")
    );
    let mut saw_child_legacy = false;
    while let Ok(payload) = session_event_rx.try_recv() {
        if payload.get("type").and_then(Json::as_str) != Some("session.event") {
            continue;
        }
        let event = &payload["event"];
        if event.get("sessionId").and_then(Json::as_str) == Some(child_session_id)
            && event.get("type").and_then(Json::as_str) == Some("permission.resolved")
        {
            assert_eq!(event["payload"]["toolCallId"], json!("toolu_write"));
            saw_child_legacy = true;
        }
    }
    assert!(
        saw_child_legacy,
        "child's own permission_resolved event must still reach the legacy bus"
    );
}
