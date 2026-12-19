//! Command inbox: idempotent duplicates, request identity conflicts, CAS ordering,
//! host-deferred forks, guards, persistent lookup chain, LRU eviction, in-flight waits,
//! per-session FIFO admission and query semantics.

use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::Mutex;

use pretty_assertions::assert_eq;
use serde_json::{json, Value};
use witcode_v4::command::{
    parse_command_envelope, CommandAck, CommandAckStatus, CommandFinal, CommandKey,
    CommandQueryResultValue, CommandResult, InputDelivery,
};
use witcode_v4::constants::{limits, COMMAND_QUERY_UNAVAILABLE_REASON};
use witcode_v4::inbox::{
    apply_command_final, request_identity, CommandInbox, CommandInboxHost, CommandInboxOutcome,
    GuardDecision,
};

#[derive(Default)]
struct HostState {
    revision: i64,
    log_epoch: String,
    validate_target: Option<GuardDecision>,
    guard: Option<GuardDecision>,
    lookups: Vec<&'static str>,
    lookup_result: Option<CommandAck>,
    fail_lookup: Option<&'static str>,
    session_missing: bool,
}

struct TestHost {
    state: Mutex<HostState>,
    now: AtomicI64,
}

impl TestHost {
    fn new() -> Self {
        Self {
            state: Mutex::new(HostState {
                revision: 0,
                log_epoch: "epoch-1".to_string(),
                ..HostState::default()
            }),
            now: AtomicI64::new(1_000),
        }
    }

    fn set(&self, update: impl FnOnce(&mut HostState)) {
        update(&mut self.state.lock().unwrap());
    }

    fn lookup(&self, name: &'static str) -> Result<Option<CommandAck>, String> {
        let mut state = self.state.lock().unwrap();
        state.lookups.push(name);
        if state.fail_lookup == Some(name) {
            return Err("storage offline".to_string());
        }
        Ok(state.lookup_result.clone())
    }
}

impl CommandInboxHost for TestHost {
    fn get_revision(&self, _session_id: &str) -> Option<i64> {
        let state = self.state.lock().unwrap();
        if state.session_missing {
            None
        } else {
            Some(state.revision)
        }
    }
    fn get_log_epoch(&self, _session_id: &str) -> Option<String> {
        Some(self.state.lock().unwrap().log_epoch.clone())
    }
    fn validate_row_target(
        &self,
        _envelope: &witcode_v4::command::ParsedCommandEnvelope,
    ) -> GuardDecision {
        self.state
            .lock()
            .unwrap()
            .validate_target
            .clone()
            .unwrap_or(GuardDecision::Allow)
    }
    fn guard(&self, _envelope: &witcode_v4::command::ParsedCommandEnvelope) -> GuardDecision {
        self.state
            .lock()
            .unwrap()
            .guard
            .clone()
            .unwrap_or(GuardDecision::Allow)
    }
    fn lookup_transcript_command(&self, _key: &CommandKey) -> Result<Option<CommandAck>, String> {
        self.lookup("transcript")
    }
    fn lookup_timeline_command(&self, _key: &CommandKey) -> Result<Option<CommandAck>, String> {
        self.lookup("timeline")
    }
    fn lookup_child_command(&self, _key: &CommandKey) -> Result<Option<CommandAck>, String> {
        self.lookup("child")
    }
    fn lookup_discarded_command(&self, _key: &CommandKey) -> Result<Option<CommandAck>, String> {
        self.lookup("discarded")
    }
    fn now(&self) -> i64 {
        self.now.fetch_add(7, Ordering::SeqCst)
    }
}

fn build_inbox() -> (std::sync::Arc<TestHost>, CommandInbox) {
    let host = std::sync::Arc::new(TestHost::new());
    let inbox = CommandInbox::new(host.clone());
    (host, inbox)
}

fn base_raw(command_id: &str, ty: &str, payload: Value) -> Value {
    json!({
        "commandId": command_id,
        "clientId": "client-1",
        "sessionId": "session-1",
        "issuedAt": 1_700_000_000_000i64,
        "type": ty,
        "payload": payload
    })
}

fn send_text(command_id: &str, text: &str) -> Value {
    base_raw(command_id, "sendText", json!({ "text": text }))
}

fn raw_row_target(
    command_id: &str,
    ty: &str,
    base_revision: i64,
    base_log_epoch: &str,
    extra: Value,
) -> Value {
    let mut payload = json!({ "target": { "rowId": 3, "entityId": "row-3" } });
    if let (Some(target), Some(extra)) = (payload.as_object_mut(), extra.as_object()) {
        for (key, value) in extra {
            target.insert(key.clone(), value.clone());
        }
    }
    let mut raw = base_raw(command_id, ty, payload);
    let object = raw.as_object_mut().unwrap();
    object.insert("baseRevision".into(), json!(base_revision));
    object.insert("baseLogEpoch".into(), json!(base_log_epoch));
    raw
}

fn accepted_final(result: Option<CommandResult>) -> CommandFinal {
    CommandFinal {
        status: Some(CommandAckStatus::Accepted),
        result,
        ..CommandFinal::default()
    }
}

struct Settled {
    ack: CommandAck,
    admission_seq: i64,
    queue_item_id: String,
}

async fn execute_and_settle(
    inbox: &CommandInbox,
    raw: Value,
    final_state: CommandFinal,
) -> Settled {
    match inbox.handle(raw).await {
        CommandInboxOutcome::Execute(execute) => {
            let admission_seq = execute.admission_seq;
            let queue_item_id = execute.queue_item_id.clone();
            let ack = apply_command_final(execute.ack.clone(), final_state.clone());
            execute.settle(final_state);
            tokio::task::yield_now().await;
            Settled {
                ack,
                admission_seq,
                queue_item_id,
            }
        }
        CommandInboxOutcome::Ack(ack) => panic!("expected execute, got ack: {ack:?}"),
    }
}

#[tokio::test]
async fn settled_commands_are_remembered_and_duplicates_deduplicate() {
    let (host, inbox) = build_inbox();
    host.set(|state| state.revision = 5);
    let raw = send_text("cmd-1", "hello");
    let settled = execute_and_settle(
        &inbox,
        raw.clone(),
        accepted_final(Some(CommandResult::InputDisposition {
            delivery: InputDelivery::StartNow,
        })),
    )
    .await;
    assert_eq!(settled.ack.status, CommandAckStatus::Accepted);
    assert_eq!(settled.ack.revision_at_decision, 5);
    assert_eq!(settled.admission_seq, 1);
    assert_eq!(settled.queue_item_id, "queue_cmd-1");
    assert_eq!(inbox.admission_seq("session-1").await, 1);
    assert_eq!(inbox.settled_len("session-1").await, 1);

    match inbox.handle(raw.clone()).await {
        CommandInboxOutcome::Ack(ack) => {
            assert_eq!(ack.status, CommandAckStatus::Duplicate);
            assert_eq!(ack.command_id, "cmd-1");
            assert_eq!(ack.revision_at_decision, 5);
            assert_eq!(
                ack.result,
                Some(CommandResult::InputDisposition {
                    delivery: InputDelivery::StartNow
                })
            );
        }
        _ => panic!("duplicate must not execute"),
    }
    // Acknowledging twice must not change admission sequence.
    assert_eq!(inbox.admission_seq("session-1").await, 1);

    // Failed finals are kept as failed on duplicate retries.
    let failed_raw = send_text("cmd-fail", "boom");
    match inbox.handle(failed_raw.clone()).await {
        CommandInboxOutcome::Execute(execute) => {
            let ack = apply_command_final(
                execute.ack.clone(),
                CommandFinal {
                    status: Some(CommandAckStatus::Failed),
                    reason_code: Some("proto.executorCrashed".into()),
                    ..CommandFinal::default()
                },
            );
            assert_eq!(ack.status, CommandAckStatus::Failed);
            execute.settle(CommandFinal {
                status: Some(CommandAckStatus::Failed),
                reason_code: Some("proto.executorCrashed".into()),
                ..CommandFinal::default()
            });
            tokio::task::yield_now().await;
        }
        CommandInboxOutcome::Ack(ack) => panic!("expected execute, got {ack:?}"),
    }
    match inbox.handle(failed_raw).await {
        CommandInboxOutcome::Ack(ack) => {
            assert_eq!(ack.status, CommandAckStatus::Failed);
            assert_eq!(ack.reason_code.as_deref(), Some("proto.executorCrashed"));
        }
        _ => panic!("failed duplicate must not execute"),
    }
}

#[tokio::test]
async fn dropped_execute_settles_as_failed() {
    let (_host, inbox) = build_inbox();
    let raw = send_text("cmd-drop", "hello");
    match inbox.handle(raw.clone()).await {
        CommandInboxOutcome::Execute(execute) => {
            drop(execute);
            tokio::task::yield_now().await;
        }
        _ => panic!("expected execute"),
    }
    match inbox.handle(raw).await {
        CommandInboxOutcome::Ack(ack) => {
            assert_eq!(ack.status, CommandAckStatus::Failed);
            assert_eq!(ack.reason_code.as_deref(), Some("proto.executeDropped"));
        }
        _ => panic!("expected dropped ack"),
    }
}

#[tokio::test]
async fn persistent_lookup_chain_order_and_unavailable_mapping() {
    let (host, inbox) = build_inbox();
    // Nothing persisted: all four lookups are tried in order, then execute.
    let settled = execute_and_settle(&inbox, send_text("cmd-1", "a"), accepted_final(None)).await;
    assert_eq!(settled.admission_seq, 1);
    {
        let state = host.state.lock().unwrap();
        // Two passes: before the session gate and the post-gate recheck.
        assert_eq!(
            state.lookups,
            vec![
                "transcript",
                "timeline",
                "child",
                "discarded",
                "transcript",
                "timeline",
                "child",
                "discarded"
            ]
        );
    }

    // Transcript hit short-circuits later lookups and is returned as duplicate.
    host.set(|state| {
        state.lookups.clear();
        state.lookup_result = Some(CommandAck::accepted("cmd-persisted", 9));
    });
    match inbox.handle(send_text("cmd-persisted", "a")).await {
        CommandInboxOutcome::Ack(ack) => {
            assert_eq!(ack.command_id, "cmd-persisted");
            assert_eq!(ack.status, CommandAckStatus::Duplicate);
        }
        _ => panic!("persisted command must not execute"),
    }
    assert_eq!(host.state.lock().unwrap().lookups, vec!["transcript"]);

    // Lookup error maps to failed fault.command.queryUnavailable.
    host.set(|state| {
        state.lookups.clear();
        state.lookup_result = None;
        state.fail_lookup = Some("transcript");
        state.revision = 11;
    });
    match inbox.handle(send_text("cmd-2", "b")).await {
        CommandInboxOutcome::Ack(ack) => {
            assert_eq!(ack.status, CommandAckStatus::Failed);
            assert_eq!(
                ack.reason_code.as_deref(),
                Some(COMMAND_QUERY_UNAVAILABLE_REASON)
            );
            assert_eq!(ack.revision_at_decision, 11);
        }
        _ => panic!("lookup failure must not execute"),
    }
    // Failed lookups stop the chain.
    assert_eq!(host.state.lock().unwrap().lookups, vec!["transcript"]);

    // Timeline failure is observed when transcript is clear.
    host.set(|state| {
        state.lookups.clear();
        state.fail_lookup = Some("timeline");
    });
    match &inbox
        .query(&[CommandKey {
            session_id: Some("session-1".into()),
            command_id: "cmd-2".into(),
        }])
        .await[0]
    {
        (_, CommandQueryResultValue::Ack(ack)) => {
            assert_eq!(ack.status, CommandAckStatus::Failed);
            assert_eq!(
                ack.reason_code.as_deref(),
                Some(COMMAND_QUERY_UNAVAILABLE_REASON)
            );
        }
        other => panic!("unexpected query result: {other:?}"),
    }
    assert_eq!(
        host.state.lock().unwrap().lookups,
        vec!["transcript", "timeline"]
    );
}

#[tokio::test]
async fn cas_stale_log_epoch_precedes_stale_revision_and_host_deferred_fork() {
    let (host, inbox) = build_inbox();
    host.set(|state| {
        state.revision = 5;
        state.log_epoch = "epoch-new".into();
    });

    // Row target: wrong epoch AND wrong revision -> staleLogEpoch wins.
    let raw = raw_row_target("cmd-rewind", "applyFileRewind", 1, "epoch-old", json!({}));
    match inbox.handle(raw).await {
        CommandInboxOutcome::Ack(ack) => {
            assert_eq!(ack.status, CommandAckStatus::Stale);
            assert_eq!(ack.reason_code.as_deref(), Some("proto.staleLogEpoch"));
            assert_eq!(ack.revision_at_decision, 5);
        }
        _ => panic!("expected stale ack"),
    }

    // Correct epoch, wrong revision -> staleRevision.
    let raw = raw_row_target("cmd-rewind", "applyFileRewind", 4, "epoch-new", json!({}));
    match inbox.handle(raw).await {
        CommandInboxOutcome::Ack(ack) => {
            assert_eq!(ack.status, CommandAckStatus::Stale);
            assert_eq!(ack.reason_code.as_deref(), Some("proto.staleRevision"));
        }
        _ => panic!("expected stale ack"),
    }

    // Stale decisions are not remembered; resubmitting with current revision executes.
    let raw = raw_row_target("cmd-rewind", "applyFileRewind", 5, "epoch-new", json!({}));
    let settled = execute_and_settle(&inbox, raw, accepted_final(None)).await;
    assert_eq!(settled.ack.status, CommandAckStatus::Accepted);

    // Non-row CAS command only needs baseRevision.
    let mut raw = base_raw("cmd-auto", "setAutoDrain", json!({ "autoDrain": true }));
    raw.as_object_mut()
        .unwrap()
        .insert("baseRevision".into(), json!(4));
    match inbox.handle(raw.clone()).await {
        CommandInboxOutcome::Ack(ack) => {
            assert_eq!(ack.status, CommandAckStatus::Stale);
            assert_eq!(ack.reason_code.as_deref(), Some("proto.staleRevision"));
        }
        _ => panic!("expected stale"),
    }
    raw.as_object_mut()
        .unwrap()
        .insert("baseRevision".into(), json!(5));
    let settled = execute_and_settle(&inbox, raw, accepted_final(None)).await;
    assert_eq!(settled.ack.status, CommandAckStatus::Accepted);

    // Host-deferred fork: targetCwd present skips baseRevision comparison but validates epoch.
    let fork_payload = json!({
        "target": { "rowId": 3, "entityId": "row-3" },
        "targetCwd": {
            "cwd": "/work/tree",
            "childSessionId": "child-session-1",
            "worktreeCreation": {
                "path": "/work/tree",
                "sha": "abcdef123456",
                "output": "worktree created"
            }
        }
    });
    let mut fork = base_raw("cmd-fork", "forkAssistant", fork_payload);
    fork.as_object_mut()
        .unwrap()
        .insert("baseRevision".into(), json!(1));
    fork.as_object_mut()
        .unwrap()
        .insert("baseLogEpoch".into(), json!("epoch-new"));
    let settled = execute_and_settle(&inbox, fork.clone(), accepted_final(None)).await;
    assert_eq!(settled.ack.status, CommandAckStatus::Accepted);

    // Wrong epoch still fails first for the deferred fork.
    let mut fork_wrong_epoch = fork.clone();
    fork_wrong_epoch
        .as_object_mut()
        .unwrap()
        .insert("commandId".into(), json!("cmd-fork-2"));
    fork_wrong_epoch
        .as_object_mut()
        .unwrap()
        .insert("baseLogEpoch".into(), json!("epoch-old"));
    match inbox.handle(fork_wrong_epoch).await {
        CommandInboxOutcome::Ack(ack) => {
            assert_eq!(ack.status, CommandAckStatus::Stale);
            assert_eq!(ack.reason_code.as_deref(), Some("proto.staleLogEpoch"));
        }
        _ => panic!("expected stale"),
    }

    // Fork without targetCwd still checks revision.
    let mut plain_fork = base_raw(
        "cmd-fork-3",
        "forkAssistant",
        json!({ "target": { "rowId": 3, "entityId": "row-3" } }),
    );
    plain_fork
        .as_object_mut()
        .unwrap()
        .insert("baseRevision".into(), json!(1));
    plain_fork
        .as_object_mut()
        .unwrap()
        .insert("baseLogEpoch".into(), json!("epoch-new"));
    match inbox.handle(plain_fork).await {
        CommandInboxOutcome::Ack(ack) => {
            assert_eq!(ack.status, CommandAckStatus::Stale);
            assert_eq!(ack.reason_code.as_deref(), Some("proto.staleRevision"));
        }
        _ => panic!("expected stale"),
    }
}

#[tokio::test]
async fn missing_session_and_invalid_payload_ack_shapes() {
    let (host, inbox) = build_inbox();
    // Invalid payload -> proto.invalidPayload with extracted commandId.
    match inbox
        .handle(json!({ "commandId": "cmd-bad", "type": "sendText" }))
        .await
    {
        CommandInboxOutcome::Ack(ack) => {
            assert_eq!(ack.command_id, "cmd-bad");
            assert_eq!(ack.status, CommandAckStatus::Rejected);
            assert_eq!(ack.reason_code.as_deref(), Some("proto.invalidPayload"));
        }
        _ => panic!("invalid payload never executes"),
    }

    // Missing session.
    host.set(|state| state.session_missing = true);
    match inbox.handle(send_text("cmd-missing", "x")).await {
        CommandInboxOutcome::Ack(ack) => {
            assert_eq!(ack.status, CommandAckStatus::Rejected);
            assert_eq!(ack.reason_code.as_deref(), Some("proto.sessionNotFound"));
        }
        _ => panic!("missing session must reject"),
    }
    host.set(|state| state.session_missing = false);

    // sessionId null on non-createSession.
    let raw = json!({
        "commandId": "cmd-null", "clientId": "c", "sessionId": null, "issuedAt": 1,
        "type": "sendText", "payload": { "text": "x" }
    });
    match inbox.handle(raw).await {
        CommandInboxOutcome::Ack(ack) => {
            assert_eq!(ack.status, CommandAckStatus::Rejected);
            assert_eq!(ack.reason_code.as_deref(), Some("proto.sessionNotFound"));
        }
        _ => panic!("null session must reject"),
    }
}

#[tokio::test]
async fn row_target_and_host_guards_decide_stale_reject_noop_allow() {
    let (host, inbox) = build_inbox();
    host.set(|state| state.revision = 2);

    // validateRowTarget stale.
    host.set(|state| state.validate_target = Some(GuardDecision::stale("proto.staleRowTarget")));
    let raw = raw_row_target("cmd-r1", "retryTurn", 2, "epoch-1", json!({}));
    match inbox.handle(raw.clone()).await {
        CommandInboxOutcome::Ack(ack) => {
            assert_eq!(ack.status, CommandAckStatus::Stale);
            assert_eq!(ack.reason_code.as_deref(), Some("proto.staleRowTarget"));
        }
        _ => panic!("expected stale"),
    }
    // Not remembered: changing validation to allow lets the same command execute.
    host.set(|state| {
        state.validate_target = Some(GuardDecision::Reject {
            reason_code: "proto.rowTargetMissing".into(),
            message: Some("target vanished".into()),
        })
    });
    match inbox.handle(raw.clone()).await {
        CommandInboxOutcome::Ack(ack) => {
            assert_eq!(ack.status, CommandAckStatus::Rejected);
            assert_eq!(ack.reason_code.as_deref(), Some("proto.rowTargetMissing"));
            assert_eq!(ack.message.as_deref(), Some("target vanished"));
        }
        _ => panic!("expected reject"),
    }

    // Host guard stale / reject.
    host.set(|state| {
        state.validate_target = Some(GuardDecision::Allow);
        state.guard = Some(GuardDecision::stale("proto.staleGuard"));
    });
    match inbox.handle(send_text("cmd-g1", "a")).await {
        CommandInboxOutcome::Ack(ack) => {
            assert_eq!(ack.status, CommandAckStatus::Stale);
            assert_eq!(ack.reason_code.as_deref(), Some("proto.staleGuard"));
        }
        _ => panic!("expected stale"),
    }
    host.set(|state| state.guard = Some(GuardDecision::reject("proto.guardRejected")));
    match inbox.handle(send_text("cmd-g2", "a")).await {
        CommandInboxOutcome::Ack(ack) => {
            assert_eq!(ack.status, CommandAckStatus::Rejected);
            assert_eq!(ack.reason_code.as_deref(), Some("proto.guardRejected"));
        }
        _ => panic!("expected reject"),
    }

    // Host guard noop is accepted as noop, keeps the result, and is remembered.
    let noop_result = CommandResult::InputDisposition {
        delivery: InputDelivery::Guide,
    };
    host.set(|state| {
        state.guard = Some(GuardDecision::noop(
            "proto.alreadyRunning",
            Some(noop_result.clone()),
        ))
    });
    let raw = send_text("cmd-noop", "a");
    match inbox.handle(raw.clone()).await {
        CommandInboxOutcome::Ack(ack) => {
            assert_eq!(ack.status, CommandAckStatus::Noop);
            assert_eq!(ack.reason_code.as_deref(), Some("proto.alreadyRunning"));
            assert_eq!(ack.result, Some(noop_result));
        }
        _ => panic!("expected noop ack"),
    }
    match inbox.handle(raw).await {
        CommandInboxOutcome::Ack(ack) => {
            assert_eq!(ack.status, CommandAckStatus::Duplicate);
            assert_eq!(ack.reason_code.as_deref(), Some("proto.alreadyRunning"));
        }
        _ => panic!("noop should be remembered as duplicate"),
    }

    // Allow executes.
    host.set(|state| state.guard = Some(GuardDecision::Allow));
    let settled =
        execute_and_settle(&inbox, send_text("cmd-allow", "a"), accepted_final(None)).await;
    assert_eq!(settled.ack.status, CommandAckStatus::Accepted);
}

#[tokio::test]
async fn app_control_identity_detects_conflicts_and_normalizes_host_fields() {
    let (host, inbox) = build_inbox();
    host.set(|state| state.revision = 3);
    let raw_a = send_text("app-control-1", "first");
    let settled = execute_and_settle(&inbox, raw_a, accepted_final(None)).await;
    assert_eq!(settled.ack.status, CommandAckStatus::Accepted);

    // Same request -> duplicate.
    match inbox.handle(send_text("app-control-1", "first")).await {
        CommandInboxOutcome::Ack(ack) => assert_eq!(ack.status, CommandAckStatus::Duplicate),
        _ => panic!("expected duplicate"),
    }
    // Different request under the same commandId -> commandConflict.
    match inbox.handle(send_text("app-control-1", "different")).await {
        CommandInboxOutcome::Ack(ack) => {
            assert_eq!(ack.status, CommandAckStatus::Rejected);
            assert_eq!(ack.reason_code.as_deref(), Some("proto.commandConflict"));
            assert_eq!(ack.revision_at_decision, 3);
        }
        _ => panic!("expected conflict"),
    }

    // Non app-control command IDs have no request identity and never conflict.
    let settled =
        execute_and_settle(&inbox, send_text("plain-1", "first"), accepted_final(None)).await;
    assert_eq!(settled.ack.status, CommandAckStatus::Accepted);
    match inbox.handle(send_text("plain-1", "different")).await {
        CommandInboxOutcome::Ack(ack) => assert_eq!(ack.status, CommandAckStatus::Duplicate),
        _ => panic!("expected duplicate"),
    }

    // Request identity ignores host-derived createSession fields and session source title.
    let payload_a = json!({
        "workspaceId": "ws-1",
        "additionalDirectories": ["/a"],
        "dynamicWorkflowEnabled": true,
        "dynamicWorkflowMode": "onDemand",
        "offPeakToolEnabled": true
    });
    let payload_b = json!({ "workspaceId": "ws-1" });
    let make_create = |payload: Value| {
        json!({
            "commandId": "app-control-create", "clientId": "client-1", "sessionId": null,
            "issuedAt": 1, "type": "createSession", "payload": payload
        })
    };
    let env_a = parse_command_envelope(make_create(payload_a)).unwrap();
    let env_b = parse_command_envelope(make_create(payload_b)).unwrap();
    assert!(request_identity(&env_a).is_some());
    assert_eq!(request_identity(&env_a), request_identity(&env_b));

    let make_send = |source_title: &str| {
        let env = parse_command_envelope(base_raw(
            "app-control-send",
            "sendText",
            json!({
                "text": "hi",
                "source": { "kind": "session", "title": source_title, "sessionId": "s-other" }
            }),
        ))
        .unwrap();
        request_identity(&env)
    };
    // The serializer of ConversationInputSource may omit/reshape fields; both sides must hash equal.
    assert_eq!(make_send("Title A"), make_send("Title B"));
}

#[tokio::test]
async fn in_flight_duplicate_waits_for_final_watch() {
    let (host, inbox) = build_inbox();
    host.set(|state| state.revision = 4);
    let raw = send_text("cmd-flight", "hello");
    let execute = match inbox.handle(raw.clone()).await {
        CommandInboxOutcome::Execute(execute) => execute,
        CommandInboxOutcome::Ack(ack) => panic!("expected execute, got {ack:?}"),
    };
    let inbox_clone = inbox.clone();
    let raw_clone = raw.clone();
    let waiter = tokio::spawn(async move { inbox_clone.handle(raw_clone).await });
    tokio::task::yield_now().await;
    assert!(
        !waiter.is_finished(),
        "in-flight duplicate must wait for final"
    );

    execute.settle(CommandFinal {
        status: Some(CommandAckStatus::Accepted),
        result: Some(CommandResult::InputDisposition {
            delivery: InputDelivery::Queue,
        }),
        ..CommandFinal::default()
    });
    let outcome = waiter.await.unwrap();
    match outcome {
        CommandInboxOutcome::Ack(ack) => {
            assert_eq!(ack.status, CommandAckStatus::Duplicate);
            assert_eq!(ack.command_id, "cmd-flight");
            assert!(matches!(
                ack.result,
                Some(CommandResult::InputDisposition {
                    delivery: InputDelivery::Queue
                })
            ));
        }
        _ => panic!("waiter must receive ack"),
    }
    assert_eq!(inbox.settled_len("session-1").await, 1);
}

#[tokio::test]
async fn session_gate_serializes_fifo_admission_and_other_sessions_run_concurrently() {
    let (host, inbox) = build_inbox();
    host.set(|state| state.revision = 1);
    let first = match inbox.handle(send_text("cmd-1", "first")).await {
        CommandInboxOutcome::Execute(execute) => execute,
        _ => panic!("expected execute"),
    };
    assert_eq!(first.admission_seq, 1);
    assert_eq!(first.admitted_at, 1_000);

    let inbox_clone = inbox.clone();
    let second_task =
        tokio::spawn(async move { inbox_clone.handle(send_text("cmd-2", "second")).await });
    tokio::task::yield_now().await;
    assert!(
        !second_task.is_finished(),
        "same-session admission must wait for settle"
    );

    // A command for another session is not blocked by session-1's gate.
    let other_session = json!({
        "commandId": "cmd-other", "clientId": "client-1", "sessionId": "session-2",
        "issuedAt": 1, "type": "sendText", "payload": { "text": "other" }
    });
    let other = match inbox.handle(other_session).await {
        CommandInboxOutcome::Execute(execute) => execute,
        _ => panic!("other session should execute concurrently"),
    };
    assert_eq!(other.admission_seq, 1);
    other.settle(accepted_final(None));
    tokio::task::yield_now().await;

    // clear_session refuses while session-1 has in-flight state.
    assert!(!inbox.clear_session("session-1").await);
    assert!(inbox.has_pinned_session_state("session-1").await);

    first.settle(accepted_final(None));
    let second = match second_task.await.unwrap() {
        CommandInboxOutcome::Execute(execute) => execute,
        _ => panic!("second should execute after settle"),
    };
    assert_eq!(second.admission_seq, 2);
    // now() started at 1000 and advances by 7 per call: first=1000, other=1007, second=1014.
    assert_eq!(second.admitted_at, 1_014);
    second.settle(accepted_final(None));
    tokio::task::yield_now().await;
    assert_eq!(inbox.admission_seq("session-1").await, 2);

    assert!(inbox.clear_session("session-1").await);
    assert_eq!(inbox.admission_seq("session-1").await, 0);
    assert_eq!(inbox.settled_len("session-1").await, 0);
}

#[tokio::test]
async fn settled_lru_is_bounded_per_session() {
    let (host, inbox) = build_inbox();
    host.set(|state| state.revision = 0);
    let limit = limits::IDEMPOTENCY_TABLE_PER_SESSION;
    for index in 0..limit {
        let raw = send_text(&format!("cmd-{index}"), "x");
        let settled = execute_and_settle(&inbox, raw, accepted_final(None)).await;
        assert_eq!(settled.admission_seq as usize, index + 1);
    }
    assert_eq!(inbox.settled_len("session-1").await, limit);

    // At capacity, the most recent entry is remembered as duplicate.
    match inbox
        .handle(send_text(&format!("cmd-{}", limit - 1), "x"))
        .await
    {
        CommandInboxOutcome::Ack(ack) => assert_eq!(ack.status, CommandAckStatus::Duplicate),
        _ => panic!("expected duplicate at capacity"),
    }

    // One more settled command pushes the oldest (cmd-0, never touched) out.
    let settled =
        execute_and_settle(&inbox, send_text("cmd-extra", "x"), accepted_final(None)).await;
    assert_eq!(settled.admission_seq as usize, limit + 1);
    assert_eq!(inbox.settled_len("session-1").await, limit);

    // The evicted oldest re-executes with a new admission seq.
    let settled = execute_and_settle(&inbox, send_text("cmd-0", "x"), accepted_final(None)).await;
    assert_eq!(settled.ack.status, CommandAckStatus::Accepted);
    assert_eq!(settled.admission_seq as usize, limit + 2);
}

#[tokio::test]
async fn query_returns_ack_or_unknown_in_input_order() {
    let (host, inbox) = build_inbox();
    host.set(|state| state.revision = 2);
    let key_done = CommandKey {
        session_id: Some("session-1".into()),
        command_id: "cmd-done".into(),
    };
    let key_unknown = CommandKey {
        session_id: Some("session-1".into()),
        command_id: "cmd-unknown".into(),
    };
    assert_eq!(
        inbox.query(&[key_done.clone(), key_unknown.clone()]).await,
        vec![
            (key_done.clone(), CommandQueryResultValue::Unknown),
            (key_unknown.clone(), CommandQueryResultValue::Unknown),
        ]
    );
    execute_and_settle(&inbox, send_text("cmd-done", "x"), accepted_final(None)).await;
    let results = inbox.query(&[key_unknown.clone(), key_done.clone()]).await;
    assert_eq!(results.len(), 2);
    assert_eq!(results[0].0, key_unknown);
    assert_eq!(results[0].1, CommandQueryResultValue::Unknown);
    assert_eq!(results[1].0, key_done);
    match &results[1].1 {
        CommandQueryResultValue::Ack(ack) => {
            assert_eq!(ack.command_id, "cmd-done");
            assert_eq!(ack.status, CommandAckStatus::Accepted);
        }
        other => panic!("unexpected {other:?}"),
    }
    // Serialized wire result uses "unknown" literal and the bare ack object.
    let value = serde_json::to_value(&results).unwrap();
    assert_eq!(value[0][1], json!("unknown"));
    assert_eq!(value[1][1]["commandId"], json!("cmd-done"));
}

#[tokio::test]
async fn apply_command_final_overlays_only_provided_fields() {
    let base = CommandAck {
        memory_enabled: None,
        ttft_excluded: None,
        command_id: "cmd".into(),
        status: CommandAckStatus::Accepted,
        reason_code: Some("proto.initial".into()),
        message: None,
        revision_at_decision: 2,
        result: Some(CommandResult::InputDisposition {
            delivery: InputDelivery::Queue,
        }),
    };
    let merged = apply_command_final(
        base.clone(),
        CommandFinal {
            status: Some(CommandAckStatus::Rejected),
            reason_code: None,
            message: Some("nope".into()),
            result: None,
            memory_enabled: Some(false),
        },
    );
    assert_eq!(merged.status, CommandAckStatus::Rejected);
    assert_eq!(merged.reason_code.as_deref(), Some("proto.initial"));
    assert_eq!(merged.message.as_deref(), Some("nope"));
    assert_eq!(merged.result, base.result);
    assert_eq!(merged.memory_enabled, Some(false));
    assert_eq!(merged.revision_at_decision, 2);
}
