//! Per-turn host implementation of [`SessionStorePort`] (G6).
//!
//! The store exposes the **trusted input intent** of the current turn
//! (`sourceCommandId` + admitted `botGroupSource`) to `ReadTopicResource` and
//! keeps a small in-memory todo list for `TodoRead`/`TodoWrite` (`GoalRead`
//! reports "no goal").
//!
//! ## Deviation from upstream `reader.ts` (explicit)
//!
//! Upstream scans the whole conversation newest-first and may reuse a valid
//! `botGroupSource` from an *older* user input when the latest input is a
//! normal (non bot-group) message. The host store is **per-turn**: `run_turn`
//! constructs it from this turn's `AgentTurnRequest` only, so it never looks
//! back at older turns. A normal user turn therefore reports "no admitted
//! topic authorization" even if an earlier turn carried a bot-group source
//! (stricter than upstream; documented in the WP-2 report).
//!
//! The upstream fail-closed **scan rules** are still implemented for every
//! candidate metadata entry (and exercised by multi-entry tests through
//! [`HostSessionStorePort::from_metadata_entries`]):
//!
//! - canonical `metadata.conversationInputIntent` is the only source when the
//!   key exists — legacy `metadata.inputIntent` is never consulted as fallback;
//! - a candidate whose intent carries a `botGroupSource` key that fails the
//!   identity schema (including `null` or malformed snapshots) stops the scan
//!   immediately (fail-closed, never falls back to an older authorization);
//! - a candidate with both canonical and legacy keys whose canonical intent
//!   fails stops the scan;
//! - a normal input (no `botGroupSource` key, no conflicting legacy key) lets
//!   the scan continue to older candidates;
//! - `input_id` filtering only accepts an intent whose `sourceCommandId`
//!   matches.

use std::collections::HashMap;
use std::sync::Mutex;

use serde_json::{json, Value};
use witcode_tools::{
    validate_topic_input_source, CoreError, SessionStorePort, TodoItem, TopicContextMessage,
    TopicInputBotGroupSource, TopicInputIntent, TopicResourceMessageCount,
};
use witcode_v4::model::BotGroupInputSource;

/// One user-input metadata candidate, ordered newest-first.
#[derive(Debug, Clone)]
enum InputCandidate {
    /// This turn's `botGroupSource` was validated through
    /// `BotGroupInputSource::deserialize + validate()` and mapped strictly.
    Valid {
        source_command_id: String,
        source: TopicInputBotGroupSource,
    },
    /// The turn carried a `botGroupSource` that failed validation/required
    /// authorization fields: the scan stops fail-closed.
    Stop,
    /// Raw `metadata` object (`conversationInputIntent` / `inputIntent` keys),
    /// scanned with the upstream rules.
    Metadata(Value),
}

pub struct HostSessionStorePort {
    session_id: String,
    candidates: Vec<InputCandidate>,
    todos: Mutex<HashMap<String, Vec<TodoItem>>>,
}

impl std::fmt::Debug for HostSessionStorePort {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("HostSessionStorePort")
            .field("session_id", &self.session_id)
            .field("candidates", &self.candidates.len())
            .finish()
    }
}

impl HostSessionStorePort {
    /// Empty per-turn store (no trusted intent, empty todo list).
    pub fn new(session_id: impl Into<String>) -> Self {
        Self {
            session_id: session_id.into(),
            candidates: Vec::new(),
            todos: Mutex::new(HashMap::new()),
        }
    }

    /// Per-turn store built from the turn request.
    ///
    /// `bot_group_source` is validated strictly: it must deserialize into the
    /// V4 `BotGroupInputSource` schema and pass `validate()`, then map into
    /// the minimal authorization projection (which must also pass
    /// `validate_topic_input_source`). Anything invalid produces a `Stop`
    /// candidate so `read_topic_input_intent` returns `Ok(None)` (fail-closed).
    pub fn for_turn(
        session_id: impl Into<String>,
        source_command_id: Option<String>,
        bot_group_source: Option<&Value>,
    ) -> Self {
        let source_command_id = source_command_id
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty());
        let candidates = match (source_command_id, bot_group_source) {
            (None, None) => Vec::new(),
            // Normal input: identity schema fails for lack of `botGroupSource`,
            // and no older inputs exist in the per-turn store.
            (Some(id), None) => vec![InputCandidate::Metadata(json!({
                "conversationInputIntent": { "sourceCommandId": id }
            }))],
            (Some(id), Some(raw)) => match validate_and_map_bot_group_source(raw) {
                Some(source) => vec![InputCandidate::Valid {
                    source_command_id: id,
                    source,
                }],
                // Invalid/malformed botGroupSource: stop fail-closed.
                None => vec![InputCandidate::Stop],
            },
            // A botGroupSource without a trusted sourceCommandId can never be
            // admitted (upstream schema requires `sourceCommandId`).
            (None, Some(_)) => vec![InputCandidate::Stop],
        };
        Self {
            session_id: session_id.into(),
            candidates,
            todos: Mutex::new(HashMap::new()),
        }
    }

    /// Builds a store over raw user-input metadata entries **newest-first**.
    ///
    /// Production turns use [`HostSessionStorePort::for_turn`] (one entry);
    /// this constructor exists to exercise the upstream newest-first scan rules
    /// (canonical-vs-legacy precedence, stop-on-invalid, normal-input skip) in
    /// tests and for embedders that persist per-message intent metadata.
    pub fn from_metadata_entries(
        session_id: impl Into<String>,
        entries_newest_first: Vec<Value>,
    ) -> Self {
        Self {
            session_id: session_id.into(),
            candidates: entries_newest_first
                .into_iter()
                .map(InputCandidate::Metadata)
                .collect(),
            todos: Mutex::new(HashMap::new()),
        }
    }

    pub fn session_id(&self) -> &str {
        &self.session_id
    }
}

impl SessionStorePort for HostSessionStorePort {
    fn read_todos(&self, session_id: &str) -> Result<Vec<TodoItem>, CoreError> {
        let todos = self.todos.lock().unwrap_or_else(|e| e.into_inner());
        Ok(todos.get(session_id).cloned().unwrap_or_default())
    }

    fn update_todos(&self, session_id: &str, todos: Vec<TodoItem>) -> Result<(), CoreError> {
        let mut guard = self.todos.lock().unwrap_or_else(|e| e.into_inner());
        guard.insert(session_id.to_string(), todos);
        Ok(())
    }

    fn read_goal(&self, _session_id: &str) -> Result<Option<Value>, CoreError> {
        // Per-turn store: no persisted goal.
        Ok(None)
    }

    fn read_topic_input_intent(
        &self,
        session_id: &str,
        input_id: Option<&str>,
    ) -> Result<Option<TopicInputIntent>, CoreError> {
        if session_id != self.session_id {
            return Ok(None);
        }
        let filter = input_id.map(str::trim).filter(|value| !value.is_empty());
        for candidate in &self.candidates {
            match candidate {
                InputCandidate::Valid {
                    source_command_id,
                    source,
                } => {
                    if let Some(filter) = filter {
                        if source_command_id != filter {
                            continue;
                        }
                    }
                    return Ok(Some(TopicInputIntent {
                        source_command_id: source_command_id.clone(),
                        bot_group_source: Some(source.clone()),
                    }));
                }
                InputCandidate::Stop => return Ok(None),
                InputCandidate::Metadata(metadata) => match scan_metadata(metadata, filter) {
                    ScanOutcome::Continue => continue,
                    ScanOutcome::Stop => return Ok(None),
                    ScanOutcome::Found(intent) => return Ok(Some(intent)),
                },
            }
        }
        Ok(None)
    }
}

/// Result of scanning one candidate metadata entry.
enum ScanOutcome {
    Continue,
    Stop,
    Found(TopicInputIntent),
}

/// Mirrors upstream `reader.ts:47-63` for one user message's metadata.
fn scan_metadata(metadata: &Value, input_id: Option<&str>) -> ScanOutcome {
    let Some(meta) = metadata.as_object() else {
        return ScanOutcome::Continue;
    };
    let has_canonical = meta.contains_key("conversationInputIntent");
    let legacy_truthy = meta.get("inputIntent").is_some_and(js_truthy);
    // Upstream: `Object.hasOwn(metadata, "conversationInputIntent") ?
    // metadata.conversationInputIntent : metadata?.inputIntent`.
    let intent: Option<&Value> = if has_canonical {
        meta.get("conversationInputIntent")
    } else {
        meta.get("inputIntent")
    };
    let Some(intent) = intent else {
        return ScanOutcome::Continue;
    };
    if let Some(parsed) = parse_topic_identity(intent) {
        if let Some(filter) = input_id {
            if parsed.source_command_id != filter {
                return ScanOutcome::Continue;
            }
        }
        return ScanOutcome::Found(parsed);
    }
    // `identitySchema.safeParse(intent)` failed.
    // `Reflect.has(intent, "botGroupSource")` -> stop immediately (fail-closed).
    if intent
        .as_object()
        .is_some_and(|object| object.contains_key("botGroupSource"))
    {
        return ScanOutcome::Stop;
    }
    // `Object.hasOwn(metadata, "conversationInputIntent") && metadata.inputIntent`
    if has_canonical && legacy_truthy {
        return ScanOutcome::Stop;
    }
    ScanOutcome::Continue
}

/// JavaScript truthiness for the legacy fallback check.
fn js_truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(flag) => *flag,
        Value::Number(number) => number.as_f64().is_some_and(|n| n != 0.0 && !n.is_nan()),
        Value::String(text) => !text.is_empty(),
        Value::Array(_) | Value::Object(_) => true,
    }
}

/// Upstream `identitySchema` (`reader.ts:11-33`): parses one
/// `conversationInputIntent` / `inputIntent` object into the projection.
fn parse_topic_identity(intent: &Value) -> Option<TopicInputIntent> {
    let object = intent.as_object()?;
    let source_command_id = object.get("sourceCommandId")?.as_str()?;
    if source_command_id.is_empty() {
        return None;
    }
    let bot_group_source = parse_identity_bot_group_source(object.get("botGroupSource")?)?;
    Some(TopicInputIntent {
        source_command_id: source_command_id.to_string(),
        bot_group_source: Some(bot_group_source),
    })
}

fn parse_identity_bot_group_source(value: &Value) -> Option<TopicInputBotGroupSource> {
    let object = value.as_object()?;
    let required_string = |key: &str| -> Option<String> {
        let text = object.get(key)?.as_str()?;
        if text.is_empty() {
            return None;
        }
        Some(text.to_string())
    };
    let bot_id = required_string("botId")?;
    let chat_id = required_string("chatId")?;
    let thread_id = required_string("threadId")?;
    let authorization_id = required_string("authorizationId")?;

    let resource_messages = match object.get("topicHistory") {
        None => None,
        Some(Value::Object(history)) => {
            let records = history.get("resourceMessages")?.as_array()?;
            let mut mapped = Vec::with_capacity(records.len());
            for record in records {
                let record = record.as_object()?;
                let message_id = record.get("messageId")?.as_str()?.to_string();
                let count = positive_integer(record.get("count")?)?;
                mapped.push(TopicResourceMessageCount { message_id, count });
            }
            Some(mapped)
        }
        Some(_) => return None,
    };
    let topic_context_messages = match object.get("topicContext") {
        None => None,
        Some(Value::Object(context)) => {
            let messages = context.get("messages")?.as_array()?;
            let mut mapped = Vec::with_capacity(messages.len());
            for message in messages {
                let message = message.as_object()?;
                let id = message.get("id")?.as_str()?.to_string();
                let attachment_count = match message.get("attachments") {
                    None => 0,
                    Some(Value::Array(attachments)) => attachments.len(),
                    Some(_) => return None,
                };
                mapped.push(TopicContextMessage {
                    id,
                    attachment_count,
                });
            }
            Some(mapped)
        }
        Some(_) => return None,
    };
    Some(TopicInputBotGroupSource {
        bot_id,
        chat_id,
        thread_id: Some(thread_id),
        authorization_id: Some(authorization_id),
        resource_messages,
        topic_context_messages,
    })
}

/// `z.number().int().positive()` (accepts integral JSON floats like `1.0`).
fn positive_integer(value: &Value) -> Option<i64> {
    if let Some(integer) = value.as_i64() {
        return (integer > 0).then_some(integer);
    }
    if let Some(unsigned) = value.as_u64() {
        return i64::try_from(unsigned).ok().filter(|value| *value > 0);
    }
    value.as_f64().and_then(|number| {
        if number.is_finite() && number.fract() == 0.0 && number > 0.0 && number <= i64::MAX as f64
        {
            Some(number as i64)
        } else {
            None
        }
    })
}

/// Strictly validates a raw `botGroupSource` against the V4 schema and maps it
/// into the minimal authorization projection.
fn validate_and_map_bot_group_source(raw: &Value) -> Option<TopicInputBotGroupSource> {
    let source: BotGroupInputSource = serde_json::from_value(raw.clone()).ok()?;
    source.validate().ok()?;
    let mapped = map_bot_group_source(&source)?;
    validate_topic_input_source(&mapped).ok()?;
    Some(mapped)
}

fn map_bot_group_source(source: &BotGroupInputSource) -> Option<TopicInputBotGroupSource> {
    let non_blank = |value: &str| !value.trim().is_empty();
    if !non_blank(&source.bot_id) || !non_blank(&source.chat_id) {
        return None;
    }
    let thread_id = source
        .thread_id
        .as_deref()
        .filter(|value| non_blank(value))?;
    let authorization_id = source
        .authorization_id
        .as_deref()
        .filter(|value| non_blank(value))?;
    let resource_messages = source.topic_history.as_ref().map(|history| {
        history
            .resource_messages
            .iter()
            .map(|record| TopicResourceMessageCount {
                message_id: record.message_id.clone(),
                count: record.count,
            })
            .collect::<Vec<_>>()
    });
    let topic_context_messages = match &source.topic_context {
        None => None,
        Some(context) => {
            let messages = context.get("messages")?.as_array()?;
            let mut mapped = Vec::with_capacity(messages.len());
            for message in messages {
                let message = message.as_object()?;
                let id = message.get("id")?.as_str()?.to_string();
                let attachment_count = match message.get("attachments") {
                    None => 0,
                    Some(Value::Array(attachments)) => attachments.len(),
                    Some(_) => return None,
                };
                mapped.push(TopicContextMessage {
                    id,
                    attachment_count,
                });
            }
            Some(mapped)
        }
    };
    Some(TopicInputBotGroupSource {
        bot_id: source.bot_id.clone(),
        chat_id: source.chat_id.clone(),
        thread_id: Some(thread_id.to_string()),
        authorization_id: Some(authorization_id.to_string()),
        resource_messages,
        topic_context_messages,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn full_bot_group_source(topic_history: Option<Value>) -> Value {
        let mut value = json!({
            "botId": "bot-1",
            "provider": "feishu",
            "chatId": "chat-1",
            "threadId": "thread-1",
            "authorizationId": "auth-1",
            "messageId": "m-1",
            "senderId": "sender-1",
            "senderName": "Sender",
        });
        if let Some(history) = topic_history {
            value["topicHistory"] = history;
        }
        value
    }

    fn read_intent(
        store: &HostSessionStorePort,
        session_id: &str,
        input_id: Option<&str>,
    ) -> Option<TopicInputIntent> {
        store
            .read_topic_input_intent(session_id, input_id)
            .expect("in-memory store cannot fail")
    }

    #[test]
    fn for_turn_valid_source_maps_projection() {
        let source = full_bot_group_source(Some(json!({
            "checkpoint": "m-1",
            "hasGap": false,
            "messageCount": 2,
            "resourceMessages": [
                { "messageId": "m-1", "count": 2 }
            ]
        })));
        let store = HostSessionStorePort::for_turn("s-1", Some("cmd-1".into()), Some(&source));
        let intent = read_intent(&store, "s-1", None).expect("intent");
        assert_eq!(intent.source_command_id, "cmd-1");
        let mapped = intent.bot_group_source.expect("bot source");
        assert_eq!(mapped.bot_id, "bot-1");
        assert_eq!(mapped.chat_id, "chat-1");
        assert_eq!(mapped.thread_id.as_deref(), Some("thread-1"));
        assert_eq!(mapped.authorization_id.as_deref(), Some("auth-1"));
        assert_eq!(
            mapped.resource_messages,
            Some(vec![TopicResourceMessageCount {
                message_id: "m-1".into(),
                count: 2
            }])
        );
        assert!(mapped.topic_context_messages.is_none());
        // inputId filter
        assert!(read_intent(&store, "s-1", Some("cmd-1")).is_some());
        assert!(read_intent(&store, "s-1", Some("other")).is_none());
        // other session
        assert!(read_intent(&store, "s-2", None).is_none());
    }

    #[test]
    fn for_turn_empty_topic_history_maps_some_empty_vec() {
        let source = full_bot_group_source(Some(json!({
            "checkpoint": "m-1",
            "hasGap": false,
            "messageCount": 0,
            "resourceMessages": []
        })));
        let store = HostSessionStorePort::for_turn("s-1", Some("cmd-1".into()), Some(&source));
        let intent = read_intent(&store, "s-1", None).expect("intent");
        let mapped = intent.bot_group_source.expect("bot source");
        assert_eq!(mapped.resource_messages, Some(Vec::new()));
        assert!(mapped.topic_context_messages.is_none());
    }

    #[test]
    fn for_turn_topic_context_counts_attachments() {
        let source = json!({
            "botId": "bot-1",
            "provider": "feishu",
            "chatId": "chat-1",
            "threadId": "thread-1",
            "authorizationId": "auth-1",
            "messageId": "m-1",
            "senderId": "sender-1",
            "senderName": "Sender",
            "topicContext": {
                "checkpoint": "m-1",
                "hasGap": false,
                "messages": [
                    { "id": "m-1", "chatId": "chat-1", "threadId": "thread-1", "attachments": [{"a":1}, {"a":2}] },
                    { "id": "m-2", "chatId": "chat-1", "threadId": "thread-1" }
                ]
            }
        });
        let store = HostSessionStorePort::for_turn("s-1", Some("cmd-1".into()), Some(&source));
        let intent = read_intent(&store, "s-1", None).expect("intent");
        let mapped = intent.bot_group_source.expect("bot source");
        assert!(mapped.resource_messages.is_none());
        assert_eq!(
            mapped.topic_context_messages,
            Some(vec![
                TopicContextMessage {
                    id: "m-1".into(),
                    attachment_count: 2
                },
                TopicContextMessage {
                    id: "m-2".into(),
                    attachment_count: 0
                }
            ])
        );
    }

    #[test]
    fn for_turn_rejects_invalid_v4_source() {
        // topicHistory without threadId -> V4 validate() fails.
        let mut source = full_bot_group_source(Some(json!({
            "checkpoint": "m-1",
            "hasGap": false,
            "messageCount": 0,
            "resourceMessages": []
        })));
        source["threadId"] = Value::Null;
        let store = HostSessionStorePort::for_turn("s-1", Some("cmd-1".into()), Some(&source));
        assert!(read_intent(&store, "s-1", None).is_none());
        // count <= 0 rejected by V4 validate() and projection validator.
        let source = full_bot_group_source(Some(json!({
            "checkpoint": "m-1",
            "hasGap": false,
            "messageCount": 0,
            "resourceMessages": [{ "messageId": "m-1", "count": 0 }]
        })));
        let store = HostSessionStorePort::for_turn("s-1", Some("cmd-1".into()), Some(&source));
        assert!(read_intent(&store, "s-1", None).is_none());
        // botGroupSource: null -> stop fail-closed.
        let store = HostSessionStorePort::for_turn("s-1", Some("cmd-1".into()), Some(&Value::Null));
        assert!(read_intent(&store, "s-1", None).is_none());
        // missing sourceCommandId with valid source -> fail-closed.
        let source = full_bot_group_source(None);
        let store = HostSessionStorePort::for_turn("s-1", None, Some(&source));
        assert!(read_intent(&store, "s-1", None).is_none());
    }

    #[test]
    fn metadata_scan_stops_on_malformed_canonical_and_never_reuses_old_auth() {
        let older_valid = json!({
            "conversationInputIntent": {
                "sourceCommandId": "old",
                "botGroupSource": {
                    "botId": "bot-1",
                    "chatId": "chat-1",
                    "threadId": "thread-1",
                    "authorizationId": "auth-1"
                }
            }
        });
        let newer_malformed = json!({
            "conversationInputIntent": {
                "sourceCommandId": "new",
                "botGroupSource": null
            }
        });
        let store = HostSessionStorePort::from_metadata_entries(
            "s-1",
            vec![newer_malformed, older_valid.clone()],
        );
        assert!(read_intent(&store, "s-1", None).is_none());
        assert!(read_intent(&store, "s-1", Some("old")).is_none());
        // Malformed topicHistory snapshot (missing resourceMessages) also stops.
        let newer_bad_history = json!({
            "conversationInputIntent": {
                "sourceCommandId": "new",
                "botGroupSource": {
                    "botId": "bot-1",
                    "chatId": "chat-1",
                    "threadId": "thread-1",
                    "authorizationId": "auth-1",
                    "topicHistory": { "checkpoint": "m-1" }
                }
            }
        });
        let store = HostSessionStorePort::from_metadata_entries(
            "s-1",
            vec![newer_bad_history, older_valid.clone()],
        );
        assert!(read_intent(&store, "s-1", None).is_none());
        // Sanity: a single valid entry is found.
        let store = HostSessionStorePort::from_metadata_entries("s-1", vec![older_valid]);
        assert_eq!(
            read_intent(&store, "s-1", None).unwrap().source_command_id,
            "old"
        );
    }

    #[test]
    fn metadata_scan_prefers_canonical_and_never_falls_back_to_legacy() {
        let legacy_valid = json!({
            "inputIntent": {
                "sourceCommandId": "legacy",
                "botGroupSource": {
                    "botId": "bot-1",
                    "chatId": "chat-1",
                    "threadId": "thread-1",
                    "authorizationId": "auth-1"
                }
            }
        });
        // Canonical valid + legacy valid -> canonical wins.
        let mut both = legacy_valid.clone();
        both["conversationInputIntent"] = json!({
            "sourceCommandId": "canonical",
            "botGroupSource": {
                "botId": "bot-1",
                "chatId": "chat-1",
                "threadId": "thread-1",
                "authorizationId": "auth-1"
            }
        });
        let store = HostSessionStorePort::from_metadata_entries("s-1", vec![both]);
        assert_eq!(
            read_intent(&store, "s-1", None).unwrap().source_command_id,
            "canonical"
        );
        assert!(read_intent(&store, "s-1", Some("legacy")).is_none());
        // Canonical malformed without botGroupSource key + legacy valid -> stop,
        // never fall back to legacy.
        let mut canonical_bad = legacy_valid.clone();
        canonical_bad["conversationInputIntent"] = json!({ "sourceCommandId": "canonical" });
        let store = HostSessionStorePort::from_metadata_entries("s-1", vec![canonical_bad]);
        assert!(read_intent(&store, "s-1", None).is_none());
        assert!(read_intent(&store, "s-1", Some("legacy")).is_none());
        // Canonical absent -> legacy is used.
        let store = HostSessionStorePort::from_metadata_entries("s-1", vec![legacy_valid]);
        assert_eq!(
            read_intent(&store, "s-1", None).unwrap().source_command_id,
            "legacy"
        );
    }

    #[test]
    fn metadata_scan_skips_normal_input_and_matches_older_by_input_id() {
        let older_bot = json!({
            "conversationInputIntent": {
                "sourceCommandId": "bot-cmd",
                "botGroupSource": {
                    "botId": "bot-1",
                    "chatId": "chat-1",
                    "threadId": "thread-1",
                    "authorizationId": "auth-1",
                    "topicContext": { "messages": [{ "id": "m-1", "attachments": [1] }] }
                }
            }
        });
        let newer_normal = json!({
            "conversationInputIntent": { "sourceCommandId": "normal-cmd" }
        });
        let store =
            HostSessionStorePort::from_metadata_entries("s-1", vec![newer_normal, older_bot]);
        // Scan continues past a normal input to the older bot-group input.
        let intent = read_intent(&store, "s-1", None).expect("older bot intent");
        assert_eq!(intent.source_command_id, "bot-cmd");
        assert_eq!(
            intent
                .bot_group_source
                .unwrap()
                .topic_context_messages
                .unwrap()[0]
                .attachment_count,
            1
        );
        // inputId selects the matching older entry only.
        assert!(read_intent(&store, "s-1", Some("normal-cmd")).is_none());
        assert_eq!(
            read_intent(&store, "s-1", Some("bot-cmd"))
                .unwrap()
                .source_command_id,
            "bot-cmd"
        );
    }

    #[test]
    fn per_turn_store_does_not_look_back_at_older_turns() {
        // Deviation: a normal turn with no botGroupSource yields no intent
        // even though an older turn carried a valid authorization.
        let store = HostSessionStorePort::for_turn("s-1", Some("normal-cmd".into()), None);
        assert!(read_intent(&store, "s-1", None).is_none());
        assert!(read_intent(&store, "s-1", Some("normal-cmd")).is_none());
    }

    #[test]
    fn todos_and_goal_behaviour() {
        let store = HostSessionStorePort::new("s-1");
        assert!(store.read_todos("s-1").unwrap().is_empty());
        assert!(store.read_goal("s-1").unwrap().is_none());
        let items = vec![TodoItem {
            content: "do it".into(),
            status: witcode_tools::TodoStatus::Pending,
            priority: witcode_tools::TodoPriority::High,
        }];
        store.update_todos("s-1", items.clone()).unwrap();
        assert_eq!(store.read_todos("s-1").unwrap(), items);
        assert!(store.read_todos("s-2").unwrap().is_empty());
    }
}
