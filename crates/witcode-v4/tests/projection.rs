//! Conversation projection reducer + derived read models: streaming/tool lifecycle,
//! queue/mode events, subagents/compact/background/goal facts, row windowing and plans.

use pretty_assertions::assert_eq;
use serde_json::{json, Value};
use witcode_v4::constants::{DeliveryProfileName, StreamablePath};
use witcode_v4::delta::{apply_conversation_deltas, ConversationDelta, WorkflowRunWireBounds};
use witcode_v4::projection::{build_tool_output, ConversationProjection, SessionEvent};
use witcode_v4::rows::{
    CompactMarkerStatus, CompactOrigin, ConversationRow, ExecutionKind, ExecutionOutputPreview,
    Feedback, GoalVerifyOutcome, SubagentStatus, TimelineMarkerLane, TimelineMarkerPayload,
    ToolCallStatus, TurnHeaderOrigin, TurnHeaderState, UserInputKind, UserInputOrigin,
};
use witcode_v4::sessions_index::SessionLastOutcome;
use witcode_v4::snapshot::{
    BackgroundWorkStatus, GoalStatus, InputRoutingMode, InteractionKind, SessionPhase, SteerState,
};
use witcode_v4::topic::{
    conversation_wire_snapshot, ConversationPublisherOptions, ConversationTopicPublisher,
};
use witcode_v4::transport::RowsRangeParams;

fn project(
    projection: &mut ConversationProjection,
    seq: &mut i64,
    event_type: &str,
    payload: Value,
) -> Vec<ConversationDelta> {
    *seq += 1;
    let event = SessionEvent::new(
        format!("evt-{seq}"),
        "session-1",
        Some("turn-1".to_string()),
        event_type,
        5_000 + *seq,
        *seq,
        payload,
    );
    let deltas = projection.project_event(&event);
    for delta in &deltas {
        delta
            .validate()
            .unwrap_or_else(|error| panic!("invalid delta from {event_type}: {error}: {delta:?}"));
    }
    deltas
}

fn start_turn(
    projection: &mut ConversationProjection,
    seq: &mut i64,
    text: &str,
) -> Vec<ConversationDelta> {
    project(
        projection,
        seq,
        "turn_started",
        json!({
            "input": text,
            "turnNumber": 1,
            "inputSource": "real_user",
            "clientId": "client-1",
            "sourceCommandId": "cmd-1",
            "mode": "build",
            "planEnabled": false,
            "inputKind": "sendText"
        }),
    )
}

fn tool_row(
    projection: &ConversationProjection,
    tool_call_id: &str,
) -> witcode_v4::rows::ToolCallRow {
    projection
        .snapshot()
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

fn turn_header(projection: &ConversationProjection) -> witcode_v4::rows::TurnHeaderRow {
    projection
        .snapshot()
        .rows
        .window
        .iter()
        .find_map(|row| match row {
            ConversationRow::TurnHeader(header) => Some(header.clone()),
            _ => None,
        })
        .expect("turn header")
}

#[test]
fn browser_screenshot_display_reaches_tool_output() {
    let mut projection = ConversationProjection::for_session("session-1", "g1");
    let mut seq = 0;
    start_turn(&mut projection, &mut seq, "capture screenshot");
    let _ = project(
        &mut projection,
        &mut seq,
        "tool_call_scheduled",
        json!({
            "toolCallId": "shot-1",
            "toolName": "browser_screenshot",
            "input": {}
        }),
    );
    let display = json!({
        "kind": "browser_screenshot",
        "imageBase64": "QUJDRA==",
        "mimeType": "image/png"
    });
    let deltas = project(
        &mut projection,
        &mut seq,
        "tool_call_result",
        json!({
            "toolCallId": "shot-1",
            "result": {
                "success": true,
                "content": "[Attached image/png]",
                "display": display
            }
        }),
    );
    assert!(matches!(
        deltas[0],
        ConversationDelta::RowUpserted {
            row: ConversationRow::ToolCall(_)
        }
    ));
    let row = tool_row(&projection, "shot-1");
    assert_eq!(row.output.as_ref().unwrap().display, Some(display));
    assert_eq!(row.status, ToolCallStatus::Success);
}

#[test]
fn streaming_text_reasoning_tools_and_turn_completion() {
    let mut projection = ConversationProjection::for_session("session-1", "g1");
    let mut seq = 0;
    let initial = projection.snapshot().clone();
    assert_eq!(initial.control.phase, SessionPhase::Draft);
    assert_eq!(initial.revision, 0);
    assert_eq!(initial.seq, 0);

    let deltas = start_turn(&mut projection, &mut seq, "Hello world");
    assert!(deltas.iter().any(|delta| matches!(
        delta,
        ConversationDelta::RowAppended { row: ConversationRow::TurnHeader(header) }
            if header.state == TurnHeaderState::Running && header.source_command_id.as_deref() == Some("cmd-1")
    )));
    assert!(deltas.iter().any(|delta| matches!(
        delta,
        ConversationDelta::RowAppended { row: ConversationRow::UserInput(user) }
            if user.text == "Hello world"
    )));
    let snapshot = projection.snapshot();
    assert_eq!(snapshot.control.phase, SessionPhase::Running);
    assert_eq!(snapshot.seq, seq);
    assert_eq!(snapshot.revision, 1);
    assert_eq!(projection.last_outcome(), None);

    let text_deltas = project(
        &mut projection,
        &mut seq,
        "model_streaming",
        json!({ "kind": "text_start", "assistantMessageId": "assistant-1" }),
    );
    assert!(matches!(
        text_deltas[0],
        ConversationDelta::RowAppended {
            row: ConversationRow::AssistantText(_)
        }
    ));
    let delta = project(
        &mut projection,
        &mut seq,
        "model_streaming",
        json!({ "kind": "text_delta", "delta": "Hello " }),
    );
    assert!(delta
        .iter()
        .any(|delta| matches!(delta, ConversationDelta::RowDelta { row_id: _, path: StreamablePath::Text, append } if append == "Hello ")));
    let delta = project(
        &mut projection,
        &mut seq,
        "model_streaming",
        json!({ "kind": "text_delta", "delta": "world" }),
    );
    assert!(!delta.is_empty());
    let end = project(
        &mut projection,
        &mut seq,
        "model_streaming",
        json!({ "kind": "text_end" }),
    );
    assert!(matches!(
        end[0],
        ConversationDelta::RowUpserted {
            row: ConversationRow::AssistantText(_)
        }
    ));
    let text_row = projection
        .snapshot()
        .rows
        .window
        .iter()
        .find_map(|row| match row {
            ConversationRow::AssistantText(row) => Some(row.clone()),
            _ => None,
        })
        .unwrap();
    assert_eq!(text_row.text, "Hello world");
    assert_eq!(
        text_row.state,
        witcode_v4::rows::AssistantTextState::Complete
    );

    // Reasoning stream.
    let _ = project(
        &mut projection,
        &mut seq,
        "model_streaming",
        json!({ "kind": "reasoning_start" }),
    );
    let _ = project(
        &mut projection,
        &mut seq,
        "model_streaming",
        json!({ "kind": "reasoning_delta", "delta": "thinking" }),
    );
    let _ = project(
        &mut projection,
        &mut seq,
        "model_streaming",
        json!({ "kind": "reasoning_end" }),
    );
    let reasoning_row = projection
        .snapshot()
        .rows
        .window
        .iter()
        .find_map(|row| match row {
            ConversationRow::Reasoning(row) => Some(row.clone()),
            _ => None,
        })
        .unwrap();
    assert_eq!(reasoning_row.text, "thinking");

    // Tool lifecycle: scheduled -> result success.
    let scheduled = project(
        &mut projection,
        &mut seq,
        "tool_call_scheduled",
        json!({
            "toolCallId": "call-1",
            "toolName": "Read",
            "input": { "path": "README.md" }
        }),
    );
    assert!(matches!(
        scheduled[0],
        ConversationDelta::RowAppended {
            row: ConversationRow::ToolCall(_)
        }
    ));
    let row = tool_row(&projection, "call-1");
    assert_eq!(row.tool_name, "Read");
    assert_eq!(row.status, ToolCallStatus::InputStreaming);
    assert_eq!(row.input, Some(json!({ "path": "README.md" })));
    assert_eq!(row.input_text, "{\"path\":\"README.md\"}");
    assert!(row.started_at.is_none());

    // Tool started transitions the row to running and records startedAt from
    // the event timestamp (MCP display metadata is merged for mcp_tool rows).
    let started_seq = seq + 1;
    let started = project(
        &mut projection,
        &mut seq,
        "tool_call_started",
        json!({
            "toolCallId": "call-1",
            "toolName": "Read",
            "startedAt": "2026-01-01T00:00:00Z",
            "display": { "kind": "mcp_tool", "name": "read-file" }
        }),
    );
    assert!(matches!(
        started[0],
        ConversationDelta::RowUpserted {
            row: ConversationRow::ToolCall(_)
        }
    ));
    let row = tool_row(&projection, "call-1");
    assert_eq!(row.status, ToolCallStatus::Running);
    assert_eq!(row.started_at, Some(5_000 + started_seq));
    assert_eq!(
        row.display,
        Some(json!({ "kind": "mcp_tool", "name": "read-file" }))
    );

    let result = project(
        &mut projection,
        &mut seq,
        "tool_call_result",
        json!({
            "toolCallId": "call-1",
            "result": { "success": true, "content": "file body" }
        }),
    );
    assert!(matches!(
        result[0],
        ConversationDelta::RowUpserted {
            row: ConversationRow::ToolCall(_)
        }
    ));
    let row = tool_row(&projection, "call-1");
    assert_eq!(row.status, ToolCallStatus::Success);
    assert_eq!(row.output.as_ref().unwrap().text, "file body");
    assert_eq!(row.started_at, Some(5_000 + started_seq));
    assert!(row.ended_at.is_some());

    // Tool error closes the row as Error with structured error.
    let _ = project(
        &mut projection,
        &mut seq,
        "tool_call_scheduled",
        json!({
            "toolCallId": "call-2",
            "toolName": "Bash",
            "input": { "command": "false" }
        }),
    );
    let error = project(
        &mut projection,
        &mut seq,
        "tool_call_error",
        json!({
            "toolCallId": "call-2",
            "error": { "type": "fault.toolExit", "message": "exit code 1" }
        }),
    );
    assert!(matches!(
        error[0],
        ConversationDelta::RowUpserted {
            row: ConversationRow::ToolCall(_)
        }
    ));
    let row = tool_row(&projection, "call-2");
    assert_eq!(row.status, ToolCallStatus::Error);
    let tool_error = row.error.as_ref().unwrap();
    assert_eq!(tool_error.code, "fault.toolExit");
    assert_eq!(tool_error.message, "exit code 1");
    assert!(row.ended_at.is_some());

    // Turn completion updates header, control and outcome.
    let complete = project(
        &mut projection,
        &mut seq,
        "turn_complete",
        json!({
            "resultType": "success",
            "duration": 1234.5,
            "historyRoundCount": 2,
            "usage": { "outputTokens": 42 }
        }),
    );
    assert!(complete.iter().any(|delta| matches!(
        delta,
        ConversationDelta::RowUpserted { row: ConversationRow::TurnHeader(header) }
            if header.state == TurnHeaderState::CompletedSuccess
                && header.result_type.as_deref() == Some("success")
                && header.ended_at.is_some()
                && header.active_ms == Some(1234.5)
                && header.history_round_count == Some(2)
                && header.output_tokens == Some(42)
    )));
    let snapshot = projection.snapshot();
    assert_eq!(snapshot.control.phase, SessionPhase::CompletedSuccess);
    assert!(snapshot.control.session_ended);
    assert_eq!(
        projection.last_outcome(),
        Some(SessionLastOutcome::Completed)
    );
    assert!(projection.schema_valid_snapshot());
    let revision_before_dropped = snapshot.revision;
    let seq_before_dropped = snapshot.seq;

    // Content streaming outside a running turn is dropped and counted.
    let dropped = project(
        &mut projection,
        &mut seq,
        "model_streaming",
        json!({ "kind": "text_delta", "delta": "late" }),
    );
    assert!(dropped.is_empty());
    let dropped = project(
        &mut projection,
        &mut seq,
        "model_streaming",
        json!({ "kind": "text_start" }),
    );
    assert!(dropped.is_empty());
    assert_eq!(projection.dropped_content_stream_event_count, 2);
    assert_eq!(projection.snapshot().revision, revision_before_dropped);
    assert_eq!(projection.snapshot().seq, seq_before_dropped + 2);

    // Unhandled event types are recorded, produce no deltas and do not bump revision.
    let unknown = project(&mut projection, &mut seq, "unknown_future_event", json!({}));
    assert!(unknown.is_empty());
    assert!(projection
        .unhandled_event_types
        .contains("unknown_future_event"));
    assert_eq!(projection.snapshot().revision, revision_before_dropped);
}

#[test]
fn turn_complete_error_max_turns_marks_failed_with_result_type() {
    let mut projection = ConversationProjection::for_session("session-1", "g1");
    let mut seq = 0;
    start_turn(&mut projection, &mut seq, "long task");

    let complete = project(
        &mut projection,
        &mut seq,
        "turn_complete",
        json!({
            "resultType": "error_max_turns",
            "duration": 139_487,
            "historyRoundCount": 8,
            "toolCallCount": 8,
            "tokenCount": 173_315
        }),
    );
    assert!(complete.iter().any(|delta| matches!(
        delta,
        ConversationDelta::RowUpserted { row: ConversationRow::TurnHeader(header) }
            if header.state == TurnHeaderState::Failed
                && header.result_type.as_deref() == Some("error_max_turns")
    )));

    let header = turn_header(&projection);
    assert_eq!(header.state, TurnHeaderState::Failed);
    assert_eq!(header.result_type.as_deref(), Some("error_max_turns"));
    assert_eq!(header.history_round_count, Some(8));
    assert_eq!(projection.snapshot().control.phase, SessionPhase::Error);
    assert_eq!(projection.last_outcome(), Some(SessionLastOutcome::Error));
    assert!(projection.schema_valid_snapshot());
}

#[test]
fn turn_error_marks_failed_with_stable_result_type() {
    let mut projection = ConversationProjection::for_session("session-1", "g1");
    let mut seq = 0;
    start_turn(&mut projection, &mut seq, "failing task");
    let _ = project(
        &mut projection,
        &mut seq,
        "turn_error",
        json!({
            "error": { "type": "fault.runtime.turnFailed", "message": "boom" },
            "turnPhase": "execution"
        }),
    );

    let header = turn_header(&projection);
    assert_eq!(header.state, TurnHeaderState::Failed);
    assert_eq!(
        header.result_type.as_deref(),
        Some("error_during_execution")
    );
    assert!(projection.schema_valid_snapshot());
}

#[test]
fn turn_error_and_cancelled_turn_pause_goal_and_hold_queue() {
    // Error path closes open streams/tools and holds queued input with pauseReason=error.
    let mut projection = ConversationProjection::for_session("session-1", "g1");
    let mut seq = 0;
    let _ = start_turn(&mut projection, &mut seq, "run");
    let _ = project(
        &mut projection,
        &mut seq,
        "model_streaming",
        json!({ "kind": "text_start" }),
    );
    let _ = project(
        &mut projection,
        &mut seq,
        "model_streaming",
        json!({ "kind": "text_delta", "delta": "partial" }),
    );
    let _ = project(
        &mut projection,
        &mut seq,
        "tool_call_scheduled",
        json!({ "toolCallId": "call-open", "toolName": "Bash", "input": {} }),
    );
    let _ = project(
        &mut projection,
        &mut seq,
        "turn_steer_queued",
        json!({
            "pendingInputId": "queue-1",
            "input": "later",
            "delivery": "queue",
            "intent": {
                "kind": "sendText",
                "text": "later",
                "sourceCommandId": "cmd-q",
                "clientId": "client-2",
                "provenance": { "sourceCommandId": "cmd-q", "queueItemId": "queue-1" }
            }
        }),
    );
    assert_eq!(projection.snapshot().queue.items.len(), 1);
    assert_eq!(
        projection.snapshot().queue.items[0].source_command_id,
        "cmd-q"
    );

    let deltas = project(
        &mut projection,
        &mut seq,
        "turn_error",
        json!({
            "error": {
                "code": "fault.model.overloaded",
                "message": "Overloaded",
                "recoverable": true
            }
        }),
    );
    assert!(deltas.iter().any(|delta| matches!(
        delta,
        ConversationDelta::RowUpserted { row: ConversationRow::AssistantText(row) }
            if row.text == "partial"
                && row.state == witcode_v4::rows::AssistantTextState::Interrupted
    )));
    let snapshot = projection.snapshot();
    assert_eq!(snapshot.control.phase, SessionPhase::Error);
    assert!(!snapshot.control.session_ended);
    let last_error = snapshot.control.last_error.as_ref().expect("last error");
    assert_eq!(last_error.code, "fault.model.overloaded");
    assert_eq!(last_error.message, "Overloaded");
    assert!(last_error.recoverable);
    assert_eq!(projection.last_outcome(), Some(SessionLastOutcome::Error));
    assert!(!snapshot.queue.auto_drain);
    assert_eq!(
        snapshot.queue.pause_reason,
        Some(witcode_v4::snapshot::QueuePauseReason::Error)
    );
    let row = tool_row(&projection, "call-open");
    assert_eq!(row.status, ToolCallStatus::Error);
    assert!(row.ended_at.is_some());
    let header_state = snapshot.rows.window.iter().find_map(|row| match row {
        ConversationRow::TurnHeader(header) => Some(header.state),
        _ => None,
    });
    assert_eq!(header_state, Some(TurnHeaderState::Failed));
    assert!(projection.schema_valid_snapshot());

    // Cancelled path pauses an active goal and holds a non-empty queue with pauseReason=stopped.
    let mut projection = ConversationProjection::for_session("session-1", "g1");
    let mut seq = 0;
    let _ = start_turn(&mut projection, &mut seq, "goal turn");
    let deltas = project(
        &mut projection,
        &mut seq,
        "target_changed",
        json!({
            "target": { "objective": "ship the fix", "status": "active", "targetId": "goal-1" }
        }),
    );
    assert!(!deltas.is_empty());
    {
        let goal = projection.snapshot().goal.as_ref().expect("goal");
        assert_eq!(goal.status, GoalStatus::Active);
        assert_eq!(goal.objective, "ship the fix");
        assert_eq!(goal.target_id, "goal-1");
    }
    let _ = project(
        &mut projection,
        &mut seq,
        "turn_steer_queued",
        json!({
            "pendingInputId": "queue-2",
            "input": "next",
            "delivery": "queue",
            "intent": { "kind": "sendText", "text": "next", "sourceCommandId": "cmd-q2" }
        }),
    );
    let _ = project(
        &mut projection,
        &mut seq,
        "turn_complete",
        json!({ "resultType": "cancelled" }),
    );
    let snapshot = projection.snapshot();
    assert_eq!(snapshot.control.phase, SessionPhase::CompletedInterrupted);
    assert!(snapshot.control.session_ended);
    assert_eq!(
        projection.last_outcome(),
        Some(SessionLastOutcome::Interrupted)
    );
    assert_eq!(snapshot.goal.as_ref().unwrap().status, GoalStatus::Paused);
    assert!(!snapshot.queue.auto_drain);
    assert_eq!(
        snapshot.queue.pause_reason,
        Some(witcode_v4::snapshot::QueuePauseReason::Stopped)
    );
    assert_eq!(snapshot.queue.items.len(), 1);
    let header_state = snapshot.rows.window.iter().find_map(|row| match row {
        ConversationRow::TurnHeader(header) => Some(header.state),
        _ => None,
    });
    assert_eq!(header_state, Some(TurnHeaderState::CompletedInterrupted));

    // preserveQueueAutoDrainOnCancel keeps autoDrain/pause untouched.
    let mut projection = ConversationProjection::for_session("session-1", "g1");
    let mut seq = 0;
    let _ = start_turn(&mut projection, &mut seq, "cancel keep");
    let _ = project(
        &mut projection,
        &mut seq,
        "turn_steer_queued",
        json!({
            "pendingInputId": "queue-3",
            "input": "next",
            "delivery": "queue",
            "intent": { "kind": "sendText", "text": "next", "sourceCommandId": "cmd-q3" }
        }),
    );
    let _ = project(
        &mut projection,
        &mut seq,
        "turn_complete",
        json!({ "resultType": "cancelled", "preserveQueueAutoDrainOnCancel": true }),
    );
    let queue = &projection.snapshot().queue;
    assert!(queue.auto_drain);
    assert_eq!(queue.pause_reason, None);
    assert_eq!(queue.items.len(), 1);
}

#[test]
fn queue_editing_subagent_compact_background_and_goal_verification_facts() {
    let mut projection = ConversationProjection::for_session("session-1", "g1");
    let mut seq = 0;
    let _ = start_turn(&mut projection, &mut seq, "work");

    // Queue facts: queued -> edit lock -> dispatch reservation -> reorder -> discard.
    for id in ["q1", "q2"] {
        let _ = project(
            &mut projection,
            &mut seq,
            "turn_steer_queued",
            json!({
                "pendingInputId": id,
                "input": format!("text {id}"),
                "delivery": "queue",
                "intent": {
                    "kind": "sendText",
                    "text": format!("text {id}"),
                    "sourceCommandId": format!("cmd-{id}")
                }
            }),
        );
    }
    let _ = project(
        &mut projection,
        &mut seq,
        "turn_steer_edit_lock_changed",
        json!({
            "pendingInputId": "q1",
            "editLock": { "editorId": "editor-1", "clientId": "client-1", "inputOrigin": "desktop" }
        }),
    );
    let _ = project(
        &mut projection,
        &mut seq,
        "turn_steer_dispatch_changed",
        json!({ "pendingInputId": "q1", "state": "reserved", "reservationId": "res-1" }),
    );
    let _ = project(
        &mut projection,
        &mut seq,
        "turn_steer_reordered",
        json!({ "orderedPendingInputIds": ["q2", "q1"], "targetTurnId": "turn-1" }),
    );
    {
        let queue = &projection.snapshot().queue;
        assert_eq!(queue.items.len(), 2);
        assert_eq!(queue.items[0].queue_item_id, "q2");
        assert_eq!(queue.items[0].order.queue_position, Some(0));
        assert_eq!(queue.items[1].queue_item_id, "q1");
        assert_eq!(queue.items[1].order.queue_position, Some(1));
        assert_eq!(
            queue.items[1].edit_lock.as_ref().unwrap().editor_id,
            "editor-1"
        );
        assert_eq!(
            queue.items[1].dispatch.reservation_id.as_deref(),
            Some("res-1")
        );
        assert_eq!(
            queue.items[1].dispatch.state,
            witcode_v4::snapshot::QueueDispatchState::Reserved
        );
    }
    let _ = project(
        &mut projection,
        &mut seq,
        "turn_steer_discarded",
        json!({ "pendingInputIds": ["q2"], "targetTurnId": "turn-1" }),
    );
    assert_eq!(projection.snapshot().queue.items.len(), 1);
    assert_eq!(projection.snapshot().queue.items[0].queue_item_id, "q1");

    // Mode / followup / autoDrain events.
    let deltas = project(
        &mut projection,
        &mut seq,
        "session_mode_changed",
        json!({ "mode": "plan", "planEnabled": true, "source": "command" }),
    );
    assert!(!deltas.is_empty());
    assert_eq!(projection.snapshot().config.mode, "plan");
    assert_eq!(projection.snapshot().config.plan_enabled, Some(true));

    let deltas = project(
        &mut projection,
        &mut seq,
        "followup_mode_changed",
        json!({ "mode": "guide" }),
    );
    assert!(!deltas.is_empty());
    assert_eq!(
        projection.snapshot().config.followup_mode,
        witcode_v4::model::FollowupMode::Guide
    );

    let deltas = project(
        &mut projection,
        &mut seq,
        "queue_auto_drain_changed",
        json!({ "autoDrain": false }),
    );
    assert!(!deltas.is_empty());
    assert!(!projection.snapshot().queue.auto_drain);
    assert_eq!(
        projection.snapshot().queue.pause_reason,
        Some(witcode_v4::snapshot::QueuePauseReason::Manual)
    );

    // Subagent spawn/stop.
    let spawn = project(
        &mut projection,
        &mut seq,
        "subagent_spawned",
        json!({
            "agentId": "agent-1",
            "taskId": "task-1",
            "executionId": "exec-1",
            "childSessionId": "child-1",
            "parentToolCallId": "call-parent",
            "description": "Explore the repo",
            "agentType": "Explore"
        }),
    );
    assert!(spawn.iter().any(|delta| matches!(
        delta,
        ConversationDelta::RowAppended { row: ConversationRow::Subagent(sub) }
            if sub.status == SubagentStatus::Running && sub.child_session_id.as_deref() == Some("child-1")
    )));
    {
        let subagents = projection.snapshot().subagents.as_ref().unwrap();
        assert_eq!(subagents.running.len(), 1);
        assert!(subagents.child_session_ids.contains(&"child-1".to_string()));
        assert_eq!(
            subagents.running[0].stop_control.as_ref().unwrap().task_id,
            "task-1"
        );
    }
    let stop = project(
        &mut projection,
        &mut seq,
        "subagent_stopped",
        json!({
            "agentId": "agent-1",
            "childSessionId": "child-1",
            "status": "completed",
            "summary": "Found things"
        }),
    );
    assert!(stop.iter().any(|delta| matches!(
        delta,
        ConversationDelta::RowUpserted { row: ConversationRow::Subagent(sub) } if sub.status == SubagentStatus::Success
    )));
    {
        let subagents = projection.snapshot().subagents.as_ref().unwrap();
        assert!(subagents.running.is_empty());
        assert_eq!(subagents.ended_total, 1);
        let ended = &subagents.ended.as_ref().unwrap()[0];
        assert_eq!(
            ended.status,
            witcode_v4::snapshot::EndedSubagentStatus::Success
        );
        assert_eq!(ended.summary.as_deref(), Some("Found things"));
    }

    // Compact lifecycle updates one marker row in place.
    let started = project(
        &mut projection,
        &mut seq,
        "compact_started",
        json!({ "operationId": "op-1", "trigger": "manual", "status": "started" }),
    );
    assert!(matches!(
        started[0],
        ConversationDelta::RowAppended {
            row: ConversationRow::TimelineMarker(_)
        }
    ));
    let completed = project(
        &mut projection,
        &mut seq,
        "compact_completed",
        json!({
            "operationId": "op-1",
            "trigger": "manual",
            "status": "completed",
            "preCompactTokenCount": 1000,
            "postCompactTokenCount": 300,
            "summaryMessageId": "summary-1"
        }),
    );
    assert!(matches!(
        completed[0],
        ConversationDelta::RowUpserted {
            row: ConversationRow::TimelineMarker(_)
        }
    ));
    let compact_rows: Vec<_> = projection
        .snapshot()
        .rows
        .window
        .iter()
        .filter_map(|row| match row {
            ConversationRow::TimelineMarker(row) => Some(row),
            _ => None,
        })
        .filter(|row| matches!(&row.marker, TimelineMarkerPayload::Compact { .. }))
        .collect();
    assert_eq!(compact_rows.len(), 1);
    match &compact_rows[0].marker {
        TimelineMarkerPayload::Compact {
            origin,
            status,
            tokens_before,
            tokens_after,
            summary_ref,
        } => {
            assert_eq!(*origin, CompactOrigin::Manual);
            assert_eq!(*status, CompactMarkerStatus::Success);
            assert_eq!(*tokens_before, Some(1000.0));
            assert_eq!(*tokens_after, Some(300.0));
            assert_eq!(summary_ref.as_deref(), Some("summary-1"));
        }
        other => panic!("unexpected marker {other:?}"),
    }
    // Boundary markers are currently ignored by the reducer.
    let boundary = project(
        &mut projection,
        &mut seq,
        "compact_boundary",
        json!({ "boundaryId": "boundary-1" }),
    );
    assert!(boundary.is_empty());

    // Background task facts.
    let _ = project(
        &mut projection,
        &mut seq,
        "background_task_started",
        json!({
            "taskId": "bg-1",
            "taskKind": "bash",
            "description": "sleep 10",
            "command": "sleep 10",
            "cancellable": true
        }),
    );
    {
        let works = &projection.snapshot().background_works;
        assert_eq!(works.len(), 1);
        assert_eq!(works[0].work_id, "bg-1");
        assert_eq!(works[0].status, BackgroundWorkStatus::Running);
        assert_eq!(works[0].title, "sleep 10");
        assert_eq!(works[0].cancellable, Some(true));
        assert_eq!(works[0].ended_at, None);
    }
    let _ = project(
        &mut projection,
        &mut seq,
        "background_task_completed",
        json!({ "taskId": "bg-1", "status": "completed" }),
    );
    let works = &projection.snapshot().background_works;
    assert_eq!(works.len(), 1);
    assert_eq!(works[0].status, BackgroundWorkStatus::ResultPending);
    assert!(works[0].ended_at.is_some());

    // Goal verification: simplification of upstream lifecycle (status + verifications + marker).
    let _ = project(
        &mut projection,
        &mut seq,
        "target_changed",
        json!({ "target": { "objective": "finish", "status": "active", "targetId": "goal-1" } }),
    );
    assert_eq!(
        projection.snapshot().goal.as_ref().unwrap().status,
        GoalStatus::Active
    );
    let _ = project(
        &mut projection,
        &mut seq,
        "target_completion_verification",
        json!({ "status": "started", "goalIteration": 1 }),
    );
    assert_eq!(
        projection.snapshot().goal.as_ref().unwrap().status,
        GoalStatus::Verifying
    );
    let _ = project(
        &mut projection,
        &mut seq,
        "target_completion_verification",
        json!({
            "status": "completed",
            "goalIteration": 1,
            "verification": { "passed": false },
            "reason": "tests missing"
        }),
    );
    let goal = projection.snapshot().goal.as_ref().unwrap();
    assert_eq!(goal.status, GoalStatus::NotSatisfied);
    assert_eq!(goal.verifications.len(), 1);
    assert_eq!(
        goal.verifications[0].outcome,
        witcode_v4::snapshot::GoalVerifyResult::NotSatisfied
    );
    assert_eq!(
        goal.verifications[0].reason.as_deref(),
        Some("tests missing")
    );
    let goal_markers: Vec<_> = projection
        .snapshot()
        .rows
        .window
        .iter()
        .filter_map(|row| match row {
            ConversationRow::TimelineMarker(row) => Some(row),
            _ => None,
        })
        .filter(|row| matches!(&row.marker, TimelineMarkerPayload::GoalVerify { .. }))
        .collect();
    assert!(!goal_markers.is_empty());
    match &goal_markers[0].marker {
        TimelineMarkerPayload::GoalVerify {
            iteration, outcome, ..
        } => {
            assert_eq!(*iteration, 1.0);
            assert_eq!(*outcome, GoalVerifyOutcome::Running);
        }
        other => panic!("unexpected {other:?}"),
    }
    assert!(projection.schema_valid_snapshot());
}

#[test]
fn input_routing_derivations_and_availability_follow_control() {
    let mut projection = ConversationProjection::for_session("session-1", "g1");
    let mut seq = 0;
    let initial = projection.snapshot().clone();
    assert_eq!(initial.input_routing.mode, InputRoutingMode::StartNow);
    assert_eq!(initial.control.phase, SessionPhase::Draft);

    let _ = start_turn(&mut projection, &mut seq, "hello");
    let snapshot = projection.snapshot();
    assert_eq!(snapshot.control.phase, SessionPhase::Running);
    assert_eq!(snapshot.input_routing.mode, InputRoutingMode::Enqueue);
    assert_eq!(snapshot.availability.send_queued_now.reason_code, None);

    // Guide followup changes routing while running.
    let _ = project(
        &mut projection,
        &mut seq,
        "followup_mode_changed",
        json!({ "mode": "guide" }),
    );
    assert_eq!(
        projection.snapshot().input_routing.mode,
        InputRoutingMode::Guide
    );

    // Completed with a held queue offers a choice.
    let _ = project(
        &mut projection,
        &mut seq,
        "turn_steer_queued",
        json!({
            "pendingInputId": "q-choice",
            "input": "waiting",
            "delivery": "queue",
            "intent": { "kind": "sendText", "text": "waiting", "sourceCommandId": "cmd-wait" }
        }),
    );
    let _ = project(
        &mut projection,
        &mut seq,
        "queue_auto_drain_changed",
        json!({ "autoDrain": false }),
    );
    let _ = project(
        &mut projection,
        &mut seq,
        "turn_complete",
        json!({ "resultType": "success" }),
    );
    {
        let snapshot = projection.snapshot();
        assert_eq!(snapshot.control.phase, SessionPhase::CompletedSuccess);
        assert!(!snapshot.queue.auto_drain);
        assert_eq!(snapshot.input_routing.mode, InputRoutingMode::Choice);
        assert_eq!(
            snapshot.input_routing.reason_code.as_deref(),
            Some("heldQueueInputRequiresChoice")
        );
        assert!(snapshot.availability.send_queued_now.reason_code.is_some());
    }
}

#[test]
fn wire_snapshot_tail_window_rows_range_and_plan_rows() {
    let mut publisher = ConversationTopicPublisher::new(
        "session-1",
        "g1-session-1",
        ConversationPublisherOptions::default(),
    );
    let mut seq = 0;
    // 32 turns * 2 rows (turnHeader + userInput) = 64 rows, beyond the 60-row tail window.
    for turn in 0..32 {
        seq += 1;
        publisher.ingest(&SessionEvent::new(
            format!("evt-start-{turn}"),
            "session-1",
            Some(format!("turn-{turn}")),
            "turn_started",
            1_000 + seq,
            seq,
            json!({
                "input": format!("message {turn}"),
                "clientId": "client-1",
                "sourceCommandId": format!("cmd-{turn}"),
                "mode": "build",
                "planEnabled": false
            }),
        ));
        seq += 1;
        publisher.ingest(&SessionEvent::new(
            format!("evt-complete-{turn}"),
            "session-1",
            Some(format!("turn-{turn}")),
            "turn_complete",
            1_000 + seq,
            seq,
            json!({ "resultType": "success", "duration": 10.0 }),
        ));
    }
    let full = publisher.get_snapshot();
    assert_eq!(full.rows.window.len(), 64);
    assert_eq!(publisher.current_seq(), seq);

    let wire = conversation_wire_snapshot(full, DeliveryProfileName::Continuous);
    assert_eq!(wire.rows.window.len(), 60);
    // totalCount and firstRowId describe the full visible row order before tail trimming.
    assert_eq!(wire.rows.total_count, 64.0);
    assert_eq!(
        wire.rows.first_row_id,
        Some(full.rows.window[0].row_id() as f64)
    );
    assert_eq!(wire.rows.window[0].row_id(), full.rows.window[4].row_id());
    assert_eq!(
        wire.rows.window,
        full.rows.window[full.rows.window.len() - 60..].to_vec()
    );
    assert!(wire.validate().is_ok());

    // rowsRange (tail + cursor) operates on the full projection rows.
    let params = |before: Option<i64>, limit: i64| RowsRangeParams {
        workspace: None,
        session_id: "session-1".into(),
        client_mode: Some(witcode_v4::constants::ClientMode::DesktopContinuous),
        before_row_id: before,
        limit,
        residency: None,
    };
    let tail = publisher.get_rows_range(&params(None, 5), DeliveryProfileName::Continuous);
    assert_eq!(tail.rows.len(), 5);
    assert_eq!(tail.has_more, true);
    assert_eq!(tail.at_seq, seq);
    assert_eq!(tail.at_revision, full.revision);
    assert_eq!(tail.at_log_epoch, "g1-session-1");
    let expected_ids: Vec<i64> = full.rows.window[full.rows.window.len() - 5..]
        .iter()
        .map(|row| row.row_id())
        .collect();
    let got_ids: Vec<i64> = tail
        .rows
        .iter()
        .map(|row| match row {
            witcode_v4::rows::ConversationRowOrUnreadable::Wire(row) => row.row_id(),
            other => panic!("unexpected row {other:?}"),
        })
        .collect();
    assert_eq!(got_ids, expected_ids);

    let cursor_before = full.rows.window[10].row_id();
    let before = publisher.get_rows_range(
        &params(Some(cursor_before), 5),
        DeliveryProfileName::Continuous,
    );
    assert_eq!(before.rows.len(), 5);
    assert_eq!(before.has_more, true);
    for row in &before.rows {
        let witcode_v4::rows::ConversationRowOrUnreadable::Wire(row) = row else {
            panic!("expected wire row");
        };
        assert!(row.row_id() < cursor_before);
    }
    let none_before = publisher.get_rows_range(
        &params(Some(full.rows.window[0].row_id()), 5),
        DeliveryProfileName::Continuous,
    );
    assert!(none_before.rows.is_empty());
    assert!(!none_before.has_more);

    // limit clamps to 1..=200.
    let clamped_high =
        publisher.get_rows_range(&params(None, 500), DeliveryProfileName::Continuous);
    assert_eq!(clamped_high.rows.len(), 64);
    assert!(!clamped_high.has_more);
    let clamped_low = publisher.get_rows_range(&params(None, -5), DeliveryProfileName::Continuous);
    assert_eq!(clamped_low.rows.len(), 1);
    assert!(clamped_low.has_more);

    // Plans: terminal ExitPlanMode rows with markdown, descending rowId.
    let mut plans_publisher = ConversationTopicPublisher::new(
        "session-plans",
        "g1-session-plans",
        ConversationPublisherOptions::default(),
    );
    let mut pseq = 0;
    let mut ingest =
        |publisher: &mut ConversationTopicPublisher, event_type: &str, payload: Value| {
            pseq += 1;
            publisher.ingest(&SessionEvent::new(
                format!("plan-evt-{pseq}"),
                "session-plans",
                Some("turn-plan".to_string()),
                event_type,
                2_000 + pseq,
                pseq,
                payload,
            ));
        };
    ingest(
        &mut plans_publisher,
        "turn_started",
        json!({ "input": "plan it", "clientId": "client-1", "sourceCommandId": "cmd-plan" }),
    );
    ingest(
        &mut plans_publisher,
        "tool_call_scheduled",
        json!({ "toolCallId": "plan-1", "toolName": "ExitPlanMode", "input": { "plan": "# First plan\n- a" } }),
    );
    ingest(
        &mut plans_publisher,
        "tool_call_result",
        json!({ "toolCallId": "plan-1", "result": { "success": true, "content": "ok" } }),
    );
    ingest(
        &mut plans_publisher,
        "tool_call_scheduled",
        json!({ "toolCallId": "other-1", "toolName": "Read", "input": { "plan": "# Not a plan tool" } }),
    );
    ingest(
        &mut plans_publisher,
        "tool_call_result",
        json!({ "toolCallId": "other-1", "result": { "success": true, "content": "ok" } }),
    );
    ingest(
        &mut plans_publisher,
        "tool_call_scheduled",
        json!({ "toolCallId": "plan-2", "toolName": "ExitPlanMode", "input": { "plan": "# Second plan\n- b" } }),
    );
    ingest(
        &mut plans_publisher,
        "tool_call_result",
        json!({ "toolCallId": "plan-2", "result": { "success": true, "content": "ok" } }),
    );
    // A running ExitPlanMode row is not a terminal plan yet.
    ingest(
        &mut plans_publisher,
        "tool_call_scheduled",
        json!({ "toolCallId": "plan-3", "toolName": "ExitPlanMode", "input": { "plan": "# Pending" } }),
    );
    let plans = plans_publisher.get_plans();
    assert_eq!(plans.plans.len(), 2);
    assert!(plans.plans[0].base.row_id > plans.plans[1].base.row_id);
    assert_eq!(plans.plans[0].tool_call_id, "plan-2");
    assert_eq!(plans.plans[1].tool_call_id, "plan-1");
    assert_eq!(plans.at_seq, pseq);
    assert_eq!(plans.at_log_epoch, "g1-session-plans");
}

#[test]
fn tool_output_truncation_and_coalesce_bounds_smoke() {
    let small = build_tool_output("short", Some(json!({ "kind": "text" })), "call-1");
    assert_eq!(small.text, "short");
    assert!(small.truncated.is_none());
    assert_eq!(small.display, Some(json!({ "kind": "text" })));

    let huge = "x".repeat(70_000);
    let output = build_tool_output(&huge, None, "call-9");
    let truncated = output.truncated.as_ref().expect("truncated output");
    assert_eq!(truncated.total_bytes, 70_000.0);
    assert_eq!(truncated.reference, "tool-output/call-9");
    assert!(output.text.starts_with(&"x".repeat(32 * 1024)));
    assert!(output.text.ends_with(&"x".repeat(32 * 1024)));
    assert!(output.text.contains('\u{2026}'));

    // Coalescing is deterministic and preserves the bounds struct defaults.
    let bounds = WorkflowRunWireBounds::default();
    let deltas = vec![
        ConversationDelta::RowDelta {
            row_id: 1,
            path: StreamablePath::Text,
            append: "a".into(),
        },
        ConversationDelta::RowDelta {
            row_id: 1,
            path: StreamablePath::Text,
            append: "b".into(),
        },
    ];
    let coalesced = witcode_v4::delta::coalesce_conversation_deltas(&deltas, bounds);
    assert!(!coalesced.is_empty());
    let total: String = coalesced
        .iter()
        .filter_map(|delta| match delta {
            ConversationDelta::RowDelta { append, .. } => Some(append.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(total, "ab");
}

#[test]
fn model_complete_accumulates_usage_and_updates_context_window() {
    let mut projection = ConversationProjection::for_session("session-1", "g1");
    let mut seq = 0;
    let _ = project(
        &mut projection,
        &mut seq,
        "session_created",
        json!({ "contextWindow": 200_000 }),
    );
    let _ = start_turn(&mut projection, &mut seq, "hello");

    let deltas = project(
        &mut projection,
        &mut seq,
        "model_complete",
        json!({
            "content": "hi",
            "stopReason": "stop",
            "usage": {
                "inputTokens": 100,
                "outputTokens": 20,
                "cacheReadTokens": 5,
                "cacheWriteTokens": 2
            },
            "contextWindow": 200_000
        }),
    );
    assert!(deltas.iter().any(|delta| matches!(
        delta,
        ConversationDelta::StateUpdated { patch } if patch.usage.is_some()
    )));
    let snapshot = projection.snapshot();
    assert_eq!(snapshot.usage.cumulative.input_tokens, 100.0);
    assert_eq!(snapshot.usage.cumulative.output_tokens, 20.0);
    assert_eq!(snapshot.usage.cumulative.cache_read_tokens, 5.0);
    assert_eq!(snapshot.usage.cumulative.cache_write_tokens, 2.0);
    let window = snapshot
        .usage
        .context_window
        .as_ref()
        .expect("context window");
    assert_eq!(window.used_tokens, 120.0);
    assert_eq!(window.max_tokens, 200_000.0);
    assert_eq!(window.auto_compact_threshold_tokens, None);
    let header = snapshot
        .rows
        .window
        .iter()
        .find_map(|row| match row {
            ConversationRow::TurnHeader(header) => Some(header),
            _ => None,
        })
        .expect("turn header");
    assert_eq!(header.output_tokens, Some(20));

    // Second round trip: cumulative output adds 10; totalTokens fallback maps
    // context usage to (60 - 10) input window + 10 output = 60 used tokens.
    let _ = project(
        &mut projection,
        &mut seq,
        "model_complete",
        json!({
            "content": "next",
            "stopReason": "tool-calls",
            "usage": { "totalTokens": 60, "outputTokens": 10 }
        }),
    );
    let snapshot = projection.snapshot();
    assert_eq!(snapshot.usage.cumulative.input_tokens, 100.0);
    assert_eq!(snapshot.usage.cumulative.output_tokens, 30.0);
    let window = snapshot
        .usage
        .context_window
        .as_ref()
        .expect("context window");
    assert_eq!(window.used_tokens, 60.0);
    assert_eq!(window.max_tokens, 200_000.0);
    let header = snapshot
        .rows
        .window
        .iter()
        .find_map(|row| match row {
            ConversationRow::TurnHeader(header) => Some(header),
            _ => None,
        })
        .expect("turn header");
    assert_eq!(header.output_tokens, Some(30));

    // Subagent completions never move the main session usage watermark.
    let before = snapshot.usage.clone();
    let deltas = project(
        &mut projection,
        &mut seq,
        "model_complete",
        json!({
            "content": "child",
            "stopReason": "stop",
            "querySource": "subagent",
            "usage": { "inputTokens": 999, "outputTokens": 999 }
        }),
    );
    assert!(deltas.is_empty());
    assert_eq!(projection.snapshot().usage, before);
    assert!(projection.schema_valid_snapshot());
}

#[test]
fn model_complete_without_known_capacity_updates_cumulative_only() {
    let mut projection = ConversationProjection::for_session("session-1", "g1");
    let mut seq = 0;
    let _ = start_turn(&mut projection, &mut seq, "hello");
    let _ = project(
        &mut projection,
        &mut seq,
        "model_complete",
        json!({
            "content": "hi",
            "stopReason": "stop",
            "usage": { "inputTokens": 12, "outputTokens": 4 }
        }),
    );
    let snapshot = projection.snapshot();
    assert_eq!(snapshot.usage.cumulative.input_tokens, 12.0);
    assert_eq!(snapshot.usage.cumulative.output_tokens, 4.0);
    // Upstream keeps nullable contextWindow null when maxTokens is unknown.
    assert!(snapshot.usage.context_window.is_none());
    assert!(projection.schema_valid_snapshot());
}

#[test]
fn permission_escalate_cancels_tool_row_and_allow_or_modify_resumes() {
    let mut projection = ConversationProjection::for_session("session-1", "g1");
    let mut seq = 0;
    let _ = start_turn(&mut projection, &mut seq, "run");
    let _ = project(
        &mut projection,
        &mut seq,
        "tool_call_scheduled",
        json!({
            "toolCallId": "call-1",
            "toolName": "Bash",
            "input": { "command": "rm -rf build" }
        }),
    );
    let _ = project(
        &mut projection,
        &mut seq,
        "permission_requested",
        json!({
            "requestId": "perm-1",
            "toolCallId": "call-1",
            "toolName": "Bash",
            "reason": "Run a shell command",
            "input": { "command": "rm -rf build" }
        }),
    );
    assert_eq!(
        tool_row(&projection, "call-1").status,
        ToolCallStatus::PendingApproval
    );

    // Escalate is fail-closed: it must never project as Running.
    let deltas = project(
        &mut projection,
        &mut seq,
        "permission_resolved",
        json!({
            "requestId": "perm-1",
            "toolCallId": "call-1",
            "decision": "escalate",
            "reason": "needs escalation"
        }),
    );
    assert!(!deltas.is_empty());
    let row = tool_row(&projection, "call-1");
    assert_eq!(row.status, ToolCallStatus::Cancelled);
    assert_eq!(row.approval_interaction_id, None);
    assert!(row.ended_at.is_some());
    assert!(projection.snapshot().pending_interactions.is_empty());

    // Modify/allow decisions still resume the tool row as running.
    let _ = project(
        &mut projection,
        &mut seq,
        "tool_call_scheduled",
        json!({
            "toolCallId": "call-2",
            "toolName": "Write",
            "input": { "file_path": "a.txt" }
        }),
    );
    let _ = project(
        &mut projection,
        &mut seq,
        "permission_requested",
        json!({
            "requestId": "perm-2",
            "toolCallId": "call-2",
            "toolName": "Write",
            "reason": "Write a file",
            "input": { "file_path": "a.txt" }
        }),
    );
    let _ = project(
        &mut projection,
        &mut seq,
        "permission_resolved",
        json!({
            "requestId": "perm-2",
            "toolCallId": "call-2",
            "decision": "modify",
            "modifiedInput": { "file_path": "b.txt" }
        }),
    );
    let row = tool_row(&projection, "call-2");
    assert_eq!(row.status, ToolCallStatus::Running);
    assert_eq!(row.approval_interaction_id, None);
    assert!(projection.schema_valid_snapshot());
}

fn project_on(
    projection: &mut ConversationProjection,
    seq: &mut i64,
    turn_id: Option<&str>,
    event_type: &str,
    payload: Value,
) -> Vec<ConversationDelta> {
    *seq += 1;
    let event = SessionEvent::new(
        format!("evt-{seq}"),
        "session-1",
        turn_id.map(str::to_string),
        event_type,
        5_000 + *seq,
        *seq,
        payload,
    );
    let deltas = projection.project_event(&event);
    for delta in &deltas {
        delta
            .validate()
            .unwrap_or_else(|error| panic!("invalid delta from {event_type}: {error}: {delta:?}"));
    }
    deltas
}

fn highspeed_meta(card_id: &str) -> Value {
    json!({
        "schemaVersion": 1,
        "cardId": card_id,
        "taskId": "task-1",
        "provider": "zai",
        "model": "glm-fast",
        "issuedAt": 0,
        "expiresAt": 1_000,
        "regularTps": 10.0,
        "highspeedTps": 20.0,
        "outputTokens": 12,
        "durationMs": 60.0,
        "savedDurationMs": 5.0,
        "modelDurationMs": 40.0,
        "toolDurationMs": 10.0,
        "otherDurationMs": 10.0
    })
}

#[test]
fn legacy_agent_carrier_events_are_noops_and_product_state_comes_from_canonical_events() {
    let mut projection = ConversationProjection::for_session("session-1", "g1");
    let mut seq = 0;
    let initial = projection.snapshot().clone();
    let mut all_deltas: Vec<ConversationDelta> = Vec::new();

    // Upstream TurnStartedPayload shape: `intent` carries the visible user input metadata.
    let deltas = project(
        &mut projection,
        &mut seq,
        "turn_started",
        json!({
            "input": "top-level input",
            "messageId": "msg-user-1",
            "turnNumber": 1,
            "inputSource": "real_user",
            "executionKind": "agent",
            "intent": {
                "kind": "sendGoalCommand",
                "text": "intent text",
                "sourceCommandId": "cmd-intent",
                "clientId": "client-9",
                "inputOrigin": "mobile",
                "mode": "plan",
                "planEnabled": true,
                "modelSelection": {
                    "providerId": "anthropic",
                    "modelId": "claude-sonnet",
                    "options": { "reasoningLevel": "high" }
                },
                "provenance": {
                    "sourceCommandId": "cmd-root",
                    "queueItemId": "q-1",
                    "clientId": "client-9"
                },
                "conversationQuotes": [{
                    "text": "quoted",
                    "path": "a.rs",
                    "senderName": "Bob",
                    "messageId": "m-1",
                    "comment": "why"
                }],
                "botGroupSource": {
                    "botId": "bot-1",
                    "provider": "feishu",
                    "chatId": "chat-1",
                    "senderId": "u-1",
                    "senderName": "Alice",
                    "messageId": "bm-1"
                },
                "highspeed": highspeed_meta("card-1"),
                "source": {
                    "kind": "session",
                    "sessionId": "src-session",
                    "title": "Source"
                },
                "attachmentRefs": [{
                    "ref": "att-1",
                    "fileName": "spec.md",
                    "mime": "text/markdown",
                    "bytes": 42
                }]
            }
        }),
    );
    all_deltas.extend(deltas);
    let snapshot = projection.snapshot();
    assert_eq!(snapshot.config.mode, "plan");
    assert_eq!(snapshot.config.plan_enabled, Some(true));
    assert_eq!(snapshot.control.phase, SessionPhase::Running);

    let header = snapshot
        .rows
        .window
        .iter()
        .find_map(|row| match row {
            ConversationRow::TurnHeader(header) => Some(header.clone()),
            _ => None,
        })
        .expect("turn header");
    assert_eq!(header.origin, TurnHeaderOrigin::UserInput);
    assert_eq!(header.execution_kind, Some(ExecutionKind::Agent));
    assert_eq!(header.source_command_id.as_deref(), Some("cmd-intent"));

    let users: Vec<_> = snapshot
        .rows
        .window
        .iter()
        .filter_map(|row| match row {
            ConversationRow::UserInput(user) => Some(user.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(users.len(), 1);
    let user = &users[0];
    assert_eq!(user.base.entity_id.as_deref(), Some("msg-user-1"));
    assert_eq!(user.text, "intent text");
    assert_eq!(user.input_kind, Some(UserInputKind::SendGoalCommand));
    assert_eq!(
        user.input_origin,
        Some(witcode_v4::model::InputOrigin::Mobile)
    );
    assert_eq!(user.mode, Some(witcode_v4::model::SubmissionMode::Plan));
    assert_eq!(user.plan_enabled, Some(true));
    let selection = user.model_selection.as_ref().expect("model selection");
    assert_eq!(selection.provider_id, "anthropic");
    assert_eq!(selection.model_id, "claude-sonnet");
    assert_eq!(
        selection
            .options
            .as_ref()
            .and_then(|options| options.reasoning_level.as_deref()),
        Some("high")
    );
    let quotes = user.conversation_quotes.as_ref().expect("quotes");
    assert_eq!(quotes.len(), 1);
    assert_eq!(quotes[0].text, "quoted");
    assert_eq!(quotes[0].sender_name.as_deref(), Some("Bob"));
    assert_eq!(quotes[0].message_id.as_deref(), Some("m-1"));
    assert_eq!(quotes[0].comment.as_deref(), Some("why"));
    let bot = user.bot_group_source.as_ref().expect("bot group source");
    assert_eq!(bot.bot_id, "bot-1");
    assert_eq!(bot.provider, witcode_v4::model::BotGroupProvider::Feishu);
    assert_eq!(bot.chat_id, "chat-1");
    let highspeed = user.highspeed.as_ref().expect("highspeed meta");
    assert_eq!(highspeed.card_id, "card-1");
    assert_eq!(highspeed.regular_tps, Some(10.0));
    let attachments = user.attachments.as_ref().expect("attachments");
    assert_eq!(attachments.len(), 1);
    assert_eq!(attachments[0].reference, "att-1");
    assert_eq!(attachments[0].file_name, "spec.md");
    assert_eq!(attachments[0].mime, "text/markdown");
    assert_eq!(attachments[0].bytes, 42.0);
    assert_eq!(user.source_command_id.as_deref(), Some("cmd-intent"));
    assert_eq!(user.root_source_command_id.as_deref(), Some("cmd-root"));
    assert_eq!(user.client_id.as_deref(), Some("client-9"));
    assert_eq!(
        user.source,
        Some(witcode_v4::model::ConversationInputSource::Session {
            session_id: "src-session".to_string(),
            title: Some("Source".to_string()),
        })
    );
    assert_eq!(snapshot.control.active_works.len(), 1);
    assert_eq!(
        snapshot.control.active_works[0]
            .source_command_id
            .as_deref(),
        Some("cmd-intent")
    );
    assert_eq!(
        snapshot.control.active_works[0].client_id.as_deref(),
        Some("client-9")
    );

    let revision_after_turn = snapshot.revision;
    let row_count_after_turn = snapshot.rows.window.len();
    let seq_before_noops = seq;

    // Legacy / telemetry / raw agent events ignored by upstream V4 reduce: no deltas,
    // no revision bump, no row churn, and never recorded as unhandled.
    let noop_events: Vec<(&str, Value)> = vec![
        (
            "user_message",
            json!({ "content": "intent text", "attachments": [{ "type": "file" }] }),
        ),
        (
            "assistant_message",
            json!({
                "content": "reply",
                "toolCalls": [{ "id": "t1", "name": "Read", "input": { "file_path": "a.rs" } }]
            }),
        ),
        (
            "model_request",
            json!({
                "messages": [{ "role": "user", "content": "intent text" }],
                "providerId": "anthropic",
                "modelId": "claude-sonnet",
                "temperature": 0.2,
                "maxTokens": 1024
            }),
        ),
        (
            "model_error",
            json!({ "error": { "type": "provider_error", "message": "boom" }, "retryable": true }),
        ),
        (
            "tool_batch_complete",
            json!({ "toolCallIds": ["t1"], "successCount": 1, "errorCount": 0 }),
        ),
        ("system_message", json!({ "content": "system note" })),
        (
            "microcompact_boundary",
            json!({ "boundaryId": "mc-1", "status": "completed" }),
        ),
        ("turn_input_received", json!({ "input": "intent text" })),
        ("session_compacted", json!({ "summary": "s" })),
        ("session_ended", json!({ "reason": "done" })),
        (
            "model_anomaly_warning",
            json!({ "category": "repetition_loop" }),
        ),
        ("network_request_status", json!({ "status": "ok" })),
        ("interrupt", json!({})),
        ("cancel", Value::Null),
        ("resume", json!({ "sessionId": "session-1" })),
        ("error", json!({ "message": "legacy error" })),
        ("model_request", Value::Null),
        ("user_message", json!({ "content": 123 })),
    ];
    for (event_type, payload) in noop_events {
        let deltas = project(&mut projection, &mut seq, event_type, payload);
        assert!(
            deltas.is_empty(),
            "{event_type} must be an explicit no-op in V4"
        );
        assert_eq!(
            projection.snapshot().revision,
            revision_after_turn,
            "{event_type} must not bump revision"
        );
        assert_eq!(
            projection.snapshot().rows.window.len(),
            row_count_after_turn,
            "{event_type} must not create rows"
        );
        assert_eq!(projection.snapshot().seq, seq);
        assert!(
            projection.unhandled_event_types.is_empty(),
            "unexpected unhandled: {:?}",
            projection.unhandled_event_types
        );
    }
    assert_eq!(seq, seq_before_noops + 18);

    // Assistant content still comes from model_streaming (+ model_complete closing),
    // never from assistant_message.
    let start = project(
        &mut projection,
        &mut seq,
        "model_streaming",
        json!({
            "kind": "text_start",
            "assistantMessageId": "am-1",
            "partId": "part-1"
        }),
    );
    all_deltas.extend(start);
    let delta = project(
        &mut projection,
        &mut seq,
        "model_streaming",
        json!({
            "kind": "text_delta",
            "delta": "Hello ",
            "assistantMessageId": "am-1",
            "partId": "part-1"
        }),
    );
    all_deltas.extend(delta);
    // text_delta without explicit start auto-opens before this? Current row exists.
    let delta = project(
        &mut projection,
        &mut seq,
        "model_streaming",
        json!({
            "kind": "text_delta",
            "delta": "world",
            "assistantMessageId": "am-1",
            "partId": "part-1"
        }),
    );
    all_deltas.extend(delta);
    let end = project(
        &mut projection,
        &mut seq,
        "model_streaming",
        json!({ "kind": "text_end", "assistantMessageId": "am-1", "partId": "part-1" }),
    );
    all_deltas.extend(end);
    let complete = project(
        &mut projection,
        &mut seq,
        "model_complete",
        json!({
            "content": "Hello world",
            "stopReason": "end_turn",
            "usage": { "inputTokens": 10, "outputTokens": 3 }
        }),
    );
    all_deltas.extend(complete);
    // assistant_message remains a no-op even after model_complete.
    let assistant_msg = project(
        &mut projection,
        &mut seq,
        "assistant_message",
        json!({ "content": "Hello world" }),
    );
    assert!(assistant_msg.is_empty());

    // A second streaming segment (auto-open from text_delta) uses its own assistant identity.
    let auto_open = project(
        &mut projection,
        &mut seq,
        "model_streaming",
        json!({
            "kind": "text_delta",
            "delta": "Auto opened",
            "assistantMessageId": "am-2",
            "partId": "part-2"
        }),
    );
    all_deltas.extend(auto_open);
    let end2 = project(
        &mut projection,
        &mut seq,
        "model_streaming",
        json!({ "kind": "text_end", "assistantMessageId": "am-2" }),
    );
    all_deltas.extend(end2);
    let tool_batch = project(
        &mut projection,
        &mut seq,
        "tool_batch_complete",
        json!({ "toolCallIds": [], "successCount": 0, "errorCount": 0 }),
    );
    assert!(tool_batch.is_empty());
    let turn_done = project(
        &mut projection,
        &mut seq,
        "turn_complete",
        json!({
            "resultType": "success",
            "duration": 100.0,
            "historyRoundCount": 2,
            "usage": { "outputTokens": 3 }
        }),
    );
    all_deltas.extend(turn_done);

    let snapshot = projection.snapshot();
    assert_eq!(snapshot.control.phase, SessionPhase::CompletedSuccess);
    assert_eq!(
        projection.last_outcome(),
        Some(SessionLastOutcome::Completed)
    );
    let texts: Vec<_> = snapshot
        .rows
        .window
        .iter()
        .filter_map(|row| match row {
            ConversationRow::AssistantText(row) => Some(row.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(texts.len(), 2);
    assert_eq!(texts[0].text, "Hello world");
    assert_eq!(
        texts[0].state,
        witcode_v4::rows::AssistantTextState::Complete
    );
    assert_eq!(texts[0].assistant_response_id.as_deref(), Some("am-1"));
    assert_eq!(texts[0].base.entity_id.as_deref(), Some("am-1"));
    assert_eq!(texts[1].text, "Auto opened");
    assert_eq!(
        texts[1].state,
        witcode_v4::rows::AssistantTextState::Complete
    );
    assert_eq!(texts[1].assistant_response_id.as_deref(), Some("am-2"));
    assert_eq!(texts[1].base.entity_id.as_deref(), Some("am-2"));
    let users_after: Vec<_> = snapshot
        .rows
        .window
        .iter()
        .filter(|row| matches!(row, ConversationRow::UserInput(_)))
        .collect();
    assert_eq!(
        users_after.len(),
        1,
        "user_message must not duplicate user rows"
    );
    assert!(snapshot.validate().is_ok());
    assert!(projection.unhandled_event_types.is_empty());

    // Snapshot/delta replay equivalence (rows, control, config, usage, revision).
    let mut replayed = apply_conversation_deltas(initial, &all_deltas);
    replayed.seq = snapshot.seq;
    assert_eq!(replayed.rows.window, snapshot.rows.window);
    assert_eq!(replayed.control, snapshot.control);
    assert_eq!(replayed.config, snapshot.config);
    assert_eq!(replayed.usage, snapshot.usage);
    assert_eq!(replayed.revision, snapshot.revision);
}

#[test]
fn turn_started_intent_origins_visibility_and_malformed_payload_fallbacks() {
    let cases = [
        (
            Some("background_task"),
            UserInputOrigin::BackgroundResult,
            TurnHeaderOrigin::BackgroundResult,
        ),
        (
            Some("goal-continuation"),
            UserInputOrigin::GoalContinuation,
            TurnHeaderOrigin::GoalContinuation,
        ),
        (
            Some("subagent"),
            UserInputOrigin::Mailbox,
            TurnHeaderOrigin::UserInput,
        ),
        (
            Some("subagent_message"),
            UserInputOrigin::Mailbox,
            TurnHeaderOrigin::UserInput,
        ),
        (
            Some("fork"),
            UserInputOrigin::Synthetic,
            TurnHeaderOrigin::UserInput,
        ),
        (
            Some("plugin_reference"),
            UserInputOrigin::Synthetic,
            TurnHeaderOrigin::UserInput,
        ),
        (
            Some("rewind"),
            UserInputOrigin::Synthetic,
            TurnHeaderOrigin::EditRerun,
        ),
        (
            Some("todo_reminder"),
            UserInputOrigin::Synthetic,
            TurnHeaderOrigin::UserInput,
        ),
        (
            Some("workflow_launch"),
            UserInputOrigin::WorkflowLaunch,
            TurnHeaderOrigin::WorkflowLaunch,
        ),
        (
            Some("real_user"),
            UserInputOrigin::RealUser,
            TurnHeaderOrigin::UserInput,
        ),
        (None, UserInputOrigin::RealUser, TurnHeaderOrigin::UserInput),
    ];
    for (index, (source, expected_origin, expected_header)) in cases.into_iter().enumerate() {
        let mut projection = ConversationProjection::for_session("session-1", "g1");
        let mut seq = 0;
        let turn_id = format!("turn-origin-{index}");
        let mut payload = json!({ "input": "hi", "turnNumber": 1 });
        if let Some(source) = source {
            payload["inputSource"] = json!(source);
        }
        let deltas = project_on(
            &mut projection,
            &mut seq,
            Some(&turn_id),
            "turn_started",
            payload,
        );
        assert!(!deltas.is_empty());
        let snapshot = projection.snapshot();
        let header = snapshot
            .rows
            .window
            .iter()
            .find_map(|row| match row {
                ConversationRow::TurnHeader(header) => Some(header.clone()),
                _ => None,
            })
            .expect("header");
        assert_eq!(header.origin, expected_header, "source={source:?}");
        let user = snapshot
            .rows
            .window
            .iter()
            .find_map(|row| match row {
                ConversationRow::UserInput(user) => Some(user.clone()),
                _ => None,
            })
            .expect("user row");
        assert_eq!(user.origin, expected_origin, "source={source:?}");
        assert_eq!(
            user.base.entity_id,
            Some(format!("legacy:user:session-1:{turn_id}:evt-{seq}"))
        );
    }

    // model-only visibility suppresses the visible user row for both spellings.
    for visibility in ["model-only", "modelOnly"] {
        let mut projection = ConversationProjection::for_session("session-1", "g1");
        let mut seq = 0;
        let _ = project_on(
            &mut projection,
            &mut seq,
            Some("turn-model-only"),
            "turn_started",
            json!({ "input": "hidden", "inputVisibility": visibility }),
        );
        let snapshot = projection.snapshot();
        assert_eq!(snapshot.control.phase, SessionPhase::Running);
        assert_eq!(
            snapshot
                .rows
                .window
                .iter()
                .filter(|row| matches!(row, ConversationRow::UserInput(_)))
                .count(),
            0,
            "visibility={visibility}"
        );
        assert_eq!(
            snapshot
                .rows
                .window
                .iter()
                .filter(|row| matches!(row, ConversationRow::TurnHeader(_)))
                .count(),
            1
        );
    }

    // controlOnly turns do not advance session control (upstream only advances for agent).
    let mut control_only = ConversationProjection::for_session("session-1", "g1");
    let mut seq = 0;
    let _ = project_on(
        &mut control_only,
        &mut seq,
        Some("turn-control"),
        "turn_started",
        json!({
            "input": "query",
            "executionKind": "controlOnly",
            "inputVisibility": "user-visible"
        }),
    );
    assert_eq!(control_only.snapshot().control.phase, SessionPhase::Draft);
    assert!(control_only.snapshot().control.active_works.is_empty());
    let _ = project_on(
        &mut control_only,
        &mut seq,
        Some("turn-control"),
        "turn_complete",
        json!({ "resultType": "success", "duration": 0.0 }),
    );
    let snapshot = control_only.snapshot();
    assert_eq!(snapshot.control.phase, SessionPhase::CompletedSuccess);
    assert!(snapshot.control.session_ended);
    assert!(snapshot.control.active_works.is_empty());
    let header = snapshot
        .rows
        .window
        .iter()
        .find_map(|row| match row {
            ConversationRow::TurnHeader(header) => Some(header.clone()),
            _ => None,
        })
        .expect("control-only header");
    assert_eq!(header.execution_kind, Some(ExecutionKind::ControlOnly));
    assert_eq!(header.state, TurnHeaderState::CompletedSuccess);
    assert!(header.active_ms.is_none());

    // inputId fallback / precedence and agent-style attachments with fallback ref.
    let mut projection = ConversationProjection::for_session("session-1", "g1");
    let mut seq = 0;
    let _ = project_on(
        &mut projection,
        &mut seq,
        Some("turn-fallback"),
        "turn_started",
        json!({
            "input": "hello",
            "inputId": "input-77",
            "sourceCommandId": "top-cmd",
            "intent": {
                "sourceCommandId": "intent-cmd",
                "provenance": { "sourceCommandId": "root-intent" }
            },
            "attachments": [
                { "type": "file", "filename": "notes.txt", "mimeType": "text/plain", "sizeBytes": 7, "content": "1234567" },
                { "type": "image", "content": "ab", "sourceKind": "clipboard-text", "messageCount": 3 }
            ]
        }),
    );
    let snapshot = projection.snapshot();
    let user = snapshot
        .rows
        .window
        .iter()
        .find_map(|row| match row {
            ConversationRow::UserInput(user) => Some(user.clone()),
            _ => None,
        })
        .expect("user row");
    assert_eq!(user.source_command_id.as_deref(), Some("intent-cmd"));
    assert_eq!(user.root_source_command_id.as_deref(), Some("root-intent"));
    let attachments = user.attachments.as_ref().expect("attachments");
    assert_eq!(attachments.len(), 2);
    assert_eq!(attachments[0].file_name, "notes.txt");
    assert_eq!(attachments[0].mime, "text/plain");
    assert_eq!(attachments[0].bytes, 7.0);
    assert!(attachments[0].reference.starts_with("turn-attachment/"));
    assert!(attachments[0].reference.ends_with("/0"));
    assert_eq!(attachments[1].file_name, "attachment-image");
    assert_eq!(attachments[1].mime, "image/*");
    assert_eq!(attachments[1].bytes, 2.0);
    assert_eq!(
        attachments[1].source_kind,
        Some(witcode_v4::model::AttachmentSourceKind::ClipboardText)
    );
    assert_eq!(attachments[1].message_count, Some(3));
    assert!(attachments[1].reference.ends_with("/1"));

    let mut only_input_id = ConversationProjection::for_session("session-1", "g1");
    let mut seq = 0;
    let _ = project_on(
        &mut only_input_id,
        &mut seq,
        Some("turn-input-id"),
        "turn_started",
        json!({ "input": "x", "inputId": "input-99" }),
    );
    let snapshot = only_input_id.snapshot();
    let user = snapshot
        .rows
        .window
        .iter()
        .find_map(|row| match row {
            ConversationRow::UserInput(user) => Some(user.clone()),
            _ => None,
        })
        .expect("user row");
    assert_eq!(user.source_command_id.as_deref(), Some("input-99"));
    assert_eq!(user.root_source_command_id.as_deref(), Some("input-99"));

    // Malformed intent fields are dropped fail-safe; top-level input remains visible.
    let mut malformed = ConversationProjection::for_session("session-1", "g1");
    let mut seq = 0;
    let _ = project_on(
        &mut malformed,
        &mut seq,
        Some("turn-malformed"),
        "turn_started",
        json!({
            "input": "plain",
            "inputVisibility": 123,
            "intent": {
                "mode": "nonsense",
                "planEnabled": "yes",
                "modelSelection": { "providerId": "", "modelId": "" },
                "conversationQuotes": "not-an-array",
                "botGroupSource": { "botId": "missing-others" },
                "highspeed": { "schemaVersion": 2, "cardId": "bad" },
                "source": { "kind": "unknown-kind" },
                "attachmentRefs": "nope"
            }
        }),
    );
    let snapshot = malformed.snapshot();
    assert!(snapshot.validate().is_ok());
    let user = snapshot
        .rows
        .window
        .iter()
        .find_map(|row| match row {
            ConversationRow::UserInput(user) => Some(user.clone()),
            _ => None,
        })
        .expect("user row");
    assert_eq!(user.text, "plain");
    assert!(user.model_selection.is_none());
    assert!(user.mode.is_none());
    assert!(user.plan_enabled.is_none());
    assert!(user.conversation_quotes.is_none());
    assert!(user.bot_group_source.is_none());
    assert!(user.highspeed.is_none());
    assert!(user.source.is_none());
    assert!(user.attachments.is_none());
    assert!(malformed.unhandled_event_types.is_empty());
}

#[test]
fn model_selected_feedback_highspeed_fallback_and_turn_markers() {
    let mut projection = ConversationProjection::for_session("session-1", "g1");
    let mut seq = 0;

    // Initial selection: provider/model/config + contextWindow.
    let deltas = project(
        &mut projection,
        &mut seq,
        "model_selected",
        json!({
            "modelSelection": {
                "providerId": "anthropic",
                "modelId": "claude-sonnet",
                "options": { "reasoningLevel": "high" }
            },
            "effectiveReasoningLevel": "high",
            "supportedThoughtLevels": ["low", "high"],
            "contextWindow": 200_000
        }),
    );
    assert!(!deltas.is_empty());
    let snapshot = projection.snapshot();
    assert_eq!(snapshot.config.provider, "anthropic");
    assert_eq!(snapshot.config.model, "claude-sonnet");
    assert_eq!(snapshot.config.thought, "high");
    assert_eq!(snapshot.config.thought_levels, vec!["low", "high"]);
    assert_eq!(
        snapshot
            .config
            .model_selection
            .as_ref()
            .map(|selection| selection.model_id.as_str()),
        Some("claude-sonnet")
    );
    let context = snapshot
        .usage
        .context_window
        .as_ref()
        .expect("context window");
    assert_eq!(context.used_tokens, 0.0);
    assert_eq!(context.max_tokens, 200_000.0);
    assert!(snapshot.model_transition.is_none());

    // Registry fallback records modelTransition and updates context window in place.
    let _ = project(
        &mut projection,
        &mut seq,
        "model_selected",
        json!({
            "modelSelection": { "providerId": "openai", "modelId": "gpt-5" },
            "effectiveReasoningLevel": "medium",
            "supportedThoughtLevels": ["low", "medium", "high"],
            "contextWindow": 120_000,
            "origin": "registryFallback",
            "previousModelSelection": { "providerId": "anthropic", "modelId": "claude-sonnet" }
        }),
    );
    let snapshot = projection.snapshot();
    assert_eq!(snapshot.config.provider, "openai");
    assert_eq!(snapshot.config.model, "gpt-5");
    assert_eq!(snapshot.config.thought, "medium");
    let transition = snapshot
        .model_transition
        .as_ref()
        .expect("model transition");
    assert_eq!(transition.event_id, format!("evt-{seq}"));
    assert_eq!(transition.from.provider, "anthropic");
    assert_eq!(transition.from.model, "claude-sonnet");
    assert_eq!(transition.to.provider, "openai");
    assert_eq!(transition.to.model, "gpt-5");
    assert_eq!(
        snapshot
            .usage
            .context_window
            .as_ref()
            .map(|window| window.max_tokens),
        Some(120_000.0)
    );

    // Silent initial turn: no modelChange marker on the first turn.
    let _ = project(
        &mut projection,
        &mut seq,
        "turn_started",
        json!({
            "input": "fast request",
            "messageId": "msg-hs",
            "inputSource": "real_user",
            "intent": {
                "kind": "sendText",
                "text": "fast request",
                "sourceCommandId": "input-hs",
                "mode": "build",
                "planEnabled": false,
                "highspeed": highspeed_meta("card-hs")
            }
        }),
    );
    let snapshot = projection.snapshot();
    assert_eq!(
        snapshot
            .rows
            .window
            .iter()
            .filter(|row| matches!(row, ConversationRow::TimelineMarker(_)))
            .count(),
        0,
        "silent initial turn must not emit a modelChange marker"
    );

    // Assistant feedback addresses the last text row of the assistant entity.
    let _ = project(
        &mut projection,
        &mut seq,
        "model_streaming",
        json!({ "kind": "text_start", "assistantMessageId": "am-1" }),
    );
    let _ = project(
        &mut projection,
        &mut seq,
        "model_streaming",
        json!({ "kind": "text_delta", "delta": "answer", "assistantMessageId": "am-1" }),
    );
    let _ = project(
        &mut projection,
        &mut seq,
        "model_streaming",
        json!({ "kind": "text_end", "assistantMessageId": "am-1" }),
    );
    let _ = project(
        &mut projection,
        &mut seq,
        "assistant_feedback_updated",
        json!({ "entityId": "am-1", "feedback": "like" }),
    );
    let feedback_row = projection
        .snapshot()
        .rows
        .window
        .iter()
        .rev()
        .find_map(|row| match row {
            ConversationRow::AssistantText(text) if text.base.row_id > 0 => Some(text.clone()),
            _ => None,
        })
        .expect("assistant row");
    assert_eq!(feedback_row.feedback, Some(Feedback::Like));
    let duplicate = project(
        &mut projection,
        &mut seq,
        "assistant_feedback_updated",
        json!({ "entityId": "am-1", "feedback": "like" }),
    );
    assert!(duplicate.is_empty());
    let _ = project(
        &mut projection,
        &mut seq,
        "assistant_feedback_updated",
        json!({ "entityId": "am-1", "feedback": null }),
    );
    let row = projection
        .snapshot()
        .rows
        .window
        .iter()
        .rev()
        .find_map(|row| match row {
            ConversationRow::AssistantText(text)
                if text.base.entity_id.as_deref() == Some("am-1") =>
            {
                Some(text.clone())
            }
            _ => None,
        })
        .expect("assistant row");
    assert_eq!(row.feedback, None);
    let bogus = project(
        &mut projection,
        &mut seq,
        "assistant_feedback_updated",
        json!({ "entityId": "am-1", "feedback": "love" }),
    );
    assert!(bogus.is_empty());

    // Execution model fallback interrupts in-flight text and annotates the highspeed row.
    let _ = project(
        &mut projection,
        &mut seq,
        "model_streaming",
        json!({ "kind": "text_start", "assistantMessageId": "am-2" }),
    );
    let _ = project(
        &mut projection,
        &mut seq,
        "model_streaming",
        json!({ "kind": "text_delta", "delta": "partial", "assistantMessageId": "am-2" }),
    );
    let _ = project(
        &mut projection,
        &mut seq,
        "turn_execution_model_fallback",
        json!({
            "inputId": "input-hs",
            "reason": "highspeed_card_expired",
            "fromModelSelection": { "providerId": "zai", "modelId": "glm-fast" },
            "toModelSelection": { "providerId": "openai", "modelId": "gpt-5" }
        }),
    );
    let fallback_ts = 5_000 + seq;
    let snapshot = projection.snapshot();
    let interrupted = snapshot
        .rows
        .window
        .iter()
        .find_map(|row| match row {
            ConversationRow::AssistantText(text)
                if text.base.entity_id.as_deref() == Some("am-2") =>
            {
                Some(text.clone())
            }
            _ => None,
        })
        .expect("interrupted assistant row");
    assert_eq!(
        interrupted.state,
        witcode_v4::rows::AssistantTextState::Interrupted
    );
    let user = snapshot
        .rows
        .window
        .iter()
        .find_map(|row| match row {
            ConversationRow::UserInput(user) => Some(user.clone()),
            _ => None,
        })
        .expect("user row");
    let highspeed = user.highspeed.as_ref().expect("highspeed meta");
    assert_eq!(highspeed.fallback_at, Some(fallback_ts));
    assert_eq!(
        highspeed.fallback_reason,
        Some(witcode_v4::model::SelectionFallbackReason::HighspeedCardExpired)
    );

    // Transcript metadata update is additive: it keeps the live fallback annotation.
    let mut metrics = highspeed_meta("card-hs");
    metrics["regularTps"] = json!(15.0);
    metrics["highspeedTps"] = json!(30.0);
    metrics["savedDurationMs"] = json!(7.0);
    let _ = project(
        &mut projection,
        &mut seq,
        "highspeed_metrics_updated",
        json!({ "entityId": "msg-hs", "highspeed": metrics }),
    );
    let user = projection
        .snapshot()
        .rows
        .window
        .iter()
        .find_map(|row| match row {
            ConversationRow::UserInput(user) => Some(user.clone()),
            _ => None,
        })
        .expect("user row");
    let highspeed = user.highspeed.as_ref().expect("highspeed meta");
    assert_eq!(highspeed.regular_tps, Some(15.0));
    assert_eq!(highspeed.highspeed_tps, Some(30.0));
    assert_eq!(highspeed.saved_duration_ms, Some(7.0));
    assert_eq!(highspeed.fallback_at, Some(fallback_ts));
    assert_eq!(
        highspeed.fallback_reason,
        Some(witcode_v4::model::SelectionFallbackReason::HighspeedCardExpired)
    );

    // Explicit ∅→X previousModelSelection yields the model-initial marker on the next turn.
    let _ = project(
        &mut projection,
        &mut seq,
        "model_selected",
        json!({
            "modelSelection": { "providerId": "google", "modelId": "gemini" },
            "previousModelSelection": null
        }),
    );
    let _ = project_on(
        &mut projection,
        &mut seq,
        Some("turn-2"),
        "turn_started",
        json!({ "input": "second", "inputSource": "real_user" }),
    );
    let initial_marker = projection
        .snapshot()
        .rows
        .window
        .iter()
        .find_map(|row| match row {
            ConversationRow::TimelineMarker(marker)
                if marker.base.entity_id.as_deref()
                    == Some("model-initial:turn-2:google/gemini") =>
            {
                Some(marker.clone())
            }
            _ => None,
        })
        .expect("model-initial marker");
    assert_eq!(initial_marker.lane, Some(TimelineMarkerLane::LightBoundary));
    match &initial_marker.marker {
        TimelineMarkerPayload::ModelChange {
            from_provider,
            from_model,
            to_provider,
            to_model,
            to_thought,
        } => {
            assert_eq!(from_provider, &None);
            assert_eq!(from_model, &None);
            assert_eq!(to_provider, "google");
            assert_eq!(to_model, "gemini");
            assert_eq!(to_thought, "");
        }
        other => panic!("unexpected marker: {other:?}"),
    }

    // Known baseline change yields the model-change marker with from/to identities.
    let _ = project(
        &mut projection,
        &mut seq,
        "model_selected",
        json!({
            "modelSelection": { "providerId": "meta", "modelId": "llama" },
            "origin": "registryFallback",
            "previousModelSelection": { "providerId": "google", "modelId": "gemini" }
        }),
    );
    let transition = projection
        .snapshot()
        .model_transition
        .clone()
        .expect("fallback transition");
    assert_eq!(transition.from.provider, "google");
    assert_eq!(transition.from.model, "gemini");
    assert_eq!(transition.to.provider, "meta");
    assert_eq!(transition.to.model, "llama");
    let _ = project_on(
        &mut projection,
        &mut seq,
        Some("turn-3"),
        "turn_started",
        json!({ "input": "third", "inputSource": "real_user" }),
    );
    let change_marker = projection
        .snapshot()
        .rows
        .window
        .iter()
        .find_map(|row| match row {
            ConversationRow::TimelineMarker(marker)
                if marker.base.entity_id.as_deref()
                    == Some("model-change:turn-3:google/gemini->meta/llama") =>
            {
                Some(marker.clone())
            }
            _ => None,
        })
        .expect("model-change marker");
    match &change_marker.marker {
        TimelineMarkerPayload::ModelChange {
            from_provider,
            from_model,
            to_provider,
            to_model,
            ..
        } => {
            assert_eq!(from_provider.as_deref(), Some("google"));
            assert_eq!(from_model.as_deref(), Some("gemini"));
            assert_eq!(to_provider, "meta");
            assert_eq!(to_model, "llama");
        }
        other => panic!("unexpected marker: {other:?}"),
    }

    // Repeated identical selection + malformed payloads are no-ops.
    let repeated = project(
        &mut projection,
        &mut seq,
        "model_selected",
        json!({ "modelSelection": { "providerId": "meta", "modelId": "llama" } }),
    );
    assert!(repeated.is_empty());
    let malformed = project(
        &mut projection,
        &mut seq,
        "model_selected",
        json!({ "modelSelection": { "providerId": "", "modelId": "" } }),
    );
    assert!(malformed.is_empty());
    assert!(projection.schema_valid_snapshot());
}

#[test]
fn tool_progress_stream_recovery_network_status_and_retry_cleanup() {
    let mut projection = ConversationProjection::for_session("session-1", "g1");
    let mut seq = 0;
    let _ = start_turn(&mut projection, &mut seq, "run");

    // Generic (non-Bash) tool progress: fraction/total/message on a running row.
    let _ = project(
        &mut projection,
        &mut seq,
        "tool_call_scheduled",
        json!({
            "toolCallId": "call-1",
            "toolName": "mcp__demo__search",
            "input": { "q": "x" }
        }),
    );
    let _ = project(
        &mut projection,
        &mut seq,
        "tool_call_started",
        json!({ "toolCallId": "call-1", "toolName": "mcp__demo__search" }),
    );
    let _ = project(
        &mut projection,
        &mut seq,
        "tool_call_progress",
        json!({
            "toolCallId": "call-1",
            "progress": 50,
            "total": 100,
            "message": "  half way  "
        }),
    );
    let progress_ts = 5_000 + seq;
    let row = tool_row(&projection, "call-1");
    let progress = row.progress.as_ref().expect("tool progress");
    assert_eq!(progress.fraction, Some(0.5));
    assert_eq!(progress.total, Some(100.0));
    assert_eq!(progress.message.as_deref(), Some("half way"));
    assert_eq!(progress.updated_at, progress_ts);
    assert_eq!(row.status, ToolCallStatus::Running);
    let blank = project(
        &mut projection,
        &mut seq,
        "tool_call_progress",
        json!({ "toolCallId": "call-1", "message": "   " }),
    );
    assert!(blank.is_empty());
    // Progress after terminal state is ignored.
    let _ = project(
        &mut projection,
        &mut seq,
        "tool_call_result",
        json!({
            "toolCallId": "call-1",
            "result": { "success": true, "content": "ok" }
        }),
    );
    let row = tool_row(&projection, "call-1");
    assert_eq!(row.status, ToolCallStatus::Success);
    assert!(row.progress.is_none());
    assert!(row.output_preview.is_none());
    let late = project(
        &mut projection,
        &mut seq,
        "tool_call_progress",
        json!({ "toolCallId": "call-1", "progress": 10, "total": 10, "message": "late" }),
    );
    assert!(late.is_empty());

    // Bash progress carries an ExecutionOutputPreview instead of a percentage.
    let _ = project(
        &mut projection,
        &mut seq,
        "tool_call_scheduled",
        json!({ "toolCallId": "call-2", "toolName": "Bash", "input": { "command": "ls" } }),
    );
    let _ = project(
        &mut projection,
        &mut seq,
        "tool_call_started",
        json!({ "toolCallId": "call-2", "toolName": "Bash" }),
    );
    let _ = project(
        &mut projection,
        &mut seq,
        "tool_call_progress",
        json!({
            "toolCallId": "call-2",
            "outputPreview": {
                "text": "line",
                "fullText": "line\nmore\n",
                "totalLines": 2,
                "totalBytes": 10,
                "linesEstimated": false
            }
        }),
    );
    let row = tool_row(&projection, "call-2");
    assert_eq!(
        row.output_preview,
        Some(ExecutionOutputPreview {
            text: "line".to_string(),
            full_text: "line\nmore\n".to_string(),
            total_lines: 2,
            total_bytes: 10,
            lines_estimated: false,
        })
    );
    let invalid_preview = project(
        &mut projection,
        &mut seq,
        "tool_call_progress",
        json!({ "toolCallId": "call-2", "outputPreview": { "text": "only" } }),
    );
    assert!(invalid_preview.is_empty());

    // ModelNetworkStatus retry lifecycle.
    let _ = project(
        &mut projection,
        &mut seq,
        "model_network_status",
        json!({
            "type": "model_retry_scheduled",
            "attempt": 2,
            "maxAttempts": 4,
            "delayMs": 1_500,
            "reason": "rate_limited"
        }),
    );
    let retry_ts = 5_000 + seq;
    let retry = projection
        .snapshot()
        .control
        .api_retry
        .clone()
        .expect("api retry");
    assert_eq!(retry.attempt, 2.0);
    assert_eq!(retry.max_attempts, 4.0);
    assert_eq!(retry.next_retry_at, retry_ts + 1_500);
    assert_eq!(retry.reason_code, "fault.provider.rateLimited");
    // Re-emitting the same retry schedule refreshes only nextRetryAt (event timestamp).
    let _ = project(
        &mut projection,
        &mut seq,
        "model_network_status",
        json!({
            "type": "model_retry_scheduled",
            "attempt": 2,
            "maxAttempts": 4,
            "delayMs": 1_500,
            "reason": "rate_limited"
        }),
    );
    let duplicate = project(
        &mut projection,
        &mut seq,
        "model_network_status",
        json!({
            "type": "model_retry_scheduled",
            "attempt": 2,
            "maxAttempts": 4,
            "delayMs": 1_500,
            "reason": "rate_limited"
        }),
    );
    let refreshed_ts = 5_000 + seq;
    assert_eq!(duplicate.len(), 1);
    let retry = projection
        .snapshot()
        .control
        .api_retry
        .clone()
        .expect("api retry");
    assert_eq!(retry.attempt, 2.0);
    assert_eq!(retry.max_attempts, 4.0);
    assert_eq!(retry.reason_code, "fault.provider.rateLimited");
    assert_eq!(retry.next_retry_at, refreshed_ts + 1_500);

    let _ = project(
        &mut projection,
        &mut seq,
        "model_network_status",
        json!({
            "type": "model_retry_scheduled",
            "attempt": 1,
            "reason": "unknown_reason",
            "errorCode": "request_verification_config_network"
        }),
    );
    let retry = projection
        .snapshot()
        .control
        .api_retry
        .clone()
        .expect("api retry");
    assert_eq!(retry.attempt, 1.0);
    assert_eq!(retry.max_attempts, 2.0);
    assert_eq!(retry.reason_code, "request_verification_config_network");

    let _ = project(
        &mut projection,
        &mut seq,
        "model_network_status",
        json!({ "type": "model_retry_scheduled" }),
    );
    let retry = projection
        .snapshot()
        .control
        .api_retry
        .clone()
        .expect("api retry");
    assert_eq!(retry.attempt, 1.0);
    assert_eq!(retry.max_attempts, 2.0);
    assert_eq!(retry.reason_code, "fault.provider.requestFailed");

    // Stream recovery events manage apiRetry with retryNumber/maxRetries (+1 total).
    let _ = project(
        &mut projection,
        &mut seq,
        "stream_recovery_started",
        json!({ "retryNumber": 1, "maxRetries": 10, "failureKind": "provider_stream_error" }),
    );
    let retry = projection
        .snapshot()
        .control
        .api_retry
        .clone()
        .expect("api retry");
    assert_eq!(retry.attempt, 1.0);
    assert_eq!(retry.max_attempts, 11.0);
    assert_eq!(retry.reason_code, "fault.network.sseDisconnected");
    let _ = project(
        &mut projection,
        &mut seq,
        "stream_recovery_retry_started",
        json!({ "retryNumber": 2, "maxRetries": 10 }),
    );
    let retry = projection
        .snapshot()
        .control
        .api_retry
        .clone()
        .expect("api retry");
    assert_eq!(retry.attempt, 2.0);
    assert_eq!(retry.max_attempts, 11.0);
    assert_eq!(retry.reason_code, "fault.network.sseDisconnected");
    let _ = project(
        &mut projection,
        &mut seq,
        "model_network_status",
        json!({
            "type": "model_request_started",
            "attempt": 1,
            "streamRecovery": { "retryNumber": 3, "maxRetries": 10 }
        }),
    );
    let retry = projection
        .snapshot()
        .control
        .api_retry
        .clone()
        .expect("api retry");
    assert_eq!(retry.attempt, 3.0);
    assert_eq!(retry.max_attempts, 11.0);
    // Adapter attempt >= 2 without streamRecovery keeps the retry state visible.
    let keep = project(
        &mut projection,
        &mut seq,
        "model_network_status",
        json!({ "type": "model_request_started", "attempt": 2 }),
    );
    assert!(keep.is_empty());
    assert!(projection.snapshot().control.api_retry.is_some());

    // First valid model progress (reasoning delta) clears apiRetry; the reasoning row
    // inherits assistantMessageId as entityId.
    let progress = project(
        &mut projection,
        &mut seq,
        "model_streaming",
        json!({
            "kind": "reasoning_delta",
            "delta": "thinking",
            "assistantMessageId": "am-r"
        }),
    );
    assert!(!progress.is_empty());
    assert!(projection.snapshot().control.api_retry.is_none());
    let reasoning = projection
        .snapshot()
        .rows
        .window
        .iter()
        .find_map(|row| match row {
            ConversationRow::Reasoning(reasoning) => Some(reasoning.clone()),
            _ => None,
        })
        .expect("reasoning row");
    assert_eq!(reasoning.text, "thinking");
    assert_eq!(reasoning.base.entity_id.as_deref(), Some("am-r"));
    assert_eq!(reasoning.assistant_response_id.as_deref(), Some("am-r"));

    // model_request_completed / non-retryable failure clear apiRetry.
    let _ = project(
        &mut projection,
        &mut seq,
        "model_network_status",
        json!({ "type": "model_retry_scheduled", "attempt": 3, "reason": "timeout" }),
    );
    assert_eq!(
        projection
            .snapshot()
            .control
            .api_retry
            .as_ref()
            .map(|retry| retry.reason_code.as_str()),
        Some("fault.network.timeout")
    );
    let _ = project(
        &mut projection,
        &mut seq,
        "model_network_status",
        json!({ "type": "model_request_completed" }),
    );
    assert!(projection.snapshot().control.api_retry.is_none());

    let _ = project(
        &mut projection,
        &mut seq,
        "model_network_status",
        json!({ "type": "model_retry_scheduled", "attempt": 1, "reason": "server_error" }),
    );
    let retryable = project(
        &mut projection,
        &mut seq,
        "model_network_status",
        json!({ "type": "model_request_failed", "retryable": true }),
    );
    assert!(retryable.is_empty());
    assert!(projection.snapshot().control.api_retry.is_some());
    let _ = project(
        &mut projection,
        &mut seq,
        "model_network_status",
        json!({ "type": "model_request_failed", "retryable": false }),
    );
    assert!(projection.snapshot().control.api_retry.is_none());

    // Late events from another turn are isolated by turnId.
    let _ = project(
        &mut projection,
        &mut seq,
        "model_network_status",
        json!({ "type": "model_retry_scheduled", "attempt": 1, "reason": "rate_limited" }),
    );
    let stale = project_on(
        &mut projection,
        &mut seq,
        Some("turn-old"),
        "model_network_status",
        json!({ "type": "model_request_completed" }),
    );
    assert!(stale.is_empty());
    assert!(projection.snapshot().control.api_retry.is_some());

    // stream_recovery_tail_discarded interrupts the tail and cancels only inputStreaming rows.
    let _ = project(
        &mut projection,
        &mut seq,
        "model_streaming",
        json!({ "kind": "text_start", "assistantMessageId": "am-t1" }),
    );
    let _ = project(
        &mut projection,
        &mut seq,
        "model_streaming",
        json!({
            "kind": "text_delta",
            "delta": "partial",
            "assistantMessageId": "am-t1"
        }),
    );
    let _ = project(
        &mut projection,
        &mut seq,
        "model_streaming",
        json!({
            "kind": "tool_input_start",
            "toolCallId": "call-u",
            "toolName": "Write",
            "assistantMessageId": "am-t1"
        }),
    );
    let _ = project(
        &mut projection,
        &mut seq,
        "tool_call_scheduled",
        json!({ "toolCallId": "call-3", "toolName": "Read", "input": {} }),
    );
    let _ = project(
        &mut projection,
        &mut seq,
        "tool_call_started",
        json!({ "toolCallId": "call-3", "toolName": "Read" }),
    );
    let _ = project(
        &mut projection,
        &mut seq,
        "model_network_status",
        json!({ "type": "model_retry_scheduled", "attempt": 1, "reason": "timeout" }),
    );
    let _ = project(
        &mut projection,
        &mut seq,
        "stream_recovery_tail_discarded",
        json!({
            "attemptId": "attempt-1",
            "anchorId": "anchor-1",
            "discardedTextBytes": 7,
            "discardedReasoningBytes": 0,
            "discardedToolCallIds": ["call-u"]
        }),
    );
    let discard_ts = 5_000 + seq;
    let snapshot = projection.snapshot();
    let text = snapshot
        .rows
        .window
        .iter()
        .find_map(|row| match row {
            ConversationRow::AssistantText(text)
                if text.base.entity_id.as_deref() == Some("am-t1") =>
            {
                Some(text.clone())
            }
            _ => None,
        })
        .expect("tail text row");
    assert_eq!(
        text.state,
        witcode_v4::rows::AssistantTextState::Interrupted
    );
    let reasoning = snapshot
        .rows
        .window
        .iter()
        .find_map(|row| match row {
            ConversationRow::Reasoning(reasoning) => Some(reasoning.clone()),
            _ => None,
        })
        .expect("reasoning row");
    assert_eq!(
        reasoning.state,
        witcode_v4::rows::ReasoningState::Interrupted
    );
    let cancelled = tool_row(&projection, "call-u");
    assert_eq!(cancelled.status, ToolCallStatus::Cancelled);
    assert_eq!(cancelled.ended_at, Some(discard_ts));
    assert_eq!(
        tool_row(&projection, "call-3").status,
        ToolCallStatus::Running
    );
    assert!(projection.snapshot().control.api_retry.is_some());

    // turn_execution_model_fallback closes the abandoned attempt's streaming rows even
    // when there is no highspeed user row to annotate.
    let _ = project(
        &mut projection,
        &mut seq,
        "model_streaming",
        json!({ "kind": "text_start", "assistantMessageId": "am-t2" }),
    );
    let _ = project(
        &mut projection,
        &mut seq,
        "model_streaming",
        json!({
            "kind": "text_delta",
            "delta": "tail2",
            "assistantMessageId": "am-t2"
        }),
    );
    let _ = project(
        &mut projection,
        &mut seq,
        "model_streaming",
        json!({
            "kind": "tool_input_start",
            "toolCallId": "call-v",
            "toolName": "Write",
            "assistantMessageId": "am-t2"
        }),
    );
    let _ = project(
        &mut projection,
        &mut seq,
        "turn_execution_model_fallback",
        json!({ "reason": "highspeed_request_failed" }),
    );
    let snapshot = projection.snapshot();
    let text2 = snapshot
        .rows
        .window
        .iter()
        .find_map(|row| match row {
            ConversationRow::AssistantText(text)
                if text.base.entity_id.as_deref() == Some("am-t2") =>
            {
                Some(text.clone())
            }
            _ => None,
        })
        .expect("second tail row");
    assert_eq!(
        text2.state,
        witcode_v4::rows::AssistantTextState::Interrupted
    );
    assert_eq!(
        tool_row(&projection, "call-v").status,
        ToolCallStatus::Cancelled
    );
    assert_eq!(
        tool_row(&projection, "call-3").status,
        ToolCallStatus::Running
    );

    // turn_complete closes still-open foreground tools with error and drops their pending
    // interaction; success also settles apiRetry.
    let _ = project(
        &mut projection,
        &mut seq,
        "permission_requested",
        json!({
            "requestId": "perm-call-3",
            "toolCallId": "call-3",
            "toolName": "Read",
            "reason": "approve read",
            "input": {}
        }),
    );
    assert_eq!(
        tool_row(&projection, "call-3").status,
        ToolCallStatus::PendingApproval
    );
    let _ = project(
        &mut projection,
        &mut seq,
        "turn_complete",
        json!({ "resultType": "success", "duration": 50.0 }),
    );
    let snapshot = projection.snapshot();
    assert_eq!(snapshot.control.phase, SessionPhase::CompletedSuccess);
    assert!(snapshot.control.api_retry.is_none());
    assert!(snapshot.pending_interactions.is_empty());
    let closed = tool_row(&projection, "call-3");
    assert_eq!(closed.status, ToolCallStatus::Error);
    assert_eq!(closed.approval_interaction_id, None);
    let error = closed.error.expect("lifecycle incomplete error");
    assert_eq!(error.code, "fault.runtime.toolLifecycleIncomplete");
    assert_eq!(error.message, "Tool call ended without a terminal event.");
    assert!(snapshot.validate().is_ok());
}

#[test]
fn plugin_install_hook_review_admissions_auto_resolution_queue_and_subagent_extras() {
    let mut projection = ConversationProjection::for_session("session-1", "g1");
    let mut seq = 0;
    let _ = start_turn(&mut projection, &mut seq, "run");

    // Subagent message appends to the subagent row summaryText via row.delta.
    let _ = project(
        &mut projection,
        &mut seq,
        "subagent_spawned",
        json!({ "agentId": "agent-1", "description": "delegate" }),
    );
    let delta = project(
        &mut projection,
        &mut seq,
        "subagent_message",
        json!({ "agentId": "agent-1", "summaryText": " working" }),
    );
    assert!(matches!(
        delta.as_slice(),
        [ConversationDelta::RowDelta {
            path: StreamablePath::SummaryText,
            ..
        }]
    ));
    let subagent = projection
        .snapshot()
        .rows
        .window
        .iter()
        .find_map(|row| match row {
            ConversationRow::Subagent(subagent) => Some(subagent.clone()),
            _ => None,
        })
        .expect("subagent row");
    assert_eq!(subagent.summary_text, "delegate working");
    let missing = project(
        &mut projection,
        &mut seq,
        "subagent_message",
        json!({ "agentId": "unknown", "summaryText": "x" }),
    );
    assert!(missing.is_empty());

    // Queue delivery change + promoted queue item removal.
    let _ = project(
        &mut projection,
        &mut seq,
        "turn_steer_queued",
        json!({
            "pendingInputId": "q1",
            "input": "next",
            "delivery": "queue",
            "intent": {
                "kind": "sendText",
                "text": "next",
                "sourceCommandId": "cmd-q",
                "clientId": "client-q",
                "mode": "build",
                "planEnabled": false
            }
        }),
    );
    let _ = project(
        &mut projection,
        &mut seq,
        "turn_steer_delivery_changed",
        json!({
            "pendingInputId": "q1",
            "targetTurnId": "turn-1",
            "requestedDelivery": "guide",
            "admittedDelivery": "queue",
            "fallbackReasonCode": "queueBusy"
        }),
    );
    let item = projection.snapshot().queue.items[0].clone();
    assert_eq!(
        item.delivery.requested,
        witcode_v4::snapshot::InputRequestedDelivery::Guide
    );
    assert_eq!(
        item.delivery.admitted,
        witcode_v4::snapshot::InputAdmittedDelivery::Queue
    );
    assert_eq!(
        item.delivery.fallback_reason_code.as_deref(),
        Some("queueBusy")
    );
    assert_eq!(item.steer.state, SteerState::FellBack);
    assert_eq!(item.steer.reason_code.as_deref(), Some("queueBusy"));
    let _ = project(
        &mut projection,
        &mut seq,
        "session_input_promoted",
        json!({
            "pendingInputId": "q1",
            "sourceCommandId": "cmd-q",
            "messageId": "msg-q1"
        }),
    );
    assert!(projection.snapshot().queue.items.is_empty());
    let repeat_promoted = project(
        &mut projection,
        &mut seq,
        "session_input_promoted",
        json!({ "pendingInputId": "q1" }),
    );
    assert!(repeat_promoted.is_empty());

    // AskUserQuestion interaction + auto-resolution state updates.
    let _ = project(
        &mut projection,
        &mut seq,
        "tool_call_scheduled",
        json!({
            "toolCallId": "call-q",
            "toolName": "AskUserQuestion",
            "input": { "questions": [] }
        }),
    );
    let _ = project(
        &mut projection,
        &mut seq,
        "permission_requested",
        json!({
            "toolCallId": "call-q",
            "toolName": "AskUserQuestion",
            "reason": "need an answer",
            "input": { "questions": [] }
        }),
    );
    let interaction = projection
        .snapshot()
        .pending_interactions
        .iter()
        .find(|item| item.interaction_id == "perm-call-q")
        .cloned()
        .expect("ask user pending interaction");
    assert_eq!(interaction.kind, InteractionKind::UserInput);
    let _ = project(
        &mut projection,
        &mut seq,
        "user_input_auto_resolution_updated",
        json!({
            "interactionId": "perm-call-q",
            "toolCallId": "call-q",
            "autoResolution": {
                "state": "hiddenGrace",
                "startedAt": 100,
                "visibleAt": 200,
                "deadlineAt": 300
            }
        }),
    );
    let interaction = projection
        .snapshot()
        .pending_interactions
        .iter()
        .find(|item| item.interaction_id == "perm-call-q")
        .cloned()
        .expect("ask user pending interaction");
    assert!(matches!(
        interaction.auto_resolution,
        Some(
            witcode_v4::snapshot::InteractionAutoResolution::HiddenGrace {
                started_at: 100,
                visible_at: 200,
                deadline_at: 300
            }
        )
    ));
    let invalid_auto = project(
        &mut projection,
        &mut seq,
        "user_input_auto_resolution_updated",
        json!({
            "interactionId": "perm-call-q",
            "autoResolution": { "state": "bogus" }
        }),
    );
    assert!(invalid_auto.is_empty());
    let unknown_auto = project(
        &mut projection,
        &mut seq,
        "user_input_auto_resolution_updated",
        json!({
            "interactionId": "missing",
            "autoResolution": {
                "state": "snoozed",
                "startedAt": 1,
                "snoozedAt": 2
            }
        }),
    );
    assert!(unknown_auto.is_empty());

    // Plugin install requested -> pending interaction + tool pendingApproval; resolved settles it.
    let _ = project(
        &mut projection,
        &mut seq,
        "tool_call_scheduled",
        json!({
            "toolCallId": "call-p",
            "toolName": "PluginInstall",
            "input": { "pluginId": "demo-plugin" }
        }),
    );
    let call_p_row_id = tool_row(&projection, "call-p").base.row_id;
    let _ = project(
        &mut projection,
        &mut seq,
        "plugin_install_requested",
        json!({
            "interactionId": "int-1",
            "request": {
                "kind": "pluginInstall",
                "pluginId": "demo-plugin",
                "name": "Demo Plugin",
                "displayName": "Demo",
                "description": "demo description",
                "reason": "needed for task",
                "action": "install",
                "scope": "user",
                "toolCallId": "call-p"
            }
        }),
    );
    let tool = tool_row(&projection, "call-p");
    assert_eq!(tool.status, ToolCallStatus::PendingApproval);
    assert_eq!(tool.approval_interaction_id.as_deref(), Some("int-1"));
    let plugin_interaction = projection
        .snapshot()
        .pending_interactions
        .iter()
        .find(|item| item.interaction_id == "int-1")
        .cloned()
        .expect("plugin install interaction");
    assert_eq!(plugin_interaction.kind, InteractionKind::PluginInstall);
    assert_eq!(plugin_interaction.anchor_row_id, Some(call_p_row_id));
    assert!(plugin_interaction.auto_resolution.is_none());
    let malformed_install = project(
        &mut projection,
        &mut seq,
        "plugin_install_requested",
        json!({
            "interactionId": "int-bad",
            "request": { "kind": "pluginInstall", "pluginId": "only-id" }
        }),
    );
    assert!(malformed_install.is_empty());
    let _ = project(
        &mut projection,
        &mut seq,
        "plugin_install_resolved",
        json!({ "interactionId": "int-1", "toolCallId": "call-p" }),
    );
    let tool = tool_row(&projection, "call-p");
    assert_eq!(tool.status, ToolCallStatus::Running);
    assert_eq!(tool.approval_interaction_id, None);
    assert!(!projection
        .snapshot()
        .pending_interactions
        .iter()
        .any(|item| item.interaction_id == "int-1"));
    assert!(projection
        .snapshot()
        .pending_interactions
        .iter()
        .any(|item| item.interaction_id == "perm-call-q"));

    // Workspace hook review request monotonicity + settle/supersede removal.
    let digest_a = "a".repeat(64);
    let hook_request = |flow: &str, generation: i64, interaction_id: &str| {
        json!({
            "request": {
                "kind": "workspaceHookReview",
                "reviewFlowId": flow,
                "generation": generation,
                "interactionId": interaction_id,
                "sessionId": "session-1",
                "taskId": "task-1",
                "runId": "run-1",
                "workspaceIdentity": "ws-identity",
                "workspaceLabel": "Workspace",
                "bundleDigest": digest_a,
                "createdAt": 100,
                "deadlineAt": 200,
                "sourceFiles": [],
                "summary": { "eventCount": 0, "hookCount": 0, "pendingCount": 0 },
                "items": [],
                "warningCode": "workspace_hooks_execute_code"
            }
        })
    };
    let _ = project(
        &mut projection,
        &mut seq,
        "workspace_hook_review_requested",
        hook_request("flow-1", 2, "hook-int-1"),
    );
    let hook_reviews: Vec<_> = projection
        .snapshot()
        .pending_interactions
        .iter()
        .filter(|item| item.kind == InteractionKind::WorkspaceHookReview)
        .collect();
    assert_eq!(hook_reviews.len(), 1);
    assert_eq!(hook_reviews[0].interaction_id, "hook-int-1");
    // Stale generation in the same flow is ignored.
    let stale_hook = project(
        &mut projection,
        &mut seq,
        "workspace_hook_review_requested",
        hook_request("flow-1", 1, "hook-int-stale"),
    );
    assert!(stale_hook.is_empty());
    // Cross-flow cannot take over while the current review authority exists.
    let cross_flow = project(
        &mut projection,
        &mut seq,
        "workspace_hook_review_requested",
        hook_request("flow-2", 5, "hook-int-cross"),
    );
    assert!(cross_flow.is_empty());
    // Higher generation in the same flow replaces the current review atomically.
    let _ = project(
        &mut projection,
        &mut seq,
        "workspace_hook_review_requested",
        hook_request("flow-1", 3, "hook-int-2"),
    );
    let hook_reviews: Vec<_> = projection
        .snapshot()
        .pending_interactions
        .iter()
        .filter(|item| item.kind == InteractionKind::WorkspaceHookReview)
        .collect();
    assert_eq!(hook_reviews.len(), 1);
    assert_eq!(hook_reviews[0].interaction_id, "hook-int-2");
    let malformed_hook = project(
        &mut projection,
        &mut seq,
        "workspace_hook_review_requested",
        json!({ "request": { "kind": "workspaceHookReview", "generation": -1 } }),
    );
    assert!(malformed_hook.is_empty());
    let _ = project(
        &mut projection,
        &mut seq,
        "workspace_hook_review_settled",
        json!({ "interactionId": "hook-int-2", "state": "resolved" }),
    );
    assert!(!projection
        .snapshot()
        .pending_interactions
        .iter()
        .any(|item| item.kind == InteractionKind::WorkspaceHookReview));
    let unknown_superseded = project(
        &mut projection,
        &mut seq,
        "workspace_hook_review_superseded",
        json!({ "interactionId": "hook-int-2" }),
    );
    assert!(unknown_superseded.is_empty());

    // Workspace hook / MCP admission soft-gate state patches.
    let _ = project(
        &mut projection,
        &mut seq,
        "workspace_hook_admission_updated",
        json!({
            "pendingCount": 2,
            "bundleDigest": "digest-1",
            "workspaceIdentity": "ws-identity"
        }),
    );
    let admission = projection
        .snapshot()
        .workspace_hook_admission
        .clone()
        .expect("hook admission");
    assert_eq!(admission.pending_count, 2);
    assert_eq!(admission.bundle_digest, "digest-1");
    assert_eq!(admission.workspace_identity.as_deref(), Some("ws-identity"));
    let _ = project(
        &mut projection,
        &mut seq,
        "workspace_hook_admission_updated",
        json!({ "pendingCount": 0, "bundleDigest": "digest-1" }),
    );
    assert!(projection.snapshot().workspace_hook_admission.is_none());
    let invalid_hook_admission = project(
        &mut projection,
        &mut seq,
        "workspace_hook_admission_updated",
        json!({ "pendingCount": "two" }),
    );
    assert!(invalid_hook_admission.is_empty());

    let digest_b = "b".repeat(64);
    let _ = project(
        &mut projection,
        &mut seq,
        "workspace_mcp_admission_updated",
        json!({
            "pendingCount": 1,
            "bundleDigest": digest_b,
            "workspaceIdentity": "ws-mcp"
        }),
    );
    let admission = projection
        .snapshot()
        .workspace_mcp_admission
        .clone()
        .expect("mcp admission");
    assert_eq!(admission.pending_count, 1);
    assert_eq!(admission.bundle_digest, digest_b);
    assert_eq!(admission.workspace_identity.as_deref(), Some("ws-mcp"));
    let invalid_mcp_admission = project(
        &mut projection,
        &mut seq,
        "workspace_mcp_admission_updated",
        json!({ "pendingCount": 1, "bundleDigest": "not-a-sha256" }),
    );
    assert!(invalid_mcp_admission.is_empty());
    assert!(projection.snapshot().workspace_mcp_admission.is_some());
    let _ = project(
        &mut projection,
        &mut seq,
        "workspace_mcp_admission_updated",
        json!({ "pendingCount": 0, "bundleDigest": digest_b }),
    );
    assert!(projection.snapshot().workspace_mcp_admission.is_none());

    // Live-only plugin UI deltas.
    let subscriber = json!({
        "scopeId": "scope-1",
        "generation": 1,
        "instance": {
            "runtimeId": "runtime-1",
            "generation": 1,
            "appIdentity": "c".repeat(64),
            "token": "token-1"
        }
    });
    let updated = project(
        &mut projection,
        &mut seq,
        "plugin_ui_resource_updated",
        json!({
            "pluginId": "plugin-1",
            "serverName": "mcp-1",
            "uri": "ui://resource/1",
            "subscribers": [subscriber.clone()]
        }),
    );
    assert!(matches!(
        updated.as_slice(),
        [ConversationDelta::PluginUiResourceUpdated { uri, .. }] if uri == "ui://resource/1"
    ));
    let list_changed = project(
        &mut projection,
        &mut seq,
        "plugin_ui_resource_list_changed",
        json!({
            "pluginId": "plugin-1",
            "serverName": "mcp-1",
            "subscribers": [subscriber.clone()]
        }),
    );
    assert!(matches!(
        list_changed.as_slice(),
        [ConversationDelta::PluginUiResourceListChanged { .. }]
    ));
    let closed = project(
        &mut projection,
        &mut seq,
        "plugin_ui_instance_closed",
        json!({
            "pluginId": "plugin-1",
            "serverName": "mcp-1",
            "subscribers": [subscriber.clone()]
        }),
    );
    assert!(matches!(
        closed.as_slice(),
        [ConversationDelta::PluginUiInstanceClosed { .. }]
    ));
    let app_call = project(
        &mut projection,
        &mut seq,
        "plugin_ui_app_tool_call_requested",
        json!({
            "activity": true,
            "pluginId": "plugin-1",
            "serverName": "mcp-1",
            "subscribers": [subscriber],
            "callId": "ui-call-1",
            "toolName": "ui_tool",
            "arguments": { "a": 1 }
        }),
    );
    assert!(matches!(
        app_call.as_slice(),
        [ConversationDelta::PluginUiAppToolCall { call_id, tool_name, .. }]
            if call_id == "ui-call-1" && tool_name == "ui_tool"
    ));
    let invalid_subscriber = project(
        &mut projection,
        &mut seq,
        "plugin_ui_resource_list_changed",
        json!({
            "pluginId": "plugin-1",
            "serverName": "mcp-1",
            "subscribers": [{
                "scopeId": "scope-1",
                "generation": 1,
                "instance": {
                    "runtimeId": "runtime-1",
                    "generation": 1,
                    "appIdentity": "not-sha256",
                    "token": "token-1"
                }
            }]
        }),
    );
    assert!(invalid_subscriber.is_empty());

    assert!(projection.schema_valid_snapshot());
    assert!(projection.unhandled_event_types.is_empty());
}
