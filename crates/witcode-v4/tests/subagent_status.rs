//! Subagent running status derivation (`waiting` / `blocked` / `parked`) from mirrored
//! subagent interactions and background works (`product-projection.ts`
//! `waitingSubagentChildIds` / `blockedSubagentChildIds` / `parkedSubagentChildIds`).

use pretty_assertions::assert_eq;
use serde_json::{json, Value};
use witcode_v4::delta::ConversationDelta;
use witcode_v4::model::InteractionOriginKind;
use witcode_v4::projection::{ConversationProjection, SessionEvent};
use witcode_v4::rows::{ConversationRow, SubagentStatus, ToolCallRow, ToolCallStatus};
use witcode_v4::snapshot::{
    EndedSubagentStatus, InteractionKind, InteractionPayload, RunningSubagentStatus,
    RunningSubagentSummary, SubagentProjectionState,
};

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

fn subagent_origin(child_session_id: &str) -> Value {
    json!({
        "kind": "subagent",
        "agentId": "agent-1",
        "agentType": "Explore",
        "childSessionId": child_session_id,
        "parentSessionId": "session-1",
        "parentToolCallId": "call-parent"
    })
}

fn spawn_child(projection: &mut ConversationProjection, seq: &mut i64) -> Vec<ConversationDelta> {
    project(
        projection,
        seq,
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
    )
}

fn start_turn(projection: &mut ConversationProjection, seq: &mut i64) {
    let _ = project(
        projection,
        seq,
        "turn_started",
        json!({
            "input": "run",
            "turnNumber": 1,
            "inputSource": "real_user",
            "clientId": "client-1",
            "sourceCommandId": "cmd-1",
            "mode": "build",
            "planEnabled": false,
            "inputKind": "sendText"
        }),
    );
}

fn tool_row(projection: &ConversationProjection, tool_call_id: &str) -> Option<ToolCallRow> {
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
}

fn subagent_patches(deltas: &[ConversationDelta]) -> Vec<SubagentProjectionState> {
    deltas
        .iter()
        .filter_map(|delta| match delta {
            ConversationDelta::StateUpdated { patch } => patch.subagents.clone(),
            _ => None,
        })
        .collect()
}

fn only_running(projection: &ConversationProjection) -> &RunningSubagentSummary {
    let subagents = projection
        .snapshot()
        .subagents
        .as_ref()
        .expect("subagents state");
    assert_eq!(subagents.running.len(), 1);
    &subagents.running[0]
}

fn subagents_revision(projection: &ConversationProjection) -> i64 {
    projection
        .snapshot()
        .subagents
        .as_ref()
        .expect("subagents state")
        .revision
}

#[test]
fn permission_origin_waits_and_resolution_restores_running() {
    let mut projection = ConversationProjection::for_session("session-1", "g1");
    let mut seq = 0;
    let spawn = spawn_child(&mut projection, &mut seq);
    assert_eq!(subagent_patches(&spawn).len(), 1);
    assert_eq!(
        only_running(&projection).status,
        RunningSubagentStatus::Running
    );
    assert_eq!(only_running(&projection).parked, None);
    let revision_after_spawn = subagents_revision(&projection);
    let snapshot_revision_after_spawn = projection.snapshot().revision;

    let pending = project(
        &mut projection,
        &mut seq,
        "permission_requested",
        json!({
            "toolCallId": "call-1",
            "toolName": "Bash",
            "reason": "run command",
            "input": { "command": "echo hi" },
            "origin": subagent_origin("child-1")
        }),
    );
    let patches = subagent_patches(&pending);
    assert_eq!(patches.len(), 1);
    assert_eq!(patches[0].revision, revision_after_spawn + 1);
    assert_eq!(patches[0].running[0].status, RunningSubagentStatus::Waiting);
    assert_eq!(patches[0].running[0].parked, None);

    let interaction = projection
        .snapshot()
        .pending_interactions
        .first()
        .cloned()
        .expect("pending permission interaction");
    assert_eq!(interaction.kind, InteractionKind::Permission);
    let InteractionPayload::Permission(payload) = &interaction.payload else {
        panic!("expected permission payload");
    };
    let origin = payload.origin.as_ref().expect("origin preserved");
    assert_eq!(origin.kind, InteractionOriginKind::Subagent);
    assert_eq!(origin.child_session_id, "child-1");

    assert_eq!(
        only_running(&projection).status,
        RunningSubagentStatus::Waiting
    );
    assert_eq!(only_running(&projection).parked, None);
    // Waiting entries stay in `subagents.running` and keep their stop control.
    assert_eq!(
        only_running(&projection)
            .stop_control
            .as_ref()
            .expect("stop control")
            .task_id,
        "task-1"
    );
    assert_eq!(subagents_revision(&projection), revision_after_spawn + 1);
    assert_eq!(
        projection.snapshot().revision,
        snapshot_revision_after_spawn + 1
    );

    // Allowed resolution drops the pending interaction and restores `running`.
    let resolved = project(
        &mut projection,
        &mut seq,
        "permission_resolved",
        json!({
            "toolCallId": "call-1",
            "toolName": "Bash",
            "decision": "allow"
        }),
    );
    assert!(projection.snapshot().pending_interactions.is_empty());
    let patches = subagent_patches(&resolved);
    assert_eq!(patches.len(), 1);
    assert_eq!(patches[0].running[0].status, RunningSubagentStatus::Running);
    assert_eq!(patches[0].running[0].parked, None);
    assert_eq!(
        only_running(&projection).status,
        RunningSubagentStatus::Running
    );
    assert_eq!(only_running(&projection).parked, None);
    assert_eq!(subagents_revision(&projection), revision_after_spawn + 2);

    // Denied path restores `running` the same way.
    let _ = project(
        &mut projection,
        &mut seq,
        "permission_requested",
        json!({
            "toolCallId": "call-2",
            "toolName": "Bash",
            "reason": "run again",
            "input": {},
            "origin": subagent_origin("child-1")
        }),
    );
    assert_eq!(
        only_running(&projection).status,
        RunningSubagentStatus::Waiting
    );
    let denied = project(
        &mut projection,
        &mut seq,
        "permission_denied",
        json!({
            "toolCallId": "call-2",
            "toolName": "Bash",
            "decision": "deny"
        }),
    );
    assert!(projection.snapshot().pending_interactions.is_empty());
    let patches = subagent_patches(&denied);
    assert_eq!(patches.len(), 1);
    assert_eq!(patches[0].running[0].status, RunningSubagentStatus::Running);
    assert_eq!(patches[0].running[0].parked, None);
    assert_eq!(
        only_running(&projection).status,
        RunningSubagentStatus::Running
    );
    assert_eq!(subagents_revision(&projection), revision_after_spawn + 4);
}

#[test]
fn ask_user_question_origin_waits_and_resolution_restores_running() {
    let mut projection = ConversationProjection::for_session("session-1", "g1");
    let mut seq = 0;
    let _ = spawn_child(&mut projection, &mut seq);
    let revision_after_spawn = subagents_revision(&projection);

    let pending = project(
        &mut projection,
        &mut seq,
        "permission_requested",
        json!({
            "toolCallId": "ask-1",
            "toolName": "AskUserQuestion",
            "reason": "Which branch should I target?",
            "input": { "questions": [] },
            "origin": subagent_origin("child-1")
        }),
    );
    let patches = subagent_patches(&pending);
    assert_eq!(patches.len(), 1);
    assert_eq!(patches[0].running[0].status, RunningSubagentStatus::Waiting);
    assert_eq!(patches[0].running[0].parked, None);

    let interaction = projection
        .snapshot()
        .pending_interactions
        .first()
        .cloned()
        .expect("pending user input interaction");
    assert_eq!(interaction.kind, InteractionKind::UserInput);
    let InteractionPayload::UserInput(payload) = &interaction.payload else {
        panic!("expected user input payload");
    };
    assert_eq!(
        payload
            .origin
            .as_ref()
            .expect("origin preserved")
            .child_session_id,
        "child-1"
    );
    assert_eq!(
        only_running(&projection).status,
        RunningSubagentStatus::Waiting
    );
    assert_eq!(subagents_revision(&projection), revision_after_spawn + 1);

    let resolved = project(
        &mut projection,
        &mut seq,
        "permission_resolved",
        json!({
            "toolCallId": "ask-1",
            "toolName": "AskUserQuestion",
            "decision": "allow"
        }),
    );
    assert!(projection.snapshot().pending_interactions.is_empty());
    let patches = subagent_patches(&resolved);
    assert_eq!(patches.len(), 1);
    assert_eq!(patches[0].running[0].status, RunningSubagentStatus::Running);
    assert_eq!(patches[0].running[0].parked, None);
    assert_eq!(
        only_running(&projection).status,
        RunningSubagentStatus::Running
    );
    assert_eq!(subagents_revision(&projection), revision_after_spawn + 2);
}

#[test]
fn interactions_without_subagent_origin_do_not_change_status() {
    let mut projection = ConversationProjection::for_session("session-1", "g1");
    let mut seq = 0;
    let _ = spawn_child(&mut projection, &mut seq);
    let subagent_revision = subagents_revision(&projection);

    // Plain parent permission: no origin, so the running child is unaffected.
    let pending = project(
        &mut projection,
        &mut seq,
        "permission_requested",
        json!({
            "toolCallId": "call-main",
            "toolName": "Read",
            "reason": "read file",
            "input": {}
        }),
    );
    assert!(subagent_patches(&pending).is_empty());
    let interaction = projection
        .snapshot()
        .pending_interactions
        .first()
        .cloned()
        .expect("pending parent permission");
    let InteractionPayload::Permission(payload) = &interaction.payload else {
        panic!("expected permission payload");
    };
    assert!(payload.origin.is_none());
    assert_eq!(
        only_running(&projection).status,
        RunningSubagentStatus::Running
    );
    assert_eq!(only_running(&projection).parked, None);
    assert_eq!(subagents_revision(&projection), subagent_revision);

    let resolved = project(
        &mut projection,
        &mut seq,
        "permission_resolved",
        json!({ "toolCallId": "call-main", "decision": "allow" }),
    );
    assert!(subagent_patches(&resolved).is_empty());
    assert_eq!(subagents_revision(&projection), subagent_revision);

    // Parent AskUserQuestion without origin plus its auto-resolution updates.
    let ask = project(
        &mut projection,
        &mut seq,
        "permission_requested",
        json!({
            "toolCallId": "ask-main",
            "toolName": "AskUserQuestion",
            "reason": "Pick one",
            "input": { "questions": [] }
        }),
    );
    assert!(subagent_patches(&ask).is_empty());
    let auto = project(
        &mut projection,
        &mut seq,
        "user_input_auto_resolution_updated",
        json!({
            "interactionId": "perm-ask-main",
            "autoResolution": { "state": "snoozed", "startedAt": 1, "snoozedAt": 2 }
        }),
    );
    assert!(!auto.is_empty());
    assert!(subagent_patches(&auto).is_empty());
    assert_eq!(subagents_revision(&projection), subagent_revision);
    assert_eq!(
        only_running(&projection).status,
        RunningSubagentStatus::Running
    );
    let ask_resolved = project(
        &mut projection,
        &mut seq,
        "permission_resolved",
        json!({ "toolCallId": "ask-main", "decision": "allow" }),
    );
    assert!(subagent_patches(&ask_resolved).is_empty());
    assert_eq!(subagents_revision(&projection), subagent_revision);
    assert_eq!(
        only_running(&projection).status,
        RunningSubagentStatus::Running
    );

    // An origin for a child that is not running leaves the projection untouched too.
    let unknown_child = project(
        &mut projection,
        &mut seq,
        "permission_requested",
        json!({
            "toolCallId": "call-other",
            "toolName": "Bash",
            "reason": "other child",
            "input": {},
            "origin": subagent_origin("child-unknown")
        }),
    );
    assert!(subagent_patches(&unknown_child).is_empty());
    assert_eq!(subagents_revision(&projection), subagent_revision);
    assert_eq!(
        only_running(&projection).status,
        RunningSubagentStatus::Running
    );
    assert_eq!(only_running(&projection).parked, None);
}

#[test]
fn background_subagent_blocked_and_parked_update_running_entry() {
    let mut projection = ConversationProjection::for_session("session-1", "g1");
    let mut seq = 0;
    let _ = spawn_child(&mut projection, &mut seq);
    let mut revision = subagents_revision(&projection);

    // Starting the background subagent work carries no flags yet.
    let started = project(
        &mut projection,
        &mut seq,
        "background_task_started",
        json!({
            "taskId": "task-1",
            "taskKind": "subagent",
            "childSessionId": "child-1",
            "description": "Explore in background"
        }),
    );
    assert!(subagent_patches(&started).is_empty());
    assert_eq!(
        only_running(&projection).status,
        RunningSubagentStatus::Running
    );
    assert_eq!(only_running(&projection).parked, None);
    assert_eq!(subagents_revision(&projection), revision);

    // blocked=true -> blocked; parked stays absent.
    let blocked = project(
        &mut projection,
        &mut seq,
        "background_task_updated",
        json!({
            "taskId": "task-1",
            "taskKind": "subagent",
            "status": "running",
            "blocked": true
        }),
    );
    let patches = subagent_patches(&blocked);
    assert_eq!(patches.len(), 1);
    revision += 1;
    assert_eq!(patches[0].revision, revision);
    assert_eq!(patches[0].running[0].status, RunningSubagentStatus::Blocked);
    assert_eq!(patches[0].running[0].parked, None);
    assert_eq!(
        only_running(&projection).status,
        RunningSubagentStatus::Blocked
    );
    assert_eq!(only_running(&projection).parked, None);
    assert_eq!(subagents_revision(&projection), revision);

    // Repeating the same flags is a subagent no-op (no extra delta / revision).
    let repeat = project(
        &mut projection,
        &mut seq,
        "background_task_updated",
        json!({
            "taskId": "task-1",
            "taskKind": "subagent",
            "status": "running",
            "blocked": true
        }),
    );
    assert!(subagent_patches(&repeat).is_empty());
    assert_eq!(subagents_revision(&projection), revision);

    // parked=true with blocked cleared -> still `running`, parked=true.
    let parked = project(
        &mut projection,
        &mut seq,
        "background_task_updated",
        json!({
            "taskId": "task-1",
            "taskKind": "subagent",
            "status": "running",
            "blocked": false,
            "parked": true
        }),
    );
    let patches = subagent_patches(&parked);
    assert_eq!(patches.len(), 1);
    revision += 1;
    assert_eq!(patches[0].running[0].status, RunningSubagentStatus::Running);
    assert_eq!(patches[0].running[0].parked, Some(true));
    assert_eq!(
        only_running(&projection).status,
        RunningSubagentStatus::Running
    );
    assert_eq!(only_running(&projection).parked, Some(true));
    assert_eq!(subagents_revision(&projection), revision);

    // Bash/non-subagent background works never drive subagent status.
    let bash = project(
        &mut projection,
        &mut seq,
        "background_task_started",
        json!({
            "taskId": "bash-1",
            "taskKind": "bash",
            "childSessionId": "child-1",
            "blocked": true,
            "parked": true,
            "description": "sleep"
        }),
    );
    assert!(subagent_patches(&bash).is_empty());
    assert_eq!(only_running(&projection).parked, Some(true));
    assert_eq!(subagents_revision(&projection), revision);

    // Completed background work is no longer running -> blocked/parked stop applying.
    let completed = project(
        &mut projection,
        &mut seq,
        "background_task_completed",
        json!({
            "taskId": "task-1",
            "taskKind": "subagent",
            "status": "completed",
            "blocked": false,
            "parked": true
        }),
    );
    let patches = subagent_patches(&completed);
    assert_eq!(patches.len(), 1);
    revision += 1;
    assert_eq!(patches[0].running[0].status, RunningSubagentStatus::Running);
    assert_eq!(patches[0].running[0].parked, None);
    assert_eq!(only_running(&projection).parked, None);
    assert_eq!(subagents_revision(&projection), revision);
}

#[test]
fn waiting_takes_priority_over_blocked_and_parked_only_applies_while_running() {
    let mut projection = ConversationProjection::for_session("session-1", "g1");
    let mut seq = 0;
    let _ = spawn_child(&mut projection, &mut seq);
    let mut revision = subagents_revision(&projection);

    let _ = project(
        &mut projection,
        &mut seq,
        "background_task_started",
        json!({
            "taskId": "task-1",
            "taskKind": "subagent",
            "childSessionId": "child-1",
            "description": "bg"
        }),
    );
    let _ = project(
        &mut projection,
        &mut seq,
        "background_task_updated",
        json!({
            "taskId": "task-1",
            "taskKind": "subagent",
            "status": "running",
            "parked": true
        }),
    );
    revision += 1;
    assert_eq!(
        only_running(&projection).status,
        RunningSubagentStatus::Running
    );
    assert_eq!(only_running(&projection).parked, Some(true));
    assert_eq!(subagents_revision(&projection), revision);

    // A mirrored wait overrides parked; parked must not be set on waiting entries.
    let pending = project(
        &mut projection,
        &mut seq,
        "permission_requested",
        json!({
            "toolCallId": "call-wait",
            "toolName": "Bash",
            "reason": "approve",
            "input": {},
            "origin": subagent_origin("child-1")
        }),
    );
    let patches = subagent_patches(&pending);
    assert_eq!(patches.len(), 1);
    revision += 1;
    assert_eq!(patches[0].running[0].status, RunningSubagentStatus::Waiting);
    assert_eq!(patches[0].running[0].parked, None);
    assert_eq!(
        only_running(&projection).status,
        RunningSubagentStatus::Waiting
    );
    assert_eq!(only_running(&projection).parked, None);
    assert_eq!(subagents_revision(&projection), revision);

    // blocked also yields to waiting.
    let blocked_while_waiting = project(
        &mut projection,
        &mut seq,
        "background_task_updated",
        json!({
            "taskId": "task-1",
            "taskKind": "subagent",
            "status": "running",
            "blocked": true,
            "parked": true
        }),
    );
    assert!(subagent_patches(&blocked_while_waiting).is_empty());
    assert_eq!(
        only_running(&projection).status,
        RunningSubagentStatus::Waiting
    );
    assert_eq!(only_running(&projection).parked, None);
    assert_eq!(subagents_revision(&projection), revision);

    // Resolving the wait exposes blocked (still not running, still no parked).
    let resolved = project(
        &mut projection,
        &mut seq,
        "permission_resolved",
        json!({ "toolCallId": "call-wait", "decision": "allow" }),
    );
    let patches = subagent_patches(&resolved);
    assert_eq!(patches.len(), 1);
    revision += 1;
    assert_eq!(patches[0].running[0].status, RunningSubagentStatus::Blocked);
    assert_eq!(patches[0].running[0].parked, None);
    assert_eq!(
        only_running(&projection).status,
        RunningSubagentStatus::Blocked
    );
    assert_eq!(only_running(&projection).parked, None);
    assert_eq!(subagents_revision(&projection), revision);

    // Clearing blocked restores running with parked=true.
    let unblocked = project(
        &mut projection,
        &mut seq,
        "background_task_updated",
        json!({
            "taskId": "task-1",
            "taskKind": "subagent",
            "status": "running",
            "blocked": false,
            "parked": true
        }),
    );
    let patches = subagent_patches(&unblocked);
    assert_eq!(patches.len(), 1);
    revision += 1;
    assert_eq!(patches[0].running[0].status, RunningSubagentStatus::Running);
    assert_eq!(patches[0].running[0].parked, Some(true));
    assert_eq!(
        only_running(&projection).status,
        RunningSubagentStatus::Running
    );
    assert_eq!(only_running(&projection).parked, Some(true));
    assert_eq!(subagents_revision(&projection), revision);
}

#[test]
fn subagent_stopped_moves_waiting_entry_from_running_into_ended() {
    let mut projection = ConversationProjection::for_session("session-1", "g1");
    let mut seq = 0;
    let _ = spawn_child(&mut projection, &mut seq);
    let _ = project(
        &mut projection,
        &mut seq,
        "permission_requested",
        json!({
            "toolCallId": "call-1",
            "toolName": "Bash",
            "reason": "approve",
            "input": {},
            "origin": subagent_origin("child-1")
        }),
    );
    assert_eq!(
        only_running(&projection).status,
        RunningSubagentStatus::Waiting
    );
    let revision = subagents_revision(&projection);

    let stopped = project(
        &mut projection,
        &mut seq,
        "subagent_stopped",
        json!({
            "agentId": "agent-1",
            "childSessionId": "child-1",
            "status": "completed",
            "summary": "Finished"
        }),
    );
    let patches = subagent_patches(&stopped);
    assert_eq!(patches.len(), 1);
    assert_eq!(patches[0].revision, revision + 1);
    let subagents = projection
        .snapshot()
        .subagents
        .as_ref()
        .expect("subagents state");
    assert!(subagents.running.is_empty());
    assert_eq!(subagents.ended_total, 1);
    assert_eq!(subagents.revision, revision + 1);
    let ended = &subagents.ended.as_ref().expect("ended list")[0];
    assert_eq!(ended.child_session_id, "child-1");
    assert_eq!(ended.agent_id.as_deref(), Some("agent-1"));
    assert_eq!(ended.tool_call_id.as_deref(), Some("call-parent"));
    assert_eq!(ended.status, EndedSubagentStatus::Success);
    assert_eq!(ended.summary.as_deref(), Some("Finished"));
    assert!(ended.started_at.is_some());
    assert!(ended.ended_at.is_some());

    let row = projection
        .snapshot()
        .rows
        .window
        .iter()
        .find_map(|row| match row {
            ConversationRow::Subagent(subagent) => Some(subagent),
            _ => None,
        })
        .expect("subagent row");
    assert_eq!(row.status, SubagentStatus::Success);
    assert!(row.ended_at.is_some());
}

#[test]
fn no_change_events_do_not_bump_revision_or_emit_subagent_delta() {
    let mut projection = ConversationProjection::for_session("session-1", "g1");
    let mut seq = 0;
    let _ = spawn_child(&mut projection, &mut seq);
    let snapshot_revision = projection.snapshot().revision;
    let subagent_revision = subagents_revision(&projection);

    let unknown_message = project(
        &mut projection,
        &mut seq,
        "subagent_message",
        json!({ "agentId": "missing-agent", "summaryText": "ignored" }),
    );
    assert!(unknown_message.is_empty());
    assert_eq!(projection.snapshot().revision, snapshot_revision);
    assert_eq!(subagents_revision(&projection), subagent_revision);

    let missing_resolution = project(
        &mut projection,
        &mut seq,
        "permission_resolved",
        json!({ "toolCallId": "missing-tool", "decision": "allow" }),
    );
    assert!(missing_resolution.is_empty());
    assert_eq!(projection.snapshot().revision, snapshot_revision);
    assert_eq!(subagents_revision(&projection), subagent_revision);

    // A bash background work mutates `backgroundWorks` (existing behavior) but never the
    // subagent projection.
    let bash = project(
        &mut projection,
        &mut seq,
        "background_task_started",
        json!({
            "taskId": "bash-1",
            "taskKind": "bash",
            "blocked": true,
            "parked": true,
            "description": "sleep"
        }),
    );
    assert!(!bash.is_empty());
    assert!(subagent_patches(&bash).is_empty());
    assert_eq!(subagents_revision(&projection), subagent_revision);
    assert_eq!(
        only_running(&projection).status,
        RunningSubagentStatus::Running
    );
    assert_eq!(only_running(&projection).parked, None);
}

#[test]
fn mirrored_subagent_tool_events_do_not_project_tool_rows_on_parent() {
    let mut projection = ConversationProjection::for_session("session-1", "g1");
    let mut seq = 0;
    start_turn(&mut projection, &mut seq);

    // Normal parent tool lifecycle still projects rows.
    let scheduled = project(
        &mut projection,
        &mut seq,
        "tool_call_scheduled",
        json!({
            "toolCallId": "call-parent-tool",
            "toolName": "Read",
            "input": { "path": "a.ts" }
        }),
    );
    assert!(scheduled.iter().any(|delta| matches!(
        delta,
        ConversationDelta::RowAppended { row: ConversationRow::ToolCall(tool) }
            if tool.tool_call_id == "call-parent-tool"
    )));
    let started = project(
        &mut projection,
        &mut seq,
        "tool_call_started",
        json!({ "toolCallId": "call-parent-tool", "toolName": "Read" }),
    );
    assert!(!started.is_empty());
    assert_eq!(
        tool_row(&projection, "call-parent-tool")
            .expect("parent tool row")
            .status,
        ToolCallStatus::Running
    );

    // Mirrored child tool events (`source: "subagent"`) never materialize or mutate parent rows.
    let mirrored_events = [
        (
            "tool_call_scheduled",
            json!({
                "source": "subagent",
                "toolCallId": "call-child",
                "toolName": "Read",
                "input": { "path": "secret.ts" }
            }),
        ),
        (
            "tool_call_started",
            json!({
                "source": "subagent",
                "toolCallId": "call-child",
                "toolName": "Read"
            }),
        ),
        (
            "tool_call_progress",
            json!({
                "source": "subagent",
                "toolCallId": "call-child",
                "outputPreview": "child output"
            }),
        ),
        (
            "tool_call_result",
            json!({
                "source": "subagent",
                "toolCallId": "call-child",
                "result": { "success": true, "content": "child result" }
            }),
        ),
        (
            "tool_call_error",
            json!({
                "source": "subagent",
                "toolCallId": "call-child",
                "error": { "message": "child failed" }
            }),
        ),
        (
            "tool_call_result",
            json!({
                "source": "subagent",
                "toolCallId": "call-parent-tool",
                "result": { "success": false, "content": "child result" }
            }),
        ),
        (
            "tool_call_error",
            json!({
                "source": "subagent",
                "toolCallId": "call-parent-tool",
                "error": { "message": "child failed" }
            }),
        ),
        (
            "tool_call_progress",
            json!({
                "source": "subagent",
                "toolCallId": "call-parent-tool",
                "outputPreview": "child progress"
            }),
        ),
    ];
    for (event_type, payload) in mirrored_events {
        let deltas = project(&mut projection, &mut seq, event_type, payload);
        assert!(
            deltas.is_empty(),
            "{event_type} from a subagent must be ignored"
        );
    }
    assert!(tool_row(&projection, "call-child").is_none());
    let parent = tool_row(&projection, "call-parent-tool").expect("parent tool row");
    assert_eq!(parent.status, ToolCallStatus::Running);
    assert!(parent.output.is_none());
    assert!(parent.progress.is_none());
    assert!(parent.error.is_none());

    // Mirrored permission events carry no `source` and must still surface pending interactions.
    let permission = project(
        &mut projection,
        &mut seq,
        "permission_requested",
        json!({
            "toolCallId": "call-child-perm",
            "toolName": "Bash",
            "reason": "approve child command",
            "input": { "command": "ls" },
            "origin": subagent_origin("child-1")
        }),
    );
    assert!(permission.iter().any(|delta| matches!(
        delta,
        ConversationDelta::StateUpdated { patch } if patch.pending_interactions.is_some()
    )));
    assert_eq!(projection.snapshot().pending_interactions.len(), 1);
}
