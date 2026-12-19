//! Session database helpers for the `witcode-task` service.
//!
//! Shares the `witcode-session` SQLite database (`cli/db/db.sqlite`) through
//! `witcode-storage::sqlite::session_db::SessionDatabase`, adds a small set of
//! auxiliary tables owned by this crate, and reads/writes real session rows,
//! messages, parts and `model_usage` records.

use std::collections::HashMap;
use std::path::Path;

use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Map, Value as Json};
use witcode_rpc::Error;
use witcode_storage::sqlite::session_db::{SessionDatabase, SessionDatabaseOptions};

use crate::wire::now_ms;

const AUX_SCHEMA_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS witcode_task_message_feedback (
    session_id TEXT NOT NULL,
    assistant_turn_index INTEGER NOT NULL,
    message_id TEXT,
    feedback TEXT NOT NULL,
    updated_at INTEGER NOT NULL,
    PRIMARY KEY (session_id, assistant_turn_index)
);
CREATE TABLE IF NOT EXISTS witcode_task_bindings (
    session_id TEXT PRIMARY KEY,
    provider TEXT NOT NULL,
    last_synced_turn_index INTEGER NOT NULL,
    updated INTEGER NOT NULL,
    state TEXT,
    updated_at INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS witcode_task_claude_imports (
    source_session_id TEXT NOT NULL,
    workspace_key TEXT NOT NULL,
    task_id TEXT NOT NULL,
    imported_at INTEGER NOT NULL,
    PRIMARY KEY (source_session_id, workspace_key)
);
CREATE TABLE IF NOT EXISTS witcode_task_goals (
    session_id TEXT PRIMARY KEY,
    status TEXT NOT NULL,
    objective TEXT,
    updated_at INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS witcode_task_bot_deliveries (
    request_id TEXT PRIMARY KEY,
    message_id TEXT,
    from_session_id TEXT,
    to_session_id TEXT,
    content TEXT,
    status TEXT NOT NULL,
    error TEXT,
    updated_at INTEGER NOT NULL
);
"#;

fn db_error(context: &str, error: impl std::fmt::Display) -> Error {
    Error::new(format!("session db {context}: {error}"))
}

#[derive(Debug, Clone)]
pub(crate) struct SessionBindingRecord {
    pub provider: String,
    pub last_synced_turn_index: i64,
}

#[derive(Debug, Clone)]
pub(crate) struct GoalRecord {
    pub status: String,
    pub objective: Option<String>,
    pub updated_at: i64,
}

#[derive(Debug, Clone)]
pub(crate) struct BotDeliveryRecord {
    pub message_id: Option<String>,
    pub to_session_id: Option<String>,
    pub status: String,
}

#[derive(Debug, Clone)]
pub(crate) struct RecordModelUsageInput {
    pub session_id: String,
    pub event_id: String,
    pub turn_id: Option<String>,
    pub trace_id: Option<String>,
    pub query_source: String,
    pub provider_id: String,
    pub model_id: String,
    pub mode: Option<String>,
    pub status: String,
    pub started_at: i64,
    pub completed_at: Option<i64>,
    pub finish_reason: Option<String>,
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub reasoning_tokens: i64,
    pub cache_creation_input_tokens: i64,
    pub cache_read_input_tokens: i64,
    pub provider_total_tokens: Option<i64>,
    pub computed_total_tokens: i64,
    pub error_type: Option<String>,
    pub error_code: Option<String>,
    pub error_message: Option<String>,
    pub raw_usage_json: Option<String>,
}

pub(crate) struct SessionAuxStore {
    database: SessionDatabase,
    directory: String,
}

impl SessionAuxStore {
    pub(crate) fn open(path: &Path) -> Result<Self, Error> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)
                    .map_err(|error| db_error("create directory failed", error))?;
            }
        }
        let options = SessionDatabaseOptions {
            backup_directories: Some(Vec::new()),
            busy_timeout_ms: Some(5_000),
            now_ms: None,
        };
        let opened = SessionDatabase::open(path, &options)
            .map_err(|error| db_error("open failed", error))?;
        opened
            .database
            .connection()
            .execute_batch(AUX_SCHEMA_SQL)
            .map_err(|error| db_error("create aux tables failed", error))?;
        Ok(Self {
            database: opened.database,
            directory: Self::directory_of(path),
        })
    }

    fn connection(&self) -> &Connection {
        self.database.connection()
    }

    pub(crate) fn directory_of(db_path: &Path) -> String {
        db_path
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .to_string_lossy()
            .to_string()
    }

    pub(crate) fn session_exists(&self, session_id: &str) -> Result<bool, Error> {
        self.connection()
            .query_row(
                "SELECT 1 FROM session WHERE id = ?1 AND time_deleted IS NULL \
                 AND NOT EXISTS(SELECT 1 FROM session_purge WHERE session_id = ?1)",
                params![session_id],
                |_| Ok(()),
            )
            .optional()
            .map(|value| value.is_some())
            .map_err(|error| db_error("check session", error))
    }

    pub(crate) fn update_session_title(
        &self,
        session_id: &str,
        title: &str,
        title_source: &str,
    ) -> Result<bool, Error> {
        let now = now_ms();
        let changed = self
            .connection()
            .execute(
                "UPDATE session SET title = ?1, title_source = ?2, time_title_updated = ?3, \
                 time_updated = ?3 WHERE id = ?4 AND time_deleted IS NULL",
                params![title, title_source, now, session_id],
            )
            .map_err(|error| db_error("update session title", error))?;
        Ok(changed > 0)
    }

    pub(crate) fn ensure_session_row(
        &self,
        session_id: &str,
        directory: &str,
    ) -> Result<(), Error> {
        let now = now_ms();
        let version = env!("CARGO_PKG_VERSION");
        self.connection()
            .execute(
                "INSERT OR IGNORE INTO session \
                 (id, project_id, slug, directory, title, version, time_created, time_updated) \
                 VALUES (?1, 'witcode-host', ?1, ?2, 'New session', ?3, ?4, ?4)",
                params![session_id, directory, version, now],
            )
            .map_err(|error| db_error("ensure session row", error))?;
        Ok(())
    }

    /// Reads the persisted messages of a session and maps them to
    /// `WitCodePersistedMessage` JSON, supporting both the Core `message`/`part`
    /// shape written by `witcode-session` (including imported Claude history)
    /// and the agent `ModelInputMessage` JSON written by `witcode-host`.
    pub(crate) fn read_persisted_messages(&self, session_id: &str) -> Result<Vec<Json>, Error> {
        let feedback = self.feedback_map(session_id)?;
        let mut statement = self
            .connection()
            .prepare(
                "SELECT id, time_created, time_updated, data FROM message WHERE session_id = ?1 \
                 ORDER BY sequence IS NULL, sequence, time_created, rowid",
            )
            .map_err(|error| db_error("prepare read messages", error))?;
        let rows = statement
            .query_map(params![session_id], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, i64>(2)?,
                    row.get::<_, String>(3)?,
                ))
            })
            .map_err(|error| db_error("query messages", error))?;
        let raw_rows: Vec<(String, i64, i64, String)> = rows
            .collect::<Result<Vec<_>, _>>()
            .map_err(|error| db_error("read message rows", error))?;

        let mut builder = MessageBuilder::default();
        for (id, time_created, time_updated, data_text) in raw_rows {
            let Ok(Json::Object(data)) = serde_json::from_str::<Json>(&data_text) else {
                continue;
            };
            let role = data
                .get("role")
                .and_then(Json::as_str)
                .unwrap_or("")
                .to_string();
            let is_agent_shape = data.get("content").map(Json::is_null) == Some(false);
            let timestamp = data
                .get("time")
                .and_then(|time| time.get("created"))
                .and_then(crate::wire::as_i64_lossy)
                .unwrap_or(time_created);
            match (role.as_str(), is_agent_shape) {
                ("user", true) => {
                    builder.flush_assistant();
                    let content = content_to_text(data.get("content"));
                    if content.trim().is_empty() {
                        continue;
                    }
                    let mut message = Map::new();
                    message.insert("id".to_string(), Json::String(id));
                    message.insert("role".to_string(), Json::String("user".to_string()));
                    message.insert("content".to_string(), Json::String(content));
                    message.insert("timestamp".to_string(), Json::from(timestamp));
                    builder.push(Json::Object(message));
                }
                ("assistant", true) => {
                    let (content, thought) = content_to_text_and_thought(data.get("content"));
                    let model = agent_message_model(&data);
                    let tools = data
                        .get("tool_calls")
                        .or_else(|| data.get("toolCalls"))
                        .and_then(Json::as_array)
                        .map(|calls| calls.iter().map(agent_tool_call_to_tool).collect())
                        .unwrap_or_default();
                    builder.extend_assistant(timestamp, Some(id), &content, &thought, model, tools);
                }
                ("tool", true) => {
                    let tool_call_id = data
                        .get("tool_call_id")
                        .or_else(|| data.get("toolCallId"))
                        .and_then(Json::as_str)
                        .unwrap_or("")
                        .to_string();
                    let text = content_to_text(data.get("content"));
                    let is_error = data
                        .get("is_error")
                        .or_else(|| data.get("isError"))
                        .and_then(Json::as_bool)
                        .or_else(|| {
                            data.get("tool_name")
                                .or_else(|| data.get("toolName"))
                                .and_then(Json::as_str)
                                .map(|_| false)
                        })
                        .unwrap_or(false);
                    builder.apply_tool_result(&tool_call_id, &text, is_error);
                }
                ("user", false) => {
                    builder.flush_assistant();
                    let parts = self.read_parts(&id)?;
                    let content = core_parts_text(&parts);
                    if content.trim().is_empty() {
                        continue;
                    }
                    let mut message = Map::new();
                    message.insert("id".to_string(), Json::String(id));
                    message.insert("role".to_string(), Json::String("user".to_string()));
                    message.insert("content".to_string(), Json::String(content));
                    message.insert("timestamp".to_string(), Json::from(timestamp));
                    builder.push(Json::Object(message));
                }
                ("assistant", false) => {
                    let parts = self.read_parts(&id)?;
                    let (content, thought) = core_parts_text_and_thought(&parts);
                    let tools = core_parts_tools(&parts);
                    builder.extend_assistant(timestamp, Some(id), &content, &thought, None, tools);
                }
                _ => {
                    let _ = time_updated;
                }
            }
        }
        builder.flush_assistant();
        let mut messages = builder.messages;
        for (index, message) in messages.iter_mut().enumerate() {
            if message.get("role").and_then(Json::as_str) != Some("assistant") {
                continue;
            }
            let Some(feedback_value) = feedback.get(&(index as i64)) else {
                continue;
            };
            if let Some(object) = message.as_object_mut() {
                object.insert("feedback".to_string(), Json::String(feedback_value.clone()));
            }
        }
        Ok(messages)
    }

    /// Reads synthetic `bot_topic_context` user messages as `{checkpoint, text}`
    /// summaries (last `limit` entries, matching the upstream slice(-20)).
    pub(crate) fn read_bot_topic_summaries(
        &self,
        session_id: &str,
        limit: usize,
    ) -> Result<Vec<Json>, Error> {
        let mut statement = self
            .connection()
            .prepare(
                "SELECT id, data FROM message WHERE session_id = ?1 \
                 ORDER BY sequence IS NULL, sequence, time_created, rowid",
            )
            .map_err(|error| db_error("prepare bot topic summaries", error))?;
        let rows = statement
            .query_map(params![session_id], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })
            .map_err(|error| db_error("query bot topic summaries", error))?;
        let mut raw_rows: Vec<(String, String)> = Vec::new();
        for row in rows {
            raw_rows.push(row.map_err(|error| db_error("read bot topic summary row", error))?);
        }
        let mut summaries: Vec<Json> = Vec::new();
        for (id, text) in raw_rows {
            let Ok(Json::Object(data)) = serde_json::from_str::<Json>(&text) else {
                continue;
            };
            let info = data.get("info").and_then(Json::as_object);
            let role = data
                .get("role")
                .and_then(Json::as_str)
                .or_else(|| {
                    info.and_then(|info| info.get("role"))
                        .and_then(Json::as_str)
                })
                .unwrap_or("");
            if role != "user" {
                continue;
            }
            let source = data
                .get("source")
                .and_then(Json::as_str)
                .or_else(|| {
                    info.and_then(|info| info.get("source"))
                        .and_then(Json::as_str)
                })
                .unwrap_or("");
            if source != "bot_topic_context" {
                continue;
            }
            let metadata = data.get("metadata").and_then(Json::as_object).or_else(|| {
                info.and_then(|info| info.get("metadata"))
                    .and_then(Json::as_object)
            });
            let checkpoint = metadata
                .and_then(|metadata| metadata.get("checkpoint"))
                .and_then(Json::as_str)
                .unwrap_or("")
                .to_string();
            let display_text = metadata
                .and_then(|metadata| metadata.get("displayText"))
                .and_then(Json::as_str)
                .map(str::to_string);
            let text = match display_text {
                Some(text) => text,
                None => {
                    let inline_parts = data
                        .get("parts")
                        .and_then(Json::as_array)
                        .cloned()
                        .unwrap_or_default();
                    let parts = if inline_parts.is_empty() {
                        self.read_parts(&id)?
                    } else {
                        inline_parts
                    };
                    let joined = parts
                        .iter()
                        .filter_map(|part| {
                            part.get("text")
                                .and_then(Json::as_str)
                                .or_else(|| {
                                    if part.get("type").and_then(Json::as_str) == Some("text") {
                                        part.get("content").and_then(Json::as_str)
                                    } else {
                                        None
                                    }
                                })
                                .map(str::to_string)
                        })
                        .collect::<Vec<_>>()
                        .join("\n");
                    if joined.is_empty() {
                        data.get("content")
                            .and_then(Json::as_str)
                            .map(str::to_string)
                            .unwrap_or_default()
                    } else {
                        joined
                    }
                }
            };
            summaries.push(json!({
                "checkpoint": checkpoint,
                "text": text,
            }));
        }
        if limit > 0 && summaries.len() > limit {
            let start = summaries.len() - limit;
            summaries.drain(0..start);
        }
        Ok(summaries)
    }

    pub(crate) fn assistant_message_count(&self, session_id: &str) -> Result<i64, Error> {
        let messages = self.read_persisted_messages(session_id)?;
        Ok(messages
            .iter()
            .filter(|message| message.get("role").and_then(Json::as_str) == Some("assistant"))
            .count() as i64)
    }

    fn read_parts(&self, message_id: &str) -> Result<Vec<Json>, Error> {
        let mut statement = self
            .connection()
            .prepare(
                "SELECT data FROM part WHERE message_id = ?1 \
                 ORDER BY sequence IS NULL, sequence, time_created, rowid",
            )
            .map_err(|error| db_error("prepare read parts", error))?;
        let rows = statement
            .query_map(params![message_id], |row| row.get::<_, String>(0))
            .map_err(|error| db_error("query parts", error))?;
        let mut parts = Vec::new();
        for row in rows {
            let text = row.map_err(|error| db_error("read part row", error))?;
            if let Ok(value) = serde_json::from_str::<Json>(&text) {
                parts.push(value);
            }
        }
        Ok(parts)
    }

    // ---- feedback -------------------------------------------------------

    fn feedback_map(&self, session_id: &str) -> Result<HashMap<i64, String>, Error> {
        let mut statement = self
            .connection()
            .prepare(
                "SELECT assistant_turn_index, feedback FROM witcode_task_message_feedback \
                 WHERE session_id = ?1",
            )
            .map_err(|error| db_error("prepare feedback", error))?;
        let rows = statement
            .query_map(params![session_id], |row| {
                Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
            })
            .map_err(|error| db_error("query feedback", error))?;
        let mut map = HashMap::new();
        for row in rows {
            let (index, feedback) = row.map_err(|error| db_error("read feedback row", error))?;
            map.insert(index, feedback);
        }
        Ok(map)
    }

    pub(crate) fn set_feedback(
        &self,
        session_id: &str,
        assistant_turn_index: i64,
        message_id: Option<&str>,
        feedback: Option<&str>,
    ) -> Result<(), Error> {
        let now = now_ms();
        match feedback {
            Some(value) => {
                self.connection()
                    .execute(
                        "INSERT INTO witcode_task_message_feedback \
                         (session_id, assistant_turn_index, message_id, feedback, updated_at) \
                         VALUES (?1, ?2, ?3, ?4, ?5) \
                         ON CONFLICT(session_id, assistant_turn_index) DO UPDATE SET \
                           message_id = excluded.message_id, feedback = excluded.feedback, \
                           updated_at = excluded.updated_at",
                        params![session_id, assistant_turn_index, message_id, value, now],
                    )
                    .map_err(|error| db_error("write feedback", error))?;
            }
            None => {
                self.connection()
                    .execute(
                        "DELETE FROM witcode_task_message_feedback \
                         WHERE session_id = ?1 AND assistant_turn_index = ?2",
                        params![session_id, assistant_turn_index],
                    )
                    .map_err(|error| db_error("clear feedback", error))?;
            }
        }
        Ok(())
    }

    // ---- bindings -------------------------------------------------------

    pub(crate) fn get_binding(
        &self,
        session_id: &str,
    ) -> Result<Option<SessionBindingRecord>, Error> {
        self.connection()
            .query_row(
                "SELECT provider, last_synced_turn_index \
                 FROM witcode_task_bindings WHERE session_id = ?1",
                params![session_id],
                |row| {
                    Ok(SessionBindingRecord {
                        provider: row.get(0)?,
                        last_synced_turn_index: row.get(1)?,
                    })
                },
            )
            .optional()
            .map_err(|error| db_error("read binding", error))
    }

    pub(crate) fn upsert_binding(
        &self,
        session_id: &str,
        provider: &str,
        last_synced_turn_index: i64,
        updated: bool,
        state: Option<&str>,
    ) -> Result<(), Error> {
        self.connection()
            .execute(
                "INSERT INTO witcode_task_bindings \
                 (session_id, provider, last_synced_turn_index, updated, state, updated_at) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6) \
                 ON CONFLICT(session_id) DO UPDATE SET \
                   provider = excluded.provider, \
                   last_synced_turn_index = excluded.last_synced_turn_index, \
                   updated = excluded.updated, state = excluded.state, \
                   updated_at = excluded.updated_at",
                params![
                    session_id,
                    provider,
                    last_synced_turn_index,
                    i64::from(updated),
                    state,
                    now_ms()
                ],
            )
            .map_err(|error| db_error("write binding", error))?;
        Ok(())
    }

    // ---- Claude import idempotency -------------------------------------

    pub(crate) fn find_claude_import(
        &self,
        source_session_id: &str,
        workspace_key: &str,
    ) -> Result<Option<String>, Error> {
        self.connection()
            .query_row(
                "SELECT task_id FROM witcode_task_claude_imports \
                 WHERE source_session_id = ?1 AND workspace_key = ?2",
                params![source_session_id, workspace_key],
                |row| row.get(0),
            )
            .optional()
            .map_err(|error| db_error("read claude import", error))
    }

    pub(crate) fn record_claude_import(
        &self,
        source_session_id: &str,
        workspace_key: &str,
        task_id: &str,
    ) -> Result<(), Error> {
        self.connection()
            .execute(
                "INSERT INTO witcode_task_claude_imports \
                 (source_session_id, workspace_key, task_id, imported_at) \
                 VALUES (?1, ?2, ?3, ?4) \
                 ON CONFLICT(source_session_id, workspace_key) DO UPDATE SET \
                   task_id = excluded.task_id, imported_at = excluded.imported_at",
                params![source_session_id, workspace_key, task_id, now_ms()],
            )
            .map_err(|error| db_error("record claude import", error))?;
        Ok(())
    }

    // ---- goals ----------------------------------------------------------

    pub(crate) fn get_goal(&self, session_id: &str) -> Result<Option<GoalRecord>, Error> {
        self.connection()
            .query_row(
                "SELECT status, objective, updated_at FROM witcode_task_goals WHERE session_id = ?1",
                params![session_id],
                |row| {
                    Ok(GoalRecord {
                        status: row.get(0)?,
                        objective: row.get(1)?,
                        updated_at: row.get(2)?,
                    })
                },
            )
            .optional()
            .map_err(|error| db_error("read goal", error))
    }

    pub(crate) fn set_goal(
        &self,
        session_id: &str,
        status: &str,
        objective: Option<&str>,
    ) -> Result<GoalRecord, Error> {
        let now = now_ms();
        self.connection()
            .execute(
                "INSERT INTO witcode_task_goals (session_id, status, objective, updated_at) \
                 VALUES (?1, ?2, ?3, ?4) \
                 ON CONFLICT(session_id) DO UPDATE SET \
                   status = excluded.status, objective = excluded.objective, \
                   updated_at = excluded.updated_at",
                params![session_id, status, objective, now],
            )
            .map_err(|error| db_error("write goal", error))?;
        Ok(GoalRecord {
            status: status.to_string(),
            objective: objective.map(str::to_string),
            updated_at: now,
        })
    }

    pub(crate) fn clear_goal(&self, session_id: &str) -> Result<(), Error> {
        self.connection()
            .execute(
                "DELETE FROM witcode_task_goals WHERE session_id = ?1",
                params![session_id],
            )
            .map_err(|error| db_error("clear goal", error))?;
        Ok(())
    }

    // ---- bot deliveries -------------------------------------------------

    pub(crate) fn get_bot_delivery(
        &self,
        request_id: &str,
    ) -> Result<Option<BotDeliveryRecord>, Error> {
        self.connection()
            .query_row(
                "SELECT message_id, to_session_id, status \
                 FROM witcode_task_bot_deliveries WHERE request_id = ?1",
                params![request_id],
                |row| {
                    Ok(BotDeliveryRecord {
                        message_id: row.get(0)?,
                        to_session_id: row.get(1)?,
                        status: row.get(2)?,
                    })
                },
            )
            .optional()
            .map_err(|error| db_error("read bot delivery", error))
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn record_bot_delivery(
        &self,
        request_id: &str,
        message_id: Option<&str>,
        from_session_id: Option<&str>,
        to_session_id: Option<&str>,
        content: Option<&str>,
        status: &str,
        error: Option<&str>,
    ) -> Result<(), Error> {
        self.connection()
            .execute(
                "INSERT INTO witcode_task_bot_deliveries \
                 (request_id, message_id, from_session_id, to_session_id, content, status, error, updated_at) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8) \
                 ON CONFLICT(request_id) DO UPDATE SET \
                   message_id = coalesce(excluded.message_id, witcode_task_bot_deliveries.message_id), \
                   from_session_id = coalesce(excluded.from_session_id, witcode_task_bot_deliveries.from_session_id), \
                   to_session_id = coalesce(excluded.to_session_id, witcode_task_bot_deliveries.to_session_id), \
                   content = coalesce(excluded.content, witcode_task_bot_deliveries.content), \
                   status = excluded.status, error = excluded.error, \
                   updated_at = excluded.updated_at",
                params![
                    request_id,
                    message_id,
                    from_session_id,
                    to_session_id,
                    content,
                    status,
                    error,
                    now_ms()
                ],
            )
            .map_err(|error| db_error("write bot delivery", error))?;
        Ok(())
    }

    // ---- model usage ----------------------------------------------------

    pub(crate) fn record_model_usage(&self, input: &RecordModelUsageInput) -> Result<(), Error> {
        self.ensure_session_row(&input.session_id, &self.directory)?;
        let duration_ms = input
            .completed_at
            .map(|completed| (completed - input.started_at).max(0));
        let raw_usage_json = input.raw_usage_json.clone();
        let connection = self.connection();
        connection
            .execute(
                "INSERT OR REPLACE INTO model_usage \
                 (id, logical_request_id, attempt_index, session_id, turn_id, trace_id, query_source, \
                  provider_id, model_id, mode, status, started_at, completed_at, duration_ms, \
                  finish_reason, input_tokens, output_tokens, reasoning_tokens, \
                  cache_creation_input_tokens, cache_read_input_tokens, provider_total_tokens, \
                  computed_total_tokens, error_type, error_code, error_message, raw_usage_json) \
                 VALUES (?1, ?1, 0, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, \
                         ?16, ?17, ?18, ?19, ?20, ?21, ?22, ?23, ?24)",
                params![
                    input.event_id,
                    input.session_id,
                    input.turn_id,
                    input.trace_id,
                    input.query_source,
                    input.provider_id,
                    input.model_id,
                    input.mode,
                    input.status,
                    input.started_at,
                    input.completed_at,
                    duration_ms,
                    input.finish_reason,
                    input.input_tokens,
                    input.output_tokens,
                    input.reasoning_tokens,
                    input.cache_creation_input_tokens,
                    input.cache_read_input_tokens,
                    input.provider_total_tokens,
                    input.computed_total_tokens,
                    input.error_type,
                    input.error_code,
                    input.error_message,
                    raw_usage_json,
                ],
            )
            .map_err(|error| db_error("write model usage", error))?;
        Ok(())
    }

    pub(crate) fn aggregate_model_usage(&self, session_id: &str) -> Result<Json, Error> {
        let connection = self.connection();
        let (total_tokens, input_tokens, output_tokens, reasoning_tokens, cache_creation, cache_read, request_count, error_count): (i64, i64, i64, i64, i64, i64, i64, i64) = connection
            .query_row(
                "SELECT COALESCE(SUM(computed_total_tokens), 0), COALESCE(SUM(input_tokens), 0), \
                 COALESCE(SUM(output_tokens), 0), COALESCE(SUM(reasoning_tokens), 0), \
                 COALESCE(SUM(cache_creation_input_tokens), 0), COALESCE(SUM(cache_read_input_tokens), 0), \
                 COUNT(*), COALESCE(SUM(CASE WHEN status = 'error' THEN 1 ELSE 0 END), 0) \
                 FROM model_usage WHERE session_id = ?1",
                params![session_id],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                        row.get(5)?,
                        row.get(6)?,
                        row.get(7)?,
                    ))
                },
            )
            .map_err(|error| db_error("aggregate model usage", error))?;
        let mut baseline = Map::new();
        let mut statement = connection
            .prepare(
                "SELECT query_source, COALESCE(SUM(input_tokens), 0) FROM model_usage \
                 WHERE session_id = ?1 GROUP BY query_source ORDER BY query_source",
            )
            .map_err(|error| db_error("prepare usage baseline", error))?;
        let rows = statement
            .query_map(params![session_id], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
            })
            .map_err(|error| db_error("query usage baseline", error))?;
        for row in rows {
            let (source, tokens) = row.map_err(|error| db_error("read usage baseline", error))?;
            baseline.insert(source, Json::from(tokens));
        }
        Ok(json!({
            "sessionId": session_id,
            "totalTokens": total_tokens,
            "inputTokens": input_tokens,
            "outputTokens": output_tokens,
            "reasoningTokens": reasoning_tokens,
            "cacheCreationTokens": cache_creation,
            "cacheReadTokens": cache_read,
            "modelRequestCount": request_count,
            "modelErrorCount": error_count,
            "inputBaselineBySource": Json::Object(baseline),
        }))
    }

    /// Rich per-session usage details (speed / TTFT / tool & error breakdown)
    /// read from `model_usage` / `turn_usage` / `tool_usage`.
    pub(crate) fn session_usage_details(
        &self,
        session_id: &str,
    ) -> Result<witcode_storage::sqlite::usage_store::UsageDetails, Error> {
        witcode_storage::sqlite::usage_store::load_session_usage_details(
            self.connection(),
            session_id,
        )
        .map_err(|error| db_error("load usage details", error))
    }
}

// ---- message conversion helpers ------------------------------------------

#[derive(Default)]
struct MessageBuilder {
    messages: Vec<Json>,
    open_assistant: Option<AssistantAccum>,
}

struct AssistantAccum {
    id: Option<String>,
    timestamp: i64,
    content: String,
    thought: String,
    model: Option<String>,
    tools: Vec<Json>,
}

impl MessageBuilder {
    fn push(&mut self, message: Json) {
        self.messages.push(message);
    }

    fn flush_assistant(&mut self) {
        let Some(assistant) = self.open_assistant.take() else {
            return;
        };
        if assistant.content.trim().is_empty() && assistant.tools.is_empty() {
            return;
        }
        let mut message = Map::new();
        if let Some(id) = assistant.id {
            message.insert("id".to_string(), Json::String(id));
        }
        message.insert("role".to_string(), Json::String("assistant".to_string()));
        message.insert(
            "content".to_string(),
            Json::String(assistant.content.clone()),
        );
        message.insert("timestamp".to_string(), Json::from(assistant.timestamp));
        if let Some(model) = assistant.model {
            message.insert("model".to_string(), Json::String(model));
            message.insert("modelId".to_string(), Json::String(String::new()));
        }
        if !assistant.thought.trim().is_empty() {
            message.insert("thought".to_string(), Json::String(assistant.thought));
        }
        if !assistant.tools.is_empty() {
            message.insert("tools".to_string(), Json::Array(assistant.tools));
        }
        self.messages.push(Json::Object(message));
    }

    #[allow(clippy::too_many_arguments)]
    fn extend_assistant(
        &mut self,
        timestamp: i64,
        id: Option<String>,
        content: &str,
        thought: &str,
        model: Option<String>,
        tools: Vec<Json>,
    ) {
        match &mut self.open_assistant {
            Some(existing) => {
                if !content.trim().is_empty() {
                    if !existing.content.is_empty() {
                        existing.content.push_str("\n\n");
                    }
                    existing.content.push_str(content);
                }
                if !thought.trim().is_empty() {
                    if !existing.thought.is_empty() {
                        existing.thought.push_str("\n\n");
                    }
                    existing.thought.push_str(thought);
                }
                if existing.model.is_none() {
                    existing.model = model;
                }
                existing.tools.extend(tools);
            }
            None => {
                self.open_assistant = Some(AssistantAccum {
                    id,
                    timestamp,
                    content: content.to_string(),
                    thought: thought.to_string(),
                    model,
                    tools,
                });
            }
        }
    }

    fn apply_tool_result(&mut self, tool_call_id: &str, text: &str, is_error: bool) {
        let Some(assistant) = &mut self.open_assistant else {
            return;
        };
        let Some(tool) = assistant.tools.iter_mut().find(|tool| {
            tool.get("toolCallId")
                .or_else(|| tool.get("id"))
                .and_then(Json::as_str)
                == Some(tool_call_id)
        }) else {
            return;
        };
        let Some(object) = tool.as_object_mut() else {
            return;
        };
        object.insert(
            "status".to_string(),
            Json::String(if is_error { "failed" } else { "completed" }.to_string()),
        );
        if is_error {
            object.insert("error".to_string(), Json::String(text.to_string()));
        } else {
            let parsed = serde_json::from_str::<Json>(text)
                .unwrap_or_else(|_| Json::String(text.to_string()));
            object.insert("output".to_string(), parsed);
        }
    }
}

fn content_text_from_block(block: &Json) -> String {
    match block {
        Json::String(text) => text.clone(),
        Json::Object(object) => {
            let block_type = object.get("type").and_then(Json::as_str).unwrap_or("");
            match block_type {
                "text" => object
                    .get("text")
                    .and_then(Json::as_str)
                    .unwrap_or("")
                    .to_string(),
                "image" | "file" | "video" | "audio" => String::new(),
                _ => object
                    .get("text")
                    .and_then(Json::as_str)
                    .map(str::to_string)
                    .unwrap_or_default(),
            }
        }
        _ => String::new(),
    }
}

fn content_to_text(content: Option<&Json>) -> String {
    match content {
        Some(Json::String(text)) => text.clone(),
        Some(Json::Array(items)) => items
            .iter()
            .map(content_text_from_block)
            .filter(|text| !text.is_empty())
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

fn content_to_text_and_thought(content: Option<&Json>) -> (String, String) {
    match content {
        Some(Json::String(text)) => (text.clone(), String::new()),
        Some(Json::Array(items)) => {
            let mut text_parts = Vec::new();
            let mut thought_parts = Vec::new();
            for item in items {
                let Some(object) = item.as_object() else {
                    if let Json::String(text) = item {
                        text_parts.push(text.clone());
                    }
                    continue;
                };
                let block_type = object.get("type").and_then(Json::as_str).unwrap_or("");
                match block_type {
                    "text" => {
                        if let Some(text) = object.get("text").and_then(Json::as_str) {
                            text_parts.push(text.to_string());
                        }
                    }
                    "reasoning" | "thinking" => {
                        if let Some(text) = object.get("text").and_then(Json::as_str) {
                            thought_parts.push(text.to_string());
                        }
                    }
                    _ => {}
                }
            }
            (text_parts.join(""), thought_parts.join("\n\n"))
        }
        _ => (String::new(), String::new()),
    }
}

fn agent_message_model(data: &Map<String, Json>) -> Option<String> {
    let provider = data
        .get("provider_id")
        .or_else(|| data.get("providerId"))
        .and_then(Json::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty());
    let model = data
        .get("model_id")
        .or_else(|| data.get("modelId"))
        .and_then(Json::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty());
    match (provider, model) {
        (Some(provider), Some(model)) => Some(format!("{provider}/{model}")),
        (None, Some(model)) => Some(model.to_string()),
        (Some(provider), None) => Some(format!("{provider}/")),
        (None, None) => data.get("model").and_then(Json::as_str).map(str::to_string),
    }
}

fn agent_tool_call_to_tool(call: &Json) -> Json {
    let id = call
        .get("id")
        .and_then(Json::as_str)
        .unwrap_or("")
        .to_string();
    let name = call
        .get("name")
        .and_then(Json::as_str)
        .unwrap_or("tool")
        .to_string();
    let input = call.get("input").cloned().unwrap_or(Json::Null);
    json!({
        "toolCallId": id,
        "toolName": name,
        "title": name,
        "kind": name,
        "input": input,
    })
}

fn core_parts_text_and_thought(parts: &[Json]) -> (String, String) {
    let mut text_parts: Vec<String> = Vec::new();
    let mut thought_parts: Vec<String> = Vec::new();
    for part in parts {
        let Some(object) = part.as_object() else {
            continue;
        };
        let part_type = object.get("type").and_then(Json::as_str).unwrap_or("");
        match part_type {
            "text" => {
                if let Some(text) = object.get("text").and_then(Json::as_str) {
                    if !text.is_empty() {
                        text_parts.push(text.to_string());
                    }
                }
            }
            "reasoning" | "thinking" => {
                if let Some(text) = object
                    .get("text")
                    .or_else(|| object.get("reasoning"))
                    .and_then(Json::as_str)
                {
                    if !text.is_empty() {
                        thought_parts.push(text.to_string());
                    }
                }
            }
            _ => {}
        }
    }
    (text_parts.join(""), thought_parts.join("\n\n"))
}

fn core_parts_text(parts: &[Json]) -> String {
    core_parts_text_and_thought(parts).0
}

fn core_parts_tools(parts: &[Json]) -> Vec<Json> {
    let mut tools = Vec::new();
    for part in parts {
        let Some(object) = part.as_object() else {
            continue;
        };
        let part_type = object.get("type").and_then(Json::as_str).unwrap_or("");
        if !matches!(
            part_type,
            "tool" | "tool-call" | "tool_call" | "tool-invocation"
        ) {
            continue;
        }
        let tool_call_id = object
            .get("toolCallId")
            .or_else(|| object.get("callID"))
            .or_else(|| object.get("id"))
            .and_then(Json::as_str)
            .unwrap_or("")
            .to_string();
        let tool_name = object
            .get("toolName")
            .or_else(|| object.get("name"))
            .and_then(Json::as_str)
            .unwrap_or("tool")
            .to_string();
        let input = object
            .get("input")
            .or_else(|| object.get("args"))
            .cloned()
            .unwrap_or(Json::Null);
        let state = object.get("state").and_then(Json::as_object);
        let status = state
            .and_then(|state| state.get("status"))
            .and_then(Json::as_str)
            .map(|status| match status {
                "error" | "failed" => "failed",
                "pending" | "running" => "in_progress",
                _ => "completed",
            })
            .unwrap_or("completed");
        let mut tool = Map::new();
        tool.insert("toolCallId".to_string(), Json::String(tool_call_id));
        tool.insert("toolName".to_string(), Json::String(tool_name.clone()));
        tool.insert("title".to_string(), Json::String(tool_name.clone()));
        tool.insert("kind".to_string(), Json::String(tool_name));
        tool.insert("input".to_string(), input);
        if status != "in_progress" {
            tool.insert("status".to_string(), Json::String(status.to_string()));
        }
        if let Some(output) = state.and_then(|state| state.get("output")).cloned() {
            tool.insert("output".to_string(), output.clone());
            if status == "completed" {
                tool.insert("output".to_string(), output);
            }
        }
        if let Some(error) = state.and_then(|state| state.get("error")) {
            let message = error
                .get("message")
                .and_then(Json::as_str)
                .unwrap_or("tool call failed")
                .to_string();
            tool.insert("error".to_string(), Json::String(message));
        }
        tools.push(Json::Object(tool));
    }
    tools
}
