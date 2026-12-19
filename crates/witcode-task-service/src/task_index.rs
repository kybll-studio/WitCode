//! `tasks-index.sqlite` persistence for the `witcode-task` service.
//!
//! Mirrors upstream `taskIndexRepo.ts` semantics on the schema created by
//! `witcode-storage` (tasks migrations + project migrations): listing/search,
//! pin/unread CAS watermarks, archive/unarchive, rename, soft delete, purge
//! receipts and physical deletion bookkeeping.

use std::collections::HashMap;
use std::path::Path;

use rusqlite::types::Value as SqlValue;
use rusqlite::{params, params_from_iter, Connection, OptionalExtension, Row};
use serde_json::{Map, Value as Json};
use witcode_rpc::Error;
use witcode_storage::sqlite::project_identity::resolve_workspace_key;
use witcode_storage::sqlite::tasks_index::{TasksIndexDatabase, TasksIndexOptions};

use crate::wire::now_ms;

const MAX_SEARCHABLE_TEXT_CHARS: usize = 200_000;
const SEARCH_SNIPPET_PREFIX_RADIUS: usize = 20;
const SEARCH_SNIPPET_SUFFIX_RADIUS: usize = 72;
const SEARCH_SNIPPET_MAX_CHARS: usize = 140;
const SEARCH_SNIPPET_LIMIT: usize = 4;

const TASK_SELECT_COLUMNS: &str =
    "workspace_key, workspace_path, workspace_identity, task_id, title, \
    task_status, provider, mode, model, migration_source, forked_from_task_id, \
    cron_automation_id, off_peak_task_id, created_at, updated_at, unread_at, \
    last_unread_at, pinned, archived, deleted, title_overridden, searchable_text, \
    meta_json, cli_title, cli_title_source, cli_created_at, cli_updated_at, \
    cli_last_outcome, cli_deleted, handoff_pending, root_path, worktree_root";

const MANAGED_META_KEYS: [&str; 21] = [
    "taskId",
    "workspacePath",
    "workspaceIdentity",
    "title",
    "titleOverridden",
    "createdAt",
    "updatedAt",
    "status",
    "unreadAt",
    "mode",
    "model",
    "provider",
    "migrationSource",
    "forkedFromTaskId",
    "cronAutomationId",
    "offPeakTaskId",
    "worktreeRoot",
    "cwd",
    "worktree_root",
    "traceId",
    "serverDisplayName",
];

#[derive(Debug, Clone)]
pub(crate) struct TaskRow {
    pub workspace_key: String,
    pub workspace_path: String,
    pub workspace_identity: Option<String>,
    pub task_id: String,
    pub title: String,
    pub task_status: Option<String>,
    pub provider: Option<String>,
    pub mode: String,
    pub model: Option<String>,
    pub migration_source: Option<String>,
    pub forked_from_task_id: Option<String>,
    pub cron_automation_id: Option<String>,
    pub off_peak_task_id: Option<String>,
    pub created_at: i64,
    pub updated_at: i64,
    pub unread_at: Option<i64>,
    pub last_unread_at: i64,
    pub pinned: bool,
    pub archived: bool,
    pub deleted: bool,
    pub title_overridden: bool,
    pub searchable_text: String,
    pub meta_json: String,
    pub cli_title: Option<String>,
    pub cli_title_source: Option<String>,
    pub cli_created_at: Option<i64>,
    pub cli_updated_at: Option<i64>,
    pub cli_last_outcome: Option<String>,
    pub cli_deleted: Option<i64>,
    pub root_path: Option<String>,
    pub worktree_root: Option<String>,
}

impl TaskRow {
    fn from_row(row: &Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            workspace_key: row.get(0)?,
            workspace_path: row.get(1)?,
            workspace_identity: row.get(2)?,
            task_id: row.get(3)?,
            title: row.get(4)?,
            task_status: row.get(5)?,
            provider: row.get(6)?,
            mode: row.get(7)?,
            model: row.get(8)?,
            migration_source: row.get(9)?,
            forked_from_task_id: row.get(10)?,
            cron_automation_id: row.get(11)?,
            off_peak_task_id: row.get(12)?,
            created_at: row.get(13)?,
            updated_at: row.get(14)?,
            unread_at: row.get(15)?,
            last_unread_at: row.get(16)?,
            pinned: row.get::<_, i64>(17)? != 0,
            archived: row.get::<_, i64>(18)? != 0,
            deleted: row.get::<_, i64>(19)? != 0,
            title_overridden: row.get::<_, i64>(20)? != 0,
            searchable_text: row.get(21)?,
            meta_json: row.get(22)?,
            cli_title: row.get(23)?,
            cli_title_source: row.get(24)?,
            cli_created_at: row.get(25)?,
            cli_updated_at: row.get(26)?,
            cli_last_outcome: row.get(27)?,
            cli_deleted: row.get(28)?,
            root_path: row.get(30)?,
            worktree_root: row.get(31)?,
        })
    }
}

fn storage_error(context: &str, error: impl std::fmt::Display) -> Error {
    Error::new(format!("task index {context}: {error}"))
}

fn parse_object(value: &str) -> Map<String, Json> {
    match serde_json::from_str::<Json>(value) {
        Ok(Json::Object(map)) => map,
        _ => Map::new(),
    }
}

fn clean_meta_map(map: &mut Map<String, Json>) {
    map.remove("worktree_root");
    map.remove("cwd");
    map.remove("worktreeRoot");
}

fn serialize_meta_json(map: &Map<String, Json>) -> String {
    let mut cleaned = map.clone();
    clean_meta_map(&mut cleaned);
    Json::Object(cleaned).to_string()
}

fn map_string(map: &Map<String, Json>, key: &str) -> Option<String> {
    map.get(key)
        .and_then(Json::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
}

fn map_i64(map: &Map<String, Json>, key: &str) -> Option<i64> {
    map.get(key).and_then(crate::wire::as_i64_lossy)
}

fn map_bool(map: &Map<String, Json>, key: &str) -> Option<bool> {
    map.get(key).and_then(Json::as_bool)
}

fn insert_optional_string(map: &mut Map<String, Json>, key: &str, value: Option<&str>) {
    match value.map(str::trim).filter(|value| !value.is_empty()) {
        Some(value) => {
            map.insert(key.to_string(), Json::String(value.to_string()));
        }
        None => {
            map.remove(key);
        }
    }
}

pub(crate) fn truncate_chars(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_string();
    }
    text.chars().take(max_chars).collect()
}

/// Upstream `rowToMeta`.
pub(crate) fn row_to_meta(row: &TaskRow) -> Json {
    let mut meta = parse_object(&row.meta_json);
    let workspace_identity = row
        .workspace_identity
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty() && *value == row.workspace_key)
        .map(str::to_string);
    if let Some(identity) = &workspace_identity {
        meta.insert(
            "workspaceIdentity".to_string(),
            Json::String(identity.clone()),
        );
    } else {
        meta.remove("workspaceIdentity");
    }
    meta.insert("taskId".to_string(), Json::String(row.task_id.clone()));
    if map_string(&meta, "traceId").is_none() {
        meta.insert(
            "traceId".to_string(),
            Json::String(format!("witcode-{}", row.task_id)),
        );
    }
    meta.insert(
        "workspacePath".to_string(),
        Json::String(row.workspace_path.clone()),
    );
    let title_overridden =
        row.title_overridden || row.cli_title_source.as_deref() == Some("custom");
    meta.insert(
        "title".to_string(),
        Json::String(if row.title_overridden {
            row.title.clone()
        } else {
            row.cli_title.clone().unwrap_or_default()
        }),
    );
    meta.insert("titleOverridden".to_string(), Json::Bool(title_overridden));
    meta.insert(
        "createdAt".to_string(),
        Json::from(row.cli_created_at.unwrap_or(0)),
    );
    meta.insert(
        "updatedAt".to_string(),
        Json::from(row.cli_updated_at.unwrap_or(0)),
    );
    match row.cli_last_outcome.as_deref() {
        Some("interrupted") => {
            meta.insert("status".to_string(), Json::String("completed".to_string()));
        }
        Some(outcome) => {
            meta.insert("status".to_string(), Json::String(outcome.to_string()));
        }
        None => match &row.task_status {
            Some(task_status) => {
                meta.insert("status".to_string(), Json::String(task_status.clone()));
            }
            None => {
                meta.remove("status");
            }
        },
    }
    match row.unread_at {
        Some(unread_at) => {
            meta.insert("unreadAt".to_string(), Json::from(unread_at));
        }
        None => {
            meta.remove("unreadAt");
        }
    }
    meta.insert("mode".to_string(), Json::String(row.mode.clone()));
    insert_optional_string(&mut meta, "model", row.model.as_deref());
    if map_string(&meta, "provider").is_none() {
        insert_optional_string(&mut meta, "provider", row.provider.as_deref());
    }
    insert_optional_string(
        &mut meta,
        "migrationSource",
        row.migration_source.as_deref(),
    );
    let forked = map_string(&meta, "forkedFromTaskId").or_else(|| row.forked_from_task_id.clone());
    insert_optional_string(&mut meta, "forkedFromTaskId", forked.as_deref());
    let cron = map_string(&meta, "cronAutomationId").or_else(|| row.cron_automation_id.clone());
    insert_optional_string(&mut meta, "cronAutomationId", cron.as_deref());
    let off_peak = map_string(&meta, "offPeakTaskId").or_else(|| row.off_peak_task_id.clone());
    insert_optional_string(&mut meta, "offPeakTaskId", off_peak.as_deref());
    match &row.worktree_root {
        Some(root) if !root.trim().is_empty() => {
            meta.insert("worktreeRoot".to_string(), Json::String(root.clone()));
        }
        _ => {
            meta.remove("worktreeRoot");
        }
    }
    match &row.root_path {
        Some(root) if !root.trim().is_empty() && root.as_str() != row.workspace_path.as_str() => {
            meta.insert("cwd".to_string(), Json::String(root.clone()));
        }
        _ => {
            meta.remove("cwd");
        }
    }
    Json::Object(meta)
}

fn normalize_snippet_text(text: &str) -> String {
    let collapsed = text.split_whitespace().collect::<Vec<_>>().join(" ");
    truncate_chars(&collapsed, SEARCH_SNIPPET_MAX_CHARS)
}

fn char_to_byte_index(text: &str, char_index: usize) -> usize {
    text.char_indices()
        .nth(char_index)
        .map(|(index, _)| index)
        .unwrap_or(text.len())
}

/// Upstream `buildTaskSearchSnippets`: up to 4 non-overlapping windows around
/// case-insensitive match positions, falling back to a plain summary.
pub(crate) fn build_search_snippets(searchable_text: &str, search: Option<&str>) -> Vec<String> {
    let Some(search) = search.map(str::trim).filter(|value| !value.is_empty()) else {
        return Vec::new();
    };
    if searchable_text.trim().is_empty() {
        return Vec::new();
    }
    let needle: Vec<char> = search.to_lowercase().chars().collect();
    let haystack: Vec<char> = searchable_text.to_lowercase().chars().collect();
    let original: Vec<char> = searchable_text.chars().collect();
    let same_layout = haystack.len() == original.len();
    let mut snippets: Vec<String> = Vec::new();
    let mut windows: Vec<(usize, usize)> = Vec::new();
    if same_layout && !needle.is_empty() && needle.len() <= haystack.len() {
        let mut cursor = 0usize;
        while snippets.len() < SEARCH_SNIPPET_LIMIT && cursor + needle.len() <= haystack.len() {
            let Some(offset) = (cursor..=haystack.len() - needle.len())
                .find(|start| haystack[*start..*start + needle.len()] == needle[..])
            else {
                break;
            };
            let match_start = offset;
            let match_end = offset + needle.len();
            let start = match_start.saturating_sub(SEARCH_SNIPPET_PREFIX_RADIUS);
            let end = (match_end + SEARCH_SNIPPET_SUFFIX_RADIUS).min(original.len());
            let overlaps = windows.iter().any(|(ws, we)| *we > start && *ws < end);
            if !overlaps {
                let prefix = if start > 0 { "..." } else { "" };
                let suffix = if end < original.len() { "..." } else { "" };
                let body: String = original[start..end].iter().collect();
                let snippet = normalize_snippet_text(&format!("{prefix}{body}{suffix}"));
                if !snippet.is_empty() {
                    snippets.push(snippet);
                    windows.push((start, end));
                }
            }
            cursor = match_end.max(offset + 1);
        }
    }
    if snippets.is_empty() {
        let fallback = normalize_snippet_text(searchable_text);
        if !fallback.is_empty() {
            snippets.push(fallback);
        }
    }
    snippets
}

#[allow(dead_code)]
fn _char_index_helper(text: &str, char_index: usize) -> usize {
    char_to_byte_index(text, char_index)
}

#[derive(Debug, Clone)]
pub(crate) struct TaskListScope {
    pub workspace_key: String,
    pub workspace_purpose: Option<String>,
}

#[derive(Debug, Clone)]
pub(crate) struct TaskListQuery {
    pub kind: String,
    pub host_scopes: bool,
    pub scopes: Vec<TaskListScope>,
    pub sort_by: String,
    pub search: Option<String>,
    pub limit: Option<i64>,
    pub task_ids: Option<Vec<String>>,
    pub provider: Option<String>,
    pub host_id: String,
}

#[derive(Debug, Clone)]
pub(crate) struct TaskListResult {
    pub items: Vec<Json>,
    pub total: i64,
    pub has_more: bool,
}

pub(crate) struct TaskIndexStore {
    database: TasksIndexDatabase,
}

impl TaskIndexStore {
    pub(crate) fn open(path: &Path) -> Result<Self, Error> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)
                    .map_err(|error| storage_error("create directory failed", error))?;
            }
        }
        let database = TasksIndexDatabase::open(path, TasksIndexOptions::default())
            .map_err(|error| storage_error("open failed", error))?;
        Ok(Self { database })
    }

    fn get_row(&self, workspace_key: &str, task_id: &str) -> Result<Option<TaskRow>, Error> {
        query_row(self.database.connection(), workspace_key, task_id)
    }

    pub(crate) fn get_task_meta(
        &self,
        workspace_key: &str,
        task_id: &str,
    ) -> Result<Option<Json>, Error> {
        Ok(self
            .get_row(workspace_key, task_id)?
            .filter(|row| !row.deleted)
            .map(|row| row_to_meta(&row)))
    }

    pub(crate) fn find_unique_task_meta(
        &self,
        task_id: &str,
    ) -> Result<Option<(String, Json)>, Error> {
        let mut statement = self
            .database
            .connection()
            .prepare(&format!(
                "SELECT {TASK_SELECT_COLUMNS} FROM tasks WHERE task_id = ?1 AND deleted = 0 \
                 AND coalesce(cli_deleted, 0) = 0 AND cli_created_at IS NOT NULL \
                 ORDER BY cli_updated_at DESC, task_id DESC LIMIT 1"
            ))
            .map_err(|error| storage_error("prepare find task", error))?;
        let row = statement
            .query_row(params![task_id], TaskRow::from_row)
            .optional()
            .map_err(|error| storage_error("query find task", error))?;
        Ok(row.map(|row| {
            let meta = row_to_meta(&row);
            (row.workspace_key.clone(), meta)
        }))
    }

    pub(crate) fn task_is_deleted(
        &self,
        workspace_key: &str,
        task_id: &str,
    ) -> Result<bool, Error> {
        Ok(self
            .get_row(workspace_key, task_id)?
            .map(|row| row.deleted || row.cli_deleted == Some(1))
            .unwrap_or(false))
    }

    /// Inserts a new task row or merges presentation facts into an existing row,
    /// preserving organization state (pin/archive/unread/delete/custom title).
    pub(crate) fn upsert_task_meta(
        &mut self,
        meta: &Json,
        title_source: &str,
        searchable_text: Option<&str>,
    ) -> Result<Json, Error> {
        let meta_map = meta
            .as_object()
            .ok_or_else(|| Error::new("task meta must be an object"))?;
        let task_id = map_string(meta_map, "taskId")
            .ok_or_else(|| Error::new("task meta.taskId is required"))?;
        let workspace_path = map_string(meta_map, "workspacePath")
            .ok_or_else(|| Error::new("task meta.workspacePath is required"))?;
        let workspace_identity = map_string(meta_map, "workspaceIdentity");
        let workspace_key = resolve_workspace_key(&workspace_path, workspace_identity.as_deref());
        let new_title = meta_map
            .get("title")
            .and_then(Json::as_str)
            .unwrap_or("")
            .to_string();
        let new_status = map_string(meta_map, "status");
        let new_provider = map_string(meta_map, "provider");
        let new_mode = map_string(meta_map, "mode").unwrap_or_else(|| "build".to_string());
        let new_model = map_string(meta_map, "model");
        let new_migration = map_string(meta_map, "migrationSource");
        let new_forked = map_string(meta_map, "forkedFromTaskId");
        let new_cron = map_string(meta_map, "cronAutomationId");
        let new_off_peak = map_string(meta_map, "offPeakTaskId");
        let new_created_at = map_i64(meta_map, "createdAt").unwrap_or_else(now_ms);
        let new_updated_at = map_i64(meta_map, "updatedAt").unwrap_or(new_created_at);
        let meta_title_overridden = map_bool(meta_map, "titleOverridden").unwrap_or(false);
        let incoming_worktree_root = map_string(meta_map, "worktreeRoot");
        let incoming_cwd = map_string(meta_map, "cwd");
        let title_source = match title_source.trim() {
            "" => "default",
            other => other,
        };

        let transaction = self
            .database
            .connection_mut()
            .transaction()
            .map_err(|error| storage_error("begin transaction", error))?;
        let existing = query_row(&transaction, &workspace_key, &task_id)?;
        let (persisted_meta_json, final_root_path, final_worktree_root) = match existing.clone() {
            None => {
                let serialized = {
                    let mut map = Map::new();
                    for (key, value) in meta_map {
                        if !MANAGED_META_KEYS.contains(&key.as_str())
                            && !(value.is_null() && key != "target")
                        {
                            map.insert(key.clone(), value.clone());
                        }
                    }
                    map.insert("taskId".to_string(), Json::String(task_id.clone()));
                    map.insert(
                        "workspacePath".to_string(),
                        Json::String(workspace_path.clone()),
                    );
                    if let Some(identity) = &workspace_identity {
                        map.insert(
                            "workspaceIdentity".to_string(),
                            Json::String(identity.clone()),
                        );
                    }
                    map.insert("title".to_string(), Json::String(new_title.clone()));
                    map.insert(
                        "titleOverridden".to_string(),
                        Json::Bool(meta_title_overridden || title_source == "custom"),
                    );
                    map.insert("createdAt".to_string(), Json::from(new_created_at));
                    map.insert("updatedAt".to_string(), Json::from(new_updated_at));
                    insert_optional_string(&mut map, "status", new_status.as_deref());
                    map.insert("mode".to_string(), Json::String(new_mode.clone()));
                    insert_optional_string(&mut map, "model", new_model.as_deref());
                    insert_optional_string(
                        &mut map,
                        "provider",
                        new_provider.as_deref().or(Some("glm")),
                    );
                    insert_optional_string(&mut map, "migrationSource", new_migration.as_deref());
                    insert_optional_string(&mut map, "forkedFromTaskId", new_forked.as_deref());
                    insert_optional_string(&mut map, "cronAutomationId", new_cron.as_deref());
                    insert_optional_string(&mut map, "offPeakTaskId", new_off_peak.as_deref());
                    serialize_meta_json(&map)
                };
                let title_overridden = (meta_title_overridden || title_source == "custom") as i64;
                let handoff_pending = if title_overridden == 1 { 2 } else { 0 };
                let searchable =
                    truncate_chars(searchable_text.unwrap_or(""), MAX_SEARCHABLE_TEXT_CHARS);
                let root_path = incoming_cwd
                    .clone()
                    .unwrap_or_else(|| workspace_path.clone());
                transaction
                    .execute(
                        "INSERT INTO tasks (workspace_key, workspace_path, workspace_identity, task_id, \
                         title, task_status, provider, mode, model, migration_source, forked_from_task_id, \
                         cron_automation_id, off_peak_task_id, created_at, updated_at, unread_at, \
                         last_unread_at, pinned, archived, deleted, title_overridden, searchable_text, \
                         meta_json, cli_title, cli_title_source, cli_created_at, cli_updated_at, \
                         cli_last_outcome, cli_deleted, handoff_pending, host_id, root_path, worktree_root) \
                         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, \
                         NULL, 0, 0, 0, 0, ?16, ?17, ?18, ?19, ?20, ?21, ?22, ?23, 0, ?24, 'local', ?25, ?26)",
                        params![
                            workspace_key,
                            workspace_path,
                            workspace_identity,
                            task_id,
                            new_title,
                            new_status,
                            new_provider.or_else(|| Some("glm".to_string())),
                            new_mode,
                            new_model,
                            new_migration,
                            new_forked,
                            new_cron,
                            new_off_peak,
                            new_created_at,
                            new_updated_at,
                            title_overridden,
                            searchable,
                            serialized,
                            new_title,
                            title_source,
                            new_created_at,
                            new_updated_at,
                            new_status,
                            handoff_pending,
                            root_path.clone(),
                            incoming_worktree_root.clone(),
                        ],
                    )
                    .map_err(|error| storage_error("insert task", error))?;
                (serialized, root_path, incoming_worktree_root)
            }
            Some(existing) => {
                let existing_custom = existing.title_overridden
                    || existing.cli_title_source.as_deref() == Some("custom");
                let incoming_custom = title_source == "custom" || meta_title_overridden;
                // Once the user renames a task (title_overridden=1), a later
                // snapshot sync must not overwrite the custom title. Explicit
                // `custom` renames from rename_task bypass this path.
                let (final_title, final_title_source, final_title_overridden) = if existing_custom {
                    (
                        existing.title.clone(),
                        existing
                            .cli_title_source
                            .clone()
                            .unwrap_or_else(|| "custom".to_string()),
                        true,
                    )
                } else if incoming_custom {
                    (new_title.clone(), "custom".to_string(), true)
                } else {
                    (new_title.clone(), title_source.to_string(), false)
                };
                let final_provider = new_provider
                    .clone()
                    .or_else(|| existing.provider.clone())
                    .or(Some("glm".to_string()));
                let final_migration = new_migration.or_else(|| existing.migration_source.clone());
                let final_forked = new_forked.or_else(|| existing.forked_from_task_id.clone());
                let final_cron = new_cron.or_else(|| existing.cron_automation_id.clone());
                let final_off_peak = new_off_peak.or_else(|| existing.off_peak_task_id.clone());
                let final_created_at = if existing.created_at == 0 {
                    new_created_at
                } else {
                    existing.created_at
                };
                let final_cli_created_at = existing.cli_created_at.or(Some(new_created_at));
                let final_updated_at = existing.updated_at.max(new_updated_at);
                let final_cli_updated_at = existing.cli_updated_at.unwrap_or(0).max(new_updated_at);
                let final_outcome = new_status
                    .clone()
                    .or_else(|| existing.cli_last_outcome.clone());
                let final_task_status = final_outcome
                    .clone()
                    .or_else(|| existing.task_status.clone());
                let existing_worktree_root = existing.worktree_root.clone();
                let final_worktree_root = incoming_worktree_root.or(existing_worktree_root);
                let final_root_path = incoming_cwd
                    .or_else(|| existing.root_path.clone())
                    .unwrap_or_else(|| workspace_path.clone());

                let serialized = {
                    let mut map = parse_object(&existing.meta_json);
                    for (key, value) in meta_map {
                        if MANAGED_META_KEYS.contains(&key.as_str()) {
                            continue;
                        }
                        if value.is_null() && key != "target" {
                            continue;
                        }
                        map.insert(key.clone(), value.clone());
                    }
                    map.insert("taskId".to_string(), Json::String(task_id.clone()));
                    map.insert(
                        "workspacePath".to_string(),
                        Json::String(workspace_path.clone()),
                    );
                    if let Some(identity) = &workspace_identity {
                        map.insert(
                            "workspaceIdentity".to_string(),
                            Json::String(identity.clone()),
                        );
                    } else {
                        map.remove("workspaceIdentity");
                    }
                    map.insert("title".to_string(), Json::String(final_title.clone()));
                    map.insert(
                        "titleOverridden".to_string(),
                        Json::Bool(final_title_overridden),
                    );
                    map.insert("createdAt".to_string(), Json::from(final_created_at));
                    map.insert("updatedAt".to_string(), Json::from(final_updated_at));
                    insert_optional_string(&mut map, "status", final_outcome.as_deref());
                    match existing.unread_at {
                        Some(unread_at) => {
                            map.insert("unreadAt".to_string(), Json::from(unread_at));
                        }
                        None => {
                            map.remove("unreadAt");
                        }
                    }
                    map.insert("mode".to_string(), Json::String(new_mode.clone()));
                    insert_optional_string(&mut map, "model", new_model.as_deref());
                    insert_optional_string(&mut map, "provider", final_provider.as_deref());
                    insert_optional_string(&mut map, "migrationSource", final_migration.as_deref());
                    insert_optional_string(&mut map, "forkedFromTaskId", final_forked.as_deref());
                    insert_optional_string(&mut map, "cronAutomationId", final_cron.as_deref());
                    insert_optional_string(&mut map, "offPeakTaskId", final_off_peak.as_deref());
                    serialize_meta_json(&map)
                };
                let final_searchable = match searchable_text {
                    Some(text) => truncate_chars(text, MAX_SEARCHABLE_TEXT_CHARS),
                    None => existing.searchable_text.clone(),
                };
                transaction
                    .execute(
                        "UPDATE tasks SET workspace_path = ?1, workspace_identity = ?2, title = ?3, \
                         task_status = ?4, provider = ?5, mode = ?6, model = ?7, migration_source = ?8, \
                         forked_from_task_id = ?9, cron_automation_id = ?10, off_peak_task_id = ?11, \
                         created_at = ?12, updated_at = ?13, title_overridden = ?14, searchable_text = ?15, \
                         meta_json = ?16, cli_title = ?17, cli_title_source = ?18, cli_created_at = ?19, \
                         cli_updated_at = ?20, cli_last_outcome = ?21, host_id = coalesce(host_id, 'local'), \
                         root_path = ?22, worktree_root = ?23 \
                         WHERE workspace_key = ?24 AND task_id = ?25",
                        params![
                            workspace_path,
                            workspace_identity,
                            final_title,
                            final_task_status,
                            final_provider,
                            new_mode,
                            new_model,
                            final_migration,
                            final_forked,
                            final_cron,
                            final_off_peak,
                            final_created_at,
                            final_updated_at,
                            final_title_overridden as i64,
                            final_searchable,
                            serialized,
                            final_title,
                            final_title_source,
                            final_cli_created_at,
                            final_cli_updated_at,
                            final_outcome,
                            final_root_path,
                            final_worktree_root,
                            workspace_key,
                            task_id,
                        ],
                    )
                    .map_err(|error| storage_error("update task", error))?;
                (serialized, final_root_path, final_worktree_root)
            }
        };
        let _ = (persisted_meta_json, final_root_path, final_worktree_root);
        let persisted = query_row(&transaction, &workspace_key, &task_id)?
            .ok_or_else(|| Error::new(format!("task index 写入后缺少 task: {task_id}")))?;
        transaction
            .commit()
            .map_err(|error| storage_error("commit", error))?;
        Ok(row_to_meta(&persisted))
    }

    pub(crate) fn update_task_presentation(
        &mut self,
        workspace_key: &str,
        task_id: &str,
        presentation: &Map<String, Json>,
        searchable_text: Option<&str>,
    ) -> Result<Option<Json>, Error> {
        let transaction = self
            .database
            .connection_mut()
            .transaction()
            .map_err(|error| storage_error("begin transaction", error))?;
        let Some(row) = query_row(&transaction, workspace_key, task_id)? else {
            transaction
                .commit()
                .map_err(|error| storage_error("commit", error))?;
            return Ok(None);
        };
        let mut meta = parse_object(&row.meta_json);
        for key in [
            "mode",
            "model",
            "thoughtLevel",
            "lastError",
            "target",
            "migrationSource",
            "cronAutomationId",
            "offPeakTaskId",
            "forkedFromTaskId",
            "runtimeEpoch",
        ] {
            if let Some(value) = presentation.get(key) {
                if value.is_null() && key != "target" {
                    meta.remove(key);
                } else {
                    meta.insert(key.to_string(), value.clone());
                }
            }
        }
        clean_meta_map(&mut meta);
        let new_mode = map_string(&meta, "mode").unwrap_or_else(|| row.mode.clone());
        let new_model = map_string(&meta, "model");
        let new_migration = map_string(&meta, "migrationSource");
        let new_cron = map_string(&meta, "cronAutomationId");
        let new_off_peak = map_string(&meta, "offPeakTaskId");
        let new_forked =
            map_string(&meta, "forkedFromTaskId").or_else(|| row.forked_from_task_id.clone());
        let serialized = serialize_meta_json(&meta);
        let searchable =
            searchable_text.map(|text| truncate_chars(text, MAX_SEARCHABLE_TEXT_CHARS));
        transaction
            .execute(
                "UPDATE tasks SET mode = ?1, model = ?2, migration_source = ?3, \
                 cron_automation_id = ?4, off_peak_task_id = ?5, meta_json = ?6, \
                 searchable_text = coalesce(?7, searchable_text), forked_from_task_id = ?8 \
                 WHERE workspace_key = ?9 AND task_id = ?10",
                params![
                    new_mode,
                    new_model,
                    new_migration,
                    new_cron,
                    new_off_peak,
                    serialized,
                    searchable,
                    new_forked,
                    workspace_key,
                    task_id,
                ],
            )
            .map_err(|error| storage_error("update task presentation", error))?;
        let persisted = query_row(&transaction, workspace_key, task_id)?
            .ok_or_else(|| Error::new("task index 更新后缺少 task"))?;
        transaction
            .commit()
            .map_err(|error| storage_error("commit", error))?;
        Ok(Some(row_to_meta(&persisted)))
    }

    /// Applies a completed/cancelled/failed turn outcome and optional appended
    /// searchable text (assistant response / user prompt).
    pub(crate) fn set_turn_outcome(
        &mut self,
        workspace_key: &str,
        task_id: &str,
        status: &str,
        error: Option<&Json>,
        updated_at: i64,
        searchable_append: Option<&str>,
    ) -> Result<Option<Json>, Error> {
        let transaction = self
            .database
            .connection_mut()
            .transaction()
            .map_err(|error| storage_error("begin transaction", error))?;
        let Some(row) = query_row(&transaction, workspace_key, task_id)? else {
            transaction
                .commit()
                .map_err(|error| storage_error("commit", error))?;
            return Ok(None);
        };
        let mut meta = parse_object(&row.meta_json);
        let outcome = match status {
            "success" | "completed" => "completed",
            "cancelled" | "stopped" => "interrupted",
            "error" | "failed" => "error",
            other => other,
        };
        meta.insert("status".to_string(), Json::String(status.to_string()));
        match error {
            Some(error_value) if !error_value.is_null() => {
                meta.insert("lastError".to_string(), error_value.clone());
            }
            _ => {
                if outcome != "error" {
                    meta.remove("lastError");
                }
            }
        }
        let final_updated_at = row.updated_at.max(updated_at);
        let final_cli_updated_at = row.cli_updated_at.unwrap_or(0).max(updated_at);
        meta.insert("updatedAt".to_string(), Json::from(final_updated_at));
        let serialized = serialize_meta_json(&meta);
        let searchable = match searchable_append {
            Some(text) if !text.trim().is_empty() => {
                let separator = if row.searchable_text.is_empty() {
                    ""
                } else {
                    "\n"
                };
                truncate_chars(
                    &format!("{}{separator}{}", row.searchable_text, text),
                    MAX_SEARCHABLE_TEXT_CHARS,
                )
            }
            _ => row.searchable_text.clone(),
        };
        transaction
            .execute(
                "UPDATE tasks SET task_status = ?1, cli_last_outcome = ?2, meta_json = ?3, \
                 updated_at = ?4, cli_updated_at = ?5, searchable_text = ?6 \
                 WHERE workspace_key = ?7 AND task_id = ?8",
                params![
                    status,
                    outcome,
                    serialized,
                    final_updated_at,
                    final_cli_updated_at,
                    searchable,
                    workspace_key,
                    task_id,
                ],
            )
            .map_err(|error| storage_error("update turn outcome", error))?;
        let persisted = query_row(&transaction, workspace_key, task_id)?
            .ok_or_else(|| Error::new("task index 更新后缺少 task"))?;
        transaction
            .commit()
            .map_err(|error| storage_error("commit", error))?;
        Ok(Some(row_to_meta(&persisted)))
    }

    pub(crate) fn append_searchable_text(
        &mut self,
        workspace_key: &str,
        task_id: &str,
        text: &str,
    ) -> Result<(), Error> {
        if text.trim().is_empty() {
            return Ok(());
        }
        let Some(row) = self.get_row(workspace_key, task_id)? else {
            return Ok(());
        };
        let separator = if row.searchable_text.is_empty() {
            ""
        } else {
            "\n"
        };
        let merged = truncate_chars(
            &format!("{}{separator}{text}", row.searchable_text),
            MAX_SEARCHABLE_TEXT_CHARS,
        );
        self.database
            .connection()
            .execute(
                "UPDATE tasks SET searchable_text = ?1 WHERE workspace_key = ?2 AND task_id = ?3",
                params![merged, workspace_key, task_id],
            )
            .map_err(|error| storage_error("append searchable text", error))?;
        Ok(())
    }

    pub(crate) fn update_title_if_default(
        &mut self,
        workspace_key: &str,
        task_id: &str,
        title: &str,
        title_source: &str,
    ) -> Result<Option<Json>, Error> {
        let transaction = self
            .database
            .connection_mut()
            .transaction()
            .map_err(|error| storage_error("begin transaction", error))?;
        let Some(row) = query_row(&transaction, workspace_key, task_id)? else {
            transaction
                .commit()
                .map_err(|error| storage_error("commit", error))?;
            return Ok(None);
        };
        let is_custom = row.title_overridden || row.cli_title_source.as_deref() == Some("custom");
        let current_title = row.cli_title.clone().unwrap_or_else(|| row.title.clone());
        let looks_default = row.cli_title_source.as_deref().unwrap_or("default") == "default"
            || current_title.trim().is_empty()
            || current_title == "New session";
        if is_custom || !looks_default || title.trim().is_empty() {
            let meta = row_to_meta(&row);
            transaction
                .commit()
                .map_err(|error| storage_error("commit", error))?;
            return Ok(Some(meta));
        }
        let mut meta = parse_object(&row.meta_json);
        meta.insert("title".to_string(), Json::String(title.to_string()));
        meta.insert("titleOverridden".to_string(), Json::Bool(false));
        let serialized = serialize_meta_json(&meta);
        transaction
            .execute(
                "UPDATE tasks SET title = ?1, cli_title = ?2, cli_title_source = ?3, \
                 title_overridden = 0, meta_json = ?4 \
                 WHERE workspace_key = ?5 AND task_id = ?6",
                params![
                    title,
                    title,
                    title_source,
                    serialized,
                    workspace_key,
                    task_id
                ],
            )
            .map_err(|error| storage_error("update default title", error))?;
        let persisted = query_row(&transaction, workspace_key, task_id)?
            .ok_or_else(|| Error::new("task index 更新后缺少 task"))?;
        transaction
            .commit()
            .map_err(|error| storage_error("commit", error))?;
        Ok(Some(row_to_meta(&persisted)))
    }

    pub(crate) fn list_task_metas(
        &self,
        workspace_key: Option<&str>,
        provider: Option<&str>,
        pinned: Option<bool>,
        archived: Option<bool>,
        include_deleted: bool,
    ) -> Result<Vec<Json>, Error> {
        let mut statement = self
            .database
            .connection()
            .prepare(&format!(
                "SELECT {TASK_SELECT_COLUMNS} FROM tasks \
                 WHERE (?1 IS NULL OR workspace_key = ?1) \
                   AND cli_created_at IS NOT NULL \
                   AND (?2 = 1 OR (deleted = 0 AND coalesce(cli_deleted, 0) = 0)) \
                   AND (?3 IS NULL OR provider = ?3) \
                   AND (?4 IS NULL OR pinned = ?4) \
                   AND (?5 IS NULL OR archived = ?5) \
                 ORDER BY cli_updated_at DESC, cli_created_at DESC, task_id DESC"
            ))
            .map_err(|error| storage_error("prepare list tasks", error))?;
        let pinned_value = pinned.map(i64::from);
        let archived_value = archived.map(i64::from);
        let rows = statement
            .query_map(
                params![
                    workspace_key,
                    i64::from(include_deleted),
                    provider,
                    pinned_value,
                    archived_value
                ],
                TaskRow::from_row,
            )
            .map_err(|error| storage_error("query list tasks", error))?;
        let mut metas = Vec::new();
        for row in rows {
            let row = row.map_err(|error| storage_error("read task row", error))?;
            metas.push(row_to_meta(&row));
        }
        Ok(metas)
    }

    pub(crate) fn list_deleted_task_ids(
        &self,
        workspace_key: &str,
        provider: Option<&str>,
    ) -> Result<Vec<String>, Error> {
        let mut statement = self
            .database
            .connection()
            .prepare(
                "SELECT task_id FROM tasks WHERE workspace_key = ?1 AND deleted = 1 \
                   AND (?2 IS NULL OR provider = ?2) \
                 UNION SELECT task_id FROM task_purge WHERE workspace_key = ?1 AND state = 'deleted' \
                 ORDER BY task_id",
            )
            .map_err(|error| storage_error("prepare deleted ids", error))?;
        let rows = statement
            .query_map(params![workspace_key, provider], |row| {
                row.get::<_, String>(0)
            })
            .map_err(|error| storage_error("query deleted ids", error))?;
        let mut ids = Vec::new();
        for row in rows {
            ids.push(row.map_err(|error| storage_error("read deleted id", error))?);
        }
        Ok(ids)
    }

    pub(crate) fn list_permanently_deleted_task_ids(
        &self,
        workspace_key: &str,
    ) -> Result<Vec<String>, Error> {
        let mut statement = self
            .database
            .connection()
            .prepare(
                "SELECT task_id FROM task_purge WHERE workspace_key = ?1 AND state = 'deleted'",
            )
            .map_err(|error| storage_error("prepare permanently deleted ids", error))?;
        let rows = statement
            .query_map(params![workspace_key], |row| row.get::<_, String>(0))
            .map_err(|error| storage_error("query permanently deleted ids", error))?;
        let mut ids = Vec::new();
        for row in rows {
            ids.push(row.map_err(|error| storage_error("read permanently deleted id", error))?);
        }
        Ok(ids)
    }

    pub(crate) fn query_task_list(&self, query: &TaskListQuery) -> Result<TaskListResult, Error> {
        let mut keys: Vec<String> = query
            .scopes
            .iter()
            .map(|scope| scope.workspace_key.trim().to_string())
            .filter(|key| !key.is_empty())
            .collect();
        keys.sort();
        keys.dedup();
        if !query.host_scopes && keys.is_empty() {
            return Ok(TaskListResult {
                items: Vec::new(),
                total: 0,
                has_more: false,
            });
        }
        if let Some(task_ids) = &query.task_ids {
            if task_ids.is_empty() {
                return Ok(TaskListResult {
                    items: Vec::new(),
                    total: 0,
                    has_more: false,
                });
            }
        }
        let mut clauses: Vec<String> = vec![
            "deleted = 0".to_string(),
            "coalesce(cli_deleted, 0) = 0".to_string(),
            "cli_created_at IS NOT NULL".to_string(),
        ];
        let mut args: Vec<SqlValue> = Vec::new();
        if query.host_scopes {
            clauses.push("host_id = ?".to_string());
            args.push(SqlValue::Text(query.host_id.clone()));
        } else {
            let placeholders = vec!["?"; keys.len()].join(", ");
            clauses.push(format!("workspace_key IN ({placeholders})"));
            for key in &keys {
                args.push(SqlValue::Text(key.clone()));
            }
        }
        if let Some(provider) = &query.provider {
            clauses.push("provider = ?".to_string());
            args.push(SqlValue::Text(provider.clone()));
        }
        if let Some(task_ids) = &query.task_ids {
            let placeholders = vec!["?"; task_ids.len()].join(", ");
            clauses.push(format!("task_id IN ({placeholders})"));
            for id in task_ids {
                args.push(SqlValue::Text(id.clone()));
            }
        }
        match query.kind.as_str() {
            "pinned" => {
                clauses.push("pinned = 1".to_string());
                clauses.push("archived = 0".to_string());
            }
            "archived" => {
                clauses.push("archived = 1".to_string());
            }
            "all" => {}
            _ => {
                clauses.push("pinned = 0".to_string());
                clauses.push("archived = 0".to_string());
            }
        }
        let search = query
            .search
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string);
        if let Some(search) = &search {
            clauses.push(
                "(LOWER(CASE WHEN title_overridden = 1 THEN title ELSE cli_title END) LIKE ? \
                 OR LOWER(searchable_text) LIKE ?)"
                    .to_string(),
            );
            let like = format!("%{}%", search.to_lowercase());
            args.push(SqlValue::Text(like.clone()));
            args.push(SqlValue::Text(like));
        }
        let where_clause = clauses.join(" AND ");
        let total: i64 = self
            .database
            .connection()
            .query_row(
                &format!("SELECT COUNT(1) FROM tasks WHERE {where_clause}"),
                params_from_iter(args.iter()),
                |row| row.get(0),
            )
            .map_err(|error| storage_error("count task list", error))?;
        let order_by = if query.sort_by == "created" {
            "cli_created_at DESC, cli_updated_at DESC, task_id DESC"
        } else {
            "cli_updated_at DESC, cli_created_at DESC, task_id DESC"
        };
        let limit = query.limit.filter(|limit| *limit > 0);
        let mut list_args = args;
        let limit_clause = match limit {
            Some(limit) => {
                list_args.push(SqlValue::Integer(limit));
                " LIMIT ?"
            }
            None => "",
        };
        let sql = format!(
            "SELECT {TASK_SELECT_COLUMNS} FROM tasks WHERE {where_clause} ORDER BY {order_by}{limit_clause}"
        );
        let mut statement = self
            .database
            .connection()
            .prepare(&sql)
            .map_err(|error| storage_error("prepare task list", error))?;
        let rows = statement
            .query_map(params_from_iter(list_args.iter()), TaskRow::from_row)
            .map_err(|error| storage_error("query task list", error))?;
        let purpose_by_key: HashMap<&str, &str> = query
            .scopes
            .iter()
            .filter_map(|scope| {
                scope
                    .workspace_purpose
                    .as_deref()
                    .map(|purpose| (scope.workspace_key.as_str(), purpose))
            })
            .collect();
        let mut items = Vec::new();
        for row in rows {
            let row = row.map_err(|error| storage_error("read task row", error))?;
            let mut meta = row_to_meta(&row);
            if let Json::Object(object) = &mut meta {
                let snippets = build_search_snippets(&row.searchable_text, search.as_deref());
                if !snippets.is_empty() {
                    object.insert(
                        "searchSnippet".to_string(),
                        Json::String(snippets[0].clone()),
                    );
                    object.insert(
                        "searchSnippets".to_string(),
                        Json::Array(snippets.into_iter().map(Json::String).collect()),
                    );
                }
                if let Some(purpose) = purpose_by_key.get(row.workspace_key.as_str()) {
                    object.insert(
                        "workspacePurpose".to_string(),
                        Json::String((*purpose).to_string()),
                    );
                }
            }
            items.push(meta);
        }
        let has_more = total > items.len() as i64;
        Ok(TaskListResult {
            items,
            total,
            has_more,
        })
    }

    pub(crate) fn is_task_archived(
        &self,
        workspace_key: &str,
        task_id: &str,
    ) -> Result<bool, Error> {
        Ok(self
            .get_row(workspace_key, task_id)?
            .map(|row| row.archived && !row.deleted)
            .unwrap_or(false))
    }

    pub(crate) fn update_task_state(
        &mut self,
        workspace_key: &str,
        task_id: &str,
        pinned: Option<bool>,
        archived: Option<bool>,
        unread_at: Option<Option<i64>>,
    ) -> Result<Json, Error> {
        let transaction = self
            .database
            .connection_mut()
            .transaction()
            .map_err(|error| storage_error("begin transaction", error))?;
        let Some(row) = query_row(&transaction, workspace_key, task_id)? else {
            return Err(Error::new(format!("task index 中不存在 task: {task_id}")));
        };
        if row.deleted {
            return Err(Error::new(format!("task index 中不存在 task: {task_id}")));
        }
        let final_pinned = pinned.unwrap_or(row.pinned);
        let final_archived = archived.unwrap_or(row.archived);
        let (final_unread, final_last_unread) = match unread_at {
            Some(Some(requested)) => {
                let next = requested
                    .max(row.last_unread_at + 1)
                    .max(row.unread_at.unwrap_or(0) + 1);
                (Some(next), row.last_unread_at.max(next))
            }
            Some(None) => (None, row.last_unread_at),
            None => (row.unread_at, row.last_unread_at),
        };
        transaction
            .execute(
                "UPDATE tasks SET pinned = ?1, archived = ?2, unread_at = ?3, last_unread_at = ?4 \
                 WHERE workspace_key = ?5 AND task_id = ?6",
                params![
                    i64::from(final_pinned),
                    i64::from(final_archived),
                    final_unread,
                    final_last_unread,
                    workspace_key,
                    task_id,
                ],
            )
            .map_err(|error| storage_error("update task state", error))?;
        if archived == Some(false) && row.archived {
            transaction
                .execute(
                    "UPDATE tasks SET unarchived_at = ?1 WHERE workspace_key = ?2 AND task_id = ?3",
                    params![now_ms(), workspace_key, task_id],
                )
                .map_err(|error| storage_error("update unarchived_at", error))?;
        }
        if archived == Some(true) && !row.archived {
            transaction
                .execute(
                    "UPDATE automations SET enabled = 0, lifecycle_status = 'paused', updated_at = ?1 \
                     WHERE workspace_key = ?2 AND target_task_id = ?3 AND enabled = 1 \
                       AND lifecycle_status = 'active'",
                    params![now_ms(), workspace_key, task_id],
                )
                .map_err(|error| storage_error("pause automations", error))?;
        }
        let persisted = query_row(&transaction, workspace_key, task_id)?
            .ok_or_else(|| Error::new("task index 更新后缺少 task"))?;
        transaction
            .commit()
            .map_err(|error| storage_error("commit", error))?;
        Ok(row_to_meta(&persisted))
    }

    pub(crate) fn clear_task_unread_if_matches(
        &mut self,
        workspace_key: &str,
        task_id: &str,
        expected_unread_at: i64,
    ) -> Result<(Json, bool), Error> {
        let transaction = self
            .database
            .connection_mut()
            .transaction()
            .map_err(|error| storage_error("begin transaction", error))?;
        let updated = transaction
            .execute(
                "UPDATE tasks SET last_unread_at = max(last_unread_at, unread_at), unread_at = NULL \
                 WHERE workspace_key = ?1 AND task_id = ?2 AND deleted = 0 AND unread_at = ?3",
                params![workspace_key, task_id, expected_unread_at],
            )
            .map_err(|error| storage_error("clear unread", error))?;
        let row = query_row(&transaction, workspace_key, task_id)?
            .filter(|row| !row.deleted)
            .ok_or_else(|| Error::new(format!("task index 中不存在 task: {task_id}")))?;
        transaction
            .commit()
            .map_err(|error| storage_error("commit", error))?;
        Ok((row_to_meta(&row), updated > 0))
    }

    pub(crate) fn delete_archived_task(
        &mut self,
        workspace_key: &str,
        task_id: &str,
    ) -> Result<Option<Json>, Error> {
        let transaction = self
            .database
            .connection_mut()
            .transaction()
            .map_err(|error| storage_error("begin transaction", error))?;
        let Some(row) = query_row(&transaction, workspace_key, task_id)? else {
            transaction
                .commit()
                .map_err(|error| storage_error("commit", error))?;
            return Ok(None);
        };
        if row.deleted || !row.archived {
            transaction
                .commit()
                .map_err(|error| storage_error("commit", error))?;
            return Ok(None);
        }
        transaction
            .execute(
                "UPDATE tasks SET deleted = 1, cli_deleted = 1, \
                 handoff_pending = handoff_pending | 1 \
                 WHERE workspace_key = ?1 AND task_id = ?2",
                params![workspace_key, task_id],
            )
            .map_err(|error| storage_error("delete archived task", error))?;
        let persisted = query_row(&transaction, workspace_key, task_id)?
            .ok_or_else(|| Error::new("task index 更新后缺少 task"))?;
        transaction
            .commit()
            .map_err(|error| storage_error("commit", error))?;
        Ok(Some(row_to_meta(&persisted)))
    }

    pub(crate) fn soft_delete_task(
        &mut self,
        workspace_key: &str,
        task_id: &str,
    ) -> Result<Option<Json>, Error> {
        let transaction = self
            .database
            .connection_mut()
            .transaction()
            .map_err(|error| storage_error("begin transaction", error))?;
        let Some(row) = query_row(&transaction, workspace_key, task_id)? else {
            transaction
                .commit()
                .map_err(|error| storage_error("commit", error))?;
            return Ok(None);
        };
        if !row.deleted {
            transaction
                .execute(
                    "UPDATE tasks SET deleted = 1, cli_deleted = 1, \
                     handoff_pending = handoff_pending & ~1 \
                     WHERE workspace_key = ?1 AND task_id = ?2",
                    params![workspace_key, task_id],
                )
                .map_err(|error| storage_error("soft delete task", error))?;
        }
        let persisted = query_row(&transaction, workspace_key, task_id)?
            .ok_or_else(|| Error::new("task index 更新后缺少 task"))?;
        transaction
            .commit()
            .map_err(|error| storage_error("commit", error))?;
        Ok(Some(row_to_meta(&persisted)))
    }

    pub(crate) fn rename_task(
        &mut self,
        workspace_key: &str,
        task_id: &str,
        title: &str,
    ) -> Result<Json, Error> {
        let transaction = self
            .database
            .connection_mut()
            .transaction()
            .map_err(|error| storage_error("begin transaction", error))?;
        let row = query_row(&transaction, workspace_key, task_id)?
            .filter(|row| !row.deleted)
            .ok_or_else(|| Error::new("task.not-found"))?;
        let mut meta = parse_object(&row.meta_json);
        meta.insert("title".to_string(), Json::String(title.to_string()));
        meta.insert("titleOverridden".to_string(), Json::Bool(true));
        let serialized = serialize_meta_json(&meta);
        transaction
            .execute(
                "UPDATE tasks SET title = ?1, title_overridden = 1, \
                 handoff_pending = handoff_pending | 2, meta_json = ?2 \
                 WHERE workspace_key = ?3 AND task_id = ?4",
                params![title, serialized, workspace_key, task_id],
            )
            .map_err(|error| storage_error("rename task", error))?;
        let persisted = query_row(&transaction, workspace_key, task_id)?
            .ok_or_else(|| Error::new("task index 更新后缺少 task"))?;
        transaction
            .commit()
            .map_err(|error| storage_error("commit", error))?;
        Ok(row_to_meta(&persisted))
    }

    pub(crate) fn reserve_permanent_deletion(
        &mut self,
        workspace_key: &str,
        task_id: &str,
    ) -> Result<bool, Error> {
        let transaction = self
            .database
            .connection_mut()
            .transaction()
            .map_err(|error| storage_error("begin transaction", error))?;
        let receipt: Option<String> = transaction
            .query_row(
                "SELECT state FROM task_purge WHERE workspace_key = ?1 AND task_id = ?2",
                params![workspace_key, task_id],
                |row| row.get(0),
            )
            .optional()
            .map_err(|error| storage_error("read purge receipt", error))?;
        let row = query_row(&transaction, workspace_key, task_id)?;
        if receipt.is_none()
            && row
                .as_ref()
                .map(|row| !row.archived || row.deleted)
                .unwrap_or(true)
        {
            transaction
                .commit()
                .map_err(|error| storage_error("commit", error))?;
            return Ok(false);
        }
        transaction
            .execute(
                "INSERT OR IGNORE INTO task_purge VALUES (?1, ?2, 'pending')",
                params![workspace_key, task_id],
            )
            .map_err(|error| storage_error("reserve permanent deletion", error))?;
        transaction
            .commit()
            .map_err(|error| storage_error("commit", error))?;
        Ok(true)
    }

    pub(crate) fn release_permanent_deletion(
        &mut self,
        workspace_key: &str,
        task_id: &str,
    ) -> Result<(), Error> {
        self.database
            .connection()
            .execute(
                "DELETE FROM task_purge WHERE workspace_key = ?1 AND task_id = ?2 AND state = 'pending'",
                params![workspace_key, task_id],
            )
            .map_err(|error| storage_error("release permanent deletion", error))?;
        Ok(())
    }

    pub(crate) fn complete_permanent_deletion(
        &mut self,
        workspace_key: &str,
        session_ids: &[String],
    ) -> Result<(), Error> {
        let transaction = self
            .database
            .connection_mut()
            .transaction()
            .map_err(|error| storage_error("begin transaction", error))?;
        for id in session_ids {
            transaction
                .execute(
                    "INSERT INTO task_purge VALUES (?1, ?2, 'deleted') \
                     ON CONFLICT(workspace_key, task_id) DO UPDATE SET state = 'deleted'",
                    params![workspace_key, id],
                )
                .map_err(|error| storage_error("record permanent deletion", error))?;
            for table in ["tasks", "task_group_members", "task_group_admissions"] {
                transaction
                    .execute(
                        &format!("DELETE FROM {table} WHERE workspace_key = ?1 AND task_id = ?2"),
                        params![workspace_key, id],
                    )
                    .map_err(|error| storage_error("delete task rows", error))?;
            }
        }
        transaction
            .commit()
            .map_err(|error| storage_error("commit", error))?;
        Ok(())
    }
}

fn query_row(
    conn: &Connection,
    workspace_key: &str,
    task_id: &str,
) -> Result<Option<TaskRow>, Error> {
    conn.query_row(
        &format!(
            "SELECT {TASK_SELECT_COLUMNS} FROM tasks WHERE workspace_key = ?1 AND task_id = ?2"
        ),
        params![workspace_key, task_id],
        TaskRow::from_row,
    )
    .optional()
    .map_err(|error| storage_error("read task row", error))
}
