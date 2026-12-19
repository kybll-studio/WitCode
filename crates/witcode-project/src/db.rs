//! Shared tasks-index SQLite connection.
//!
//! `witcode-storage` opens/migrates the tasks index database but does not expose a
//! thread-safe handle. Because `rusqlite::Connection` is `Send` but not `Sync`, the
//! services share it behind a `std::sync::Mutex` and never hold the lock across an
//! `.await` point.

use std::path::Path;
use std::sync::Mutex;

use rusqlite::Connection;
use witcode_storage::paths::WitcodePaths;
use witcode_storage::sqlite::tasks_index::{TasksIndexDatabase, TasksIndexOptions};

use crate::error::{db_error, Error, ProjectResult};

pub struct SharedDb {
    inner: Mutex<TasksIndexDatabase>,
}

impl SharedDb {
    /// Opens (and migrates) the tasks index database at `paths.tasks_index_db_path()`.
    pub fn open(paths: &WitcodePaths) -> ProjectResult<Self> {
        Self::open_path(&paths.tasks_index_db_path())
    }

    pub fn open_path(path: &Path) -> ProjectResult<Self> {
        let database = TasksIndexDatabase::open(path, TasksIndexOptions::default())
            .map_err(|error| db_error("Unable to open tasks index database", error))?;
        Ok(Self {
            inner: Mutex::new(database),
        })
    }

    /// Opens a migrated in-memory database (useful for tests that do not touch disk).
    pub fn open_in_memory() -> ProjectResult<Self> {
        let database = TasksIndexDatabase::open_in_memory(TasksIndexOptions::default())
            .map_err(|error| db_error("Unable to open in-memory tasks index database", error))?;
        Ok(Self {
            inner: Mutex::new(database),
        })
    }

    pub fn with<T>(&self, f: impl FnOnce(&Connection) -> ProjectResult<T>) -> ProjectResult<T> {
        let guard = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        f(guard.connection())
    }
}

/// Runs `f` inside a `BEGIN IMMEDIATE` transaction and commits, rolling back on error.
pub fn write_transaction<T>(
    conn: &Connection,
    f: impl FnOnce(&Connection) -> ProjectResult<T>,
) -> ProjectResult<T> {
    conn.execute_batch("BEGIN IMMEDIATE")
        .map_err(|error| db_error("Unable to begin transaction", error))?;
    match f(conn) {
        Ok(value) => {
            if let Err(error) = conn.execute_batch("COMMIT") {
                let _ = conn.execute_batch("ROLLBACK");
                return Err(db_error("Unable to commit transaction", error));
            }
            Ok(value)
        }
        Err(error) => {
            let _ = conn.execute_batch("ROLLBACK");
            Err(error)
        }
    }
}

/// Maps a `rusqlite::Error` to the crate error type.
pub fn sql_error(error: rusqlite::Error) -> Error {
    db_error("SQLite error", error)
}
