//! Usage observability writes driven by real runtime session events.
//!
//! `handle_agent_session_event` mirrors the event stream to the UI and the V4
//! projection; this module additionally records what actually happened into
//! the `model_usage` / `tool_usage` / `turn_usage` tables read by the settings
//! usage panel. All SQL lives in `witcode-storage`; this file only maps native
//! event payloads to records.
//!
//! Invariants:
//! - no database I/O runs while `self.inner` is locked (records are collected
//!   under the lock, written after it is released);
//! - the usage connection has its own mutex, so it never nests with `inner`;
//! - a failed write only logs a warning and never aborts the turn;
//! - duplicate events (cold restore / replay) are idempotent at the storage
//!   layer.

use std::path::Path;
use std::time::Duration;

use rusqlite::Connection;
use serde_json::Value as Json;
use witcode_agent::events::{SessionEvent as AgentSessionEvent, SessionEventType};
use witcode_storage::sqlite::usage_store::{
    self, ModelUsageRecord, ToolUsageSettlement, ToolUsageStartRecord, TurnUsageSettlement,
    UsageStatus,
};

use crate::service::WitCodeAgentService;

/// One pending usage write. Built while state is locked, applied after the
/// lock is released.
pub(crate) enum UsageWrite {
    Model(Box<ModelUsageRecord>),
    ToolStart(ToolUsageStartRecord),
    ToolSettlement {
        session_id: String,
        tool_call_id: String,
        settlement: ToolUsageSettlement,
    },
    Turn(TurnUsageSettlement),
}

impl WitCodeAgentService {
    /// Applies one usage write on the service-owned connection. Opens the
    /// database lazily on first use and logs (never propagates) failures.
    pub(crate) fn apply_usage_write(&self, write: UsageWrite) {
        let mut guard = self
            .usage_db
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if guard.is_none() {
            match open_usage_connection(&self.paths.session_db_path()) {
                Ok(connection) => *guard = Some(connection),
                Err(error) => {
                    tracing::warn!(
                        target: "witcode.usage",
                        %error,
                        "failed to open session db for usage observability"
                    );
                    return;
                }
            }
        }
        let Some(connection) = guard.as_ref() else {
            return;
        };
        let result = match &write {
            UsageWrite::Model(record) => usage_store::record_model_usage(connection, record),
            UsageWrite::ToolStart(record) => {
                usage_store::upsert_tool_usage_start(connection, record)
            }
            UsageWrite::ToolSettlement {
                session_id,
                tool_call_id,
                settlement,
            } => usage_store::settle_tool_usage(connection, session_id, tool_call_id, settlement)
                .map(|_| ()),
            UsageWrite::Turn(settlement) => usage_store::settle_turn_usage(connection, settlement),
        };
        if let Err(error) = result {
            tracing::warn!(
                target: "witcode.usage",
                %error,
                "failed to record usage observability row"
            );
        }
    }

    /// Maps a turn/tool lifecycle event to a usage write. `turn_started` only
    /// records the in-memory start time (no row is written yet).
    pub(crate) fn usage_write_for_session_event(
        &self,
        event: &AgentSessionEvent,
    ) -> Option<UsageWrite> {
        match event.event_type {
            SessionEventType::TurnStarted => {
                if let Some(turn_id) = non_empty(event.turn_id.as_deref()) {
                    let mut state = self.lock_inner();
                    state.turn_started_at_ms.insert(
                        (event.session_id.clone(), turn_id.to_string()),
                        event.timestamp.timestamp_millis(),
                    );
                }
                None
            }
            SessionEventType::ToolCallStarted => tool_start_write(event),
            SessionEventType::ToolCallResult => tool_settlement_write(event),
            SessionEventType::ToolCallError => tool_error_write(event),
            SessionEventType::TurnComplete => {
                self.turn_settlement_write(event, TurnCompleteOutcome::from_payload(&event.payload))
            }
            SessionEventType::TurnError => {
                let turn_id = non_empty(event.turn_id.as_deref())?.to_string();
                self.clear_model_attempts_for_session(&event.session_id);
                let error = event.payload.get("error");
                let settlement = TurnUsageSettlement {
                    session_id: event.session_id.clone(),
                    turn_id,
                    trace_id: non_empty(Some(event.trace_id.as_str())).map(str::to_string),
                    status: UsageStatus::Error,
                    started_at: self.take_turn_started_at(event),
                    completed_at: event.timestamp.timestamp_millis(),
                    retryable: error
                        .and_then(|error| error.get("retryable"))
                        .and_then(Json::as_bool)
                        .unwrap_or(false),
                    cancelled_by_user: false,
                    context_exceeded: false,
                    error_type: error
                        .and_then(|error| error.get("type"))
                        .and_then(Json::as_str)
                        .map(str::to_string),
                    error_code: error
                        .and_then(|error| error.get("code"))
                        .and_then(Json::as_str)
                        .map(str::to_string),
                };
                Some(UsageWrite::Turn(settlement))
            }
            _ => None,
        }
    }

    fn turn_settlement_write(
        &self,
        event: &AgentSessionEvent,
        outcome: TurnCompleteOutcome,
    ) -> Option<UsageWrite> {
        let turn_id = non_empty(event.turn_id.as_deref())?.to_string();
        self.clear_model_attempts_for_session(&event.session_id);
        Some(UsageWrite::Turn(TurnUsageSettlement {
            session_id: event.session_id.clone(),
            turn_id,
            trace_id: non_empty(Some(event.trace_id.as_str())).map(str::to_string),
            status: outcome.status,
            started_at: self.take_turn_started_at(event),
            completed_at: event.timestamp.timestamp_millis(),
            retryable: false,
            cancelled_by_user: outcome.status == UsageStatus::Cancelled,
            context_exceeded: false,
            error_type: (outcome.status == UsageStatus::Error).then_some(outcome.result_type),
            error_code: None,
        }))
    }

    /// Records the terminal settlement synthesized by
    /// [`WitCodeAgentService::inject_synthetic_turn_terminal`] when a running
    /// turn has no live terminal event.
    pub(crate) fn record_synthetic_turn_settlement(
        &self,
        session_id: &str,
        turn_id: &str,
        completed_at: i64,
        status: UsageStatus,
    ) {
        let started_at = {
            let mut state = self.lock_inner();
            // The synthetic terminal ends the session's turn: drop the retry
            // counters so a later turn cannot inherit them.
            state.model_attempts.retain(|(sid, _), _| sid != session_id);
            state
                .turn_started_at_ms
                .remove(&(session_id.to_string(), turn_id.to_string()))
        };
        self.apply_usage_write(UsageWrite::Turn(TurnUsageSettlement {
            session_id: session_id.to_string(),
            turn_id: turn_id.to_string(),
            trace_id: None,
            status,
            started_at,
            completed_at,
            retryable: false,
            cancelled_by_user: false,
            context_exceeded: false,
            error_type: (status == UsageStatus::Error).then_some("turn_error".to_string()),
            error_code: None,
        }));
    }

    /// Drops the retry counters of a session whose turn just settled. The service
    /// runs at most one turn per session, so no counter can outlive its turn.
    fn clear_model_attempts_for_session(&self, session_id: &str) {
        let mut state = self.lock_inner();
        state.model_attempts.retain(|(sid, _), _| sid != session_id);
    }

    fn take_turn_started_at(&self, event: &AgentSessionEvent) -> Option<i64> {
        let turn_id = non_empty(event.turn_id.as_deref())?;
        let mut state = self.lock_inner();
        state
            .turn_started_at_ms
            .remove(&(event.session_id.clone(), turn_id.to_string()))
    }
}

/// Outcome derived from a `turn_complete` payload's `resultType`.
struct TurnCompleteOutcome {
    status: UsageStatus,
    result_type: String,
}

impl TurnCompleteOutcome {
    fn from_payload(payload: &Json) -> Self {
        let result_type = payload
            .get("resultType")
            .and_then(Json::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .unwrap_or("success")
            .to_string();
        Self {
            status: turn_usage_status(&result_type),
            result_type,
        }
    }
}

/// Maps a `turn_complete.resultType` into a `turn_usage.status`.
pub(crate) fn turn_usage_status(result_type: &str) -> UsageStatus {
    match result_type {
        "cancelled" => UsageStatus::Cancelled,
        other if other.starts_with("error") => UsageStatus::Error,
        _ => UsageStatus::Completed,
    }
}

fn tool_start_write(event: &AgentSessionEvent) -> Option<UsageWrite> {
    let payload = &event.payload;
    let tool_call_id = non_empty(payload.get("toolCallId").and_then(Json::as_str))?.to_string();
    let tool_name = non_empty(payload.get("toolName").and_then(Json::as_str))?.to_string();
    let started_at = timestamp_millis(payload.get("startedAt"))
        .unwrap_or_else(|| event.timestamp.timestamp_millis());
    Some(UsageWrite::ToolStart(ToolUsageStartRecord {
        id: format!("tu_{}_{}", event.session_id, tool_call_id),
        session_id: event.session_id.clone(),
        turn_id: non_empty(event.turn_id.as_deref()).map(str::to_string),
        trace_id: non_empty(Some(event.trace_id.as_str())).map(str::to_string),
        tool_call_id,
        tool_name,
        side_effect_scope: non_empty(payload.get("sideEffectScope").and_then(Json::as_str))
            .map(str::to_string),
        read_only: payload.get("readOnly").and_then(Json::as_bool),
        started_at,
    }))
}

fn tool_settlement_write(event: &AgentSessionEvent) -> Option<UsageWrite> {
    let payload = &event.payload;
    let tool_call_id = non_empty(payload.get("toolCallId").and_then(Json::as_str))?.to_string();
    let result = payload.get("result").filter(|value| value.is_object())?;
    let success = result.get("success").and_then(Json::as_bool)?;
    let status = if success {
        UsageStatus::Completed
    } else {
        UsageStatus::Error
    };
    let error = result.get("error").filter(|value| value.is_object());
    let output_bytes = non_negative_i64(result.get("returnedBytes")).or_else(|| {
        result
            .get("content")
            .and_then(Json::as_str)
            .map(|content| content.len() as i64)
    });
    // `display` is only produced by the browser screenshot renderer; it never
    // carries a shell exit code. The runtime's bash handler puts the real code
    // in the visible content as an `<exit_code>N</exit_code>` marker (and
    // structured tools may expose an `output` object). Read only those real
    // sources; anything else stays NULL rather than being fabricated.
    let exit_code = tool_exit_code(payload, result);
    Some(UsageWrite::ToolSettlement {
        session_id: event.session_id.clone(),
        tool_call_id,
        settlement: ToolUsageSettlement {
            status: Some(status),
            completed_at: event.timestamp.timestamp_millis(),
            duration_ms: non_negative_i64(payload.get("duration")),
            first_output_at: None,
            exit_code,
            output_bytes,
            stdout_bytes: tool_output_bytes(payload, result, "stdoutBytes"),
            stderr_bytes: tool_output_bytes(payload, result, "stderrBytes"),
            truncated: result.get("truncated").and_then(Json::as_bool),
            error_type: error
                .and_then(|error| error.get("type"))
                .and_then(Json::as_str)
                .map(str::to_string),
            error_code: error
                .and_then(|error| error.get("code"))
                .and_then(Json::as_str)
                .map(str::to_string),
            error_message: error
                .and_then(|error| error.get("message"))
                .and_then(Json::as_str)
                .map(str::to_string),
        },
    })
}

fn tool_error_write(event: &AgentSessionEvent) -> Option<UsageWrite> {
    let payload = &event.payload;
    let tool_call_id = non_empty(payload.get("toolCallId").and_then(Json::as_str))?.to_string();
    let error = payload.get("error").filter(|value| value.is_object());
    Some(UsageWrite::ToolSettlement {
        session_id: event.session_id.clone(),
        tool_call_id,
        settlement: ToolUsageSettlement {
            status: Some(UsageStatus::Error),
            completed_at: event.timestamp.timestamp_millis(),
            duration_ms: None,
            first_output_at: None,
            exit_code: None,
            output_bytes: None,
            stdout_bytes: None,
            stderr_bytes: None,
            truncated: None,
            error_type: error
                .and_then(|error| error.get("type"))
                .and_then(Json::as_str)
                .map(str::to_string),
            error_code: error
                .and_then(|error| error.get("code"))
                .and_then(Json::as_str)
                .map(str::to_string),
            error_message: error
                .and_then(|error| error.get("message"))
                .and_then(Json::as_str)
                .map(str::to_string),
        },
    })
}

fn open_usage_connection(path: &Path) -> rusqlite::Result<Connection> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            let _ = std::fs::create_dir_all(parent);
        }
    }
    let connection = Connection::open(path)?;
    connection.busy_timeout(Duration::from_secs(5))?;
    connection.execute_batch("PRAGMA foreign_keys = ON")?;
    usage_store::ensure_usage_schema(&connection)?;
    Ok(connection)
}

fn non_empty(value: Option<&str>) -> Option<&str> {
    value.map(str::trim).filter(|value| !value.is_empty())
}

/// Real shell exit code carried by a `tool_call_result` payload.
///
/// The runtime emits `ToolCallResultPayload { result: ToolResultPayload, .. }`
/// (`crates/witcode-agent/src/runtime.rs`); structured tool outputs may travel
/// under `output` and the bash handler embeds a non-zero code in the visible
/// content marker. `display` is deliberately ignored: it is the browser
/// screenshot renderer's payload, not a process exit code.
fn tool_exit_code(payload: &Json, result: &Json) -> Option<i64> {
    for value in [
        payload.pointer("/output/exitCode"),
        payload.get("exitCode"),
        result.pointer("/output/exitCode"),
        result.get("exitCode"),
    ]
    .into_iter()
    .flatten()
    {
        if let Some(code) = json_i64(value) {
            return Some(code);
        }
    }
    let content = result.get("content").and_then(Json::as_str)?;
    parse_exit_code_marker(content)
}

/// Extracts the `<exit_code>N</exit_code>` marker added by the bash tool.
fn parse_exit_code_marker(content: &str) -> Option<i64> {
    const OPEN: &str = "<exit_code>";
    const CLOSE: &str = "</exit_code>";
    let start = content.rfind(OPEN)? + OPEN.len();
    let rest = &content[start..];
    let end = rest.find(CLOSE)?;
    rest[..end].trim().parse::<i64>().ok()
}

/// Reads a byte counter (`stdoutBytes` / `stderrBytes`) from a structured
/// `output` object or from the payload top level. Absent fields stay NULL.
fn tool_output_bytes(payload: &Json, result: &Json, key: &str) -> Option<i64> {
    let pointer = format!("/output/{key}");
    for value in [
        payload.pointer(&pointer),
        payload.get(key),
        result.pointer(&pointer),
        result.get(key),
    ]
    .into_iter()
    .flatten()
    {
        if let Some(bytes) = non_negative_i64(Some(value)) {
            return Some(bytes);
        }
    }
    None
}

fn json_i64(value: &Json) -> Option<i64> {
    if let Some(number) = value.as_i64() {
        return Some(number);
    }
    value
        .as_u64()
        .map(|number| number.min(i64::MAX as u64) as i64)
}

fn non_negative_i64(value: Option<&Json>) -> Option<i64> {
    let value = value?;
    if let Some(number) = value.as_i64() {
        return (number >= 0).then_some(number);
    }
    if let Some(number) = value.as_u64() {
        return Some(number.min(i64::MAX as u64) as i64);
    }
    None
}

fn timestamp_millis(value: Option<&Json>) -> Option<i64> {
    let value = value?;
    if let Some(number) = value.as_i64() {
        return (number >= 0).then_some(number);
    }
    if let Some(number) = value.as_u64() {
        return Some(number.min(i64::MAX as u64) as i64);
    }
    let text = non_empty(value.as_str())?;
    chrono::DateTime::parse_from_rfc3339(text)
        .ok()
        .map(|parsed| parsed.timestamp_millis())
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Utc;

    fn tool_result_event(payload: Json) -> AgentSessionEvent {
        AgentSessionEvent::from_value(
            "ses-unit",
            Some("turn-1".to_string()),
            SessionEventType::ToolCallResult,
            "trace-unit",
            0,
            Utc::now(),
            payload,
        )
    }

    fn settlement_for(payload: Json) -> ToolUsageSettlement {
        match tool_settlement_write(&tool_result_event(payload)) {
            Some(UsageWrite::ToolSettlement { settlement, .. }) => settlement,
            _ => panic!("expected tool settlement"),
        }
    }

    #[test]
    fn exit_code_and_stream_bytes_come_from_structured_output() {
        let settlement = settlement_for(serde_json::json!({
            "toolCallId": "tool-1",
            "result": {
                "success": true,
                "content": "done",
                "output": {"exitCode": 3, "stdoutBytes": 120, "stderrBytes": 7}
            }
        }));
        assert_eq!(settlement.exit_code, Some(3));
        assert_eq!(settlement.stdout_bytes, Some(120));
        assert_eq!(settlement.stderr_bytes, Some(7));
    }

    #[test]
    fn exit_code_reads_bash_content_marker_but_never_display() {
        let settlement = settlement_for(serde_json::json!({
            "toolCallId": "tool-1",
            "result": {
                "success": true,
                "content": "boom\n<exit_code>2</exit_code>",
                "display": {"exitCode": 9}
            }
        }));
        assert_eq!(settlement.exit_code, Some(2));
        assert_eq!(settlement.stdout_bytes, None);
        assert_eq!(settlement.stderr_bytes, None);
    }

    #[test]
    fn absent_exit_code_fields_stay_null() {
        let settlement = settlement_for(serde_json::json!({
            "toolCallId": "tool-1",
            "result": {
                "success": true,
                "content": "no marker here",
                "display": {"kind": "browser_screenshot", "exitCode": 9}
            }
        }));
        assert_eq!(settlement.exit_code, None);
        assert_eq!(settlement.stdout_bytes, None);
        assert_eq!(settlement.stderr_bytes, None);
    }

    #[test]
    fn exit_code_reads_payload_output_object() {
        let settlement = settlement_for(serde_json::json!({
            "toolCallId": "tool-1",
            "output": {"exitCode": 1, "stdoutBytes": 5},
            "result": {"success": false, "content": "failed"}
        }));
        assert_eq!(settlement.exit_code, Some(1));
        assert_eq!(settlement.stdout_bytes, Some(5));
        assert_eq!(settlement.stderr_bytes, None);
    }
}
