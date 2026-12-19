//! Stop / cold-start settlement of V4 turn projections.
//!
//! Covers:
//! - `stop` on an active turn settles the projection as interrupted, clears the
//!   active-turn slot and lets the session run a new turn afterwards;
//! - `stop` on an active turn whose provider ignores cancellation falls back to
//!   an interrupted terminal within the grace period;
//! - `stop` on an orphan Running projection (no live turn) settles and notifies
//!   V4 subscribers;
//! - cold-start restore of persisted history ending in `turn.started` without a
//!   terminal settles as interrupted, persists the synthetic terminal, does not
//!   re-settle on a second restart, and accepts new turns.

mod common;

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use common::{
    args, call_json, call_raw, recv_json, ServiceHarness, TestDir, TEST_MODEL, TEST_PROVIDER,
};
use serde_json::{json, Value as Json};
use tokio::sync::oneshot;
use witcode_agent::error::CoreError;
use witcode_agent::provider::{ModelProvider, ModelRequest, ProviderCallContext};
use witcode_agent::types::{ModelTextResult, ModelUsage};
use witcode_agent_service::WitCodeAgentService;
use witcode_host::{AgentProviderResolver, StaticProviderResolver};
use witcode_rpc::{Channel, EventSubscription};
use witcode_v4::projection::SessionEvent as V4SessionEvent;
use witcode_v4::rows::{ConversationRow, TurnHeaderRow, TurnHeaderState};
use witcode_v4::snapshot::{ConversationSnapshot, SessionPhase, StopState};

// ── scripted providers ─────────────────────────────────────────────────────

fn text_result(text: &str) -> ModelTextResult {
    ModelTextResult {
        text: text.to_string(),
        text_blocks: None,
        finish_reason: "end_turn".to_string(),
        usage: ModelUsage::default(),
        reasoning: None,
        tool_calls: None,
        sources: None,
        provider_metadata: None,
        signed_reasoning_reset: false,
    }
}

/// Always answers with a fixed text reply; counts invocations.
struct TextProvider {
    reply: String,
    calls: Arc<AtomicUsize>,
}

impl TextProvider {
    fn new(reply: &str, calls: Arc<AtomicUsize>) -> Self {
        Self {
            reply: reply.to_string(),
            calls,
        }
    }
}

impl ModelProvider for TextProvider {
    fn stream_text<'a>(
        &'a self,
        _request: ModelRequest,
        _ctx: ProviderCallContext<'a>,
    ) -> witcode_agent::BoxFuture<'a, Result<ModelTextResult, CoreError>> {
        Box::pin(async move {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Ok(text_result(&self.reply))
        })
    }
}

/// First call hangs until cancelled (cooperatively) and reports that it was
/// entered; later calls return a fixed text reply.
struct CancellableBlockingProvider {
    started: Mutex<Option<oneshot::Sender<()>>>,
    calls: Arc<AtomicUsize>,
}

impl ModelProvider for CancellableBlockingProvider {
    fn stream_text<'a>(
        &'a self,
        _request: ModelRequest,
        ctx: ProviderCallContext<'a>,
    ) -> witcode_agent::BoxFuture<'a, Result<ModelTextResult, CoreError>> {
        Box::pin(async move {
            let call = self.calls.fetch_add(1, Ordering::SeqCst) + 1;
            if call == 1 {
                let started = self.started.lock().expect("started lock").take();
                if let Some(tx) = started {
                    let _ = tx.send(());
                }
                tokio::select! {
                    _ = ctx.cancel.cancelled() => {
                        return Err(CoreError::turn_cancelled());
                    }
                    _ = std::future::pending::<()>() => unreachable!(),
                }
            }
            Ok(text_result("reply after stop"))
        })
    }
}

/// First call hangs forever and deliberately ignores cancellation, simulating a
/// blocked tool/provider worker that never observes the cancel token.
struct UnresponsiveProvider {
    started: Mutex<Option<oneshot::Sender<()>>>,
}

impl ModelProvider for UnresponsiveProvider {
    fn stream_text<'a>(
        &'a self,
        _request: ModelRequest,
        _ctx: ProviderCallContext<'a>,
    ) -> witcode_agent::BoxFuture<'a, Result<ModelTextResult, CoreError>> {
        Box::pin(async move {
            let started = self.started.lock().expect("started lock").take();
            if let Some(tx) = started {
                let _ = tx.send(());
            }
            std::future::pending::<Result<ModelTextResult, CoreError>>().await
        })
    }
}

fn resolver_for(provider: Arc<dyn ModelProvider>) -> Arc<dyn AgentProviderResolver> {
    Arc::new(StaticProviderResolver::new(
        provider,
        TEST_PROVIDER,
        TEST_MODEL,
    ))
}

// ── channel / projection helpers ───────────────────────────────────────────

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

fn assert_interrupted(snapshot: &ConversationSnapshot) {
    assert_eq!(
        snapshot.control.phase,
        SessionPhase::CompletedInterrupted,
        "control: {:?}",
        snapshot.control
    );
    assert!(!snapshot.control.can_stop, "can_stop must be cleared");
    assert_eq!(snapshot.control.stop_state, StopState::Idle);
    assert!(
        snapshot.control.active_works.is_empty(),
        "active_works: {:?}",
        snapshot.control.active_works
    );
}

fn turn_headers(snapshot: &ConversationSnapshot) -> Vec<TurnHeaderRow> {
    snapshot
        .rows
        .window
        .iter()
        .filter_map(|row| match row {
            ConversationRow::TurnHeader(header) => Some(header.clone()),
            _ => None,
        })
        .collect()
}

fn turn_header_by_id(snapshot: &ConversationSnapshot, turn_id: &str) -> Option<TurnHeaderRow> {
    turn_headers(snapshot)
        .into_iter()
        .find(|header| header.base.turn_id == turn_id)
}

fn last_turn_header(snapshot: &ConversationSnapshot) -> TurnHeaderRow {
    turn_headers(snapshot)
        .pop()
        .expect("snapshot must contain a turn header")
}

fn snapshot_blob(snapshot: &ConversationSnapshot) -> String {
    serde_json::to_string(snapshot).expect("snapshot json")
}

fn is_settlement_frame(frame: &Json) -> bool {
    let blob = frame.to_string();
    frame["deliveryKind"] == json!("online")
        && frame.pointer("/frame/payload/kind") == Some(&json!("deltas"))
        && blob.contains("completedInterrupted")
        && blob.contains("\"canStop\":false")
}

// ── tests ──────────────────────────────────────────────────────────────────

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stop_active_turn_settles_interrupted_and_allows_next_turn() {
    let dir = TestDir::new("stop-active");
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let ws = workspace.to_string_lossy().to_string();
    let session_id = "ses-stop-active";

    let (started_tx, started_rx) = oneshot::channel();
    let calls = Arc::new(AtomicUsize::new(0));
    let provider = CancellableBlockingProvider {
        started: Mutex::new(Some(started_tx)),
        calls: Arc::clone(&calls),
    };
    let resolver = resolver_for(Arc::new(provider));
    let harness = ServiceHarness::new(&dir, Some(resolver)).await;
    let channel = harness.agent();
    handshake(&channel, "stop-active-client").await;
    create_session(&channel, &ws, session_id).await;
    let (mut frame_sub, _initial) =
        subscribe_conversation(&channel, &ws, session_id, "conn-stop-active").await;

    let ack = dispatch_command(
        &channel,
        &ws,
        "cmd-send-first",
        "sendText",
        session_id,
        json!({"text": "first turn that blocks"}),
    )
    .await;
    assert_eq!(ack["status"], json!("accepted"), "send ack: {ack}");
    tokio::time::timeout(Duration::from_secs(10), started_rx)
        .await
        .expect("provider did not start")
        .expect("provider start signal");
    let running = wait_for_snapshot(
        &harness.service,
        session_id,
        Duration::from_secs(5),
        |snapshot| snapshot.control.phase == SessionPhase::Running && snapshot.control.can_stop,
    )
    .await;
    assert_eq!(
        last_turn_header(&running).state,
        TurnHeaderState::Running,
        "the turn header must be Running before stop"
    );

    // The active-turn slot is observable through the deletion preview.
    let preview = call_json(
        &channel,
        "previewSessionDeletion",
        json!({"workspacePath": ws, "sessionId": session_id}),
    )
    .await;
    assert_eq!(
        preview["blockedReason"],
        json!("running"),
        "active turn should mark session busy: {preview}"
    );

    let stop_ack = dispatch_command(
        &channel,
        &ws,
        "cmd-stop-first",
        "stop",
        session_id,
        json!({}),
    )
    .await;
    assert_eq!(
        stop_ack["status"],
        json!("accepted"),
        "stop ack: {stop_ack}"
    );
    let stopped = wait_for_snapshot(
        &harness.service,
        session_id,
        Duration::from_secs(5),
        |snapshot| snapshot.control.phase == SessionPhase::CompletedInterrupted,
    )
    .await;
    assert_interrupted(&stopped);
    assert_eq!(
        last_turn_header(&stopped).state,
        TurnHeaderState::CompletedInterrupted
    );

    // Subscribers must receive the interrupted control/header deltas.
    let frame = wait_for_frame(&mut frame_sub, Duration::from_secs(5), is_settlement_frame).await;
    assert_eq!(frame["deliveryKind"], json!("online"));
    assert_eq!(frame.pointer("/frame/payload/kind"), Some(&json!("deltas")));

    let preview_after = call_json(
        &channel,
        "previewSessionDeletion",
        json!({"workspacePath": ws, "sessionId": session_id}),
    )
    .await;
    assert_ne!(
        preview_after["blockedReason"],
        json!("running"),
        "active turn slot must be cleared after stop: {preview_after}"
    );

    // The same session accepts a new turn after the interrupted one settled.
    let next_ack = dispatch_command(
        &channel,
        &ws,
        "cmd-send-second",
        "sendText",
        session_id,
        json!({"text": "second turn after stop"}),
    )
    .await;
    assert_eq!(
        next_ack["status"],
        json!("accepted"),
        "second send ack: {next_ack}"
    );
    let completed = wait_for_snapshot(
        &harness.service,
        session_id,
        Duration::from_secs(10),
        |snapshot| snapshot.control.phase == SessionPhase::CompletedSuccess,
    )
    .await;
    assert!(!completed.control.can_stop);
    assert_eq!(
        last_turn_header(&completed).state,
        TurnHeaderState::CompletedSuccess
    );
    assert_eq!(
        calls.load(Ordering::SeqCst),
        2,
        "both turns reached the provider"
    );
    let blob = snapshot_blob(&completed);
    assert!(
        blob.contains("second turn after stop"),
        "second input missing: {blob}"
    );

    // A stop on an already completed session is a harmless no-op: no extra
    // terminal event, no duplicate rows, no seq/revision bump.
    let before = harness
        .service
        .v4_runtime()
        .snapshot(session_id)
        .await
        .unwrap();
    let harmless = dispatch_command(
        &channel,
        &ws,
        "cmd-stop-idle",
        "stop",
        session_id,
        json!({}),
    )
    .await;
    assert_eq!(harmless["status"], json!("accepted"));
    tokio::time::sleep(Duration::from_millis(150)).await;
    let after = harness
        .service
        .v4_runtime()
        .snapshot(session_id)
        .await
        .unwrap();
    assert_eq!(after.seq, before.seq, "idle stop must not inject an event");
    assert_eq!(after.revision, before.revision);
    assert_eq!(after.rows.window.len(), before.rows.window.len());
    assert_eq!(
        last_turn_header(&after).state,
        TurnHeaderState::CompletedSuccess
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stop_active_turn_with_unresponsive_provider_falls_back_to_interrupted() {
    let dir = TestDir::new("stop-fallback");
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let ws = workspace.to_string_lossy().to_string();
    let session_id = "ses-stop-fallback";

    let (started_tx, started_rx) = oneshot::channel();
    let provider = UnresponsiveProvider {
        started: Mutex::new(Some(started_tx)),
    };
    let resolver = resolver_for(Arc::new(provider));
    let harness = ServiceHarness::new(&dir, Some(resolver)).await;
    let channel = harness.agent();
    handshake(&channel, "stop-fallback-client").await;
    create_session(&channel, &ws, session_id).await;
    let (mut frame_sub, _initial) =
        subscribe_conversation(&channel, &ws, session_id, "conn-stop-fallback").await;

    let ack = dispatch_command(
        &channel,
        &ws,
        "cmd-send-hung",
        "sendText",
        session_id,
        json!({"text": "turn with an unresponsive provider"}),
    )
    .await;
    assert_eq!(ack["status"], json!("accepted"), "send ack: {ack}");
    tokio::time::timeout(Duration::from_secs(10), started_rx)
        .await
        .expect("provider did not start")
        .expect("provider start signal");
    let running = wait_for_snapshot(
        &harness.service,
        session_id,
        Duration::from_secs(5),
        |snapshot| snapshot.control.phase == SessionPhase::Running && snapshot.control.can_stop,
    )
    .await;
    assert_eq!(last_turn_header(&running).state, TurnHeaderState::Running);
    let preview = call_json(
        &channel,
        "previewSessionDeletion",
        json!({"workspacePath": ws, "sessionId": session_id}),
    )
    .await;
    assert_eq!(preview["blockedReason"], json!("running"));

    let stop_ack = dispatch_command(
        &channel,
        &ws,
        "cmd-stop-hung",
        "stop",
        session_id,
        json!({}),
    )
    .await;
    assert_eq!(
        stop_ack["status"],
        json!("accepted"),
        "stop ack: {stop_ack}"
    );
    let settled = wait_for_snapshot(
        &harness.service,
        session_id,
        Duration::from_secs(6),
        |snapshot| snapshot.control.phase == SessionPhase::CompletedInterrupted,
    )
    .await;
    assert_interrupted(&settled);
    assert_eq!(
        last_turn_header(&settled).state,
        TurnHeaderState::CompletedInterrupted
    );
    let frame = wait_for_frame(&mut frame_sub, Duration::from_secs(5), is_settlement_frame).await;
    assert_eq!(frame["deliveryKind"], json!("online"));

    let preview_after = call_json(
        &channel,
        "previewSessionDeletion",
        json!({"workspacePath": ws, "sessionId": session_id}),
    )
    .await;
    assert_ne!(
        preview_after["blockedReason"],
        json!("running"),
        "stop must release the active turn slot even for a hung provider: {preview_after}"
    );

    // Repeated stop on the settled projection must not inject another terminal.
    let before = harness
        .service
        .v4_runtime()
        .snapshot(session_id)
        .await
        .unwrap();
    let again = dispatch_command(
        &channel,
        &ws,
        "cmd-stop-again",
        "stop",
        session_id,
        json!({}),
    )
    .await;
    assert_eq!(again["status"], json!("accepted"));
    tokio::time::sleep(Duration::from_millis(1500)).await;
    let after = harness
        .service
        .v4_runtime()
        .snapshot(session_id)
        .await
        .unwrap();
    assert_eq!(
        after.seq, before.seq,
        "settled projection must not be settled twice"
    );
    assert_eq!(after.revision, before.revision);
    assert_eq!(after.rows.window.len(), before.rows.window.len());
    assert_interrupted(&after);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stop_orphan_running_projection_settles_and_notifies_subscriber() {
    let dir = TestDir::new("stop-orphan");
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let ws = workspace.to_string_lossy().to_string();
    let session_id = "ses-stop-orphan";

    let calls = Arc::new(AtomicUsize::new(0));
    let resolver = resolver_for(Arc::new(TextProvider::new("unused", Arc::clone(&calls))));
    let harness = ServiceHarness::new(&dir, Some(resolver)).await;
    let channel = harness.agent();
    handshake(&channel, "stop-orphan-client").await;
    create_session(&channel, &ws, session_id).await;
    let (mut frame_sub, _initial) =
        subscribe_conversation(&channel, &ws, session_id, "conn-stop-orphan").await;

    // Simulate an orphan Running projection: the V4 projection has an open
    // agent turn header but the service has no active_turn slot for it.
    let timestamp = now_ms();
    let orphan_turn_id = "turn_orphan_1";
    let event = V4SessionEvent {
        id: "evt-orphan-turn-started".to_string(),
        session_id: session_id.to_string(),
        turn_id: Some(orphan_turn_id.to_string()),
        event_type: "turn_started".to_string(),
        timestamp,
        trace_id: "trace-orphan".to_string(),
        sequence_number: 0,
        payload: json!({
            "input": "orphan turn input",
            "turnNumber": 1,
            "inputId": "input-orphan",
            "messageId": "msg-orphan",
            "foregroundExecutionId": "fg-orphan",
            "executionStartedAt": timestamp,
            "mode": "build",
            "planEnabled": false,
        }),
    };
    harness
        .service
        .v4_runtime()
        .ingest_event_auto(event)
        .await
        .expect("inject orphan turn_started");
    let running = wait_for_snapshot(
        &harness.service,
        session_id,
        Duration::from_secs(5),
        |snapshot| snapshot.control.phase == SessionPhase::Running && snapshot.control.can_stop,
    )
    .await;
    assert_eq!(
        turn_header_by_id(&running, orphan_turn_id).map(|header| header.state),
        Some(TurnHeaderState::Running)
    );
    assert!(!running.control.active_works.is_empty());
    let preview = call_json(
        &channel,
        "previewSessionDeletion",
        json!({"workspacePath": ws, "sessionId": session_id}),
    )
    .await;
    assert_ne!(
        preview["blockedReason"],
        json!("running"),
        "orphan has no active turn: {preview}"
    );

    let stop_ack = dispatch_command(
        &channel,
        &ws,
        "cmd-stop-orphan",
        "stop",
        session_id,
        json!({}),
    )
    .await;
    assert_eq!(
        stop_ack["status"],
        json!("accepted"),
        "stop ack: {stop_ack}"
    );
    let settled = wait_for_snapshot(
        &harness.service,
        session_id,
        Duration::from_secs(3),
        |snapshot| snapshot.control.phase == SessionPhase::CompletedInterrupted,
    )
    .await;
    assert_interrupted(&settled);
    let header = turn_header_by_id(&settled, orphan_turn_id).expect("orphan turn header");
    assert_eq!(header.state, TurnHeaderState::CompletedInterrupted);

    // The subscriber must observe the settlement as an online delta frame
    // without resubscribing or waiting for a manual resync.
    let frame = wait_for_frame(&mut frame_sub, Duration::from_secs(3), is_settlement_frame).await;
    assert_eq!(frame["deliveryKind"], json!("online"));
    assert_eq!(frame.pointer("/frame/payload/kind"), Some(&json!("deltas")));
    assert!(
        frame.to_string().contains("state.updated"),
        "frame: {frame}"
    );

    // The synthetic terminal is persisted for future cold starts and the
    // operation is idempotent.
    let db_path =
        witcode_host::WitcodePaths::with_base_dir(dir.path().join("data")).session_db_path();
    let conn = rusqlite::Connection::open(&db_path).expect("open session db");
    let count: i64 = conn
        .query_row(
            "select count(*) from witcode_agent_session_events \
             where session_id = ?1 and turn_id = ?2 and type = 'turn.completed'",
            rusqlite::params![session_id, orphan_turn_id],
            |row| row.get(0),
        )
        .expect("count persisted synthetic terminal");
    assert_eq!(count, 1, "orphan settlement must be persisted once");
    let payload_json: String = conn
        .query_row(
            "select payload from witcode_agent_session_events \
             where session_id = ?1 and turn_id = ?2 and type = 'turn.completed'",
            rusqlite::params![session_id, orphan_turn_id],
            |row| row.get(0),
        )
        .expect("synthetic terminal payload");
    drop(conn);
    let payload: Json = serde_json::from_str(&payload_json).expect("payload json");
    assert_eq!(payload["resultType"], json!("cancelled"));

    let before = harness
        .service
        .v4_runtime()
        .snapshot(session_id)
        .await
        .unwrap();
    let again = dispatch_command(
        &channel,
        &ws,
        "cmd-stop-orphan-again",
        "stop",
        session_id,
        json!({}),
    )
    .await;
    assert_eq!(again["status"], json!("accepted"));
    tokio::time::sleep(Duration::from_millis(150)).await;
    let after = harness
        .service
        .v4_runtime()
        .snapshot(session_id)
        .await
        .unwrap();
    assert_eq!(
        after.seq, before.seq,
        "second stop must not inject another terminal"
    );
    assert_eq!(after.revision, before.revision);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stop_on_idle_session_is_harmless() {
    let dir = TestDir::new("stop-idle");
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let ws = workspace.to_string_lossy().to_string();
    let session_id = "ses-stop-idle";

    let calls = Arc::new(AtomicUsize::new(0));
    let resolver = resolver_for(Arc::new(TextProvider::new("unused", Arc::clone(&calls))));
    let harness = ServiceHarness::new(&dir, Some(resolver)).await;
    let channel = harness.agent();
    handshake(&channel, "stop-idle-client").await;
    create_session(&channel, &ws, session_id).await;
    let (_frame_sub, _initial) =
        subscribe_conversation(&channel, &ws, session_id, "conn-stop-idle").await;
    let before = harness
        .service
        .v4_runtime()
        .snapshot(session_id)
        .await
        .unwrap();
    assert!(!before.control.can_stop);

    let ack = dispatch_command(
        &channel,
        &ws,
        "cmd-stop-idle",
        "stop",
        session_id,
        json!({}),
    )
    .await;
    assert_eq!(ack["status"], json!("accepted"));
    tokio::time::sleep(Duration::from_millis(150)).await;
    let after = harness
        .service
        .v4_runtime()
        .snapshot(session_id)
        .await
        .unwrap();
    assert_eq!(after.seq, before.seq, "idle stop must not inject any event");
    assert_eq!(after.revision, before.revision);
    assert_eq!(after.rows.window.len(), before.rows.window.len());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cold_start_restore_settles_dangling_running_turn_and_continues() {
    let dir = TestDir::new("restore-crashed");
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let ws = workspace.to_string_lossy().to_string();
    let session_id = "ses-restore-crashed";
    let db_path =
        witcode_host::WitcodePaths::with_base_dir(dir.path().join("data")).session_db_path();

    // First run: one normal turn so the session exists in the native session
    // store and the agent event table is provisioned.
    {
        let calls = Arc::new(AtomicUsize::new(0));
        let resolver = resolver_for(Arc::new(TextProvider::new("first reply", calls)));
        let harness = ServiceHarness::new(&dir, Some(resolver)).await;
        let channel = harness.agent();
        handshake(&channel, "restore-crashed-first").await;
        create_session(&channel, &ws, session_id).await;
        let (_frame_sub, _initial) =
            subscribe_conversation(&channel, &ws, session_id, "conn-restore-first").await;
        let ack = dispatch_command(
            &channel,
            &ws,
            "cmd-first-turn",
            "sendText",
            session_id,
            json!({"text": "first turn before crash"}),
        )
        .await;
        assert_eq!(ack["status"], json!("accepted"), "first send ack: {ack}");
        let done = wait_for_snapshot(
            &harness.service,
            session_id,
            Duration::from_secs(10),
            |snapshot| snapshot.control.phase == SessionPhase::CompletedSuccess,
        )
        .await;
        assert_eq!(
            last_turn_header(&done).state,
            TurnHeaderState::CompletedSuccess
        );
        // The projection snapshot updates before the listener persists the
        // terminal protocol event; wait until it is durable before seeding.
        wait_for_persisted_turn_completed(&db_path, session_id).await;
    }
    wait_until_session_db_writable(&dir).await;

    // Seed a persisted turn.started with no terminal event, as left behind by
    // a process killed while a turn/tool was still running.
    let dangling_seq = {
        let conn = rusqlite::Connection::open(&db_path).expect("open session db");
        let max_native = table_max_seq(&conn, "witcode_session_events", session_id);
        let max_agent = table_max_seq(&conn, "witcode_agent_session_events", session_id);
        let seq = max_native.max(max_agent) + 1;
        let timestamp = now_ms();
        let payload = json!({
            "turnNumber": 2,
            "input": "crashed turn input",
            "executionStartedAt": timestamp,
            "inputId": "input-crashed",
            "messageId": "msg-crashed",
            "foregroundExecutionId": "fg-crashed",
            "mode": "build",
            "planEnabled": false,
        });
        conn.execute(
            "insert into witcode_agent_session_events \
             (session_id, seq, event_id, turn_id, trace_id, timestamp, delivery_kind, type, payload) \
             values (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            rusqlite::params![
                session_id,
                seq,
                "evt-crashed-turn-started",
                "turn_crashed_1",
                "trace-crashed-1",
                timestamp,
                Option::<String>::None,
                "turn.started",
                payload.to_string(),
            ],
        )
        .expect("insert dangling turn.started");
        seq
    };

    // Second start (cold): restore must settle the dangling Running turn as
    // CompletedInterrupted and persist the synthetic terminal.
    let (restored_seq, synthetic_seq) = {
        let calls = Arc::new(AtomicUsize::new(0));
        let resolver = resolver_for(Arc::new(TextProvider::new("unused", calls)));
        let harness = ServiceHarness::new(&dir, Some(resolver)).await;
        let channel = harness.agent();
        handshake(&channel, "restore-crashed-second").await;
        let (_frame_sub, initial) =
            subscribe_conversation(&channel, &ws, session_id, "conn-restore-second").await;
        let snapshot = &initial["frame"]["payload"]["snapshot"];
        assert_eq!(snapshot["sessionId"], json!(session_id));
        assert_eq!(
            snapshot.pointer("/control/phase"),
            Some(&json!("completedInterrupted")),
            "restored control must not stay Running: {snapshot}"
        );
        assert_eq!(snapshot.pointer("/control/canStop"), Some(&json!(false)));
        assert_eq!(snapshot.pointer("/control/stopState"), Some(&json!("idle")));
        assert_eq!(snapshot.pointer("/control/activeWorks"), Some(&json!([])));
        let seq = snapshot["seq"].as_i64().expect("restored snapshot seq");
        assert!(
            seq > dangling_seq,
            "restored snapshot seq {seq} must advance past the dangling event {dangling_seq}"
        );
        let blob = snapshot.to_string();
        assert!(
            blob.contains("crashed turn input"),
            "restored history missing input: {blob}"
        );
        let rows = snapshot["rows"]["window"]
            .as_array()
            .expect("snapshot rows");
        let crashed_header = rows
            .iter()
            .find(|row| {
                row["kind"] == json!("turnHeader") && row["turnId"] == json!("turn_crashed_1")
            })
            .unwrap_or_else(|| panic!("missing turn_crashed_1 header in {snapshot}"));
        assert_eq!(crashed_header["state"], json!("completedInterrupted"));
        assert!(
            rows.iter().any(|row| row["kind"] == json!("turnHeader")
                && row["state"] == json!("completedSuccess")),
            "earlier completed turn header must be preserved: {snapshot}"
        );

        let typed = wait_for_snapshot(
            &harness.service,
            session_id,
            Duration::from_secs(5),
            |snapshot| snapshot.control.phase == SessionPhase::CompletedInterrupted,
        )
        .await;
        assert_interrupted(&typed);
        assert_eq!(
            turn_header_by_id(&typed, "turn_crashed_1").map(|header| header.state),
            Some(TurnHeaderState::CompletedInterrupted)
        );

        let conn = rusqlite::Connection::open(&db_path).expect("open session db");
        let (count, persisted_seq, payload_json): (i64, i64, String) = conn
            .query_row(
                "select count(*), max(seq), coalesce(max(payload), '{}') from witcode_agent_session_events \
                 where session_id = ?1 and turn_id = ?2 and type = 'turn.completed'",
                rusqlite::params![session_id, "turn_crashed_1"],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .expect("query persisted synthetic terminal");
        drop(conn);
        assert_eq!(
            count, 1,
            "restore must persist exactly one synthetic terminal"
        );
        assert!(
            persisted_seq > dangling_seq,
            "synthetic terminal seq {persisted_seq} must exceed dangling seq {dangling_seq}"
        );
        let payload: Json = serde_json::from_str(&payload_json).expect("terminal payload json");
        assert_eq!(payload["resultType"], json!("cancelled"));
        (seq, persisted_seq)
    };
    wait_until_session_db_writable(&dir).await;

    // Third start: the persisted synthetic terminal replays directly, so no
    // second settlement is injected and the session can run a new turn.
    {
        let calls = Arc::new(AtomicUsize::new(0));
        let resolver = resolver_for(Arc::new(TextProvider::new(
            "continued after recovery",
            Arc::clone(&calls),
        )));
        let harness = ServiceHarness::new(&dir, Some(resolver)).await;
        let channel = harness.agent();
        handshake(&channel, "restore-crashed-third").await;
        let (_frame_sub, initial) =
            subscribe_conversation(&channel, &ws, session_id, "conn-restore-third").await;
        let snapshot = &initial["frame"]["payload"]["snapshot"];
        assert_eq!(
            snapshot.pointer("/control/phase"),
            Some(&json!("completedInterrupted")),
            "replayed terminal must restore CompletedInterrupted: {snapshot}"
        );
        assert_eq!(snapshot.pointer("/control/canStop"), Some(&json!(false)));
        let replayed_seq = snapshot["seq"].as_i64().expect("replayed snapshot seq");
        assert!(
            replayed_seq >= restored_seq,
            "snapshot seq {replayed_seq} must not rewind behind {restored_seq}"
        );
        let conn = rusqlite::Connection::open(&db_path).expect("open session db");
        let (count, persisted_after): (i64, i64) = conn
            .query_row(
                "select count(*), coalesce(max(seq), 0) from witcode_agent_session_events \
                 where session_id = ?1 and turn_id = ?2 and type = 'turn.completed'",
                rusqlite::params![session_id, "turn_crashed_1"],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .expect("count synthetic terminals after replay");
        drop(conn);
        assert_eq!(count, 1, "second cold start must not re-settle");
        assert_eq!(
            persisted_after, synthetic_seq,
            "replay must not inject a second synthetic terminal"
        );
        let typed = wait_for_snapshot(
            &harness.service,
            session_id,
            Duration::from_secs(5),
            |snapshot| snapshot.control.phase == SessionPhase::CompletedInterrupted,
        )
        .await;
        assert_interrupted(&typed);

        let ack = dispatch_command(
            &channel,
            &ws,
            "cmd-continue-after-crash",
            "sendText",
            session_id,
            json!({"text": "continue after crash"}),
        )
        .await;
        assert_eq!(ack["status"], json!("accepted"), "continue send ack: {ack}");
        let completed = wait_for_snapshot(
            &harness.service,
            session_id,
            Duration::from_secs(10),
            |snapshot| snapshot.control.phase == SessionPhase::CompletedSuccess,
        )
        .await;
        assert!(!completed.control.can_stop);
        assert_eq!(
            last_turn_header(&completed).state,
            TurnHeaderState::CompletedSuccess
        );
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "continuation reached the provider"
        );
        assert!(completed.seq > restored_seq);
        assert!(snapshot_blob(&completed).contains("continue after crash"));
    }
}

// ── low-level helpers ──────────────────────────────────────────────────────

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as i64)
        .unwrap_or(0)
}

fn table_max_seq(conn: &rusqlite::Connection, table: &str, session_id: &str) -> i64 {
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

/// Waits until the first turn's `turn.completed` protocol event is persisted.
async fn wait_for_persisted_turn_completed(db_path: &std::path::Path, session_id: &str) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        let persisted = rusqlite::Connection::open(db_path)
            .ok()
            .and_then(|conn| {
                conn.query_row(
                    "select count(*) from witcode_agent_session_events \
                     where session_id = ?1 and type = 'turn.completed'",
                    [session_id],
                    |row| row.get::<_, i64>(0),
                )
                .ok()
            })
            .unwrap_or(0);
        if persisted > 0 {
            return;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "first turn was not persisted in time"
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

/// Waits until the session SQLite database accepts a write transaction again.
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
