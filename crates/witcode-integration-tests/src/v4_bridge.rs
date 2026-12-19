//! Bridge from `witcode-agent` session events to the `witcode-v4` projection
//! event model.
//!
//! Both crates define independent `SessionEvent` shapes. The event type string
//! and payload JSON are already wire-compatible for the projection handlers
//! that exist in `witcode-v4`; the bridge converts timestamps from `chrono` to
//! Unix milliseconds and rebases sequence numbers.
//!
//! `witcode-agent::runtime::AgentRuntime` starts its per-runtime event sequence at
//! `0`, while a V4 conversation starts at the session snapshot's `seq`. The
//! bridge therefore assigns sequences starting at `snapshot_seq + 1`.

use witcode_agent::events::SessionEvent as AgentSessionEvent;
use witcode_v4::projection::SessionEvent as V4SessionEvent;

/// Stateful converter that assigns consecutive V4 sequence numbers after a
/// conversation snapshot.
pub struct AgentEventBridge {
    next_sequence: i64,
}

impl AgentEventBridge {
    /// Start assigning sequence numbers after `snapshot_seq`.
    pub fn after_snapshot(snapshot_seq: i64) -> Self {
        Self {
            next_sequence: snapshot_seq + 1,
        }
    }

    pub fn next_sequence(&self) -> i64 {
        self.next_sequence
    }

    /// Convert one agent event and advance the sequence counter.
    pub fn convert(&mut self, event: &AgentSessionEvent) -> V4SessionEvent {
        let sequence_number = self.next_sequence;
        self.next_sequence += 1;
        convert_with_sequence(event, sequence_number)
    }
}

/// Convert an agent event using an explicit V4 sequence number.
pub fn convert_with_sequence(event: &AgentSessionEvent, sequence_number: i64) -> V4SessionEvent {
    let payload = if event.event_type.as_str() == "turn_started" {
        enrich_turn_started_payload(&event.payload)
    } else {
        event.payload.clone()
    };
    V4SessionEvent {
        id: event.id.clone(),
        session_id: event.session_id.clone(),
        turn_id: event.turn_id.clone(),
        event_type: event.event_type.as_str().to_string(),
        timestamp: event.timestamp.timestamp_millis(),
        trace_id: event.trace_id.clone(),
        sequence_number,
        payload,
    }
}

/// Enrich the `witcode-agent` `TurnStartedPayload` into the shape the V4 projection
/// consumes (upstream `session.events.ts` `TurnStartedPayload` + `intent` object).
///
/// The agent runtime payload lacks the upstream `intent` object and the top-level
/// `inputSource`/`inputVisibility`/`executionKind` fields:
/// - `inputSource` defaults to `"real_user"`, `inputVisibility` to `"user-visible"`,
///   `executionKind` to `"agent"` (the upstream normalizer defaults).
/// - `intent.kind` defaults to `"sendText"` and `intent.text` to `payload.input`.
/// - `mode`/`planEnabled` have no source in the agent payload (`AgentConfig` is not
///   visible to the bridge), so safe defaults `"build"` / `false` are applied; host
///   callers that know the real collaboration mode can pre-populate them in the event.
/// - `sourceCommandId`/`clientId` have no trustworthy source in the agent event, so
///   they are left absent instead of being fabricated (`inputId` is still mirrored to
///   `intent.sourceCommandId` when present, matching the upstream fallback).
/// - Agent `TurnAttachment` entries (`filename`/`mimeType`/`sizeBytes`/`path`) are
///   normalized into V4 `TurnAttachmentMeta` (`fileName`/`mime`/`bytes`/`ref`).
fn enrich_turn_started_payload(payload: &serde_json::Value) -> serde_json::Value {
    use serde_json::{json, Value};

    let Some(object) = payload.as_object() else {
        return payload.clone();
    };
    let mut next = object.clone();
    let input = object.get("input").and_then(Value::as_str).unwrap_or("");
    let existing_intent = object.get("intent").and_then(Value::as_object).cloned();
    let mut intent = existing_intent.clone().unwrap_or_default();

    if let Some(attachments) = object.get("attachments").and_then(Value::as_array) {
        let normalized: Vec<Value> = attachments
            .iter()
            .filter_map(normalize_attachment_meta)
            .collect();
        if normalized.is_empty() {
            next.remove("attachments");
        } else {
            next.insert("attachments".to_string(), Value::Array(normalized));
        }
    }

    let input_kind = intent
        .get("kind")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .or_else(|| object.get("inputKind").and_then(Value::as_str))
        .map(|kind| {
            if kind == "sendGoalCommand" {
                "sendGoalCommand"
            } else {
                "sendText"
            }
        })
        .unwrap_or("sendText");
    intent
        .entry("text".to_string())
        .or_insert_with(|| json!(input));
    intent
        .entry("kind".to_string())
        .or_insert_with(|| json!(input_kind));

    let mode = intent
        .get("mode")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .or_else(|| object.get("mode").and_then(Value::as_str))
        .unwrap_or("build")
        .to_string();
    let plan_enabled = intent
        .get("planEnabled")
        .and_then(Value::as_bool)
        .or_else(|| object.get("planEnabled").and_then(Value::as_bool))
        .unwrap_or(mode == "plan");
    next.entry("mode".to_string())
        .or_insert_with(|| json!(mode.clone()));
    next.entry("planEnabled".to_string())
        .or_insert_with(|| json!(plan_enabled));
    intent
        .entry("mode".to_string())
        .or_insert_with(|| json!(mode));
    intent
        .entry("planEnabled".to_string())
        .or_insert_with(|| json!(plan_enabled));

    for key in [
        "inputOrigin",
        "sourceCommandId",
        "clientId",
        "modelSelection",
        "highspeed",
        "conversationQuotes",
        "botGroupSource",
        "source",
        "provenance",
    ] {
        if !intent.contains_key(key) {
            if let Some(value) = object.get(key).filter(|value| !value.is_null()) {
                intent.insert(key.to_string(), value.clone());
            }
        }
    }
    if !intent.contains_key("sourceCommandId") {
        if let Some(input_id) = object
            .get("inputId")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
        {
            intent.insert("sourceCommandId".to_string(), json!(input_id));
        }
    }
    if !intent.contains_key("attachmentRefs") {
        if let Some(attachments) = next.get("attachments").and_then(Value::as_array) {
            if !attachments.is_empty() {
                intent.insert(
                    "attachmentRefs".to_string(),
                    Value::Array(attachments.clone()),
                );
            }
        }
    }

    next.entry("inputSource".to_string())
        .or_insert_with(|| json!("real_user"));
    next.entry("inputVisibility".to_string())
        .or_insert_with(|| json!("user-visible"));
    next.entry("executionKind".to_string())
        .or_insert_with(|| json!("agent"));
    next.entry("inputKind".to_string())
        .or_insert_with(|| json!(input_kind));
    next.insert("intent".to_string(), Value::Object(intent));
    Value::Object(next)
}

fn normalize_attachment_meta(value: &serde_json::Value) -> Option<serde_json::Value> {
    use serde_json::{json, Value};

    let object = value.as_object()?;
    if object.contains_key("fileName") {
        return Some(value.clone());
    }
    let reference = object
        .get("ref")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .or_else(|| {
            object
                .get("path")
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty())
        });
    let file_name = object
        .get("filename")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
        .or_else(|| {
            reference
                .and_then(|path| path.rsplit(['/', '\\']).next())
                .filter(|name| !name.is_empty())
                .map(str::to_string)
        })
        .or_else(|| {
            object
                .get("type")
                .and_then(Value::as_str)
                .map(|kind| format!("attachment-{kind}"))
        })
        .unwrap_or_else(|| "attachment".to_string());
    let mime = object
        .get("mimeType")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .or_else(|| {
            object
                .get("mime")
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty())
        })
        .map(str::to_string)
        .unwrap_or_else(|| {
            match object.get("type").and_then(Value::as_str) {
                Some("image") => "image/*",
                Some("video") => "video/*",
                Some("pdf") => "application/pdf",
                Some("url") => "text/uri-list",
                _ => "application/octet-stream",
            }
            .to_string()
        });
    let bytes = object
        .get("sizeBytes")
        .and_then(Value::as_u64)
        .map(|value| value as f64)
        .or_else(|| object.get("bytes").and_then(Value::as_f64))
        .or_else(|| {
            object
                .get("content")
                .and_then(Value::as_str)
                .map(|content| content.len() as f64)
        })
        .filter(|bytes| bytes.is_finite() && *bytes >= 0.0)
        .unwrap_or(0.0);
    let mut meta = serde_json::Map::new();
    if let Some(reference) = reference {
        meta.insert("ref".to_string(), json!(reference));
    }
    meta.insert("fileName".to_string(), json!(file_name));
    meta.insert("mime".to_string(), json!(mime));
    meta.insert("bytes".to_string(), json!(bytes));
    if let Some(kind) = object
        .get("sourceKind")
        .and_then(Value::as_str)
        .filter(|kind| matches!(*kind, "clipboard-text" | "topic-history"))
    {
        meta.insert("sourceKind".to_string(), json!(kind));
    }
    if let Some(count) = object
        .get("messageCount")
        .and_then(Value::as_i64)
        .filter(|count| *count >= 0)
    {
        meta.insert("messageCount".to_string(), json!(count));
    }
    Some(Value::Object(meta))
}

/// Convert a batch of agent events with sequences starting at `first_sequence`.
pub fn convert_events(events: &[AgentSessionEvent], first_sequence: i64) -> Vec<V4SessionEvent> {
    events
        .iter()
        .enumerate()
        .map(|(index, event)| convert_with_sequence(event, first_sequence + index as i64))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{json, Value};

    fn agent_event(event_type: &str, payload: Value) -> AgentSessionEvent {
        let value = json!({
            "id": "evt-agent-1",
            "sessionId": "session-1",
            "turnId": "turn-1",
            "type": event_type,
            "timestamp": "2026-01-01T00:00:00Z",
            "traceId": "trace-1",
            "sequenceNumber": 0,
            "payload": payload,
        });
        serde_json::from_value(value).expect("valid agent session event")
    }

    #[test]
    fn turn_started_is_enriched_with_upstream_intent_and_attachment_meta() {
        let event = agent_event(
            "turn_started",
            json!({
                "turnNumber": 1,
                "input": "hello",
                "messageId": "msg-1",
                "inputId": "input-1",
                "attachments": [{
                    "type": "file",
                    "path": "C:/tmp/a.txt",
                    "filename": "a.txt",
                    "mimeType": "text/plain",
                    "sizeBytes": 12,
                    "sourceKind": "clipboard-text",
                    "messageCount": 2
                }]
            }),
        );
        let converted = convert_with_sequence(&event, 7);
        assert_eq!(converted.sequence_number, 7);
        assert_eq!(converted.event_type, "turn_started");
        let payload = &converted.payload;
        assert_eq!(payload["inputSource"], "real_user");
        assert_eq!(payload["inputVisibility"], "user-visible");
        assert_eq!(payload["executionKind"], "agent");
        assert_eq!(payload["mode"], "build");
        assert_eq!(payload["planEnabled"], false);
        assert_eq!(payload["intent"]["kind"], "sendText");
        assert_eq!(payload["intent"]["text"], "hello");
        assert_eq!(payload["intent"]["mode"], "build");
        assert_eq!(payload["intent"]["planEnabled"], false);
        assert_eq!(payload["intent"]["sourceCommandId"], "input-1");
        assert!(payload["intent"].get("clientId").is_none());
        assert_eq!(payload["attachments"][0]["fileName"], "a.txt");
        assert_eq!(payload["attachments"][0]["mime"], "text/plain");
        assert_eq!(payload["attachments"][0]["bytes"], 12.0);
        assert_eq!(payload["attachments"][0]["ref"], "C:/tmp/a.txt");
        assert_eq!(payload["intent"]["attachmentRefs"][0]["fileName"], "a.txt");
    }

    #[test]
    fn non_turn_started_and_malformed_payloads_pass_through() {
        let other = agent_event("user_message", json!({ "content": "hello" }));
        let converted = convert_with_sequence(&other, 3);
        assert_eq!(converted.payload, json!({ "content": "hello" }));

        let malformed = agent_event("turn_started", Value::Null);
        let converted = convert_with_sequence(&malformed, 4);
        assert_eq!(converted.payload, Value::Null);
    }
}
