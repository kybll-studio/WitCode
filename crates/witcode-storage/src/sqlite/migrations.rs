use std::borrow::Cow;
use std::path::PathBuf;

use rusqlite::Connection;
use sha2::{Digest, Sha256};

use super::backup::create_migration_backup;
use super::context::MigrationContext;
use crate::error::{DatabaseStartupErrorCode, Result, StorageError};

pub type MigrationApplyFn = fn(&Connection, &MigrationContext) -> Result<()>;

#[derive(Debug, Clone)]
pub struct SqliteMigration {
    pub id: &'static str,
    pub previous_ids: &'static [&'static str],
    pub app_version: &'static str,
    pub sql: Cow<'static, str>,
    pub touched_tables: &'static [&'static str],
    pub apply: Option<MigrationApplyFn>,
}

impl SqliteMigration {
    pub fn new(
        id: &'static str,
        app_version: &'static str,
        sql: impl Into<Cow<'static, str>>,
        touched_tables: &'static [&'static str],
    ) -> Self {
        Self {
            id,
            previous_ids: &[],
            app_version,
            sql: sql.into(),
            touched_tables,
            apply: None,
        }
    }

    pub fn with_previous_ids(mut self, previous_ids: &'static [&'static str]) -> Self {
        self.previous_ids = previous_ids;
        self
    }

    pub fn with_apply(mut self, apply: MigrationApplyFn) -> Self {
        self.apply = Some(apply);
        self
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MigrationJournal {
    /// Four-column journal (`id`, `checksum`, `app_version`, `<applied_at>`).
    Schema { applied_at_column: &'static str },
    /// Three-column task journal (`id`, `checksum`, `time_applied`).
    TasksSchema,
}

#[derive(Debug, Clone)]
pub struct MigrationOptions {
    pub database: String,
    pub journal: MigrationJournal,
    pub transaction_open: bool,
    pub backup_directories: Vec<PathBuf>,
    pub now_ms: Option<u64>,
}

impl MigrationOptions {
    pub fn new(database: impl Into<String>, journal: MigrationJournal) -> Self {
        Self {
            database: database.into(),
            journal,
            transaction_open: false,
            backup_directories: Vec::new(),
            now_ms: None,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MigrationResult {
    pub applied: Vec<String>,
    pub backup_path: Option<PathBuf>,
    pub backup_skipped: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MigrationKind {
    None,
    Initialize,
    Upgrade,
}

impl MigrationKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Initialize => "initialize",
            Self::Upgrade => "upgrade",
        }
    }
}

fn validate_identifier(value: &str) -> Result<String> {
    let mut chars = value.chars();
    let valid = match chars.next() {
        Some(first) if first.is_ascii_alphabetic() || first == '_' => {
            chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
        }
        _ => false,
    };
    if !valid {
        return Err(StorageError::InvalidMigration {
            message: format!("Invalid SQL identifier: {value}"),
        });
    }
    Ok(format!("\"{value}\""))
}

/// SHA-256 hex of the trimmed SQL text (upstream `checksum()`).
pub fn migration_checksum(sql: &str) -> String {
    let digest = Sha256::digest(sql.trim().as_bytes());
    crate::hex::encode(&digest)
}

fn classify_error(error: &StorageError) -> DatabaseStartupErrorCode {
    match error {
        StorageError::Sqlite(e) => DatabaseStartupErrorCode::from_rusqlite(e),
        StorageError::Io { source, .. } => DatabaseStartupErrorCode::from_io(source),
        StorageError::CorruptStorage(_) => DatabaseStartupErrorCode::Corrupt,
        StorageError::LockTimeout { .. } => DatabaseStartupErrorCode::LockTimeout,
        StorageError::MigrationChecksumMismatch { .. } => {
            DatabaseStartupErrorCode::ChecksumMismatch
        }
        StorageError::MigrationFailed { kind, .. } => *kind,
        _ => DatabaseStartupErrorCode::SqlFailed,
    }
}

fn database_path(conn: &Connection) -> PathBuf {
    let file: Option<String> = conn
        .query_row(
            "select file from pragma_database_list where name='main'",
            [],
            |row| row.get(0),
        )
        .ok()
        .flatten();
    match file {
        Some(path) if !path.is_empty() => PathBuf::from(path),
        _ => PathBuf::from(":memory:"),
    }
}

fn rollback_if_in_transaction(conn: &Connection) {
    if !conn.is_autocommit() {
        let _ = conn.execute_batch("ROLLBACK");
    }
}

/// Execute pending migrations inside one transaction, mirroring `sqlite-migrations/runner.ts`.
///
/// With `transaction_open = false` this function executes `BEGIN IMMEDIATE`; with
/// `transaction_open = true` the caller must have opened the transaction (upstream
/// `DatabaseSync` semantics) and the runner still owns the `COMMIT` / `ROLLBACK`.
pub fn run_migrations(
    conn: &Connection,
    migrations: &[SqliteMigration],
    options: &MigrationOptions,
    context: &MigrationContext,
) -> Result<MigrationResult> {
    for migration in migrations {
        if migration.touched_tables.is_empty()
            || migration
                .touched_tables
                .iter()
                .any(|table| validate_identifier(table).is_err())
        {
            return Err(StorageError::InvalidMigration {
                message: format!("Migration {} requires valid touchedTables", migration.id),
            });
        }
    }
    if options.transaction_open == conn.is_autocommit() {
        return Err(StorageError::InvalidMigration {
            message: "Migration transaction ownership mismatch".to_string(),
        });
    }
    let db_path = database_path(conn);
    if !options.transaction_open {
        conn.execute_batch("BEGIN IMMEDIATE")
            .map_err(|e| wrap_migration_error(&db_path, None, StorageError::Sqlite(e)))?;
    }
    let now_ms = options
        .now_ms
        .unwrap_or_else(super::context::current_millis);
    let mut current_migration_id: Option<String> = None;

    let body = (|| -> Result<MigrationResult> {
        let (journal, applied_at_column, tasks_journal) = match options.journal {
            MigrationJournal::Schema { applied_at_column } => {
                ("schema_migration", applied_at_column, false)
            }
            MigrationJournal::TasksSchema => ("tasks_schema_migration", "time_applied", true),
        };
        let journal_ident = validate_identifier(journal)?;
        let applied_at_ident = validate_identifier(applied_at_column)?;
        let create_journal = if tasks_journal {
            format!(
                "create table if not exists {journal_ident} (id text primary key, checksum text not null, {applied_at_ident} integer not null)"
            )
        } else {
            format!(
                "create table if not exists {journal_ident} (id text primary key, checksum text not null, app_version text, {applied_at_ident} integer not null)"
            )
        };
        conn.execute_batch(&create_journal)
            .map_err(|e| wrap_migration_error(&db_path, None, StorageError::Sqlite(e)))?;

        let mut pending: Vec<&SqliteMigration> = Vec::new();
        for migration in migrations {
            let expected_checksum = migration_checksum(&migration.sql);
            let mut applied_ids: Vec<&'static str> = Vec::new();
            for id in std::iter::once(migration.id).chain(migration.previous_ids.iter().copied()) {
                let applied: Option<String> = conn
                    .query_row(
                        &format!("select checksum from {journal_ident} where id=?"),
                        [id],
                        |row| row.get(0),
                    )
                    .ok();
                if let Some(applied_checksum) = applied {
                    if applied_checksum != expected_checksum {
                        return Err(StorageError::MigrationChecksumMismatch {
                            migration_id: id.to_string(),
                        });
                    }
                    applied_ids.push(id);
                }
            }
            if applied_ids.is_empty() {
                pending.push(migration);
            } else if !applied_ids.contains(&migration.id) {
                let copy_sql = if tasks_journal {
                    format!(
                        "insert into {journal_ident}(id,checksum,{applied_at_ident}) select ?,checksum,{applied_at_ident} from {journal_ident} where id=?"
                    )
                } else {
                    format!(
                        "insert into {journal_ident}(id,checksum,app_version,{applied_at_ident}) select ?,checksum,app_version,{applied_at_ident} from {journal_ident} where id=?"
                    )
                };
                conn.execute(&copy_sql, rusqlite::params![migration.id, applied_ids[0]])
                    .map_err(|e| {
                        wrap_migration_error(&db_path, Some(migration.id), StorageError::Sqlite(e))
                    })?;
            }
        }

        let journal_table_name = journal;
        let backup = if pending.is_empty() {
            super::backup::BackupOutcome {
                path: None,
                skipped: false,
            }
        } else {
            create_migration_backup(
                conn,
                &pending.iter().map(|m| (*m).clone()).collect::<Vec<_>>(),
                &options.database,
                Some(journal_table_name),
                &options.backup_directories,
                now_ms,
            )
            .map_err(|e| wrap_migration_error(&db_path, None, e))?
        };

        let mut applied = Vec::with_capacity(pending.len());
        for migration in &pending {
            current_migration_id = Some(migration.id.to_string());
            let expected_checksum = migration_checksum(&migration.sql);
            if let Some(apply) = migration.apply {
                apply(conn, context)
                    .map_err(|e| wrap_migration_error(&db_path, Some(migration.id), e))?;
            } else {
                conn.execute_batch(&migration.sql).map_err(|e| {
                    wrap_migration_error(&db_path, Some(migration.id), StorageError::Sqlite(e))
                })?;
            }
            let insert_sql = if tasks_journal {
                format!(
                    "insert into {journal_ident} (id,checksum,{applied_at_ident}) values (?,?,?)"
                )
            } else {
                format!(
                    "insert into {journal_ident} (id,checksum,app_version,{applied_at_ident}) values (?,?,?,?)"
                )
            };
            if tasks_journal {
                conn.execute(
                    &insert_sql,
                    rusqlite::params![migration.id, expected_checksum, now_ms as i64],
                )
            } else {
                conn.execute(
                    &insert_sql,
                    rusqlite::params![
                        migration.id,
                        expected_checksum,
                        migration.app_version,
                        now_ms as i64
                    ],
                )
            }
            .map_err(|e| {
                wrap_migration_error(&db_path, Some(migration.id), StorageError::Sqlite(e))
            })?;
            applied.push(migration.id.to_string());
        }
        conn.execute_batch("COMMIT").map_err(|e| {
            wrap_migration_error(
                &db_path,
                current_migration_id.as_deref(),
                StorageError::Sqlite(e),
            )
        })?;
        Ok(MigrationResult {
            applied,
            backup_path: backup.path,
            backup_skipped: backup.skipped,
        })
    })();

    match body {
        Ok(result) => Ok(result),
        Err(error) => {
            rollback_if_in_transaction(conn);
            Err(error)
        }
    }
}

fn wrap_migration_error(
    db_path: &std::path::Path,
    migration_id: Option<&str>,
    error: StorageError,
) -> StorageError {
    match error {
        StorageError::MigrationChecksumMismatch { .. } => error,
        StorageError::MigrationFailed { .. } => error,
        other => {
            let kind = classify_error(&other);
            let message = other.to_string();
            StorageError::MigrationFailed {
                db_path: db_path.to_path_buf(),
                kind,
                migration_id: migration_id.map(ToOwned::to_owned),
                message,
            }
        }
    }
}

/// Verify ledger checksums for `migrations` without writing (used by inspect helpers).
pub fn ensure_applied_checksums(
    conn: &Connection,
    migrations: &[SqliteMigration],
    journal: MigrationJournal,
) -> Result<Vec<bool>> {
    let (journal_name, _) = match journal {
        MigrationJournal::Schema { applied_at_column } => ("schema_migration", applied_at_column),
        MigrationJournal::TasksSchema => ("tasks_schema_migration", "time_applied"),
    };
    let exists: bool = conn
        .query_row(
            "select 1 from sqlite_master where type='table' and name=?",
            [journal_name],
            |_| Ok(()),
        )
        .is_ok();
    let mut statuses = Vec::with_capacity(migrations.len());
    for migration in migrations {
        let expected = migration_checksum(&migration.sql);
        let mut applied = false;
        if exists {
            for id in std::iter::once(migration.id).chain(migration.previous_ids.iter().copied()) {
                let found: Option<String> = conn
                    .query_row(
                        &format!("select checksum from \"{journal_name}\" where id=?"),
                        [id],
                        |row| row.get(0),
                    )
                    .ok();
                if let Some(checksum) = found {
                    if checksum != expected {
                        return Err(StorageError::MigrationChecksumMismatch {
                            migration_id: id.to_string(),
                        });
                    }
                    applied = true;
                }
            }
        }
        statuses.push(applied);
    }
    Ok(statuses)
}

/// Inspect whether a database is empty/uninitialized, upgrading, or fully up to date.
pub fn inspect_migration_kind(
    conn: &Connection,
    migrations: &[SqliteMigration],
    journal: MigrationJournal,
) -> Result<MigrationKind> {
    let statuses = ensure_applied_checksums(conn, migrations, journal)?;
    if statuses.iter().all(|applied| *applied) {
        return Ok(MigrationKind::None);
    }
    let has_data_tables: bool = conn
        .query_row(
            "select 1 from sqlite_master where type='table' and name not in ('schema_migration','tasks_schema_migration','sqlite_sequence') limit 1",
            [],
            |_| Ok(()),
        )
        .is_ok();
    Ok(if has_data_tables {
        MigrationKind::Upgrade
    } else {
        MigrationKind::Initialize
    })
}
