use std::collections::{HashMap, HashSet};
use std::path::PathBuf;

use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Value};

use super::context::MigrationContext;
use super::migrations::{
    run_migrations, MigrationJournal, MigrationOptions, MigrationResult, SqliteMigration,
};
use super::project_identity::{
    build_remote_workspace_identity, build_server_remote_workspace_identity, host_for_workspace,
};
use super::sql_consts::*;
use crate::error::{Result, StorageError};

pub(crate) const HANDOFF_DELETE: i64 = 1;
pub(crate) const HANDOFF_TITLE: i64 = 2;
pub(crate) const OWNERSHIP_DECIDED: i64 = 8;

const TASK_PROJECT_COLUMNS: &[(&str, &str)] = &[
    ("host_id", "TEXT"),
    ("root_path", "TEXT"),
    ("project_id", "TEXT"),
    ("execution_directories", "TEXT"),
    ("sort_order", "INTEGER"),
    ("cli_title", "TEXT"),
    ("handoff_pending", "INTEGER NOT NULL DEFAULT 0"),
    ("cli_title_source", "TEXT"),
    ("cli_created_at", "INTEGER"),
    ("cli_updated_at", "INTEGER"),
    ("cli_last_outcome", "TEXT"),
    ("cli_deleted", "INTEGER"),
];

const PROJECT_MIGRATION_TABLES: &[&str] = &[
    "tasks",
    "task_groups",
    "task_group_members",
    "task_group_view_node_orders",
    "task_group_workspace_bootstraps",
    "automations",
    "off_peak_tasks",
    "hosts",
    "projects",
    "project_roots",
    "remote_project_entries",
];

pub(crate) fn table_exists(conn: &Connection, table: &str) -> Result<bool> {
    let found: Option<i64> = conn
        .query_row(
            "SELECT 1 FROM sqlite_master WHERE type='table' AND name=?",
            [table],
            |row| row.get(0),
        )
        .optional()
        .map_err(StorageError::Sqlite)?;
    Ok(found.is_some())
}

pub(crate) fn has_column(conn: &Connection, table: &str, column: &str) -> Result<bool> {
    if !table_exists(conn, table)? {
        return Ok(false);
    }
    let found: Option<i64> = conn
        .query_row(
            "SELECT 1 FROM pragma_table_info(?) WHERE name=?",
            [table, column],
            |row| row.get(0),
        )
        .optional()
        .map_err(StorageError::Sqlite)?;
    Ok(found.is_some())
}

fn ensure_columns(conn: &Connection, table: &str, columns: &[(&str, &str)]) -> Result<()> {
    if !table_exists(conn, table)? {
        return Ok(());
    }
    for (column, definition) in columns {
        if !has_column(conn, table, column)? {
            conn.execute_batch(&format!(
                "ALTER TABLE {table} ADD COLUMN {column} {definition}"
            ))
            .map_err(StorageError::Sqlite)?;
        }
    }
    Ok(())
}

fn add_project_schema(conn: &Connection) -> Result<()> {
    conn.execute_batch(PROJECT_SCHEMA_SQL)
        .map_err(StorageError::Sqlite)?;
    ensure_columns(conn, "hosts", &[("membership_id", "TEXT")])?;
    ensure_columns(conn, "tasks", TASK_PROJECT_COLUMNS)?;
    let execution_columns = [
        ("project_id", "TEXT"),
        ("host_id", "TEXT"),
        ("additional_directories", "TEXT"),
    ];
    ensure_columns(conn, "automations", &execution_columns)?;
    ensure_columns(conn, "off_peak_tasks", &execution_columns)?;
    if table_exists(conn, "tasks")? {
        conn.execute_batch(
            "CREATE INDEX IF NOT EXISTS idx_tasks_project ON tasks(project_id,archived,cli_updated_at DESC) WHERE deleted=0",
        )
        .map_err(StorageError::Sqlite)?;
    }
    Ok(())
}

pub(crate) fn ensure_host(
    conn: &Connection,
    workspace_key: &str,
    owner_host_id: Option<&str>,
) -> Result<String> {
    let (host_id, kind) = match owner_host_id {
        Some(owner) => (
            owner.to_string(),
            if owner == "local" { "local" } else { "server" }.to_string(),
        ),
        None => host_for_workspace(workspace_key),
    };
    conn.execute(
        "INSERT OR IGNORE INTO hosts(host_id,kind,position) VALUES(?1,?2,(SELECT count(*) FROM hosts))",
        params![host_id, kind],
    )
    .map_err(StorageError::Sqlite)?;
    Ok(host_id)
}

fn unique_root_project(
    conn: &Connection,
    host_id: Option<&str>,
    root_path: &str,
) -> Result<Option<String>> {
    let mut statement = conn
        .prepare(
            "SELECT p.project_id FROM projects p JOIN project_roots r USING(project_id) \
             WHERE p.host_id=? AND p.deleted=0 AND r.root_path=? LIMIT 2",
        )
        .map_err(StorageError::Sqlite)?;
    let ids: Vec<String> = statement
        .query_map(params![host_id, root_path], |row| row.get(0))
        .map_err(StorageError::Sqlite)?
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(StorageError::Sqlite)?;
    Ok(if ids.len() == 1 {
        Some(ids[0].clone())
    } else {
        None
    })
}

fn root_name(path: &str) -> String {
    let name = if path.contains('\\') {
        path.rsplit('\\').next().unwrap_or(path)
    } else {
        path.rsplit('/').next().unwrap_or(path)
    };
    if name.is_empty() {
        path.to_string()
    } else {
        name.to_string()
    }
}

fn discovered_project(
    conn: &Connection,
    workspace_key: &str,
    _task_id: &str,
    root_path: &str,
    host_id: Option<&str>,
    forked_from_task_id: Option<&str>,
) -> Result<Option<String>> {
    let Some(host_id) = host_id else {
        return Ok(None);
    };
    if let Some(forked) = forked_from_task_id.filter(|v| !v.is_empty()) {
        let project: Option<String> = conn
            .query_row(
                "SELECT t.project_id FROM tasks t JOIN projects p USING(project_id) \
                 WHERE t.workspace_key=? AND t.task_id=? AND t.host_id=? AND t.root_path=? \
                 AND p.host_id=t.host_id AND t.deleted=0 AND coalesce(t.cli_deleted,0)=0 \
                 AND (t.host_id='local' OR ((SELECT count(*) FROM project_roots WHERE project_id=p.project_id)=1 \
                   AND EXISTS(SELECT 1 FROM project_roots WHERE project_id=p.project_id AND root_path=t.root_path)))",
                params![workspace_key, forked, host_id, root_path],
                |row| row.get(0),
            )
            .optional()
            .map_err(StorageError::Sqlite)?;
        return Ok(project.filter(|v| !v.is_empty()));
    }
    let project = unique_root_project(conn, Some(host_id), root_path)?;
    if let Some(project_id) = &project {
        if host_id != "local" {
            let count: i64 = conn
                .query_row(
                    "SELECT count(*) FROM project_roots WHERE project_id=?",
                    [project_id],
                    |row| row.get(0),
                )
                .map_err(StorageError::Sqlite)?;
            if count != 1 {
                return Ok(None);
            }
        }
    }
    Ok(project)
}

fn create_project(
    conn: &Connection,
    host_id: &str,
    name: &str,
    roots: &[String],
    overridden: bool,
    now: i64,
) -> Result<String> {
    let base_name = if name.is_empty() { "新项目" } else { name };
    let mut unique_name = base_name.to_string();
    let mut suffix = 2u32;
    while conn
        .query_row(
            "SELECT 1 FROM projects WHERE host_id=? AND name=? AND deleted=0",
            params![host_id, unique_name],
            |_| Ok(()),
        )
        .optional()
        .map_err(StorageError::Sqlite)?
        .is_some()
    {
        unique_name = format!("{base_name} ({suffix})");
        suffix += 1;
    }
    let id = uuid::Uuid::new_v4().to_string();
    conn.execute(
        "INSERT INTO projects(project_id,host_id,name,name_overridden,position,created_at,updated_at) \
         VALUES(?,?,?,?,(SELECT count(*) FROM projects WHERE host_id=?),?,?)",
        params![
            id,
            host_id,
            unique_name,
            if overridden { 1 } else { 0 },
            host_id,
            now,
            now
        ],
    )
    .map_err(StorageError::Sqlite)?;
    for (index, root) in roots.iter().enumerate() {
        conn.execute(
            "INSERT INTO project_roots(project_id,root_path,position,is_primary) VALUES(?,?,?,?)",
            params![id, root, index as i64, if index == 0 { 1 } else { 0 }],
        )
        .map_err(StorageError::Sqlite)?;
    }
    Ok(id)
}

struct LegacyTaskRow {
    workspace_key: String,
    workspace_path: String,
    task_id: String,
    project_id: Option<String>,
}

fn initialize_legacy_task_identity(
    conn: &Connection,
    assign_project: bool,
    owner_host_id: Option<&str>,
) -> Result<()> {
    if !table_exists(conn, "tasks")? {
        return Ok(());
    }
    let mut statement = conn
        .prepare(
            "SELECT workspace_key,workspace_path,task_id,project_id FROM tasks WHERE host_id IS NULL",
        )
        .map_err(StorageError::Sqlite)?;
    let rows: Vec<LegacyTaskRow> = statement
        .query_map([], |row| {
            Ok(LegacyTaskRow {
                workspace_key: row.get(0)?,
                workspace_path: row.get(1)?,
                task_id: row.get(2)?,
                project_id: row.get(3)?,
            })
        })
        .map_err(StorageError::Sqlite)?
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(StorageError::Sqlite)?;
    drop(statement);
    for row in rows {
        let host_id = ensure_host(conn, &row.workspace_key, owner_host_id)?;
        let project_id = match row.project_id {
            Some(project_id) => Some(project_id),
            None if assign_project => {
                unique_root_project(conn, Some(&host_id), &row.workspace_path)?
            }
            None => None,
        };
        conn.execute(
            "UPDATE tasks SET host_id=?,root_path=workspace_path,project_id=?,\
             cli_title=title,cli_title_source=CASE WHEN title_overridden=1 THEN 'custom' ELSE 'default' END,\
             cli_created_at=created_at,cli_updated_at=updated_at,\
             cli_last_outcome=CASE WHEN task_status='error' THEN 'error' WHEN task_status='interrupted' THEN 'interrupted' WHEN task_status='completed' THEN 'completed' ELSE NULL END,\
             cli_deleted=0,handoff_pending=handoff_pending | ? | CASE WHEN deleted=1 THEN 1 ELSE 0 END | CASE WHEN title_overridden=1 THEN 2 ELSE 0 END \
             WHERE workspace_key=? AND task_id=? AND host_id IS NULL",
            params![
                host_id,
                project_id,
                if assign_project { OWNERSHIP_DECIDED } else { 0 },
                row.workspace_key,
                row.task_id
            ],
        )
        .map_err(StorageError::Sqlite)?;
    }
    Ok(())
}

fn migrate_connection_hosts(
    conn: &Connection,
    context: &MigrationContext,
) -> Result<HashMap<String, String>> {
    let mut aliases = HashMap::new();
    let settings = context.project_settings.clone().unwrap_or_default();
    let preferred: HashSet<String> = settings
        .source_servers
        .iter()
        .filter_map(|source| source.preferred_profile_id.clone())
        .collect();
    let mut profiles: Vec<_> = settings
        .connection_profiles
        .iter()
        .filter(|profile| profile.lifecycle_state.as_deref() != Some("retired"))
        .collect();
    profiles.sort_by(|a, b| {
        let a_pref = a
            .profile_id
            .as_ref()
            .map(|id| preferred.contains(id))
            .unwrap_or(false);
        let b_pref = b
            .profile_id
            .as_ref()
            .map(|id| preferred.contains(id))
            .unwrap_or(false);
        b_pref.cmp(&a_pref)
    });
    let mut written = HashSet::new();
    for profile in profiles {
        let target = profile.target.clone().unwrap_or(Value::Null);
        let address_identity = build_remote_workspace_identity("/", &target)?;
        let address_id = host_for_workspace(&address_identity).0;
        let stable_id = match profile
            .source_server_id
            .as_deref()
            .filter(|v| !v.is_empty())
        {
            Some(server_id) => {
                let identity = build_server_remote_workspace_identity(server_id, "/")?;
                host_for_workspace(&identity).0
            }
            None => address_id.clone(),
        };
        aliases.insert(address_id.clone(), stable_id.clone());
        aliases.insert(stable_id.clone(), stable_id.clone());
        if !written.insert(stable_id.clone()) {
            continue;
        }
        ensure_host(conn, &address_identity, Some(&stable_id))?;
        let target_kind = target
            .get("kind")
            .and_then(Value::as_str)
            .ok_or_else(|| StorageError::InvalidMigration {
                message: "connection profile target kind is missing".to_string(),
            })?
            .to_string();
        let target_json = serde_json::to_string(&target)
            .map_err(|e| StorageError::json("connection_profiles", e.to_string()))?;
        conn.execute(
            "UPDATE hosts SET kind=?,target_json=?,membership_id=?,last_opened_at=? WHERE host_id=?",
            params![
                target_kind,
                target_json,
                uuid::Uuid::new_v4().to_string(),
                profile.last_connected_at,
                stable_id
            ],
        )
        .map_err(StorageError::Sqlite)?;
    }
    Ok(aliases)
}

struct WorkspaceEntry {
    path: String,
    host_id: String,
}

fn insert_workspace(
    workspaces: &mut Vec<(String, WorkspaceEntry)>,
    index: &mut HashMap<String, usize>,
    key: String,
    entry: WorkspaceEntry,
) {
    if let Some(existing) = index.get(&key) {
        workspaces[*existing].1 = entry;
    } else {
        index.insert(key.clone(), workspaces.len());
        workspaces.push((key, entry));
    }
}

fn migrate_projects_inner(conn: &Connection, context: &MigrationContext) -> Result<()> {
    let now = context.now_ms() as i64;
    add_project_schema(conn)?;
    let trusted_host_id = context.host_id.as_deref();
    ensure_host(conn, "local", trusted_host_id)?;
    initialize_legacy_task_identity(conn, false, trusted_host_id)?;
    let settings = context.project_settings.clone().unwrap_or_default();
    let remote_owner = trusted_host_id.unwrap_or("local") != "local";
    let host_aliases = if remote_owner {
        HashMap::new()
    } else {
        migrate_connection_hosts(conn, context)?
    };

    let mut workspaces: Vec<(String, WorkspaceEntry)> = Vec::new();
    let mut workspace_index: HashMap<String, usize> = HashMap::new();
    for entry in &settings.last_workspace_session {
        match entry.kind.as_deref() {
            Some("local") if entry.workspace_purpose.as_deref() != Some("conversation") => {
                if let Some(path) = entry.workspace_path.clone() {
                    let host_id = trusted_host_id.unwrap_or("local").to_string();
                    insert_workspace(
                        &mut workspaces,
                        &mut workspace_index,
                        path.clone(),
                        WorkspaceEntry { path, host_id },
                    );
                }
            }
            Some("remote") if !remote_owner => {
                let Some(target) = entry.target.as_ref() else {
                    continue;
                };
                let path = entry.workspace_path.clone().unwrap_or_default();
                let identity = match &entry.workspace_identity {
                    Some(identity) => identity.clone(),
                    None => build_remote_workspace_identity(&path, target)?,
                };
                let known_host_id = host_aliases.get(&host_for_workspace(&identity).0).cloned();
                let host_id = ensure_host(conn, &identity, known_host_id.as_deref())?;
                let target_json = serde_json::to_string(target)
                    .map_err(|e| StorageError::json("lastWorkspaceSession", e.to_string()))?;
                conn.execute(
                    "UPDATE hosts SET target_json=coalesce(target_json,?),last_connection_status=?,last_connection_error=?,last_opened_at=? WHERE host_id=?",
                    params![
                        target_json,
                        entry.last_connection_status,
                        entry.last_connection_error,
                        entry.last_opened_at,
                        host_id
                    ],
                )
                .map_err(StorageError::Sqlite)?;
                let cached_roots = serde_json::to_string(&json!([{
                    "rootPath": path,
                    "position": 0,
                    "isPrimary": true
                }]))
                .map_err(|e| StorageError::json("remote_project_entries", e.to_string()))?;
                let legacy_json = serde_json::to_string(entry)
                    .map_err(|e| StorageError::json("lastWorkspaceSession", e.to_string()))?;
                conn.execute(
                    "INSERT INTO remote_project_entries(entry_id,host_id,cached_name,cached_roots_json,legacy_workspace_json) VALUES(?,?,?,?,?)",
                    params![
                        uuid::Uuid::new_v4().to_string(),
                        host_id,
                        root_name(&path),
                        cached_roots,
                        legacy_json
                    ],
                )
                .map_err(StorageError::Sqlite)?;
            }
            _ => {}
        }
    }

    if remote_owner && table_exists(conn, "tasks")? {
        let conversations: HashSet<String> = settings
            .last_workspace_session
            .iter()
            .filter(|entry| entry.workspace_purpose.as_deref() == Some("conversation"))
            .filter_map(|entry| entry.workspace_path.clone())
            .collect();
        let host_id = trusted_host_id.unwrap_or("local");
        let mut statement = conn
            .prepare(
                "SELECT root_path FROM tasks WHERE host_id=? AND project_id IS NULL AND deleted=0 \
                 AND replace(root_path, char(92), '/') NOT GLOB '*/.witcode/workspace/*' \
                 GROUP BY root_path ORDER BY max(updated_at) DESC, root_path",
            )
            .map_err(StorageError::Sqlite)?;
        let rows: Vec<String> = statement
            .query_map([host_id], |row| row.get(0))
            .map_err(StorageError::Sqlite)?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(StorageError::Sqlite)?;
        drop(statement);
        for path in rows {
            if !workspace_index.contains_key(&path) && !conversations.contains(&path) {
                insert_workspace(
                    &mut workspaces,
                    &mut workspace_index,
                    path.clone(),
                    WorkspaceEntry {
                        path,
                        host_id: host_id.to_string(),
                    },
                );
            }
        }
    }

    {
        let mut statement = conn
            .prepare(
                "SELECT host_id FROM hosts WHERE target_json IS NOT NULL AND membership_id IS NULL",
            )
            .map_err(StorageError::Sqlite)?;
        let host_ids: Vec<String> = statement
            .query_map([], |row| row.get(0))
            .map_err(StorageError::Sqlite)?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(StorageError::Sqlite)?;
        drop(statement);
        for host_id in host_ids {
            conn.execute(
                "UPDATE hosts SET membership_id=? WHERE host_id=?",
                params![uuid::Uuid::new_v4().to_string(), host_id],
            )
            .map_err(StorageError::Sqlite)?;
        }
    }

    for (key, workspace) in &workspaces {
        let project_id = create_project(
            conn,
            &workspace.host_id,
            &root_name(&workspace.path),
            std::slice::from_ref(&workspace.path),
            false,
            now,
        )?;
        if table_exists(conn, "tasks")? {
            conn.execute(
                "UPDATE tasks SET project_id=? WHERE workspace_key=?",
                params![project_id, key],
            )
            .map_err(StorageError::Sqlite)?;
        }
    }

    if table_exists(conn, "tasks")? {
        let mut statement = conn
            .prepare("SELECT workspace_key,task_id,host_id,root_path FROM tasks WHERE project_id IS NULL")
            .map_err(StorageError::Sqlite)?;
        let rows: Vec<(String, String, Option<String>, String)> = statement
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, Option<String>>(2)?,
                    row.get::<_, String>(3)?,
                ))
            })
            .map_err(StorageError::Sqlite)?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(StorageError::Sqlite)?;
        drop(statement);
        for (workspace_key, task_id, host_id, root_path) in rows {
            let project = unique_root_project(conn, host_id.as_deref(), &root_path)?;
            conn.execute(
                "UPDATE tasks SET project_id=? WHERE workspace_key=? AND task_id=?",
                params![project, workspace_key, task_id],
            )
            .map_err(StorageError::Sqlite)?;
        }
        conn.execute_batch(&format!(
            "UPDATE tasks SET handoff_pending=handoff_pending | {OWNERSHIP_DECIDED}"
        ))
        .map_err(StorageError::Sqlite)?;
        let duplicate: Option<i64> = conn
            .query_row(
                "SELECT 1 FROM tasks GROUP BY host_id,task_id HAVING count(*)>1 LIMIT 1",
                [],
                |row| row.get(0),
            )
            .optional()
            .map_err(StorageError::Sqlite)?;
        let unique = if duplicate.is_some() { "" } else { "UNIQUE " };
        conn.execute_batch(&format!(
            "CREATE {unique}INDEX IF NOT EXISTS idx_tasks_host_task ON tasks(host_id,task_id)"
        ))
        .map_err(StorageError::Sqlite)?;
    }

    for table in ["automations", "off_peak_tasks"] {
        if !table_exists(conn, table)? {
            continue;
        }
        let mut statement = conn
            .prepare(&format!(
                "SELECT DISTINCT workspace_key,workspace_path FROM {table}"
            ))
            .map_err(StorageError::Sqlite)?;
        let rows: Vec<(String, String)> = statement
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .map_err(StorageError::Sqlite)?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(StorageError::Sqlite)?;
        drop(statement);
        for (workspace_key, workspace_path) in rows {
            let host_id = trusted_host_id
                .map(ToOwned::to_owned)
                .unwrap_or_else(|| host_for_workspace(&workspace_key).0);
            let project = unique_root_project(conn, Some(&host_id), &workspace_path)?;
            conn.execute(
                &format!(
                    "UPDATE {table} SET host_id=?,project_id=?,additional_directories='[]' WHERE workspace_key=?"
                ),
                params![host_id, project, workspace_key],
            )
            .map_err(StorageError::Sqlite)?;
        }
    }
    Ok(())
}

pub(crate) fn apply_migrate_projects(conn: &Connection, context: &MigrationContext) -> Result<()> {
    migrate_projects_inner(conn, context)?;
    context.project_state.mark_first_project_migration();
    Ok(())
}

pub(crate) fn apply_migrate_default_workspace_tasks(
    conn: &Connection,
    context: &MigrationContext,
) -> Result<()> {
    let host_id = context.host_id.as_deref().unwrap_or("local");
    let now = context.now_ms() as i64;
    let mut statement = conn
        .prepare(DEFAULT_WORKSPACE_CANDIDATES_SQL)
        .map_err(StorageError::Sqlite)?;
    let ids: Vec<String> = statement
        .query_map([host_id], |row| row.get(0))
        .map_err(StorageError::Sqlite)?
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(StorageError::Sqlite)?;
    drop(statement);
    for project_id in ids {
        conn.execute(
            "UPDATE tasks SET project_id=NULL WHERE project_id=? AND host_id=?",
            params![project_id, host_id],
        )
        .map_err(StorageError::Sqlite)?;
        conn.execute(
            "UPDATE projects SET deleted=1,deleted_at=?,updated_at=? WHERE project_id=?",
            params![now, now, project_id],
        )
        .map_err(StorageError::Sqlite)?;
    }
    Ok(())
}

fn migrate_initial_workspace_order(conn: &Connection, context: &MigrationContext) -> Result<()> {
    if context.host_id.as_deref().unwrap_or("local") != "local" {
        return Ok(());
    }
    let settings = context.project_settings.clone().unwrap_or_default();
    let mut position: i64 = 0;
    let mut assigned: HashSet<String> = HashSet::new();
    for workspace in &settings.last_workspace_session {
        if workspace.kind.as_deref() == Some("remote") {
            let legacy = serde_json::to_string(workspace)
                .map_err(|e| StorageError::json("lastWorkspaceSession", e.to_string()))?;
            if !assigned.insert(legacy.clone()) {
                continue;
            }
            let changes = conn
                .execute(
                    "UPDATE remote_project_entries SET initial_position=? WHERE legacy_workspace_json=?",
                    params![position, legacy],
                )
                .map_err(StorageError::Sqlite)?;
            if changes > 0 {
                position += 1;
            }
        } else {
            let Some(path) = workspace.workspace_path.as_deref() else {
                continue;
            };
            let project_id: Option<String> = conn
                .query_row(
                    "SELECT p.project_id FROM projects p JOIN project_roots r ON r.project_id=p.project_id \
                     WHERE p.host_id='local' AND p.deleted=0 AND r.root_path=?",
                    [path],
                    |row| row.get(0),
                )
                .optional()
                .map_err(StorageError::Sqlite)?;
            let Some(project_id) = project_id else {
                continue;
            };
            if !assigned.insert(project_id.clone()) {
                continue;
            }
            conn.execute(
                "UPDATE projects SET position=? WHERE project_id=?",
                params![position, project_id],
            )
            .map_err(StorageError::Sqlite)?;
            position += 1;
        }
    }
    Ok(())
}

pub(crate) fn apply_migrate_initial_workspace_order(
    conn: &Connection,
    context: &MigrationContext,
) -> Result<()> {
    conn.execute_batch(INITIAL_WORKSPACE_ORDER_SQL)
        .map_err(StorageError::Sqlite)?;
    if context.project_state.first_project_migration() {
        migrate_initial_workspace_order(conn, context)?;
    }
    Ok(())
}

type LegacyTaskOwnershipRow = (String, String, String, Option<String>, Option<String>);

pub(crate) fn repair_remote_task_ownership(conn: &Connection) -> Result<()> {
    if !table_exists(conn, "tasks")? {
        return Ok(());
    }
    loop {
        let mut changed: usize = 0;
        let rows: Vec<LegacyTaskOwnershipRow> = {
            let mut statement = conn
                .prepare(
                    "SELECT workspace_key,task_id,root_path,host_id,forked_from_task_id \
                     FROM tasks WHERE host_id<>'local' AND project_id IS NULL AND deleted=0 AND coalesce(cli_deleted,0)=0",
                )
                .map_err(StorageError::Sqlite)?;
            let rows = statement
                .query_map([], |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                    ))
                })
                .map_err(StorageError::Sqlite)?
                .collect::<rusqlite::Result<Vec<_>>>()
                .map_err(StorageError::Sqlite)?;
            rows
        };
        for (workspace_key, task_id, root_path, host_id, forked_from_task_id) in rows {
            let project = discovered_project(
                conn,
                &workspace_key,
                &task_id,
                &root_path,
                host_id.as_deref(),
                forked_from_task_id.as_deref(),
            )?;
            if let Some(project) = project {
                let changes = conn
                    .execute(
                        "UPDATE tasks SET project_id=?,handoff_pending=handoff_pending | ? \
                         WHERE workspace_key=? AND task_id=? AND project_id IS NULL",
                        params![project, OWNERSHIP_DECIDED, workspace_key, task_id],
                    )
                    .map_err(StorageError::Sqlite)?;
                changed += changes;
            }
        }
        if changed == 0 {
            break;
        }
    }
    Ok(())
}

pub(crate) fn apply_repair_remote_task_ownership(
    conn: &Connection,
    _context: &MigrationContext,
) -> Result<()> {
    repair_remote_task_ownership(conn)
}

fn initialize_legacy_definitions(conn: &Connection, owner_host_id: Option<&str>) -> Result<()> {
    for table in ["automations", "off_peak_tasks"] {
        if !table_exists(conn, table)? {
            continue;
        }
        let rows: Vec<(String, String, Option<String>)> = {
            let mut statement = conn
                .prepare(&format!(
                    "SELECT DISTINCT workspace_key,workspace_path,project_id FROM {table} WHERE host_id IS NULL"
                ))
                .map_err(StorageError::Sqlite)?;
            let rows = statement
                .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
                .map_err(StorageError::Sqlite)?
                .collect::<rusqlite::Result<Vec<_>>>()
                .map_err(StorageError::Sqlite)?;
            rows
        };
        for (workspace_key, workspace_path, project_id) in rows {
            let host_id = ensure_host(conn, &workspace_key, owner_host_id)?;
            let project_id = match project_id {
                Some(project_id) => Some(project_id),
                None => unique_root_project(conn, Some(&host_id), &workspace_path)?,
            };
            conn.execute(
                &format!(
                    "UPDATE {table} SET host_id=?,project_id=?,additional_directories=coalesce(additional_directories,'[]') \
                     WHERE workspace_key=? AND workspace_path=? AND host_id IS NULL"
                ),
                params![host_id, project_id, workspace_key, workspace_path],
            )
            .map_err(StorageError::Sqlite)?;
        }
    }
    Ok(())
}

/// Idempotent startup reconciliation run after project migrations (upstream `reconcileLegacy`).
pub fn reconcile_legacy(conn: &Connection, owner_host_id: Option<&str>) -> Result<()> {
    conn.execute_batch("BEGIN IMMEDIATE")
        .map_err(StorageError::Sqlite)?;
    let result = (|| -> Result<()> {
        ensure_host(conn, "local", owner_host_id)?;
        initialize_legacy_task_identity(conn, true, owner_host_id)?;
        initialize_legacy_definitions(conn, owner_host_id)?;
        if table_exists(conn, "tasks")? {
            conn.execute_batch(&format!(
                "UPDATE tasks SET handoff_pending=handoff_pending | {HANDOFF_DELETE} WHERE deleted=1 AND coalesce(cli_deleted,0)=0;\
                 UPDATE tasks SET handoff_pending=handoff_pending | {HANDOFF_TITLE} \
                 WHERE title_overridden=1 AND (coalesce(cli_title_source,'')<>'custom' OR coalesce(cli_title,'')<>title);"
            ))
            .map_err(StorageError::Sqlite)?;
        }
        Ok(())
    })();
    match result {
        Ok(()) => conn.execute_batch("COMMIT").map_err(StorageError::Sqlite),
        Err(error) => {
            if !conn.is_autocommit() {
                let _ = conn.execute_batch("ROLLBACK");
            }
            Err(error)
        }
    }
}

/// Project-storage migrations registered on the tasks-index database
/// (journal `schema_migration`, applied-at column `applied_at`).
pub fn project_storage_migrations() -> Vec<SqliteMigration> {
    vec![
        SqliteMigration::new(
            "0005_projects",
            "3.12.0",
            PROJECT_0005_SQL,
            PROJECT_MIGRATION_TABLES,
        )
        .with_previous_ids(&["0001_projects"])
        .with_apply(apply_migrate_projects),
        SqliteMigration::new(
            "0006_default_workspace_tasks",
            "3.12.0",
            PROJECT_0006_SQL,
            &["tasks", "projects"],
        )
        .with_apply(apply_migrate_default_workspace_tasks),
        SqliteMigration::new(
            "0007_initial_workspace_order",
            "3.16.2",
            PROJECT_0007_SQL,
            &["projects", "remote_project_entries"],
        )
        .with_apply(apply_migrate_initial_workspace_order),
        SqliteMigration::new(
            "0008_remote_entry_deleted_cache",
            "3.16.3",
            PROJECT_0008_SQL,
            &["remote_project_entries"],
        ),
        SqliteMigration::new(
            "0009_session_creation_commands",
            "3.16.3",
            PROJECT_0009_SQL,
            &["session_creation_commands"],
        ),
        SqliteMigration::new(
            "0010_remote_task_ownership",
            "3.17.2",
            REMOTE_TASK_OWNERSHIP_MIGRATION,
            &["tasks"],
        )
        .with_apply(apply_repair_remote_task_ownership),
        SqliteMigration::new(
            "0010_task_worktree_root",
            "3.18.0",
            PROJECT_0010_TASK_WORKTREE_ROOT_SQL,
            &["tasks"],
        ),
        SqliteMigration::new(
            "0011_task_unarchived_at",
            "4.0.1",
            PROJECT_0011_TASK_UNARCHIVED_AT_SQL,
            &["tasks"],
        ),
    ]
}

/// Run project-storage migrations and the post-migration reconciliation.
pub fn run_project_storage_migrations(
    conn: &Connection,
    context: &MigrationContext,
    backup_directories: &[PathBuf],
    now_ms: Option<u64>,
) -> Result<MigrationResult> {
    let options = MigrationOptions {
        database: "tasks_index".to_string(),
        journal: MigrationJournal::Schema {
            applied_at_column: "applied_at",
        },
        transaction_open: false,
        backup_directories: backup_directories.to_vec(),
        now_ms,
    };
    let result = run_migrations(conn, &project_storage_migrations(), &options, context)?;
    reconcile_legacy(conn, context.host_id.as_deref())?;
    Ok(result)
}
