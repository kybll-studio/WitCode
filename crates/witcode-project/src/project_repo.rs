//! Project organization repository.
//!
//! Mirrors `packages/services/src/project-storage/project-repository.ts` on top of
//! the migrated `tasks-index.sqlite` database owned by `witcode-storage`.

use std::collections::HashSet;
use std::path::Path;
use std::sync::Arc;

use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value as Json};
use witcode_storage::sqlite::project_identity::resolve_workspace_key;

use crate::db::{sql_error, write_transaction, SharedDb};
use crate::error::{plain, ProjectResult};

pub const OWNERSHIP_DECIDED: i64 = 8;
pub const WITCODE_AGENT_PROVIDER: &str = "glm";

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProjectRoot {
    pub root_path: String,
    pub position: i64,
    pub is_primary: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VirtualProject {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub primary_root_status: Option<String>,
    pub id: String,
    pub host_id: String,
    pub name: String,
    pub name_overridden: bool,
    pub roots: Vec<ProjectRoot>,
    pub position: i64,
    pub pinned: bool,
    pub deleted: bool,
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProjectTaskRef {
    pub workspace_path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub workspace_identity: Option<String>,
    pub task_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeletedTaskRef {
    pub task_id: String,
    pub workspace_path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub workspace_identity: Option<String>,
    pub host_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProjectTree {
    pub projects: Vec<VirtualProject>,
    pub tasks: Vec<Json>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub deleted_tasks: Option<Vec<DeletedTaskRef>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub project_order: Option<Json>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SaveProjectInput {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reuse_existing_root: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub host_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub roots: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub primary_root: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pinned: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub restore_project_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProjectDirectories {
    pub workspace_path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub workspace_identity: Option<String>,
    pub additional_directories: Vec<String>,
    pub project_id: Option<String>,
}

#[derive(Debug, Clone)]
pub struct ProjectTaskRow {
    pub workspace_key: String,
    pub workspace_path: String,
    pub workspace_identity: Option<String>,
    pub task_id: String,
    pub title: String,
    pub cli_title: Option<String>,
    pub title_overridden: i64,
    pub cli_title_source: Option<String>,
    pub cli_created_at: Option<i64>,
    pub cli_updated_at: Option<i64>,
    pub cli_last_outcome: Option<String>,
    pub cli_deleted: Option<i64>,
    pub deleted: i64,
    pub archived: i64,
    pub pinned: i64,
    pub unread_at: Option<i64>,
    pub last_unread_at: i64,
    pub host_id: Option<String>,
    pub root_path: Option<String>,
    pub worktree_root: Option<String>,
    pub project_id: Option<String>,
    pub execution_directories: Option<String>,
    pub meta_json: Option<String>,
    pub mode: String,
    pub model: Option<String>,
    pub provider: Option<String>,
    pub migration_source: Option<String>,
    pub forked_from_task_id: Option<String>,
    pub cron_automation_id: Option<String>,
    pub off_peak_task_id: Option<String>,
    pub searchable_text: String,
    pub handoff_pending: i64,
    pub task_status: Option<String>,
}

fn opt_i64(row: &rusqlite::Row<'_>, name: &str) -> rusqlite::Result<Option<i64>> {
    row.get::<_, Option<i64>>(name)
}

fn opt_string(row: &rusqlite::Row<'_>, name: &str) -> rusqlite::Result<Option<String>> {
    row.get::<_, Option<String>>(name)
}

pub fn task_row_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<ProjectTaskRow> {
    Ok(ProjectTaskRow {
        workspace_key: row.get("workspace_key")?,
        workspace_path: row.get("workspace_path")?,
        workspace_identity: opt_string(row, "workspace_identity")?,
        task_id: row.get("task_id")?,
        title: row.get::<_, Option<String>>("title")?.unwrap_or_default(),
        cli_title: opt_string(row, "cli_title")?,
        title_overridden: opt_i64(row, "title_overridden")?.unwrap_or(0),
        cli_title_source: opt_string(row, "cli_title_source")?,
        cli_created_at: opt_i64(row, "cli_created_at")?,
        cli_updated_at: opt_i64(row, "cli_updated_at")?,
        cli_last_outcome: opt_string(row, "cli_last_outcome")?,
        cli_deleted: opt_i64(row, "cli_deleted")?,
        deleted: opt_i64(row, "deleted")?.unwrap_or(0),
        archived: opt_i64(row, "archived")?.unwrap_or(0),
        pinned: opt_i64(row, "pinned")?.unwrap_or(0),
        unread_at: opt_i64(row, "unread_at")?,
        last_unread_at: opt_i64(row, "last_unread_at")?.unwrap_or(0),
        host_id: opt_string(row, "host_id")?,
        root_path: opt_string(row, "root_path")?,
        worktree_root: opt_string(row, "worktree_root")?,
        project_id: opt_string(row, "project_id")?,
        execution_directories: opt_string(row, "execution_directories")?,
        meta_json: opt_string(row, "meta_json")?,
        mode: row
            .get::<_, Option<String>>("mode")?
            .unwrap_or_else(|| "build".to_owned()),
        model: opt_string(row, "model")?,
        provider: opt_string(row, "provider")?,
        migration_source: opt_string(row, "migration_source")?,
        forked_from_task_id: opt_string(row, "forked_from_task_id")?,
        cron_automation_id: opt_string(row, "cron_automation_id")?,
        off_peak_task_id: opt_string(row, "off_peak_task_id")?,
        searchable_text: row
            .get::<_, Option<String>>("searchable_text")?
            .unwrap_or_default(),
        handoff_pending: opt_i64(row, "handoff_pending")?.unwrap_or(0),
        task_status: opt_string(row, "task_status")?,
    })
}

/// Resolves the effective workspace identity projected for a task row.
pub fn resolve_row_workspace_identity(
    workspace_key: &str,
    workspace_identity: Option<&str>,
) -> Option<String> {
    let column_identity = workspace_identity.map(str::trim).filter(|v| !v.is_empty());
    if let Some(identity) = column_identity {
        if identity == workspace_key {
            return Some(identity.to_owned());
        }
    }
    if workspace_key.starts_with("remote:") {
        return Some(workspace_key.to_owned());
    }
    None
}

fn string_field(map: &Map<String, Json>, key: &str) -> Option<String> {
    map.get(key).and_then(Json::as_str).map(ToOwned::to_owned)
}

fn insert_if_some_string(map: &mut Map<String, Json>, key: &str, value: Option<String>) {
    if let Some(value) = value {
        if !value.is_empty() {
            map.insert(key.to_owned(), Json::String(value));
        } else {
            map.remove(key);
        }
    } else {
        map.remove(key);
    }
}

fn parse_meta_object(meta_json: Option<&str>) -> Map<String, Json> {
    match meta_json {
        Some(text) => serde_json::from_str::<Json>(text)
            .ok()
            .and_then(|value| value.as_object().cloned())
            .unwrap_or_default(),
        None => Map::new(),
    }
}

/// Mirrors upstream `rowToMeta(row)`.
pub fn row_to_meta(row: &ProjectTaskRow) -> Json {
    let mut map = parse_meta_object(row.meta_json.as_deref());

    // readPresentation fixes identity/state fields from scalar columns.
    map.insert("taskId".to_owned(), Json::String(row.task_id.clone()));
    map.insert(
        "workspacePath".to_owned(),
        Json::String(row.workspace_path.clone()),
    );
    match resolve_row_workspace_identity(&row.workspace_key, row.workspace_identity.as_deref()) {
        Some(identity) => {
            map.insert("workspaceIdentity".to_owned(), Json::String(identity));
        }
        None => {
            map.remove("workspaceIdentity");
        }
    }
    match row.unread_at {
        Some(value) => {
            map.insert("unreadAt".to_owned(), Json::from(value));
        }
        None => {
            map.remove("unreadAt");
        }
    }
    if map.get("cronAutomationId").and_then(Json::as_str).is_none() {
        insert_if_some_string(&mut map, "cronAutomationId", row.cron_automation_id.clone());
    }
    if map.get("offPeakTaskId").and_then(Json::as_str).is_none() {
        insert_if_some_string(&mut map, "offPeakTaskId", row.off_peak_task_id.clone());
    }
    map.insert(
        "titleOverridden".to_owned(),
        Json::Bool(row.title_overridden == 1),
    );

    // rowToMeta overlays title/times/status/worktree placement.
    let meta_title = string_field(&map, "title").unwrap_or_default();
    let title = if row.title_overridden == 1 {
        row.title.clone()
    } else {
        row.cli_title.clone().unwrap_or_default()
    };
    if title.is_empty() && row.cli_title.is_none() && row.title_overridden != 1 {
        // Upstream uses `row.cli_title ?? ""`; keep title empty when no CLI fact.
        let _ = meta_title;
    }
    map.insert("title".to_owned(), Json::String(title));
    map.insert(
        "titleOverridden".to_owned(),
        Json::Bool(row.title_overridden == 1 || row.cli_title_source.as_deref() == Some("custom")),
    );
    map.insert(
        "createdAt".to_owned(),
        Json::from(row.cli_created_at.unwrap_or(0)),
    );
    map.insert(
        "updatedAt".to_owned(),
        Json::from(row.cli_updated_at.unwrap_or(0)),
    );
    match row.cli_last_outcome.as_deref() {
        Some("interrupted") => {
            map.insert("status".to_owned(), Json::String("completed".to_owned()));
        }
        Some(value) if !value.is_empty() => {
            map.insert("status".to_owned(), Json::String(value.to_owned()));
        }
        _ => {
            map.remove("status");
        }
    }
    if let Some(worktree_root) = row.worktree_root.as_deref().filter(|v| !v.is_empty()) {
        map.insert(
            "worktreeRoot".to_owned(),
            Json::String(worktree_root.to_owned()),
        );
    } else {
        map.remove("worktreeRoot");
    }
    match row.root_path.as_deref() {
        Some(root_path) if root_path != row.workspace_path => {
            map.insert("cwd".to_owned(), Json::String(root_path.to_owned()));
        }
        _ => {
            map.remove("cwd");
        }
    }
    Json::Object(map)
}

/// Builds the lightweight meta used by `getTaskMeta` (schema-valid defaults when
/// `meta_json` is missing or invalid).
pub fn row_to_meta_with_defaults(row: &ProjectTaskRow) -> Json {
    let mut map = match row_to_meta(row) {
        Json::Object(map) => map,
        _ => Map::new(),
    };
    if string_field(&map, "traceId").is_none() {
        map.insert(
            "traceId".to_owned(),
            Json::String(format!("witcode-{}", row.task_id)),
        );
    }
    if string_field(&map, "mode").is_none() {
        map.insert(
            "mode".to_owned(),
            Json::String(if row.mode.is_empty() {
                "build".to_owned()
            } else {
                row.mode.clone()
            }),
        );
    }
    if row.model.is_some() && map.get("model").is_none() {
        insert_if_some_string(&mut map, "model", row.model.clone());
    }
    if row.provider.is_some() && map.get("provider").is_none() {
        insert_if_some_string(
            &mut map,
            "provider",
            row.provider.clone().map(|p| normalize_provider(&p)),
        );
    }
    if map.get("status").is_none() {
        if let Some(status) = row.task_status.as_deref().filter(|s| !s.is_empty()) {
            map.insert("status".to_owned(), Json::String(status.to_owned()));
        }
    }
    Json::Object(map)
}

fn normalize_provider(provider: &str) -> String {
    match provider {
        "glm" | "witcode" | "witcode-agent" => "glm".to_owned(),
        other => other.to_owned(),
    }
}

fn read_projects(conn: &Connection, include_deleted: bool) -> ProjectResult<Vec<VirtualProject>> {
    let mut roots_stmt = conn
        .prepare("SELECT project_id,root_path,position,is_primary FROM project_roots ORDER BY position,root_path")
        .map_err(sql_error)?;
    let mut roots_by_project: std::collections::HashMap<String, Vec<ProjectRoot>> =
        std::collections::HashMap::new();
    let root_rows = roots_stmt
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                ProjectRoot {
                    root_path: row.get(1)?,
                    position: row.get(2)?,
                    is_primary: row.get::<_, i64>(3)? == 1,
                },
            ))
        })
        .map_err(sql_error)?;
    for row in root_rows {
        let (project_id, root) = row.map_err(sql_error)?;
        roots_by_project.entry(project_id).or_default().push(root);
    }

    let sql = if include_deleted {
        "SELECT project_id,host_id,name,name_overridden,position,pinned,deleted,created_at,updated_at FROM projects ORDER BY position,project_id"
    } else {
        "SELECT project_id,host_id,name,name_overridden,position,pinned,deleted,created_at,updated_at FROM projects WHERE deleted=0 ORDER BY position,project_id"
    };
    let mut stmt = conn.prepare(sql).map_err(sql_error)?;
    let rows = stmt
        .query_map([], |row| {
            let id: String = row.get(0)?;
            Ok((
                id.clone(),
                VirtualProject {
                    primary_root_status: None,
                    id,
                    host_id: row.get(1)?,
                    name: row.get(2)?,
                    name_overridden: row.get::<_, i64>(3)? == 1,
                    roots: Vec::new(),
                    position: row.get(4)?,
                    pinned: row.get::<_, i64>(5)? == 1,
                    deleted: row.get::<_, i64>(6)? == 1,
                    created_at: row.get(7)?,
                    updated_at: row.get(8)?,
                },
            ))
        })
        .map_err(sql_error)?;
    let mut projects = Vec::new();
    for row in rows {
        let (id, mut project) = row.map_err(sql_error)?;
        project.roots = roots_by_project.remove(&id).unwrap_or_default();
        projects.push(project);
    }
    Ok(projects)
}

fn require_project(conn: &Connection, id: &str) -> ProjectResult<VirtualProject> {
    read_projects(conn, true)?
        .into_iter()
        .find(|project| project.id == id)
        .ok_or_else(|| plain("project.not-found"))
}

fn table_exists(conn: &Connection, name: &str) -> bool {
    conn.query_row(
        "SELECT 1 FROM sqlite_master WHERE type='table' AND name=?",
        params![name],
        |_| Ok(()),
    )
    .optional()
    .ok()
    .flatten()
    .is_some()
}

fn read_task_row(
    conn: &Connection,
    workspace_path: &str,
    workspace_identity: Option<&str>,
    task_id: &str,
) -> ProjectResult<Option<ProjectTaskRow>> {
    let key = resolve_workspace_key(workspace_path, workspace_identity);
    conn.query_row(
        "SELECT * FROM tasks WHERE workspace_key=? AND task_id=?",
        params![key, task_id],
        task_row_from_row,
    )
    .optional()
    .map_err(sql_error)
}

fn parse_execution_directories(raw: Option<&str>) -> ProjectResult<Vec<String>> {
    let Some(raw) = raw else {
        return Ok(Vec::new());
    };
    let parsed: Json =
        serde_json::from_str(raw).map_err(|_| plain("Invalid execution_directories JSON"))?;
    let items = parsed
        .as_array()
        .ok_or_else(|| plain("Invalid execution_directories JSON"))?;
    if items.len() > 256 {
        return Err(plain("Invalid execution_directories JSON"));
    }
    let mut result = Vec::with_capacity(items.len());
    for item in items {
        match item.as_str() {
            Some(text) if !text.is_empty() => result.push(text.to_owned()),
            _ => return Err(plain("Invalid execution_directories JSON")),
        }
    }
    Ok(result)
}

fn host_mismatch(branch: &str) -> witcode_rpc::Error {
    plain(format!("project.host-mismatch.{branch}"))
}

fn read_tasks(conn: &Connection) -> ProjectResult<Vec<Json>> {
    let mut stmt = conn
        .prepare("SELECT * FROM tasks WHERE provider=? AND deleted=0 AND coalesce(cli_deleted,0)=0 AND cli_created_at IS NOT NULL ORDER BY cli_updated_at DESC, task_id")
        .map_err(sql_error)?;
    let rows = stmt
        .query_map(params![WITCODE_AGENT_PROVIDER], task_row_from_row)
        .map_err(sql_error)?;
    let mut tasks = Vec::new();
    for row in rows {
        let row = row.map_err(sql_error)?;
        let mut map = match row_to_meta(&row) {
            Json::Object(map) => map,
            _ => Map::new(),
        };
        if map.get("traceId").and_then(Json::as_str).is_none() {
            map.insert(
                "traceId".to_owned(),
                Json::String(format!("witcode-{}", row.task_id)),
            );
        }
        if map.get("mode").and_then(Json::as_str).is_none() {
            map.insert("mode".to_owned(), Json::String("default".to_owned()));
        }
        map.insert("pinned".to_owned(), Json::Bool(row.pinned == 1));
        map.insert("archived".to_owned(), Json::Bool(row.archived == 1));
        map.insert(
            "projectId".to_owned(),
            row.project_id
                .clone()
                .map(Json::String)
                .unwrap_or(Json::Null),
        );
        map.insert(
            "hostId".to_owned(),
            Json::String(row.host_id.clone().unwrap_or_else(|| "local".to_owned())),
        );
        tasks.push(Json::Object(map));
    }
    Ok(tasks)
}

pub struct ProjectRepository {
    db: Arc<SharedDb>,
    owner_host_id: String,
}

impl ProjectRepository {
    pub fn new(db: Arc<SharedDb>, owner_host_id: impl Into<String>) -> Self {
        Self {
            db,
            owner_host_id: owner_host_id.into(),
        }
    }

    pub fn owner_host_id(&self) -> &str {
        &self.owner_host_id
    }

    pub fn db(&self) -> &Arc<SharedDb> {
        &self.db
    }

    pub fn read_tree(
        &self,
        include_deleted: bool,
        include_deleted_tasks: bool,
        include_tasks: bool,
    ) -> ProjectResult<ProjectTree> {
        self.db.with(|conn| {
            let owner_host = self.owner_host_id.as_str();
            let mut projects = read_projects(conn, include_deleted)?;
            projects.retain(|project| project.host_id == owner_host);
            let deleted_tasks = if include_deleted_tasks {
                let mut stmt = conn
                    .prepare("SELECT task_id,workspace_path,workspace_identity,host_id FROM tasks WHERE host_id=? AND (deleted=1 OR coalesce(cli_deleted,0)=1)")
                    .map_err(sql_error)?;
                let rows = stmt
                    .query_map(params![owner_host], |row| {
                        Ok(DeletedTaskRef {
                            task_id: row.get(0)?,
                            workspace_path: row.get(1)?,
                            workspace_identity: row.get::<_, Option<String>>(2)?,
                            host_id: row.get(3)?,
                        })
                    })
                    .map_err(sql_error)?;
                let mut list = Vec::new();
                for row in rows {
                    list.push(row.map_err(sql_error)?);
                }
                Some(list)
            } else {
                None
            };
            let tasks = if include_tasks {
                read_tasks(conn)?
                    .into_iter()
                    .filter(|task| {
                        task.get("hostId").and_then(Json::as_str) == Some(owner_host)
                    })
                    .collect()
            } else {
                Vec::new()
            };
            Ok(ProjectTree {
                projects,
                tasks,
                deleted_tasks,
                project_order: None,
            })
        })
    }

    pub fn read_projects(&self, include_deleted: bool) -> ProjectResult<Vec<VirtualProject>> {
        let owner_host = self.owner_host_id.as_str();
        self.db.with(|conn| {
            let mut projects = read_projects(conn, include_deleted)?;
            projects.retain(|project| project.host_id == owner_host);
            Ok(projects)
        })
    }

    pub fn find_project(&self, id: &str) -> ProjectResult<Option<VirtualProject>> {
        self.db.with(|conn| {
            Ok(read_projects(conn, true)?
                .into_iter()
                .find(|project| project.id == id))
        })
    }

    pub fn save_project(&self, input: &SaveProjectInput) -> ProjectResult<VirtualProject> {
        self.db.with(|conn| {
            write_transaction(conn, |conn| {
                let old = if input.id.is_some() || input.restore_project_id.is_some() {
                    Some(require_project(
                        conn,
                        input
                            .id
                            .as_deref()
                            .or(input.restore_project_id.as_deref())
                            .unwrap_or_default(),
                    )?)
                } else {
                    None
                };
                if input.id.is_some() && old.as_ref().is_some_and(|project| project.deleted) {
                    return Err(plain("project.deleted"));
                }
                let host_id = self.owner_host_id.as_str();
                if let Some(old) = &old {
                    if old.host_id != host_id {
                        return Err(plain("project.cross-host-move"));
                    }
                }
                if let Some(requested_host) = input.host_id.as_deref() {
                    if requested_host != host_id {
                        return Err(plain("project.host-immutable"));
                    }
                }
                let roots: Vec<String> = match &input.roots {
                    Some(roots) => dedupe_preserving_order(roots.clone()),
                    None => old
                        .as_ref()
                        .map(|project| {
                            dedupe_preserving_order(
                                project
                                    .roots
                                    .iter()
                                    .map(|root| root.root_path.clone())
                                    .collect(),
                            )
                        })
                        .unwrap_or_default(),
                };
                assert_remote_project_roots(&self.owner_host_id, &roots, old.as_ref())?;
                if input.reuse_existing_root == Some(true) {
                    if host_id != "local" || old.is_some() || roots.len() != 1 {
                        return Err(plain("project.invalid-directory-open"));
                    }
                    let existing: Option<String> = conn
                        .query_row(
                            "SELECT p.project_id FROM projects p JOIN project_roots r ON r.project_id=p.project_id WHERE p.host_id=? AND p.deleted=0 AND r.root_path=? ORDER BY r.is_primary DESC,p.position,p.project_id LIMIT 1",
                            params![host_id, roots[0]],
                            |row| row.get(0),
                        )
                        .optional()
                        .map_err(sql_error)?;
                    if let Some(existing_id) = existing {
                        return require_project(conn, &existing_id);
                    }
                }
                if input.restore_project_id.is_some() {
                    let matches_old = match &old {
                        Some(old) => {
                            old.deleted
                                && roots.len() == old.roots.len()
                                && roots.iter().all(|root| {
                                    old.roots.iter().any(|entry| entry.root_path == *root)
                                })
                        }
                        None => false,
                    };
                    if !matches_old {
                        return Err(plain("project.restore-roots-mismatch"));
                    }
                }
                let primary: Option<String> = input.primary_root.clone().or_else(|| {
                    old.as_ref().and_then(|project| {
                        project
                            .roots
                            .iter()
                            .find(|root| root.is_primary && roots.contains(&root.root_path))
                            .map(|root| root.root_path.clone())
                    })
                }).or_else(|| roots.first().cloned());
                if let Some(primary_path) = &primary {
                    if !roots.contains(primary_path) {
                        return Err(plain("project.invalid-primary-root"));
                    }
                }
                let id = old
                    .as_ref()
                    .map(|project| project.id.clone())
                    .unwrap_or_else(crate::wire::new_uuid);
                let overridden = match &input.name {
                    Some(name) => !name.trim().is_empty(),
                    None => old.as_ref().is_some_and(|project| project.name_overridden),
                };
                let requested_name = input
                    .name
                    .as_deref()
                    .map(str::trim)
                    .filter(|name| !name.is_empty());
                let base_name = requested_name
                    .map(ToOwned::to_owned)
                    .or_else(|| {
                        if overridden {
                            old.as_ref().map(|project| project.name.clone())
                        } else {
                            None
                        }
                    })
                    .or_else(|| roots.first().map(|root| crate::paths::basename(root)))
                    .or_else(|| {
                        input
                            .default_name
                            .as_deref()
                            .map(str::trim)
                            .filter(|name| !name.is_empty())
                            .map(ToOwned::to_owned)
                    })
                    .or_else(|| old.as_ref().map(|project| project.name.clone()))
                    .unwrap_or_else(|| "New project".to_owned());
                let mut name = base_name.clone();
                let mut suffix: u64 = 2;
                loop {
                    let conflict: Option<i64> = conn
                        .query_row(
                            "SELECT 1 FROM projects WHERE host_id=? AND name=? AND deleted=0 AND project_id<>?",
                            params![host_id, name, id],
                            |row| row.get(0),
                        )
                        .optional()
                        .map_err(sql_error)?;
                    if conflict.is_none() {
                        break;
                    }
                    name = format!("{base_name} ({suffix})");
                    suffix += 1;
                }
                let now = now_ms();
                let pinned = input
                    .pinned
                    .unwrap_or_else(|| old.as_ref().is_some_and(|project| project.pinned));
                conn.execute(
                    "INSERT INTO projects(project_id,host_id,name,name_overridden,position,pinned,pinned_at,created_at,updated_at) VALUES(?,?,?,?,(SELECT coalesce(min(position),1)-1 FROM projects WHERE host_id=?),?,?,?,?) ON CONFLICT(project_id) DO UPDATE SET name=excluded.name,name_overridden=excluded.name_overridden,pinned=excluded.pinned,pinned_at=excluded.pinned_at,deleted=0,deleted_at=NULL,updated_at=excluded.updated_at",
                    params![
                        id,
                        host_id,
                        name,
                        if overridden { 1 } else { 0 },
                        host_id,
                        if pinned { 1 } else { 0 },
                        if pinned { Some(now) } else { None },
                        now,
                        now
                    ],
                )
                .map_err(sql_error)?;
                conn.execute(
                    "DELETE FROM project_roots WHERE project_id=?",
                    params![id],
                )
                .map_err(sql_error)?;
                for (position, root) in roots.iter().enumerate() {
                    conn.execute(
                        "INSERT INTO project_roots(project_id,root_path,position,is_primary) VALUES(?,?,?,?)",
                        params![
                            id,
                            root,
                            position as i64,
                            if Some(root) == primary.as_ref() { 1 } else { 0 }
                        ],
                    )
                    .map_err(sql_error)?;
                }
                require_project(conn, &id)
            })
        })
    }

    pub fn initialize_project_root(&self, id: &str, path: &str) -> ProjectResult<VirtualProject> {
        self.db.with(|conn| {
            write_transaction(conn, |conn| {
                let project = require_project(conn, id)?;
                if project.host_id != self.owner_host_id {
                    return Err(plain("project.cross-host-move"));
                }
                if project.deleted {
                    return Err(plain("project.deleted"));
                }
                assert_remote_project_roots(&self.owner_host_id, &[path.to_owned()], Some(&project))?;
                if project.roots.is_empty() {
                    conn.execute(
                        "INSERT INTO project_roots(project_id,root_path,position,is_primary) VALUES(?,?,0,1)",
                        params![id, path],
                    )
                    .map_err(sql_error)?;
                    conn.execute(
                        "UPDATE projects SET updated_at=? WHERE project_id=?",
                        params![now_ms(), id],
                    )
                    .map_err(sql_error)?;
                }
                require_project(conn, id)
            })
        })
    }

    pub fn delete_project(&self, id: &str) -> ProjectResult<()> {
        self.db.with(|conn| {
            let now = now_ms();
            conn.execute(
                "UPDATE projects SET deleted=1,deleted_at=?,updated_at=? WHERE project_id=? AND deleted=0 AND host_id=?",
                params![now, now, id, self.owner_host_id],
            )
            .map_err(sql_error)?;
            Ok(())
        })
    }

    pub fn move_task(
        &self,
        task: &ProjectTaskRef,
        project_id: &str,
        add_missing_root: bool,
    ) -> ProjectResult<()> {
        self.db.with(|conn| {
            write_transaction(conn, |conn| {
                let project = require_project(conn, project_id)?;
                if project.deleted {
                    return Err(plain("project.deleted"));
                }
                let row = read_task_row(
                    conn,
                    &task.workspace_path,
                    task.workspace_identity.as_deref(),
                    &task.task_id,
                )?
                .ok_or_else(|| plain("project.task-not-found"))?;
                let row_host = row.host_id.clone().unwrap_or_else(|| "local".to_owned());
                if project.host_id != self.owner_host_id || row_host != project.host_id {
                    return Err(plain("project.cross-host-move"));
                }
                if row.worktree_root.is_some() {
                    return Err(plain("project.worktree-task-immovable"));
                }
                let cwd = row
                    .root_path
                    .clone()
                    .unwrap_or_else(|| row.workspace_path.clone());
                assert_remote_task_directories(
                    &self.owner_host_id,
                    Some(&project),
                    &cwd,
                    &[],
                    row.worktree_root.as_deref(),
                )?;
                if !project.roots.iter().any(|root| root.root_path == cwd) {
                    if !add_missing_root {
                        return Err(plain("project.root-confirmation-required"));
                    }
                    conn.execute(
                        "INSERT INTO project_roots(project_id,root_path,position,is_primary) VALUES(?,?,?,?)",
                        params![
                            project.id,
                            cwd,
                            project.roots.len() as i64,
                            if project.roots.is_empty() { 1 } else { 0 }
                        ],
                    )
                    .map_err(sql_error)?;
                }
                let key = resolve_workspace_key(&task.workspace_path, task.workspace_identity.as_deref());
                conn.execute(
                    "UPDATE tasks SET project_id=?,handoff_pending=handoff_pending | ? WHERE workspace_key=? AND task_id=?",
                    params![project.id, OWNERSHIP_DECIDED, key, task.task_id],
                )
                .map_err(sql_error)?;
                Ok(())
            })
        })
    }

    pub fn reorder_projects(&self, ids: &[String]) -> ProjectResult<()> {
        self.db.with(|conn| {
            write_transaction(conn, |conn| {
                let unique: HashSet<&String> = ids.iter().collect();
                if unique.len() != ids.len() {
                    return Err(plain("project.duplicate-order"));
                }
                for (position, id) in ids.iter().enumerate() {
                    let project = require_project(conn, id)?;
                    if project.host_id != self.owner_host_id {
                        return Err(plain("project.cross-host-move"));
                    }
                    conn.execute(
                        "UPDATE projects SET position=? WHERE project_id=?",
                        params![position as i64, id],
                    )
                    .map_err(sql_error)?;
                }
                Ok(())
            })
        })
    }

    pub fn resolve_session_directories(
        &self,
        task: &ProjectTaskRef,
    ) -> ProjectResult<ProjectDirectories> {
        self.db.with(|conn| self.resolve_directories_on(conn, task))
    }

    fn resolve_directories_on(
        &self,
        conn: &Connection,
        task: &ProjectTaskRef,
    ) -> ProjectResult<ProjectDirectories> {
        let row = read_task_row(
            conn,
            &task.workspace_path,
            task.workspace_identity.as_deref(),
            &task.task_id,
        )?;
        if let Some(row) = &row {
            if row.host_id.as_deref() != Some(self.owner_host_id.as_str()) {
                return Err(host_mismatch("owner"));
            }
        }
        let cwd = match &row {
            Some(row) => row
                .root_path
                .clone()
                .unwrap_or_else(|| task.workspace_path.clone()),
            None => task.workspace_path.clone(),
        };
        let workspace_path = match &row {
            Some(row) if row.worktree_root.is_some() => row.workspace_path.clone(),
            _ => cwd.clone(),
        };
        let project = match row.as_ref().and_then(|row| row.project_id.as_deref()) {
            Some(project_id) => Some(require_project(conn, project_id)?),
            None => None,
        };
        if let (Some(row), Some(project)) = (&row, &project) {
            if row.host_id.as_deref() != Some(project.host_id.as_str()) {
                return Err(host_mismatch("project"));
            }
        }
        let execution_directories = parse_execution_directories(
            row.as_ref()
                .and_then(|row| row.execution_directories.as_deref()),
        )?;
        assert_remote_task_directories(
            &self.owner_host_id,
            project.as_ref(),
            &cwd,
            &execution_directories,
            row.as_ref().and_then(|row| row.worktree_root.as_deref()),
        )?;
        let workspace_identity = row
            .as_ref()
            .and_then(|row| row.workspace_identity.clone())
            .or_else(|| task.workspace_identity.clone());
        let additional_directories = if row
            .as_ref()
            .and_then(|row| row.execution_directories.as_deref())
            .is_some()
        {
            execution_directories
        } else {
            project
                .as_ref()
                .map(|project| {
                    project
                        .roots
                        .iter()
                        .map(|root| root.root_path.clone())
                        .filter(|root| root != &cwd)
                        .collect()
                })
                .unwrap_or_default()
        };
        Ok(ProjectDirectories {
            workspace_path: workspace_path.clone(),
            cwd: if workspace_path != cwd {
                Some(cwd)
            } else {
                None
            },
            workspace_identity,
            additional_directories,
            project_id: project.map(|project| project.id),
        })
    }

    // ── Data repository helpers (project data deletion) ────────────────────

    pub fn read_project_task_refs(
        &self,
        project_id: &str,
    ) -> ProjectResult<Vec<(ProjectTaskRef, String)>> {
        self.db.with(|conn| {
            let mut stmt = conn
                .prepare("SELECT workspace_path,workspace_identity,task_id,root_path FROM tasks WHERE project_id=? AND host_id=? ORDER BY task_id")
                .map_err(sql_error)?;
            let rows = stmt
                .query_map(params![project_id, self.owner_host_id], |row| {
                    let workspace_path: String = row.get(0)?;
                    let workspace_identity: Option<String> = row.get(1)?;
                    let task_id: String = row.get(2)?;
                    let root_path: Option<String> = row.get(3)?;
                    let cwd = root_path.unwrap_or_else(|| workspace_path.clone());
                    Ok((
                        ProjectTaskRef {
                            workspace_path,
                            workspace_identity,
                            task_id,
                        },
                        cwd,
                    ))
                })
                .map_err(sql_error)?;
            let mut result = Vec::new();
            for row in rows {
                result.push(row.map_err(sql_error)?);
            }
            Ok(result)
        })
    }

    pub fn read_task_directories(&self) -> ProjectResult<Vec<(Option<String>, String)>> {
        self.db.with(|conn| {
            let mut stmt = conn
                .prepare("SELECT DISTINCT project_id, coalesce(root_path, workspace_path) AS cwd FROM tasks WHERE host_id=? AND deleted=0")
                .map_err(sql_error)?;
            let rows = stmt
                .query_map(params![self.owner_host_id], |row| {
                    Ok((
                        row.get::<_, Option<String>>(0)?,
                        row.get::<_, String>(1)?,
                    ))
                })
                .map_err(sql_error)?;
            let mut result = Vec::new();
            for row in rows {
                result.push(row.map_err(sql_error)?);
            }
            Ok(result)
        })
    }

    pub fn purge_tasks(&self, tasks: &[ProjectTaskRef]) -> ProjectResult<()> {
        if tasks.is_empty() {
            return Ok(());
        }
        self.db.with(|conn| {
            write_transaction(conn, |conn| {
                let has_admissions = table_exists(conn, "task_group_admissions");
                for task in tasks {
                    let key = resolve_workspace_key(
                        &task.workspace_path,
                        task.workspace_identity.as_deref(),
                    );
                    let row = read_task_row_conn(conn, &key, &task.task_id)?;
                    if let Some(row) = row {
                        let host = row.host_id.unwrap_or_else(|| "local".to_owned());
                        if host != self.owner_host_id {
                            continue;
                        }
                    }
                    conn.execute(
                        "DELETE FROM tasks WHERE workspace_key=? AND task_id=?",
                        params![key, task.task_id],
                    )
                    .map_err(sql_error)?;
                    conn.execute(
                        "DELETE FROM task_group_members WHERE workspace_key=? AND task_id=?",
                        params![key, task.task_id],
                    )
                    .map_err(sql_error)?;
                    if has_admissions {
                        conn.execute(
                            "DELETE FROM task_group_admissions WHERE workspace_key=? AND task_id=?",
                            params![key, task.task_id],
                        )
                        .map_err(sql_error)?;
                    }
                }
                Ok(())
            })
        })
    }

    pub fn mark_tasks_deleted(&self, tasks: &[ProjectTaskRef]) -> ProjectResult<()> {
        if tasks.is_empty() {
            return Ok(());
        }
        self.db.with(|conn| {
            write_transaction(conn, |conn| {
                for task in tasks {
                    let key = resolve_workspace_key(&task.workspace_path, task.workspace_identity.as_deref());
                    conn.execute(
                        "UPDATE tasks SET deleted=1,cli_deleted=1,handoff_pending=handoff_pending & ~1 WHERE workspace_key=? AND task_id=? AND host_id=?",
                        params![key, task.task_id, self.owner_host_id],
                    )
                    .map_err(sql_error)?;
                }
                Ok(())
            })
        })
    }

    pub fn purge_project_if_unreferenced(&self, id: &str) -> ProjectResult<bool> {
        self.db.with(|conn| {
            write_transaction(conn, |conn| {
                let project = read_projects(conn, true)?
                    .into_iter()
                    .find(|project| project.id == id);
                let Some(project) = project else {
                    return Ok(false);
                };
                if !project.deleted || project.host_id != self.owner_host_id {
                    return Ok(false);
                }
                for table in ["tasks", "automations", "off_peak_tasks"] {
                    let referenced: Option<i64> = conn
                        .query_row(
                            &format!("SELECT 1 FROM {table} WHERE project_id=? LIMIT 1"),
                            params![id],
                            |row| row.get(0),
                        )
                        .optional()
                        .map_err(sql_error)?;
                    if referenced.is_some() {
                        return Ok(false);
                    }
                }
                conn.execute("DELETE FROM project_roots WHERE project_id=?", params![id])
                    .map_err(sql_error)?;
                conn.execute("DELETE FROM projects WHERE project_id=?", params![id])
                    .map_err(sql_error)?;
                Ok(true)
            })
        })
    }
}

fn read_task_row_conn(
    conn: &Connection,
    workspace_key: &str,
    task_id: &str,
) -> ProjectResult<Option<ProjectTaskRow>> {
    conn.query_row(
        "SELECT * FROM tasks WHERE workspace_key=? AND task_id=?",
        params![workspace_key, task_id],
        task_row_from_row,
    )
    .optional()
    .map_err(sql_error)
}

fn dedupe_preserving_order(items: Vec<String>) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut result = Vec::with_capacity(items.len());
    for item in items {
        if seen.insert(item.clone()) {
            result.push(item);
        }
    }
    result
}

pub fn assert_remote_project_roots(
    owner_host_id: &str,
    roots: &[String],
    previous: Option<&VirtualProject>,
) -> ProjectResult<()> {
    if owner_host_id == "local" || owner_host_id.is_empty() {
        return Ok(());
    }
    if roots.len() != 1 {
        return Err(plain("project.remote-single-root-required"));
    }
    if let Some(previous) = previous {
        if previous.roots.len() != 1 || previous.roots[0].root_path != roots[0] {
            return Err(plain("project.remote-root-immutable"));
        }
    }
    Ok(())
}

pub fn assert_remote_task_directories(
    owner_host_id: &str,
    project: Option<&VirtualProject>,
    cwd: &str,
    additional_directories: &[String],
    worktree_root: Option<&str>,
) -> ProjectResult<()> {
    if owner_host_id == "local" || owner_host_id.is_empty() {
        return Ok(());
    }
    let project = project.ok_or_else(|| plain("project.remote-project-required"))?;
    let roots: Vec<String> = project
        .roots
        .iter()
        .map(|root| root.root_path.clone())
        .collect();
    assert_remote_project_roots(owner_host_id, &roots, None)?;
    if !additional_directories.is_empty() {
        return Err(plain("project.remote-single-root-required"));
    }
    if roots.first().map(String::as_str) == Some(cwd) {
        return Ok(());
    }
    if let Some(worktree_root) = worktree_root {
        if let Ok(relative) = Path::new(cwd).strip_prefix(Path::new(worktree_root)) {
            let _ = relative;
            return Ok(());
        }
    }
    Err(plain("project.cwd-not-in-roots"))
}

pub fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis() as i64)
        .unwrap_or(0)
}

/// Helper for tests/other modules to compute node-like task key.
pub fn group_task_key(workspace_key: &str, task_id: &str) -> String {
    serde_json::to_string(&json!([workspace_key, task_id])).unwrap_or_default()
}
