//! SQLite repository for `off_peak_tasks` (mirrors upstream `offPeakTaskRepo.ts`).
//!
//! The database file is the workspace `tasks-index.sqlite`; schema, migrations
//! and backup handling come from `witcode-storage` (`TasksIndexDatabase`).

use std::path::{Path, PathBuf};
use std::sync::Mutex;

use rusqlite::{params, Connection, OptionalExtension, Row};
use serde_json::Value as Json;
use uuid::Uuid;
use witcode_storage::sqlite::tasks_index::{TasksIndexDatabase, TasksIndexOptions};

use crate::error::{ServiceError, ServiceResult};
use crate::model_selection::ModelSelection;
use crate::off_peak::types::{
    resolve_workspace_key, OffPeakCreateParams, OffPeakModelSelectionIssue, OffPeakTask,
    OffPeakTaskStatus, OFF_PEAK_CLAIM_STALE_MS, OFF_PEAK_TERMINAL_STATUSES,
};
use crate::util::lock;

const TERMINAL_SQL_LIST: &str = "'completed', 'failed', 'cancelled'";

pub fn is_off_peak_terminal_status(status: OffPeakTaskStatus) -> bool {
    OFF_PEAK_TERMINAL_STATUSES.contains(&status.as_str())
}

#[derive(Debug, Clone, Default)]
pub struct CreateTaskOptions {
    pub off_peak_task_id: Option<String>,
    pub server_ticket_id: Option<String>,
    pub registered_at: Option<i64>,
    pub queue_position: Option<i64>,
    pub schedulable: bool,
    pub now: Option<i64>,
}

#[derive(Debug, Clone, Default)]
pub struct SchedulingSnapshotPatch {
    pub schedulable: Option<bool>,
    pub queue_position: Option<Option<i64>>,
    pub next_poll_at: Option<Option<i64>>,
    pub server_ticket_id: Option<String>,
    pub registered_at: Option<i64>,
}

#[derive(Debug, Clone)]
pub struct MarkTerminalOptions {
    pub status: OffPeakTaskStatus,
    pub ended_at: i64,
    pub failure_reason: Option<String>,
    pub files_changed: Option<i64>,
    pub dispatch_error: Option<String>,
    pub expected: Option<(OffPeakTaskStatus, Option<String>)>,
}

/// `INSERT` hit `idx_off_peak_bound_active` (concurrent bound-session create).
pub fn is_off_peak_bound_session_conflict(error: &ServiceError) -> bool {
    error.message.contains(
        "UNIQUE constraint failed: off_peak_tasks.workspace_key, off_peak_tasks.session_id",
    )
}

fn status_error(raw: &str) -> rusqlite::Error {
    rusqlite::Error::FromSqlConversionFailure(
        0,
        rusqlite::types::Type::Text,
        Box::new(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("unknown off-peak task status: {raw}"),
        )),
    )
}

fn read_model_selection(row: &Row<'_>) -> Option<ModelSelection> {
    let raw: Option<String> = row.get("model_selection").ok()?;
    let raw = raw?;
    let value: Json = serde_json::from_str(&raw).ok()?;
    ModelSelection::from_json(&value).ok()
}

fn row_to_task(row: &Row<'_>) -> rusqlite::Result<OffPeakTask> {
    let status_raw: String = row.get("status")?;
    let status = OffPeakTaskStatus::parse(&status_raw).ok_or_else(|| status_error(&status_raw))?;
    let model_selection = read_model_selection(row);
    let model_selection_issue = if model_selection.is_none() {
        Some(OffPeakModelSelectionIssue::repair_required())
    } else {
        None
    };
    let additional_raw: Option<String> = row.get("additional_directories")?;
    let additional_directories = match additional_raw {
        None => None,
        Some(raw) => match serde_json::from_str::<Json>(&raw) {
            Ok(Json::Array(items)) => {
                let directories: Vec<String> = items
                    .into_iter()
                    .filter_map(|item| item.as_str().map(str::to_owned))
                    .collect();
                Some(directories)
            }
            _ => None,
        },
    };
    let schedulable_raw: i64 = row.get("schedulable")?;
    Ok(OffPeakTask {
        off_peak_task_id: row.get("off_peak_task_id")?,
        server_ticket_id: row.get("server_ticket_id")?,
        title: row.get("title")?,
        conversation_id: row.get("conversation_id")?,
        session_id: row.get("session_id")?,
        session_title: row.get("session_title").ok().flatten(),
        prompt: row.get("prompt")?,
        permission_mode: row.get("permission_mode")?,
        model_selection,
        model_selection_issue,
        workspace_key: row.get("workspace_key")?,
        workspace_path: row.get("workspace_path")?,
        workspace_identity: row.get("workspace_identity")?,
        project_id: row.get("project_id")?,
        host_id: row.get("host_id")?,
        additional_directories,
        status,
        queued_at: row.get("queued_at")?,
        started_at: row.get("started_at")?,
        ended_at: row.get("ended_at")?,
        failure_reason: row.get("failure_reason")?,
        files_changed: row.get("files_changed")?,
        settled_at: row.get("settled_at")?,
        history_deleted_at: row.get("history_deleted_at")?,
        registered_at: row.get("registered_at")?,
        schedulable: schedulable_raw == 1,
        queue_position: row.get("queue_position")?,
        next_poll_at: row.get("next_poll_at")?,
        created_at: row.get("created_at")?,
        updated_at: row.get("updated_at")?,
    })
}

fn get_task(conn: &Connection, id: &str) -> rusqlite::Result<Option<OffPeakTask>> {
    conn.query_row(
        "SELECT t.*, NULL AS session_title FROM off_peak_tasks t WHERE t.off_peak_task_id = ?1",
        params![id],
        row_to_task,
    )
    .optional()
}

fn has_tasks_table(conn: &Connection) -> rusqlite::Result<bool> {
    let hit: Option<i64> = conn
        .query_row(
            "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'tasks'",
            [],
            |row| row.get(0),
        )
        .optional()?;
    Ok(hit.is_some())
}

fn list_tasks(
    conn: &Connection,
    workspace_key: Option<&str>,
) -> rusqlite::Result<Vec<OffPeakTask>> {
    if has_tasks_table(conn)? {
        let sql = "SELECT t.*, s.title AS session_title FROM off_peak_tasks t \
                   LEFT JOIN tasks s ON s.workspace_key = t.workspace_key AND s.task_id = t.session_id \
                   WHERE (?1 IS NULL OR t.workspace_key = ?1) \
                   ORDER BY t.created_at DESC";
        let mut statement = conn.prepare(sql)?;
        let rows = statement.query_map(params![workspace_key], row_to_task)?;
        rows.collect()
    } else {
        let sql = "SELECT t.*, NULL AS session_title FROM off_peak_tasks t \
                   WHERE (?1 IS NULL OR t.workspace_key = ?1) \
                   ORDER BY t.created_at DESC";
        let mut statement = conn.prepare(sql)?;
        let rows = statement.query_map(params![workspace_key], row_to_task)?;
        rows.collect()
    }
}

/// `off_peak_tasks` repository.
pub struct OffPeakTaskRepo {
    path: PathBuf,
    db: Mutex<Option<TasksIndexDatabase>>,
}

impl OffPeakTaskRepo {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self {
            path: path.into(),
            db: Mutex::new(None),
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    fn with_conn<T>(
        &self,
        operation: impl FnOnce(&Connection) -> rusqlite::Result<T>,
    ) -> ServiceResult<T> {
        let mut guard = lock(&self.db);
        if guard.is_none() {
            let database = TasksIndexDatabase::open(&self.path, TasksIndexOptions::default())?;
            *guard = Some(database);
        }
        let conn = guard
            .as_ref()
            .map(TasksIndexDatabase::connection)
            .ok_or_else(|| ServiceError::new("off-peak repository is not initialized"))?;
        operation(conn)
            .map_err(|error| ServiceError::new(format!("off-peak repository error: {error}")))
    }

    pub fn create(
        &self,
        params: &OffPeakCreateParams,
        options: &CreateTaskOptions,
    ) -> ServiceResult<OffPeakTask> {
        if let Some(directories) = &params.additional_directories {
            if directories.len() > 256 || directories.iter().any(|directory| directory.is_empty()) {
                return Err(ServiceError::new(
                    "additionalDirectories must contain 1..=256 non-empty strings",
                ));
            }
        }
        let additional_json = match &params.additional_directories {
            None => None,
            Some(directories) => Some(serde_json::to_string(directories)?),
        };
        let now = options.now.unwrap_or_else(crate::util::now_ms);
        let off_peak_task_id = options
            .off_peak_task_id
            .clone()
            .unwrap_or_else(|| format!("offpeak-{}", Uuid::new_v4()));
        let workspace_key =
            resolve_workspace_key(&params.workspace_path, params.workspace_identity.as_deref());
        let model_selection = params.model_selection.to_json().to_string();
        let id_for_lookup = off_peak_task_id.clone();
        let task = self.with_conn(|conn| {
            conn.execute(
                "INSERT INTO off_peak_tasks (
                    off_peak_task_id, server_ticket_id, title, conversation_id, session_id,
                    prompt, permission_mode, model, thought_level, model_selection,
                    workspace_key, workspace_path, workspace_identity, project_id, host_id,
                    additional_directories, status, queued_at, registered_at, schedulable,
                    queue_position, claim_running, attempt_count, created_at, updated_at
                ) VALUES (
                    ?1, ?2, ?3, NULL, ?4,
                    ?5, ?6, NULL, NULL, ?7,
                    ?8, ?9, ?10, ?11, ?12,
                    ?13, 'queued', ?14, ?15, ?16,
                    ?17, 0, 0, ?14, ?14
                )",
                params![
                    off_peak_task_id,
                    options.server_ticket_id,
                    params.title,
                    params.bound_session_id,
                    params.prompt,
                    params.permission_mode,
                    model_selection,
                    workspace_key,
                    params.workspace_path,
                    params.workspace_identity,
                    params.project_id,
                    params.host_id,
                    additional_json,
                    now,
                    options.registered_at,
                    if options.schedulable { 1_i64 } else { 0_i64 },
                    options.queue_position,
                ],
            )?;
            get_task(conn, &id_for_lookup)?.ok_or(rusqlite::Error::QueryReturnedNoRows)
        })?;
        Ok(task)
    }

    pub fn list(&self) -> ServiceResult<Vec<OffPeakTask>> {
        self.with_conn(|conn| list_tasks(conn, None))
    }

    pub fn list_scope(
        &self,
        workspace_path: Option<&str>,
        workspace_identity: Option<&str>,
    ) -> ServiceResult<Vec<OffPeakTask>> {
        let workspace_key =
            workspace_path.map(|path| resolve_workspace_key(path, workspace_identity));
        self.with_conn(|conn| list_tasks(conn, workspace_key.as_deref()))
    }

    pub fn get(&self, off_peak_task_id: &str) -> ServiceResult<Option<OffPeakTask>> {
        self.with_conn(|conn| get_task(conn, off_peak_task_id))
    }

    pub fn delete(&self, off_peak_task_id: &str) -> ServiceResult<()> {
        self.with_conn(|conn| {
            conn.execute(
                "DELETE FROM off_peak_tasks WHERE off_peak_task_id = ?1",
                params![off_peak_task_id],
            )?;
            Ok(())
        })
    }

    pub fn mark_history_deleted(
        &self,
        off_peak_task_id: &str,
        now: i64,
    ) -> ServiceResult<Option<OffPeakTask>> {
        self.with_conn(|conn| {
            let Some(row) = get_task(conn, off_peak_task_id)? else {
                return Ok(None);
            };
            if row.started_at.is_none() || row.history_deleted_at.is_some() {
                return Ok(Some(row));
            }
            conn.execute(
                "UPDATE off_peak_tasks SET history_deleted_at = ?2, updated_at = ?2 \
                 WHERE off_peak_task_id = ?1 AND started_at IS NOT NULL",
                params![off_peak_task_id, now],
            )?;
            get_task(conn, off_peak_task_id)
        })
    }

    pub fn count_non_terminal(&self) -> ServiceResult<i64> {
        self.with_conn(|conn| {
            conn.query_row(
                &format!(
                    "SELECT COUNT(*) AS n FROM off_peak_tasks WHERE status NOT IN ({TERMINAL_SQL_LIST})"
                ),
                [],
                |row| row.get(0),
            )
        })
    }

    pub fn count_active(&self) -> ServiceResult<i64> {
        self.with_conn(|conn| {
            conn.query_row(
                "SELECT COUNT(*) AS n FROM off_peak_tasks WHERE status = 'running'",
                [],
                |row| row.get(0),
            )
        })
    }

    pub fn has_active_bound_task(
        &self,
        workspace_key: &str,
        session_id: &str,
    ) -> ServiceResult<bool> {
        self.with_conn(|conn| {
            let hit: Option<i64> = conn
                .query_row(
                    &format!(
                        "SELECT 1 AS hit FROM off_peak_tasks \
                         WHERE workspace_key = ?1 AND session_id = ?2 \
                           AND status NOT IN ({TERMINAL_SQL_LIST}) LIMIT 1"
                    ),
                    params![workspace_key, session_id],
                    |row| row.get(0),
                )
                .optional()?;
            Ok(hit.is_some())
        })
    }

    pub fn update_editable_fields(
        &self,
        off_peak_task_id: &str,
        title: Option<&str>,
        prompt: Option<&str>,
        permission_mode: Option<&str>,
        model_selection: &ModelSelection,
        now: i64,
    ) -> ServiceResult<Option<OffPeakTask>> {
        let serialized = model_selection.to_json().to_string();
        self.with_conn(|conn| {
            let Some(row) = get_task(conn, off_peak_task_id)? else {
                return Ok(None);
            };
            if row.status != OffPeakTaskStatus::Queued && row.status != OffPeakTaskStatus::Paused {
                return Ok(None);
            }
            let next_title = title.unwrap_or(&row.title);
            let next_prompt = prompt.unwrap_or(&row.prompt);
            let next_permission_mode = permission_mode.unwrap_or(&row.permission_mode);
            conn.execute(
                "UPDATE off_peak_tasks SET \
                    title = ?2, prompt = ?3, permission_mode = ?4, \
                    model_selection = ?5, updated_at = ?6 \
                 WHERE off_peak_task_id = ?1",
                params![
                    off_peak_task_id,
                    next_title,
                    next_prompt,
                    next_permission_mode,
                    serialized,
                    now
                ],
            )?;
            get_task(conn, off_peak_task_id)
        })
    }

    pub fn update_scheduling_snapshot(
        &self,
        off_peak_task_id: &str,
        patch: &SchedulingSnapshotPatch,
        now: i64,
    ) -> ServiceResult<()> {
        self.with_conn(|conn| {
            let Some(row) = get_task(conn, off_peak_task_id)? else {
                return Ok(());
            };
            let schedulable = patch.schedulable.unwrap_or(row.schedulable);
            let queue_position = patch.queue_position.unwrap_or(row.queue_position);
            let next_poll_at = patch.next_poll_at.unwrap_or(row.next_poll_at);
            let server_ticket_id = patch.server_ticket_id.clone().or(row.server_ticket_id);
            let registered_at = patch.registered_at.or(row.registered_at);
            conn.execute(
                "UPDATE off_peak_tasks SET \
                    schedulable = ?2, queue_position = ?3, next_poll_at = ?4, \
                    server_ticket_id = ?5, registered_at = ?6, updated_at = ?7 \
                 WHERE off_peak_task_id = ?1",
                params![
                    off_peak_task_id,
                    if schedulable { 1_i64 } else { 0_i64 },
                    queue_position,
                    next_poll_at,
                    server_ticket_id,
                    registered_at,
                    now,
                ],
            )?;
            Ok(())
        })
    }

    /// Replaces the active ticket id of a task that is still running. The
    /// status guard makes the handoff atomic so a late renewal can never
    /// rewrite the ticket of a task that already reached a terminal state.
    pub fn update_running_ticket(
        &self,
        off_peak_task_id: &str,
        ticket_id: &str,
        now: i64,
    ) -> ServiceResult<Option<OffPeakTask>> {
        self.with_conn(|conn| {
            let changed = conn.execute(
                "UPDATE off_peak_tasks SET server_ticket_id = ?2, updated_at = ?3 \
                 WHERE off_peak_task_id = ?1 AND status = 'running'",
                params![off_peak_task_id, ticket_id, now],
            )?;
            if changed != 1 {
                return Ok(None);
            }
            get_task(conn, off_peak_task_id)
        })
    }

    /// Single-flight claim of due `queued` + `schedulable` tasks in FIFO order.
    pub fn claim_due(&self, now: i64) -> ServiceResult<Vec<OffPeakTask>> {
        self.with_conn(|conn| {
            conn.execute_batch("BEGIN IMMEDIATE")?;
            let result = (|| -> rusqlite::Result<Vec<OffPeakTask>> {
                conn.execute(
                    "UPDATE off_peak_tasks \
                     SET claim_running = 0, claimed_at = NULL \
                     WHERE claim_running = 1 AND claimed_at IS NOT NULL AND claimed_at <= ?1",
                    params![now - OFF_PEAK_CLAIM_STALE_MS],
                )?;
                let mut statement = conn.prepare(
                    "SELECT t.*, NULL AS session_title FROM off_peak_tasks t \
                     WHERE t.status = 'queued' AND t.schedulable = 1 AND t.claim_running = 0 \
                     ORDER BY t.queued_at ASC, t.created_at ASC",
                )?;
                let due_rows: Vec<OffPeakTask> = statement
                    .query_map([], row_to_task)?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                let mut claimed = Vec::new();
                for row in due_rows {
                    if row.model_selection.is_none() {
                        continue;
                    }
                    let changed = conn.execute(
                        "UPDATE off_peak_tasks \
                         SET claim_running = 1, claimed_at = ?2, updated_at = ?2 \
                         WHERE off_peak_task_id = ?1 AND claim_running = 0",
                        params![row.off_peak_task_id, now],
                    )?;
                    if changed == 1 {
                        claimed.push(row);
                    }
                }
                Ok(claimed)
            })();
            match result {
                Ok(claimed) => {
                    conn.execute_batch("COMMIT")?;
                    Ok(claimed)
                }
                Err(error) => {
                    let _ = conn.execute_batch("ROLLBACK");
                    Err(error)
                }
            }
        })
    }

    pub fn mark_running(
        &self,
        off_peak_task_id: &str,
        started_at: i64,
        conversation_id: Option<&str>,
        session_id: Option<&str>,
        server_ticket_id: Option<&str>,
    ) -> ServiceResult<Option<OffPeakTask>> {
        self.with_conn(|conn| {
            let changed = conn.execute(
                "UPDATE off_peak_tasks SET \
                    status = 'running', \
                    started_at = COALESCE(started_at, ?2), \
                    conversation_id = COALESCE(?3, conversation_id), \
                    session_id = COALESCE(?4, session_id), \
                    server_ticket_id = COALESCE(?5, server_ticket_id), \
                    claim_running = 0, claimed_at = NULL, last_error = NULL, updated_at = ?2 \
                 WHERE off_peak_task_id = ?1 AND status = 'queued'",
                params![
                    off_peak_task_id,
                    started_at,
                    conversation_id,
                    session_id,
                    server_ticket_id
                ],
            )?;
            if changed != 1 {
                return Ok(None);
            }
            get_task(conn, off_peak_task_id)
        })
    }

    pub fn mark_terminal(
        &self,
        off_peak_task_id: &str,
        options: &MarkTerminalOptions,
    ) -> ServiceResult<Option<OffPeakTask>> {
        let expected_status = options.expected.as_ref().map(|(status, _)| status.as_str());
        let expected_ticket = options
            .expected
            .as_ref()
            .and_then(|(_, ticket)| ticket.clone());
        let dispatch_attempt_inc = if options.dispatch_error.is_some() {
            1_i64
        } else {
            0_i64
        };
        self.with_conn(|conn| {
            let changed = conn.execute(
                &format!(
                    "UPDATE off_peak_tasks SET \
                        status = ?2, ended_at = ?3, failure_reason = ?4, \
                        files_changed = COALESCE(?5, files_changed), \
                        attempt_count = attempt_count + ?6, \
                        last_error = COALESCE(?7, last_error), \
                        schedulable = 0, claim_running = 0, claimed_at = NULL, updated_at = ?3 \
                     WHERE off_peak_task_id = ?1 AND status NOT IN ({TERMINAL_SQL_LIST}) \
                       AND (?8 IS NULL OR (status = ?8 AND server_ticket_id IS ?9))"
                ),
                params![
                    off_peak_task_id,
                    options.status.as_str(),
                    options.ended_at,
                    options.failure_reason,
                    options.files_changed,
                    dispatch_attempt_inc,
                    options.dispatch_error,
                    expected_status,
                    expected_ticket,
                ],
            )?;
            if changed != 1 {
                return Ok(None);
            }
            get_task(conn, off_peak_task_id)
        })
    }

    pub fn set_paused(
        &self,
        off_peak_task_id: &str,
        paused: bool,
        now: i64,
    ) -> ServiceResult<Option<OffPeakTask>> {
        let (from, to) = if paused {
            ("queued", "paused")
        } else {
            ("paused", "queued")
        };
        self.with_conn(|conn| {
            let changed = conn.execute(
                "UPDATE off_peak_tasks SET status = ?3, updated_at = ?4 \
                 WHERE off_peak_task_id = ?1 AND status = ?2 AND claim_running = 0",
                params![off_peak_task_id, from, to, now],
            )?;
            if changed != 1 {
                return Ok(None);
            }
            get_task(conn, off_peak_task_id)
        })
    }

    pub fn release_claim(
        &self,
        off_peak_task_id: &str,
        error: Option<&str>,
        now: i64,
    ) -> ServiceResult<()> {
        self.with_conn(|conn| {
            conn.execute(
                "UPDATE off_peak_tasks SET \
                    claim_running = 0, claimed_at = NULL, \
                    attempt_count = attempt_count + ?2, \
                    last_error = COALESCE(?3, last_error), updated_at = ?4 \
                 WHERE off_peak_task_id = ?1 AND claim_running = 1",
                params![
                    off_peak_task_id,
                    if error.is_some() { 1_i64 } else { 0_i64 },
                    error,
                    now
                ],
            )?;
            Ok(())
        })
    }

    pub fn recover_interrupted(&self, now: i64) -> ServiceResult<u64> {
        self.with_conn(|conn| {
            conn.execute_batch("BEGIN IMMEDIATE")?;
            let result = (|| -> rusqlite::Result<u64> {
                let recovered = conn.execute(
                    "UPDATE off_peak_tasks SET status = 'queued', claim_running = 0, \
                        claimed_at = NULL, updated_at = ?1 WHERE status = 'running'",
                    params![now],
                )?;
                conn.execute(
                    "UPDATE off_peak_tasks SET claim_running = 0, claimed_at = NULL, \
                        updated_at = ?1 WHERE claim_running = 1 AND claimed_at IS NOT NULL \
                        AND claimed_at <= ?2",
                    params![now, now - OFF_PEAK_CLAIM_STALE_MS],
                )?;
                Ok(recovered as u64)
            })();
            match result {
                Ok(count) => {
                    conn.execute_batch("COMMIT")?;
                    Ok(count)
                }
                Err(error) => {
                    let _ = conn.execute_batch("ROLLBACK");
                    Err(error)
                }
            }
        })
    }

    pub fn requeue_for_continuation(
        &self,
        off_peak_task_id: &str,
        now: i64,
    ) -> ServiceResult<Option<OffPeakTask>> {
        self.with_conn(|conn| {
            let changed = conn.execute(
                "UPDATE off_peak_tasks SET status = 'queued', schedulable = 0, \
                    queue_position = NULL, claim_running = 0, claimed_at = NULL, updated_at = ?2 \
                 WHERE off_peak_task_id = ?1 AND status = 'running'",
                params![off_peak_task_id, now],
            )?;
            if changed != 1 {
                return Ok(None);
            }
            get_task(conn, off_peak_task_id)
        })
    }

    pub fn invalidate_model_selection(
        &self,
        off_peak_task_id: &str,
        model_selection: &ModelSelection,
        now: i64,
    ) -> ServiceResult<Option<OffPeakTask>> {
        self.with_conn(|conn| {
            conn.execute_batch("BEGIN IMMEDIATE")?;
            let result = (|| -> rusqlite::Result<Option<OffPeakTask>> {
                let Some(current) = get_task(conn, off_peak_task_id)? else {
                    return Ok(None);
                };
                if let Some(current_selection) = &current.model_selection {
                    if current_selection != model_selection {
                        return Ok(Some(current));
                    }
                }
                conn.execute(
                    "UPDATE off_peak_tasks SET model = ?2, thought_level = ?3, \
                        model_selection = NULL, schedulable = 0, updated_at = ?4 \
                     WHERE off_peak_task_id = ?1",
                    params![
                        off_peak_task_id,
                        model_selection.model_id,
                        model_selection.reasoning_level(),
                        now
                    ],
                )?;
                get_task(conn, off_peak_task_id)
            })();
            match result {
                Ok(task) => {
                    conn.execute_batch("COMMIT")?;
                    Ok(task)
                }
                Err(error) => {
                    let _ = conn.execute_batch("ROLLBACK");
                    Err(error)
                }
            }
        })
    }

    pub fn list_non_terminal(&self) -> ServiceResult<Vec<OffPeakTask>> {
        self.with_conn(|conn| {
            let mut statement = conn.prepare(&format!(
                "SELECT t.*, NULL AS session_title FROM off_peak_tasks t \
                 WHERE t.status NOT IN ({TERMINAL_SQL_LIST}) ORDER BY t.queued_at ASC"
            ))?;
            let rows = statement.query_map([], row_to_task)?;
            rows.collect()
        })
    }

    pub fn mark_settled(&self, off_peak_task_id: &str, settled_at: i64) -> ServiceResult<()> {
        self.with_conn(|conn| {
            conn.execute(
                &format!(
                    "UPDATE off_peak_tasks SET settled_at = ?2, updated_at = ?2 \
                     WHERE off_peak_task_id = ?1 AND status IN ({TERMINAL_SQL_LIST})"
                ),
                params![off_peak_task_id, settled_at],
            )?;
            Ok(())
        })
    }

    pub fn list_unsettled_terminal(&self) -> ServiceResult<Vec<OffPeakTask>> {
        self.with_conn(|conn| {
            let mut statement = conn.prepare(&format!(
                "SELECT t.*, NULL AS session_title FROM off_peak_tasks t \
                 WHERE t.status IN ({TERMINAL_SQL_LIST}) AND t.settled_at IS NULL \
                 ORDER BY t.ended_at ASC"
            ))?;
            let rows = statement.query_map([], row_to_task)?;
            rows.collect()
        })
    }
}
