//! Adapter from `witcode-agent`'s `ContextStore` trait to the real SQLite
//! database initialized by `witcode-storage`.
//!
//! `witcode-storage` exposes the session database schema/migrations and a raw
//! `rusqlite::Connection`, but no high-level message repository. This adapter
//! uses the real `session` and `message` tables with real SQL: each agent
//! message is stored as JSON in `message.data` and ordered by the
//! `message.sequence` column added by migration 0014. The database path is
//! resolved through `WitcodePaths::session_db_path()`, matching the path used by
//! `witcode-session` so both services share one SQLite session store.

use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use rusqlite::{params, Connection};
use witcode_agent::error::{CoreError, CoreResult};
use witcode_agent::runtime::ContextStore;
use witcode_agent::types::{create_message_id, ModelInputMessage};
use witcode_agent::BoxFuture;
use witcode_storage::error::StorageError;
use witcode_storage::paths::WitcodePaths;
use witcode_storage::sqlite::session_db::{SessionDatabase, SessionDatabaseOptions};

/// SQLite-backed `ContextStore` using the real `witcode-storage` session database.
pub struct SqliteContextStore {
    path: PathBuf,
    directory: String,
    db: Mutex<SessionDatabase>,
    applied_migrations: Vec<String>,
}

impl SqliteContextStore {
    /// Opens (and migrates) the active session database under `paths`.
    pub fn open_with_paths(paths: &WitcodePaths) -> Result<Self, StorageError> {
        Self::open_at(&paths.session_db_path())
    }

    /// Opens (and migrates) the session database at `path`.
    pub fn open_at(path: &Path) -> Result<Self, StorageError> {
        let options = SessionDatabaseOptions {
            backup_directories: Some(Vec::new()),
            busy_timeout_ms: Some(5_000),
            now_ms: None,
        };
        let opened = SessionDatabase::open(path, &options)?;
        let applied_migrations = opened.database.applied_migration_ids()?;
        let directory = path
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .to_string_lossy()
            .to_string();
        Ok(Self {
            path: path.to_path_buf(),
            directory,
            db: Mutex::new(opened.database),
            applied_migrations,
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn applied_migrations(&self) -> &[String] {
        &self.applied_migrations
    }

    /// Ensures a `session` row exists for `session_id`, bound to the workspace
    /// directory, and refreshes its `time_updated`.
    pub fn register_session(&self, session_id: &str, workspace_directory: &str) -> CoreResult<()> {
        let now = now_ms();
        let db = self
            .db
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        db.connection()
            .execute(
                "INSERT OR IGNORE INTO session \
                 (id, project_id, slug, directory, title, version, time_created, time_updated) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                params![
                    session_id,
                    "witcode-host",
                    session_id,
                    workspace_directory,
                    "New session",
                    env!("CARGO_PKG_VERSION"),
                    now,
                    now
                ],
            )
            .map_err(|error| {
                CoreError::storage(format!("sqlite ensure session failed: {error}"))
            })?;
        db.connection()
            .execute(
                "UPDATE session SET time_updated = ?2 WHERE id = ?1",
                params![session_id, now],
            )
            .map_err(|error| CoreError::storage(format!("sqlite touch session failed: {error}")))?;
        Ok(())
    }

    /// Number of persisted message rows for a session.
    pub fn message_count(&self, session_id: &str) -> CoreResult<usize> {
        let db = self
            .db
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let count: i64 = db
            .connection()
            .query_row(
                "SELECT COUNT(*) FROM message WHERE session_id = ?1",
                params![session_id],
                |row| row.get(0),
            )
            .map_err(|error| CoreError::storage(format!("sqlite message_count failed: {error}")))?;
        Ok(count as usize)
    }

    /// Persisted `message.sequence` values for a session in ascending order.
    pub fn sequence_values(&self, session_id: &str) -> CoreResult<Vec<Option<i64>>> {
        let db = self
            .db
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut statement = db
            .connection()
            .prepare("SELECT sequence FROM message WHERE session_id = ?1 ORDER BY rowid ASC")
            .map_err(|error| CoreError::storage(format!("sqlite prepare failed: {error}")))?;
        let rows = statement
            .query_map(params![session_id], |row| row.get::<_, Option<i64>>(0))
            .map_err(|error| CoreError::storage(format!("sqlite query failed: {error}")))?;
        let mut values = Vec::new();
        for row in rows {
            values.push(
                row.map_err(|error| CoreError::storage(format!("sqlite row failed: {error}")))?,
            );
        }
        Ok(values)
    }

    fn load_sync(&self, session_id: &str) -> CoreResult<Vec<ModelInputMessage>> {
        let db = self
            .db
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut statement = db
            .connection()
            .prepare(
                "SELECT data FROM message WHERE session_id = ?1 \
                 ORDER BY COALESCE(sequence, 9223372036854775807) ASC, time_created ASC, id ASC",
            )
            .map_err(|error| CoreError::storage(format!("sqlite prepare failed: {error}")))?;
        let rows = statement
            .query_map(params![session_id], |row| row.get::<_, String>(0))
            .map_err(|error| CoreError::storage(format!("sqlite query failed: {error}")))?;
        let mut messages = Vec::new();
        for row in rows {
            let data =
                row.map_err(|error| CoreError::storage(format!("sqlite row failed: {error}")))?;
            let message: ModelInputMessage = serde_json::from_str(&data).map_err(|error| {
                CoreError::storage(format!("decode stored message JSON failed: {error}"))
            })?;
            messages.push(message);
        }
        Ok(messages)
    }

    fn append_sync(&self, session_id: &str, message: ModelInputMessage) -> CoreResult<()> {
        let data = serde_json::to_string(&message)
            .map_err(|error| CoreError::storage(format!("encode message JSON failed: {error}")))?;
        let now = now_ms();
        let mut db = self
            .db
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let transaction = db
            .connection_mut()
            .transaction()
            .map_err(|error| CoreError::storage(format!("sqlite begin failed: {error}")))?;
        ensure_session_row(&transaction, session_id, &self.directory, now)?;
        let next_sequence: i64 = transaction
            .query_row(
                "SELECT COALESCE(MAX(sequence), -1) + 1 FROM message WHERE session_id = ?1",
                params![session_id],
                |row| row.get(0),
            )
            .map_err(|error| {
                CoreError::storage(format!("sqlite sequence query failed: {error}"))
            })?;
        transaction
            .execute(
                "INSERT INTO message (id, session_id, time_created, time_updated, data, sequence) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![
                    create_message_id(),
                    session_id,
                    now,
                    now,
                    data,
                    next_sequence
                ],
            )
            .map_err(|error| {
                CoreError::storage(format!("sqlite insert message failed: {error}"))
            })?;
        transaction
            .commit()
            .map_err(|error| CoreError::storage(format!("sqlite commit failed: {error}")))?;
        Ok(())
    }

    fn replace_sync(&self, session_id: &str, messages: Vec<ModelInputMessage>) -> CoreResult<()> {
        let mut encoded = Vec::with_capacity(messages.len());
        for message in &messages {
            encoded.push(serde_json::to_string(message).map_err(|error| {
                CoreError::storage(format!("encode message JSON failed: {error}"))
            })?);
        }
        let now = now_ms();
        let mut db = self
            .db
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let transaction = db
            .connection_mut()
            .transaction()
            .map_err(|error| CoreError::storage(format!("sqlite begin failed: {error}")))?;
        ensure_session_row(&transaction, session_id, &self.directory, now)?;
        transaction
            .execute(
                "DELETE FROM message WHERE session_id = ?1",
                params![session_id],
            )
            .map_err(|error| {
                CoreError::storage(format!("sqlite delete messages failed: {error}"))
            })?;
        for (index, data) in encoded.iter().enumerate() {
            transaction
                .execute(
                    "INSERT INTO message (id, session_id, time_created, time_updated, data, sequence) \
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                    params![
                        create_message_id(),
                        session_id,
                        now,
                        now,
                        data,
                        index as i64
                    ],
                )
                .map_err(|error| {
                    CoreError::storage(format!("sqlite insert message failed: {error}"))
                })?;
        }
        transaction
            .commit()
            .map_err(|error| CoreError::storage(format!("sqlite commit failed: {error}")))?;
        Ok(())
    }
}

impl ContextStore for SqliteContextStore {
    fn load_messages<'a>(
        &'a self,
        session_id: &'a str,
    ) -> BoxFuture<'a, CoreResult<Vec<ModelInputMessage>>> {
        Box::pin(async move { self.load_sync(session_id) })
    }

    fn append_message<'a>(
        &'a self,
        session_id: &'a str,
        message: ModelInputMessage,
    ) -> BoxFuture<'a, CoreResult<()>> {
        Box::pin(async move { self.append_sync(session_id, message) })
    }

    fn replace_messages<'a>(
        &'a self,
        session_id: &'a str,
        messages: Vec<ModelInputMessage>,
    ) -> BoxFuture<'a, CoreResult<()>> {
        Box::pin(async move { self.replace_sync(session_id, messages) })
    }
}

fn ensure_session_row(
    connection: &Connection,
    session_id: &str,
    directory: &str,
    now_ms: i64,
) -> CoreResult<()> {
    connection
        .execute(
            "INSERT OR IGNORE INTO session \
             (id, project_id, slug, directory, title, version, time_created, time_updated) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                session_id,
                "witcode-host",
                session_id,
                directory,
                "New session",
                env!("CARGO_PKG_VERSION"),
                now_ms,
                now_ms
            ],
        )
        .map_err(|error| CoreError::storage(format!("sqlite ensure session failed: {error}")))?;
    Ok(())
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as i64)
        .unwrap_or(0)
}
