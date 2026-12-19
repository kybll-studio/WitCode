//! Bridge from `witcode-agent` session events to the `witcode-v4` projection
//! event model.
//!
//! Both crates define independent `SessionEvent` shapes. The event type string
//! and payload JSON are already wire-compatible for the projection handlers
//! that exist in `witcode-v4`; the bridge converts timestamps from `chrono` to
//! Unix milliseconds, rebases sequence numbers, and optionally enriches
//! `turn_started` with host-provided intent fields (`mode`, `planEnabled`,
//! `modelSelection`) that the agent payload does not carry.
//!
//! `witcode-agent::runtime::AgentRuntime` starts its per-runtime event sequence
//! at `0`, while a V4 conversation starts at the session snapshot's `seq`. The
//! bridge therefore assigns sequences starting at `snapshot_seq + 1`.

use serde_json::Value;
use witcode_agent::events::{SessionEvent as AgentSessionEvent, SessionEventType};
use witcode_v4::projection::SessionEvent as V4SessionEvent;

use crate::agent::elicitation::{is_ask_user_question_tool, normalize_ask_user_question_input};

/// Stateful converter that assigns consecutive V4 sequence numbers after a
/// conversation snapshot.
pub struct AgentEventBridge {
    next_sequence: i64,
    mode: Option<String>,
    plan_enabled: Option<bool>,
    model_selection: Option<Value>,
    source_command_id: Option<String>,
    /// Validated `BotGroupInputSource` JSON for `turn_started.intent.botGroupSource`.
    /// Only populated when the full V4 schema + `validate()` passed.
    bot_group_source: Option<Value>,
}

impl AgentEventBridge {
    /// Starts assigning sequence numbers after `snapshot_seq` without payload
    /// enrichment (matches the plain agent -> V4 projection path).
    pub fn after_snapshot(snapshot_seq: i64) -> Self {
        Self {
            next_sequence: snapshot_seq + 1,
            mode: None,
            plan_enabled: None,
            model_selection: None,
            source_command_id: None,
            bot_group_source: None,
        }
    }

    /// Creates a bridge for one host turn. `turn_started` events receive the
    /// host's collaboration mode / plan flag / model selection so the V4
    /// projection reflects the actual run configuration.
    pub fn for_turn(
        snapshot_seq: i64,
        mode: &str,
        plan_enabled: bool,
        model_selection: Option<Value>,
    ) -> Self {
        Self::for_turn_with_source(snapshot_seq, mode, plan_enabled, model_selection, None)
    }

    /// Creates a bridge for one host turn whose `turn.started` intent carries
    /// the originating V4 command id (`intent.sourceCommandId`).
    ///
    /// The UI settles optimistic input rows by matching `sourceCommandId`
    /// against the command it submitted; without it the authoritative
    /// `userInput` row is treated as missing and the composer enters an
    /// endless accepted-input recovery loop.
    pub fn for_turn_with_source(
        snapshot_seq: i64,
        mode: &str,
        plan_enabled: bool,
        model_selection: Option<Value>,
        source_command_id: Option<&str>,
    ) -> Self {
        Self::for_turn_with_intent(
            snapshot_seq,
            mode,
            plan_enabled,
            model_selection,
            source_command_id,
            None,
        )
    }

    /// Creates a bridge for one host turn whose `turn.started` intent also
    /// carries a **validated** `botGroupSource` (full V4 `BotGroupInputSource`
    /// schema + `validate()`). Invalid/incomplete JSON must be passed as `None`
    /// so the projected snapshot stays deserializable (fail-closed).
    pub fn for_turn_with_intent(
        snapshot_seq: i64,
        mode: &str,
        plan_enabled: bool,
        model_selection: Option<Value>,
        source_command_id: Option<&str>,
        bot_group_source: Option<Value>,
    ) -> Self {
        Self {
            next_sequence: snapshot_seq + 1,
            mode: Some(mode.to_string()),
            plan_enabled: Some(plan_enabled),
            model_selection,
            source_command_id: source_command_id
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_string),
            bot_group_source,
        }
    }

    pub fn next_sequence(&self) -> i64 {
        self.next_sequence
    }

    /// Explicitly resets the next sequence number (for resync after replay).
    pub fn set_next_sequence(&mut self, next_sequence: i64) {
        self.next_sequence = next_sequence;
    }

    /// Converts one agent event and advances the sequence counter.
    pub fn convert(&mut self, event: &AgentSessionEvent) -> V4SessionEvent {
        let sequence_number = self.next_sequence;
        self.next_sequence += 1;
        self.convert_with_sequence(event, sequence_number)
    }

    fn convert_with_sequence(
        &self,
        event: &AgentSessionEvent,
        sequence_number: i64,
    ) -> V4SessionEvent {
        let mut payload = event.payload.clone();
        // `AskUserQuestion` option objects only carry `label`/`description`/
        // `preview`; the V4 `UserInputOptionPayload` requires `value`. Add
        // `value = label` so the projection keeps the structured `questions`
        // (and the renderer shows the elicitation dialog instead of falling
        // back to a free-text prompt). All schemas and answers stay intact.
        if event.event_type == SessionEventType::PermissionRequested {
            if let Value::Object(object) = &mut payload {
                if object
                    .get("toolName")
                    .and_then(Value::as_str)
                    .is_some_and(is_ask_user_question_tool)
                {
                    if let Some(input) = object.get_mut("input") {
                        *input = normalize_ask_user_question_input(input);
                    }
                }
            }
        }
        if event.event_type == SessionEventType::TurnStarted {
            if let Value::Object(object) = &mut payload {
                // Top-level fields drive V4's `config.mode` / `config.planEnabled`
                // projection; `intent` drives the user-input row's mode / model.
                if let Some(mode) = &self.mode {
                    object
                        .entry("mode".to_string())
                        .or_insert_with(|| Value::String(mode.clone()));
                }
                if let Some(plan_enabled) = self.plan_enabled {
                    object
                        .entry("planEnabled".to_string())
                        .or_insert_with(|| Value::Bool(plan_enabled));
                }
                if let Some(selection) = &self.model_selection {
                    object
                        .entry("modelSelection".to_string())
                        .or_insert_with(|| selection.clone());
                }
                let intent_value = object
                    .entry("intent".to_string())
                    .or_insert_with(|| Value::Object(serde_json::Map::new()));
                if let Value::Object(intent) = intent_value {
                    if let Some(mode) = &self.mode {
                        intent.insert("mode".to_string(), Value::String(mode.clone()));
                    }
                    if let Some(plan_enabled) = self.plan_enabled {
                        intent.insert("planEnabled".to_string(), Value::Bool(plan_enabled));
                    }
                    if let Some(selection) = &self.model_selection {
                        intent.insert("modelSelection".to_string(), selection.clone());
                    }
                    if let Some(source_command_id) = &self.source_command_id {
                        intent.insert(
                            "sourceCommandId".to_string(),
                            Value::String(source_command_id.clone()),
                        );
                    }
                    if let Some(bot_group_source) = &self.bot_group_source {
                        intent.insert("botGroupSource".to_string(), bot_group_source.clone());
                    }
                }
            }
        }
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
}

/// Converts one agent event using an explicit V4 sequence number.
pub fn convert_with_sequence(event: &AgentSessionEvent, sequence_number: i64) -> V4SessionEvent {
    V4SessionEvent {
        id: event.id.clone(),
        session_id: event.session_id.clone(),
        turn_id: event.turn_id.clone(),
        event_type: event.event_type.as_str().to_string(),
        timestamp: event.timestamp.timestamp_millis(),
        trace_id: event.trace_id.clone(),
        sequence_number,
        payload: event.payload.clone(),
    }
}

/// Converts a batch of agent events with sequences starting at
/// `first_sequence`.
pub fn convert_events(events: &[AgentSessionEvent], first_sequence: i64) -> Vec<V4SessionEvent> {
    events
        .iter()
        .enumerate()
        .map(|(index, event)| convert_with_sequence(event, first_sequence + index as i64))
        .collect()
}
