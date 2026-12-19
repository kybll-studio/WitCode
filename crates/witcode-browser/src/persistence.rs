//! Tab shell persistence: [`TabStore`] abstraction with an in-memory implementation and a SQLite
//! implementation backed by `witcode-storage`'s `SessionDatabase` (`rusqlite`, WAL, busy timeout).
//! The storage handle/path is always injected by the caller; nothing in this module chooses a
//! profile or data directory.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};
use thiserror::Error;
use witcode_storage::sqlite::session_db::SessionDatabase;

use crate::tabs::{RestoredTabShell, TabId};

/// A persisted logical tab shell. Beyond the contract payload (`RestoredTabShell`), persistence
/// records the owning window label so restore can scope rows to the requesting window.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PersistedTab {
    #[serde(flatten)]
    pub shell: RestoredTabShell,
    pub window_label: String,
}

impl PersistedTab {
    pub fn new(window_label: impl Into<String>, shell: RestoredTabShell) -> Self {
        Self {
            shell,
            window_label: window_label.into(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Error)]
pub enum TabStoreError {
    #[error("tab store database error: {0}")]
    Database(String),
    #[error("tab store lock is poisoned")]
    LockPoisoned,
    #[error("invalid tab store payload: {0}")]
    InvalidPayload(String),
}

/// Storage seam for persisted tab shells (injected into [`crate::host::BrowserHost`]).
pub trait TabStore: Send + Sync {
    fn list(&self) -> Result<Vec<PersistedTab>, TabStoreError>;
    fn get(&self, tab_id: &TabId) -> Result<Option<PersistedTab>, TabStoreError>;
    fn save(&self, tab: &PersistedTab) -> Result<(), TabStoreError>;
    /// Deletes one row; returns whether a row was removed.
    fn delete(&self, tab_id: &TabId) -> Result<bool, TabStoreError>;
    /// Deletes every row; returns how many rows were removed.
    fn clear(&self) -> Result<usize, TabStoreError>;

    fn save_all(&self, tabs: &[PersistedTab]) -> Result<(), TabStoreError> {
        for tab in tabs {
            self.save(tab)?;
        }
        Ok(())
    }

    fn delete_many(&self, tab_ids: &[TabId]) -> Result<usize, TabStoreError> {
        let mut removed = 0;
        for tab_id in tab_ids {
            if self.delete(tab_id)? {
                removed += 1;
            }
        }
        Ok(removed)
    }
}

/// In-memory store for tests and non-persistent profiles.
#[derive(Debug, Default)]
pub struct MemoryTabStore {
    rows: Mutex<BTreeMap<TabId, PersistedTab>>,
}

impl MemoryTabStore {
    pub fn new() -> Self {
        Self::default()
    }
}

impl TabStore for MemoryTabStore {
    fn list(&self) -> Result<Vec<PersistedTab>, TabStoreError> {
        let rows = self.rows.lock().map_err(|_| TabStoreError::LockPoisoned)?;
        Ok(rows.values().cloned().collect())
    }

    fn get(&self, tab_id: &TabId) -> Result<Option<PersistedTab>, TabStoreError> {
        let rows = self.rows.lock().map_err(|_| TabStoreError::LockPoisoned)?;
        Ok(rows.get(tab_id).cloned())
    }

    fn save(&self, tab: &PersistedTab) -> Result<(), TabStoreError> {
        let mut rows = self.rows.lock().map_err(|_| TabStoreError::LockPoisoned)?;
        rows.insert(tab.shell.tab_id.clone(), tab.clone());
        Ok(())
    }

    fn delete(&self, tab_id: &TabId) -> Result<bool, TabStoreError> {
        let mut rows = self.rows.lock().map_err(|_| TabStoreError::LockPoisoned)?;
        Ok(rows.remove(tab_id).is_some())
    }

    fn clear(&self) -> Result<usize, TabStoreError> {
        let mut rows = self.rows.lock().map_err(|_| TabStoreError::LockPoisoned)?;
        let count = rows.len();
        rows.clear();
        Ok(count)
    }
}

const SCHEMA_SQL: &str = "\
CREATE TABLE IF NOT EXISTS browser_tab_shell (
    tab_id TEXT PRIMARY KEY NOT NULL,
    window_label TEXT NOT NULL,
    workspace_key TEXT NOT NULL,
    payload_json TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_browser_tab_shell_owner
    ON browser_tab_shell(window_label, workspace_key);
";

/// SQLite-backed tab store using `witcode-storage`'s [`SessionDatabase`] connection (same database
/// file, WAL mode and busy-timeout configuration as the session database).
pub struct SqliteTabStore {
    db: Mutex<SessionDatabase>,
}

impl std::fmt::Debug for SqliteTabStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SqliteTabStore").finish_non_exhaustive()
    }
}

impl SqliteTabStore {
    /// Opens (creating/migrating if needed) the session database at `path` and ensures the
    /// `browser_tab_shell` table exists.
    pub fn open(path: impl AsRef<Path>) -> Result<Self, TabStoreError> {
        let opened = SessionDatabase::open_default(path.as_ref())
            .map_err(|err| TabStoreError::Database(err.to_string()))?;
        Self::from_database(opened.database)
    }

    /// Creates a SQLite-backed store on a private in-memory session database.
    pub fn in_memory() -> Result<Self, TabStoreError> {
        let opened = SessionDatabase::open_in_memory(&Default::default())
            .map_err(|err| TabStoreError::Database(err.to_string()))?;
        Self::from_database(opened.database)
    }

    /// Wraps an already-open [`SessionDatabase`] connection.
    pub fn from_database(database: SessionDatabase) -> Result<Self, TabStoreError> {
        let store = Self {
            db: Mutex::new(database),
        };
        store.ensure_schema()?;
        Ok(store)
    }

    fn ensure_schema(&self) -> Result<(), TabStoreError> {
        let db = self.db.lock().map_err(|_| TabStoreError::LockPoisoned)?;
        db.connection()
            .execute_batch(SCHEMA_SQL)
            .map_err(|err| TabStoreError::Database(err.to_string()))
    }

    fn decode(payload_json: &str) -> Result<PersistedTab, TabStoreError> {
        serde_json::from_str(payload_json)
            .map_err(|err| TabStoreError::InvalidPayload(err.to_string()))
    }
}

impl TabStore for SqliteTabStore {
    fn list(&self) -> Result<Vec<PersistedTab>, TabStoreError> {
        let db = self.db.lock().map_err(|_| TabStoreError::LockPoisoned)?;
        let conn = db.connection();
        let mut stmt = conn
            .prepare("SELECT payload_json FROM browser_tab_shell ORDER BY tab_id ASC")
            .map_err(|err| TabStoreError::Database(err.to_string()))?;
        let rows = stmt
            .query_map([], |row| row.get::<_, String>(0))
            .map_err(|err| TabStoreError::Database(err.to_string()))?;
        let mut out = Vec::new();
        for row in rows {
            let payload = row.map_err(|err| TabStoreError::Database(err.to_string()))?;
            out.push(Self::decode(&payload)?);
        }
        Ok(out)
    }

    fn get(&self, tab_id: &TabId) -> Result<Option<PersistedTab>, TabStoreError> {
        let db = self.db.lock().map_err(|_| TabStoreError::LockPoisoned)?;
        let conn = db.connection();
        let mut stmt = conn
            .prepare("SELECT payload_json FROM browser_tab_shell WHERE tab_id = ?1")
            .map_err(|err| TabStoreError::Database(err.to_string()))?;
        let mut rows = stmt
            .query([tab_id.as_str()])
            .map_err(|err| TabStoreError::Database(err.to_string()))?;
        let row = rows
            .next()
            .map_err(|err| TabStoreError::Database(err.to_string()))?;
        match row {
            Some(row) => {
                let payload: String = row
                    .get(0)
                    .map_err(|err| TabStoreError::Database(err.to_string()))?;
                Ok(Some(Self::decode(&payload)?))
            }
            None => Ok(None),
        }
    }

    fn save(&self, tab: &PersistedTab) -> Result<(), TabStoreError> {
        let payload = serde_json::to_string(tab)
            .map_err(|err| TabStoreError::InvalidPayload(err.to_string()))?;
        let db = self.db.lock().map_err(|_| TabStoreError::LockPoisoned)?;
        db.connection()
            .execute(
                "INSERT INTO browser_tab_shell (tab_id, window_label, workspace_key, payload_json) \
                 VALUES (?1, ?2, ?3, ?4) \
                 ON CONFLICT(tab_id) DO UPDATE SET \
                    window_label = excluded.window_label, \
                    workspace_key = excluded.workspace_key, \
                    payload_json = excluded.payload_json",
                (
                    tab.shell.tab_id.as_str(),
                    tab.window_label.as_str(),
                    tab.shell.workspace_key.as_str(),
                    payload.as_str(),
                ),
            )
            .map_err(|err| TabStoreError::Database(err.to_string()))?;
        Ok(())
    }

    fn delete(&self, tab_id: &TabId) -> Result<bool, TabStoreError> {
        let db = self.db.lock().map_err(|_| TabStoreError::LockPoisoned)?;
        let affected = db
            .connection()
            .execute(
                "DELETE FROM browser_tab_shell WHERE tab_id = ?1",
                [tab_id.as_str()],
            )
            .map_err(|err| TabStoreError::Database(err.to_string()))?;
        Ok(affected > 0)
    }

    fn clear(&self) -> Result<usize, TabStoreError> {
        let db = self.db.lock().map_err(|_| TabStoreError::LockPoisoned)?;
        let affected = db
            .connection()
            .execute("DELETE FROM browser_tab_shell", ())
            .map_err(|err| TabStoreError::Database(err.to_string()))?;
        Ok(affected)
    }
}

/// Shared handle helper for callers wiring a store into the host.
pub type SharedTabStore = Arc<dyn TabStore>;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tabs::{TabId, TabOrigin};

    fn shell(id: &str, workspace: &str) -> RestoredTabShell {
        RestoredTabShell {
            tab_id: TabId::new(id).unwrap(),
            workspace_key: workspace.to_owned(),
            remote_session_id: None,
            session_id: "session-1".to_owned(),
            browser_id: "iab:1".to_owned(),
            browser_generation: 1,
            origin: TabOrigin::Agent,
            restore_url: Some("https://example.com/page".to_owned()),
            title: Some("Example".to_owned()),
            favicon_url: None,
            opened_at: 100,
            last_selected_at: Some(200),
        }
    }

    fn sample(id: &str, workspace: &str) -> PersistedTab {
        PersistedTab::new("main", shell(id, workspace))
    }

    #[test]
    fn persisted_tab_serde_uses_contract_field_names() {
        let tab = sample("tab-1", "ws-a");
        let json = serde_json::to_value(&tab).unwrap();
        assert_eq!(json["tabId"], "tab-1");
        assert_eq!(json["windowLabel"], "main");
        assert_eq!(json["workspaceKey"], "ws-a");
        assert_eq!(json["browserId"], "iab:1");
        assert_eq!(json["origin"], "agent");
        let back: PersistedTab = serde_json::from_value(json).unwrap();
        assert_eq!(back, tab);
    }

    #[test]
    fn memory_store_crud() {
        let store = MemoryTabStore::new();
        assert!(store.list().unwrap().is_empty());
        let a = sample("tab-a", "ws");
        let b = sample("tab-b", "ws");
        store.save(&a).unwrap();
        store.save(&b).unwrap();
        store.save(&a).unwrap();
        assert_eq!(store.list().unwrap(), vec![a.clone(), b.clone()]);
        assert_eq!(store.get(&a.shell.tab_id).unwrap(), Some(a.clone()));
        assert!(store.delete(&a.shell.tab_id).unwrap());
        assert!(!store.delete(&a.shell.tab_id).unwrap());
        assert_eq!(
            store
                .delete_many(std::slice::from_ref(&b.shell.tab_id))
                .unwrap(),
            1
        );
        assert_eq!(store.clear().unwrap(), 0);

        store.save_all(&[a.clone(), b.clone()]).unwrap();
        assert_eq!(store.clear().unwrap(), 2);
        assert!(store.list().unwrap().is_empty());
    }

    #[test]
    fn sqlite_store_crud_and_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("tabs.sqlite3");
        let a = sample("tab-a", "ws-a");
        let b = sample("tab-b", "ws-b");
        {
            let store = SqliteTabStore::open(&path).unwrap();
            assert!(store.list().unwrap().is_empty());
            assert_eq!(store.get(&a.shell.tab_id).unwrap(), None);
            store.save(&a).unwrap();
            store.save(&b).unwrap();
            // Upsert replaces existing row.
            let mut updated = a.clone();
            updated.shell.title = Some("Updated".to_owned());
            store.save(&updated).unwrap();
            let listed = store.list().unwrap();
            assert_eq!(listed.len(), 2);
            assert_eq!(store.get(&a.shell.tab_id).unwrap(), Some(updated.clone()));
            assert!(store.delete(&b.shell.tab_id).unwrap());
            assert!(!store.delete(&b.shell.tab_id).unwrap());
            assert_eq!(store.clear().unwrap(), 1);
            assert!(store.list().unwrap().is_empty());
            store.save(&a).unwrap();
        }
        // Reopen the same file: row persists.
        let reopened = SqliteTabStore::open(&path).unwrap();
        assert_eq!(reopened.list().unwrap(), vec![a.clone()]);
        assert_eq!(reopened.get(&a.shell.tab_id).unwrap(), Some(a.clone()));
        assert_eq!(reopened.clear().unwrap(), 1);
    }

    #[test]
    fn sqlite_in_memory_store_works() {
        let store = SqliteTabStore::in_memory().unwrap();
        let a = sample("tab-a", "ws");
        store.save(&a).unwrap();
        assert_eq!(store.get(&a.shell.tab_id).unwrap(), Some(a.clone()));
        store.save_all(&[sample("tab-b", "ws")]).unwrap();
        assert_eq!(store.list().unwrap().len(), 2);
        assert_eq!(
            store
                .delete_many(std::slice::from_ref(&a.shell.tab_id))
                .unwrap(),
            1
        );
        assert_eq!(store.clear().unwrap(), 1);
    }

    #[test]
    fn sqlite_invalid_payload_surfaces_error() {
        let store = SqliteTabStore::in_memory().unwrap();
        {
            let db = store.db.lock().unwrap();
            db.connection()
                .execute(
                    "INSERT INTO browser_tab_shell (tab_id, window_label, workspace_key, payload_json) \
                     VALUES ('bad', 'main', 'ws', '{broken')",
                    (),
                )
                .unwrap();
        }
        assert!(matches!(
            store.list(),
            Err(TabStoreError::InvalidPayload(_))
        ));
        assert!(matches!(
            store.get(&TabId::new("bad").unwrap()),
            Err(TabStoreError::InvalidPayload(_))
        ));
    }
}
