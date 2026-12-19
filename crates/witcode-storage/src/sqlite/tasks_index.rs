use std::borrow::Cow;
use std::fs;
use std::path::{Path, PathBuf};

use rusqlite::{params, Connection, OptionalExtension};
use serde::Serialize;
use serde_json::{json, Value};

use super::context::MigrationContext;
use super::migrations::{
    ensure_applied_checksums, migration_checksum, run_migrations, MigrationJournal, MigrationKind,
    MigrationOptions, MigrationResult, SqliteMigration,
};
use super::project_migrations::{has_column, run_project_storage_migrations, table_exists};
use super::sql_consts::*;
use crate::error::{DatabaseStartupErrorCode, Result, StorageError};
use crate::paths::TASKS_INDEX_SIDECARS;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TasksMigrationScope {
    Base,
    ControllerRemote,
    SourceServer,
}

impl TasksMigrationScope {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Base => "base",
            Self::ControllerRemote => "controller-remote",
            Self::SourceServer => "source-server",
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct TasksMigrationOptions {
    pub backup_directories: Vec<PathBuf>,
    pub transaction_open: bool,
    pub now_ms: Option<u64>,
    pub context: MigrationContext,
}

#[derive(Debug, Clone)]
pub struct TasksIndexOptions {
    pub backup_directories: Vec<PathBuf>,
    pub busy_timeout_ms: u64,
    pub now_ms: Option<u64>,
    pub context: MigrationContext,
}

impl Default for TasksIndexOptions {
    fn default() -> Self {
        Self {
            backup_directories: Vec::new(),
            busy_timeout_ms: 5_000,
            now_ms: None,
            context: MigrationContext::default(),
        }
    }
}

fn json_string(value: &Value) -> String {
    serde_json::to_string(value).expect("static JSON value must serialize")
}

fn tasks_0001_checksum_sql() -> String {
    let columns: Value = serde_json::from_str(TASK_COLUMNS_JSON).expect("static columns json");
    json_string(&Value::Array(vec![
        Value::String(TASK_INDEX_SCHEMA.to_string()),
        Value::String(AUTOMATION_SCHEMA.to_string()),
        Value::String(OFF_PEAK_SCHEMA.to_string()),
        columns,
        Value::String(TASK_INDEXES_SQL.to_string()),
        Value::String(TASK_OFF_PEAK_BOUND_INDEX_SQL.to_string()),
        Value::String("scheduled-count-backfill-v1".to_string()),
    ]))
}

const TASK_COLUMNS: &[(&str, &str, &str)] = &[
    ("tasks", "title_overridden", "INTEGER NOT NULL DEFAULT 0"),
    ("tasks", "last_unread_at", "INTEGER NOT NULL DEFAULT 0"),
    ("tasks", "searchable_text", "TEXT NOT NULL DEFAULT ''"),
    ("tasks", "cron_automation_id", "TEXT"),
    ("tasks", "off_peak_task_id", "TEXT"),
    ("automations", "target_task_id", "TEXT"),
    ("automations", "bot_delivery_target", "TEXT"),
    ("automations", "mode", "TEXT"),
    ("automations", "end_at", "INTEGER"),
    ("automations", "schedule_rule", "TEXT"),
    (
        "automations",
        "schedule_edited_by_user",
        "INTEGER NOT NULL DEFAULT 0",
    ),
    ("automations", "thought_level", "TEXT"),
    ("automations", "model_selection", "TEXT"),
    (
        "automations",
        "scheduled_run_count",
        "INTEGER NOT NULL DEFAULT 0",
    ),
    ("automation_runs", "model_selection", "TEXT"),
    ("off_peak_tasks", "thought_level", "TEXT"),
    ("off_peak_tasks", "model_selection", "TEXT"),
    ("off_peak_tasks", "history_deleted_at", "INTEGER"),
];

const EXECUTION_COLUMNS: &[(&str, &str)] = &[
    ("automations", "project_id"),
    ("automations", "host_id"),
    ("automations", "additional_directories"),
    ("off_peak_tasks", "project_id"),
    ("off_peak_tasks", "host_id"),
    ("off_peak_tasks", "additional_directories"),
];

const OFF_PEAK_ACTIVE_PREDICATE: &str =
    "session_id IS NOT NULL AND status NOT IN ('completed','failed','cancelled')";

const SOURCE_SERVER_CHECKSUM_INPUT: [&str; 7] = [
    SOURCE_SERVER_VERIFY_CURRENT_SCHEMA,
    SOURCE_SERVER_ALIAS_AND_LEGACY_VERSION_SCHEMA,
    SOURCE_SERVER_LEDGER_STATUS_INDEX,
    SOURCE_SERVER_STAGED_LEDGER_AND_CONFLICT_SCHEMA,
    SOURCE_SERVER_PUBLISH_LEDGER_AND_CONFLICT_SCHEMA,
    SOURCE_SERVER_ADD_SESSION_GENERATION_COLUMN,
    "legacy-ledger-conflicts-copy-and-v3-adoption-v1",
];

const TASK_BASE_TOUCHED_0001: &[&str] = &[
    "tasks",
    "task_groups",
    "task_group_members",
    "task_group_view_node_orders",
    "task_group_workspace_bootstraps",
    "automations",
    "automation_runs",
    "off_peak_tasks",
];

fn json_array_of_strings(items: &[&str]) -> String {
    let values: Vec<Value> = items
        .iter()
        .map(|item| Value::String((*item).to_string()))
        .collect();
    json_string(&Value::Array(values))
}

pub fn tasks_migrations(scope: TasksMigrationScope) -> Vec<SqliteMigration> {
    match scope {
        TasksMigrationScope::Base => vec![
            SqliteMigration::new(
                "0001_adopt_task_schema",
                "3.12.0",
                tasks_0001_checksum_sql(),
                TASK_BASE_TOUCHED_0001,
            )
            .with_apply(apply_adopt_task_schema),
            SqliteMigration::new(
                "0002_provider_selection",
                "3.12.0",
                json_array_of_strings(&[
                    "legacy-automation-selection-v1",
                    "no-provider-for-legacy-off-peak-v1",
                ]),
                &["automations"],
            )
            .with_apply(apply_import_legacy_automation_selections),
            SqliteMigration::new(
                "0003_official_glm_selection",
                "3.12.0",
                json_array_of_strings(&[TASK_0003_OFFICIAL_GLM_SQL]),
                &["automations"],
            )
            .with_apply(|conn, _| {
                conn.execute_batch(TASK_0003_OFFICIAL_GLM_SQL)
                    .map_err(StorageError::Sqlite)
            }),
            SqliteMigration::new(
                "0004_project_execution_scopes",
                "3.12.0",
                {
                    let cols: Value = Value::Array(
                        EXECUTION_COLUMNS
                            .iter()
                            .map(|(table, column)| json!([table, column]))
                            .collect(),
                    );
                    json_string(&Value::Array(vec![
                        cols,
                        Value::String("nullable-text-v1".to_string()),
                    ]))
                },
                &["automations", "off_peak_tasks"],
            )
            .with_apply(apply_project_execution_scopes),
            SqliteMigration::new(
                "0006_task_group_admissions",
                "3.12.0",
                json_array_of_strings(&[TASK_0006_TASK_GROUP_ADMISSIONS_SQL]),
                &["task_group_admissions"],
            )
            .with_apply(|conn, _| {
                conn.execute_batch(TASK_0006_TASK_GROUP_ADMISSIONS_SQL)
                    .map_err(StorageError::Sqlite)
            }),
            SqliteMigration::new(
                "0007_task_permanent_deletion",
                "3.12.0",
                json_array_of_strings(&["task-permanent-deletion-v1"]),
                &["task_purge"],
            )
            .with_apply(|conn, _| {
                conn.execute_batch(TASK_0007_TASK_PURGE_SQL)
                    .map_err(StorageError::Sqlite)
            }),
        ],
        TasksMigrationScope::ControllerRemote => vec![SqliteMigration::new(
            "0004_controller_remote_identity",
            "3.12.0",
            json_array_of_strings(&[CONTROLLER_REMOTE_SCHEMA_SQL]),
            &["controller_remote_identity_migrations"],
        )
        .with_apply(|conn, _| {
            conn.execute_batch(CONTROLLER_REMOTE_SCHEMA_SQL)
                .map_err(StorageError::Sqlite)
        })],
        TasksMigrationScope::SourceServer => vec![SqliteMigration::new(
            "0005_source_server_workspace_schema",
            "3.12.0",
            json_array_of_strings(&SOURCE_SERVER_CHECKSUM_INPUT),
            &[
                "workspace_alias",
                "workspace_migration_schema_version",
                "workspace_migration_ledger",
                "workspace_migration_conflicts",
                "workspace_migration_ledger_v2",
                "workspace_migration_conflicts_v2",
            ],
        )
        .with_apply(apply_source_server_workspace_schema)],
    }
}

fn apply_adopt_task_schema(conn: &Connection, _context: &MigrationContext) -> Result<()> {
    conn.execute_batch(&format!(
        "{TASK_INDEX_SCHEMA}{AUTOMATION_SCHEMA}{OFF_PEAK_SCHEMA}"
    ))
    .map_err(StorageError::Sqlite)?;
    for (table, column, definition) in TASK_COLUMNS {
        if !has_column(conn, table, column)? {
            conn.execute_batch(&format!(
                "ALTER TABLE {table} ADD COLUMN {column} {definition}"
            ))
            .map_err(StorageError::Sqlite)?;
            if *table == "automations" && *column == "scheduled_run_count" {
                conn.execute_batch("UPDATE automations SET scheduled_run_count=run_count")
                    .map_err(StorageError::Sqlite)?;
            }
        }
    }
    conn.execute_batch(TASK_INDEXES_SQL)
        .map_err(StorageError::Sqlite)?;
    let duplicate: Option<i64> = conn
        .query_row(
            &format!(
                "SELECT 1 FROM off_peak_tasks WHERE {OFF_PEAK_ACTIVE_PREDICATE} \
                 GROUP BY workspace_key, session_id HAVING count(*)>1 LIMIT 1"
            ),
            [],
            |row| row.get(0),
        )
        .optional()
        .map_err(StorageError::Sqlite)?;
    if duplicate.is_none() {
        conn.execute_batch(TASK_OFF_PEAK_BOUND_INDEX_SQL)
            .map_err(StorageError::Sqlite)?;
    }
    Ok(())
}

fn apply_project_execution_scopes(conn: &Connection, _context: &MigrationContext) -> Result<()> {
    for (table, column) in EXECUTION_COLUMNS {
        if !has_column(conn, table, column)? {
            conn.execute_batch(&format!("ALTER TABLE {table} ADD COLUMN {column} TEXT"))
                .map_err(StorageError::Sqlite)?;
        }
    }
    Ok(())
}

#[derive(Debug, Serialize, PartialEq, Eq)]
struct ModelSelectionOptions {
    #[serde(rename = "reasoningLevel")]
    reasoning_level: String,
}

#[derive(Debug, Serialize, PartialEq, Eq)]
struct ModelSelection {
    #[serde(rename = "providerId")]
    provider_id: String,
    #[serde(rename = "modelId")]
    model_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    options: Option<ModelSelectionOptions>,
}

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

/// `decodeURIComponent`-compatible decoding; returns the original string on malformed input.
fn decode_component(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            if index + 2 >= bytes.len() {
                return value.to_string();
            }
            let (Some(high), Some(low)) =
                (hex_value(bytes[index + 1]), hex_value(bytes[index + 2]))
            else {
                return value.to_string();
            };
            out.push((high << 4) | low);
            index += 3;
        } else {
            out.push(bytes[index]);
            index += 1;
        }
    }
    String::from_utf8(out).unwrap_or_else(|_| value.to_string())
}

fn map_provider_name(provider: &str) -> Option<String> {
    let mapped = match provider {
        "builtin:bigmodel" => "bigmodel-api",
        "builtin:zai" => "zai-api",
        "builtin:bigmodel-start-plan" => "account:bigmodel-start-plan",
        "builtin:zai-start-plan" => "account:zai-start-plan",
        "builtin:bigmodel-coding-plan" => "account:bigmodel-individual-coding-plan",
        "builtin:zai-coding-plan" => "account:zai-individual-coding-plan",
        other => {
            if other.starts_with("builtin:") {
                return None;
            }
            other
        }
    };
    Some(mapped.to_string())
}

fn decode_legacy_selection(
    model: Option<&str>,
    provider: Option<&str>,
    thought_level: Option<&str>,
) -> Option<ModelSelection> {
    let value = model?.trim();
    if value.is_empty() {
        return None;
    }
    let mut provider = provider.unwrap_or("").trim().to_string();
    let mut model = value.to_string();
    let mut reasoning_level = thought_level.map(|v| v.trim().to_string());
    if let Some(body) = value.strip_prefix("custom:") {
        let separator = body.find(':')?;
        let parts: Vec<&str> = body.split(':').collect();
        if parts.len() >= 3 && parts[0] == "builtin" {
            provider = format!("builtin:{}", parts[1]);
            model = decode_component(&parts[2..].join(":"));
        } else {
            provider = decode_component(&body[..separator]);
            model = decode_component(&body[separator + 1..]);
        }
    } else if let Some(separator) = value.find('/') {
        provider = value[..separator].to_string();
        model = value[separator + 1..].to_string();
        if let Some(level_separator) = model.find('$') {
            if level_separator > 0 && level_separator < model.len() - 1 {
                let level = model[level_separator + 1..].trim();
                if level.is_empty() {
                    return None;
                }
                reasoning_level = Some(level.to_string());
                model = model[..level_separator].to_string();
            }
        }
    } else if provider == "glm" || provider == "witcode" {
        return None;
    }
    let provider = provider.trim();
    let model = model.trim();
    if provider.is_empty() || model.is_empty() {
        return None;
    }
    let provider_id = map_provider_name(provider)?;
    Some(ModelSelection {
        provider_id,
        model_id: model.to_string(),
        options: reasoning_level
            .filter(|level| !level.is_empty())
            .map(|reasoning_level| ModelSelectionOptions { reasoning_level }),
    })
}

type LegacyAutomationRow = (String, Option<String>, Option<String>, Option<String>);
type AppliedSchemaMigrationRow = (String, String, Option<String>, i64);

fn apply_import_legacy_automation_selections(
    conn: &Connection,
    _context: &MigrationContext,
) -> Result<()> {
    let rows: Vec<LegacyAutomationRow> = {
        let mut statement = conn
            .prepare(
                "SELECT automation_id, model, provider, thought_level FROM automations WHERE model IS NOT NULL",
            )
            .map_err(StorageError::Sqlite)?;
        let rows = statement
            .query_map([], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
            })
            .map_err(StorageError::Sqlite)?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(StorageError::Sqlite)?;
        rows
    };
    for (automation_id, model, provider, thought_level) in rows {
        match decode_legacy_selection(
            model.as_deref(),
            provider.as_deref(),
            thought_level.as_deref(),
        ) {
            Some(selection) => {
                let json = serde_json::to_string(&selection).map_err(|e| {
                    StorageError::json("automations.model_selection", e.to_string())
                })?;
                conn.execute(
                    "UPDATE automations SET model_selection = ? \
                     WHERE automation_id = ? \
                       AND model IS ? AND provider IS ? AND thought_level IS ?",
                    params![json, automation_id, model, provider, thought_level],
                )
                .map_err(StorageError::Sqlite)?;
            }
            None => {
                if model
                    .as_deref()
                    .map(|v| !v.trim().is_empty())
                    .unwrap_or(false)
                {
                    conn.execute(
                        "UPDATE automations SET model_selection=NULL WHERE automation_id=?",
                        [automation_id],
                    )
                    .map_err(StorageError::Sqlite)?;
                }
            }
        }
    }
    conn.execute_batch(
        "UPDATE automations SET model_selection='null' \
         WHERE model_selection IS NULL AND (model IS NULL OR trim(model)='')",
    )
    .map_err(StorageError::Sqlite)?;
    Ok(())
}

fn apply_source_server_workspace_schema(
    conn: &Connection,
    context: &MigrationContext,
) -> Result<()> {
    let now = context.now_ms() as i64;
    conn.execute_batch(SOURCE_SERVER_ALIAS_AND_LEGACY_VERSION_SCHEMA)
        .map_err(StorageError::Sqlite)?;
    let version: Option<i64> = conn
        .query_row(
            "SELECT version FROM workspace_migration_schema_version WHERE schema_name = 'workspace-migration'",
            [],
            |row| row.get(0),
        )
        .optional()
        .map_err(StorageError::Sqlite)?;
    if let Some(version) = version {
        if version > 3 {
            return Err(StorageError::InvalidMigration {
                message: format!(
                    "Unsupported newer Source Server migration schema version: {version}"
                ),
            });
        }
    }
    if version == Some(3) {
        conn.execute_batch(SOURCE_SERVER_LEDGER_STATUS_INDEX)
            .map_err(StorageError::Sqlite)?;
        conn.execute_batch(SOURCE_SERVER_VERIFY_CURRENT_SCHEMA)
            .map_err(StorageError::Sqlite)?;
        return Ok(());
    }
    if version == Some(2) {
        if !has_column(conn, "workspace_migration_ledger", "session_db_generation")? {
            conn.execute_batch(SOURCE_SERVER_ADD_SESSION_GENERATION_COLUMN)
                .map_err(StorageError::Sqlite)?;
        }
        conn.execute(
            "UPDATE workspace_migration_schema_version SET version = 3, updated_at = ? WHERE schema_name = 'workspace-migration'",
            [now],
        )
        .map_err(StorageError::Sqlite)?;
        conn.execute_batch(SOURCE_SERVER_LEDGER_STATUS_INDEX)
            .map_err(StorageError::Sqlite)?;
        conn.execute_batch(SOURCE_SERVER_VERIFY_CURRENT_SCHEMA)
            .map_err(StorageError::Sqlite)?;
        return Ok(());
    }

    let ledger_exists = table_exists(conn, "workspace_migration_ledger")?;
    let conflicts_exists = table_exists(conn, "workspace_migration_conflicts")?;
    let legacy_has_phase = has_column(conn, "workspace_migration_ledger", "phase")?;
    let legacy_has_abandoned_at = has_column(conn, "workspace_migration_ledger", "abandoned_at")?;
    let legacy_has_abandoned_trigger =
        has_column(conn, "workspace_migration_ledger", "abandoned_trigger")?;
    let legacy_has_abandoned_activity = has_column(
        conn,
        "workspace_migration_ledger",
        "abandoned_activity_json",
    )?;
    let legacy_has_session_generation =
        has_column(conn, "workspace_migration_ledger", "session_db_generation")?;
    let conflicts_have_kind = has_column(conn, "workspace_migration_conflicts", "conflict_kind")?;
    let conflicts_have_key = has_column(conn, "workspace_migration_conflicts", "conflict_key")?;
    let conflicts_have_relative_path =
        has_column(conn, "workspace_migration_conflicts", "relative_path")?;

    conn.execute_batch(SOURCE_SERVER_STAGED_LEDGER_AND_CONFLICT_SCHEMA)
        .map_err(StorageError::Sqlite)?;
    if ledger_exists {
        let phase_expression = if legacy_has_phase {
            "CASE\n             WHEN status = 'completed' THEN 'completed'\n             WHEN phase IS NOT NULL THEN phase\n             WHEN status = 'failed' AND error IN (\n               'workspace-task-identity-conflict', 'workspace-config-file-conflict'\n             ) THEN NULL\n             ELSE 'preflight'\n           END"
        } else {
            "CASE\n             WHEN status = 'completed' THEN 'completed'\n             WHEN status = 'failed' AND error IN (\n               'workspace-task-identity-conflict', 'workspace-config-file-conflict'\n             ) THEN NULL\n             ELSE 'preflight'\n           END"
        };
        let abandoned_at = if legacy_has_abandoned_at {
            "abandoned_at"
        } else {
            "NULL"
        };
        let abandoned_trigger = if legacy_has_abandoned_trigger {
            "abandoned_trigger"
        } else {
            "NULL"
        };
        let abandoned_activity = if legacy_has_abandoned_activity {
            "abandoned_activity_json"
        } else {
            "NULL"
        };
        let session_generation = if legacy_has_session_generation {
            "session_db_generation"
        } else {
            "NULL"
        };
        conn.execute_batch(&format!(
            "INSERT INTO workspace_migration_ledger_v2 ( \
               migration_id, path, canonical_key, variant_keys_json, status, phase, \
               task_backup_path, session_backup_path, error, created_at, updated_at, \
               abandoned_at, abandoned_trigger, abandoned_activity_json, \
               session_db_generation \
             ) \
             SELECT migration_id, path, canonical_key, variant_keys_json, status, \
               {phase_expression}, task_backup_path, session_backup_path, error, \
               created_at, updated_at, \
               {abandoned_at}, \
               {abandoned_trigger}, \
               {abandoned_activity}, \
               {session_generation} \
             FROM workspace_migration_ledger"
        ))
        .map_err(StorageError::Sqlite)?;
    }
    if conflicts_exists {
        let conflict_kind = if conflicts_have_kind {
            "conflict_kind"
        } else {
            "'task-identity'"
        };
        let conflict_key = if conflicts_have_key {
            "conflict_key"
        } else {
            "task_id"
        };
        let relative_path = if conflicts_have_relative_path {
            "relative_path"
        } else {
            "NULL"
        };
        conn.execute_batch(&format!(
            "INSERT INTO workspace_migration_conflicts_v2 ( \
               migration_id, path, conflict_kind, conflict_key, task_id, relative_path, \
               source_key, canonical_key, reason, created_at \
             ) \
             SELECT migration_id, path, \
               {conflict_kind}, \
               {conflict_key}, \
               task_id, \
               {relative_path}, \
               source_key, canonical_key, reason, created_at \
             FROM workspace_migration_conflicts"
        ))
        .map_err(StorageError::Sqlite)?;
        conn.execute_batch("DROP TABLE workspace_migration_conflicts")
            .map_err(StorageError::Sqlite)?;
    }
    if ledger_exists {
        conn.execute_batch("DROP TABLE workspace_migration_ledger")
            .map_err(StorageError::Sqlite)?;
    }
    conn.execute_batch(SOURCE_SERVER_PUBLISH_LEDGER_AND_CONFLICT_SCHEMA)
        .map_err(StorageError::Sqlite)?;
    conn.execute(
        "INSERT INTO workspace_migration_schema_version (schema_name, version, updated_at) \
         VALUES ('workspace-migration', 3, ?) \
         ON CONFLICT(schema_name) DO UPDATE SET version = 3, updated_at = excluded.updated_at",
        [now],
    )
    .map_err(StorageError::Sqlite)?;
    conn.execute_batch(SOURCE_SERVER_VERIFY_CURRENT_SCHEMA)
        .map_err(StorageError::Sqlite)?;
    Ok(())
}

/// Run tasks-database migrations for `scope` inside one transaction (upstream `runTasksDatabaseMigrations`).
pub fn run_tasks_database_migrations(
    conn: &Connection,
    scope: TasksMigrationScope,
    options: &TasksMigrationOptions,
) -> Result<MigrationResult> {
    let migrations = tasks_migrations(scope);
    let migration_options = MigrationOptions {
        database: "tasks_schema".to_string(),
        journal: MigrationJournal::TasksSchema,
        transaction_open: options.transaction_open,
        backup_directories: options.backup_directories.clone(),
        now_ms: options.now_ms,
    };
    run_migrations(conn, &migrations, &migration_options, &options.context)
}

pub fn are_tasks_database_migrations_applied(
    conn: &Connection,
    scope: TasksMigrationScope,
) -> Result<bool> {
    let migrations = tasks_migrations(scope);
    if !table_exists(conn, "tasks_schema_migration")? {
        return Ok(false);
    }
    for migration in &migrations {
        let expected = migration_checksum(&migration.sql);
        let applied: Option<String> = conn
            .query_row(
                "SELECT checksum FROM tasks_schema_migration WHERE id=?",
                [migration.id],
                |row| row.get(0),
            )
            .optional()
            .map_err(StorageError::Sqlite)?;
        match applied {
            None => return Ok(false),
            Some(checksum) if checksum != expected => {
                return Err(StorageError::MigrationChecksumMismatch {
                    migration_id: migration.id.to_string(),
                });
            }
            Some(_) => {}
        }
    }
    Ok(true)
}

pub fn inspect_tasks_migration_kind(
    conn: &Connection,
    scope: TasksMigrationScope,
) -> Result<MigrationKind> {
    let migrations = tasks_migrations(scope);
    let statuses = ensure_applied_checksums(conn, &migrations, MigrationJournal::TasksSchema)?;
    if statuses.iter().all(|applied| *applied) {
        return Ok(MigrationKind::None);
    }
    let has_data: Option<i64> = conn
        .query_row(
            "SELECT 1 FROM sqlite_master WHERE type='table' AND name NOT IN ('tasks_schema_migration','schema_migration','sqlite_sequence') LIMIT 1",
            [],
            |row| row.get(0),
        )
        .optional()
        .map_err(StorageError::Sqlite)?;
    Ok(if has_data.is_some() {
        MigrationKind::Upgrade
    } else {
        MigrationKind::Initialize
    })
}

/// Open the tasks-index database, apply WAL/pragma setup, run all tasks/project
/// migrations and reconcile legacy rows (upstream startup ordering).
pub struct TasksIndexDatabase {
    conn: Connection,
    path: PathBuf,
    tasks_migration: MigrationResult,
    project_migration: MigrationResult,
    in_memory: bool,
}

impl TasksIndexDatabase {
    pub fn open(path: impl AsRef<Path>, options: TasksIndexOptions) -> Result<Self> {
        let path = path.as_ref().to_path_buf();
        let in_memory = path.as_os_str() == ":memory:";
        if !in_memory {
            if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
                fs::create_dir_all(parent).map_err(|e| StorageError::io(parent, e))?;
            }
        }
        let mut options = options;
        if options.backup_directories.is_empty() && !in_memory {
            options
                .backup_directories
                .push(crate::paths::backup_dir_for_tasks_database(&path));
        }
        let conn = Connection::open(&path).map_err(StorageError::Sqlite)?;
        configure_tasks_pragmas(&conn, options.busy_timeout_ms, in_memory)?;
        let migration_options = TasksMigrationOptions {
            backup_directories: options.backup_directories.clone(),
            transaction_open: false,
            now_ms: options.now_ms,
            context: options.context.clone(),
        };
        let tasks_migration =
            run_tasks_database_migrations(&conn, TasksMigrationScope::Base, &migration_options)?;
        let project_migration = run_project_storage_migrations(
            &conn,
            &options.context,
            &options.backup_directories,
            options.now_ms,
        )?;
        Ok(Self {
            conn,
            path,
            tasks_migration,
            project_migration,
            in_memory,
        })
    }

    pub fn open_in_memory(mut options: TasksIndexOptions) -> Result<Self> {
        let mut transient_backup: Option<PathBuf> = None;
        if options.backup_directories.is_empty() {
            let dir =
                std::env::temp_dir().join(format!("witcode-tasks-backup-{}", uuid::Uuid::new_v4()));
            options.backup_directories.push(dir.clone());
            transient_backup = Some(dir);
        }
        let result = Self::open(":memory:", options);
        if let Some(dir) = transient_backup {
            let _ = fs::remove_dir_all(dir);
        }
        result
    }

    pub fn connection(&self) -> &Connection {
        &self.conn
    }

    pub fn connection_mut(&mut self) -> &mut Connection {
        &mut self.conn
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn is_in_memory(&self) -> bool {
        self.in_memory
    }

    pub fn tasks_migration(&self) -> &MigrationResult {
        &self.tasks_migration
    }

    pub fn project_migration(&self) -> &MigrationResult {
        &self.project_migration
    }

    pub fn applied_tasks_migrations(&self) -> Result<Vec<(String, String, i64)>> {
        let mut statement = self
            .conn
            .prepare("SELECT id, checksum, time_applied FROM tasks_schema_migration ORDER BY rowid")
            .map_err(StorageError::Sqlite)?;
        let rows = statement
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
            .map_err(StorageError::Sqlite)?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(StorageError::Sqlite)?;
        Ok(rows)
    }

    pub fn applied_schema_migrations(&self) -> Result<Vec<AppliedSchemaMigrationRow>> {
        let mut statement = self
            .conn
            .prepare(
                "SELECT id, checksum, app_version, applied_at FROM schema_migration ORDER BY rowid",
            )
            .map_err(StorageError::Sqlite)?;
        let rows = statement
            .query_map([], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
            })
            .map_err(StorageError::Sqlite)?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(StorageError::Sqlite)?;
        Ok(rows)
    }

    pub fn close(self) -> Result<()> {
        self.conn.close().map_err(|(_, e)| StorageError::Sqlite(e))
    }
}

fn configure_tasks_pragmas(conn: &Connection, busy_timeout_ms: u64, in_memory: bool) -> Result<()> {
    conn.busy_timeout(std::time::Duration::from_millis(busy_timeout_ms))
        .map_err(StorageError::Sqlite)?;
    conn.execute_batch("PRAGMA foreign_keys = ON; PRAGMA synchronous = NORMAL;")
        .map_err(StorageError::Sqlite)?;
    let mode: String = conn
        .query_row("PRAGMA journal_mode = WAL", [], |row| row.get(0))
        .map_err(|e| StorageError::MigrationFailed {
            db_path: PathBuf::from(":memory:"),
            kind: DatabaseStartupErrorCode::from_rusqlite(&e),
            migration_id: None,
            message: e.to_string(),
        })?;
    let mode = mode.to_ascii_lowercase();
    if mode != "wal" && !(in_memory && mode == "memory") {
        return Err(StorageError::MigrationFailed {
            db_path: PathBuf::from(":memory:"),
            kind: DatabaseStartupErrorCode::SqlFailed,
            migration_id: None,
            message: format!("SQLite refused WAL journal mode; received {mode}"),
        });
    }
    Ok(())
}

/// Check whether any WAL frame exists for the tasks-index database.
/// Port of `hasTasksIndexWalFrames` from `project-storage/startup-integrity.ts`.
pub fn has_tasks_index_wal_frames(path: &Path) -> Result<bool> {
    use std::io::Read;
    let wal_path = PathBuf::from(format!("{}-wal", path.display()));
    let mut wal = match fs::File::open(&wal_path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(StorageError::io(&wal_path, error)),
    };
    let main_meta = match fs::metadata(path) {
        Ok(meta) => meta,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Err(StorageError::CorruptStorage(
                "Task storage WAL has no main database".to_string(),
            ));
        }
        Err(error) => return Err(StorageError::io(path, error)),
    };
    if !main_meta.is_file() || main_meta.len() == 0 {
        return Err(StorageError::CorruptStorage(
            "Task storage WAL has an invalid main database".to_string(),
        ));
    }
    let size = wal
        .metadata()
        .map_err(|e| StorageError::io(&wal_path, e))?
        .len();
    const WAL_HEADER_BYTES: u64 = 32;
    const WAL_FRAME_HEADER_BYTES: u64 = 24;
    if size <= WAL_HEADER_BYTES {
        return Ok(false);
    }
    let mut header = [0u8; 12];
    let read = wal
        .read(&mut header)
        .map_err(|e| StorageError::io(&wal_path, e))?;
    if read != header.len() {
        return Ok(false);
    }
    let page_size = u32::from_be_bytes([header[8], header[9], header[10], header[11]]);
    if !(512..=65_536).contains(&page_size) || (page_size & (page_size - 1)) != 0 {
        // Abnormal header with trailing bytes: let SQLite recover and inspect the main db.
        return Ok(true);
    }
    Ok(size >= WAL_HEADER_BYTES + WAL_FRAME_HEADER_BYTES + u64::from(page_size))
}

/// Metadata for `tasks-index.sqlite` sidecar files.
pub fn tasks_index_sidecar_paths(path: &Path) -> Vec<PathBuf> {
    TASKS_INDEX_SIDECARS
        .iter()
        .map(|suffix| PathBuf::from(format!("{}{suffix}", path.display())))
        .collect()
}

/// Parse `tasks-index.sqlite` base checksum input (exposed for tests/diagnostics).
pub fn task_base_0001_checksum_input() -> String {
    tasks_0001_checksum_sql()
}

/// Build a checksum input const for tests.
pub fn task_migration_checksum_inputs(scope: TasksMigrationScope) -> Vec<(String, String)> {
    tasks_migrations(scope)
        .into_iter()
        .map(|m| (m.id.to_string(), m.sql.into_owned()))
        .collect()
}

/// Convenience: ensure a `SqliteMigration` owns its SQL as `Cow`.
pub fn owned_cow(sql: String) -> Cow<'static, str> {
    Cow::Owned(sql)
}
