//! `source-server-workspace` service: canonical Source Server workspace alias
//! resolution, dual-database backups, ledgered variant merging, conflict
//! reporting, abandon and retry flows.
//!
//! Mirrors upstream `sourceServerWorkspaceAliasRepo.ts` and
//! `sourceServerWorkspaceService.ts`.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use rusqlite::types::ValueRef;
use rusqlite::{params, params_from_iter, Connection, OptionalExtension};
use serde_json::{json, Map, Value as Json};
use sha2::{Digest, Sha256};
use witcode_storage::paths::{workspace_hash, WitcodePaths};
use witcode_storage::sqlite::tasks_index::{
    run_tasks_database_migrations, TasksIndexDatabase, TasksIndexOptions, TasksMigrationOptions,
    TasksMigrationScope,
};

use crate::codes::{
    WORKSPACE_CONFIG_FILE_CONFLICT, WORKSPACE_MIGRATION_PLAN_DIVERGED,
    WORKSPACE_SESSION_GENERATION_CHANGED, WORKSPACE_TASK_IDENTITY_CONFLICT,
};
use crate::error::{ServiceError, ServiceResult};
use crate::identity::{
    is_legacy_remote_key, is_remote_workspace_identity, parse_remote_workspace_identity,
};
use crate::model::{
    MigrationConflict, MigrationPathAction, MigrationReport, MigrationReportRow,
    ResolveWorkspaceRequest, ResolveWorkspaceResult,
};

pub const WORKSPACE_MIGRATION_PHASES: [&str; 7] = [
    "preflight",
    "backups-created",
    "task-db-merged",
    "session-db-merged",
    "config-dirs-merged",
    "alias-published",
    "completed",
];

const WORKSPACE_PATH_TABLES: [&str; 4] = [
    "tasks",
    "task_group_members",
    "automations",
    "off_peak_tasks",
];

const MAX_FOLLOW_UP_MIGRATIONS: usize = 3;

fn phase_index(phase: &str) -> Option<usize> {
    WORKSPACE_MIGRATION_PHASES
        .iter()
        .position(|value| *value == phase)
}

fn parse_migration_phase(value: &str) -> Option<String> {
    phase_index(value).map(|_| value.to_owned())
}

fn has_reached_phase(current: &str, target: &str) -> bool {
    match (phase_index(current), phase_index(target)) {
        (Some(current), Some(target)) => current >= target,
        _ => false,
    }
}

pub type WorkspaceIdentityResolver = Arc<dyn Fn(&str) -> String + Send + Sync>;
pub type ResolvedWorkspaceCallback = Arc<dyn Fn(&str, &str) + Send + Sync>;

/// Options for [`SourceServerWorkspaceService`], injectable for tests.
#[derive(Clone)]
pub struct WorkspaceServiceOptions {
    pub task_db_path: PathBuf,
    pub session_db_path: PathBuf,
    pub backup_root: PathBuf,
    pub now: Arc<dyn Fn() -> i64 + Send + Sync>,
    pub migration_id: Arc<dyn Fn() -> String + Send + Sync>,
    pub default_workspace_identity: Option<WorkspaceIdentityResolver>,
    pub on_resolved: Option<ResolvedWorkspaceCallback>,
}

impl WorkspaceServiceOptions {
    pub fn from_paths(paths: &WitcodePaths) -> Self {
        let task_db_path = paths.tasks_index_db_path();
        let backup_root = paths
            .data_root_dir()
            .join("server")
            .join("migration-backups");
        Self {
            task_db_path,
            session_db_path: paths.cli_db_file(),
            backup_root,
            now: Arc::new(crate::settings_store::now_ms),
            migration_id: Arc::new(|| uuid::Uuid::new_v4().to_string()),
            default_workspace_identity: None,
            on_resolved: None,
        }
    }

    pub fn with_task_db_path(mut self, path: impl Into<PathBuf>) -> Self {
        self.task_db_path = path.into();
        self
    }

    pub fn with_session_db_path(mut self, path: impl Into<PathBuf>) -> Self {
        self.session_db_path = path.into();
        self
    }

    pub fn with_backup_root(mut self, path: impl Into<PathBuf>) -> Self {
        self.backup_root = path.into();
        self
    }

    pub fn with_now(mut self, now: impl Fn() -> i64 + Send + Sync + 'static) -> Self {
        self.now = Arc::new(now);
        self
    }

    pub fn with_migration_id(
        mut self,
        next_id: impl Fn() -> String + Send + Sync + 'static,
    ) -> Self {
        self.migration_id = Arc::new(next_id);
        self
    }

    pub fn with_default_workspace_identity(
        mut self,
        resolve: impl Fn(&str) -> String + Send + Sync + 'static,
    ) -> Self {
        self.default_workspace_identity = Some(Arc::new(resolve));
        self
    }

    pub fn with_on_resolved(
        mut self,
        callback: impl Fn(&str, &str) + Send + Sync + 'static,
    ) -> Self {
        self.on_resolved = Some(Arc::new(callback));
        self
    }
}

impl std::fmt::Debug for WorkspaceServiceOptions {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("WorkspaceServiceOptions")
            .field("task_db_path", &self.task_db_path)
            .field("session_db_path", &self.session_db_path)
            .field("backup_root", &self.backup_root)
            .finish_non_exhaustive()
    }
}

/// In-memory representation of one merged conflict.
#[derive(Debug, Clone)]
struct TaskIdentityConflict {
    task_id: String,
    source_key: String,
}

#[derive(Debug, Clone)]
struct ConfigConflict {
    workspace_path: String,
    relative_path: String,
    source_key: String,
}

impl ConfigConflict {
    fn workspace_error(&self) -> ServiceError {
        ServiceError::new(format!(
            "Source Server workspace config conflict: {} ({})",
            self.workspace_path, self.relative_path
        ))
        .with_code(WORKSPACE_CONFIG_FILE_CONFLICT)
        .with_retryable(false)
    }
}

enum ConfigError {
    Conflict(ConfigConflict),
    Io(ServiceError),
}

impl From<ServiceError> for ConfigError {
    fn from(error: ServiceError) -> Self {
        Self::Io(error)
    }
}

impl From<std::io::Error> for ConfigError {
    fn from(error: std::io::Error) -> Self {
        Self::Io(ServiceError::from(error))
    }
}

impl From<ConfigError> for ServiceError {
    fn from(error: ConfigError) -> Self {
        match error {
            ConfigError::Conflict(conflict) => conflict.workspace_error(),
            ConfigError::Io(error) => error,
        }
    }
}

enum MigrationError {
    Service(ServiceError),
    Identity(Vec<TaskIdentityConflict>),
    Config(ConfigConflict),
}

impl From<ServiceError> for MigrationError {
    fn from(error: ServiceError) -> Self {
        Self::Service(error)
    }
}

impl From<ConfigError> for MigrationError {
    fn from(error: ConfigError) -> Self {
        match error {
            ConfigError::Conflict(conflict) => Self::Config(conflict),
            ConfigError::Io(error) => Self::Service(error),
        }
    }
}

impl From<rusqlite::Error> for MigrationError {
    fn from(error: rusqlite::Error) -> Self {
        Self::Service(ServiceError::from(error))
    }
}

impl From<std::io::Error> for MigrationError {
    fn from(error: std::io::Error) -> Self {
        Self::Service(ServiceError::from(error))
    }
}

impl MigrationError {
    fn into_service(self, workspace_path: &str) -> ServiceError {
        match self {
            Self::Service(error) => error,
            Self::Identity(_) => identity_conflict_error(workspace_path),
            Self::Config(conflict) => conflict.workspace_error(),
        }
    }
}

fn identity_conflict_error(workspace_path: &str) -> ServiceError {
    ServiceError::new(format!(
        "Source Server workspace task identity conflict: {workspace_path}"
    ))
    .with_code(WORKSPACE_TASK_IDENTITY_CONFLICT)
    .with_retryable(false)
    .with_name("SourceServerWorkspaceIdentityConflictError")
}

fn config_conflict_error(workspace_path: &str, relative_path: &str) -> ServiceError {
    ServiceError::new(format!(
        "Source Server workspace config conflict: {workspace_path} ({relative_path})"
    ))
    .with_code(WORKSPACE_CONFIG_FILE_CONFLICT)
    .with_retryable(false)
    .with_name("SourceServerWorkspaceConfigConflictError")
}

fn plan_diverged_error(workspace_path: &str) -> ServiceError {
    ServiceError::new(format!(
        "Source Server workspace migration plan diverged: {workspace_path}"
    ))
    .with_code(WORKSPACE_MIGRATION_PLAN_DIVERGED)
    .with_retryable(false)
    .with_name("SourceServerWorkspaceMigrationPlanDivergedError")
}

fn session_generation_changed_error(workspace_path: &str) -> ServiceError {
    ServiceError::new(format!(
        "Source Server workspace session database generation changed: {workspace_path}"
    ))
    .with_code(WORKSPACE_SESSION_GENERATION_CHANGED)
    .with_retryable(false)
    .with_name("SourceServerWorkspaceSessionGenerationChangedError")
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum ConfigEntry {
    Directory,
    File(Vec<u8>),
}

type ConfigSnapshot = BTreeMap<String, ConfigEntry>;

#[derive(Debug, Clone)]
struct ActiveMigration {
    migration_id: String,
    canonical_key: String,
    variants: Vec<String>,
    phase: String,
    task_backup_path: String,
    session_backup_path: Option<String>,
    session_database_generation: Option<String>,
}

#[derive(Debug, Clone)]
struct MigrationMetaRow {
    meta_json: String,
    updated_at: i64,
    cron_automation_id: Option<String>,
    off_peak_task_id: Option<String>,
    forked_from_task_id: Option<String>,
}

#[derive(Debug, Clone)]
struct TaskRow {
    task_id: String,
    title: String,
    created_at: i64,
    updated_at: i64,
    pinned: i64,
    archived: i64,
    deleted: i64,
    title_overridden: i64,
    searchable_text: String,
    unread_at: Option<i64>,
    last_unread_at: i64,
    task_status: Option<String>,
    provider: Option<String>,
    mode: String,
    model: Option<String>,
    migration_source: Option<String>,
    forked_from_task_id: Option<String>,
    cron_automation_id: Option<String>,
    off_peak_task_id: Option<String>,
    meta_json: String,
}

impl TaskRow {
    fn meta_row(&self) -> MigrationMetaRow {
        MigrationMetaRow {
            meta_json: self.meta_json.clone(),
            updated_at: self.updated_at,
            cron_automation_id: self.cron_automation_id.clone(),
            off_peak_task_id: self.off_peak_task_id.clone(),
            forked_from_task_id: self.forked_from_task_id.clone(),
        }
    }
}

const TASK_SELECT_COLUMNS: &str = "task_id, title, created_at, updated_at, pinned, archived, deleted, title_overridden, searchable_text, unread_at, last_unread_at, task_status, provider, mode, model, migration_source, forked_from_task_id, cron_automation_id, off_peak_task_id, meta_json";

fn task_row_from(row: &rusqlite::Row<'_>) -> rusqlite::Result<TaskRow> {
    Ok(TaskRow {
        task_id: row.get(0)?,
        title: row.get(1)?,
        created_at: row.get(2)?,
        updated_at: row.get(3)?,
        pinned: row.get(4)?,
        archived: row.get(5)?,
        deleted: row.get(6)?,
        title_overridden: row.get(7)?,
        searchable_text: row.get(8)?,
        unread_at: row.get(9)?,
        last_unread_at: row.get(10)?,
        task_status: row.get(11)?,
        provider: row.get(12)?,
        mode: row.get(13)?,
        model: row.get(14)?,
        migration_source: row.get(15)?,
        forked_from_task_id: row.get(16)?,
        cron_automation_id: row.get(17)?,
        off_peak_task_id: row.get(18)?,
        meta_json: row.get(19)?,
    })
}

/// Canonical workspace alias repository exposed as the
/// `source-server-workspace` service.
pub struct SourceServerWorkspaceService {
    options: WorkspaceServiceOptions,
    operation_lock: Mutex<()>,
}

impl SourceServerWorkspaceService {
    pub fn new(paths: WitcodePaths) -> Self {
        Self::with_options(WorkspaceServiceOptions::from_paths(&paths))
    }

    pub fn with_options(options: WorkspaceServiceOptions) -> Self {
        Self {
            options,
            operation_lock: Mutex::new(()),
        }
    }

    pub fn options(&self) -> &WorkspaceServiceOptions {
        &self.options
    }

    fn now(&self) -> i64 {
        (self.options.now)()
    }

    fn new_migration_id(&self) -> String {
        (self.options.migration_id)()
    }

    fn lock_operations(&self) -> std::sync::MutexGuard<'_, ()> {
        self.operation_lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn open_task_database(&self) -> ServiceResult<TasksIndexDatabase> {
        if let Some(parent) = self.options.task_db_path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent)?;
            }
        }
        let database =
            TasksIndexDatabase::open(&self.options.task_db_path, TasksIndexOptions::default())?;
        run_tasks_database_migrations(
            database.connection(),
            TasksMigrationScope::SourceServer,
            &TasksMigrationOptions::default(),
        )?;
        Ok(database)
    }

    fn open_session_database(&self) -> ServiceResult<Option<Connection>> {
        let exists = fs::metadata(&self.options.session_db_path)
            .map(|metadata| metadata.is_file())
            .unwrap_or(false);
        if !exists {
            return Ok(None);
        }
        let connection = Connection::open(&self.options.session_db_path)?;
        connection.busy_timeout(std::time::Duration::from_millis(5_000))?;
        connection.execute_batch("PRAGMA foreign_keys = ON")?;
        Ok(Some(connection))
    }

    fn session_config_dir(&self, workspace_path: &str, workspace_key: &str) -> PathBuf {
        let parent = self
            .options
            .task_db_path
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_default();
        parent
            .join("sessions")
            .join(workspace_hash(workspace_path, Some(workspace_key)))
    }

    // ── Public service API ───────────────────────────────────────────────

    pub fn resolve_workspace(
        &self,
        request: &ResolveWorkspaceRequest,
    ) -> ServiceResult<ResolveWorkspaceResult> {
        let workspace_path = request.workspace_path.trim().to_owned();
        if workspace_path.is_empty() {
            return Err(ServiceError::new("workspacePath is required"));
        }
        let _guard = self.lock_operations();
        let legacy_route_hint = match request
            .legacy_route_hint
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            Some(hint) => Some(hint.to_owned()),
            None => self
                .options
                .default_workspace_identity
                .as_ref()
                .map(|resolve| resolve(&workspace_path)),
        };
        let result =
            self.resolve_canonical_internal(&workspace_path, legacy_route_hint.as_deref(), false)?;
        if let Some(callback) = &self.options.on_resolved {
            callback(&workspace_path, &result.canonical_workspace_key);
        }
        Ok(result)
    }

    pub fn get_failed_path_count(&self) -> ServiceResult<u64> {
        let database = self.open_task_database()?;
        latest_ledger_count(database.connection(), "failed")
    }

    pub fn get_abandoned_path_count(&self) -> ServiceResult<u64> {
        let database = self.open_task_database()?;
        latest_ledger_count(database.connection(), "abandoned")
    }

    pub fn list_migration_reports(&self) -> ServiceResult<MigrationReport> {
        let database = self.open_task_database()?;
        let session = self.open_session_database()?;
        let connection = database.connection();
        let mut statement = connection.prepare(
            "SELECT migration_id, path, canonical_key, variant_keys_json, status, phase, \
             task_backup_path, session_backup_path, error, updated_at, abandoned_at, \
             abandoned_trigger, abandoned_activity_json \
             FROM workspace_migration_ledger \
             ORDER BY updated_at DESC, created_at DESC, rowid DESC",
        )?;
        let ledgers: Vec<LedgerRow> = statement
            .query_map([], |row| {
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
                    row.get(9)?,
                    row.get(10)?,
                    row.get(11)?,
                    row.get(12)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        drop(statement);
        let mut rows = Vec::with_capacity(ledgers.len());
        for (
            migration_id,
            path,
            canonical_key,
            variant_keys_json,
            ledger_status,
            phase,
            task_backup_path,
            session_backup_path,
            error,
            updated_at,
            abandoned_at,
            abandoned_trigger,
            abandoned_activity_json,
        ) in ledgers
        {
            let variant_keys = parse_variant_keys(&variant_keys_json);
            let mut status = ledger_status;
            if status == "abandoned" {
                if let Some(raw) = abandoned_activity_json
                    .as_deref()
                    .filter(|value| !value.trim().is_empty())
                {
                    let baseline = parse_abandoned_activity(raw);
                    let variants: Vec<String> = variant_keys
                        .iter()
                        .filter(|key| *key != &canonical_key)
                        .cloned()
                        .collect();
                    let current = compute_variant_activity_digests(
                        self,
                        connection,
                        session.as_ref(),
                        &path,
                        &variants,
                        baseline.version,
                        None,
                    )?;
                    if current != baseline.digests {
                        status = "abandoned-diverged".to_owned();
                    }
                }
            }
            let conflicts = read_conflicts(connection, &migration_id)?;
            rows.push(MigrationReportRow {
                migration_id,
                workspace_path: path,
                canonical_key,
                variant_keys,
                status,
                phase: phase.filter(|value| !value.is_empty()),
                error_code: error.filter(|value| !value.is_empty()),
                task_backup_path: Some(task_backup_path).filter(|value| !value.is_empty()),
                session_backup_path: session_backup_path.filter(|value| !value.is_empty()),
                updated_at,
                abandoned_at,
                abandoned_trigger: abandoned_trigger.filter(|value| !value.is_empty()),
                conflicts,
            });
        }
        Ok(MigrationReport { rows })
    }

    pub fn abandon_failed_workspace(
        &self,
        request: &MigrationPathAction,
    ) -> ServiceResult<MigrationReport> {
        let workspace_path = request.workspace_path.trim().to_owned();
        if workspace_path.is_empty() {
            return Err(ServiceError::new("workspacePath is required"));
        }
        {
            let _guard = self.lock_operations();
            self.abandon_failed_workspace_internal(
                &workspace_path,
                request.migration_id.as_deref(),
            )?;
        }
        self.list_migration_reports()
    }

    pub fn retry_workspace_migration(
        &self,
        request: &MigrationPathAction,
    ) -> ServiceResult<MigrationReport> {
        let workspace_path = request.workspace_path.trim().to_owned();
        if workspace_path.is_empty() {
            return Err(ServiceError::new("workspacePath is required"));
        }
        {
            let _guard = self.lock_operations();
            self.retry_failed_workspace_internal(&workspace_path, request.migration_id.as_deref())?;
        }
        self.list_migration_reports()
    }

    // ── Resolution core ──────────────────────────────────────────────────

    fn resolve_canonical_internal(
        &self,
        workspace_path: &str,
        legacy_route_hint: Option<&str>,
        ignore_abandoned: bool,
    ) -> ServiceResult<ResolveWorkspaceResult> {
        let database = self.open_task_database()?;
        let connection = database.connection();
        let mut session = self.open_session_database()?;

        let mut active = read_active_migration(connection, workspace_path)?;
        let session_exists = session.is_some();
        if active
            .as_ref()
            .is_some_and(|migration| migration.session_backup_path.is_some())
            && !session_exists
        {
            if let Some(active) = &active {
                fail_active_migration(
                    connection,
                    &active.migration_id,
                    WORKSPACE_SESSION_GENERATION_CHANGED,
                    self.now(),
                )?;
            }
            return Err(session_generation_changed_error(workspace_path));
        }
        if let Some(mut active) = active.take() {
            if active.session_backup_path.is_some() {
                if let Some(session_connection) = session.as_ref() {
                    let mut current_generation = read_session_generation(session_connection);
                    if active.session_database_generation.is_some()
                        && current_generation.is_none()
                        && active.phase == "preflight"
                    {
                        current_generation = Some(ensure_session_generation(
                            session_connection,
                            active.session_database_generation.clone(),
                        )?);
                    }
                    if active.session_database_generation.is_none() {
                        if active.phase == "preflight" {
                            current_generation =
                                Some(ensure_session_generation(session_connection, None)?);
                        } else {
                            current_generation = adopt_legacy_session_generation(
                                session_connection,
                                workspace_path,
                                &active,
                            )?;
                        }
                        if let Some(generation) = &current_generation {
                            active.session_database_generation = Some(generation.clone());
                            connection.execute(
                                "UPDATE workspace_migration_ledger SET session_db_generation = ?, updated_at = ? WHERE migration_id = ?",
                                params![generation, self.now(), active.migration_id],
                            )?;
                        }
                    }
                    if active.session_database_generation.is_none()
                        || current_generation.as_deref()
                            != active.session_database_generation.as_deref()
                    {
                        fail_active_migration(
                            connection,
                            &active.migration_id,
                            WORKSPACE_SESSION_GENERATION_CHANGED,
                            self.now(),
                        )?;
                        return Err(session_generation_changed_error(workspace_path));
                    }
                }
            } else if let Some(session_connection) = session.as_ref() {
                if has_session_database_owned_state(
                    session_connection,
                    workspace_path,
                    &active.variants,
                )? {
                    fail_active_migration(
                        connection,
                        &active.migration_id,
                        WORKSPACE_SESSION_GENERATION_CHANGED,
                        self.now(),
                    )?;
                    return Err(session_generation_changed_error(workspace_path));
                }
                session = None;
            }
            if let Some(session_connection) = session.as_ref() {
                ensure_session_identity_table(session_connection)?;
            }
            return self
                .run_migration_plan(connection, session.as_ref(), workspace_path, active, 0)
                .map_err(|error| error.into_service(workspace_path));
        }

        if let Some(session_connection) = session.as_ref() {
            ensure_session_identity_table(session_connection)?;
        }

        if !ignore_abandoned {
            if let Some(canonical_key) = read_latest_abandoned(connection, workspace_path)? {
                return Ok(ResolveWorkspaceResult {
                    canonical_workspace_key: canonical_key,
                    merged_keys: Vec::new(),
                    migration_id: None,
                });
            }
        }

        let existing_alias: Option<String> = connection
            .query_row(
                "SELECT canonical_key FROM workspace_alias WHERE path = ?",
                params![workspace_path],
                |row| row.get(0),
            )
            .optional()?;
        let mut variants = find_variants(connection, session.as_ref(), workspace_path)?;
        let hint = legacy_route_hint.map(str::trim).unwrap_or("");
        if !hint.is_empty()
            && is_legacy_remote_key(hint)
            && !variants.iter().any(|key| key == hint)
            && has_workspace_owned_state_for_hint(connection, self, workspace_path, hint)?
        {
            variants.push(hint.to_owned());
            variants.sort();
        }
        if let Some(existing) = existing_alias {
            let merged_keys: Vec<String> = variants
                .iter()
                .filter(|key| **key != existing)
                .cloned()
                .collect();
            if merged_keys.is_empty() {
                mark_failed_path_resolved(connection, workspace_path, self.now())?;
                return Ok(ResolveWorkspaceResult {
                    canonical_workspace_key: existing,
                    merged_keys: Vec::new(),
                    migration_id: None,
                });
            }
            let mut all_variants = vec![existing.clone()];
            all_variants.extend(merged_keys.iter().cloned());
            return self
                .merge_variants(
                    connection,
                    session.as_ref(),
                    workspace_path,
                    &existing,
                    &all_variants,
                    &merged_keys,
                    0,
                )
                .map_err(|error| error.into_service(workspace_path));
        }
        if variants.is_empty() {
            if hint.is_empty() || !is_remote_workspace_identity(hint) {
                return Err(ServiceError::new(
                    "A legacyRouteHint is required for a new Source Server workspace",
                ));
            }
            let now = self.now();
            write_alias(connection, workspace_path, hint, now)?;
            mark_failed_path_resolved(connection, workspace_path, now)?;
            return Ok(ResolveWorkspaceResult {
                canonical_workspace_key: hint.to_owned(),
                merged_keys: Vec::new(),
                migration_id: None,
            });
        }
        if variants.len() == 1 {
            let canonical = variants[0].clone();
            let now = self.now();
            write_alias(connection, workspace_path, &canonical, now)?;
            mark_failed_path_resolved(connection, workspace_path, now)?;
            return Ok(ResolveWorkspaceResult {
                canonical_workspace_key: canonical,
                merged_keys: Vec::new(),
                migration_id: None,
            });
        }
        let canonical =
            choose_canonical_key(connection, session.as_ref(), workspace_path, &variants)?;
        let merged_keys: Vec<String> = variants
            .iter()
            .filter(|key| **key != canonical)
            .cloned()
            .collect();
        self.merge_variants(
            connection,
            session.as_ref(),
            workspace_path,
            &canonical,
            &variants,
            &merged_keys,
            0,
        )
        .map_err(|error| error.into_service(workspace_path))
    }

    #[allow(clippy::too_many_arguments)]
    fn merge_variants(
        &self,
        connection: &Connection,
        session: Option<&Connection>,
        workspace_path: &str,
        canonical_key: &str,
        variants: &[String],
        merged_keys: &[String],
        follow_up_depth: usize,
    ) -> Result<ResolveWorkspaceResult, MigrationError> {
        let identity_conflicts =
            find_task_identity_conflicts(connection, workspace_path, canonical_key, merged_keys)?;
        if !identity_conflicts.is_empty() {
            record_task_identity_conflicts(
                connection,
                self,
                None,
                workspace_path,
                canonical_key,
                variants,
                &identity_conflicts,
            )?;
            return Err(MigrationError::Identity(identity_conflicts));
        }
        if let Err(error) = self.assert_session_config_directories_mergeable(
            workspace_path,
            canonical_key,
            merged_keys,
        ) {
            match error {
                ConfigError::Conflict(conflict) => {
                    record_config_conflict(
                        connection,
                        self,
                        None,
                        workspace_path,
                        canonical_key,
                        variants,
                        &conflict,
                    )?;
                    return Err(MigrationError::Config(conflict));
                }
                ConfigError::Io(error) => return Err(MigrationError::Service(error)),
            }
        }
        let migration_id = self.new_migration_id();
        let migration_dir = self.options.backup_root.join(&migration_id);
        let task_backup_path = migration_dir.join("tasks-index.sqlite");
        let session_backup_path = session.map(|_| migration_dir.join("db.sqlite"));
        let session_generation = session.map(|session_connection| {
            read_session_generation(session_connection)
                .unwrap_or_else(|| uuid::Uuid::new_v4().to_string())
        });
        let now = self.now();
        write_ledger(
            connection,
            migration_id.clone(),
            workspace_path,
            canonical_key,
            variants,
            "running",
            &task_backup_path.to_string_lossy(),
            session_backup_path
                .as_ref()
                .map(|path| path.to_string_lossy().into_owned()),
            session_generation.clone(),
            now,
        )?;
        if let (Some(session_connection), Some(generation)) = (session, &session_generation) {
            if let Err(error) =
                ensure_session_generation(session_connection, Some(generation.clone()))
            {
                let message: String = error.message.chars().take(1_000).collect();
                let _ = connection.execute(
                    "UPDATE workspace_migration_ledger SET status = 'failed', error = ?, updated_at = ? WHERE migration_id = ?",
                    params![message, self.now(), migration_id],
                );
                return Err(MigrationError::Service(error));
            }
        }
        let migration = ActiveMigration {
            migration_id,
            canonical_key: canonical_key.to_owned(),
            variants: variants.to_vec(),
            phase: "preflight".to_owned(),
            task_backup_path: task_backup_path.to_string_lossy().into_owned(),
            session_backup_path: session_backup_path
                .map(|path| path.to_string_lossy().into_owned()),
            session_database_generation: session_generation,
        };
        self.run_migration_plan(
            connection,
            session,
            workspace_path,
            migration,
            follow_up_depth,
        )
    }

    fn run_migration_plan(
        &self,
        connection: &Connection,
        session: Option<&Connection>,
        workspace_path: &str,
        migration: ActiveMigration,
        follow_up_depth: usize,
    ) -> Result<ResolveWorkspaceResult, MigrationError> {
        let ActiveMigration {
            migration_id,
            canonical_key,
            variants,
            mut phase,
            task_backup_path,
            session_backup_path,
            ..
        } = migration;
        let merged_keys: Vec<String> = variants
            .iter()
            .filter(|key| **key != canonical_key)
            .cloned()
            .collect();
        if phase != "completed" {
            let new_variants: Vec<String> = find_variants(connection, session, workspace_path)?
                .into_iter()
                .filter(|variant| !variants.iter().any(|existing| existing == variant))
                .collect();
            if !new_variants.is_empty() && !has_reached_phase(&phase, "task-db-merged") {
                connection.execute(
                    "UPDATE workspace_migration_ledger SET status = 'failed', \
                     phase = CASE WHEN phase IN ('preflight', 'backups-created') THEN NULL ELSE phase END, \
                     error = ?, updated_at = ? WHERE migration_id = ?",
                    params![
                        WORKSPACE_MIGRATION_PLAN_DIVERGED,
                        self.now(),
                        migration_id
                    ],
                )?;
                return Err(MigrationError::Service(plan_diverged_error(workspace_path)));
            }
            let identity_conflicts = find_task_identity_conflicts(
                connection,
                workspace_path,
                &canonical_key,
                &merged_keys,
            )?;
            if !identity_conflicts.is_empty() {
                record_task_identity_conflicts(
                    connection,
                    self,
                    Some(&migration_id),
                    workspace_path,
                    &canonical_key,
                    &variants,
                    &identity_conflicts,
                )?;
                return Err(MigrationError::Service(identity_conflict_error(
                    workspace_path,
                )));
            }
            if let Err(error) = self.assert_session_config_directories_mergeable(
                workspace_path,
                &canonical_key,
                &merged_keys,
            ) {
                match error {
                    ConfigError::Conflict(conflict) => {
                        record_config_conflict(
                            connection,
                            self,
                            Some(&migration_id),
                            workspace_path,
                            &canonical_key,
                            &variants,
                            &conflict,
                        )?;
                        return Err(MigrationError::Service(conflict.workspace_error()));
                    }
                    ConfigError::Io(error) => return Err(MigrationError::Service(error)),
                }
            }
        }
        connection.execute(
            "UPDATE workspace_migration_ledger SET status = 'running', error = NULL, updated_at = ? WHERE migration_id = ?",
            params![self.now(), migration_id],
        )?;
        if phase == "completed" {
            connection.execute(
                "UPDATE workspace_migration_ledger SET status = 'completed', error = NULL, updated_at = ? WHERE migration_id = ?",
                params![self.now(), migration_id],
            )?;
        }
        let outcome = (|| -> Result<(), MigrationError> {
            if !has_reached_phase(&phase, "backups-created") {
                if let Some(parent) = Path::new(&task_backup_path).parent() {
                    fs::create_dir_all(parent)?;
                }
                let backup_path = PathBuf::from(&task_backup_path);
                ensure_database_backup(connection, &backup_path)?;
                if let Some(session_backup_path) = &session_backup_path {
                    let Some(session_connection) = session else {
                        return Err(MigrationError::Service(ServiceError::new(format!(
                            "Source Server session database is missing: {}",
                            self.options.session_db_path.display()
                        ))));
                    };
                    ensure_database_backup(session_connection, Path::new(session_backup_path))?;
                }
                phase = self.commit_migration_phase(
                    connection,
                    &migration_id,
                    "backups-created",
                    "running",
                )?;
            }
            if !has_reached_phase(&phase, "task-db-merged") {
                merge_task_database(
                    connection,
                    self,
                    workspace_path,
                    &canonical_key,
                    &merged_keys,
                )?;
                phase = self.commit_migration_phase(
                    connection,
                    &migration_id,
                    "task-db-merged",
                    "running",
                )?;
            }
            if !has_reached_phase(&phase, "session-db-merged") {
                merge_session_database(session, workspace_path, &canonical_key, &merged_keys)?;
                phase = self.commit_migration_phase(
                    connection,
                    &migration_id,
                    "session-db-merged",
                    "running",
                )?;
            }
            if !has_reached_phase(&phase, "config-dirs-merged") {
                self.merge_session_config_directories(workspace_path, &canonical_key, &merged_keys)
                    .map_err(|error| match error {
                        ConfigError::Conflict(conflict) => MigrationError::Config(conflict),
                        ConfigError::Io(error) => MigrationError::Service(error),
                    })?;
                phase = self.commit_migration_phase(
                    connection,
                    &migration_id,
                    "config-dirs-merged",
                    "running",
                )?;
            }
            if !has_reached_phase(&phase, "alias-published") {
                write_alias(connection, workspace_path, &canonical_key, self.now())?;
                phase = self.commit_migration_phase(
                    connection,
                    &migration_id,
                    "alias-published",
                    "running",
                )?;
            }
            if !has_reached_phase(&phase, "completed") {
                phase = self.commit_migration_phase(
                    connection,
                    &migration_id,
                    "completed",
                    "completed",
                )?;
            }
            mark_failed_path_resolved(connection, workspace_path, self.now())?;
            Ok(())
        })();
        if let Err(error) = outcome {
            match error {
                MigrationError::Identity(conflicts) => {
                    record_task_identity_conflicts(
                        connection,
                        self,
                        Some(&migration_id),
                        workspace_path,
                        &canonical_key,
                        &variants,
                        &conflicts,
                    )?;
                    return Err(MigrationError::Identity(conflicts));
                }
                MigrationError::Config(conflict) => {
                    record_config_conflict(
                        connection,
                        self,
                        Some(&migration_id),
                        workspace_path,
                        &canonical_key,
                        &variants,
                        &conflict,
                    )?;
                    return Err(MigrationError::Config(conflict));
                }
                MigrationError::Service(error) => {
                    let message: String = error.message.chars().take(1_000).collect();
                    let _ = connection.execute(
                        "UPDATE workspace_migration_ledger SET status = 'failed', error = ?, updated_at = ? WHERE migration_id = ?",
                        params![message, self.now(), migration_id],
                    );
                    return Err(MigrationError::Service(error));
                }
            }
        }
        let follow_up_merged: Vec<String> = find_variants(connection, session, workspace_path)?
            .into_iter()
            .filter(|variant| variant != &canonical_key)
            .collect();
        if !follow_up_merged.is_empty() {
            if follow_up_depth >= MAX_FOLLOW_UP_MIGRATIONS {
                return Err(MigrationError::Service(plan_diverged_error(workspace_path)));
            }
            let mut follow_up_variants = vec![canonical_key.clone()];
            follow_up_variants.extend(follow_up_merged.iter().cloned());
            let follow_up = self.merge_variants(
                connection,
                session,
                workspace_path,
                &canonical_key,
                &follow_up_variants,
                &follow_up_merged,
                follow_up_depth + 1,
            )?;
            let mut combined = merged_keys;
            for key in follow_up.merged_keys {
                if !combined.contains(&key) {
                    combined.push(key);
                }
            }
            return Ok(ResolveWorkspaceResult {
                canonical_workspace_key: follow_up.canonical_workspace_key,
                merged_keys: combined,
                migration_id: follow_up.migration_id,
            });
        }
        Ok(ResolveWorkspaceResult {
            canonical_workspace_key: canonical_key,
            merged_keys,
            migration_id: Some(migration_id),
        })
    }

    fn commit_migration_phase(
        &self,
        connection: &Connection,
        migration_id: &str,
        phase: &str,
        status: &str,
    ) -> Result<String, MigrationError> {
        connection.execute(
            "UPDATE workspace_migration_ledger SET phase = ?, status = ?, error = NULL, updated_at = ? WHERE migration_id = ?",
            params![phase, status, self.now(), migration_id],
        )?;
        Ok(phase.to_owned())
    }

    fn assert_session_config_directories_mergeable(
        &self,
        workspace_path: &str,
        canonical_key: &str,
        merged_keys: &[String],
    ) -> Result<(), ConfigError> {
        let mut seen: BTreeMap<String, (ConfigEntry, String)> = BTreeMap::new();
        let mut keys = vec![canonical_key.to_owned()];
        keys.extend(merged_keys.iter().cloned());
        for workspace_key in keys {
            let root = self.session_config_dir(workspace_path, &workspace_key);
            let entries = read_session_config_entries(&root, workspace_path, &workspace_key)?;
            for (relative_path, entry) in entries {
                match seen.get(&relative_path) {
                    None => {
                        seen.insert(relative_path, (entry, workspace_key.clone()));
                    }
                    Some((existing, _)) => {
                        if existing.kind() != entry.kind()
                            || match (existing, &entry) {
                                (ConfigEntry::File(left), ConfigEntry::File(right)) => {
                                    left != right
                                }
                                _ => false,
                            }
                        {
                            return Err(ConfigError::Conflict(ConfigConflict {
                                workspace_path: workspace_path.to_owned(),
                                relative_path,
                                source_key: workspace_key,
                            }));
                        }
                    }
                }
            }
        }
        Ok(())
    }

    fn read_variant_config_snapshots(
        &self,
        workspace_path: &str,
        variants: &[String],
    ) -> Result<BTreeMap<String, ConfigSnapshot>, ConfigError> {
        let mut snapshots = BTreeMap::new();
        for variant in variants {
            let root = self.session_config_dir(workspace_path, variant);
            snapshots.insert(
                variant.clone(),
                read_session_config_entries(&root, workspace_path, variant)?,
            );
        }
        Ok(snapshots)
    }

    fn merge_session_config_directories(
        &self,
        workspace_path: &str,
        canonical_key: &str,
        merged_keys: &[String],
    ) -> Result<(), ConfigError> {
        let canonical_dir = self.session_config_dir(workspace_path, canonical_key);
        for source_key in merged_keys {
            let source_dir = self.session_config_dir(workspace_path, source_key);
            if source_dir == canonical_dir || !path_exists(&source_dir) {
                continue;
            }
            if !path_exists(&canonical_dir) {
                if let Some(parent) = canonical_dir.parent() {
                    fs::create_dir_all(parent)?;
                }
                fs::rename(&source_dir, &canonical_dir)?;
                continue;
            }
            merge_config_dir_contents(workspace_path, source_key, &source_dir, &canonical_dir, "")?;
            fs::remove_dir_all(&source_dir)?;
        }
        Ok(())
    }

    fn abandon_failed_workspace_internal(
        &self,
        workspace_path: &str,
        migration_id: Option<&str>,
    ) -> ServiceResult<()> {
        let database = self.open_task_database()?;
        let connection = database.connection();
        let session = self.open_session_database()?;
        let ledger: Option<(String, String, String, Option<String>)> = match migration_id {
            Some(id) => connection
                .query_row(
                    "SELECT migration_id, canonical_key, variant_keys_json, phase \
                     FROM workspace_migration_ledger \
                     WHERE path = ? AND status = 'failed' AND migration_id = ? \
                     ORDER BY updated_at DESC, created_at DESC, rowid DESC LIMIT 1",
                    params![workspace_path, id],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
                )
                .optional()?,
            None => connection
                .query_row(
                    "SELECT migration_id, canonical_key, variant_keys_json, phase \
                     FROM workspace_migration_ledger \
                     WHERE path = ? AND status = 'failed' \
                     ORDER BY updated_at DESC, created_at DESC, rowid DESC LIMIT 1",
                    params![workspace_path],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
                )
                .optional()?,
        };
        let Some((ledger_migration_id, canonical_key, variant_keys_json, phase)) = ledger else {
            return Err(ServiceError::new(format!(
                "No failed Source Server migration for path: {workspace_path}"
            )));
        };
        if phase.is_some() {
            return Err(ServiceError::new(format!(
                "Source Server resumable migration cannot be abandoned: {workspace_path}"
            )));
        }
        let variant_keys = parse_variant_keys(&variant_keys_json);
        let abandoned_variants: Vec<String> = variant_keys
            .iter()
            .filter(|key| **key != canonical_key)
            .cloned()
            .collect();
        let config_snapshots = self
            .read_variant_config_snapshots(workspace_path, &abandoned_variants)
            .map_err(ServiceError::from)?;
        let now = self.now();
        connection.execute_batch("BEGIN IMMEDIATE")?;
        let result = (|| -> ServiceResult<()> {
            let current: Option<(String, String)> = connection
                .query_row(
                    "SELECT canonical_key, variant_keys_json FROM workspace_migration_ledger \
                     WHERE migration_id = ? AND path = ? AND status = 'failed' AND phase IS NULL",
                    params![ledger_migration_id, workspace_path],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()?;
            let matches = current
                .as_ref()
                .is_some_and(|(current_canonical, current_variants)| {
                    current_canonical == &canonical_key && current_variants == &variant_keys_json
                });
            if !matches {
                return Err(ServiceError::new(format!(
                    "Source Server migration changed during abandon: {workspace_path}"
                ))
                .with_retryable(true));
            }
            if let Some(session_connection) = session.as_ref() {
                session_connection.execute_batch("BEGIN")?;
            }
            connection.execute(
                "UPDATE workspace_migration_ledger SET status = 'abandoned', phase = NULL, \
                 abandoned_at = ?, abandoned_trigger = 'user', abandoned_activity_json = NULL, \
                 updated_at = ? WHERE migration_id = ?",
                params![now, now, ledger_migration_id],
            )?;
            write_alias(connection, workspace_path, &canonical_key, now)?;
            let digests = compute_variant_activity_digests(
                self,
                connection,
                session.as_ref(),
                workspace_path,
                &abandoned_variants,
                2,
                Some(&config_snapshots),
            )?;
            let envelope = json!({
                "schemaVersion": 2,
                "digests": Json::Object(digests.into_iter().map(|(k, v)| (k, Json::String(v))).collect()),
            });
            connection.execute(
                "UPDATE workspace_migration_ledger SET abandoned_activity_json = ? WHERE migration_id = ?",
                params![envelope.to_string(), ledger_migration_id],
            )?;
            if let Some(session_connection) = session.as_ref() {
                session_connection.execute_batch("COMMIT")?;
            }
            connection.execute_batch("COMMIT")?;
            Ok(())
        })();
        if result.is_err() {
            if let Some(session_connection) = session.as_ref() {
                rollback_quietly(session_connection);
            }
            rollback_quietly(connection);
        }
        result
    }

    fn retry_failed_workspace_internal(
        &self,
        workspace_path: &str,
        migration_id: Option<&str>,
    ) -> ServiceResult<ResolveWorkspaceResult> {
        let canonical_key: Option<String> = {
            let database = self.open_task_database()?;
            let connection = database.connection();
            match migration_id {
                Some(id) => connection
                    .query_row(
                        "SELECT canonical_key FROM workspace_migration_ledger \
                         WHERE path = ? AND status IN ('failed', 'abandoned') AND migration_id = ? \
                         ORDER BY updated_at DESC, created_at DESC, rowid DESC LIMIT 1",
                        params![workspace_path, id],
                        |row| row.get(0),
                    )
                    .optional()?,
                None => connection
                    .query_row(
                        "SELECT canonical_key FROM workspace_migration_ledger \
                         WHERE path = ? AND status IN ('failed', 'abandoned') \
                         ORDER BY updated_at DESC, created_at DESC, rowid DESC LIMIT 1",
                        params![workspace_path],
                        |row| row.get(0),
                    )
                    .optional()?,
            }
        };
        let Some(canonical_key) = canonical_key else {
            return Err(ServiceError::new(format!(
                "No retryable Source Server migration for path: {workspace_path}"
            )));
        };
        self.resolve_canonical_internal(workspace_path, Some(&canonical_key), true)
    }
}

impl ConfigEntry {
    fn kind(&self) -> u8 {
        match self {
            Self::Directory => 0,
            Self::File(_) => 1,
        }
    }
}

fn path_exists(path: &Path) -> bool {
    fs::metadata(path).is_ok()
}

fn read_session_config_entries(
    root: &Path,
    workspace_path: &str,
    workspace_key: &str,
) -> Result<ConfigSnapshot, ConfigError> {
    let mut entries = BTreeMap::new();
    if !path_exists(root) {
        return Ok(entries);
    }
    read_config_entries_inner(root, workspace_path, workspace_key, "", &mut entries)?;
    Ok(entries)
}

fn read_config_entries_inner(
    root: &Path,
    workspace_path: &str,
    workspace_key: &str,
    relative_root: &str,
    entries: &mut ConfigSnapshot,
) -> Result<(), ConfigError> {
    let read_dir = fs::read_dir(root).map_err(|error| {
        if error.kind() == std::io::ErrorKind::NotFound {
            ConfigError::Conflict(ConfigConflict {
                workspace_path: workspace_path.to_owned(),
                relative_path: relative_root.to_owned(),
                source_key: workspace_key.to_owned(),
            })
        } else {
            ConfigError::Io(ServiceError::from(error))
        }
    })?;
    for entry in read_dir {
        let entry = entry.map_err(|error| ConfigError::Io(ServiceError::from(error)))?;
        let name = entry.file_name().to_string_lossy().into_owned();
        let relative_path = if relative_root.is_empty() {
            name
        } else {
            format!("{relative_root}/{name}")
        };
        let path = entry.path();
        let file_type = entry
            .file_type()
            .map_err(|error| ConfigError::Io(ServiceError::from(error)))?;
        if file_type.is_dir() {
            entries.insert(relative_path.clone(), ConfigEntry::Directory);
            read_config_entries_inner(
                &path,
                workspace_path,
                workspace_key,
                &relative_path,
                entries,
            )?;
        } else if file_type.is_file() {
            let content =
                fs::read(&path).map_err(|error| ConfigError::Io(ServiceError::from(error)))?;
            entries.insert(relative_path, ConfigEntry::File(content));
        } else {
            return Err(ConfigError::Conflict(ConfigConflict {
                workspace_path: workspace_path.to_owned(),
                relative_path,
                source_key: workspace_key.to_owned(),
            }));
        }
    }
    Ok(())
}

fn merge_config_dir_contents(
    workspace_path: &str,
    source_key: &str,
    source_dir: &Path,
    canonical_dir: &Path,
    relative_root: &str,
) -> Result<(), ConfigError> {
    fs::create_dir_all(canonical_dir)?;
    let entries = fs::read_dir(source_dir)?;
    for entry in entries {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().into_owned();
        let source_path = entry.path();
        let canonical_path = canonical_dir.join(&name);
        let relative_path = if relative_root.is_empty() {
            name
        } else {
            format!("{relative_root}/{name}")
        };
        let file_type = entry.file_type()?;
        if !path_exists(&canonical_path) {
            fs::rename(&source_path, &canonical_path)?;
            continue;
        }
        let canonical_metadata = fs::metadata(&canonical_path)?;
        if file_type.is_dir() && canonical_metadata.is_dir() {
            merge_config_dir_contents(
                workspace_path,
                source_key,
                &source_path,
                &canonical_path,
                &relative_path,
            )?;
            fs::remove_dir_all(&source_path)?;
            continue;
        }
        if file_type.is_file() && canonical_metadata.is_file() {
            let source_content = fs::read(&source_path)?;
            let canonical_content = fs::read(&canonical_path)?;
            if source_content != canonical_content {
                return Err(ConfigError::Conflict(ConfigConflict {
                    workspace_path: workspace_path.to_owned(),
                    relative_path,
                    source_key: source_key.to_owned(),
                }));
            }
            fs::remove_file(&source_path)?;
            continue;
        }
        return Err(ConfigError::Conflict(ConfigConflict {
            workspace_path: workspace_path.to_owned(),
            relative_path,
            source_key: source_key.to_owned(),
        }));
    }
    Ok(())
}

fn has_table(connection: &Connection, table: &str) -> bool {
    connection
        .query_row(
            "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?",
            params![table],
            |row| row.get::<_, i64>(0),
        )
        .optional()
        .ok()
        .flatten()
        .is_some()
}

fn has_column(connection: &Connection, table: &str, column: &str) -> bool {
    if !has_table(connection, table) {
        return false;
    }
    let Ok(mut statement) = connection.prepare(&format!("PRAGMA table_info({table})")) else {
        return false;
    };
    let Ok(rows) = statement.query_map([], |row| row.get::<_, String>(1)) else {
        return false;
    };
    let names: Vec<String> = rows.filter_map(Result::ok).collect();
    names.iter().any(|name| name == column)
}

fn rollback_quietly(connection: &Connection) {
    let _ = connection.execute_batch("ROLLBACK");
}

fn parse_variant_keys(raw: &str) -> Vec<String> {
    match serde_json::from_str::<Json>(raw) {
        Ok(Json::Array(items)) => items
            .into_iter()
            .filter_map(|item| match item {
                Json::String(value) => Some(value),
                _ => None,
            })
            .collect(),
        _ => Vec::new(),
    }
}

fn parse_meta_record(value: &str) -> Option<Map<String, Json>> {
    match serde_json::from_str::<Json>(value) {
        Ok(Json::Object(map)) => Some(map),
        _ => None,
    }
}

enum MetaMerge {
    Merged(String),
    IdentityConflict,
}

fn merge_task_meta_json(
    canonical: &MigrationMetaRow,
    source: &MigrationMetaRow,
    canonical_key: &str,
) -> MetaMerge {
    let mut canonical_meta = parse_meta_record(&canonical.meta_json);
    let mut source_meta = parse_meta_record(&source.meta_json);
    let fields = [
        (
            "cronAutomationId",
            &canonical.cron_automation_id,
            &source.cron_automation_id,
        ),
        (
            "offPeakTaskId",
            &canonical.off_peak_task_id,
            &source.off_peak_task_id,
        ),
        (
            "forkedFromTaskId",
            &canonical.forked_from_task_id,
            &source.forked_from_task_id,
        ),
    ];
    for (key, canonical_column, source_column) in fields {
        let canonical_value = canonical_meta
            .as_ref()
            .and_then(|meta| meta.get(key).cloned())
            .or_else(|| {
                canonical_column
                    .as_ref()
                    .map(|value| Json::String(value.clone()))
            });
        let source_value = source_meta
            .as_ref()
            .and_then(|meta| meta.get(key).cloned())
            .or_else(|| {
                source_column
                    .as_ref()
                    .map(|value| Json::String(value.clone()))
            });
        if let (Some(left), Some(right)) = (&canonical_value, &source_value) {
            if left != right {
                return MetaMerge::IdentityConflict;
            }
        }
        if let Some(meta) = canonical_meta.as_mut() {
            if let Some(value) = canonical_value {
                meta.insert(key.to_owned(), value);
            }
        }
        if let Some(meta) = source_meta.as_mut() {
            if let Some(value) = source_value {
                meta.insert(key.to_owned(), value);
            }
        }
    }
    let (Some(canonical_meta), Some(source_meta)) = (canonical_meta, source_meta) else {
        return if canonical.meta_json == source.meta_json {
            MetaMerge::Merged(canonical.meta_json.clone())
        } else {
            MetaMerge::IdentityConflict
        };
    };
    let (older, newer) = if canonical.updated_at <= source.updated_at {
        (canonical_meta, source_meta)
    } else {
        (source_meta, canonical_meta)
    };
    let mut merged = older;
    for (key, value) in newer {
        merged.insert(key, value);
    }
    if merged.contains_key("workspaceIdentity") {
        merged.insert(
            "workspaceIdentity".to_owned(),
            Json::String(canonical_key.to_owned()),
        );
    }
    MetaMerge::Merged(Json::Object(merged).to_string())
}

fn find_variants(
    connection: &Connection,
    session: Option<&Connection>,
    workspace_path: &str,
) -> ServiceResult<Vec<String>> {
    let mut variants = BTreeSet::new();
    for table in WORKSPACE_PATH_TABLES {
        if !has_table(connection, table)
            || !has_column(connection, table, "workspace_key")
            || !has_column(connection, table, "workspace_path")
        {
            continue;
        }
        let sql = format!(
            "SELECT DISTINCT workspace_key FROM {table} WHERE workspace_path = ? AND workspace_key LIKE 'remote:%'"
        );
        let mut statement = connection.prepare(&sql)?;
        let rows = statement.query_map(params![workspace_path], |row| row.get::<_, String>(0))?;
        for key in rows {
            let key = key?;
            if is_legacy_remote_key(&key) {
                variants.insert(key);
            }
        }
    }
    for table in ["task_group_workspace_bootstraps", "automation_runs"] {
        if !has_table(connection, table) || !has_column(connection, table, "workspace_key") {
            continue;
        }
        let sql = format!(
            "SELECT DISTINCT workspace_key FROM {table} WHERE workspace_key LIKE 'remote:%'"
        );
        let mut statement = connection.prepare(&sql)?;
        let rows = statement.query_map([], |row| row.get::<_, String>(0))?;
        for key in rows {
            let key = key?;
            if is_legacy_remote_key(&key)
                && parse_remote_workspace_identity(&key)
                    .map(|parsed| parsed.workspace_path == workspace_path)
                    .unwrap_or(false)
            {
                variants.insert(key);
            }
        }
    }
    if has_table(connection, "task_group_view_node_orders") {
        let mut statement = connection
            .prepare("SELECT node_key FROM task_group_view_node_orders WHERE node_type = 'task'")?;
        let rows = statement.query_map([], |row| row.get::<_, String>(0))?;
        for node_key in rows {
            let node_key = node_key?;
            if let Ok(Json::Array(parsed)) = serde_json::from_str::<Json>(&node_key) {
                if let Some(Json::String(workspace_key)) = parsed.first() {
                    if is_legacy_remote_key(workspace_key)
                        && parse_remote_workspace_identity(workspace_key)
                            .map(|parsed| parsed.workspace_path == workspace_path)
                            .unwrap_or(false)
                    {
                        variants.insert(workspace_key.clone());
                    }
                }
            }
        }
    }
    if let Some(session) = session {
        if has_table(session, "session") {
            let mut statement = session.prepare(
                "SELECT DISTINCT workspace_id FROM session \
                 WHERE (directory = ? OR path = ?) AND workspace_id LIKE 'remote:%'",
            )?;
            let rows = statement.query_map(params![workspace_path, workspace_path], |row| {
                row.get::<_, Option<String>>(0)
            })?;
            for key in rows {
                if let Some(key) = key? {
                    if is_legacy_remote_key(&key) {
                        variants.insert(key);
                    }
                }
            }
        }
    }
    Ok(variants.into_iter().collect())
}

fn has_workspace_owned_state_for_hint(
    connection: &Connection,
    service: &SourceServerWorkspaceService,
    workspace_path: &str,
    workspace_key: &str,
) -> ServiceResult<bool> {
    for table in [
        "tasks",
        "task_group_members",
        "task_group_workspace_bootstraps",
        "automations",
        "automation_runs",
        "off_peak_tasks",
    ] {
        if !has_table(connection, table) || !has_column(connection, table, "workspace_key") {
            continue;
        }
        let sql = format!("SELECT 1 FROM {table} WHERE workspace_key = ? LIMIT 1");
        let found: Option<i64> = connection
            .query_row(&sql, params![workspace_key], |row| row.get(0))
            .optional()?;
        if found.is_some() {
            return Ok(true);
        }
    }
    if has_table(connection, "task_group_view_node_orders") {
        let mut statement = connection
            .prepare("SELECT node_key FROM task_group_view_node_orders WHERE node_type = 'task'")?;
        let rows = statement.query_map([], |row| row.get::<_, String>(0))?;
        for node_key in rows {
            let node_key = node_key?;
            if let Ok(Json::Array(parsed)) = serde_json::from_str::<Json>(&node_key) {
                if parsed.first().and_then(Json::as_str) == Some(workspace_key) {
                    return Ok(true);
                }
            }
        }
    }
    let config_dir = service.session_config_dir(workspace_path, workspace_key);
    if !path_exists(&config_dir) {
        return Ok(false);
    }
    let non_empty = fs::read_dir(&config_dir)
        .map(|mut entries| entries.next().is_some())
        .unwrap_or(false);
    Ok(non_empty)
}

fn choose_canonical_key(
    connection: &Connection,
    session: Option<&Connection>,
    workspace_path: &str,
    variants: &[String],
) -> ServiceResult<String> {
    let mut activity: BTreeMap<String, i64> = variants.iter().map(|key| (key.clone(), 0)).collect();
    for table in WORKSPACE_PATH_TABLES {
        if !has_table(connection, table)
            || !has_column(connection, table, "workspace_key")
            || !has_column(connection, table, "workspace_path")
            || !has_column(connection, table, "updated_at")
        {
            continue;
        }
        let sql = format!(
            "SELECT workspace_key, MAX(updated_at) AS last_active_at FROM {table} WHERE workspace_path = ? GROUP BY workspace_key"
        );
        let mut statement = connection.prepare(&sql)?;
        let rows = statement.query_map(params![workspace_path], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
        })?;
        for row in rows {
            let (key, last_active_at) = row?;
            if let Some(existing) = activity.get_mut(&key) {
                *existing = (*existing).max(last_active_at);
            }
        }
    }
    if let Some(session) = session {
        if has_table(session, "session") {
            let mut statement = session.prepare(
                "SELECT workspace_id AS workspace_key, MAX(time_updated) AS last_active_at \
                 FROM session WHERE directory = ? OR path = ? GROUP BY workspace_id",
            )?;
            let rows = statement.query_map(params![workspace_path, workspace_path], |row| {
                Ok((
                    row.get::<_, Option<String>>(0)?,
                    row.get::<_, Option<i64>>(1)?,
                ))
            })?;
            for row in rows {
                let (key, last_active_at) = row?;
                if let (Some(key), Some(last_active_at)) = (key, last_active_at) {
                    if let Some(existing) = activity.get_mut(&key) {
                        *existing = (*existing).max(last_active_at);
                    }
                }
            }
        }
    }
    let best = variants
        .iter()
        .min_by(|left, right| {
            let left_activity = activity.get(*left).copied().unwrap_or(0);
            let right_activity = activity.get(*right).copied().unwrap_or(0);
            right_activity
                .cmp(&left_activity)
                .then_with(|| left.cmp(right))
        })
        .cloned()
        .unwrap_or_default();
    Ok(best)
}

fn load_meta_rows(
    connection: &Connection,
    key: &str,
    workspace_path: &str,
) -> ServiceResult<BTreeMap<String, MigrationMetaRow>> {
    let mut result = BTreeMap::new();
    if !has_table(connection, "tasks") {
        return Ok(result);
    }
    let mut statement = connection.prepare(
        "SELECT task_id, meta_json, updated_at, cron_automation_id, off_peak_task_id, forked_from_task_id \
         FROM tasks WHERE workspace_key = ? AND workspace_path = ?",
    )?;
    let rows = statement.query_map(params![key, workspace_path], |row| {
        Ok((
            row.get::<_, String>(0)?,
            MigrationMetaRow {
                meta_json: row.get::<_, Option<String>>(1)?.unwrap_or_default(),
                updated_at: row.get(2)?,
                cron_automation_id: row.get(3)?,
                off_peak_task_id: row.get(4)?,
                forked_from_task_id: row.get(5)?,
            },
        ))
    })?;
    for row in rows {
        let (task_id, meta) = row?;
        result.insert(task_id, meta);
    }
    Ok(result)
}

fn find_task_identity_conflicts(
    connection: &Connection,
    workspace_path: &str,
    canonical_key: &str,
    merged_keys: &[String],
) -> ServiceResult<Vec<TaskIdentityConflict>> {
    if !has_table(connection, "tasks") {
        return Ok(Vec::new());
    }
    let canonical_rows = load_meta_rows(connection, canonical_key, workspace_path)?;
    let mut merged: BTreeMap<String, MigrationMetaRow> = canonical_rows;
    let mut conflicts = Vec::new();
    for source_key in merged_keys {
        let rows = load_meta_rows(connection, source_key, workspace_path)?;
        for (task_id, row) in rows {
            let Some(target) = merged.get(&task_id).cloned() else {
                merged.insert(task_id, row);
                continue;
            };
            match merge_task_meta_json(&target, &row, canonical_key) {
                MetaMerge::IdentityConflict => {
                    conflicts.push(TaskIdentityConflict {
                        task_id,
                        source_key: source_key.clone(),
                    });
                }
                MetaMerge::Merged(meta_json) => {
                    merged.insert(
                        task_id,
                        MigrationMetaRow {
                            meta_json,
                            updated_at: target.updated_at.max(row.updated_at),
                            cron_automation_id: target
                                .cron_automation_id
                                .or(row.cron_automation_id),
                            off_peak_task_id: target.off_peak_task_id.or(row.off_peak_task_id),
                            forked_from_task_id: target
                                .forked_from_task_id
                                .or(row.forked_from_task_id),
                        },
                    );
                }
            }
        }
    }
    Ok(conflicts)
}

fn record_task_identity_conflicts(
    connection: &Connection,
    service: &SourceServerWorkspaceService,
    migration_id: Option<&str>,
    workspace_path: &str,
    canonical_key: &str,
    variants: &[String],
    conflicts: &[TaskIdentityConflict],
) -> ServiceResult<()> {
    let existing: Option<String> = match migration_id {
        Some(id) => connection
            .query_row(
                "SELECT migration_id FROM workspace_migration_ledger WHERE migration_id = ?",
                params![id],
                |row| row.get(0),
            )
            .optional()?,
        None => connection
            .query_row(
                "SELECT migration_id FROM workspace_migration_ledger \
                 WHERE path = ? AND status = 'failed' AND error = ? \
                 ORDER BY updated_at DESC, created_at DESC, rowid DESC LIMIT 1",
                params![workspace_path, WORKSPACE_TASK_IDENTITY_CONFLICT],
                |row| row.get(0),
            )
            .optional()?,
    };
    let migration_id = existing
        .clone()
        .unwrap_or_else(|| service.new_migration_id());
    let now = service.now();
    let variants_json =
        Json::Array(variants.iter().cloned().map(Json::String).collect()).to_string();
    connection.execute_batch("BEGIN IMMEDIATE")?;
    let result = (|| -> ServiceResult<()> {
        if existing.is_some() {
            connection.execute(
                "UPDATE workspace_migration_ledger SET canonical_key = ?, variant_keys_json = ?, \
                 status = 'failed', \
                 phase = CASE WHEN phase IN ('preflight', 'backups-created') THEN NULL ELSE phase END, \
                 error = ?, updated_at = ? WHERE migration_id = ?",
                params![
                    canonical_key,
                    variants_json,
                    WORKSPACE_TASK_IDENTITY_CONFLICT,
                    now,
                    migration_id
                ],
            )?;
            connection.execute(
                "DELETE FROM workspace_migration_conflicts WHERE migration_id = ?",
                params![migration_id],
            )?;
        } else {
            connection.execute(
                "INSERT INTO workspace_migration_ledger (\
                 migration_id, path, canonical_key, variant_keys_json, status, \
                 task_backup_path, session_backup_path, error, created_at, updated_at \
                 ) VALUES (?, ?, ?, ?, 'failed', '', NULL, ?, ?, ?)",
                params![
                    migration_id,
                    workspace_path,
                    canonical_key,
                    variants_json,
                    WORKSPACE_TASK_IDENTITY_CONFLICT,
                    now,
                    now
                ],
            )?;
        }
        for conflict in conflicts {
            connection.execute(
                "INSERT INTO workspace_migration_conflicts (\
                 migration_id, path, conflict_kind, conflict_key, task_id, relative_path, \
                 source_key, canonical_key, reason, created_at \
                 ) VALUES (?, ?, 'task-identity', ?, ?, NULL, ?, ?, \
                 'task-identity-metadata-conflict', ?)",
                params![
                    migration_id,
                    workspace_path,
                    conflict.task_id,
                    conflict.task_id,
                    conflict.source_key,
                    canonical_key,
                    now
                ],
            )?;
        }
        Ok(())
    })();
    if result.is_ok() {
        connection.execute_batch("COMMIT")?;
    } else {
        rollback_quietly(connection);
    }
    result
}

fn record_config_conflict(
    connection: &Connection,
    service: &SourceServerWorkspaceService,
    migration_id: Option<&str>,
    workspace_path: &str,
    canonical_key: &str,
    variants: &[String],
    conflict: &ConfigConflict,
) -> ServiceResult<()> {
    let existing: Option<String> = match migration_id {
        Some(id) => connection
            .query_row(
                "SELECT migration_id FROM workspace_migration_ledger WHERE migration_id = ?",
                params![id],
                |row| row.get(0),
            )
            .optional()?,
        None => connection
            .query_row(
                "SELECT migration_id FROM workspace_migration_ledger \
                 WHERE path = ? AND status = 'failed' AND error = ? \
                 ORDER BY updated_at DESC, created_at DESC, rowid DESC LIMIT 1",
                params![workspace_path, WORKSPACE_CONFIG_FILE_CONFLICT],
                |row| row.get(0),
            )
            .optional()?,
    };
    let migration_id = existing
        .clone()
        .unwrap_or_else(|| service.new_migration_id());
    let now = service.now();
    let variants_json =
        Json::Array(variants.iter().cloned().map(Json::String).collect()).to_string();
    connection.execute_batch("BEGIN IMMEDIATE")?;
    let result = (|| -> ServiceResult<()> {
        if existing.is_some() {
            connection.execute(
                "UPDATE workspace_migration_ledger SET canonical_key = ?, variant_keys_json = ?, \
                 status = 'failed', \
                 phase = CASE WHEN phase IN ('preflight', 'backups-created') THEN NULL ELSE phase END, \
                 error = ?, updated_at = ? WHERE migration_id = ?",
                params![
                    canonical_key,
                    variants_json,
                    WORKSPACE_CONFIG_FILE_CONFLICT,
                    now,
                    migration_id
                ],
            )?;
            connection.execute(
                "DELETE FROM workspace_migration_conflicts WHERE migration_id = ?",
                params![migration_id],
            )?;
        } else {
            connection.execute(
                "INSERT INTO workspace_migration_ledger (\
                 migration_id, path, canonical_key, variant_keys_json, status, phase, \
                 task_backup_path, session_backup_path, error, created_at, updated_at \
                 ) VALUES (?, ?, ?, ?, 'failed', NULL, '', NULL, ?, ?, ?)",
                params![
                    migration_id,
                    workspace_path,
                    canonical_key,
                    variants_json,
                    WORKSPACE_CONFIG_FILE_CONFLICT,
                    now,
                    now
                ],
            )?;
        }
        connection.execute(
            "INSERT INTO workspace_migration_conflicts (\
             migration_id, path, conflict_kind, conflict_key, task_id, relative_path, \
             source_key, canonical_key, reason, created_at \
             ) VALUES (?, ?, 'config-file', ?, NULL, ?, ?, ?, \
             'workspace-config-file-conflict', ?)",
            params![
                migration_id,
                workspace_path,
                conflict.relative_path,
                conflict.relative_path,
                conflict.source_key,
                canonical_key,
                now
            ],
        )?;
        Ok(())
    })();
    if result.is_ok() {
        connection.execute_batch("COMMIT")?;
    } else {
        rollback_quietly(connection);
    }
    result
}

fn read_active_migration(
    connection: &Connection,
    workspace_path: &str,
) -> ServiceResult<Option<ActiveMigration>> {
    let row = connection
        .query_row(
            "SELECT migration_id, canonical_key, variant_keys_json, phase, \
             task_backup_path, session_backup_path, session_db_generation \
             FROM workspace_migration_ledger \
             WHERE path = ? AND status IN ('running', 'failed') AND phase IS NOT NULL \
             ORDER BY updated_at DESC, created_at DESC, rowid DESC LIMIT 1",
            params![workspace_path],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, Option<String>>(3)?,
                    row.get::<_, Option<String>>(4)?,
                    row.get::<_, Option<String>>(5)?,
                    row.get::<_, Option<String>>(6)?,
                ))
            },
        )
        .optional()?;
    let Some((
        migration_id,
        canonical_key,
        variants_json,
        phase,
        task_backup_path,
        session_backup_path,
        session_database_generation,
    )) = row
    else {
        return Ok(None);
    };
    let phase = phase.as_deref().and_then(parse_migration_phase);
    let variants = parse_variant_keys(&variants_json);
    let Some(phase) = phase else {
        return Err(ServiceError::new(format!(
            "Invalid active Source Server migration ledger: {migration_id}"
        )));
    };
    if !variants.iter().any(|key| key == &canonical_key) {
        return Err(ServiceError::new(format!(
            "Invalid active Source Server migration ledger: {migration_id}"
        )));
    }
    Ok(Some(ActiveMigration {
        migration_id,
        canonical_key,
        variants,
        phase,
        task_backup_path: task_backup_path.unwrap_or_default(),
        session_backup_path,
        session_database_generation,
    }))
}

fn read_latest_abandoned(
    connection: &Connection,
    workspace_path: &str,
) -> ServiceResult<Option<String>> {
    let row: Option<(String, String)> = connection
        .query_row(
            "SELECT canonical_key, status FROM workspace_migration_ledger \
             WHERE path = ? ORDER BY updated_at DESC, created_at DESC, rowid DESC LIMIT 1",
            params![workspace_path],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    Ok(match row {
        Some((canonical_key, status)) if status == "abandoned" => Some(canonical_key),
        _ => None,
    })
}

fn fail_active_migration(
    connection: &Connection,
    migration_id: &str,
    error_code: &str,
    now: i64,
) -> ServiceResult<()> {
    connection.execute(
        "UPDATE workspace_migration_ledger SET status = 'failed', \
         phase = CASE WHEN phase IN ('preflight', 'backups-created') THEN NULL ELSE phase END, \
         error = ?, updated_at = ? WHERE migration_id = ?",
        params![error_code, now, migration_id],
    )?;
    Ok(())
}

fn write_alias(
    connection: &Connection,
    workspace_path: &str,
    canonical_key: &str,
    now: i64,
) -> ServiceResult<()> {
    connection.execute(
        "INSERT INTO workspace_alias (path, canonical_key, created_at, updated_at) \
         VALUES (?, ?, ?, ?) \
         ON CONFLICT(path) DO UPDATE SET canonical_key = excluded.canonical_key, updated_at = excluded.updated_at",
        params![workspace_path, canonical_key, now, now],
    )?;
    Ok(())
}

fn mark_failed_path_resolved(
    connection: &Connection,
    workspace_path: &str,
    now: i64,
) -> ServiceResult<()> {
    connection.execute(
        "UPDATE workspace_migration_ledger SET status = 'completed', error = NULL, updated_at = ? \
         WHERE path = ? AND status = 'failed'",
        params![now, workspace_path],
    )?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn write_ledger(
    connection: &Connection,
    migration_id: String,
    workspace_path: &str,
    canonical_key: &str,
    variants: &[String],
    status: &str,
    task_backup_path: &str,
    session_backup_path: Option<String>,
    session_database_generation: Option<String>,
    now: i64,
) -> ServiceResult<()> {
    let variants_json =
        Json::Array(variants.iter().cloned().map(Json::String).collect()).to_string();
    connection.execute(
        "INSERT INTO workspace_migration_ledger (\
         migration_id, path, canonical_key, variant_keys_json, status, phase, \
         task_backup_path, session_backup_path, created_at, updated_at, \
         session_db_generation \
         ) VALUES (?, ?, ?, ?, ?, 'preflight', ?, ?, ?, ?, ?)",
        params![
            migration_id,
            workspace_path,
            canonical_key,
            variants_json,
            status,
            task_backup_path,
            session_backup_path,
            now,
            now,
            session_database_generation
        ],
    )?;
    Ok(())
}

fn ensure_session_identity_table(connection: &Connection) -> ServiceResult<()> {
    connection.execute_batch(
        "CREATE TABLE IF NOT EXISTS witcode_database_identity (\
         scope TEXT PRIMARY KEY, identity TEXT NOT NULL)",
    )?;
    Ok(())
}

fn read_session_generation(connection: &Connection) -> Option<String> {
    if !has_table(connection, "witcode_database_identity") {
        return None;
    }
    let value: Option<String> = connection
        .query_row(
            "SELECT identity FROM witcode_database_identity WHERE scope = 'session' LIMIT 1",
            [],
            |row| row.get(0),
        )
        .optional()
        .ok()
        .flatten();
    value
        .map(|text| text.trim().to_owned())
        .filter(|text| !text.is_empty())
}

fn ensure_session_generation(
    connection: &Connection,
    identity: Option<String>,
) -> ServiceResult<String> {
    ensure_session_identity_table(connection)?;
    if let Some(existing) = read_session_generation(connection) {
        return Ok(existing);
    }
    let identity = identity.unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
    connection.execute(
        "INSERT INTO witcode_database_identity (scope, identity) VALUES ('session', ?)",
        params![identity],
    )?;
    Ok(identity)
}

fn has_session_database_owned_state(
    connection: &Connection,
    workspace_path: &str,
    variants: &[String],
) -> ServiceResult<bool> {
    for table in ["session", "sessions"] {
        if !has_table(connection, table) {
            continue;
        }
        let workspace_column = ["workspace_id", "workspace_key", "workspace_identity"]
            .into_iter()
            .find(|column| has_column(connection, table, column));
        let path_columns: Vec<&str> = ["directory", "path", "workspace_path"]
            .into_iter()
            .filter(|column| has_column(connection, table, column))
            .collect();
        let mut predicates: Vec<String> = Vec::new();
        let mut values: Vec<String> = Vec::new();
        if let Some(column) = workspace_column {
            if !variants.is_empty() {
                let placeholders = vec!["?"; variants.len()].join(", ");
                predicates.push(format!("{column} IN ({placeholders})"));
                values.extend(variants.iter().cloned());
            }
        }
        for column in &path_columns {
            predicates.push(format!("{column} = ?"));
            values.push(workspace_path.to_owned());
        }
        if predicates.is_empty() {
            continue;
        }
        let sql = format!(
            "SELECT 1 FROM {table} WHERE {} LIMIT 1",
            predicates.join(" OR ")
        );
        let found: Option<i64> = connection
            .query_row(&sql, params_from_iter(values.iter()), |row| row.get(0))
            .optional()?;
        if found.is_some() {
            return Ok(true);
        }
    }
    Ok(false)
}

fn adopt_legacy_session_generation(
    current: &Connection,
    workspace_path: &str,
    migration: &ActiveMigration,
) -> ServiceResult<Option<String>> {
    let Some(session_backup_path) = migration.session_backup_path.as_deref() else {
        return Ok(None);
    };
    if !path_exists(Path::new(session_backup_path)) {
        return Ok(None);
    }
    let backup = Connection::open(session_backup_path)?;
    backup.busy_timeout(std::time::Duration::from_millis(5_000))?;
    let backup_has_session = has_table(&backup, "session");
    let current_has_session = has_table(current, "session");
    if !backup_has_session || !current_has_session {
        if !backup_has_session && !current_has_session {
            return persist_adopted_session_generation(current, &backup).map(Some);
        }
        return Ok(None);
    }
    let mut statement =
        backup.prepare("SELECT id, workspace_id, directory, path, time_updated FROM session")?;
    let backup_rows: Vec<SessionBackupRow> = statement
        .query_map([], |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    if backup_rows.is_empty() {
        return if has_session_database_owned_state(current, workspace_path, &migration.variants)? {
            Ok(None)
        } else {
            persist_adopted_session_generation(current, &backup).map(Some)
        };
    }
    let merged_keys: HashSet<String> = migration
        .variants
        .iter()
        .filter(|variant| *variant != &migration.canonical_key)
        .cloned()
        .collect();
    for (id, workspace_id, directory, path, time_updated) in backup_rows {
        let current_row: Option<(Option<String>, String, Option<String>, i64)> = current
            .query_row(
                "SELECT workspace_id, directory, path, time_updated FROM session WHERE id = ?",
                params![id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .optional()?;
        let belongs_to_workspace =
            directory == workspace_path || path.as_deref() == Some(workspace_path);
        let expected_workspace_id = if belongs_to_workspace
            && has_reached_phase(&migration.phase, "session-db-merged")
            && workspace_id
                .as_ref()
                .is_some_and(|key| merged_keys.contains(key))
        {
            Some(migration.canonical_key.clone())
        } else {
            workspace_id
        };
        let Some((current_workspace_id, current_directory, current_path, current_time_updated)) =
            current_row
        else {
            return Ok(None);
        };
        if current_workspace_id != expected_workspace_id
            || current_directory != directory
            || current_path != path
            || current_time_updated < time_updated
        {
            return Ok(None);
        }
    }
    persist_adopted_session_generation(current, &backup).map(Some)
}

fn persist_adopted_session_generation(
    current: &Connection,
    backup: &Connection,
) -> ServiceResult<String> {
    let identity = uuid::Uuid::new_v4().to_string();
    ensure_session_generation(backup, Some(identity.clone()))?;
    ensure_session_generation(current, Some(identity))
}

fn ensure_database_backup(connection: &Connection, backup_path: &Path) -> ServiceResult<()> {
    if path_exists(backup_path) {
        return Ok(());
    }
    let temporary_path = PathBuf::from(format!("{}.tmp", backup_path.to_string_lossy()));
    if path_exists(&temporary_path) {
        fs::remove_file(&temporary_path)?;
    }
    if let Some(parent) = temporary_path.parent() {
        fs::create_dir_all(parent)?;
    }
    let temporary_string = temporary_path
        .to_str()
        .ok_or_else(|| ServiceError::new("Invalid backup path"))?
        .to_owned();
    connection.execute("VACUUM INTO ?1", params![temporary_string])?;
    fs::rename(&temporary_path, backup_path)?;
    Ok(())
}

fn merge_session_database(
    session: Option<&Connection>,
    workspace_path: &str,
    canonical_key: &str,
    merged_keys: &[String],
) -> Result<(), MigrationError> {
    let Some(session) = session else {
        return Ok(());
    };
    if !has_table(session, "session") || merged_keys.is_empty() {
        return Ok(());
    }
    let placeholders = vec!["?"; merged_keys.len()].join(", ");
    let sql = format!(
        "UPDATE session SET workspace_id = ? \
         WHERE workspace_id IN ({placeholders}) AND (directory = ? OR path = ?)"
    );
    let mut values: Vec<String> = vec![canonical_key.to_owned()];
    values.extend(merged_keys.iter().cloned());
    values.push(workspace_path.to_owned());
    values.push(workspace_path.to_owned());
    session.execute_batch("BEGIN IMMEDIATE")?;
    let result = session.execute(&sql, params_from_iter(values.iter()));
    match result {
        Ok(_) => {
            session.execute_batch("COMMIT")?;
            Ok(())
        }
        Err(error) => {
            rollback_quietly(session);
            Err(MigrationError::Service(error.into()))
        }
    }
}

fn merge_task_database(
    connection: &Connection,
    service: &SourceServerWorkspaceService,
    workspace_path: &str,
    canonical_key: &str,
    merged_keys: &[String],
) -> Result<(), MigrationError> {
    if !has_table(connection, "tasks") {
        return Ok(());
    }
    connection.execute_batch("BEGIN IMMEDIATE")?;
    let result = (|| -> Result<(), MigrationError> {
        let conflicts =
            find_task_identity_conflicts(connection, workspace_path, canonical_key, merged_keys)?;
        if !conflicts.is_empty() {
            return Err(MigrationError::Identity(conflicts));
        }
        let has_cli_facts = has_column(connection, "tasks", "cli_updated_at");
        for source_key in merged_keys {
            let rows: Vec<TaskRow> = {
                let sql = format!(
                    "SELECT {TASK_SELECT_COLUMNS} FROM tasks WHERE workspace_key = ? AND workspace_path = ?"
                );
                let mut statement = connection.prepare(&sql)?;
                let rows = statement
                    .query_map(params![source_key, workspace_path], task_row_from)?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                rows
            };
            for row in rows {
                let existing: Option<TaskRow> = {
                    let sql = format!(
                        "SELECT {TASK_SELECT_COLUMNS} FROM tasks WHERE workspace_key = ? AND task_id = ?"
                    );
                    let mut statement = connection.prepare(&sql)?;
                    statement
                        .query_row(params![canonical_key, row.task_id], task_row_from)
                        .optional()?
                };
                let Some(existing) = existing else {
                    let moved_meta_json = match parse_meta_record(&row.meta_json) {
                        Some(mut meta) if meta.contains_key("workspaceIdentity") => {
                            meta.insert(
                                "workspaceIdentity".to_owned(),
                                Json::String(canonical_key.to_owned()),
                            );
                            Json::Object(meta).to_string()
                        }
                        _ => row.meta_json.clone(),
                    };
                    connection.execute(
                        "UPDATE tasks SET workspace_key = ?, workspace_identity = ?, meta_json = ? \
                         WHERE workspace_key = ? AND task_id = ?",
                        params![
                            canonical_key,
                            canonical_key,
                            moved_meta_json,
                            source_key,
                            row.task_id
                        ],
                    )?;
                    continue;
                };
                let merged_meta_json = match merge_task_meta_json(
                    &existing.meta_row(),
                    &row.meta_row(),
                    canonical_key,
                ) {
                    MetaMerge::IdentityConflict => {
                        return Err(MigrationError::Identity(vec![TaskIdentityConflict {
                            task_id: row.task_id.clone(),
                            source_key: source_key.clone(),
                        }]));
                    }
                    MetaMerge::Merged(meta_json) => meta_json,
                };
                let unread_at = match (existing.unread_at, row.unread_at) {
                    (Some(left), Some(right)) => Some(left.max(right)),
                    _ => existing.unread_at.or(row.unread_at),
                };
                let merged_meta = parse_meta_record(&merged_meta_json);
                let (newer, older) = if existing.updated_at <= row.updated_at {
                    (&row, &existing)
                } else {
                    (&existing, &row)
                };
                let project = |key: &str, legacy: Option<&str>| -> Option<String> {
                    merged_meta
                        .as_ref()
                        .and_then(|meta| meta.get(key))
                        .and_then(Json::as_str)
                        .map(ToOwned::to_owned)
                        .or_else(|| legacy.map(ToOwned::to_owned))
                };
                let task_status = project(
                    "status",
                    newer
                        .task_status
                        .as_deref()
                        .or(older.task_status.as_deref()),
                );
                let provider = project(
                    "provider",
                    newer.provider.as_deref().or(older.provider.as_deref()),
                );
                let mode = project("mode", Some(newer.mode.as_str()));
                let model = project("model", newer.model.as_deref().or(older.model.as_deref()));
                let migration_source = project(
                    "migrationSource",
                    newer
                        .migration_source
                        .as_deref()
                        .or(older.migration_source.as_deref()),
                );
                let forked_from_task_id = project(
                    "forkedFromTaskId",
                    newer
                        .forked_from_task_id
                        .as_deref()
                        .or(older.forked_from_task_id.as_deref()),
                );
                let cron_automation_id = project(
                    "cronAutomationId",
                    newer
                        .cron_automation_id
                        .as_deref()
                        .or(older.cron_automation_id.as_deref()),
                );
                let off_peak_task_id = project(
                    "offPeakTaskId",
                    newer
                        .off_peak_task_id
                        .as_deref()
                        .or(older.off_peak_task_id.as_deref()),
                );
                let last_unread_at = existing
                    .last_unread_at
                    .max(row.last_unread_at)
                    .max(unread_at.unwrap_or(0));
                connection.execute(
                    "UPDATE tasks SET \
                     created_at = MIN(created_at, ?1), \
                     updated_at = MAX(updated_at, ?2), \
                     pinned = MAX(pinned, ?3), \
                     archived = MAX(archived, ?4), \
                     deleted = MAX(deleted, ?5), \
                     title = CASE WHEN title_overridden = 1 THEN title WHEN ?6 = 1 THEN ?7 ELSE title END, \
                     title_overridden = MAX(title_overridden, ?8), \
                     searchable_text = CASE WHEN searchable_text <> '' THEN searchable_text ELSE ?9 END, \
                     unread_at = ?10, \
                     last_unread_at = ?11, \
                     task_status = ?12, \
                     provider = ?13, \
                     mode = ?14, \
                     model = ?15, \
                     migration_source = ?16, \
                     forked_from_task_id = ?17, \
                     cron_automation_id = ?18, \
                     off_peak_task_id = ?19, \
                     meta_json = ?20 \
                     WHERE workspace_key = ?21 AND task_id = ?22",
                    params![
                        row.created_at,
                        row.updated_at,
                        row.pinned,
                        row.archived,
                        row.deleted,
                        row.title_overridden,
                        row.title,
                        row.title_overridden,
                        row.searchable_text,
                        unread_at,
                        last_unread_at,
                        task_status,
                        provider,
                        mode,
                        model,
                        migration_source,
                        forked_from_task_id,
                        cron_automation_id,
                        off_peak_task_id,
                        merged_meta_json,
                        canonical_key,
                        row.task_id,
                    ],
                )?;
                if has_cli_facts {
                    merge_cli_facts(connection, canonical_key, source_key, &row.task_id)?;
                }
                connection.execute(
                    "DELETE FROM tasks WHERE workspace_key = ? AND task_id = ?",
                    params![source_key, row.task_id],
                )?;
            }
            if has_table(connection, "task_group_members") {
                connection.execute(
                    "DELETE FROM task_group_members WHERE workspace_key = ?1 AND task_id IN \
                     (SELECT task_id FROM task_group_members WHERE workspace_key = ?2)",
                    params![source_key, canonical_key],
                )?;
                if has_column(connection, "task_group_members", "workspace_identity") {
                    connection.execute(
                        "UPDATE task_group_members SET workspace_key = ?, workspace_identity = ? WHERE workspace_key = ?",
                        params![canonical_key, canonical_key, source_key],
                    )?;
                } else {
                    connection.execute(
                        "UPDATE task_group_members SET workspace_key = ? WHERE workspace_key = ?",
                        params![canonical_key, source_key],
                    )?;
                }
            }
            if has_table(connection, "task_group_workspace_bootstraps") {
                let canonical_exists: Option<i64> = connection
                    .query_row(
                        "SELECT 1 FROM task_group_workspace_bootstraps WHERE workspace_key = ?",
                        params![canonical_key],
                        |row| row.get(0),
                    )
                    .optional()?;
                if canonical_exists.is_some() {
                    connection.execute(
                        "DELETE FROM task_group_workspace_bootstraps WHERE workspace_key = ?",
                        params![source_key],
                    )?;
                } else {
                    connection.execute(
                        "UPDATE task_group_workspace_bootstraps SET workspace_key = ? WHERE workspace_key = ?",
                        params![canonical_key, source_key],
                    )?;
                }
            }
            migrate_task_node_orders(connection, source_key, canonical_key)?;
            update_workspace_identity_columns(
                connection,
                "automations",
                source_key,
                canonical_key,
            )?;
            update_workspace_identity_columns(
                connection,
                "automation_runs",
                source_key,
                canonical_key,
            )?;
            cancel_conflicting_off_peak_bindings(
                connection,
                source_key,
                canonical_key,
                service.now(),
            )?;
            update_workspace_identity_columns(
                connection,
                "off_peak_tasks",
                source_key,
                canonical_key,
            )?;
        }
        Ok(())
    })();
    match result {
        Ok(()) => {
            connection.execute_batch("COMMIT")?;
            Ok(())
        }
        Err(error) => {
            rollback_quietly(connection);
            Err(error)
        }
    }
}

#[derive(Debug, Clone)]
struct TaskCliFacts {
    cli_title: Option<String>,
    cli_title_source: Option<String>,
    cli_created_at: Option<i64>,
    cli_updated_at: Option<i64>,
    cli_last_outcome: Option<String>,
    cli_deleted: Option<i64>,
    handoff_pending: i64,
}

fn merge_task_cli_facts(newer: &TaskCliFacts, older: &TaskCliFacts) -> TaskCliFacts {
    let title = if older.cli_title_source.as_deref() == Some("custom")
        && newer.cli_title_source.as_deref() != Some("custom")
    {
        older
    } else {
        newer
    };
    let created: Vec<i64> = [newer.cli_created_at, older.cli_created_at]
        .into_iter()
        .flatten()
        .collect();
    let updated: Vec<i64> = [newer.cli_updated_at, older.cli_updated_at]
        .into_iter()
        .flatten()
        .collect();
    let cli_deleted = match (newer.cli_deleted, older.cli_deleted) {
        (None, None) => None,
        (left, right) => Some(left.unwrap_or(0).max(right.unwrap_or(0))),
    };
    TaskCliFacts {
        cli_title: title.cli_title.clone(),
        cli_title_source: title.cli_title_source.clone(),
        cli_created_at: created.into_iter().min(),
        cli_updated_at: updated.into_iter().max(),
        cli_last_outcome: newer
            .cli_last_outcome
            .clone()
            .or_else(|| older.cli_last_outcome.clone()),
        cli_deleted,
        handoff_pending: newer.handoff_pending | older.handoff_pending,
    }
}

fn read_task_cli_facts(
    connection: &Connection,
    workspace_key: &str,
    task_id: &str,
) -> Result<Option<TaskCliFacts>, MigrationError> {
    let row = connection
        .query_row(
            "SELECT cli_title, cli_title_source, cli_created_at, cli_updated_at, \
             cli_last_outcome, cli_deleted, handoff_pending \
             FROM tasks WHERE workspace_key = ? AND task_id = ?",
            params![workspace_key, task_id],
            |row| {
                Ok(TaskCliFacts {
                    cli_title: row.get(0)?,
                    cli_title_source: row.get(1)?,
                    cli_created_at: row.get(2)?,
                    cli_updated_at: row.get(3)?,
                    cli_last_outcome: row.get(4)?,
                    cli_deleted: row.get(5)?,
                    handoff_pending: row.get(6)?,
                })
            },
        )
        .optional()?;
    Ok(row)
}

fn merge_cli_facts(
    connection: &Connection,
    canonical_key: &str,
    source_key: &str,
    task_id: &str,
) -> Result<(), MigrationError> {
    let canonical = read_task_cli_facts(connection, canonical_key, task_id)?;
    let source = read_task_cli_facts(connection, source_key, task_id)?;
    let (Some(canonical), Some(source)) = (canonical, source) else {
        return Ok(());
    };
    let canonical_time = canonical.cli_updated_at.unwrap_or(i64::MIN);
    let source_time = source.cli_updated_at.unwrap_or(i64::MIN);
    let facts = if canonical_time <= source_time {
        merge_task_cli_facts(&source, &canonical)
    } else {
        merge_task_cli_facts(&canonical, &source)
    };
    connection.execute(
        "UPDATE tasks SET cli_title = ?, cli_title_source = ?, cli_created_at = ?, \
         cli_updated_at = ?, cli_last_outcome = ?, cli_deleted = ?, handoff_pending = ? \
         WHERE workspace_key = ? AND task_id = ?",
        params![
            facts.cli_title,
            facts.cli_title_source,
            facts.cli_created_at,
            facts.cli_updated_at,
            facts.cli_last_outcome,
            facts.cli_deleted,
            facts.handoff_pending,
            canonical_key,
            task_id
        ],
    )?;
    Ok(())
}

fn migrate_task_node_orders(
    connection: &Connection,
    source_key: &str,
    canonical_key: &str,
) -> Result<(), MigrationError> {
    if !has_table(connection, "task_group_view_node_orders") {
        return Ok(());
    }
    let rows: Vec<String> = {
        let mut statement = connection
            .prepare("SELECT node_key FROM task_group_view_node_orders WHERE node_type = 'task'")?;
        let rows = statement
            .query_map([], |row| row.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        rows
    };
    for node_key in rows {
        let Ok(Json::Array(parsed)) = serde_json::from_str::<Json>(&node_key) else {
            continue;
        };
        if parsed.len() != 2 || parsed.first().and_then(Json::as_str) != Some(source_key) {
            continue;
        }
        let canonical_node_key = serde_json::to_string(&Json::Array(vec![
            Json::String(canonical_key.to_owned()),
            parsed[1].clone(),
        ]))
        .map_err(|error| MigrationError::Service(error.into()))?;
        let target_exists: Option<i64> = connection
            .query_row(
                "SELECT 1 FROM task_group_view_node_orders WHERE node_type = 'task' AND node_key = ?",
                params![canonical_node_key],
                |row| row.get(0),
            )
            .optional()?;
        if target_exists.is_some() {
            connection.execute(
                "DELETE FROM task_group_view_node_orders WHERE node_type = 'task' AND node_key = ?",
                params![node_key],
            )?;
        } else {
            connection.execute(
                "UPDATE task_group_view_node_orders SET node_key = ? \
                 WHERE node_type = 'task' AND node_key = ?",
                params![canonical_node_key, node_key],
            )?;
        }
    }
    Ok(())
}

fn update_workspace_identity_columns(
    connection: &Connection,
    table: &str,
    source_key: &str,
    canonical_key: &str,
) -> Result<(), MigrationError> {
    if !has_table(connection, table) || !has_column(connection, table, "workspace_key") {
        return Ok(());
    }
    if has_column(connection, table, "workspace_identity") {
        let sql = format!(
            "UPDATE {table} SET workspace_key = ?, workspace_identity = ? WHERE workspace_key = ?"
        );
        connection.execute(&sql, params![canonical_key, canonical_key, source_key])?;
    } else {
        let sql = format!("UPDATE {table} SET workspace_key = ? WHERE workspace_key = ?");
        connection.execute(&sql, params![canonical_key, source_key])?;
    }
    Ok(())
}

fn cancel_conflicting_off_peak_bindings(
    connection: &Connection,
    source_key: &str,
    target_key: &str,
    now: i64,
) -> Result<(), MigrationError> {
    if !has_table(connection, "off_peak_tasks")
        || !has_column(connection, "off_peak_tasks", "workspace_key")
        || !has_column(connection, "off_peak_tasks", "session_id")
        || !has_column(connection, "off_peak_tasks", "status")
    {
        return Ok(());
    }
    connection.execute(
        "UPDATE off_peak_tasks \
         SET status = 'cancelled', ended_at = ?1, updated_at = ?2, failure_reason = NULL, \
             schedulable = 0, claim_running = 0, claimed_at = NULL \
         WHERE workspace_key = ?3 AND session_id IS NOT NULL \
           AND status NOT IN ('completed', 'failed', 'cancelled') \
           AND EXISTS (\
             SELECT 1 FROM off_peak_tasks target \
             WHERE target.workspace_key = ?4 AND target.session_id = off_peak_tasks.session_id \
               AND target.status NOT IN ('completed', 'failed', 'cancelled')\
           )",
        params![now, now, source_key, target_key],
    )?;
    Ok(())
}

fn latest_ledger_count(connection: &Connection, status: &str) -> ServiceResult<u64> {
    let count: i64 = connection.query_row(
        "SELECT COUNT(*) FROM workspace_migration_ledger current \
         WHERE current.status = ? \
           AND NOT EXISTS (\
             SELECT 1 FROM workspace_migration_ledger newer \
             WHERE newer.path = current.path \
               AND (newer.updated_at > current.updated_at \
                 OR (newer.updated_at = current.updated_at \
                   AND (newer.created_at > current.created_at \
                     OR (newer.created_at = current.created_at \
                       AND newer.rowid > current.rowid))))\
           )",
        params![status],
        |row| row.get(0),
    )?;
    Ok(u64::try_from(count).unwrap_or(0))
}

fn read_conflicts(
    connection: &Connection,
    migration_id: &str,
) -> ServiceResult<Vec<MigrationConflict>> {
    let mut statement = connection.prepare(
        "SELECT conflict_kind, conflict_key, task_id, relative_path, source_key, \
         canonical_key, reason FROM workspace_migration_conflicts \
         WHERE migration_id = ? ORDER BY conflict_kind, conflict_key, source_key",
    )?;
    let rows = statement.query_map(params![migration_id], |row| {
        Ok(MigrationConflict {
            kind: row.get(0)?,
            key: row.get(1)?,
            task_id: row.get::<_, Option<String>>(2)?,
            relative_path: row.get::<_, Option<String>>(3)?,
            source_key: row.get(4)?,
            canonical_key: row.get(5)?,
            reason: row.get(6)?,
        })
    })?;
    let mut conflicts = Vec::new();
    for row in rows {
        let mut conflict = row?;
        conflict.task_id = conflict.task_id.filter(|value| !value.is_empty());
        conflict.relative_path = conflict.relative_path.filter(|value| !value.is_empty());
        conflicts.push(conflict);
    }
    Ok(conflicts)
}

#[derive(Debug, Clone)]
struct AbandonedBaseline {
    version: u8,
    digests: BTreeMap<String, String>,
}

fn parse_abandoned_activity(raw: &str) -> AbandonedBaseline {
    let Ok(parsed) = serde_json::from_str::<Json>(raw) else {
        return AbandonedBaseline {
            version: 1,
            digests: BTreeMap::new(),
        };
    };
    let Some(object) = parsed.as_object() else {
        return AbandonedBaseline {
            version: 1,
            digests: BTreeMap::new(),
        };
    };
    if object.get("schemaVersion").and_then(Json::as_i64) == Some(2) {
        if let Some(Json::Object(digests)) = object.get("digests") {
            return AbandonedBaseline {
                version: 2,
                digests: parse_digest_map(digests),
            };
        }
    }
    AbandonedBaseline {
        version: 1,
        digests: parse_digest_map(object),
    }
}

fn parse_digest_map(map: &Map<String, Json>) -> BTreeMap<String, String> {
    map.iter()
        .filter_map(|(key, value)| match value {
            Json::String(text) => Some((key.clone(), text.clone())),
            _ => None,
        })
        .collect()
}

#[allow(clippy::too_many_arguments)]
fn compute_variant_activity_digests(
    service: &SourceServerWorkspaceService,
    task_db: &Connection,
    session_db: Option<&Connection>,
    workspace_path: &str,
    variants: &[String],
    version: u8,
    config_snapshots: Option<&BTreeMap<String, ConfigSnapshot>>,
) -> ServiceResult<BTreeMap<String, String>> {
    let mut result = BTreeMap::new();
    let task_tables: &[&str] = if version == 1 {
        &[
            "tasks",
            "task_group_members",
            "task_group_view_node_orders",
            "automations",
            "automation_runs",
            "off_peak_tasks",
        ]
    } else {
        &[
            "tasks",
            "task_group_members",
            "task_group_workspace_bootstraps",
            "task_group_view_node_orders",
            "automations",
            "automation_runs",
            "off_peak_tasks",
        ]
    };
    let mut sorted_variants: Vec<String> = variants.to_vec();
    sorted_variants.sort();
    for variant in sorted_variants {
        let mut hash = Sha256::new();
        update_database_activity_hash(
            &mut hash,
            task_db,
            workspace_path,
            &variant,
            task_tables,
            version,
        )?;
        if let Some(session_db) = session_db {
            update_database_activity_hash(
                &mut hash,
                session_db,
                workspace_path,
                &variant,
                &["session", "sessions"],
                version,
            )?;
        }
        let entries: ConfigSnapshot =
            match config_snapshots.and_then(|snapshots| snapshots.get(&variant)) {
                Some(entries) => entries.clone(),
                None => {
                    let root = service.session_config_dir(workspace_path, &variant);
                    read_session_config_entries(&root, workspace_path, &variant)
                        .map_err(ServiceError::from)?
                }
            };
        for (relative_path, entry) in entries {
            hash.update(relative_path.as_bytes());
            match entry {
                ConfigEntry::Directory => hash.update(b"directory"),
                ConfigEntry::File(content) => {
                    hash.update(b"file");
                    hash.update(&content);
                }
            }
        }
        let digest = hash.finalize();
        result.insert(variant, hex_encode(&digest));
    }
    Ok(result)
}

fn update_database_activity_hash(
    hash: &mut Sha256,
    database: &Connection,
    workspace_path: &str,
    workspace_key: &str,
    tables: &[&str],
    version: u8,
) -> ServiceResult<()> {
    for table in tables {
        if !has_table(database, table) {
            continue;
        }
        let column = [
            "workspace_key",
            "workspace_identity",
            "workspace_id",
            "workspace_path",
            "path",
        ]
        .into_iter()
        .find(|candidate| has_column(database, table, candidate));
        let mut parameters: Vec<String> = Vec::new();
        let sql = match column {
            Some(column) => {
                parameters.push(if column == "workspace_path" || column == "path" {
                    workspace_path.to_owned()
                } else {
                    workspace_key.to_owned()
                });
                format!("SELECT * FROM {table} WHERE {column} = ?")
            }
            None => format!("SELECT * FROM {table}"),
        };
        let mut statement = database.prepare(&sql)?;
        let column_names: Vec<String> = statement
            .column_names()
            .into_iter()
            .map(ToOwned::to_owned)
            .collect();
        let mut rows = statement.query(params_from_iter(parameters.iter()))?;
        let mut normalized_rows: Vec<String> = Vec::new();
        while let Some(row) = rows.next()? {
            if version == 2 && column.is_none() && *table == "task_group_view_node_orders" {
                let node_key: Option<String> = row.get("node_key").ok();
                let matches = node_key
                    .and_then(|value| serde_json::from_str::<Json>(&value).ok())
                    .map(|parsed| match parsed {
                        Json::Array(items) => {
                            items.first().and_then(Json::as_str) == Some(workspace_key)
                        }
                        _ => false,
                    })
                    .unwrap_or(false);
                if !matches {
                    continue;
                }
            }
            let mut map = Map::new();
            for (index, name) in column_names.iter().enumerate() {
                let value = match row.get_ref(index)? {
                    ValueRef::Null => Json::Null,
                    ValueRef::Integer(value) => Json::Number(value.into()),
                    ValueRef::Real(value) => serde_json::Number::from_f64(value)
                        .map(Json::Number)
                        .unwrap_or(Json::Null),
                    ValueRef::Text(bytes) => {
                        Json::String(String::from_utf8_lossy(bytes).into_owned())
                    }
                    ValueRef::Blob(bytes) => Json::String(base64_encode(bytes)),
                };
                map.insert(name.clone(), value);
            }
            // `Map` is insertion-ordered only with `preserve_order`; sort keys
            // explicitly so the digest does not depend on column order.
            let mut sorted: Vec<(String, Json)> = map.into_iter().collect();
            sorted.sort_by(|left, right| left.0.cmp(&right.0));
            let mut sorted_map = Map::new();
            for (key, value) in sorted {
                sorted_map.insert(key, value);
            }
            normalized_rows.push(Json::Object(sorted_map).to_string());
        }
        normalized_rows.sort();
        hash.update(table.as_bytes());
        let array = format!("[{}]", normalized_rows.join(","));
        hash.update(array.as_bytes());
    }
    Ok(())
}

fn hex_encode(bytes: &[u8]) -> String {
    let mut output = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        output.push_str(&format!("{byte:02x}"));
    }
    output
}

fn base64_encode(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut output = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let first = chunk[0];
        let second = *chunk.get(1).unwrap_or(&0);
        let third = *chunk.get(2).unwrap_or(&0);
        output.push(ALPHABET[(first >> 2) as usize] as char);
        output.push(ALPHABET[(((first & 0x03) << 4) | (second >> 4)) as usize] as char);
        if chunk.len() > 1 {
            output.push(ALPHABET[(((second & 0x0f) << 2) | (third >> 6)) as usize] as char);
        } else {
            output.push('=');
        }
        if chunk.len() > 2 {
            output.push(ALPHABET[(third & 0x3f) as usize] as char);
        } else {
            output.push('=');
        }
    }
    output
}

// Keep the config-conflict error helper referenced by tests.
#[allow(dead_code)]
fn _config_conflict_service_error(workspace_path: &str, relative_path: &str) -> ServiceError {
    config_conflict_error(workspace_path, relative_path)
}

type LedgerRow = (
    String,
    String,
    String,
    String,
    String,
    Option<String>,
    String,
    Option<String>,
    Option<String>,
    i64,
    Option<i64>,
    Option<String>,
    Option<String>,
);

type SessionBackupRow = (String, Option<String>, String, Option<String>, i64);
