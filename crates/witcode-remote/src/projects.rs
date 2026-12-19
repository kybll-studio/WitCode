//! `remote-projects` and `window-remote-projects` service implementation.
//!
//! Mirrors upstream `packages/services/src/remote-projects/index.ts`: CRUD over
//! the controller-local `hosts` and `remote_project_entries` SQLite tables,
//! strict transport snapshot validation, membership-aware `bindHost`
//! collapsing, CAS-guarded `refreshEntry`, and optional connector / updater /
//! connection-state projection hooks.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Value as Json};
use uuid::Uuid;
use witcode_storage::paths::WitcodePaths;
use witcode_storage::sqlite::tasks_index::{TasksIndexDatabase, TasksIndexOptions};

use crate::error::{ServiceError, ServiceResult};
use crate::identity::{
    build_remote_workspace_identity, build_server_remote_workspace_identity,
    parse_remote_workspace_identity, remote_host_id_from_workspace_identity,
};
use crate::model::{
    parse_remote_target_snapshot, ConnectionProfile, ConnectionStateProjection, ProjectRoot,
    RemoteProjectCache, RemoteProjectDirectory, RemoteProjectEntry, RemoteProjectHost,
    RemoteProjectHostUpdateInput, RemoteProjectHostUpdateOutcome, RemoteTargetSnapshot,
    ServerTarget, SourceServerUpdateTarget, LEGACY_SINGLE_ROOT_PROJECT_PREFIX,
};
use crate::transport::BoxFuture;

pub type ConnectHostFn =
    Arc<dyn Fn(RemoteProjectHost) -> BoxFuture<'static, ServiceResult<String>> + Send + Sync>;

pub type UpdateHostFn = Arc<
    dyn Fn(
            RemoteProjectHost,
            RemoteProjectHostUpdateInput,
        ) -> BoxFuture<'static, ServiceResult<RemoteProjectHostUpdateOutcome>>
        + Send
        + Sync,
>;

pub type ReadConnectionStatesFn = Arc<
    dyn Fn() -> BoxFuture<'static, ServiceResult<HashMap<String, ConnectionStateProjection>>>
        + Send
        + Sync,
>;

/// Options for [`RemoteProjectService`].
#[derive(Clone)]
pub struct RemoteProjectServiceOptions {
    pub database_path: PathBuf,
    pub controller: bool,
    pub now: Arc<dyn Fn() -> i64 + Send + Sync>,
    pub connect_host: Option<ConnectHostFn>,
    pub update_host: Option<UpdateHostFn>,
    pub read_connection_states: Option<ReadConnectionStatesFn>,
    pub after_change: Option<Arc<dyn Fn() + Send + Sync>>,
}

impl RemoteProjectServiceOptions {
    pub fn from_paths(paths: &WitcodePaths) -> Self {
        Self {
            database_path: paths.tasks_index_db_path(),
            controller: true,
            now: Arc::new(crate::settings_store::now_ms),
            connect_host: None,
            update_host: None,
            read_connection_states: None,
            after_change: None,
        }
    }

    pub fn with_database_path(mut self, path: impl Into<PathBuf>) -> Self {
        self.database_path = path.into();
        self
    }

    pub fn with_controller(mut self, controller: bool) -> Self {
        self.controller = controller;
        self
    }

    pub fn with_now(mut self, now: impl Fn() -> i64 + Send + Sync + 'static) -> Self {
        self.now = Arc::new(now);
        self
    }

    pub fn with_connect_host(mut self, connect_host: ConnectHostFn) -> Self {
        self.connect_host = Some(connect_host);
        self
    }

    pub fn with_update_host(mut self, update_host: UpdateHostFn) -> Self {
        self.update_host = Some(update_host);
        self
    }

    pub fn with_read_connection_states(
        mut self,
        read_connection_states: ReadConnectionStatesFn,
    ) -> Self {
        self.read_connection_states = Some(read_connection_states);
        self
    }

    pub fn with_after_change(mut self, after_change: impl Fn() + Send + Sync + 'static) -> Self {
        self.after_change = Some(Arc::new(after_change));
        self
    }
}

impl std::fmt::Debug for RemoteProjectServiceOptions {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("RemoteProjectServiceOptions")
            .field("database_path", &self.database_path)
            .field("controller", &self.controller)
            .field("has_connect_host", &self.connect_host.is_some())
            .field("has_update_host", &self.update_host.is_some())
            .field(
                "has_read_connection_states",
                &self.read_connection_states.is_some(),
            )
            .field("has_after_change", &self.after_change.is_some())
            .finish()
    }
}

/// Controller-local remote project membership and entry cache.
pub struct RemoteProjectService {
    options: RemoteProjectServiceOptions,
}

impl RemoteProjectService {
    pub fn new(paths: WitcodePaths) -> Self {
        Self::with_options(RemoteProjectServiceOptions::from_paths(&paths))
    }

    pub fn with_options(options: RemoteProjectServiceOptions) -> Self {
        Self { options }
    }

    pub fn options(&self) -> &RemoteProjectServiceOptions {
        &self.options
    }

    fn now(&self) -> i64 {
        (self.options.now)()
    }

    fn next_version(&self, previous: Option<i64>) -> i64 {
        self.now().max(previous.unwrap_or(0).saturating_add(1))
    }

    async fn changed(&self) {
        if let Some(callback) = &self.options.after_change {
            callback();
        }
    }

    fn require_controller(&self) -> ServiceResult<()> {
        if !self.options.controller {
            return Err(ServiceError::new("remote-project.controller-only"));
        }
        Ok(())
    }

    fn require_remote_id(&self, id: &str) -> ServiceResult<String> {
        self.require_controller()?;
        let trimmed = id.trim();
        if trimmed.is_empty() {
            return Err(ServiceError::new(
                "remote project id must be a non-empty string",
            ));
        }
        if trimmed == "local" {
            return Err(ServiceError::new("remote-project.local-host"));
        }
        Ok(trimmed.to_owned())
    }

    fn open_database(&self) -> ServiceResult<TasksIndexDatabase> {
        if let Some(parent) = self.options.database_path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)?;
            }
        }
        let database =
            TasksIndexDatabase::open(&self.options.database_path, TasksIndexOptions::default())?;
        Ok(database)
    }

    // ── Public service API ───────────────────────────────────────────────

    pub async fn read_directory(&self) -> ServiceResult<RemoteProjectDirectory> {
        if !self.options.controller {
            return Ok(RemoteProjectDirectory {
                hosts: Vec::new(),
                entries: Vec::new(),
            });
        }
        let mut directory = {
            let database = self.open_database()?;
            read_directory_from_connection(database.connection())?
        };
        if let Some(read_states) = &self.options.read_connection_states {
            let states = read_states().await?;
            for host in &mut directory.hosts {
                match states.get(&host.id) {
                    Some(state) => {
                        host.connection_status = Some(
                            state
                                .connection_status
                                .clone()
                                .unwrap_or_else(|| "offline".to_owned()),
                        );
                        host.last_connection_error = state.last_connection_error.clone();
                        host.last_connection_status = state.last_connection_status.clone();
                        host.upgrade_target = state.upgrade_target.clone();
                        host.error_code = state.error_code.clone();
                        host.can_update_server = state.can_update_server;
                    }
                    None => {
                        host.connection_status = Some("offline".to_owned());
                        host.last_connection_error = None;
                        host.last_connection_status = None;
                        host.upgrade_target = None;
                        host.error_code = None;
                        host.can_update_server = None;
                    }
                }
            }
        }
        Ok(directory)
    }

    pub async fn connect_host(&self, id: &str) -> ServiceResult<RemoteProjectHost> {
        let id = self.require_remote_id(id)?;
        let host = self
            .read_directory()
            .await?
            .hosts
            .into_iter()
            .find(|item| item.id == id)
            .ok_or_else(|| ServiceError::new("remote-project.host-not-found"))?;
        let Some(connect_host) = self.options.connect_host.clone() else {
            return Err(ServiceError::new("remote-project.connector-unavailable"));
        };
        let resolved_id = connect_host(host.clone()).await?;
        let connected = self
            .read_directory()
            .await?
            .hosts
            .into_iter()
            .find(|item| item.id == resolved_id);
        match connected {
            Some(connected)
                if !(connected.id == host.id && connected.membership_id != host.membership_id) =>
            {
                Ok(connected)
            }
            _ => Err(ServiceError::new("remote-project.host-removed")),
        }
    }

    pub async fn update_host(
        &self,
        id: &str,
        force: Option<bool>,
        expected_target: Option<SourceServerUpdateTarget>,
    ) -> ServiceResult<Json> {
        let id = self.require_remote_id(id)?;
        let force = force.unwrap_or(false);
        if force && expected_target.is_none() {
            return Err(ServiceError::coded(
                "remote-project.update-confirmation-required",
            ));
        }
        let host = self
            .read_directory()
            .await?
            .hosts
            .into_iter()
            .find(|item| item.id == id)
            .ok_or_else(|| ServiceError::coded("remote-project.host-not-found"))?;
        let Some(update_host) = self.options.update_host.clone() else {
            return Err(ServiceError::coded("remote-project.update-unavailable"));
        };
        let input = RemoteProjectHostUpdateInput {
            force,
            expected_target: expected_target.clone(),
        };
        let outcome = update_host(host.clone(), input).await?;
        match outcome {
            RemoteProjectHostUpdateOutcome::RunningTasks {
                expected_target,
                running_tasks,
            } => {
                let mut map = serde_json::Map::new();
                map.insert(
                    "status".to_owned(),
                    Json::String("running-tasks".to_owned()),
                );
                map.insert("expectedTarget".to_owned(), expected_target);
                if let Some(tasks) = running_tasks {
                    map.insert("runningTasks".to_owned(), Json::Array(tasks));
                }
                Ok(Json::Object(map))
            }
            RemoteProjectHostUpdateOutcome::Updated { host_id } => {
                let updated = self
                    .read_directory()
                    .await?
                    .hosts
                    .into_iter()
                    .find(|item| {
                        item.id == host_id
                            && (host_id != host.id || item.membership_id == host.membership_id)
                    })
                    .ok_or_else(|| ServiceError::coded("remote-project.host-removed"))?;
                Ok(json!({
                    "status": "updated",
                    "host": updated.to_json(),
                }))
            }
        }
    }

    pub async fn save_host(
        &self,
        id: &str,
        target: RemoteTargetSnapshot,
    ) -> ServiceResult<RemoteProjectHost> {
        let id = self.require_remote_id(id)?;
        let result = {
            let database = self.open_database()?;
            let connection = database.connection();
            connection.execute_batch("BEGIN IMMEDIATE")?;
            let outcome = (|| -> ServiceResult<RemoteProjectHost> {
                let existing_membership: Option<String> = connection
                    .query_row(
                        "SELECT membership_id FROM hosts WHERE host_id = ? AND target_json IS NOT NULL",
                        params![id],
                        |row| row.get(0),
                    )
                    .optional()?;
                let membership_id =
                    existing_membership.unwrap_or_else(|| Uuid::new_v4().to_string());
                let kind = target.kind();
                let target_json = target.to_json().to_string();
                connection.execute(
                    "INSERT INTO hosts(host_id, kind, target_json, membership_id, position) \
                     VALUES(?, ?, ?, ?, (SELECT coalesce(max(position), -1) + 1 FROM hosts)) \
                     ON CONFLICT(host_id) DO UPDATE SET kind = excluded.kind, \
                     target_json = excluded.target_json, membership_id = excluded.membership_id",
                    params![id, kind, target_json, membership_id],
                )?;
                read_host_by_id(connection, &id)?
                    .ok_or_else(|| ServiceError::new("remote-project.host-not-found"))
            })();
            match outcome {
                Ok(host) => {
                    connection.execute_batch("COMMIT")?;
                    host
                }
                Err(error) => {
                    let _ = connection.execute_batch("ROLLBACK");
                    return Err(error);
                }
            }
        };
        self.changed().await;
        Ok(result)
    }

    pub async fn bind_host(
        &self,
        id: &str,
        membership_id: &str,
        resolved_id: &str,
        create_distinct_host: Option<bool>,
    ) -> ServiceResult<Option<RemoteProjectHost>> {
        let id = self.require_remote_id(id)?;
        let membership_id = membership_id.trim();
        if membership_id.is_empty() {
            return Err(ServiceError::new("membershipId must be a non-empty string"));
        }
        if !resolved_id.starts_with("remote:server:") {
            return Err(ServiceError::new("remote-project.invalid-source"));
        }
        let create_distinct_host = create_distinct_host.unwrap_or(false);
        let (result, should_notify) = {
            let database = self.open_database()?;
            let connection = database.connection();
            connection.execute_batch("BEGIN IMMEDIATE")?;
            let outcome = (|| -> ServiceResult<(Option<RemoteProjectHost>, bool)> {
                let source: Option<(String, String, String)> = connection
                    .query_row(
                        "SELECT kind, target_json, membership_id FROM hosts \
                         WHERE host_id = ? AND membership_id = ? AND target_json IS NOT NULL",
                        params![id, membership_id],
                        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                    )
                    .optional()?;
                let Some((source_kind, source_target_json, source_membership_id)) = source else {
                    return Ok((None, false));
                };
                let parsed_target_json: Json = serde_json::from_str(&source_target_json)?;
                let source_target =
                    parse_remote_target_snapshot(&parsed_target_json, "remoteProjectHost.target")?;
                let url_alias = matches!(
                    &source_target,
                    RemoteTargetSnapshot::Server(server) if server.server_id.is_none()
                );
                let distinct_source =
                    id.starts_with("remote:server:") && id != resolved_id && !url_alias;
                if distinct_source && !create_distinct_host {
                    return Err(ServiceError::new("remote-project.source-identity-changed"));
                }
                let target_json = match &source_target {
                    RemoteTargetSnapshot::Server(server) => {
                        let identity =
                            crate::identity::build_remote_host_workspace_identity(resolved_id, "/")
                                .map_err(ServiceError::new)?;
                        let server_id = parse_remote_workspace_identity(&identity)
                            .and_then(|parsed| parsed.source_server_id)
                            .ok_or_else(|| ServiceError::new("remote-project.invalid-source"))?;
                        let mut next_server = server.clone();
                        next_server.server_id = Some(server_id);
                        RemoteTargetSnapshot::Server(ServerTarget {
                            url: next_server.url,
                            name: next_server.name,
                            workspace_path: next_server.workspace_path,
                            server_id: next_server.server_id,
                            token_credential_key: next_server.token_credential_key,
                        })
                        .to_json()
                        .to_string()
                    }
                    _ => source_target_json.clone(),
                };
                if distinct_source {
                    let retained = read_host_by_id(connection, resolved_id)?;
                    if let Some(retained) = retained {
                        return Ok((Some(retained), true));
                    }
                    let new_membership = Uuid::new_v4().to_string();
                    connection.execute(
                        "INSERT INTO hosts(host_id, kind, target_json, membership_id, position) \
                         VALUES(?, ?, ?, ?, (SELECT coalesce(max(position), -1) + 1 FROM hosts)) \
                         ON CONFLICT(host_id) DO UPDATE SET kind = excluded.kind, \
                         target_json = excluded.target_json, membership_id = excluded.membership_id",
                        params![resolved_id, source_kind, target_json, new_membership],
                    )?;
                    let host = read_host_by_id(connection, resolved_id)?;
                    return Ok((host, true));
                }
                if id != resolved_id {
                    let authoritative: Option<i64> = connection
                        .query_row(
                            "SELECT 1 FROM projects WHERE host_id IN (?, ?) LIMIT 1",
                            params![id, resolved_id],
                            |row| row.get(0),
                        )
                        .optional()?;
                    if authoritative.is_some() {
                        return Err(ServiceError::new("remote-project.authoritative-host"));
                    }
                    let retained: Option<i64> = connection
                        .query_row(
                            "SELECT 1 FROM hosts WHERE host_id = ? AND target_json IS NOT NULL",
                            params![resolved_id],
                            |row| row.get(0),
                        )
                        .optional()?;
                    if retained.is_none() {
                        connection.execute(
                            "INSERT INTO hosts(host_id, kind, target_json, membership_id, position, \
                             last_connection_status, last_connection_error, last_opened_at) \
                             SELECT ?, kind, target_json, membership_id, position, \
                             last_connection_status, last_connection_error, last_opened_at \
                             FROM hosts WHERE host_id = ? \
                             ON CONFLICT(host_id) DO UPDATE SET kind = excluded.kind, \
                             target_json = excluded.target_json, membership_id = excluded.membership_id",
                            params![resolved_id, id],
                        )?;
                    }
                    connection.execute(
                        "DELETE FROM remote_project_entries WHERE host_id = ? \
                         AND remote_project_id IS NOT NULL AND remote_project_id IN \
                         (SELECT remote_project_id FROM remote_project_entries WHERE host_id = ?)",
                        params![id, resolved_id],
                    )?;
                    connection.execute(
                        "UPDATE remote_project_entries SET host_id = ? WHERE host_id = ?",
                        params![resolved_id, id],
                    )?;
                    connection.execute("DELETE FROM hosts WHERE host_id = ?", params![id])?;
                }
                if matches!(source_target, RemoteTargetSnapshot::Server(_)) {
                    connection.execute(
                        "UPDATE hosts SET target_json = ? WHERE host_id = ? AND membership_id = ?",
                        params![target_json, resolved_id, source_membership_id],
                    )?;
                }
                let host = read_host_by_id(connection, resolved_id)?;
                Ok((host, id != resolved_id))
            })();
            match outcome {
                Ok(value) => {
                    connection.execute_batch("COMMIT")?;
                    value
                }
                Err(error) => {
                    let _ = connection.execute_batch("ROLLBACK");
                    return Err(error);
                }
            }
        };
        if result.is_some() && should_notify {
            self.changed().await;
        }
        Ok(result)
    }

    pub async fn remove_host(&self, id: &str) -> ServiceResult<()> {
        let id = self.require_remote_id(id)?;
        let affected = {
            let database = self.open_database()?;
            let connection = database.connection();
            connection.execute_batch("BEGIN IMMEDIATE")?;
            let outcome = (|| -> ServiceResult<usize> {
                let authoritative: Option<i64> = connection
                    .query_row(
                        "SELECT 1 FROM projects WHERE host_id = ? LIMIT 1",
                        params![id],
                        |row| row.get(0),
                    )
                    .optional()?;
                if authoritative.is_some() {
                    return Err(ServiceError::new("remote-project.authoritative-host"));
                }
                connection.execute(
                    "DELETE FROM remote_project_entries WHERE host_id = ?",
                    params![id],
                )?;
                let affected =
                    connection.execute("DELETE FROM hosts WHERE host_id = ?", params![id])?;
                Ok(affected)
            })();
            match outcome {
                Ok(affected) => {
                    connection.execute_batch("COMMIT")?;
                    affected
                }
                Err(error) => {
                    let _ = connection.execute_batch("ROLLBACK");
                    return Err(error);
                }
            }
        };
        if affected > 0 {
            self.changed().await;
        }
        Ok(())
    }

    pub async fn add_entry(
        &self,
        host_id: &str,
        expected_membership_id: Option<&str>,
        project: RemoteProjectCache,
    ) -> ServiceResult<RemoteProjectEntry> {
        let host_id = self.require_remote_id(host_id)?;
        let result = {
            let database = self.open_database()?;
            let connection = database.connection();
            connection.execute_batch("BEGIN IMMEDIATE")?;
            let outcome = (|| -> ServiceResult<RemoteProjectEntry> {
                let host_exists: Option<i64> = connection
                    .query_row(
                        "SELECT 1 FROM hosts WHERE host_id = ? AND target_json IS NOT NULL",
                        params![host_id],
                        |row| row.get(0),
                    )
                    .optional()?;
                if host_exists.is_none() {
                    return Err(ServiceError::new("remote-project.host-not-found"));
                }
                if let Some(expected) = expected_membership_id.filter(|value| !value.is_empty()) {
                    let current: Option<String> = connection
                        .query_row(
                            "SELECT membership_id FROM hosts WHERE host_id = ?",
                            params![host_id],
                            |row| row.get(0),
                        )
                        .optional()?;
                    if current.as_deref() != Some(expected) {
                        return Err(ServiceError::new("remote-project.host-removed"));
                    }
                }
                let old: Option<(String, Option<i64>)> = connection
                    .query_row(
                        "SELECT entry_id, last_synced_at FROM remote_project_entries \
                         WHERE host_id = ? AND remote_project_id = ?",
                        params![host_id, project.project_id],
                        |row| Ok((row.get(0)?, row.get(1)?)),
                    )
                    .optional()?;
                let entry_id = old
                    .as_ref()
                    .map(|(entry_id, _)| entry_id.clone())
                    .unwrap_or_else(|| Uuid::new_v4().to_string());
                let previous_version = old.as_ref().and_then(|(_, last)| *last);
                let roots_json = roots_json(&project.roots)?;
                connection.execute(
                    "INSERT INTO remote_project_entries(entry_id, host_id, remote_project_id, \
                     cached_name, cached_roots_json, last_synced_at, cached_deleted) \
                     VALUES(?, ?, ?, ?, ?, ?, 0) \
                     ON CONFLICT(entry_id) DO UPDATE SET cached_name = excluded.cached_name, \
                     cached_roots_json = excluded.cached_roots_json, \
                     last_synced_at = excluded.last_synced_at, cached_deleted = 0",
                    params![
                        entry_id,
                        host_id,
                        project.project_id,
                        project.name,
                        roots_json,
                        self.next_version(previous_version)
                    ],
                )?;
                read_entry_by_id(connection, &entry_id)?
                    .ok_or_else(|| ServiceError::new("remote-project.entry-not-found"))
            })();
            match outcome {
                Ok(entry) => {
                    connection.execute_batch("COMMIT")?;
                    entry
                }
                Err(error) => {
                    let _ = connection.execute_batch("ROLLBACK");
                    return Err(error);
                }
            }
        };
        self.changed().await;
        Ok(result)
    }

    pub async fn refresh_entry(
        &self,
        entry_id: &str,
        expected_last_synced_at: Option<i64>,
        project: RemoteProjectCache,
    ) -> ServiceResult<bool> {
        self.require_controller()?;
        let entry_id = entry_id.trim();
        if entry_id.is_empty() {
            return Err(ServiceError::new("entryId must be a non-empty string"));
        }
        if let Some(value) = expected_last_synced_at {
            if value < 0 {
                return Err(ServiceError::new(
                    "expectedLastSyncedAt must be a non-negative integer",
                ));
            }
        }
        let (applied, changed) = {
            let database = self.open_database()?;
            let connection = database.connection();
            connection.execute_batch("BEGIN IMMEDIATE")?;
            let outcome = (|| -> ServiceResult<(bool, bool)> {
                let previous: Option<(String, Option<String>, String, String, i64)> = connection
                    .query_row(
                        "SELECT host_id, remote_project_id, cached_name, cached_roots_json, cached_deleted \
                         FROM remote_project_entries \
                         WHERE entry_id = ? AND last_synced_at IS ? \
                           AND (remote_project_id IS NULL OR remote_project_id = ? \
                                OR remote_project_id LIKE ?)",
                        params![
                            entry_id,
                            expected_last_synced_at,
                            project.project_id,
                            format!("{}%", LEGACY_SINGLE_ROOT_PROJECT_PREFIX)
                        ],
                        |row| {
                            Ok((
                                row.get(0)?,
                                row.get(1)?,
                                row.get(2)?,
                                row.get(3)?,
                                row.get(4)?,
                            ))
                        },
                    )
                    .optional()?;
                let Some((
                    host_id,
                    previous_project_id,
                    previous_name,
                    previous_roots,
                    previous_deleted,
                )) = previous
                else {
                    return Ok((false, false));
                };
                let legacy_or_null = match &previous_project_id {
                    None => true,
                    Some(value) => value.starts_with(LEGACY_SINGLE_ROOT_PROJECT_PREFIX),
                };
                if legacy_or_null {
                    let duplicate: Option<i64> = connection
                        .query_row(
                            "SELECT 1 FROM remote_project_entries \
                             WHERE host_id = ? AND remote_project_id = ? AND entry_id <> ?",
                            params![host_id, project.project_id, entry_id],
                            |row| row.get(0),
                        )
                        .optional()?;
                    if duplicate.is_some() {
                        connection.execute(
                            "DELETE FROM remote_project_entries WHERE entry_id = ?",
                            params![entry_id],
                        )?;
                        return Ok((true, true));
                    }
                }
                let roots = roots_json(&project.roots)?;
                let deleted = if project.deleted == Some(true) { 1 } else { 0 };
                connection.execute(
                    "UPDATE remote_project_entries SET remote_project_id = ?, cached_name = ?, \
                     cached_roots_json = ?, cached_deleted = ?, last_synced_at = ? \
                     WHERE entry_id = ?",
                    params![
                        project.project_id,
                        project.name,
                        roots,
                        deleted,
                        self.next_version(expected_last_synced_at),
                        entry_id
                    ],
                )?;
                let changed = previous_project_id.as_deref() != Some(project.project_id.as_str())
                    || previous_name != project.name
                    || previous_roots != roots
                    || previous_deleted != deleted;
                Ok((true, changed))
            })();
            match outcome {
                Ok(value) => {
                    connection.execute_batch("COMMIT")?;
                    value
                }
                Err(error) => {
                    let _ = connection.execute_batch("ROLLBACK");
                    return Err(error);
                }
            }
        };
        if changed {
            self.changed().await;
        }
        Ok(applied)
    }

    pub async fn remove_entry(&self, id: &str) -> ServiceResult<()> {
        self.require_controller()?;
        let id = id.trim();
        if id.is_empty() {
            return Err(ServiceError::new("entry id must be a non-empty string"));
        }
        let affected = {
            let database = self.open_database()?;
            let connection = database.connection();
            connection.execute(
                "DELETE FROM remote_project_entries WHERE entry_id = ?",
                params![id],
            )?
        };
        if affected > 0 {
            self.changed().await;
        }
        Ok(())
    }
}

fn roots_json(roots: &[ProjectRoot]) -> ServiceResult<String> {
    let values: Vec<Json> = roots.iter().map(ProjectRoot::to_json).collect();
    Ok(serde_json::to_string(&values)?)
}

fn parse_stored_roots(raw: &str) -> ServiceResult<Vec<ProjectRoot>> {
    let parsed: Json = serde_json::from_str(raw)?;
    let Json::Array(items) = parsed else {
        return Err(ServiceError::new("cached_roots_json must be an array"));
    };
    let mut roots = Vec::with_capacity(items.len());
    for item in &items {
        roots.push(ProjectRoot::parse(item, "remote_project_entries.roots[]")?);
    }
    Ok(roots)
}

fn text_membership(value: Option<String>) -> ServiceResult<String> {
    let Some(value) = value else {
        return Err(ServiceError::new(
            "hosts.membership_id must be a non-empty string",
        ));
    };
    let trimmed = value.trim();
    if trimmed.is_empty() {
        Err(ServiceError::new(
            "hosts.membership_id must be a non-empty string",
        ))
    } else {
        Ok(trimmed.to_owned())
    }
}

struct RawHost {
    id: String,
    membership_id: Option<String>,
    kind: String,
    target_json: Option<String>,
    position: i64,
    last_connection_status: Option<String>,
    last_connection_error: Option<String>,
    last_opened_at: Option<i64>,
}

fn raw_host_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<RawHost> {
    Ok(RawHost {
        id: row.get(0)?,
        membership_id: row.get(1)?,
        kind: row.get(2)?,
        target_json: row.get(3)?,
        position: row.get(4)?,
        last_connection_status: row.get(5)?,
        last_connection_error: row.get(6)?,
        last_opened_at: row.get(7)?,
    })
}

fn materialize_host(raw: RawHost) -> ServiceResult<RemoteProjectHost> {
    let membership_id = text_membership(raw.membership_id)?;
    let target = match raw.target_json {
        Some(text) => {
            let value: Json = serde_json::from_str(&text)?;
            Some(parse_remote_target_snapshot(
                &value,
                "remoteProjectHost.target",
            )?)
        }
        None => None,
    };
    Ok(RemoteProjectHost {
        id: raw.id,
        membership_id,
        kind: raw.kind,
        target,
        position: raw.position,
        connection_status: None,
        last_connection_status: raw.last_connection_status,
        upgrade_target: None,
        error_code: None,
        can_update_server: None,
        last_connection_error: raw.last_connection_error,
        last_opened_at: raw.last_opened_at,
    })
}

const HOST_SELECT_COLUMNS: &str = "host_id, membership_id, kind, target_json, position, \
    last_connection_status, last_connection_error, last_opened_at";

fn read_hosts_from_connection(connection: &Connection) -> ServiceResult<Vec<RemoteProjectHost>> {
    let sql = format!(
        "SELECT {HOST_SELECT_COLUMNS} FROM hosts \
         WHERE host_id <> 'local' AND target_json IS NOT NULL ORDER BY position, host_id"
    );
    let mut statement = connection.prepare(&sql)?;
    let rows = statement
        .query_map([], raw_host_from_row)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut hosts = Vec::with_capacity(rows.len());
    for raw in rows {
        hosts.push(materialize_host(raw)?);
    }
    Ok(hosts)
}

fn read_host_by_id(connection: &Connection, id: &str) -> ServiceResult<Option<RemoteProjectHost>> {
    let sql = format!(
        "SELECT {HOST_SELECT_COLUMNS} FROM hosts \
         WHERE host_id = ? AND host_id <> 'local' AND target_json IS NOT NULL"
    );
    let mut statement = connection.prepare(&sql)?;
    let raw = statement
        .query_row(params![id], raw_host_from_row)
        .optional()?;
    match raw {
        Some(raw) => Ok(Some(materialize_host(raw)?)),
        None => Ok(None),
    }
}

type EntryRow = (
    String,
    String,
    Option<String>,
    String,
    String,
    Option<String>,
    Option<i64>,
    Option<i64>,
    i64,
);

fn entry_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<EntryRow> {
    Ok((
        row.get(0)?,
        row.get(1)?,
        row.get(2)?,
        row.get(3)?,
        row.get(4)?,
        row.get(5)?,
        row.get(6)?,
        row.get(7)?,
        row.get(8)?,
    ))
}

const ENTRY_SELECT_COLUMNS: &str = "entry_id, host_id, remote_project_id, cached_name, \
    cached_roots_json, legacy_workspace_json, last_synced_at, initial_position, cached_deleted";

fn entry_from_tuple(tuple: EntryRow) -> ServiceResult<RemoteProjectEntry> {
    let (
        entry_id,
        host_id,
        remote_project_id,
        cached_name,
        cached_roots_json,
        legacy_workspace_json,
        last_synced_at,
        initial_position,
        cached_deleted,
    ) = tuple;
    let roots = parse_stored_roots(&cached_roots_json)?;
    let legacy_workspace = match legacy_workspace_json {
        Some(raw) => Some(serde_json::from_str::<Json>(&raw)?),
        None => None,
    };
    Ok(RemoteProjectEntry {
        id: entry_id,
        host_id,
        project_id: remote_project_id,
        name: cached_name,
        roots,
        legacy_workspace,
        last_synced_at,
        initial_position,
        deleted: if cached_deleted != 0 {
            Some(true)
        } else {
            None
        },
    })
}

fn read_entries_from_connection(connection: &Connection) -> ServiceResult<Vec<RemoteProjectEntry>> {
    let sql = format!("SELECT {ENTRY_SELECT_COLUMNS} FROM remote_project_entries ORDER BY rowid");
    let mut statement = connection.prepare(&sql)?;
    let rows = statement
        .query_map([], entry_from_row)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut entries = Vec::with_capacity(rows.len());
    for row in rows {
        entries.push(entry_from_tuple(row)?);
    }
    Ok(entries)
}

fn read_entry_by_id(
    connection: &Connection,
    entry_id: &str,
) -> ServiceResult<Option<RemoteProjectEntry>> {
    let sql =
        format!("SELECT {ENTRY_SELECT_COLUMNS} FROM remote_project_entries WHERE entry_id = ?");
    let mut statement = connection.prepare(&sql)?;
    let row = statement
        .query_row(params![entry_id], entry_from_row)
        .optional()?;
    match row {
        Some(row) => Ok(Some(entry_from_tuple(row)?)),
        None => Ok(None),
    }
}

/// Reads the controller-local directory (hosts and entries) from a database.
pub fn read_directory_from_connection(
    connection: &Connection,
) -> ServiceResult<RemoteProjectDirectory> {
    let hosts = read_hosts_from_connection(connection)?;
    let entries = read_entries_from_connection(connection)?;
    Ok(RemoteProjectDirectory { hosts, entries })
}

/// Convenience helper opening the configured database with a short busy
/// timeout; kept for callers that want a raw directory read.
pub fn open_remote_project_connection(path: &std::path::Path) -> ServiceResult<Connection> {
    let connection = Connection::open(path)?;
    connection.busy_timeout(Duration::from_millis(5_000))?;
    connection.execute_batch("PRAGMA foreign_keys = ON")?;
    Ok(connection)
}

// ── Host identity helpers (mirrors remote-projects/connection-membership.ts) ──

fn host_id_for_target(
    target: &crate::model::ProfileTarget,
    source_server_id: Option<&str>,
) -> Option<String> {
    let identity = match source_server_id {
        Some(server_id) => build_server_remote_workspace_identity(server_id, "/").ok()?,
        None => build_remote_workspace_identity("/", target),
    };
    remote_host_id_from_workspace_identity(&identity)
}

pub fn remote_project_host_id_for_target(
    target: &crate::model::ProfileTarget,
    source_server_id: Option<&str>,
) -> ServiceResult<String> {
    host_id_for_target(target, source_server_id)
        .ok_or_else(|| ServiceError::new("remote-project.invalid-host-identity"))
}

pub fn remote_project_host_id_for_profile(profile: &ConnectionProfile) -> ServiceResult<String> {
    remote_project_host_id_for_target(&profile.target, profile.source_server_id.as_deref())
}

pub fn find_remote_project_host_id_for_profile(profile: &ConnectionProfile) -> Option<String> {
    host_id_for_target(&profile.target, profile.source_server_id.as_deref())
}

/// Selects the Source Server update profile for a remote-project host: only
/// active profiles bound to the host whose state targets `server` upgrades,
/// preferring the device's preferred profile.
pub fn find_server_update_profile_id(
    snapshot: &crate::model::ManagementSnapshot,
    host_id: &str,
) -> Option<String> {
    let preferred: Vec<&str> = snapshot
        .servers
        .iter()
        .filter_map(|server| server.preferred_profile_id.as_deref())
        .collect();
    let candidates: Vec<&ConnectionProfile> = snapshot
        .profiles
        .iter()
        .filter(|profile| {
            profile.lifecycle_state != "retired"
                && find_remote_project_host_id_for_profile(profile).as_deref() == Some(host_id)
                && snapshot.states.iter().any(|state| {
                    state.profile_id == profile.profile_id
                        && state.upgrade_target.as_deref() == Some("server")
                })
        })
        .collect();
    candidates
        .iter()
        .find(|profile| preferred.contains(&profile.profile_id.as_str()))
        .or_else(|| candidates.first())
        .map(|profile| profile.profile_id.clone())
}
