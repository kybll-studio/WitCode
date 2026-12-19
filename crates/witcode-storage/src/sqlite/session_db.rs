use std::borrow::Cow;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use rusqlite::Connection;

use super::context::MigrationContext;
use super::migrations::{
    inspect_migration_kind, run_migrations, MigrationJournal, MigrationKind, MigrationOptions,
    MigrationResult, SqliteMigration,
};
use super::sql_consts::*;
use crate::error::{DatabaseStartupErrorCode, Result, StorageError};
use crate::paths::backup_dir_for_cli_database;

pub const SESSION_MIGRATION_COUNT: usize = 27;

const T0001: &[&str] = &[
    "input_history",
    "message",
    "part",
    "permission",
    "session",
    "session_entry",
    "todo",
];
const T0002: &[&str] = &["local_setting"];
const T0003: &[&str] = &["local_setting"];
const T0004: &[&str] = &["session_target"];
const T0005: &[&str] = &["session_target", "session_target_next"];
const T0006: &[&str] = &["input_history"];
const T0007: &[&str] = &[
    "session",
    "session_task_link",
    "workflow_activity",
    "workflow_definition",
    "workflow_event",
    "workflow_run",
];
const T0008: &[&str] = &["workflow_definition"];
const T0009: &[&str] = &["session"];
const T0010: &[&str] = &["model_usage", "tool_usage", "turn_usage"];
const T0011: &[&str] = &["session_target"];
const T0012: &[&str] = &["session"];
const T0013: &[&str] = &["session_target"];
const T0014: &[&str] = &["message", "part"];
const T0015: &[&str] = &["message", "part"];
const T0016: &[&str] = &["session_input"];
const T0017: &[&str] = &["session_input", "session_input_before_start_now"];
const T0018: &[&str] = &["session_input", "session_input_before_failed_status"];
const T0019: &[&str] = &[
    "dwf_run",
    "dwf_actor",
    "dwf_artifact",
    "dwf_node",
    "dwf_event",
];
const T0020: &[&str] = &["message", "part", "session_entry"];
const T0021: &[&str] = &["session_entry"];
const T0022: &[&str] = &["session_entry"];
const T0023: &[&str] = &["session"];
const T0024: &[&str] = &["witcode_database_identity"];
const T0025: &[&str] = &["session_purge", "session_runtime_presence"];
const T0026: &[&str] = &["dwf_run"];
const T0027: &[&str] = &["session", "session_purge"];

fn session_soft_delete_outcome_apply(conn: &Connection, _context: &MigrationContext) -> Result<()> {
    let mut statement = conn
        .prepare("pragma table_info(session)")
        .map_err(StorageError::Sqlite)?;
    let columns = statement
        .query_map([], |row| row.get::<_, String>(1))
        .map_err(StorageError::Sqlite)?
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(StorageError::Sqlite)?;
    drop(statement);
    if !columns.iter().any(|name| name == "time_deleted") {
        conn.execute_batch("alter table session add column time_deleted integer")
            .map_err(StorageError::Sqlite)?;
    }
    if !columns.iter().any(|name| name == "last_outcome") {
        conn.execute_batch("alter table session add column last_outcome text")
            .map_err(StorageError::Sqlite)?;
    }
    Ok(())
}

fn make_0025_idempotent_sql(sql: &str) -> String {
    sql.replace("create table ", "create table if not exists ")
        .replace("create index ", "create index if not exists ")
        .replace("create trigger ", "create trigger if not exists ")
}

fn session_permanent_deletion_apply(conn: &Connection, _context: &MigrationContext) -> Result<()> {
    let sql = make_0025_idempotent_sql(CLI_MIGRATION_0025_SQL);
    conn.execute_batch(&sql).map_err(StorageError::Sqlite)
}

/// All 27 CLI session database migrations (0001–0027, including shared 0024).
pub fn session_migrations() -> Vec<SqliteMigration> {
    let migration = |id, app_version, sql: &'static str, tables: &'static [&'static str]| {
        SqliteMigration::new(id, app_version, sql, tables)
    };
    vec![
        migration(
            "0001_base_session_store",
            "0.2.0",
            CLI_MIGRATION_0001_SQL,
            T0001,
        ),
        migration("0002_local_setting", "0.2.0", CLI_MIGRATION_0002_SQL, T0002),
        migration(
            "0003_backfill_permission_local_setting",
            "0.2.0",
            CLI_MIGRATION_0003_SQL,
            T0003,
        ),
        migration(
            "0004_session_target",
            "0.7.0",
            CLI_MIGRATION_0004_SQL,
            T0004,
        ),
        migration(
            "0005_session_target_accounting",
            "0.7.0",
            CLI_MIGRATION_0005_SQL,
            T0005,
        ),
        migration(
            "0006_input_history_attachments",
            "0.11.0",
            CLI_MIGRATION_0006_SQL,
            T0006,
        ),
        migration(
            "0007_workflow_script_runtime",
            "0.13.0",
            CLI_MIGRATION_0007_SQL,
            T0007,
        ),
        migration(
            "0008_workflow_definition_scope",
            "0.13.0",
            CLI_MIGRATION_0008_SQL,
            T0008,
        ),
        migration(
            "0009_session_title_metadata",
            "0.14.0",
            CLI_MIGRATION_0009_SQL,
            T0009,
        ),
        migration(
            "0010_usage_observability",
            "0.15.0",
            CLI_MIGRATION_0010_SQL,
            T0010,
        ),
        migration(
            "0011_session_target_summary_title",
            "0.15.0",
            CLI_MIGRATION_0011_SQL,
            T0011,
        ),
        migration(
            "0012_session_trace_id",
            "0.15.0",
            CLI_MIGRATION_0012_SQL,
            T0012,
        ),
        migration(
            "0013_session_target_active_run_accounting",
            "0.15.0",
            CLI_MIGRATION_0013_SQL,
            T0013,
        ),
        migration(
            "0014_message_part_sequence",
            "0.15.0",
            CLI_MIGRATION_0014_SQL,
            T0014,
        ),
        migration(
            "0015_message_part_sequence_backfill_and_guard",
            "0.15.2",
            CLI_MIGRATION_0015_SQL,
            T0015,
        ),
        migration(
            "0016_session_input_ledger",
            "0.15.2",
            CLI_MIGRATION_0016_SQL,
            T0016,
        ),
        migration(
            "0017_session_input_start_now_delivery",
            "0.15.2",
            CLI_MIGRATION_0017_SQL,
            T0017,
        ),
        migration(
            "0018_session_input_failed_status",
            "0.15.2",
            CLI_MIGRATION_0018_SQL,
            T0018,
        ),
        migration("0019_dwf_journal", "0.16.5", CLI_MIGRATION_0019_SQL, T0019),
        migration(
            "0020_provider_model_selection",
            "0.16.5",
            CLI_MIGRATION_0020_SQL,
            T0020,
        ),
        migration(
            "0021_official_glm_selection",
            "0.16.5",
            CLI_MIGRATION_0021_SQL,
            T0021,
        ),
        migration(
            "0022_backfilled_session_reasoning",
            "0.16.5",
            CLI_MIGRATION_0022_SQL,
            T0022,
        ),
        SqliteMigration::new(
            "0023_session_soft_delete_outcome",
            "0.16.9",
            CLI_MIGRATION_0023_SQL,
            T0023,
        )
        .with_previous_ids(&["0020_session_soft_delete_outcome"])
        .with_apply(session_soft_delete_outcome_apply),
        migration(
            "0024_session_database_identity",
            "0.16.9",
            CLI_MIGRATION_0024_SQL,
            T0024,
        ),
        SqliteMigration::new(
            "0025_session_permanent_deletion",
            "0.17.1",
            CLI_MIGRATION_0025_SQL,
            T0025,
        )
        .with_apply(session_permanent_deletion_apply),
        migration(
            "0026_dwf_run_parent_session_index",
            "0.17.3",
            CLI_MIGRATION_0026_SQL,
            T0026,
        ),
        migration(
            "0027_session_owner_project_path",
            "0.17.3",
            CLI_MIGRATION_0027_SQL,
            T0027,
        ),
    ]
}

#[derive(Debug, Clone, Default)]
pub struct SessionDatabaseOptions {
    /// When `None`, backups go to `backup_dir_for_cli_database(path)`.
    pub backup_directories: Option<Vec<PathBuf>>,
    /// Startup lock wait is fixed at 25ms; after migration this becomes the runtime timeout (default 5000ms).
    pub busy_timeout_ms: Option<u64>,
    pub now_ms: Option<u64>,
}

impl SessionDatabaseOptions {
    pub fn new() -> Self {
        Self::default()
    }
}

#[derive(Debug)]
pub struct SessionDatabase {
    connection: Connection,
    path: PathBuf,
    is_memory: bool,
}

#[derive(Debug)]
pub struct SessionOpenResult {
    pub database: SessionDatabase,
    pub migration: MigrationResult,
}

fn startup_error(
    path: &Path,
    kind: DatabaseStartupErrorCode,
    message: impl Into<String>,
) -> StorageError {
    StorageError::MigrationFailed {
        db_path: path.to_path_buf(),
        kind,
        migration_id: None,
        message: message.into(),
    }
}

fn configure_active_connection(
    conn: &Connection,
    path: &Path,
    is_memory: bool,
    busy_timeout_ms: u64,
) -> Result<()> {
    conn.busy_timeout(Duration::from_millis(busy_timeout_ms))
        .map_err(StorageError::Sqlite)?;
    conn.execute_batch("PRAGMA foreign_keys = ON")
        .map_err(|e| {
            startup_error(
                path,
                DatabaseStartupErrorCode::from_rusqlite(&e),
                e.to_string(),
            )
        })?;
    let journal_mode: String = conn
        .query_row("PRAGMA journal_mode = WAL", [], |row| row.get(0))
        .map_err(|e| {
            startup_error(
                path,
                DatabaseStartupErrorCode::from_rusqlite(&e),
                e.to_string(),
            )
        })?;
    let journal_ok = journal_mode.eq_ignore_ascii_case("wal")
        || (is_memory && journal_mode.eq_ignore_ascii_case("memory"));
    if !journal_ok {
        return Err(startup_error(
            path,
            DatabaseStartupErrorCode::SqlFailed,
            format!("Failed to enable WAL mode (got {journal_mode})"),
        ));
    }
    conn.execute_batch("PRAGMA synchronous = NORMAL")
        .map_err(|e| {
            startup_error(
                path,
                DatabaseStartupErrorCode::from_rusqlite(&e),
                e.to_string(),
            )
        })?;
    Ok(())
}

fn open_impl(
    path: &Path,
    is_memory: bool,
    options: &SessionDatabaseOptions,
) -> Result<SessionOpenResult> {
    if !is_memory {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent).map_err(|e| {
                    let kind = DatabaseStartupErrorCode::from_io(&e);
                    startup_error(
                        path,
                        kind,
                        format!("Failed to create database directory: {e}"),
                    )
                })?;
            }
        }
    }
    let conn = if is_memory {
        Connection::open_in_memory()
    } else {
        Connection::open_with_flags(
            path,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE
                | rusqlite::OpenFlags::SQLITE_OPEN_CREATE
                | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
    }
    .map_err(|e| {
        startup_error(
            path,
            DatabaseStartupErrorCode::from_rusqlite(&e),
            e.to_string(),
        )
    })?;

    configure_active_connection(&conn, path, is_memory, 25)?;

    conn.execute_batch("BEGIN IMMEDIATE").map_err(|e| {
        startup_error(
            path,
            DatabaseStartupErrorCode::from_rusqlite(&e),
            e.to_string(),
        )
    })?;

    let backup_directories = match &options.backup_directories {
        Some(dirs) => dirs.clone(),
        None if is_memory => Vec::new(),
        None => vec![backup_dir_for_cli_database(path)],
    };
    let migrations = session_migrations();
    let migration_options = MigrationOptions {
        database: "cli".to_string(),
        journal: MigrationJournal::Schema {
            applied_at_column: "time_applied",
        },
        transaction_open: true,
        backup_directories,
        now_ms: options.now_ms,
    };
    let context = MigrationContext::default();
    let migration = run_migrations(&conn, &migrations, &migration_options, &context)?;

    let runtime_timeout = options.busy_timeout_ms.unwrap_or(5000);
    configure_active_connection(&conn, path, is_memory, runtime_timeout)?;

    Ok(SessionOpenResult {
        database: SessionDatabase {
            connection: conn,
            path: path.to_path_buf(),
            is_memory,
        },
        migration,
    })
}

impl SessionDatabase {
    /// Open (creating if needed), configure WAL/foreign keys, and migrate to the latest
    /// session schema inside a single `BEGIN IMMEDIATE` transaction.
    pub fn open(path: &Path, options: &SessionDatabaseOptions) -> Result<SessionOpenResult> {
        let is_memory = path.as_os_str() == ":memory:";
        if is_memory {
            return open_impl(path, true, options);
        }
        open_impl(path, false, options)
    }

    pub fn open_default(path: &Path) -> Result<SessionOpenResult> {
        Self::open(path, &SessionDatabaseOptions::default())
    }

    pub fn open_in_memory(options: &SessionDatabaseOptions) -> Result<SessionOpenResult> {
        open_impl(Path::new(":memory:"), true, options)
    }

    pub fn connection(&self) -> &Connection {
        &self.connection
    }

    pub fn connection_mut(&mut self) -> &mut Connection {
        &mut self.connection
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn is_in_memory(&self) -> bool {
        self.is_memory
    }

    pub fn close(self) -> Result<()> {
        self.connection
            .close()
            .map_err(|(_, error)| StorageError::Sqlite(error))
    }

    pub fn applied_migration_ids(&self) -> Result<Vec<String>> {
        let mut statement = self
            .connection
            .prepare("select id from schema_migration order by rowid asc")
            .map_err(StorageError::Sqlite)?;
        let rows = statement
            .query_map([], |row| row.get::<_, String>(0))
            .map_err(StorageError::Sqlite)?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(StorageError::Sqlite)?;
        Ok(rows)
    }
}

/// Inspect whether the CLI session database needs initialization or an upgrade.
pub fn inspect_session_migration_kind(conn: &Connection) -> Result<MigrationKind> {
    inspect_migration_kind(
        conn,
        &session_migrations(),
        MigrationJournal::Schema {
            applied_at_column: "time_applied",
        },
    )
}

/// Convenience helper for callers that only need the SQLite text of the 0025 migration.
pub fn session_permanent_deletion_sql() -> Cow<'static, str> {
    Cow::Borrowed(CLI_MIGRATION_0025_SQL)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_migrations_cover_0001_to_0027_with_shared_0024() {
        let migrations = session_migrations();
        assert_eq!(migrations.len(), SESSION_MIGRATION_COUNT);
        let ids = migrations.iter().map(|m| m.id).collect::<Vec<_>>();
        assert_eq!(ids.first().copied(), Some("0001_base_session_store"));
        assert_eq!(ids.last().copied(), Some("0027_session_owner_project_path"));
        assert!(ids.contains(&"0024_session_database_identity"));
        let m23 = migrations
            .iter()
            .find(|m| m.id == "0023_session_soft_delete_outcome")
            .unwrap();
        assert_eq!(m23.previous_ids, &["0020_session_soft_delete_outcome"]);
    }

    #[test]
    fn new_connection_migrates_and_is_idempotent() {
        let result = SessionDatabase::open_in_memory(&SessionDatabaseOptions::new()).unwrap();
        assert_eq!(result.migration.applied.len(), SESSION_MIGRATION_COUNT);
        let ids = result.database.applied_migration_ids().unwrap();
        assert_eq!(ids.len(), SESSION_MIGRATION_COUNT);
        assert_eq!(
            inspect_session_migration_kind(result.database.connection()).unwrap(),
            MigrationKind::None
        );
        let table_count: i64 = result
            .database
            .connection()
            .query_row(
                "select count(*) from sqlite_master where type='table' and name not like 'sqlite_%'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert!(table_count > 20, "expected many tables, got {table_count}");
    }

    #[test]
    fn make_0025_idempotent_rewrites_ddl() {
        let rewritten = make_0025_idempotent_sql(CLI_MIGRATION_0025_SQL);
        assert!(!rewritten.contains("create table session_purge"));
        assert!(rewritten.contains("create table if not exists session_purge"));
        assert!(rewritten.contains("create index if not exists"));
        assert!(rewritten.contains("create trigger if not exists"));
    }
}
