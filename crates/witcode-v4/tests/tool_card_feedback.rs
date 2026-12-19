//! Tool card feedback projection tests.
//!
//! These use the exact camelCase payload shapes emitted by the agent runtime for
//! Bash and Node REPL (`js`) tool calls, and verify that command input, stdout/stderr,
//! exit status markers, empty results and long-output truncation all reach
//! `ToolCallRow` so the V4 UI can render visible feedback.

use pretty_assertions::assert_eq;
use serde_json::{json, Value};
use witcode_v4::constants::limits;
use witcode_v4::projection::{ConversationProjection, SessionEvent};
use witcode_v4::rows::{ConversationRow, ToolCallRow, ToolCallStatus};
use witcode_v4::snapshot::SessionPhase;

fn project(
    projection: &mut ConversationProjection,
    seq: &mut i64,
    event_type: &str,
    payload: Value,
) -> i64 {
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
    *seq
}

fn start_turn(projection: &mut ConversationProjection, seq: &mut i64) {
    project(
        projection,
        seq,
        "turn_started",
        json!({
            "input": "check tools",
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

fn schedule_running(
    projection: &mut ConversationProjection,
    seq: &mut i64,
    tool_call_id: &str,
    tool_name: &str,
    input: Value,
) {
    project(
        projection,
        seq,
        "tool_call_scheduled",
        json!({
            "toolCallId": tool_call_id,
            "toolName": tool_name,
            "input": input
        }),
    );
    project(
        projection,
        seq,
        "tool_call_started",
        json!({
            "toolCallId": tool_call_id,
            "toolName": tool_name,
            "startedAt": "2026-12-18T10:39:00Z"
        }),
    );
}

fn tool_row(projection: &ConversationProjection, tool_call_id: &str) -> ToolCallRow {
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

#[test]
fn bash_tool_card_projects_input_and_success_output() {
    let mut projection = ConversationProjection::for_session("session-1", "g1");
    let mut seq = 0;
    start_turn(&mut projection, &mut seq);
    let command = "python3 -c \"import PIL; print('PIL', PIL.__version__)\"; which ffmpeg";
    let description = "Check Python PIL, ffmpeg and ImageMagick availability";
    schedule_running(
        &mut projection,
        &mut seq,
        "call-bash-ok",
        "Bash",
        json!({ "command": command, "description": description }),
    );
    let row = tool_row(&projection, "call-bash-ok");
    assert_eq!(row.status, ToolCallStatus::Running);
    assert_eq!(
        row.input,
        Some(json!({ "command": command, "description": description }))
    );
    assert!(row.input_text.contains(description));

    let content = "PIL 10.4.0\n/usr/bin/ffmpeg\n/usr/bin/convert";
    project(
        &mut projection,
        &mut seq,
        "tool_call_result",
        json!({
            "toolCallId": "call-bash-ok",
            "result": {
                "success": true,
                "content": content
            }
        }),
    );
    let row = tool_row(&projection, "call-bash-ok");
    assert_eq!(row.status, ToolCallStatus::Success);
    let output = row.output.expect("tool output");
    assert_eq!(output.text, content);
    assert!(output.truncated.is_none());
    assert!(row.error.is_none());
}

#[test]
fn bash_nonzero_exit_and_stderr_stay_in_output() {
    let mut projection = ConversationProjection::for_session("session-1", "g1");
    let mut seq = 0;
    start_turn(&mut projection, &mut seq);
    schedule_running(
        &mut projection,
        &mut seq,
        "call-bash-fail",
        "Bash",
        json!({ "command": "echo PY_OK; echo ERR_LINE >&2; exit 2" }),
    );
    let content = "PY_OK\nERR_LINE\n<exit_code>2</exit_code>";
    // The Bash handler contract keeps `success: true` for a command that ran and exited
    // non-zero; the exit code marker travels in the visible output text.
    project(
        &mut projection,
        &mut seq,
        "tool_call_result",
        json!({
            "toolCallId": "call-bash-fail",
            "result": {
                "success": true,
                "content": content
            }
        }),
    );
    let row = tool_row(&projection, "call-bash-fail");
    assert_eq!(row.status, ToolCallStatus::Success);
    let output = row.output.expect("tool output");
    assert_eq!(output.text, content);
    assert!(output.text.contains("PY_OK"));
    assert!(output.text.contains("ERR_LINE"));
    assert!(output.text.ends_with("<exit_code>2</exit_code>"));
}

#[test]
fn bash_spawn_error_output_is_preserved() {
    let mut projection = ConversationProjection::for_session("session-1", "g1");
    let mut seq = 0;
    start_turn(&mut projection, &mut seq);
    schedule_running(
        &mut projection,
        &mut seq,
        "call-bash-spawn",
        "Bash",
        json!({
            "command": "python3 -c \"import PIL; print('PIL', PIL.__version__)\"",
            "description": "Check Python PIL"
        }),
    );
    let content = "Failed to start shell `bash`: program not found";
    project(
        &mut projection,
        &mut seq,
        "tool_call_result",
        json!({
            "toolCallId": "call-bash-spawn",
            "result": { "success": true, "content": content }
        }),
    );
    let row = tool_row(&projection, "call-bash-spawn");
    let output = row.output.expect("tool output");
    assert_eq!(output.text, content);
    assert!(output.text.contains("Failed to start shell"));
}

#[test]
fn empty_tool_result_keeps_output_object_for_no_output_feedback() {
    let mut projection = ConversationProjection::for_session("session-1", "g1");
    let mut seq = 0;
    start_turn(&mut projection, &mut seq);
    schedule_running(
        &mut projection,
        &mut seq,
        "call-bash-empty",
        "Bash",
        json!({ "command": "true" }),
    );
    project(
        &mut projection,
        &mut seq,
        "tool_call_result",
        json!({
            "toolCallId": "call-bash-empty",
            "result": { "success": true, "content": "" }
        }),
    );
    let row = tool_row(&projection, "call-bash-empty");
    assert_eq!(row.status, ToolCallStatus::Success);
    let output = row.output.expect("output object exists even when empty");
    assert_eq!(output.text, "");
    assert!(output.truncated.is_none());
}

#[test]
fn failed_tool_result_projects_error_and_output() {
    let mut projection = ConversationProjection::for_session("session-1", "g1");
    let mut seq = 0;
    start_turn(&mut projection, &mut seq);
    schedule_running(
        &mut projection,
        &mut seq,
        "call-bash-error",
        "Bash",
        json!({ "command": "cat missing.txt" }),
    );
    project(
        &mut projection,
        &mut seq,
        "tool_call_result",
        json!({
            "toolCallId": "call-bash-error",
            "result": {
                "success": false,
                "content": "cat: missing.txt: No such file or directory",
                "error": { "type": "fault.toolFailed", "message": "cat failed" }
            }
        }),
    );
    let row = tool_row(&projection, "call-bash-error");
    assert_eq!(row.status, ToolCallStatus::Error);
    let error = row.error.expect("tool error");
    assert_eq!(error.message, "cat failed");
    let output = row.output.expect("failure output preserved");
    assert!(output.text.contains("missing.txt"));
}

#[test]
fn long_tool_output_is_head_tail_truncated_with_reference() {
    let mut projection = ConversationProjection::for_session("session-1", "g1");
    let mut seq = 0;
    start_turn(&mut projection, &mut seq);
    schedule_running(
        &mut projection,
        &mut seq,
        "call-bash-long",
        "Bash",
        json!({ "command": "seq 1 50000" }),
    );
    let head = "H".repeat(40_000);
    let middle = "M".repeat(1_000);
    let tail = "T".repeat(40_000);
    let content = format!("{head}{middle}{tail}");
    project(
        &mut projection,
        &mut seq,
        "tool_call_result",
        json!({
            "toolCallId": "call-bash-long",
            "result": { "success": true, "content": content }
        }),
    );
    let row = tool_row(&projection, "call-bash-long");
    let output = row.output.expect("tool output");
    let truncated = output.truncated.expect("truncation metadata");
    assert_eq!(truncated.total_bytes as usize, content.len());
    assert_eq!(truncated.reference, "tool-output/call-bash-long");
    assert!(output
        .text
        .starts_with(&"H".repeat(limits::TOOL_OUTPUT_FINAL_HEAD_BYTES)));
    assert!(output
        .text
        .ends_with(&"T".repeat(limits::TOOL_OUTPUT_FINAL_TAIL_BYTES)));
    assert!(output.text.contains("\n…\n"));
    assert!(!output.text.contains(&middle));
    assert!(output.text.len() < content.len());
}

#[test]
fn js_tool_card_projects_title_code_and_multiline_output() {
    let mut projection = ConversationProjection::for_session("session-1", "g1");
    let mut seq = 0;
    start_turn(&mut projection, &mut seq);
    let code =
        "const fs = await importModule('fs');\nconsole.log('fs ok:', typeof fs.writeFileSync);";
    let title = "检查 REPL 的文件与 zlib 能力";
    schedule_running(
        &mut projection,
        &mut seq,
        "call-js-ok",
        "js",
        json!({ "code": code, "title": title }),
    );
    let content = "fs ok: function\nzlib ok: function\ncwd C:\\Users\\demo\\workspace\n";
    project(
        &mut projection,
        &mut seq,
        "tool_call_result",
        json!({
            "toolCallId": "call-js-ok",
            "result": { "success": true, "content": content }
        }),
    );
    let row = tool_row(&projection, "call-js-ok");
    assert_eq!(row.status, ToolCallStatus::Success);
    assert_eq!(row.input, Some(json!({ "code": code, "title": title })));
    assert_eq!(row.output.expect("output").text, content);
}

#[test]
fn tool_result_outside_running_turn_is_not_projected() {
    let mut projection = ConversationProjection::for_session("session-1", "g1");
    let deltas = projection.project_event(&SessionEvent::new(
        "evt-orphan".to_string(),
        "session-1".to_string(),
        Some("turn-1".to_string()),
        "tool_call_result",
        5_001,
        0,
        json!({
            "toolCallId": "call-orphan",
            "result": { "success": true, "content": "late output" }
        }),
    ));
    assert!(deltas.is_empty());
    assert!(matches!(
        projection.snapshot().control.phase,
        SessionPhase::Draft
    ));
    assert!(projection.snapshot().rows.window.is_empty());
}
