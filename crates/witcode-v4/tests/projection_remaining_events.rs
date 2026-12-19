//! Remaining V4 lifecycle reducers: worktree staging, file-change attribution,
//! rewind truncation, streaming tool identity, hook lifecycles and workflow-run progress.

use pretty_assertions::assert_eq;
use serde_json::{json, Value};
use witcode_v4::delta::{apply_conversation_deltas, ConversationDelta};
use witcode_v4::projection::{ConversationProjection, SessionEvent};
use witcode_v4::rows::{
    ConversationRow, FileChangesState, HookEventName, HookInvocationLane, HookInvocationRow,
    HookOutcome, HookRunState, HookSourceKind, TimelineMarkerLane, TimelineMarkerPayload,
    TurnHeaderRow,
};
use witcode_v4::snapshot::workflow_runs::{
    WorkflowRunActorStatus, WorkflowRunArtifactKind, WorkflowRunHoleState, WorkflowRunNodeKind,
    WorkflowRunNodeOutcome, WorkflowRunNodePhase, WorkflowRunStatus, WorkflowRunStopReason,
};
use witcode_v4::snapshot::ActivitySummaryDismissed;

fn project(
    projection: &mut ConversationProjection,
    seq: &mut i64,
    event_type: &str,
    payload: Value,
) -> Vec<ConversationDelta> {
    *seq += 1;
    let event = SessionEvent::new(
        format!("evt-{seq}-{event_type}"),
        "session-1",
        Some("turn-1".to_string()),
        event_type,
        5_000 + *seq,
        *seq,
        payload,
    );
    project_event(projection, event)
}

fn project_with_turn(
    projection: &mut ConversationProjection,
    seq: &mut i64,
    event_type: &str,
    payload: Value,
    turn_id: Option<&str>,
) -> Vec<ConversationDelta> {
    *seq += 1;
    let event = SessionEvent::new(
        format!("evt-{seq}-{event_type}"),
        "session-1",
        turn_id.map(str::to_string),
        event_type,
        5_000 + *seq,
        *seq,
        payload,
    );
    project_event(projection, event)
}

fn project_event(
    projection: &mut ConversationProjection,
    event: SessionEvent,
) -> Vec<ConversationDelta> {
    let deltas = projection.project_event(&event);
    for delta in &deltas {
        delta.validate().unwrap_or_else(|error| {
            panic!(
                "invalid delta from {}: {error}: {delta:?}",
                event.event_type
            )
        });
    }
    deltas
}

fn start_turn(projection: &mut ConversationProjection, seq: &mut i64) {
    project(
        projection,
        seq,
        "turn_started",
        json!({
            "input": "hello",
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

fn turn_header(projection: &ConversationProjection) -> TurnHeaderRow {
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

fn hook_row(projection: &ConversationProjection, invocation_id: &str) -> HookInvocationRow {
    projection
        .snapshot()
        .rows
        .window
        .iter()
        .find_map(|row| match row {
            ConversationRow::HookInvocation(hook) if hook.hook_invocation_id == invocation_id => {
                Some(hook.clone())
            }
            _ => None,
        })
        .expect("hook invocation row")
}

fn workflow_runs(
    projection: &ConversationProjection,
) -> witcode_v4::snapshot::workflow_runs::WorkflowRunsState {
    projection
        .snapshot()
        .workflow_runs
        .clone()
        .expect("workflow runs state")
}

fn workflow_event(
    projection: &mut ConversationProjection,
    seq: &mut i64,
    body: Value,
) -> Vec<ConversationDelta> {
    let before = projection.snapshot().clone();
    let deltas = project(projection, seq, "dynamic_workflow_run_progress", body);
    let applied = apply_conversation_deltas(before, &deltas);
    assert_eq!(
        applied.workflow_runs,
        projection.snapshot().workflow_runs,
        "diff/apply must reproduce the full workflowRuns state"
    );
    deltas
}

fn workflow_delta(deltas: &[ConversationDelta]) -> &ConversationDelta {
    deltas
        .iter()
        .find(|delta| {
            matches!(
                delta,
                ConversationDelta::WorkflowRunUpdated { .. }
                    | ConversationDelta::WorkflowRunRemoved { .. }
            )
        })
        .expect("workflow run delta")
}

#[test]
fn worktree_created_is_staged_until_the_first_turn_then_appended_inline() {
    let mut projection = ConversationProjection::for_session("session-1", "g1");
    let mut seq = 0;

    let staged = project_with_turn(
        &mut projection,
        &mut seq,
        "worktree_created",
        json!({
            "path": "/tmp/wt",
            "sha": "abc123",
            "ref": "feature/x",
            "output": "created"
        }),
        None,
    );
    assert!(staged.is_empty());
    assert!(projection.snapshot().rows.window.is_empty());

    let turn = project(
        &mut projection,
        &mut seq,
        "turn_started",
        json!({
            "input": "hello",
            "turnNumber": 1,
            "inputSource": "real_user",
            "clientId": "client-1",
            "sourceCommandId": "cmd-1",
            "mode": "build",
            "planEnabled": false,
            "inputKind": "sendText"
        }),
    );
    let worktree_index = turn
        .iter()
        .position(|delta| {
            matches!(
                delta,
                ConversationDelta::RowAppended {
                    row: ConversationRow::TimelineMarker(marker)
                } if matches!(marker.marker, TimelineMarkerPayload::WorktreeCreated { .. })
            )
        })
        .expect("flushed worktree marker");
    let header_index = turn
        .iter()
        .position(|delta| {
            matches!(
                delta,
                ConversationDelta::RowAppended {
                    row: ConversationRow::TurnHeader(_)
                }
            )
        })
        .expect("turn header");
    assert!(
        worktree_index < header_index,
        "marker must land at the top of the first turn"
    );
    let marker = projection
        .snapshot()
        .rows
        .window
        .iter()
        .find_map(|row| match row {
            ConversationRow::TimelineMarker(marker) => Some(marker.clone()),
            _ => None,
        })
        .expect("marker row");
    assert_eq!(marker.lane, Some(TimelineMarkerLane::LightBoundary));
    assert_eq!(
        marker.base.entity_id.as_deref(),
        Some("worktree-created:/tmp/wt")
    );
    assert!(matches!(
        &marker.marker,
        TimelineMarkerPayload::WorktreeCreated { path, sha, reference, output }
            if path == "/tmp/wt"
                && sha == "abc123"
                && reference.as_deref() == Some("feature/x")
                && output == "created"
    ));

    project(
        &mut projection,
        &mut seq,
        "worktree_created",
        json!({ "path": "/tmp/wt2", "sha": "def456", "output": "created later" }),
    );
    let marker = projection
        .snapshot()
        .rows
        .window
        .iter()
        .rev()
        .find_map(|row| match row {
            ConversationRow::TimelineMarker(marker)
                if matches!(marker.marker, TimelineMarkerPayload::WorktreeCreated { .. }) =>
            {
                Some(marker.clone())
            }
            _ => None,
        })
        .expect("second marker");
    assert_eq!(marker.lane, Some(TimelineMarkerLane::TurnTailBoundary));
    assert!(matches!(
        &marker.marker,
        TimelineMarkerPayload::WorktreeCreated { reference, .. } if reference.is_none()
    ));
}

#[test]
fn file_change_summaries_are_attributed_by_message_id_and_move_forward_only() {
    let mut projection = ConversationProjection::for_session("session-1", "g1");
    let mut seq = 0;
    start_turn(&mut projection, &mut seq);
    project(
        &mut projection,
        &mut seq,
        "model_streaming",
        json!({ "kind": "text_start", "assistantMessageId": "assistant-1" }),
    );

    let deltas = project(
        &mut projection,
        &mut seq,
        "checkpoint_created",
        json!({
            "targetMessageId": "assistant-1",
            "fileChanges": {
                "version": 1,
                "files": 2,
                "additions": 5,
                "deletions": 1,
                "discontinuous": true
            }
        }),
    );
    assert!(matches!(
        deltas[0],
        ConversationDelta::RowUpserted {
            row: ConversationRow::TurnHeader(_)
        }
    ));
    let changes = turn_header(&projection).file_changes.expect("file changes");
    assert_eq!(changes.version, Some(1));
    assert_eq!(changes.files, 2.0);
    assert_eq!(changes.additions, 5.0);
    assert_eq!(changes.deletions, 1.0);
    assert_eq!(changes.discontinuous, Some(true));
    assert_eq!(changes.state, Some(FileChangesState::Active));

    // Same or older version, and zero-file summaries, never move the header.
    assert!(project(
        &mut projection,
        &mut seq,
        "checkpoint_created",
        json!({
            "targetMessageId": "assistant-1",
            "fileChanges": { "version": 1, "files": 3, "additions": 9, "deletions": 9 }
        }),
    )
    .is_empty());
    assert!(project(
        &mut projection,
        &mut seq,
        "checkpoint_created",
        json!({
            "targetMessageId": "assistant-1",
            "fileChanges": { "version": 7, "files": 0, "additions": 9, "deletions": 9 }
        }),
    )
    .is_empty());

    project(
        &mut projection,
        &mut seq,
        "workspace_file_change_summary",
        json!({
            "messageId": "assistant-1",
            "version": 3,
            "files": 1,
            "additions": 2,
            "deletions": 0
        }),
    );
    let changes = turn_header(&projection).file_changes.expect("file changes");
    assert_eq!(changes.version, Some(3));
    assert_eq!(changes.files, 1.0);
    assert_eq!(changes.discontinuous, None);

    // A later rewind marks the header reverted...
    project(
        &mut projection,
        &mut seq,
        "rewind_triggered",
        json!({
            "scope": "workspace",
            "reason": "file_summary_rewind",
            "targetMessageId": "assistant-1"
        }),
    );
    let changes = turn_header(&projection).file_changes.expect("file changes");
    assert_eq!(changes.state, Some(FileChangesState::Reverted));

    // ...and a late summary updates the numbers but never reopens it.
    project(
        &mut projection,
        &mut seq,
        "workspace_file_change_summary",
        json!({
            "messageId": "assistant-1",
            "version": 4,
            "files": 4,
            "additions": 7,
            "deletions": 2
        }),
    );
    let changes = turn_header(&projection).file_changes.expect("file changes");
    assert_eq!(changes.version, Some(4));
    assert_eq!(changes.files, 4.0);
    assert_eq!(changes.state, Some(FileChangesState::Reverted));

    // A summary for a message the projection never saw is ignored.
    assert!(project(
        &mut projection,
        &mut seq,
        "workspace_file_change_summary",
        json!({ "messageId": "missing", "version": 9, "files": 1, "additions": 1, "deletions": 1 }),
    )
    .is_empty());
}

#[test]
fn conversation_rewind_truncates_rows_and_clears_message_and_hook_indexes() {
    let mut projection = ConversationProjection::for_session("session-1", "g1");
    let mut seq = 0;
    start_turn(&mut projection, &mut seq);
    let header_row_id = turn_header(&projection).base.row_id;

    project(
        &mut projection,
        &mut seq,
        "hook_run_started",
        json!({
            "hookInvocationId": "inv-1",
            "hookRunId": "run-1",
            "hookCount": 1,
            "hookIndex": 0,
            "hookEventName": "PreToolUse",
            "descriptor": { "clientVisible": true, "sourceKind": "project", "commandDisplay": "node check.js" }
        }),
    );
    project(
        &mut projection,
        &mut seq,
        "hook_run_completed",
        json!({
            "hookInvocationId": "inv-1",
            "hookRunId": "run-1",
            "hookCount": 1,
            "hookIndex": 0,
            "hookEventName": "PreToolUse"
        }),
    );
    assert_eq!(
        hook_row(&projection, "inv-1").state,
        HookRunState::Completed
    );
    project(
        &mut projection,
        &mut seq,
        "model_streaming",
        json!({ "kind": "text_start", "assistantMessageId": "assistant-1" }),
    );

    // Not an applied rewind: no branch cut and no legacy createdMessageId.
    assert!(project(
        &mut projection,
        &mut seq,
        "rewind_triggered",
        json!({
            "scope": "conversation",
            "targetMessageId": "assistant-1"
        }),
    )
    .is_empty());
    assert!(!projection.snapshot().rows.window.is_empty());

    let removed = project(
        &mut projection,
        &mut seq,
        "rewind_triggered",
        json!({
            "scope": "conversation",
            "branchGeneration": 2,
            "branchCutAfterMessageId": "assistant-1",
            "targetMessageId": "assistant-1"
        }),
    );
    let removed_row_id = removed
        .iter()
        .find_map(|delta| match delta {
            ConversationDelta::RowRemoved { from_row_id } => Some(*from_row_id),
            _ => None,
        })
        .expect("row removal delta");
    assert_eq!(removed_row_id, header_row_id);
    assert!(projection.snapshot().rows.window.is_empty());

    // The removed assistant message no longer anchors file changes.
    assert!(project(
        &mut projection,
        &mut seq,
        "workspace_file_change_summary",
        json!({ "messageId": "assistant-1", "version": 1, "files": 1, "additions": 1, "deletions": 1 }),
    )
    .is_empty());

    // Late lifecycle events for a rewound hook are tombstoned.
    assert!(project(
        &mut projection,
        &mut seq,
        "hook_run_completed",
        json!({
            "hookInvocationId": "inv-1",
            "hookRunId": "run-1",
            "hookCount": 1,
            "hookIndex": 0,
            "hookEventName": "PreToolUse"
        }),
    )
    .is_empty());
}

#[test]
fn streaming_tool_ledger_completes_only_deferred_rows() {
    let mut projection = ConversationProjection::for_session("session-1", "g1");
    let mut seq = 0;
    start_turn(&mut projection, &mut seq);

    project(
        &mut projection,
        &mut seq,
        "tool_call_scheduled",
        json!({ "toolCallId": "call-deferred", "toolName": "DeferredToolCall", "input": {} }),
    );
    let row = projection
        .snapshot()
        .rows
        .window
        .iter()
        .find_map(|row| match row {
            ConversationRow::ToolCall(tool) if tool.tool_call_id == "call-deferred" => {
                Some(tool.clone())
            }
            _ => None,
        })
        .expect("deferred row");
    assert_eq!(row.tool_name, "DeferredToolCall");
    let row_id = row.base.row_id;

    let deltas = project(
        &mut projection,
        &mut seq,
        "streaming_tool_ledger_updated",
        json!({
            "status": "tool_call_closed",
            "toolCallId": "call-deferred",
            "toolName": "Read",
            "input": { "path": "a.ts" }
        }),
    );
    assert!(matches!(
        deltas[0],
        ConversationDelta::RowUpserted {
            row: ConversationRow::ToolCall(_)
        }
    ));
    let updated = projection
        .snapshot()
        .rows
        .window
        .iter()
        .find_map(|row| match row {
            ConversationRow::ToolCall(tool) if tool.tool_call_id == "call-deferred" => {
                Some(tool.clone())
            }
            _ => None,
        })
        .expect("updated row");
    assert_eq!(updated.base.row_id, row_id);
    assert_eq!(updated.tool_name, "Read");
    assert_eq!(updated.input, Some(json!({ "path": "a.ts" })));
    assert_eq!(updated.input_text, "{\"path\":\"a.ts\"}");

    // Not closed, mirrored subagents, the wrapper name itself, and non-deferred rows are
    // all ignored.
    assert!(project(
        &mut projection,
        &mut seq,
        "streaming_tool_ledger_updated",
        json!({
            "status": "tool_call_open",
            "toolCallId": "call-deferred",
            "toolName": "Bash",
            "input": { "command": "ls" }
        }),
    )
    .is_empty());
    assert!(project(
        &mut projection,
        &mut seq,
        "streaming_tool_ledger_updated",
        json!({
            "status": "tool_call_closed",
            "source": "subagent",
            "toolCallId": "call-deferred",
            "toolName": "Bash",
            "input": { "command": "ls" }
        }),
    )
    .is_empty());
    assert!(project(
        &mut projection,
        &mut seq,
        "streaming_tool_ledger_updated",
        json!({
            "status": "tool_call_closed",
            "toolCallId": "call-deferred",
            "toolName": "DeferredToolCall",
            "input": {}
        }),
    )
    .is_empty());

    project(
        &mut projection,
        &mut seq,
        "tool_call_scheduled",
        json!({ "toolCallId": "call-real", "toolName": "Read", "input": { "path": "b.ts" } }),
    );
    assert!(project(
        &mut projection,
        &mut seq,
        "streaming_tool_ledger_updated",
        json!({
            "status": "tool_call_closed",
            "toolCallId": "call-real",
            "toolName": "Bash",
            "input": { "command": "ls" }
        }),
    )
    .is_empty());
}

#[test]
fn session_start_hooks_stage_until_a_real_turn_and_then_flush() {
    let mut projection = ConversationProjection::for_session("session-1", "g1");
    let mut seq = 0;

    project_with_turn(
        &mut projection,
        &mut seq,
        "hook_run_started",
        json!({
            "hookInvocationId": "inv-start",
            "hookRunId": "run-start",
            "hookCount": 1,
            "hookIndex": 0,
            "hookEventName": "SessionStart",
            "descriptor": {
                "clientVisible": true,
                "sourceKind": "project",
                "commandDisplay": "node session.js"
            }
        }),
        None,
    );
    project_with_turn(
        &mut projection,
        &mut seq,
        "hook_run_completed",
        json!({
            "hookInvocationId": "inv-start",
            "hookRunId": "run-start",
            "hookCount": 1,
            "hookIndex": 0,
            "hookEventName": "SessionStart"
        }),
        None,
    );
    assert!(projection.snapshot().rows.window.is_empty());

    start_turn(&mut projection, &mut seq);
    let row = hook_row(&projection, "inv-start");
    assert_eq!(row.state, HookRunState::Completed);
    assert_eq!(row.hook_event_name, HookEventName::SessionStart);
    assert_eq!(row.lane, HookInvocationLane::AssistantWork);
    assert_eq!(row.hook_count, 1);
    assert_eq!(row.executions.len(), 1);
    let execution = &row.executions[0];
    assert_eq!(execution.hook_run_id, "run-start");
    assert_eq!(execution.state, HookRunState::Completed);
    assert_eq!(execution.outcome, Some(HookOutcome::Success));
    assert_eq!(execution.source_kind, HookSourceKind::Project);
    // startedAt falls back to the first event's timestamp; endedAt is the completion event.
    assert_eq!(execution.started_at, 5_001);
    assert_eq!(execution.ended_at, Some(5_002));
    assert_eq!(execution.duration_ms, Some(1.0));
    assert!(row.ended_at.is_some());
}

#[test]
fn hook_lifecycle_maps_states_and_blocked_prompt_errors() {
    let mut projection = ConversationProjection::for_session("session-1", "g1");
    let mut seq = 0;
    start_turn(&mut projection, &mut seq);

    project(
        &mut projection,
        &mut seq,
        "hook_run_started",
        json!({
            "hookInvocationId": "inv-tool",
            "hookRunId": "run-tool",
            "hookCount": 2,
            "hookIndex": 0,
            "hookEventName": "PreToolUse",
            "startedAt": 1_000,
            "descriptor": {
                "clientVisible": true,
                "sourceKind": "user",
                "commandDisplay": "python ./check.py --strict",
                "pluginName": "guard"
            }
        }),
    );
    let started = hook_row(&projection, "inv-tool");
    assert_eq!(started.state, HookRunState::Running);
    assert_eq!(started.lane, HookInvocationLane::ToolBefore);
    assert_eq!(
        started.executions[0].display_name,
        "guard · python · check.py"
    );
    assert_eq!(started.executions[0].did_execute, true);
    assert_eq!(started.executions[0].started_at, 1_000);

    project(
        &mut projection,
        &mut seq,
        "hook_run_failed",
        json!({
            "hookInvocationId": "inv-tool",
            "hookRunId": "run-tool",
            "hookCount": 2,
            "hookIndex": 0,
            "hookEventName": "PreToolUse",
            "durationMs": 250,
            "outcome": "timed_out"
        }),
    );
    let failed = hook_row(&projection, "inv-tool");
    // hookCount is 2, so the invocation stays running until every run settles.
    assert_eq!(failed.state, HookRunState::Running);
    assert_eq!(failed.executions[0].state, HookRunState::Failed);
    assert_eq!(failed.executions[0].outcome, Some(HookOutcome::TimedOut));
    assert_eq!(failed.executions[0].duration_ms, Some(250.0));
    // A second run of the same invocation keeps the aggregate running until hookCount is met.
    // Each additional run must introduce itself with a visible descriptor.
    project(
        &mut projection,
        &mut seq,
        "hook_run_started",
        json!({
            "hookInvocationId": "inv-tool",
            "hookRunId": "run-tool-2",
            "hookCount": 2,
            "hookIndex": 1,
            "hookEventName": "PreToolUse",
            "descriptor": { "clientVisible": true, "sourceKind": "project" }
        }),
    );
    project(
        &mut projection,
        &mut seq,
        "hook_run_completed",
        json!({
            "hookInvocationId": "inv-tool",
            "hookRunId": "run-tool-2",
            "hookCount": 2,
            "hookIndex": 1,
            "hookEventName": "PreToolUse"
        }),
    );
    let completed = hook_row(&projection, "inv-tool");
    // All runs settled; a failed run makes the invocation aggregate failed.
    assert_eq!(completed.state, HookRunState::Failed);
    assert_eq!(completed.executions.len(), 2);
    assert_eq!(completed.executions[1].hook_index, 1);
    assert_eq!(completed.executions[1].display_name, "Hook #2");

    // Replaying the completion with the same event timestamp keeps the row byte-stable.
    let before = hook_row(&projection, "inv-tool");
    let replay = SessionEvent::new(
        format!("evt-{seq}-replay"),
        "session-1",
        Some("turn-1".to_string()),
        "hook_run_completed",
        5_000 + seq,
        seq,
        json!({
            "hookInvocationId": "inv-tool",
            "hookRunId": "run-tool-2",
            "hookCount": 2,
            "hookIndex": 1,
            "hookEventName": "PreToolUse"
        }),
    );
    let _ = project_event(&mut projection, replay);
    assert_eq!(hook_row(&projection, "inv-tool"), before);

    // UserPromptSubmit blocked after actually executing projects a visible input error.
    project(
        &mut projection,
        &mut seq,
        "hook_run_started",
        json!({
            "hookInvocationId": "inv-prompt",
            "hookRunId": "run-prompt",
            "hookCount": 1,
            "hookIndex": 0,
            "hookEventName": "UserPromptSubmit",
            "descriptor": { "clientVisible": true, "sourceKind": "project", "commandDisplay": "sh gate.sh" }
        }),
    );
    project(
        &mut projection,
        &mut seq,
        "hook_run_blocked",
        json!({
            "hookInvocationId": "inv-prompt",
            "hookRunId": "run-prompt",
            "hookCount": 1,
            "hookIndex": 0,
            "hookEventName": "UserPromptSubmit",
            "blockReason": "do not touch prod",
            "stderrPreview": "policy: prod is frozen"
        }),
    );
    let blocked = hook_row(&projection, "inv-prompt");
    assert_eq!(blocked.state, HookRunState::Completed);
    assert_eq!(blocked.executions[0].outcome, Some(HookOutcome::Blocked));
    assert_eq!(
        blocked.executions[0].block_reason.as_deref(),
        Some("do not touch prod")
    );
    let last_error = projection
        .control()
        .last_error
        .as_ref()
        .expect("hook block error");
    assert_eq!(last_error.code, "fault.runtime.hookBlocked");
    assert_eq!(
        last_error.message,
        "hooks_prompt_block: policy: prod is frozen"
    );
    assert_eq!(
        last_error.detail.as_deref(),
        Some("Hook block reason: do not touch prod\nHook error: policy: prod is frozen")
    );

    // A first event without a visible descriptor is not a product fact.
    assert!(project(
        &mut projection,
        &mut seq,
        "hook_run_started",
        json!({
            "hookInvocationId": "inv-hidden",
            "hookRunId": "run-hidden",
            "hookCount": 1,
            "hookIndex": 0,
            "hookEventName": "PostToolUse",
            "descriptor": { "clientVisible": false, "sourceKind": "project" }
        }),
    )
    .is_empty());
}

#[test]
fn hook_run_progress_keeps_the_run_running_and_validates_payloads() {
    let mut projection = ConversationProjection::for_session("session-1", "g1");
    let mut seq = 0;
    start_turn(&mut projection, &mut seq);

    // Invalid envelopes are ignored before any row is created.
    assert!(project(
        &mut projection,
        &mut seq,
        "hook_run_progress",
        json!({
            "hookInvocationId": "inv-progress",
            "hookCount": 0,
            "hookIndex": 0,
            "hookEventName": "PreToolUse",
            "descriptor": { "clientVisible": true, "sourceKind": "project" }
        }),
    )
    .is_empty());
    // A new run requires a visible descriptor with a non-internal source kind.
    assert!(project(
        &mut projection,
        &mut seq,
        "hook_run_progress",
        json!({
            "hookInvocationId": "inv-progress",
            "hookRunId": "run-progress",
            "hookCount": 1,
            "hookIndex": 0,
            "hookEventName": "PreToolUse"
        }),
    )
    .is_empty());
    assert!(project(
        &mut projection,
        &mut seq,
        "hook_run_progress",
        json!({
            "hookInvocationId": "inv-progress",
            "hookRunId": "run-progress",
            "hookCount": 1,
            "hookIndex": 0,
            "hookEventName": "PreToolUse",
            "descriptor": { "clientVisible": true, "sourceKind": "internal" }
        }),
    )
    .is_empty());

    project(
        &mut projection,
        &mut seq,
        "hook_run_started",
        json!({
            "hookInvocationId": "inv-progress",
            "hookRunId": "run-progress",
            "hookCount": 1,
            "hookIndex": 0,
            "hookEventName": "PreToolUse",
            "startedAt": 1_000,
            "descriptor": {
                "clientVisible": true,
                "sourceKind": "project",
                "commandDisplay": "node a.js"
            }
        }),
    );

    let deltas = project(
        &mut projection,
        &mut seq,
        "hook_run_progress",
        json!({
            "hookInvocationId": "inv-progress",
            "hookRunId": "run-progress",
            "hookCount": 1,
            "hookIndex": 0,
            "hookEventName": "PreToolUse",
            "durationMs": 120
        }),
    );
    assert!(matches!(
        deltas[0],
        ConversationDelta::RowUpserted {
            row: ConversationRow::HookInvocation(_)
        }
    ));
    let row = hook_row(&projection, "inv-progress");
    assert_eq!(row.state, HookRunState::Running);
    assert_eq!(row.ended_at, None);
    assert_eq!(row.started_at, 1_000);
    let execution = &row.executions[0];
    assert_eq!(execution.state, HookRunState::Running);
    assert_eq!(execution.outcome, None);
    assert_eq!(execution.ended_at, None);
    assert_eq!(execution.started_at, 1_000);
    assert_eq!(execution.duration_ms, Some(120.0));
    assert_eq!(execution.did_execute, true);
    assert_eq!(execution.display_name, "node · a.js");
    assert_eq!(execution.source_kind, HookSourceKind::Project);

    // Replaying the same progress event is idempotent at the row level.
    let before = hook_row(&projection, "inv-progress");
    project(
        &mut projection,
        &mut seq,
        "hook_run_progress",
        json!({
            "hookInvocationId": "inv-progress",
            "hookRunId": "run-progress",
            "hookCount": 1,
            "hookIndex": 0,
            "hookEventName": "PreToolUse",
            "durationMs": 120
        }),
    );
    assert_eq!(hook_row(&projection, "inv-progress"), before);

    project(
        &mut projection,
        &mut seq,
        "hook_run_completed",
        json!({
            "hookInvocationId": "inv-progress",
            "hookRunId": "run-progress",
            "hookCount": 1,
            "hookIndex": 0,
            "hookEventName": "PreToolUse"
        }),
    );
    let completed = hook_row(&projection, "inv-progress");
    assert_eq!(completed.state, HookRunState::Completed);
    assert_eq!(completed.executions[0].outcome, Some(HookOutcome::Success));
    assert!(completed.executions[0].ended_at.is_some());
    assert!(completed.executions[0].duration_ms.is_some());
}

#[test]
fn latest_file_changes_tracks_the_newest_non_empty_summary_and_rewind() {
    let mut projection = ConversationProjection::for_session("session-1", "g1");
    let mut seq = 0;
    start_turn(&mut projection, &mut seq);
    project(
        &mut projection,
        &mut seq,
        "model_streaming",
        json!({ "kind": "text_start", "assistantMessageId": "assistant-1" }),
    );

    let before = projection.snapshot().clone();
    let deltas = project(
        &mut projection,
        &mut seq,
        "workspace_file_change_summary",
        json!({
            "messageId": "assistant-1",
            "version": 1,
            "files": 2,
            "additions": 3,
            "deletions": 1
        }),
    );
    let applied = apply_conversation_deltas(before, &deltas);
    assert_eq!(
        applied.latest_file_changes,
        projection.snapshot().latest_file_changes
    );
    let latest = projection
        .snapshot()
        .latest_file_changes
        .clone()
        .expect("latest file changes");
    assert_eq!(latest.base.turn_id, "turn-1");
    assert_eq!(latest.file_changes.as_ref().map(|c| c.files), Some(2.0));
    assert!(deltas.iter().any(|delta| matches!(
        delta,
        ConversationDelta::StateUpdated { patch } if patch.latest_file_changes.is_some()
    )));

    // Malformed summaries never move the header or the latest pointer.
    for bad in [
        json!({ "messageId": "assistant-1", "version": 2, "files": -1, "additions": 0, "deletions": 0 }),
        json!({ "messageId": "assistant-1", "version": 2, "files": 1.5, "additions": 0, "deletions": 0 }),
        json!({ "messageId": "assistant-1", "version": -1, "files": 2, "additions": 0, "deletions": 0 }),
    ] {
        assert!(project(
            &mut projection,
            &mut seq,
            "workspace_file_change_summary",
            bad
        )
        .is_empty());
    }

    // A later turn without file changes does not clear the pointer.
    project_with_turn(
        &mut projection,
        &mut seq,
        "turn_started",
        json!({
            "input": "second",
            "turnNumber": 2,
            "inputSource": "real_user",
            "clientId": "client-2",
            "sourceCommandId": "cmd-2",
            "mode": "build",
            "planEnabled": false,
            "inputKind": "sendText",
            "messageId": "user-2"
        }),
        Some("turn-2"),
    );
    assert_eq!(
        projection
            .snapshot()
            .latest_file_changes
            .as_ref()
            .map(|h| h.base.turn_id.as_str()),
        Some("turn-1")
    );
    project_with_turn(
        &mut projection,
        &mut seq,
        "model_streaming",
        json!({ "kind": "text_start", "assistantMessageId": "assistant-2" }),
        Some("turn-2"),
    );
    project_with_turn(
        &mut projection,
        &mut seq,
        "workspace_file_change_summary",
        json!({
            "messageId": "assistant-2",
            "version": 1,
            "files": 5,
            "additions": 8,
            "deletions": 2
        }),
        Some("turn-2"),
    );
    assert_eq!(
        projection
            .snapshot()
            .latest_file_changes
            .as_ref()
            .map(|h| h.base.turn_id.as_str()),
        Some("turn-2")
    );

    // Rewinding to before the second turn recomputes the pointer from the remaining rows.
    let before = projection.snapshot().clone();
    let deltas = project_with_turn(
        &mut projection,
        &mut seq,
        "rewind_triggered",
        json!({
            "scope": "conversation",
            "branchGeneration": 1,
            "branchCutAfterMessageId": "assistant-2",
            "targetMessageId": "assistant-2"
        }),
        Some("turn-2"),
    );
    let applied = apply_conversation_deltas(before, &deltas);
    assert_eq!(
        applied.latest_file_changes,
        projection.snapshot().latest_file_changes
    );
    let latest = projection
        .snapshot()
        .latest_file_changes
        .clone()
        .expect("rewound latest file changes");
    assert_eq!(latest.base.turn_id, "turn-1");
    assert_eq!(latest.file_changes.as_ref().map(|c| c.files), Some(2.0));
}

#[test]
fn session_resumed_clears_pending_hooks_and_fails_running_ones() {
    let mut projection = ConversationProjection::for_session("session-1", "g1");
    let mut seq = 0;
    start_turn(&mut projection, &mut seq);

    project(
        &mut projection,
        &mut seq,
        "hook_run_started",
        json!({
            "hookInvocationId": "inv-running",
            "hookRunId": "run-running",
            "hookCount": 1,
            "hookIndex": 0,
            "hookEventName": "PreToolUse",
            "startedAt": 1_000,
            "descriptor": { "clientVisible": true, "sourceKind": "project" }
        }),
    );
    project_with_turn(
        &mut projection,
        &mut seq,
        "hook_run_started",
        json!({
            "hookInvocationId": "inv-pending",
            "hookRunId": "run-pending",
            "hookCount": 1,
            "hookIndex": 0,
            "hookEventName": "SessionStart",
            "descriptor": { "clientVisible": true, "sourceKind": "project" }
        }),
        None,
    );

    let resumed_at = 5_000 + seq + 1;
    let deltas = project(
        &mut projection,
        &mut seq,
        "session_resumed",
        json!({ "directory": "/tmp", "interruptedToolCount": 1, "messageCount": 1, "partCount": 1 }),
    );
    assert!(deltas.iter().any(|delta| matches!(
        delta,
        ConversationDelta::RowUpserted {
            row: ConversationRow::HookInvocation(_)
        }
    )));
    let row = hook_row(&projection, "inv-running");
    assert_eq!(row.state, HookRunState::Failed);
    assert_eq!(row.ended_at, Some(resumed_at));
    assert_eq!(row.executions[0].state, HookRunState::Failed);
    assert_eq!(row.executions[0].outcome, Some(HookOutcome::Cancelled));
    assert_eq!(row.executions[0].ended_at, Some(resumed_at));
    assert!(!projection.unhandled_event_types.contains("session_resumed"));

    // The staged SessionStart hook belonged to the old epoch and is never flushed.
    project_with_turn(
        &mut projection,
        &mut seq,
        "turn_started",
        json!({
            "input": "after resume",
            "turnNumber": 2,
            "inputSource": "real_user",
            "clientId": "client-2",
            "sourceCommandId": "cmd-2",
            "mode": "build",
            "planEnabled": false,
            "inputKind": "sendText"
        }),
        Some("turn-2"),
    );
    assert!(!projection.snapshot().rows.window.iter().any(|row| {
        matches!(
            row,
            ConversationRow::HookInvocation(hook) if hook.hook_invocation_id == "inv-pending"
        )
    }));
}

#[test]
fn session_forked_marks_only_the_child_timeline() {
    let mut parent = ConversationProjection::for_session("session-1", "g1");
    let mut seq = 0;
    assert!(project(
        &mut parent,
        &mut seq,
        "session_forked",
        json!({
            "originalSessionId": "session-1",
            "forkedSessionId": "session-child",
            "targetMessageId": "message-1",
            "forkPoint": 0
        }),
    )
    .is_empty());
    assert!(parent.snapshot().rows.window.is_empty());

    let mut child = ConversationProjection::for_session("session-child", "g1");
    let deltas = project_event(
        &mut child,
        SessionEvent::new(
            "evt-fork-child".to_string(),
            "session-child",
            None,
            "session_forked",
            5_010,
            10,
            json!({
                "originalSessionId": "session-1",
                "forkedSessionId": "session-child",
                "targetMessageId": "message-1",
                "forkPoint": 0
            }),
        ),
    );
    assert!(deltas.iter().any(|delta| matches!(
        delta,
        ConversationDelta::RowAppended {
            row: ConversationRow::TimelineMarker(_)
        }
    )));
    let marker = child
        .snapshot()
        .rows
        .window
        .iter()
        .find_map(|row| match row {
            ConversationRow::TimelineMarker(marker) => Some(marker.clone()),
            _ => None,
        })
        .expect("fork marker");
    assert_eq!(marker.lane, Some(TimelineMarkerLane::TurnTailBoundary));
    assert_eq!(
        marker.base.entity_id.as_deref(),
        Some("fork:session-1:message-1")
    );
    assert!(matches!(
        &marker.marker,
        TimelineMarkerPayload::ForkNotice {
            parent_session_id,
            parent_row_id
        } if parent_session_id == "session-1" && *parent_row_id == 0.0
    ));

    // Missing targetMessageId uses the "unknown" entity suffix but still 0 row id.
    let mut child_unknown = ConversationProjection::for_session("session-child", "g1");
    project_event(
        &mut child_unknown,
        SessionEvent::new(
            "evt-fork-child-unknown".to_string(),
            "session-child",
            None,
            "session_forked",
            5_011,
            11,
            json!({ "originalSessionId": "session-1", "forkPoint": 0 }),
        ),
    );
    let marker = child_unknown
        .snapshot()
        .rows
        .window
        .iter()
        .find_map(|row| match row {
            ConversationRow::TimelineMarker(marker) => Some(marker.clone()),
            _ => None,
        })
        .expect("fork marker without target");
    assert_eq!(
        marker.base.entity_id.as_deref(),
        Some("fork:session-1:unknown")
    );
    assert!(!child_unknown
        .unhandled_event_types
        .contains("session_forked"));
}

fn run_started_event(sequence: i64) -> Value {
    json!({
        "runId": "run-1",
        "toolCallId": "call-wf",
        "sequence": sequence,
        "eventType": "run-started",
        "payload": {
            "caps": { "maxConcurrency": 4 },
            "concurrencyCeiling": 2,
            "resumedFrom": "run-0",
            "subagentModel": "provider/model$high"
        }
    })
}

#[test]
fn dynamic_workflow_progress_reduces_and_diffs_the_full_run_state() {
    let mut projection = ConversationProjection::for_session("session-1", "g1");
    let mut seq = 0;

    let birth = workflow_event(&mut projection, &mut seq, run_started_event(1));
    match workflow_delta(&birth) {
        ConversationDelta::WorkflowRunUpdated {
            run_id,
            revision,
            run: Some(run),
            actors,
            nodes,
            ..
        } => {
            assert_eq!(run_id, "run-1");
            assert_eq!(*revision, 1.0);
            assert_eq!(run.get("runId"), Some(&json!("run-1")));
            assert_eq!(run.get("status"), Some(&json!("running")));
            assert_eq!(
                run.get("usage"),
                Some(&json!({ "spentTokens": 0, "nodesUsed": 0 }))
            );
            assert!(actors.is_none());
            assert!(nodes.is_none());
        }
        other => panic!("unexpected birth delta: {other:?}"),
    }
    let state = workflow_runs(&projection);
    assert_eq!(state.revision, 1);
    assert_eq!(state.runs.len(), 1);
    let run = &state.runs[0];
    assert_eq!(run.status, WorkflowRunStatus::Running);
    assert_eq!(run.tool_call_id.as_deref(), Some("call-wf"));
    assert_eq!(run.resumed_from.as_deref(), Some("run-0"));
    assert_eq!(run.subagent_model.as_deref(), Some("provider/model$high"));
    assert_eq!(run.concurrency_ceiling, Some(2));
    let concurrency = run.concurrency.as_ref().expect("run concurrency");
    assert_eq!(concurrency.cap, 2);
    assert_eq!(concurrency.ceiling, 2);
    assert_eq!(concurrency.limit, Some(4));

    // Exact replay of the same event/sequence is a semantic no-op.
    let replay = SessionEvent::new(
        "evt-1-replay".to_string(),
        "session-1",
        Some("turn-1".to_string()),
        "dynamic_workflow_run_progress",
        5_001,
        1,
        run_started_event(1),
    );
    assert!(project_event(&mut projection, replay).is_empty());
    assert_eq!(workflow_runs(&projection).revision, 1);

    workflow_event(
        &mut projection,
        &mut seq,
        json!({
            "runId": "run-1",
            "sequence": 2,
            "eventType": "actor-created",
            "actorSessionId": "child-session-1",
            "payload": {
                "actor": { "siteId": "actor#1", "ordinal": 0 },
                "name": "reader",
                "phaseName": "collect",
                "model": "provider/small"
            }
        }),
    );
    {
        let state = workflow_runs(&projection);
        let actor = &state.runs[0].actors[0];
        assert_eq!(actor.site_id, "actor#1");
        assert_eq!(actor.name.as_deref(), Some("reader"));
        assert_eq!(actor.phase_name.as_deref(), Some("collect"));
        assert_eq!(actor.session_id.as_deref(), Some("child-session-1"));
        assert_eq!(actor.model.as_deref(), Some("provider/small"));
        assert_eq!(actor.status, WorkflowRunActorStatus::Waiting);
    }
    workflow_event(
        &mut projection,
        &mut seq,
        json!({
            "runId": "run-1",
            "sequence": 3,
            "eventType": "node-queued",
            "payload": {
                "instance": { "siteId": "node#1", "ordinal": 0 },
                "actor": { "siteId": "actor#1", "ordinal": 0 },
                "kind": "ask",
                "phaseName": "collect",
                "instructionsHead": "summarize the repo"
            }
        }),
    );
    {
        let state = workflow_runs(&projection);
        let node = &state.runs[0].nodes[0];
        assert_eq!(node.site_id, "node#1");
        assert_eq!(node.kind, Some(WorkflowRunNodeKind::Ask));
        assert_eq!(node.phase, WorkflowRunNodePhase::Queued);
        assert_eq!(node.actor_site_id.as_deref(), Some("actor#1"));
        assert_eq!(node.actor_ordinal, Some(0));
        assert_eq!(node.phase_name.as_deref(), Some("collect"));
        assert_eq!(
            node.instructions_head.as_deref(),
            Some("summarize the repo")
        );
        assert_eq!(state.runs[0].usage.nodes_used, 0);
    }
    workflow_event(
        &mut projection,
        &mut seq,
        json!({
            "runId": "run-1",
            "sequence": 4,
            "eventType": "node-dispatched",
            "payload": {
                "instance": { "siteId": "node#1", "ordinal": 0 },
                "actor": { "siteId": "actor#1", "ordinal": 0 },
                "actorName": "reader",
                "actorPhaseName": "collect"
            }
        }),
    );
    workflow_event(
        &mut projection,
        &mut seq,
        json!({
            "runId": "run-1",
            "sequence": 5,
            "eventType": "node-executing",
            "payload": { "instance": { "siteId": "node#1", "ordinal": 0 } }
        }),
    );
    {
        let state = workflow_runs(&projection);
        assert_eq!(
            state.runs[0].nodes[0].phase,
            WorkflowRunNodePhase::Executing
        );
        assert_eq!(state.runs[0].usage.nodes_used, 1);
        assert_eq!(
            state.runs[0].actors[0].status,
            WorkflowRunActorStatus::Running
        );
    }
    workflow_event(
        &mut projection,
        &mut seq,
        json!({
            "runId": "run-1",
            "sequence": 6,
            "eventType": "node-progress",
            "payload": {
                "instance": { "siteId": "node#1", "ordinal": 0 },
                "turn": 2,
                "toolCalls": 3,
                "lastTool": { "name": "Read", "target": "src/lib.rs" }
            }
        }),
    );
    {
        let node = &workflow_runs(&projection).runs[0].nodes[0];
        assert_eq!(node.turn, Some(2));
        assert_eq!(node.tool_calls, Some(3));
        let last_tool = node.last_tool.as_ref().expect("last tool");
        assert_eq!(last_tool.name, "Read");
        assert_eq!(last_tool.target.as_deref(), Some("src/lib.rs"));
    }
    workflow_event(
        &mut projection,
        &mut seq,
        json!({
            "runId": "run-1",
            "sequence": 7,
            "eventType": "node-settled",
            "payload": {
                "instance": { "siteId": "node#1", "ordinal": 0 },
                "outcome": "ok"
            }
        }),
    );
    {
        let state = workflow_runs(&projection);
        assert_eq!(state.runs[0].nodes[0].phase, WorkflowRunNodePhase::Settled);
        assert_eq!(
            state.runs[0].nodes[0].outcome,
            Some(WorkflowRunNodeOutcome::Ok)
        );
        assert_eq!(
            state.runs[0].actors[0].status,
            WorkflowRunActorStatus::Completed
        );
    }

    workflow_event(
        &mut projection,
        &mut seq,
        json!({
            "runId": "run-1",
            "sequence": 8,
            "eventType": "artifact-published",
            "payload": {
                "artifact": {
                    "id": "artifact-1",
                    "kind": "markdown",
                    "version": 3,
                    "title": "Report",
                    "contentType": "text/markdown",
                    "bytes": 42,
                    "primary": true
                }
            }
        }),
    );
    workflow_event(
        &mut projection,
        &mut seq,
        json!({
            "runId": "run-1",
            "sequence": 9,
            "eventType": "report",
            "payload": {
                "instance": { "siteId": "report#1", "ordinal": 0 },
                "item": { "finding": "ok" },
                "artifactId": "artifact-1"
            }
        }),
    );
    workflow_event(
        &mut projection,
        &mut seq,
        json!({
            "runId": "run-1",
            "sequence": 10,
            "eventType": "report",
            "payload": {
                "instance": { "siteId": "report#2", "ordinal": 0 },
                "item": "second",
                "artifactId": "artifact-1"
            }
        }),
    );
    {
        let state = workflow_runs(&projection);
        let reports = state.runs[0].reports.as_ref().expect("reports");
        assert_eq!(reports.len(), 2);
        assert_eq!(reports[0].preview, "{\n  \"finding\": \"ok\"\n}");
        assert_eq!(reports[1].preview, "second");
        let artifacts = state.runs[0].artifacts.as_ref().expect("artifacts");
        assert_eq!(artifacts.len(), 1);
        assert_eq!(artifacts[0].id, "artifact-1");
        assert_eq!(artifacts[0].kind, WorkflowRunArtifactKind::Markdown);
        assert_eq!(artifacts[0].version, 3);
        assert_eq!(artifacts[0].title.as_deref(), Some("Report"));
        assert_eq!(artifacts[0].bytes, Some(42));
        assert_eq!(artifacts[0].primary, Some(true));
        // Both report instances are first sightings tagged with the same artifact.
        assert_eq!(artifacts[0].item_count, Some(2));
    }

    workflow_event(
        &mut projection,
        &mut seq,
        json!({
            "runId": "run-1",
            "sequence": 11,
            "eventType": "usage-updated",
            "payload": { "spentTokens": 123 }
        }),
    );
    assert_eq!(workflow_runs(&projection).runs[0].usage.spent_tokens, 123);

    workflow_event(
        &mut projection,
        &mut seq,
        json!({
            "runId": "run-1",
            "sequence": 12,
            "eventType": "escalation-raised",
            "payload": {
                "qid": "q-1",
                "question": "which branch?",
                "context": "two candidates",
                "actor": { "siteId": "actor#1", "ordinal": 0 },
                "actorName": "reader",
                "askedAt": 111
            }
        }),
    );
    {
        let state = workflow_runs(&projection);
        let pending = state.runs[0]
            .pending_questions
            .as_ref()
            .expect("pending questions");
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].qid, "q-1");
        assert_eq!(pending[0].question, "which branch?");
        assert_eq!(pending[0].actor_site_id.as_deref(), Some("actor#1"));
        assert_eq!(pending[0].asked_at, Some(111));
    }
    workflow_event(
        &mut projection,
        &mut seq,
        json!({
            "runId": "run-1",
            "sequence": 13,
            "eventType": "escalation-resolved",
            "payload": { "qid": "q-1" }
        }),
    );
    assert!(workflow_runs(&projection).runs[0]
        .pending_questions
        .is_none());

    workflow_event(
        &mut projection,
        &mut seq,
        json!({
            "runId": "run-1",
            "sequence": 14,
            "eventType": "phase-entered",
            "payload": { "name": "collect", "ordinal": 2 }
        }),
    );
    {
        let state = workflow_runs(&projection);
        let phases = state.runs[0].phases.as_ref().expect("phases");
        assert_eq!(phases.len(), 1);
        assert_eq!(phases[0].name, "collect");
        assert_eq!(phases[0].rounds, 2);
        assert_eq!(state.runs[0].current_phase.as_deref(), Some("collect"));
    }
    workflow_event(
        &mut projection,
        &mut seq,
        json!({
            "runId": "run-1",
            "sequence": 15,
            "eventType": "run-launched",
            "payload": {
                "phaseNames": ["collect", "verify"],
                "phaseAlongside": [[1], []],
                "holes": [1]
            }
        }),
    );
    {
        let state = workflow_runs(&projection);
        assert_eq!(
            state.runs[0].phase_names.as_deref(),
            Some(&["collect".to_string(), "verify".to_string()][..])
        );
        assert_eq!(state.runs[0].phase_alongside, Some(vec![vec![1], vec![]]));
        assert_eq!(state.runs[0].phase_holes, Some(vec![1]));
    }

    workflow_event(
        &mut projection,
        &mut seq,
        json!({
            "runId": "run-1",
            "sequence": 16,
            "eventType": "hole-reached",
            "payload": {
                "instance": { "siteId": "hole#deadbeef", "ordinal": 0 },
                "name": "verify",
                "type": "Plan",
                "prompt": "what should happen here?",
                "reachedAt": 123.9
            }
        }),
    );
    workflow_event(
        &mut projection,
        &mut seq,
        json!({
            "runId": "run-1",
            "sequence": 17,
            "eventType": "hole-reached",
            "payload": {
                "instance": { "siteId": "hole#cafebabe", "ordinal": 0 },
                "name": "verify",
                "prompt": "still waiting"
            }
        }),
    );
    {
        let state = workflow_runs(&projection);
        let holes = state.runs[0].holes.as_ref().expect("holes");
        assert_eq!(holes.len(), 2);
        assert_eq!(holes[0].state, WorkflowRunHoleState::Waiting);
        assert_eq!(holes[0].hole_type.as_deref(), Some("Plan"));
        assert_eq!(holes[0].since, Some(123));
        assert_eq!(holes[0].prompt.as_deref(), Some("what should happen here?"));
    }

    workflow_event(
        &mut projection,
        &mut seq,
        json!({
            "runId": "run-1",
            "sequence": 18,
            "eventType": "hole-filled",
            "payload": {
                "siteId": "hole#deadbeef",
                "filledAt": 456,
                "filledBy": "main-agent",
                "phaseNames": ["collect", "verify", "verify-filled"],
                "holes": []
            }
        }),
    );
    {
        let state = workflow_runs(&projection);
        let holes = state.runs[0].holes.as_ref().expect("holes");
        assert_eq!(holes.len(), 2);
        assert_eq!(holes[0].state, WorkflowRunHoleState::Filled);
        assert_eq!(holes[0].prompt, None);
        assert_eq!(holes[0].filled_at, Some(456));
        assert_eq!(holes[0].filled_by.as_deref(), Some("main-agent"));
        assert_eq!(
            state.runs[0].phase_names.as_deref(),
            Some(
                &[
                    "collect".to_string(),
                    "verify".to_string(),
                    "verify-filled".to_string()
                ][..]
            )
        );
        // The old "alongside" table is shifted past the insertion point, and the new
        // holes table is empty.
        assert_eq!(
            state.runs[0].phase_alongside,
            Some(vec![vec![1], vec![], vec![]])
        );
        assert_eq!(state.runs[0].phase_holes, None);
    }

    workflow_event(
        &mut projection,
        &mut seq,
        json!({
            "runId": "run-1",
            "sequence": 19,
            "eventType": "run-settled",
            "payload": {
                "status": "stopped",
                "stopReason": "superseded",
                "supersededBy": "run-2",
                "resumable": true,
                "error": { "message": "superseded by revision" }
            }
        }),
    );
    {
        let state = workflow_runs(&projection);
        let run = &state.runs[0];
        assert_eq!(run.status, WorkflowRunStatus::Stopped);
        assert_eq!(run.stop_reason, Some(WorkflowRunStopReason::Superseded));
        assert_eq!(run.superseded_by.as_deref(), Some("run-2"));
        assert_eq!(run.resumable, Some(true));
        assert_eq!(run.error.as_deref(), Some("superseded by revision"));
        // Waiting holes die with the run; filled ones stay.
        let holes = run.holes.as_ref().expect("holes");
        assert_eq!(holes.len(), 1);
        assert_eq!(holes[0].state, WorkflowRunHoleState::Filled);
        assert_eq!(run.actors[0].status, WorkflowRunActorStatus::Completed);
    }

    // A stale (below-watermark) event is rejected before it reaches the reducer.
    let stale = SessionEvent::new(
        "evt-stale".to_string(),
        "session-1",
        Some("turn-1".to_string()),
        "dynamic_workflow_run_progress",
        5_003,
        3,
        json!({
            "runId": "run-1",
            "sequence": 3,
            "eventType": "run-started",
            "payload": {}
        }),
    );
    assert!(project_event(&mut projection, stale).is_empty());

    // Synthetic settlement trusts the replay watermark with `<` instead of `<=`.
    let synthetic = SessionEvent::new(
        "evt-synthetic".to_string(),
        "session-1",
        Some("turn-1".to_string()),
        "dynamic_workflow_run_progress",
        5_019,
        19,
        json!({
            "runId": "run-1",
            "sequence": 19,
            "eventType": "run-settled",
            "syntheticSettlement": true,
            "payload": {
                "status": "stopped",
                "stopReason": "superseded",
                "supersededBy": "run-2",
                "resumable": true
            }
        }),
    );
    let synthetic_deltas = project_event(&mut projection, synthetic);
    // Same sequence + same semantic content still correlates to the prior watermark and
    // does not bump the container revision.
    assert!(synthetic_deltas
        .iter()
        .all(|delta| !matches!(delta, ConversationDelta::WorkflowRunUpdated { .. })));
}

#[test]
fn workflow_run_progress_clears_dismissed_activity_and_marks_child_sessions() {
    let mut projection = ConversationProjection::for_session("session-1", "g1");
    let mut seq = 0;
    workflow_event(&mut projection, &mut seq, run_started_event(1));

    let mut snapshot = projection.snapshot().clone();
    snapshot.activity_summary_dismissed = Some(ActivitySummaryDismissed {
        at: 10,
        work_ids: vec!["work-1".to_string()],
        subagent_ids: vec![],
        workflow_run_ids: vec!["run-1".to_string()],
    });
    let mut projection = ConversationProjection::new(snapshot);
    projection.reindex();

    let deltas = workflow_event(
        &mut projection,
        &mut seq,
        json!({
            "runId": "run-1",
            "sequence": 2,
            "eventType": "actor-created",
            "actorSessionId": "child-session-1",
            "payload": {
                "actor": { "siteId": "actor#1", "ordinal": 0 },
                "name": "reader"
            }
        }),
    );
    let dismissal = deltas
        .iter()
        .find_map(|delta| match delta {
            ConversationDelta::StateUpdated { patch } => patch.activity_summary_dismissed.as_ref(),
            _ => None,
        })
        .expect("dismissal patch");
    assert_eq!(dismissal.workflow_run_ids, Vec::<String>::new());
    assert_eq!(dismissal.work_ids, vec!["work-1".to_string()]);
    assert_eq!(
        projection
            .snapshot()
            .activity_summary_dismissed
            .as_ref()
            .expect("dismissed state")
            .workflow_run_ids,
        Vec::<String>::new()
    );
}
