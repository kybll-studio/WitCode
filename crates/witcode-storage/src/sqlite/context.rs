use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use serde_json::Value;

pub(crate) fn current_millis() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

/// Shared per-run flag recorded when `0005_projects` ran in the current transaction.
#[derive(Debug, Clone, Default)]
pub struct ProjectMigrationState {
    first_project_migration: Arc<AtomicBool>,
}

impl ProjectMigrationState {
    pub fn mark_first_project_migration(&self) {
        self.first_project_migration.store(true, Ordering::SeqCst);
    }

    pub fn first_project_migration(&self) -> bool {
        self.first_project_migration.load(Ordering::SeqCst)
    }
}

/// Context passed to data-migration `apply` functions.
#[derive(Debug, Clone, Default)]
pub struct MigrationContext {
    /// Trusted host id owning the tasks-index database (`None` behaves like `"local"`).
    pub host_id: Option<String>,
    /// Settings subset used by project-storage migrations.
    pub project_settings: Option<ProjectMigrationSettings>,
    /// Deterministic time override for tests.
    pub now_ms: Option<u64>,
    /// Cross-migration state for a single migration run.
    pub project_state: ProjectMigrationState,
}

impl MigrationContext {
    pub(crate) fn now_ms(&self) -> u64 {
        self.now_ms.unwrap_or_else(current_millis)
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProjectMigrationSettings {
    #[serde(default)]
    pub last_workspace_session: Vec<WorkspaceSessionEntry>,
    #[serde(default)]
    pub recent_projects: Vec<String>,
    #[serde(default)]
    pub source_servers: Vec<SourceServerEntry>,
    #[serde(default)]
    pub connection_profiles: Vec<ConnectionProfileEntry>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceSessionEntry {
    #[serde(default)]
    pub kind: Option<String>,
    #[serde(default)]
    pub workspace_path: Option<String>,
    #[serde(default)]
    pub workspace_identity: Option<String>,
    #[serde(default)]
    pub workspace_purpose: Option<String>,
    #[serde(default)]
    pub target: Option<Value>,
    #[serde(default)]
    pub last_connection_status: Option<String>,
    #[serde(default)]
    pub last_connection_error: Option<String>,
    #[serde(default)]
    pub last_opened_at: Option<i64>,
    #[serde(flatten)]
    pub extra: serde_json::Map<String, Value>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConnectionProfileEntry {
    #[serde(default)]
    pub profile_id: Option<String>,
    #[serde(default)]
    pub lifecycle_state: Option<String>,
    #[serde(default)]
    pub target: Option<Value>,
    #[serde(default)]
    pub source_server_id: Option<String>,
    #[serde(default)]
    pub last_connected_at: Option<i64>,
    #[serde(flatten)]
    pub extra: serde_json::Map<String, Value>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SourceServerEntry {
    #[serde(default)]
    pub preferred_profile_id: Option<String>,
    #[serde(flatten)]
    pub extra: serde_json::Map<String, Value>,
}

/// Minimal remote target shape used for `hostForWorkspace` / identity helpers.
pub fn remote_target_kind(target: &Value) -> Option<&str> {
    target.get("kind").and_then(Value::as_str)
}

pub fn target_str(target: &Value, key: &str) -> Option<String> {
    target
        .get(key)
        .and_then(Value::as_str)
        .map(ToOwned::to_owned)
}
