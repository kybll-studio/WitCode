//! In-memory runtime integration: commands → inbox → effects → topics, plus external
//! event ingestion, query turns and independent conversation / sessions-index /
//! workspace-config watermarks.

use pretty_assertions::assert_eq;
use serde_json::{json, Value};
use witcode_v4::command::{
    CommandAckStatus, CommandKey, CommandQueryResultValue, CommandResult, CommandsQueryParams,
    InputDelivery,
};
use witcode_v4::constants::DeliveryProfileName;
use witcode_v4::projection::SessionEvent;
use witcode_v4::rows::{ConversationRow, ToolCallStatus};
use witcode_v4::runtime::{
    ConversationSubscribeRequest, InMemoryRuntime, RuntimeError, RuntimeFrame,
    RuntimeSubscribeResult,
};
use witcode_v4::snapshot::SessionPhase;
use witcode_v4::topic::ConversationResyncRequest;
use witcode_v4::transport::{
    ConversationFramePayload, SessionsIndexFramePayload, SubscribeBase, SubscribeMode,
    V4ConversationSubscribeParams, WorkspaceConfigFramePayload,
};
use witcode_v4::workspace_config::{
    WorkspaceConfigCurrentValue, WorkspaceConfigOption, WorkspaceConfigOptionType,
    WorkspaceConfigState,
};

fn raw(command_id: &str, command_type: &str, session_id: Option<&str>, payload: Value) -> Value {
    json!({
        "commandId": command_id,
        "clientId": "client-1",
        "sessionId": session_id,
        "issuedAt": 1_700_000_000_000i64,
        "type": command_type,
        "payload": payload
    })
}

fn with_base_revision(mut command: Value, revision: i64) -> Value {
    command
        .as_object_mut()
        .unwrap()
        .insert("baseRevision".into(), json!(revision));
    command
}

async fn current_revision(runtime: &InMemoryRuntime, session_id: &str) -> i64 {
    runtime.snapshot(session_id).await.unwrap().revision
}

async fn create_session(
    runtime: &InMemoryRuntime,
    command_id: &str,
    first_input: Option<&str>,
) -> String {
    let mut payload = json!({ "workspaceId": "ws-1" });
    if let Some(text) = first_input {
        payload["firstInput"] = json!({ "text": text });
    }
    let ack = runtime
        .dispatch_command(raw(command_id, "createSession", None, payload))
        .await;
    assert_eq!(
        ack.status,
        CommandAckStatus::Accepted,
        "createSession ack: {ack:?}"
    );
    match ack.result {
        Some(CommandResult::CreateSession { session_id, .. }) => session_id,
        other => panic!("unexpected result {other:?}"),
    }
}

fn v4_params(topic: &str, connection_id: &str, client_mode: &str) -> V4ConversationSubscribeParams {
    serde_json::from_value(json!({
        "topic": topic,
        "connectionId": connection_id,
        "clientMode": client_mode
    }))
    .unwrap()
}

fn conversation_frame(frame: RuntimeFrame) -> witcode_v4::transport::ConversationTopicFrame {
    match frame {
        RuntimeFrame::Conversation(frame) => frame,
        other => panic!("expected conversation frame, got {other:?}"),
    }
}

fn index_frame(frame: RuntimeFrame) -> witcode_v4::transport::SessionsIndexTopicFrame {
    match frame {
        RuntimeFrame::SessionsIndex(frame) => frame,
        other => panic!("expected sessions-index frame, got {other:?}"),
    }
}

fn config_frame(frame: RuntimeFrame) -> witcode_v4::transport::WorkspaceConfigTopicFrame {
    match frame {
        RuntimeFrame::WorkspaceConfig(frame) => frame,
        other => panic!("expected workspace-config frame, got {other:?}"),
    }
}

fn event(session_id: &str, seq: i64, event_type: &str, payload: Value) -> SessionEvent {
    SessionEvent::new(
        format!("evt-{seq}"),
        session_id,
        None,
        event_type,
        2_000i64.saturating_add(seq),
        seq,
        payload,
    )
}

fn tool_row(
    snapshot: &witcode_v4::snapshot::ConversationSnapshot,
    tool_call_id: &str,
) -> witcode_v4::rows::ToolCallRow {
    snapshot
        .rows
        .window
        .iter()
        .find_map(|row| match row {
            ConversationRow::ToolCall(tool) if tool.tool_call_id == tool_call_id => {
                Some(tool.clone())
            }
            _ => None,
        })
        .expect("tool row")
}

#[tokio::test]
async fn create_session_duplicate_and_input_delivery_rules() {
    let runtime = InMemoryRuntime::with_defaults();
    runtime.ensure_workspace("ws-1");
    let create_payload = json!({ "workspaceId": "ws-1", "firstInput": { "text": "first" } });
    let create_raw = raw("cmd-create", "createSession", None, create_payload);
    let ack = runtime.dispatch_command(create_raw.clone()).await;
    assert_eq!(ack.status, CommandAckStatus::Accepted);
    assert_eq!(ack.revision_at_decision, 0);
    let (session_id, input) = match &ack.result {
        Some(CommandResult::CreateSession { session_id, input }) => {
            (session_id.clone(), input.clone())
        }
        other => panic!("unexpected {other:?}"),
    };
    let input = input.expect("firstInput ack");
    assert_eq!(input.delivery, InputDelivery::StartNow);
    assert_eq!(input.input_id, "input-cmd-create");

    let snapshot = runtime.snapshot(&session_id).await.unwrap();
    assert_eq!(snapshot.session_id, session_id);
    assert_eq!(snapshot.control.phase, SessionPhase::Running);
    assert!(snapshot
        .rows
        .window
        .iter()
        .any(|row| matches!(row, ConversationRow::UserInput(user) if user.text == "first")));
    // Sessions-index was populated for the workspace as part of session creation.
    let index_snapshot = runtime.sessions_index_snapshot("ws-1").await.unwrap();
    assert_eq!(index_snapshot.sessions.len(), 1);
    assert_eq!(index_snapshot.sessions[0].session_id, session_id);

    // Duplicate createSession: no new session, duplicate ack.
    let duplicate = runtime.dispatch_command(create_raw).await;
    assert_eq!(duplicate.status, CommandAckStatus::Duplicate);
    assert_eq!(runtime.session_ids().await, vec![session_id.clone()]);

    // A startNow request while a turn is running is admitted to the queue.
    let send_queued = runtime
        .dispatch_command(raw(
            "cmd-send",
            "sendText",
            Some(&session_id),
            json!({ "text": "queued text", "requestedDelivery": "startNow" }),
        ))
        .await;
    assert_eq!(send_queued.status, CommandAckStatus::Accepted);
    assert_eq!(
        send_queued.result,
        Some(CommandResult::InputDisposition {
            delivery: InputDelivery::Queue
        })
    );
    let snapshot = runtime.snapshot(&session_id).await.unwrap();
    assert_eq!(snapshot.queue.items.len(), 1);
    assert_eq!(snapshot.queue.items[0].text, "queued text");
    assert_eq!(snapshot.queue.items[0].queue_item_id, "queue_cmd-send");
    assert!(runtime.inbox().has_pinned_session_state(&session_id).await);

    // Live queued input is queryable (accepted ack, no turn header yet).
    let query = runtime
        .query_commands(&CommandsQueryParams {
            commands: vec![CommandKey {
                session_id: Some(session_id.clone()),
                command_id: "cmd-send".into(),
            }],
            clock: None,
        })
        .await
        .unwrap();
    assert!(query.clock.is_none());
    assert_eq!(query.results.len(), 1);
    assert!(query.results[0].turn.is_none());
    match &query.results[0].result {
        CommandQueryResultValue::Ack(ack) => {
            assert_eq!(ack.command_id, "cmd-send");
            assert_eq!(ack.status, CommandAckStatus::Accepted);
        }
        other => panic!("unexpected live query result {other:?}"),
    }

    // Stop completes the running turn as interrupted.
    let stop = runtime
        .dispatch_command(raw("cmd-stop", "stop", Some(&session_id), json!({})))
        .await;
    assert_eq!(stop.status, CommandAckStatus::Accepted);
    let snapshot = runtime.snapshot(&session_id).await.unwrap();
    assert_eq!(snapshot.control.phase, SessionPhase::CompletedInterrupted);
    assert!(snapshot.control.session_ended);
    assert!(snapshot
        .rows
        .window
        .iter()
        .any(|row| matches!(row, ConversationRow::TurnHeader(header)
            if header.state == witcode_v4::rows::TurnHeaderState::CompletedInterrupted)));

    // With the session idle, startNow creates a new running turn and attribution header.
    let send_now = runtime
        .dispatch_command(raw(
            "cmd-next",
            "sendText",
            Some(&session_id),
            json!({ "text": "next", "requestedDelivery": "startNow" }),
        ))
        .await;
    assert_eq!(send_now.status, CommandAckStatus::Accepted);
    assert_eq!(
        send_now.result,
        Some(CommandResult::InputAccepted {
            delivery: InputDelivery::StartNow,
            input_id: "input-cmd-next".into(),
            message_id: Some("message-cmd-next".into()),
        })
    );
    let snapshot = runtime.snapshot(&session_id).await.unwrap();
    assert_eq!(snapshot.control.phase, SessionPhase::Running);
    assert!(snapshot
        .rows
        .window
        .iter()
        .any(|row| matches!(row, ConversationRow::UserInput(user) if user.text == "next")));

    // Query attaches turn state through the first turnHeader carrying sourceCommandId.
    let query = runtime
        .query_commands(&CommandsQueryParams {
            commands: vec![CommandKey {
                session_id: Some(session_id.clone()),
                command_id: "cmd-next".into(),
            }],
            clock: None,
        })
        .await
        .unwrap();
    let turn = query.results[0]
        .turn
        .as_ref()
        .expect("turn header attribution");
    assert_eq!(turn.state, witcode_v4::rows::TurnHeaderState::Running);
    assert!(!turn.turn_id.is_empty());

    // Clock probes are pure clock responses (no ledger lookup).
    let clock_params = CommandsQueryParams {
        commands: vec![CommandKey {
            session_id: None,
            command_id: "probe".into(),
        }],
        clock: Some(true),
    };
    let probe = runtime.query_commands(&clock_params).await.unwrap();
    assert_eq!(probe.results[0].result, CommandQueryResultValue::Unknown);
    assert!(probe.clock.is_some());

    // Duplicate cmd-next is deduplicated and does not start another turn.
    let duplicate = runtime
        .dispatch_command(raw(
            "cmd-next",
            "sendText",
            Some(&session_id),
            json!({ "text": "next", "requestedDelivery": "startNow" }),
        ))
        .await;
    assert_eq!(duplicate.status, CommandAckStatus::Duplicate);
    let header_count = runtime
        .snapshot(&session_id)
        .await
        .unwrap()
        .rows
        .window
        .iter()
        .filter(|row| matches!(row, ConversationRow::TurnHeader(_)))
        .count();
    assert_eq!(header_count, 2);
}

#[tokio::test]
async fn config_commands_cas_revision_and_custom_title_protection() {
    let runtime = InMemoryRuntime::with_defaults();
    runtime.ensure_workspace("ws-1");
    let session_id = create_session(&runtime, "cmd-create", None).await;
    let initial = runtime.snapshot(&session_id).await.unwrap();
    assert_eq!(initial.revision, 0);
    assert_eq!(initial.control.phase, SessionPhase::Draft);

    // renameSession (no CAS) pins the title as custom.
    let renamed = runtime
        .dispatch_command(raw(
            "cmd-rename",
            "renameSession",
            Some(&session_id),
            json!({ "title": "My title" }),
        ))
        .await;
    assert_eq!(renamed.status, CommandAckStatus::Accepted);
    let snapshot = runtime.snapshot(&session_id).await.unwrap();
    assert_eq!(snapshot.meta.title, "My title");
    assert_eq!(
        snapshot.meta.title_source,
        witcode_v4::snapshot::TitleSource::Custom
    );
    assert_eq!(snapshot.revision, 1);

    // A generated title event cannot downgrade the custom title (revision unchanged).
    let seq = snapshot.seq + 1;
    runtime
        .ingest_event(event(
            &session_id,
            seq,
            "session_title_updated",
            json!({ "title": "Generated title", "source": "generated" }),
        ))
        .await
        .unwrap();
    let snapshot = runtime.snapshot(&session_id).await.unwrap();
    assert_eq!(snapshot.meta.title, "My title");
    assert_eq!(
        snapshot.meta.title_source,
        witcode_v4::snapshot::TitleSource::Custom
    );
    assert_eq!(snapshot.revision, 1);
    let indexed_title = runtime
        .sessions_index_snapshot("ws-1")
        .await
        .unwrap()
        .sessions[0]
        .title
        .clone();
    assert_eq!(indexed_title, "My title");

    // switchModelConfig is CAS: stale baseRevision is rejected as stale, current succeeds.
    let switch_payload =
        json!({ "provider": "anthropic", "model": "claude-sonnet", "thought": "high" });
    let stale = runtime
        .dispatch_command(with_base_revision(
            raw(
                "cmd-model-stale",
                "switchModelConfig",
                Some(&session_id),
                switch_payload.clone(),
            ),
            0,
        ))
        .await;
    assert_eq!(stale.status, CommandAckStatus::Stale);
    assert_eq!(stale.reason_code.as_deref(), Some("proto.staleRevision"));
    assert_eq!(stale.revision_at_decision, 1);
    let snapshot = runtime.snapshot(&session_id).await.unwrap();
    assert_eq!(snapshot.config.provider, "");
    assert_eq!(snapshot.revision, 1);

    let accepted = runtime
        .dispatch_command(with_base_revision(
            raw(
                "cmd-model",
                "switchModelConfig",
                Some(&session_id),
                switch_payload,
            ),
            1,
        ))
        .await;
    assert_eq!(accepted.status, CommandAckStatus::Accepted);
    let snapshot = runtime.snapshot(&session_id).await.unwrap();
    assert_eq!(snapshot.config.provider, "anthropic");
    assert_eq!(snapshot.config.model, "claude-sonnet");
    assert_eq!(snapshot.config.thought, "high");
    assert_eq!(snapshot.revision, 2);

    // setAutoDrain (CAS) flips autoDrain and sets the manual pause reason.
    let stale = runtime
        .dispatch_command(with_base_revision(
            raw(
                "cmd-drain-stale",
                "setAutoDrain",
                Some(&session_id),
                json!({ "autoDrain": false }),
            ),
            1,
        ))
        .await;
    assert_eq!(stale.status, CommandAckStatus::Stale);
    let accepted = runtime
        .dispatch_command(with_base_revision(
            raw(
                "cmd-drain",
                "setAutoDrain",
                Some(&session_id),
                json!({ "autoDrain": false }),
            ),
            2,
        ))
        .await;
    assert_eq!(accepted.status, CommandAckStatus::Accepted);
    let snapshot = runtime.snapshot(&session_id).await.unwrap();
    assert!(!snapshot.queue.auto_drain);
    assert_eq!(
        snapshot.queue.pause_reason,
        Some(witcode_v4::snapshot::QueuePauseReason::Manual)
    );
    assert_eq!(snapshot.revision, 3);

    // setFollowupMode (CAS) updates config and re-derives input routing.
    let accepted = runtime
        .dispatch_command(with_base_revision(
            raw(
                "cmd-followup",
                "setFollowupMode",
                Some(&session_id),
                json!({ "mode": "guide" }),
            ),
            3,
        ))
        .await;
    assert_eq!(accepted.status, CommandAckStatus::Accepted);
    let snapshot = runtime.snapshot(&session_id).await.unwrap();
    assert_eq!(
        snapshot.config.followup_mode,
        witcode_v4::model::FollowupMode::Guide
    );
    assert_eq!(snapshot.revision, 4);

    // switchCollaborationMode (CAS) updates mode and planEnabled.
    let accepted = runtime
        .dispatch_command(with_base_revision(
            raw(
                "cmd-mode",
                "switchCollaborationMode",
                Some(&session_id),
                json!({ "mode": "plan" }),
            ),
            4,
        ))
        .await;
    assert_eq!(accepted.status, CommandAckStatus::Accepted);
    let snapshot = runtime.snapshot(&session_id).await.unwrap();
    assert_eq!(snapshot.config.mode, "plan");
    assert_eq!(snapshot.config.plan_enabled, Some(true));
    assert_eq!(snapshot.revision, 5);

    // Missing baseRevision fails in the envelope parser → rejected invalidPayload.
    let missing = runtime
        .dispatch_command(raw(
            "cmd-mode-2",
            "switchCollaborationMode",
            Some(&session_id),
            json!({ "mode": "guarded" }),
        ))
        .await;
    assert_eq!(missing.status, CommandAckStatus::Rejected);
    assert_eq!(missing.reason_code.as_deref(), Some("proto.invalidPayload"));
    assert_eq!(runtime.snapshot(&session_id).await.unwrap().revision, 5);
}

#[tokio::test]
async fn permission_interaction_flow_and_external_event_ingest() {
    let runtime = InMemoryRuntime::with_defaults();
    runtime.ensure_workspace("ws-1");
    let session_id = create_session(&runtime, "cmd-create", Some("run tool")).await;
    let subscription = runtime
        .subscribe_conversation_reserved(
            ConversationSubscribeRequest::new(session_id.clone(), "conn-1")
                .with_profile(DeliveryProfileName::Continuous),
        )
        .await
        .unwrap();
    assert_eq!(subscription.ack.mode, SubscribeMode::Snapshot);
    let reservation = subscription
        .reservation
        .expect("initial conversation snapshot");
    let initial_seq = reservation.frame.to_seq;
    assert!(runtime
        .commit_conversation_reservation(&session_id, &reservation)
        .unwrap());

    let seq = runtime.snapshot(&session_id).await.unwrap().seq + 1;
    let deltas = runtime
        .ingest_event(event(
            &session_id,
            seq,
            "tool_call_scheduled",
            json!({
                "toolCallId": "call-1",
                "toolName": "Bash",
                "input": { "command": "rm -rf build" }
            }),
        ))
        .await
        .unwrap();
    assert!(!deltas.is_empty());
    let snapshot = runtime.snapshot(&session_id).await.unwrap();
    assert_eq!(snapshot.seq, seq);
    let row = tool_row(&snapshot, "call-1");
    assert_eq!(row.tool_name, "Bash");

    let seq = snapshot.seq + 1;
    runtime
        .ingest_event(event(
            &session_id,
            seq,
            "permission_requested",
            json!({
                "requestId": "perm-1",
                "toolCallId": "call-1",
                "toolName": "Bash",
                "reason": "Run a shell command",
                "input": { "command": "rm -rf build" }
            }),
        ))
        .await
        .unwrap();
    let snapshot = runtime.snapshot(&session_id).await.unwrap();
    assert_eq!(snapshot.pending_interactions.len(), 1);
    assert_eq!(snapshot.pending_interactions[0].interaction_id, "perm-1");
    assert_eq!(
        snapshot.pending_interactions[0].kind,
        witcode_v4::snapshot::InteractionKind::Permission
    );
    let row = tool_row(&snapshot, "call-1");
    assert_eq!(row.status, ToolCallStatus::PendingApproval);
    assert_eq!(row.approval_interaction_id.as_deref(), Some("perm-1"));

    // Resolve with allow: pending interaction is removed and the tool row resumes.
    let resolved = runtime
        .dispatch_command(raw(
            "cmd-resolve",
            "resolveInteraction",
            Some(&session_id),
            json!({ "interactionId": "perm-1", "answer": { "optionId": "allow" } }),
        ))
        .await;
    assert_eq!(resolved.status, CommandAckStatus::Accepted);
    assert_eq!(
        resolved.result,
        Some(CommandResult::ResolveInteraction {
            resolved_by: witcode_v4::command::ResolvedBy {
                client_id: "client-1".into(),
                option_id: Some("allow".into()),
            }
        })
    );
    let snapshot = runtime.snapshot(&session_id).await.unwrap();
    assert!(snapshot.pending_interactions.is_empty());
    let row = tool_row(&snapshot, "call-1");
    assert_eq!(row.status, ToolCallStatus::Running);
    assert_eq!(row.approval_interaction_id, None);

    // Resolving an unknown/already-resolved interaction is rejected.
    let again = runtime
        .dispatch_command(raw(
            "cmd-resolve-2",
            "resolveInteraction",
            Some(&session_id),
            json!({ "interactionId": "perm-1", "answer": { "optionId": "allow" } }),
        ))
        .await;
    assert_eq!(again.status, CommandAckStatus::Rejected);
    assert_eq!(
        again.reason_code.as_deref(),
        Some("proto.interactionNotFound")
    );

    // Second permission, resolved with deny/decline -> tool cancelled with endedAt.
    let seq = runtime.snapshot(&session_id).await.unwrap().seq + 1;
    runtime
        .ingest_event(event(
            &session_id,
            seq,
            "permission_requested",
            json!({
                "requestId": "perm-2",
                "toolCallId": "call-1",
                "toolName": "Bash",
                "reason": "Second try"
            }),
        ))
        .await
        .unwrap();
    let denied = runtime
        .dispatch_command(raw(
            "cmd-resolve-3",
            "resolveInteraction",
            Some(&session_id),
            json!({
                "interactionId": "perm-2",
                "answer": { "optionId": "deny", "action": "decline" }
            }),
        ))
        .await;
    assert_eq!(denied.status, CommandAckStatus::Accepted);
    let snapshot = runtime.snapshot(&session_id).await.unwrap();
    assert!(snapshot.pending_interactions.is_empty());
    let row = tool_row(&snapshot, "call-1");
    assert_eq!(row.status, ToolCallStatus::Cancelled);
    assert!(row.ended_at.is_some());

    // Buffered deltas flush as one deltas frame for the reserved subscription.
    let frame = conversation_frame(runtime.flush(&reservation.subscription_id).unwrap());
    assert_eq!(frame.from_seq, initial_seq);
    assert_eq!(frame.to_seq, snapshot.seq);
    let deltas = match &frame.payload {
        ConversationFramePayload::Deltas { deltas } => deltas.clone(),
        other => panic!("unexpected frame {other:?}"),
    };
    assert!(!deltas.is_empty());
    assert!(deltas.iter().any(|delta| matches!(
        delta,
        witcode_v4::delta::ConversationDelta::StateUpdated { patch } if patch.pending_interactions.is_some()
    )));
}

#[tokio::test]
async fn queue_operations_edit_lock_reorder_and_send_queued_now() {
    let runtime = InMemoryRuntime::with_defaults();
    runtime.ensure_workspace("ws-1");
    let session_id = create_session(&runtime, "cmd-create", Some("initial")).await;

    let q1 = runtime
        .dispatch_command(raw(
            "cmd-q1",
            "sendText",
            Some(&session_id),
            json!({ "text": "first queued" }),
        ))
        .await;
    assert_eq!(q1.status, CommandAckStatus::Accepted);
    assert_eq!(
        q1.result,
        Some(CommandResult::InputDisposition {
            delivery: InputDelivery::Queue
        })
    );
    let q2 = runtime
        .dispatch_command(raw(
            "cmd-q2",
            "sendText",
            Some(&session_id),
            json!({ "text": "second queued", "requestedDelivery": "queue" }),
        ))
        .await;
    assert_eq!(q2.status, CommandAckStatus::Accepted);
    let snapshot = runtime.snapshot(&session_id).await.unwrap();
    let ids: Vec<&str> = snapshot
        .queue
        .items
        .iter()
        .map(|item| item.queue_item_id.as_str())
        .collect();
    assert_eq!(ids, vec!["queue_cmd-q1", "queue_cmd-q2"]);

    // Duplicate queue command does not append twice.
    let duplicate = runtime
        .dispatch_command(raw(
            "cmd-q1",
            "sendText",
            Some(&session_id),
            json!({ "text": "first queued" }),
        ))
        .await;
    assert_eq!(duplicate.status, CommandAckStatus::Duplicate);
    assert_eq!(
        runtime
            .snapshot(&session_id)
            .await
            .unwrap()
            .queue
            .items
            .len(),
        2
    );

    // Lock the queue item for editing.
    let locked = runtime
        .dispatch_command(raw(
            "cmd-lock",
            "lockQueueItemEdit",
            Some(&session_id),
            json!({ "queueItemId": "queue_cmd-q1", "editorId": "editor-1" }),
        ))
        .await;
    assert_eq!(locked.status, CommandAckStatus::Accepted);
    let snapshot = runtime.snapshot(&session_id).await.unwrap();
    let lock = snapshot.queue.items[0]
        .edit_lock
        .as_ref()
        .expect("edit lock");
    assert_eq!(lock.editor_id, "editor-1");

    // Wrong editor cannot edit.
    let wrong = runtime
        .dispatch_command(raw(
            "cmd-edit-bad",
            "editQueueItem",
            Some(&session_id),
            json!({ "queueItemId": "queue_cmd-q1", "newText": "hacked", "editorId": "editor-2" }),
        ))
        .await;
    assert_eq!(wrong.status, CommandAckStatus::Rejected);
    assert_eq!(
        wrong.reason_code.as_deref(),
        Some("proto.queueItemEditLocked")
    );
    assert_eq!(
        runtime.snapshot(&session_id).await.unwrap().queue.items[0].text,
        "first queued"
    );

    // Correct editor edits; deleting a locked item is refused.
    let edited = runtime
        .dispatch_command(raw(
            "cmd-edit-ok",
            "editQueueItem",
            Some(&session_id),
            json!({ "queueItemId": "queue_cmd-q1", "newText": "first edited", "editorId": "editor-1" }),
        ))
        .await;
    assert_eq!(edited.status, CommandAckStatus::Accepted);
    let rev = current_revision(&runtime, &session_id).await;
    let locked_delete = runtime
        .dispatch_command(with_base_revision(
            raw(
                "cmd-del-locked",
                "deleteQueueItem",
                Some(&session_id),
                json!({ "queueItemId": "queue_cmd-q1" }),
            ),
            rev,
        ))
        .await;
    assert_eq!(locked_delete.status, CommandAckStatus::Rejected);
    assert_eq!(
        locked_delete.reason_code.as_deref(),
        Some("guard.queueItemEditLocked")
    );

    // Release lock, reorder q2 before q1.
    let released = runtime
        .dispatch_command(raw(
            "cmd-release",
            "releaseQueueItemEdit",
            Some(&session_id),
            json!({ "queueItemId": "queue_cmd-q1" }),
        ))
        .await;
    assert_eq!(released.status, CommandAckStatus::Accepted);
    assert!(runtime.snapshot(&session_id).await.unwrap().queue.items[0]
        .edit_lock
        .is_none());

    let rev = current_revision(&runtime, &session_id).await;
    let reordered = runtime
        .dispatch_command(with_base_revision(
            raw(
                "cmd-reorder",
                "reorderQueueItem",
                Some(&session_id),
                json!({ "queueItemId": "queue_cmd-q2", "beforeQueueItemId": "queue_cmd-q1" }),
            ),
            rev,
        ))
        .await;
    assert_eq!(reordered.status, CommandAckStatus::Accepted);
    let snapshot = runtime.snapshot(&session_id).await.unwrap();
    let ids: Vec<&str> = snapshot
        .queue
        .items
        .iter()
        .map(|item| item.queue_item_id.as_str())
        .collect();
    assert_eq!(ids, vec!["queue_cmd-q2", "queue_cmd-q1"]);

    // Apply per-item config (mode) to the first item.
    let configured = runtime
        .dispatch_command(raw(
            "cmd-apply-config",
            "applyQueueItemsConfig",
            Some(&session_id),
            json!({ "queueItemIds": ["queue_cmd-q2"], "mode": "plan" }),
        ))
        .await;
    assert_eq!(configured.status, CommandAckStatus::Accepted);
    let snapshot = runtime.snapshot(&session_id).await.unwrap();
    let q2_item = snapshot
        .queue
        .items
        .iter()
        .find(|item| item.queue_item_id == "queue_cmd-q2")
        .unwrap();
    assert_eq!(q2_item.mode, Some(witcode_v4::model::SubmissionMode::Plan));

    // Stale baseRevision on reorder/delete is rejected without changing the queue.
    let rev = current_revision(&runtime, &session_id).await;
    let stale_delete = runtime
        .dispatch_command(with_base_revision(
            raw(
                "cmd-del-stale",
                "deleteQueueItem",
                Some(&session_id),
                json!({ "queueItemId": "queue_cmd-q2" }),
            ),
            rev - 1,
        ))
        .await;
    assert_eq!(stale_delete.status, CommandAckStatus::Stale);
    assert_eq!(
        runtime
            .snapshot(&session_id)
            .await
            .unwrap()
            .queue
            .items
            .len(),
        2
    );

    // Delete q2 (unlocked).
    let deleted = runtime
        .dispatch_command(with_base_revision(
            raw(
                "cmd-del-q2",
                "deleteQueueItem",
                Some(&session_id),
                json!({ "queueItemId": "queue_cmd-q2" }),
            ),
            rev,
        ))
        .await;
    assert_eq!(deleted.status, CommandAckStatus::Accepted);
    let snapshot = runtime.snapshot(&session_id).await.unwrap();
    assert_eq!(snapshot.queue.items.len(), 1);
    assert_eq!(snapshot.queue.items[0].queue_item_id, "queue_cmd-q1");
    // Released live input remains queryable through settled memory.
    let query = runtime
        .query_commands(&CommandsQueryParams {
            commands: vec![CommandKey {
                session_id: Some(session_id.clone()),
                command_id: "cmd-q2".into(),
            }],
            clock: None,
        })
        .await
        .unwrap();
    match &query.results[0].result {
        CommandQueryResultValue::Ack(ack) => assert_eq!(ack.status, CommandAckStatus::Accepted),
        other => panic!("unexpected {other:?}"),
    }

    // sendQueuedNow (CAS) promotes the remaining queued item into a fresh running turn.
    let rev = current_revision(&runtime, &session_id).await;
    let promoted = runtime
        .dispatch_command(with_base_revision(
            raw(
                "cmd-send-now",
                "sendQueuedNow",
                Some(&session_id),
                json!({ "queueItemId": "queue_cmd-q1" }),
            ),
            rev,
        ))
        .await;
    assert_eq!(promoted.status, CommandAckStatus::Accepted);
    assert!(matches!(
        promoted.result,
        Some(CommandResult::InputAccepted {
            delivery: InputDelivery::StartNow,
            ..
        })
    ));
    let snapshot = runtime.snapshot(&session_id).await.unwrap();
    assert_eq!(snapshot.control.phase, SessionPhase::Running);
    assert!(snapshot.queue.items.is_empty());
    let last_input = snapshot
        .rows
        .window
        .iter()
        .rev()
        .find_map(|row| match row {
            ConversationRow::UserInput(user) => Some(user.text.clone()),
            _ => None,
        })
        .unwrap();
    assert_eq!(last_input, "first edited");
    assert!(snapshot.queue.auto_drain, "promotion preserves auto drain");

    // Queued command text/attribution survives through the promoted turn.
    assert!(snapshot
        .rows
        .window
        .iter()
        .any(|row| matches!(row, ConversationRow::UserInput(user)
            if user.source_command_id.as_deref() == Some("cmd-q1"))));
    assert_eq!(
        snapshot
            .rows
            .window
            .iter()
            .filter(|row| matches!(row, ConversationRow::TurnHeader(header)
                if header.state == witcode_v4::rows::TurnHeaderState::CompletedInterrupted))
            .count(),
        1
    );
}

#[tokio::test]
async fn runtime_topics_keep_independent_watermarks_and_support_resync() {
    let runtime = InMemoryRuntime::with_defaults();
    runtime.ensure_workspace("ws-1");
    let session_id = create_session(&runtime, "cmd-create", None).await;

    let conversation_sub = runtime
        .subscribe_conversation_reserved(
            ConversationSubscribeRequest::new(session_id.clone(), "conn-1")
                .with_profile(DeliveryProfileName::Replayable),
        )
        .await
        .unwrap();
    assert_eq!(conversation_sub.ack.mode, SubscribeMode::Snapshot);
    let conversation_res = conversation_sub.reservation.expect("conversation snapshot");
    let conversation_sid = conversation_res.subscription_id.clone();
    assert_eq!(
        conversation_res.frame.topic,
        format!("conversation/{session_id}")
    );
    assert!(runtime
        .commit_conversation_reservation(&session_id, &conversation_res)
        .unwrap());

    let index_sub = match runtime
        .subscribe_topic(&v4_params(
            "sessions-index/ws-1",
            "idx-conn",
            "web-remote-replayable",
        ))
        .await
        .unwrap()
    {
        RuntimeSubscribeResult::SessionsIndex(result) => result,
        other => panic!("unexpected {other:?}"),
    };
    assert_eq!(index_sub.ack.mode, SubscribeMode::Snapshot);
    let index_res = index_sub.reservation.expect("index snapshot");
    let index_sid = index_res.subscription_id.clone();
    let index_snapshot = match &index_res.frame.payload {
        SessionsIndexFramePayload::Snapshot { snapshot } => snapshot.clone(),
        other => panic!("unexpected {other:?}"),
    };
    assert_eq!(index_snapshot.sessions.len(), 1);
    assert_eq!(index_snapshot.sessions[0].session_id, session_id);

    let config_sub = match runtime
        .subscribe_topic(&v4_params(
            "workspace-config/ws-1",
            "cfg-conn",
            "desktop-continuous",
        ))
        .await
        .unwrap()
    {
        RuntimeSubscribeResult::WorkspaceConfig(result) => result,
        other => panic!("unexpected {other:?}"),
    };
    assert_eq!(config_sub.ack.mode, SubscribeMode::Snapshot);
    let config_res = config_sub.reservation.expect("config snapshot");
    let config_sid = config_res.subscription_id.clone();
    assert!(matches!(
        config_res.frame.payload,
        WorkspaceConfigFramePayload::Snapshot { .. }
    ));
    assert_eq!(
        runtime.topic_for_subscription(&index_sid).as_deref(),
        Some("sessions-index/ws-1")
    );
    assert_eq!(
        runtime.topic_for_subscription(&config_sid).as_deref(),
        Some("workspace-config/ws-1")
    );

    // A conversation rename advances conversation + sessions-index but not workspace-config.
    let renamed = runtime
        .dispatch_command(raw(
            "cmd-rename",
            "renameSession",
            Some(&session_id),
            json!({ "title": "Renamed session" }),
        ))
        .await;
    assert_eq!(renamed.status, CommandAckStatus::Accepted);

    let conv_frame = conversation_frame(runtime.flush(&conversation_sid).unwrap());
    conv_frame.validate().unwrap();
    assert!(!match &conv_frame.payload {
        ConversationFramePayload::Deltas { deltas } => deltas.is_empty(),
        _ => true,
    });
    let idx_frame = index_frame(runtime.flush(&index_sid).unwrap());
    idx_frame.validate().unwrap();
    match &idx_frame.payload {
        SessionsIndexFramePayload::Deltas { deltas } => {
            assert!(deltas.iter().any(|delta| matches!(
                delta,
                witcode_v4::sessions_index::SessionsIndexDelta::SessionUpserted { session }
                    if session.title == "Renamed session"
            )))
        }
        other => panic!("unexpected {other:?}"),
    }
    assert!(runtime.flush(&config_sid).is_none());
    assert!(runtime.flush(&conversation_sid).is_none());
    assert!(runtime.flush(&index_sid).is_none());
    assert_eq!(
        runtime
            .sessions_index_snapshot("ws-1")
            .await
            .unwrap()
            .sessions[0]
            .title,
        "Renamed session"
    );

    // Publishing workspace config advances only the config topic.
    let config_state = WorkspaceConfigState {
        config_options: vec![WorkspaceConfigOption {
            id: "theme.dark".into(),
            name: "Dark mode".into(),
            description: None,
            category: None,
            option_type: WorkspaceConfigOptionType::Boolean,
            current_value: WorkspaceConfigCurrentValue::Bool(true),
            options: None,
        }],
        slash_commands: Vec::new(),
    };
    assert_eq!(
        runtime.publish_workspace_config("ws-1", config_state.clone()),
        Ok(true)
    );
    assert_eq!(
        runtime.publish_workspace_config("ws-1", config_state.clone()),
        Ok(false)
    );
    let cfg_frame = config_frame(runtime.flush(&config_sid).unwrap());
    cfg_frame.validate().unwrap();
    match &cfg_frame.payload {
        WorkspaceConfigFramePayload::Deltas { deltas } => {
            assert_eq!(deltas.len(), 1);
            assert_eq!(
                deltas[0],
                witcode_v4::workspace_config::WorkspaceConfigDelta::ConfigUpdated {
                    config: config_state.clone()
                }
            );
        }
        other => panic!("unexpected {other:?}"),
    }
    assert_eq!(
        runtime.workspace_config_state("ws-1").await,
        Some(config_state)
    );
    assert!(runtime.flush(&conversation_sid).is_none());
    assert!(runtime.flush(&index_sid).is_none());
    assert!(runtime.flush(&config_sid).is_none());

    // Conversation resync uses recovery delivery and can commit through the runtime.
    let resync = runtime
        .resync_conversation(
            &session_id,
            &conversation_sid,
            ConversationResyncRequest {
                base: Some(SubscribeBase {
                    log_epoch: format!("g1-{session_id}"),
                    seq: 0,
                }),
                force_snapshot: true,
            },
        )
        .unwrap()
        .expect("resync result");
    assert_eq!(resync.ack.mode, SubscribeMode::Snapshot);
    let resync_res = resync.reservation.expect("recovery reservation");
    assert_eq!(
        resync_res.delivery_kind,
        witcode_v4::wire::TopicFrameDeliveryKind::Recovery
    );
    assert!(matches!(
        resync_res.frame.payload,
        ConversationFramePayload::Snapshot { .. }
    ));
    assert!(runtime
        .commit_conversation_reservation(&session_id, &resync_res)
        .unwrap());

    // Unsubscribe removes the subscription; subsequent flushes return None.
    assert!(runtime.unsubscribe(
        &format!("conversation/{session_id}"),
        &conversation_sid,
        Some("conn-1")
    ));
    assert!(runtime.flush(&conversation_sid).is_none());
    assert!(runtime.topic_for_subscription(&conversation_sid).is_none());

    // Unknown topic and unknown workspace errors are explicit.
    assert!(matches!(
        runtime
            .subscribe_topic(&v4_params("not-a-topic/ws-1", "c", "desktop-continuous"))
            .await,
        Err(RuntimeError::UnknownTopic(_))
    ));
    assert!(matches!(
        runtime
            .subscribe_topic(&v4_params(
                "sessions-index/missing-ws",
                "c2",
                "web-remote-replayable"
            ))
            .await,
        Err(RuntimeError::WorkspaceNotFound(_))
    ));
    assert!(runtime.snapshot("missing-session").await.is_none());

    // V4 params conversation subscribe through the generic topic entry point.
    let v4_sub = runtime
        .subscribe_topic(&v4_params(
            &format!("conversation/{session_id}"),
            "v4-conn",
            "desktop-continuous",
        ))
        .await
        .unwrap();
    match v4_sub {
        RuntimeSubscribeResult::Conversation(result) => {
            assert!(matches!(
                result.ack.mode,
                SubscribeMode::Snapshot | SubscribeMode::Resume
            ));
            assert_eq!(result.ack.log_epoch, format!("g1-{session_id}"));
        }
        other => panic!("unexpected {other:?}"),
    }
}

#[tokio::test]
async fn restore_conversation_rebuilds_empty_projection_without_fanout() {
    let runtime = InMemoryRuntime::with_defaults();
    let session_id = create_session(&runtime, "cmd-restore", None).await;
    let log_epoch = format!("g1-{session_id}");
    let history = vec![
        event(
            &session_id,
            2,
            "turn_started",
            json!({"input": "历史问题", "messageId": "msg-user-1", "turnNumber": 1}),
        ),
        event(
            &session_id,
            3,
            "model_streaming",
            json!({"kind": "text_start", "assistantMessageId": "msg-a-1"}),
        ),
        event(
            &session_id,
            4,
            "model_streaming",
            json!({"kind": "text_delta", "delta": "历史回答", "assistantMessageId": "msg-a-1"}),
        ),
        event(
            &session_id,
            5,
            "model_streaming",
            json!({"kind": "text_end", "assistantMessageId": "msg-a-1"}),
        ),
        event(
            &session_id,
            6,
            "model_streaming",
            json!({"kind": "tool_input_start", "toolCallId": "call-1", "toolName": "Bash"}),
        ),
        event(
            &session_id,
            7,
            "model_streaming",
            json!({"kind": "tool_input_delta", "toolCallId": "call-1", "delta": "{\"command\":\"echo hi\"}"}),
        ),
        event(
            &session_id,
            8,
            "model_streaming",
            json!({"kind": "tool_input_end", "toolCallId": "call-1"}),
        ),
        event(
            &session_id,
            9,
            "tool_call_scheduled",
            json!({"toolCallId": "call-1", "toolName": "Bash", "input": {"command": "echo hi"}}),
        ),
        event(
            &session_id,
            10,
            "tool_call_started",
            json!({"toolCallId": "call-1", "toolName": "Bash"}),
        ),
        event(
            &session_id,
            11,
            "tool_call_result",
            json!({"toolCallId": "call-1", "result": {"success": true, "content": "hi\n"}}),
        ),
        event(
            &session_id,
            12,
            "turn_complete",
            json!({
                "resultType": "success",
                "response": "历史回答",
                "tokenCount": 3,
                "toolCallCount": 1,
                "duration": 10
            }),
        ),
    ];
    let outcome = runtime
        .restore_conversation(&session_id, &history, 13)
        .await
        .expect("restore conversation projection");
    assert_eq!(outcome.applied_events, history.len());
    assert_eq!(outcome.seq, 13);
    assert!(outcome.rows >= 4, "restored rows: {}", outcome.rows);
    assert_eq!(outcome.log_epoch, log_epoch);

    let restored = runtime.snapshot(&session_id).await.unwrap();
    assert_eq!(restored.seq, 13);
    assert!(restored
        .rows
        .window
        .iter()
        .any(|row| matches!(row, ConversationRow::UserInput(user) if user.text == "历史问题")));
    assert!(restored
        .rows
        .window
        .iter()
        .any(|row| matches!(row, ConversationRow::AssistantText(text) if text.text == "历史回答")));
    let tool = tool_row(&restored, "call-1");
    assert_eq!(tool.tool_name, "Bash");
    assert_eq!(tool.status, ToolCallStatus::Success);
    assert!(tool
        .output
        .as_ref()
        .is_some_and(|output| output.text.contains("hi")));

    // A stale base below the restored floor must get a full snapshot, never an
    // empty delta resume (which would show an empty timeline after restart).
    let stale = runtime
        .subscribe_conversation_reserved(
            ConversationSubscribeRequest::new(session_id.clone(), "conn-stale")
                .with_profile(DeliveryProfileName::Continuous)
                .with_base(Some(SubscribeBase {
                    log_epoch: log_epoch.clone(),
                    seq: 5,
                })),
        )
        .await
        .unwrap();
    assert_eq!(stale.ack.mode, SubscribeMode::Snapshot);
    let reservation = stale.reservation.expect("stale base snapshot");
    match &reservation.frame.payload {
        ConversationFramePayload::Snapshot { snapshot } => {
            assert_eq!(snapshot.seq, 13);
            assert!(snapshot
                .rows
                .window
                .iter()
                .any(|row| matches!(row, ConversationRow::ToolCall(tool) if tool.tool_call_id == "call-1")));
        }
        other => panic!("expected snapshot, got {other:?}"),
    }
    assert!(runtime
        .commit_conversation_reservation(&session_id, &reservation)
        .unwrap());

    // Restoring a populated projection is refused: no double apply.
    let error = runtime
        .restore_conversation(&session_id, &history, 13)
        .await
        .unwrap_err();
    assert!(matches!(error, RuntimeError::InvalidParams(_)));
    let unchanged = runtime.snapshot(&session_id).await.unwrap();
    assert_eq!(unchanged.seq, 13);
    assert_eq!(unchanged.rows.window.len(), restored.rows.window.len());
}

#[tokio::test]
async fn restore_conversation_rejects_invalid_history_before_mutating_projection() {
    let runtime = InMemoryRuntime::with_defaults();
    let session_id = create_session(&runtime, "cmd-restore-invalid", None).await;
    let invalid = vec![
        event(&session_id, 5, "turn_started", json!({"input": "first"})),
        event(
            &session_id,
            5,
            "turn_complete",
            json!({"resultType": "success"}),
        ),
    ];
    let error = runtime
        .restore_conversation(&session_id, &invalid, 6)
        .await
        .unwrap_err();
    assert!(matches!(error, RuntimeError::InvalidParams(_)));
    let untouched = runtime.snapshot(&session_id).await.unwrap();
    assert_eq!(untouched.seq, 0);
    assert!(untouched.rows.window.is_empty());
}

fn scheduled_tool_event(session_id: &str, seq: i64, tool_call_id: &str) -> SessionEvent {
    event(
        session_id,
        seq,
        "tool_call_scheduled",
        json!({
            "toolCallId": tool_call_id,
            "toolName": "Bash",
            "input": { "command": "echo concurrent" }
        }),
    )
}

#[tokio::test]
async fn external_event_sequences_are_allocated_atomically_and_never_roll_back() {
    let runtime = InMemoryRuntime::with_defaults();
    runtime.ensure_workspace("ws-1");
    let session_id = create_session(&runtime, "cmd-create", Some("initial")).await;
    assert_eq!(
        runtime.session_workspace_id(&session_id).as_deref(),
        Some("ws-1")
    );
    let before = runtime.snapshot(&session_id).await.unwrap();

    // Concurrent sequence reservations are unique and strictly ordered.
    let mut handles = Vec::new();
    for _ in 0..16 {
        let runtime = runtime.clone();
        let session_id = session_id.clone();
        handles.push(tokio::spawn(async move {
            runtime
                .allocate_external_seq(&session_id)
                .await
                .expect("allocate external seq")
        }));
    }
    let mut allocated = Vec::new();
    for handle in handles {
        allocated.push(handle.await.expect("join allocator"));
    }
    allocated.sort_unstable();
    let expected: Vec<i64> = (before.seq + 1..=before.seq + 16).collect();
    assert_eq!(allocated, expected);

    // Auto-allocated external events are strictly monotonic even when the
    // caller supplies a stale/duplicate sequence number.
    let mut previous = runtime.snapshot(&session_id).await.unwrap().seq;
    let head_before_auto = previous;
    for index in 0..8 {
        runtime
            .ingest_event_auto(scheduled_tool_event(
                &session_id,
                1,
                &format!("auto-{index}"),
            ))
            .await
            .expect("auto ingest");
        let current = runtime.snapshot(&session_id).await.unwrap().seq;
        if index == 0 {
            // Reservations that were never ingested still force the head past them.
            assert!(current > head_before_auto);
        } else {
            assert_eq!(current, previous + 1);
        }
        previous = current;
    }

    // Explicit duplicate / rewound sequences are re-sequenced above the head so
    // the log and snapshot never duplicate or roll back `seq`.
    let duplicate_seq = runtime.snapshot(&session_id).await.unwrap().seq;
    runtime
        .ingest_event(scheduled_tool_event(&session_id, duplicate_seq, "dup"))
        .await
        .expect("duplicate seq is re-sequenced");
    assert_eq!(
        runtime.snapshot(&session_id).await.unwrap().seq,
        duplicate_seq + 1
    );
    runtime
        .ingest_event(scheduled_tool_event(&session_id, 1, "rewind"))
        .await
        .expect("rewound seq is re-sequenced");
    let after_rewind = runtime.snapshot(&session_id).await.unwrap().seq;
    assert_eq!(after_rewind, duplicate_seq + 2);

    // Interleaved internal command events (turn/patch serial) never make
    // snapshot.seq regress and a stale external event advances past them.
    let ack = runtime
        .dispatch_command(raw(
            "cmd-rename-1",
            "renameSession",
            Some(&session_id),
            json!({ "title": "Renamed while ingesting" }),
        ))
        .await;
    assert_eq!(ack.status, CommandAckStatus::Accepted);
    let after_command = runtime.snapshot(&session_id).await.unwrap().seq;
    assert!(after_command > after_rewind);
    runtime
        .ingest_event(scheduled_tool_event(&session_id, after_rewind + 1, "stale"))
        .await
        .expect("stale external event is re-sequenced");
    assert_eq!(
        runtime.snapshot(&session_id).await.unwrap().seq,
        after_command + 1
    );
}

#[tokio::test]
async fn concurrent_external_events_keep_subscription_resume_contiguous() {
    let runtime = InMemoryRuntime::with_defaults();
    runtime.ensure_workspace("ws-1");
    let session_id = create_session(&runtime, "cmd-create", Some("hello")).await;
    let initial = runtime.snapshot(&session_id).await.unwrap();
    let subscription = runtime
        .subscribe_conversation_reserved(
            ConversationSubscribeRequest::new(session_id.clone(), "conn-concurrent")
                .with_profile(DeliveryProfileName::Replayable),
        )
        .await
        .expect("subscribe conversation");
    let reservation = subscription.reservation.expect("initial snapshot");
    let subscription_id = reservation.subscription_id.clone();
    assert!(runtime
        .commit_conversation_reservation(&session_id, &reservation)
        .unwrap());

    let mut handles = Vec::new();
    for index in 0..12 {
        let runtime = runtime.clone();
        let session_id = session_id.clone();
        handles.push(tokio::spawn(async move {
            if index % 3 == 0 {
                let ack = runtime
                    .dispatch_command(raw(
                        &format!("cmd-rename-{index}"),
                        "renameSession",
                        Some(&session_id),
                        json!({ "title": format!("Title {index}") }),
                    ))
                    .await;
                assert_eq!(ack.status, CommandAckStatus::Accepted);
            } else {
                runtime
                    .ingest_event_auto(scheduled_tool_event(
                        &session_id,
                        1,
                        &format!("call-{index}"),
                    ))
                    .await
                    .expect("auto ingest");
            }
        }));
    }
    for handle in handles {
        handle.await.expect("join writer");
    }

    let snapshot = runtime.snapshot(&session_id).await.unwrap();
    assert_eq!(snapshot.seq, initial.seq + 12);

    // The live subscription buffered the whole span without losing a frame.
    let frame = conversation_frame(runtime.flush(&subscription_id).expect("live frame"));
    assert_eq!(frame.from_seq, initial.seq);
    assert_eq!(frame.to_seq, snapshot.seq);

    // A fresh subscription resuming from the pre-write base replays the same
    // contiguous span from the bounded replay log.
    let resumed = runtime
        .subscribe_conversation_reserved(
            ConversationSubscribeRequest::new(session_id.clone(), "conn-resume")
                .with_profile(DeliveryProfileName::Replayable)
                .with_base(Some(SubscribeBase {
                    log_epoch: initial.log_epoch.clone(),
                    seq: initial.seq,
                })),
        )
        .await
        .expect("resume conversation");
    assert_eq!(resumed.ack.mode, SubscribeMode::Resume);
    let replayed = resumed.reservation.expect("resume reservation");
    assert_eq!(replayed.frame.from_seq, initial.seq);
    assert_eq!(replayed.frame.to_seq, snapshot.seq);
    assert!(runtime
        .commit_conversation_reservation(&session_id, &replayed)
        .unwrap());
}

#[tokio::test]
async fn forward_jumps_and_extreme_sequences_are_requeued_without_log_gaps() {
    let runtime = InMemoryRuntime::with_defaults();
    runtime.ensure_workspace("ws-1");
    let session_id = create_session(&runtime, "cmd-create", Some("hello")).await;
    let initial = runtime.snapshot(&session_id).await.unwrap();
    let subscription = runtime
        .subscribe_conversation_reserved(
            ConversationSubscribeRequest::new(session_id.clone(), "conn-forward")
                .with_profile(DeliveryProfileName::Replayable),
        )
        .await
        .expect("subscribe conversation");
    let reservation = subscription.reservation.expect("initial snapshot");
    let subscription_id = reservation.subscription_id.clone();
    assert!(runtime
        .commit_conversation_reservation(&session_id, &reservation)
        .unwrap());

    // A forward jump is never accepted verbatim: the event lands at head + 1.
    runtime
        .ingest_event(scheduled_tool_event(&session_id, initial.seq + 10, "jump"))
        .await
        .expect("forward jump is re-sequenced");
    assert_eq!(
        runtime.snapshot(&session_id).await.unwrap().seq,
        initial.seq + 1
    );

    // Zero, negative and i64::MAX inputs are also normalized to head + 1.
    runtime
        .ingest_event(scheduled_tool_event(&session_id, 0, "zero"))
        .await
        .expect("zero seq is re-sequenced");
    runtime
        .ingest_event(scheduled_tool_event(&session_id, -5, "negative"))
        .await
        .expect("negative seq is re-sequenced");
    runtime
        .ingest_event(scheduled_tool_event(&session_id, i64::MAX, "max"))
        .await
        .expect("extreme seq is re-sequenced");
    let expected = initial.seq + 4;
    assert_eq!(runtime.snapshot(&session_id).await.unwrap().seq, expected);

    // Exactly the next contiguous number is accepted as-is.
    runtime
        .ingest_event(scheduled_tool_event(
            &session_id,
            expected + 1,
            "contiguous",
        ))
        .await
        .expect("contiguous seq is accepted");
    assert_eq!(
        runtime.snapshot(&session_id).await.unwrap().seq,
        expected + 1
    );

    // The live subscription saw a contiguous span with no hole.
    let frame = conversation_frame(runtime.flush(&subscription_id).expect("live frame"));
    assert_eq!(frame.from_seq, initial.seq);
    assert_eq!(frame.to_seq, expected + 1);

    // A fresh resume from the pre-write base replays every frame without
    // falling back to a snapshot.
    let resumed = runtime
        .subscribe_conversation_reserved(
            ConversationSubscribeRequest::new(session_id.clone(), "conn-resume-forward")
                .with_profile(DeliveryProfileName::Replayable)
                .with_base(Some(SubscribeBase {
                    log_epoch: initial.log_epoch.clone(),
                    seq: initial.seq,
                })),
        )
        .await
        .expect("resume conversation");
    assert_eq!(resumed.ack.mode, SubscribeMode::Resume);
    let replayed = resumed.reservation.expect("resume reservation");
    assert_eq!(replayed.frame.from_seq, initial.seq);
    assert_eq!(replayed.frame.to_seq, expected + 1);
    assert!(runtime
        .commit_conversation_reservation(&session_id, &replayed)
        .unwrap());
}

#[tokio::test]
async fn allocate_external_seq_reservations_and_overflow_are_explicit() {
    let runtime = InMemoryRuntime::with_defaults();
    runtime.ensure_workspace("ws-1");
    let session_id = create_session(&runtime, "cmd-create", Some("initial")).await;
    let initial = runtime.snapshot(&session_id).await.unwrap();

    // Allocation advances the session head without writing to the log or snapshot.
    let reserved = runtime
        .allocate_external_seq(&session_id)
        .await
        .expect("allocate external seq");
    assert_eq!(reserved, initial.seq + 1);
    assert_eq!(
        runtime.snapshot(&session_id).await.unwrap().seq,
        initial.seq
    );

    // Documented combination: the reserved number is already part of the head, so
    // passing it to ingest_event is treated as stale and re-sequenced to head + 1.
    runtime
        .ingest_event(scheduled_tool_event(&session_id, reserved, "reserved"))
        .await
        .expect("reserved sequence is re-sequenced");
    assert_eq!(
        runtime.snapshot(&session_id).await.unwrap().seq,
        reserved + 1
    );

    // An unused reservation is skipped: ingest_event_auto allocates above it and
    // following explicit contiguous sequences remain accepted.
    let skipped = runtime
        .allocate_external_seq(&session_id)
        .await
        .expect("allocate external seq again");
    assert_eq!(skipped, reserved + 2);
    runtime
        .ingest_event_auto(scheduled_tool_event(&session_id, 1, "auto"))
        .await
        .expect("auto ingest");
    assert_eq!(
        runtime.snapshot(&session_id).await.unwrap().seq,
        skipped + 1
    );
    let head = runtime.snapshot(&session_id).await.unwrap().seq;
    runtime
        .ingest_event(scheduled_tool_event(&session_id, head + 1, "contiguous"))
        .await
        .expect("contiguous ingest");
    assert_eq!(runtime.snapshot(&session_id).await.unwrap().seq, head + 1);

    // Near i64::MAX: explicit values are accepted only when exactly next, and any
    // further allocation/ingest returns an explicit overflow error without panicking.
    let overflow_session = create_session(&runtime, "cmd-create-overflow", None).await;
    runtime
        .restore_conversation(&overflow_session, &[], i64::MAX - 2)
        .await
        .expect("restore empty projection with high floor");
    assert_eq!(
        runtime.snapshot(&overflow_session).await.unwrap().seq,
        i64::MAX - 2
    );
    runtime
        .ingest_event(scheduled_tool_event(&overflow_session, i64::MAX, "too-far"))
        .await
        .expect("forward jump below max is re-sequenced");
    assert_eq!(
        runtime.snapshot(&overflow_session).await.unwrap().seq,
        i64::MAX - 1
    );
    runtime
        .ingest_event(scheduled_tool_event(
            &overflow_session,
            i64::MAX,
            "exact-next",
        ))
        .await
        .expect("exactly next max sequence is accepted");
    assert_eq!(
        runtime.snapshot(&overflow_session).await.unwrap().seq,
        i64::MAX
    );

    let error = runtime
        .ingest_event_auto(scheduled_tool_event(&overflow_session, 1, "after-max"))
        .await
        .expect_err("auto ingest overflow must be explicit");
    assert!(
        matches!(&error, RuntimeError::InvalidParams(message) if message.contains("overflow")),
        "unexpected overflow error: {error:?}"
    );
    let error = runtime
        .ingest_event(scheduled_tool_event(
            &overflow_session,
            1,
            "after-max-explicit",
        ))
        .await
        .expect_err("explicit ingest overflow must be explicit");
    assert!(matches!(error, RuntimeError::InvalidParams(_)));
    let error = runtime
        .allocate_external_seq(&overflow_session)
        .await
        .expect_err("allocation overflow must be explicit");
    assert!(matches!(error, RuntimeError::InvalidParams(_)));

    // Internal command events fail explicitly too instead of panicking or wrapping.
    let ack = runtime
        .dispatch_command(raw(
            "cmd-rename-overflow",
            "renameSession",
            Some(&overflow_session),
            json!({ "title": "overflow" }),
        ))
        .await;
    assert_ne!(ack.status, CommandAckStatus::Accepted);
    assert_eq!(
        runtime.snapshot(&overflow_session).await.unwrap().seq,
        i64::MAX
    );
}
