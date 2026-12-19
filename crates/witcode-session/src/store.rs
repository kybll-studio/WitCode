//! SQLite persistence for `witcode-session`.
//!
//! Sessions, messages, parts and session entries are stored in the upstream
//! compatible schema created by `witcode_storage`'s `session_migrations()` (27
//! migrations). Two small auxiliary tables hold session runtime state
//! (`state_revision`, `event_seq`, closed flag, last V4 projection) and the
//! protocol event log.

use std::collections::HashMap;
use std::path::Path;

use rusqlite::types::Value as SqlValue;
use rusqlite::{params, params_from_iter, OptionalExtension, Row};
use serde_json::{json, Map, Value as Json};
use witcode_rpc::Error;
use witcode_storage::sqlite::session_db::{SessionDatabase, SessionDatabaseOptions};

use crate::error::storage_error;
use crate::message::CoreMessageWithParts;
use crate::model::selection_from_session_entry_data;

/// Persisted `session` row (upstream schema columns we consume).
#[derive(Debug, Clone)]
pub(crate) struct PersistedSession {
    pub id: String,
    pub workspace_id: Option<String>,
    pub parent_id: Option<String>,
    pub trace_id: Option<String>,
    pub task_type: String,
    pub directory: String,
    pub path: Option<String>,
    pub title: String,
    pub title_source: String,
    pub time_created: i64,
    pub time_updated: i64,
    pub time_deleted: Option<i64>,
}

/// Input for creating/upserting a `session` row.
#[derive(Debug, Clone)]
pub(crate) struct NewSessionRow {
    pub id: String,
    pub project_id: String,
    pub workspace_id: Option<String>,
    pub parent_id: Option<String>,
    pub trace_id: Option<String>,
    pub task_type: String,
    pub directory: String,
    pub path: Option<String>,
    pub title: String,
    pub title_source: String,
    pub version: String,
    pub permission_mode: String,
    pub time_created: i64,
    pub time_updated: i64,
}

/// Fill-missing-only backfill input for a legacy/incomplete `session` row.
///
/// Each field is applied only when the persisted column is missing/blank (or,
/// for `project_id`, still holds the legacy `"witcode-host"` placeholder). Existing
/// `title`, `title_source`, `trace_id`, timestamps and soft-delete state are
/// never overwritten.
#[derive(Debug, Clone, Default)]
pub(crate) struct SessionRowBackfill {
    pub project_id: Option<String>,
    pub workspace_id: Option<String>,
    pub parent_id: Option<String>,
    pub trace_id: Option<String>,
    pub task_type: Option<String>,
    pub path: Option<String>,
    pub permission_mode: Option<String>,
    pub version: Option<String>,
}

/// Input for upserting a `session_entry` row.
#[derive(Debug, Clone)]
pub(crate) struct NewSessionEntry {
    pub id: String,
    pub session_id: String,
    pub type_name: String,
    pub time_created: i64,
    pub time_updated: i64,
    pub data: Json,
    pub is_model_selection: bool,
    pub touch_session: bool,
}

/// Auxiliary runtime state persisted per session.
#[derive(Debug, Clone, Default)]
pub(crate) struct RuntimeMeta {
    pub state_revision: i64,
    pub event_seq: i64,
    pub delivery_kind: Option<String>,
    pub closed: bool,
    pub remote_session_id: Option<String>,
    pub v4_snapshot: Option<Json>,
    pub updated_at: i64,
}

/// Persisted execution state tuple: `(base mode, planEnabled)`.
pub(crate) type ExecutionState = (Option<String>, Option<bool>);

pub(crate) struct SessionStore {
    db: SessionDatabase,
}

impl SessionStore {
    pub(crate) fn open(path: &Path) -> Result<Self, Error> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent).map_err(|error| {
                    Error::new(format!(
                        "Unable to create session database directory {}: {error}",
                        parent.display()
                    ))
                })?;
            }
        }
        let options = SessionDatabaseOptions {
            backup_directories: Some(Vec::new()),
            busy_timeout_ms: Some(5_000),
            now_ms: None,
        };
        let opened = SessionDatabase::open(path, &options).map_err(|error| {
            Error::new(format!(
                "Unable to open session database {}: {error}",
                path.display()
            ))
        })?;
        let store = Self {
            db: opened.database,
        };
        store.ensure_auxiliary_tables()?;
        Ok(store)
    }

    fn ensure_auxiliary_tables(&self) -> Result<(), Error> {
        self.db
            .connection()
            .execute_batch(
                r#"
                create table if not exists witcode_session_runtime (
                  session_id text primary key,
                  state_revision integer not null default 0,
                  event_seq integer not null default 0,
                  delivery_kind text,
                  closed integer not null default 0,
                  remote_session_id text,
                  v4_snapshot text,
                  updated_at integer not null
                );

                create table if not exists witcode_session_events (
                  session_id text not null,
                  seq integer not null,
                  event_id text not null,
                  turn_id text,
                  trace_id text,
                  timestamp integer not null,
                  delivery_kind text,
                  type text not null,
                  payload text,
                  primary key (session_id, seq)
                );

                create index if not exists witcode_session_events_session_seq_idx
                  on witcode_session_events(session_id, seq);
                "#,
            )
            .map_err(|error| storage_error("initialize session auxiliary tables", error))
    }

    fn connection(&self) -> &rusqlite::Connection {
        self.db.connection()
    }

    // ── session rows ────────────────────────────────────────────────────────

    fn decode_session_row(row: &Row<'_>) -> rusqlite::Result<PersistedSession> {
        Ok(PersistedSession {
            id: row.get("id")?,
            workspace_id: row.get("workspace_id")?,
            parent_id: row.get("parent_id")?,
            trace_id: row.get("trace_id")?,
            // Legacy rows may carry NULL `task_type`; callers fall back to
            // `"interactive"` and backfill the column.
            task_type: row
                .get::<_, Option<String>>("task_type")?
                .unwrap_or_default(),
            directory: row.get("directory")?,
            path: row.get("path")?,
            title: row.get("title")?,
            title_source: row
                .get::<_, Option<String>>("title_source")?
                .filter(|value| !value.is_empty())
                .unwrap_or_else(|| "first_input".to_string()),
            time_created: row.get("time_created")?,
            time_updated: row.get("time_updated")?,
            time_deleted: row.get("time_deleted")?,
        })
    }

    pub(crate) fn read_session_row(
        &self,
        session_id: &str,
    ) -> Result<Option<PersistedSession>, Error> {
        self.connection()
            .query_row(
                r#"
                select id, workspace_id, parent_id, trace_id, task_type,
                       directory, path, title, title_source, time_created, time_updated,
                       time_deleted
                from session
                where id = ?1
                "#,
                params![session_id],
                Self::decode_session_row,
            )
            .optional()
            .map_err(|error| storage_error("read session row", error))
    }

    pub(crate) fn insert_session_row(&self, row: &NewSessionRow) -> Result<(), Error> {
        let slug = slugify_imported_session(&row.id);
        let permission = json!({ "mode": row.permission_mode }).to_string();
        let time_title_updated: Option<i64> = if row.title_source.is_empty() {
            None
        } else {
            Some(row.time_updated)
        };
        self.connection()
            .execute(
                r#"
                insert into session (
                  id, project_id, workspace_id, parent_id, trace_id, task_type, slug,
                  directory, path, title, title_source, title_message_id, version,
                  share_url, summary_additions, summary_deletions, summary_files, summary_diffs,
                  revert, permission, time_created, time_updated, time_title_updated,
                  time_compacting, owner_project_path
                ) values (
                  ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, null, ?12,
                  null, null, null, null, null, null, ?13, ?14, ?15, ?16, null, null
                )
                on conflict(id) do update set
                  project_id = excluded.project_id,
                  workspace_id = excluded.workspace_id,
                  parent_id = excluded.parent_id,
                  trace_id = coalesce(session.trace_id, excluded.trace_id),
                  task_type = excluded.task_type,
                  slug = excluded.slug,
                  directory = excluded.directory,
                  path = excluded.path,
                  title = excluded.title,
                  title_source = excluded.title_source,
                  version = excluded.version,
                  permission = excluded.permission,
                  time_title_updated = excluded.time_title_updated,
                  time_updated = excluded.time_updated
                "#,
                params![
                    row.id,
                    row.project_id,
                    row.workspace_id,
                    row.parent_id,
                    row.trace_id,
                    row.task_type,
                    slug,
                    row.directory,
                    row.path,
                    row.title,
                    row.title_source,
                    row.version,
                    permission,
                    row.time_created,
                    row.time_updated,
                    time_title_updated,
                ],
            )
            .map_err(|error| storage_error("insert session row", error))?;
        Ok(())
    }

    /// Fills missing/placeholder columns on an existing session row without
    /// touching `title`, `title_source`, timestamps or soft-delete state.
    pub(crate) fn backfill_session_row(
        &self,
        session_id: &str,
        backfill: &SessionRowBackfill,
    ) -> Result<(), Error> {
        let permission = backfill
            .permission_mode
            .as_deref()
            .map(|mode| json!({ "mode": mode }).to_string());
        self.connection()
            .execute(
                r#"
                update session set
                  project_id = case
                    when project_id is null or trim(project_id) = '' or project_id = 'witcode-host'
                      then coalesce(?1, project_id)
                    else project_id
                  end,
                  workspace_id = case
                    when workspace_id is null or trim(workspace_id) = '' then ?2
                    else workspace_id
                  end,
                  parent_id = coalesce(parent_id, ?3),
                  trace_id = case
                    when trace_id is null or trim(trace_id) = '' then ?4
                    else trace_id
                  end,
                  task_type = case
                    when task_type is null or trim(task_type) = ''
                      or task_type not in (
                        'interactive', 'fork', 'selection_side_chat',
                        'workflow_parent', 'workflow_child', 'subagent_child',
                        'nested_workflow_child'
                      )
                      then coalesce(?5, task_type)
                    else task_type
                  end,
                  path = case
                    when path is null or trim(path) = '' then ?6
                    else path
                  end,
                  permission = case
                    when permission is null or trim(permission) = '' then ?7
                    else permission
                  end,
                  version = case
                    when version is null or trim(version) = '' then ?8
                    else version
                  end
                where id = ?9 and time_deleted is null
                "#,
                params![
                    backfill.project_id,
                    backfill.workspace_id,
                    backfill.parent_id,
                    backfill.trace_id,
                    backfill.task_type,
                    backfill.path,
                    permission,
                    backfill.version,
                    session_id,
                ],
            )
            .map_err(|error| storage_error("backfill session row", error))?;
        Ok(())
    }

    pub(crate) fn update_session_permission_mode(
        &self,
        session_id: &str,
        mode: &str,
    ) -> Result<(), Error> {
        let permission = json!({ "mode": mode }).to_string();
        self.connection()
            .execute(
                "update session set permission = ?1 where id = ?2",
                params![permission, session_id],
            )
            .map_err(|error| storage_error("update session permission", error))?;
        Ok(())
    }

    pub(crate) fn list_session_rows(
        &self,
        directory: Option<&str>,
        session_ids: Option<&[String]>,
        limit: Option<usize>,
    ) -> Result<Vec<PersistedSession>, Error> {
        let mut sql = String::from(
            r#"
            select id, workspace_id, parent_id, trace_id, task_type,
                   directory, path, title, title_source, time_created, time_updated,
                   time_deleted
            from session
            where time_deleted is null
              and not exists(select 1 from session_purge where session_id = session.id)
              and task_type in ('interactive', 'fork', 'workflow_parent')
            "#,
        );
        let mut values: Vec<SqlValue> = Vec::new();
        if let Some(directory) = directory.filter(|value| !value.is_empty()) {
            sql.push_str(" and directory = ?");
            values.push(SqlValue::Text(directory.to_string()));
        }
        if let Some(ids) = session_ids {
            if !ids.is_empty() {
                sql.push_str(" and id in (");
                for (index, id) in ids.iter().enumerate() {
                    if index > 0 {
                        sql.push_str(", ");
                    }
                    sql.push('?');
                    values.push(SqlValue::Text(id.clone()));
                }
                sql.push(')');
            }
        }
        sql.push_str(" order by time_updated desc, id desc");
        if let Some(limit) = limit {
            sql.push_str(" limit ?");
            values.push(SqlValue::Integer(limit as i64));
        }
        let mut statement = self
            .connection()
            .prepare(&sql)
            .map_err(|error| storage_error("prepare list sessions", error))?;
        let rows = statement
            .query_map(params_from_iter(values.iter()), Self::decode_session_row)
            .map_err(|error| storage_error("query list sessions", error))?;
        let mut sessions = Vec::new();
        for row in rows {
            sessions.push(row.map_err(|error| storage_error("decode session row", error))?);
        }
        Ok(sessions)
    }

    fn touch_session(&self, session_id: &str, time_updated: i64) -> Result<(), Error> {
        self.connection()
            .execute(
                "update session set time_updated = max(time_updated, ?1) where id = ?2",
                params![time_updated, session_id],
            )
            .map_err(|error| storage_error("touch session", error))?;
        Ok(())
    }

    // ── session entries ────────────────────────────────────────────────────

    pub(crate) fn upsert_session_entry(&self, entry: &NewSessionEntry) -> Result<(), Error> {
        let encoded = entry.data.to_string();
        self.connection()
            .execute(
                r#"
                insert into session_entry (id, session_id, type, time_created, time_updated, data)
                values (?1, ?2, ?3, ?4, ?5, ?6)
                on conflict(id) do update set
                  session_id = excluded.session_id,
                  type = excluded.type,
                  time_updated = excluded.time_updated,
                  data = case
                    when ?7 and session_entry.type = excluded.type
                      and session_entry.session_id = excluded.session_id
                      and json_type(session_entry.data) = 'object'
                    then json_set(
                      session_entry.data,
                      '$.modelSelection',
                      json_extract(excluded.data, '$.modelSelection')
                    )
                    else excluded.data
                  end
                "#,
                params![
                    entry.id,
                    entry.session_id,
                    entry.type_name,
                    entry.time_created,
                    entry.time_updated,
                    encoded,
                    i64::from(entry.is_model_selection),
                ],
            )
            .map_err(|error| storage_error("upsert session entry", error))?;
        if entry.touch_session {
            self.touch_session(&entry.session_id, entry.time_updated)?;
        }
        Ok(())
    }

    fn session_entry_values(&self, session_id: &str, type_name: &str) -> Result<Vec<Json>, Error> {
        let mut statement = self
            .connection()
            .prepare(
                "select data from session_entry where session_id = ?1 and type = ?2 \
                 order by time_created, rowid",
            )
            .map_err(|error| storage_error("prepare session entries", error))?;
        let rows = statement
            .query_map(params![session_id, type_name], |row| {
                row.get::<_, String>(0)
            })
            .map_err(|error| storage_error("query session entries", error))?;
        let mut values = Vec::new();
        for row in rows {
            let text = row.map_err(|error| storage_error("read session entry row", error))?;
            if let Ok(value) = serde_json::from_str::<Json>(&text) {
                values.push(value);
            }
        }
        Ok(values)
    }

    pub(crate) fn read_model_selection(&self, session_id: &str) -> Result<Option<Json>, Error> {
        let values = self.session_entry_values(session_id, "runtime/model_selection")?;
        let Some(data) = values.last() else {
            return Ok(None);
        };
        Ok(selection_from_session_entry_data(data))
    }

    pub(crate) fn read_execution_state(
        &self,
        session_id: &str,
    ) -> Result<Option<ExecutionState>, Error> {
        let values = self.session_entry_values(session_id, "runtime/execution_state")?;
        let Some(data) = values.last() else {
            return Ok(None);
        };
        let object = match data.as_object() {
            Some(object) => object,
            None => return Ok(None),
        };
        let mode = object
            .get("mode")
            .and_then(Json::as_str)
            .map(str::to_string);
        let plan_enabled = object.get("planEnabled").and_then(Json::as_bool);
        Ok(Some((mode, plan_enabled)))
    }

    // ── messages / parts ───────────────────────────────────────────────────

    pub(crate) fn upsert_message(&self, info: &Json) -> Result<(), Error> {
        let object = info
            .as_object()
            .ok_or_else(|| Error::new("message info must be an object"))?;
        let id = object
            .get("id")
            .and_then(Json::as_str)
            .ok_or_else(|| Error::new("message info.id must be a string"))?;
        let session_id = object
            .get("sessionID")
            .and_then(Json::as_str)
            .ok_or_else(|| Error::new("message info.sessionID must be a string"))?;
        let role = object.get("role").and_then(Json::as_str).unwrap_or("");
        let time_created = object
            .get("time")
            .and_then(|time| time.get("created"))
            .and_then(Json::as_i64)
            .unwrap_or(0);
        let time_updated = if role == "assistant" {
            object
                .get("time")
                .and_then(|time| time.get("completed"))
                .and_then(Json::as_i64)
                .unwrap_or(time_created)
        } else {
            time_created
        };
        let mut data = object.clone();
        data.remove("id");
        data.remove("sessionID");
        let encoded = Json::Object(data).to_string();
        self.connection()
            .execute(
                r#"
                insert into message (id, session_id, time_created, time_updated, data, sequence)
                values (
                  ?1, ?2, ?3, ?4, ?5,
                  (select coalesce(max(sequence), -1) + 1 from message where session_id = ?2)
                )
                on conflict(id) do update set
                  session_id = excluded.session_id,
                  time_updated = excluded.time_updated,
                  data = excluded.data,
                  sequence = case
                    when message.session_id = excluded.session_id then message.sequence
                    else excluded.sequence
                  end
                "#,
                params![id, session_id, time_created, time_updated, encoded],
            )
            .map_err(|error| storage_error("upsert message", error))?;
        self.touch_session(session_id, time_updated)?;
        Ok(())
    }

    pub(crate) fn upsert_part(&self, part: &Json) -> Result<(), Error> {
        let object = part
            .as_object()
            .ok_or_else(|| Error::new("part must be an object"))?;
        let id = object
            .get("id")
            .and_then(Json::as_str)
            .ok_or_else(|| Error::new("part.id must be a string"))?;
        let message_id = object
            .get("messageID")
            .and_then(Json::as_str)
            .ok_or_else(|| Error::new("part.messageID must be a string"))?;
        let session_id = object
            .get("sessionID")
            .and_then(Json::as_str)
            .ok_or_else(|| Error::new("part.sessionID must be a string"))?;
        let time_created = object
            .get("time")
            .and_then(|time| time.get("start"))
            .and_then(Json::as_i64)
            .unwrap_or(0);
        let time_updated = object
            .get("time")
            .and_then(|time| time.get("end"))
            .and_then(Json::as_i64)
            .unwrap_or(time_created);
        let mut data = object.clone();
        data.remove("id");
        data.remove("sessionID");
        data.remove("messageID");
        let encoded = Json::Object(data).to_string();
        self.connection()
            .execute(
                r#"
                insert into part (id, message_id, session_id, time_created, time_updated, data, sequence)
                values (
                  ?1, ?2, ?3, ?4, ?5, ?6,
                  (select coalesce(max(sequence), -1) + 1 from part where message_id = ?2)
                )
                on conflict(id) do update set
                  message_id = excluded.message_id,
                  session_id = excluded.session_id,
                  time_updated = excluded.time_updated,
                  data = excluded.data,
                  sequence = case
                    when part.message_id = excluded.message_id and part.session_id = excluded.session_id
                      then part.sequence
                    else excluded.sequence
                  end
                "#,
                params![id, message_id, session_id, time_created, time_updated, encoded],
            )
            .map_err(|error| storage_error("upsert part", error))?;
        self.touch_session(session_id, time_updated.max(time_created))?;
        Ok(())
    }

    pub(crate) fn read_messages(
        &self,
        session_id: &str,
    ) -> Result<Vec<CoreMessageWithParts>, Error> {
        let mut message_statement = self
            .connection()
            .prepare(
                "select id, session_id, time_created, time_updated, data from message \
                 where session_id = ?1 order by sequence is null, sequence, time_created, rowid",
            )
            .map_err(|error| storage_error("prepare read messages", error))?;
        let message_rows = message_statement
            .query_map(params![session_id], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, i64>(2)?,
                    row.get::<_, i64>(3)?,
                    row.get::<_, String>(4)?,
                ))
            })
            .map_err(|error| storage_error("query messages", error))?;
        let mut messages: Vec<CoreMessageWithParts> = Vec::new();
        for row in message_rows {
            let (id, row_session_id, time_created, time_updated, data) =
                row.map_err(|error| storage_error("read message row", error))?;
            let mut value: Json = serde_json::from_str(&data).unwrap_or_else(|_| json!({}));
            if let Some(object) = value.as_object_mut() {
                object.insert("id".to_string(), Json::String(id));
                object.insert("sessionID".to_string(), Json::String(row_session_id));
                if !object.contains_key("time") {
                    let mut time = Map::new();
                    time.insert("created".to_string(), json!(time_created));
                    if object.get("role").and_then(Json::as_str) == Some("assistant") {
                        time.insert("completed".to_string(), json!(time_updated));
                    }
                    object.insert("time".to_string(), Json::Object(time));
                }
            }
            messages.push(CoreMessageWithParts {
                info: value,
                parts: Vec::new(),
            });
        }
        let mut part_statement = self
            .connection()
            .prepare(
                "select id, message_id, session_id, time_created, data from part \
                 where session_id = ?1 order by message_id, sequence is null, sequence, time_created, id",
            )
            .map_err(|error| storage_error("prepare read parts", error))?;
        let part_rows = part_statement
            .query_map(params![session_id], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, i64>(3)?,
                    row.get::<_, String>(4)?,
                ))
            })
            .map_err(|error| storage_error("query parts", error))?;
        let mut parts_by_message: HashMap<String, Vec<Json>> = HashMap::new();
        for row in part_rows {
            let (id, message_id, row_session_id, time_created, data) =
                row.map_err(|error| storage_error("read part row", error))?;
            let mut value: Json = serde_json::from_str(&data).unwrap_or_else(|_| json!({}));
            if let Some(object) = value.as_object_mut() {
                object.insert("id".to_string(), Json::String(id));
                object.insert("messageID".to_string(), Json::String(message_id.clone()));
                object.insert("sessionID".to_string(), Json::String(row_session_id));
                if !object.contains_key("time") {
                    object.insert(
                        "time".to_string(),
                        json!({ "start": time_created, "end": time_created }),
                    );
                }
            }
            parts_by_message.entry(message_id).or_default().push(value);
        }
        for message in &mut messages {
            if let Some(message_id) = message.info.get("id").and_then(Json::as_str) {
                if let Some(parts) = parts_by_message.remove(message_id) {
                    message.parts = parts;
                }
            }
        }
        Ok(messages)
    }

    // ── runtime meta + events ──────────────────────────────────────────────

    pub(crate) fn read_runtime_meta(&self, session_id: &str) -> Result<Option<RuntimeMeta>, Error> {
        self.connection()
            .query_row(
                r#"
                select state_revision, event_seq, delivery_kind, closed,
                       remote_session_id, v4_snapshot, updated_at
                from witcode_session_runtime
                where session_id = ?1
                "#,
                params![session_id],
                |row| {
                    let snapshot_text: Option<String> = row.get(5)?;
                    Ok(RuntimeMeta {
                        state_revision: row.get(0)?,
                        event_seq: row.get(1)?,
                        delivery_kind: row.get(2)?,
                        closed: row.get::<_, i64>(3)? != 0,
                        remote_session_id: row.get(4)?,
                        v4_snapshot: snapshot_text
                            .and_then(|text| serde_json::from_str::<Json>(&text).ok()),
                        updated_at: row.get(6)?,
                    })
                },
            )
            .optional()
            .map_err(|error| storage_error("read session runtime meta", error))
    }

    pub(crate) fn upsert_runtime_meta(
        &self,
        session_id: &str,
        meta: &RuntimeMeta,
    ) -> Result<(), Error> {
        let snapshot_text = meta.v4_snapshot.as_ref().map(Json::to_string);
        self.connection()
            .execute(
                r#"
                insert into witcode_session_runtime (
                  session_id, state_revision, event_seq, delivery_kind, closed,
                  remote_session_id, v4_snapshot, updated_at
                ) values (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
                on conflict(session_id) do update set
                  state_revision = excluded.state_revision,
                  event_seq = excluded.event_seq,
                  delivery_kind = excluded.delivery_kind,
                  closed = excluded.closed,
                  remote_session_id = excluded.remote_session_id,
                  v4_snapshot = excluded.v4_snapshot,
                  updated_at = excluded.updated_at
                "#,
                params![
                    session_id,
                    meta.state_revision,
                    meta.event_seq,
                    meta.delivery_kind,
                    i64::from(meta.closed),
                    meta.remote_session_id,
                    snapshot_text,
                    meta.updated_at,
                ],
            )
            .map_err(|error| storage_error("upsert session runtime meta", error))?;
        Ok(())
    }

    pub(crate) fn append_event(&self, session_id: &str, event: &Json) -> Result<(), Error> {
        let seq = event
            .get("seq")
            .and_then(Json::as_i64)
            .ok_or_else(|| Error::new("event.seq must be an integer"))?;
        let event_id = event
            .get("eventId")
            .and_then(Json::as_str)
            .ok_or_else(|| Error::new("event.eventId must be a string"))?;
        let turn_id = event.get("turnId").and_then(Json::as_str);
        let trace_id = event.get("traceId").and_then(Json::as_str);
        let timestamp = event.get("timestamp").and_then(Json::as_i64).unwrap_or(0);
        let delivery_kind = event.get("deliveryKind").and_then(Json::as_str);
        let event_type = event
            .get("type")
            .and_then(Json::as_str)
            .ok_or_else(|| Error::new("event.type must be a string"))?;
        let payload = event
            .get("payload")
            .filter(|value| !value.is_null())
            .map(Json::to_string);
        self.connection()
            .execute(
                r#"
                insert or replace into witcode_session_events (
                  session_id, seq, event_id, turn_id, trace_id, timestamp,
                  delivery_kind, type, payload
                ) values (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
                "#,
                params![
                    session_id,
                    seq,
                    event_id,
                    turn_id,
                    trace_id,
                    timestamp,
                    delivery_kind,
                    event_type,
                    payload,
                ],
            )
            .map_err(|error| storage_error("append session event", error))?;
        Ok(())
    }

    pub(crate) fn read_events(
        &self,
        session_id: &str,
        after_seq: Option<i64>,
        limit: Option<usize>,
    ) -> Result<Vec<Json>, Error> {
        let mut sql = String::from(
            "select event_id, turn_id, trace_id, timestamp, delivery_kind, seq, type, payload \
             from witcode_session_events where session_id = ?1",
        );
        let mut values: Vec<SqlValue> = vec![SqlValue::Text(session_id.to_string())];
        if let Some(after_seq) = after_seq {
            sql.push_str(" and seq > ?");
            values.push(SqlValue::Integer(after_seq));
        }
        sql.push_str(" order by seq asc");
        if let Some(limit) = limit {
            sql.push_str(" limit ?");
            values.push(SqlValue::Integer(limit as i64));
        }
        let mut statement = self
            .connection()
            .prepare(&sql)
            .map_err(|error| storage_error("prepare read events", error))?;
        let rows = statement
            .query_map(params_from_iter(values.iter()), |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, Option<String>>(1)?,
                    row.get::<_, Option<String>>(2)?,
                    row.get::<_, i64>(3)?,
                    row.get::<_, Option<String>>(4)?,
                    row.get::<_, i64>(5)?,
                    row.get::<_, String>(6)?,
                    row.get::<_, Option<String>>(7)?,
                ))
            })
            .map_err(|error| storage_error("query session events", error))?;
        let mut events = Vec::new();
        for row in rows {
            let (
                event_id,
                turn_id,
                trace_id,
                timestamp,
                delivery_kind,
                seq,
                event_type,
                payload_text,
            ) = row.map_err(|error| storage_error("read session event row", error))?;
            let mut event = Map::new();
            event.insert("eventId".to_string(), Json::String(event_id));
            event.insert(
                "sessionId".to_string(),
                Json::String(session_id.to_string()),
            );
            if let Some(turn_id) = turn_id.filter(|value| !value.is_empty()) {
                event.insert("turnId".to_string(), Json::String(turn_id));
            }
            event.insert("seq".to_string(), json!(seq));
            if let Some(trace_id) = trace_id.filter(|value| !value.is_empty()) {
                event.insert("traceId".to_string(), Json::String(trace_id));
            }
            event.insert("timestamp".to_string(), json!(timestamp.max(0)));
            if let Some(delivery_kind) = delivery_kind.filter(|value| !value.is_empty()) {
                event.insert("deliveryKind".to_string(), Json::String(delivery_kind));
            }
            event.insert("type".to_string(), Json::String(event_type));
            if let Some(payload_text) = payload_text {
                if let Ok(payload) = serde_json::from_str::<Json>(&payload_text) {
                    if !payload.is_null() {
                        event.insert("payload".to_string(), payload);
                    }
                }
            }
            events.push(Json::Object(event));
        }
        Ok(events)
    }

    pub(crate) fn last_event_seq(&self, session_id: &str) -> Result<i64, Error> {
        self.connection()
            .query_row(
                "select coalesce(max(seq), 0) from witcode_session_events where session_id = ?1",
                params![session_id],
                |row| row.get::<_, i64>(0),
            )
            .map_err(|error| storage_error("read last session event seq", error))
    }
}

/// Upstream `slugifyImportedSession`: lowercase, non `[a-z0-9._-]` runs to `-`,
/// trim leading/trailing `-`, cap at 120 chars, fallback `"imported-session"`.
pub(crate) fn slugify_imported_session(value: &str) -> String {
    let lowered = value.to_ascii_lowercase();
    let mut slug = String::new();
    let mut last_dash = false;
    for ch in lowered.chars() {
        let allowed =
            ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '.' || ch == '_' || ch == '-';
        if allowed {
            slug.push(ch);
            last_dash = ch == '-';
        } else if !last_dash {
            slug.push('-');
            last_dash = true;
        }
    }
    let trimmed = slug.trim_matches('-');
    let capped: String = trimmed.chars().take(120).collect();
    let capped = capped.trim_end_matches('-').to_string();
    if capped.is_empty() {
        "imported-session".to_string()
    } else {
        capped
    }
}

/// Upstream `projectIdFromDirectory`: `proj_${slugify(directory).slice(0, 80) || "default"}`.
pub(crate) fn project_id_from_directory(directory: &str) -> String {
    let lowered = directory.to_ascii_lowercase();
    let mut slug = String::new();
    let mut last_dash = false;
    for ch in lowered.chars() {
        let allowed =
            ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '.' || ch == '_' || ch == '-';
        if allowed {
            slug.push(ch);
            last_dash = ch == '-';
        } else if !last_dash {
            slug.push('-');
            last_dash = true;
        }
    }
    let trimmed = slug.trim_matches('-');
    let capped: String = trimmed.chars().take(80).collect();
    let capped = capped.trim_end_matches('-');
    let suffix = if capped.is_empty() { "default" } else { capped };
    format!("proj_{suffix}")
}
