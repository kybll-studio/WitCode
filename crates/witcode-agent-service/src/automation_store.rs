//! Shared SQLite-backed automation store (`automations` / `automation_runs`)
//! used by both the `witcode-agent` RPC methods (`automation_methods.rs`) and
//! the tool-facing [`AutomationPort`](witcode_tools::AutomationPort)
//! implementation (`automation_port.rs`).
//!
//! The store is intentionally independent from [`crate::service::WitCodeAgentService`]
//! so it can be attached to the host tool runtime directly.
//!
//! All multi-statement operations run inside `BEGIN IMMEDIATE` transactions so
//! concurrent RPC/Cron calls cannot observe partial writes or bypass the global
//! automation limit. Connections are opened per call through
//! [`TasksIndexDatabase::open`] (idempotent migrations); connection pooling is
//! intentionally left out because the public `SqliteAutomationStore` is a cheap
//! `Clone` value created per RPC call, and a shared `Arc<Mutex<Connection>>`
//! would serialize every read while still blocking async worker threads.

use std::fmt;
use std::ops::{Deref, DerefMut};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};

use chrono::{Datelike, Days, Local, NaiveDate, TimeZone, Timelike};
use rusqlite::{params, OptionalExtension, Row, TransactionBehavior};
use serde_json::{json, Map, Value as Json};
use witcode_rpc::Error;
use witcode_storage::sqlite::tasks_index::{TasksIndexDatabase, TasksIndexOptions};

use crate::wire::{invalid_params, plain};

/// Maximum number of automations kept in the local task index (all
/// workspaces and lifecycle states count toward this global upstream limit).
pub const AUTOMATION_CREATE_LIMIT: i64 = 20;
/// Stable error code surfaced when [`AUTOMATION_CREATE_LIMIT`] is reached.
pub const AUTOMATION_CREATE_LIMIT_CODE: &str = "AUTOMATION_CREATE_LIMIT_REACHED";

/// Upstream error when creating a second automation bound to a session that
/// already belongs to a scheduled automation.
const BOUND_SESSION_CREATE_ERROR: &str = "Cannot create a scheduled task inside a session that already belongs to a scheduled task. Ask the user to start a new chat to create another scheduled task.";

const MINUTE_MS: i64 = 60_000;
const HOUR_MS: i64 = 3_600_000;
const MAX_DELAY_MINUTES: i64 = 525_600;
/// Upper bound accepted for the `intervalUnit` + `interval` carrier fields
/// (matches the shared protocol automation create/update params schemas
/// `interval` bound and the Tool carrier schema).
pub(crate) const MAX_CARRIER_INTERVAL: i64 = 200;
/// Tolerant upper bound for non-minute schedule-rule intervals (upstream
/// `assertValidAutomationScheduleRule` limits monthly to 1200 and leaves the
/// other units unbounded; this implementation bounds them for computability).
const MAX_LEGACY_SCHEDULE_INTERVAL: i64 = 1_200;
/// Monthly schedule computation follows upstream's 100-year search window.
const MAX_MONTHLY_OFFSET: i64 = 1_200;
/// Yearly computation follows upstream's 400-year bound.
const MAX_YEARLY_OFFSET: i64 = 400;
/// Stale manual-run claim recovery window (mirrors upstream `CLAIM_STALE_MS`).
const MANUAL_CLAIM_STALE_MS: i64 = CLAIM_STALE_MS;

/// Single source of truth for schedule-rule interval bounds by unit.
///
/// Minute rules may represent relative delays up to [`MAX_DELAY_MINUTES`]
/// (created via `relativeDelayMinutes`, rewritten by clients as a
/// `scheduleRule`), so they share that bound. All other units use the shared
/// schedule-rule/legacy bound ([`MAX_LEGACY_SCHEDULE_INTERVAL`]), matching
/// upstream's monthly 1200 limit.
fn max_rule_interval(unit: ScheduleUnit) -> i64 {
    match unit {
        ScheduleUnit::Minute => MAX_DELAY_MINUTES,
        _ => MAX_LEGACY_SCHEDULE_INTERVAL,
    }
}

/// Validates the shared-protocol carrier interval (`intervalUnit` + `interval`).
fn validate_carrier_interval(interval: i64) -> Result<i64, AutomationStoreError> {
    if (1..=MAX_CARRIER_INTERVAL).contains(&interval) {
        Ok(interval)
    } else {
        Err(invalid_input(
            "`interval` must be an integer between 1 and 200",
        ))
    }
}

/// Dispatch failure retry backoff (upstream `DISPATCH_RETRY_BASE_MS`).
pub const DISPATCH_RETRY_BASE_MS: i64 = 30_000;
/// Upper bound for the exponential dispatch retry backoff.
pub const DISPATCH_RETRY_CAP_MS: i64 = 15 * 60_000;
/// Maximum transient dispatch attempts before the round is escalated.
pub const DISPATCH_MAX_ATTEMPTS: i64 = 5;
/// Claim stale window for scheduled and manual runs (upstream `CLAIM_STALE_MS`).
pub const CLAIM_STALE_MS: i64 = 10 * 60_000;

/// Computes the next retry timestamp after `attempts` transient failures:
/// `now + min(BASE * 2^(attempts-1), CAP)` (upstream `computeRetryAt`).
pub fn compute_retry_at(now: i64, attempts: i64) -> i64 {
    let exponent = attempts.saturating_sub(1).clamp(0, 20) as u32;
    let delay = DISPATCH_RETRY_BASE_MS
        .saturating_mul(1_i64 << exponent)
        .min(DISPATCH_RETRY_CAP_MS);
    now.saturating_add(delay)
}

/// JSON automation object matching the upstream camelCase contract.
pub type AutomationRecord = Json;
/// JSON automation-run object matching the upstream camelCase contract.
pub type AutomationRunRecord = Json;

/// A due scheduled automation claimed by the scheduler in one atomic step.
#[derive(Debug, Clone)]
pub struct AutomationScheduledClaim {
    /// Automation record after the claim (`dispatchStatus = "claimed"`).
    pub automation: AutomationRecord,
    pub automation_id: String,
    pub workspace: AutomationWorkspace,
    /// Run id following the upstream contract `"{automationId}:{scheduledAt}"`.
    pub run_id: String,
    /// Scheduled trigger time (`next_run_at` at claim time); stable across
    /// retries so the same run row / session is reused.
    pub scheduled_at: i64,
    /// Session id the turn should run in (bound `targetTaskId` when set,
    /// otherwise the run's existing session or a fresh `sess_*` id).
    pub session_id: String,
    /// 1-based attempt number recorded on the `automation_runs` row.
    pub attempts: i64,
    /// Model selection fixed on the run row on first claim.
    pub model_selection: Option<Json>,
}

/// Identifies which single-flight claim currently owns an automation's
/// `running` lock (used by claim heartbeats and late-settlement ownership
/// checks).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AutomationClaimOwner {
    /// A scheduled claim: the shared run row is identified by `run_id` and the
    /// 1-based attempt number recorded on the `automation_runs` row.
    Scheduled { run_id: String, attempt: i64 },
    /// A manual run claim: unique per manual invocation.
    Manual { run_id: String },
}

impl AutomationClaimOwner {
    /// Run id associated with this claim.
    pub fn run_id(&self) -> &str {
        match self {
            Self::Scheduled { run_id, .. } | Self::Manual { run_id } => run_id.as_str(),
        }
    }
}

const AUTOMATION_COLUMNS: &str = "automation_id, title, cron_expr, prompt, model, provider, mode, \
thought_level, model_selection, workspace_key, workspace_path, workspace_identity, \
target_task_id, bot_delivery_target, location_kind, recurring, max_runs, end_at, schedule_rule, \
schedule_edited_by_user, run_count, scheduled_run_count, enabled, lifecycle_status, next_run_at, \
last_run_at, running, claimed_at, dispatch_status, dispatch_attempts, retry_at, last_error, \
created_at, updated_at, project_id, host_id, additional_directories";

const RUN_COLUMNS: &str = "run_id, automation_id, workspace_key, scheduled_at, trigger, \
model_selection, dispatch_status, outcome, session_id, error, attempts, created_at, updated_at";

/// Workspace scope for automation records.
///
/// `workspace_key` follows the upstream identity rule:
/// `workspace_identity?.trim() || workspace_path`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AutomationWorkspace {
    pub workspace_path: String,
    pub workspace_identity: Option<String>,
    pub workspace_key: String,
}

impl AutomationWorkspace {
    /// Builds a workspace scope, validating the path and deriving the key.
    pub fn new(
        workspace_path: impl Into<String>,
        workspace_identity: Option<String>,
    ) -> Result<Self, AutomationStoreError> {
        let workspace_path = workspace_path.into().trim().to_string();
        if workspace_path.is_empty() {
            return Err(AutomationStoreError::invalid_input(
                "workspacePath must be a non-empty string",
            ));
        }
        let workspace_identity = workspace_identity
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty());
        let workspace_key = workspace_identity
            .clone()
            .unwrap_or_else(|| workspace_path.clone());
        Ok(Self {
            workspace_path,
            workspace_identity,
            workspace_key,
        })
    }
}

/// Error class for [`AutomationStore`] operations.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AutomationStoreErrorKind {
    /// Caller supplied invalid or missing parameters.
    InvalidInput,
    /// The automation (or run) does not exist in the requested workspace.
    NotFound,
    /// The caller is not allowed to perform the operation.
    PermissionDenied,
    /// The global automation creation limit was reached.
    LimitReached,
    /// SQLite / storage failure.
    Storage,
}

/// Structured automation store failure carrying a stable kind and message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AutomationStoreError {
    kind: AutomationStoreErrorKind,
    message: String,
}

impl AutomationStoreError {
    pub fn new(kind: AutomationStoreErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
        }
    }

    pub fn invalid_input(message: impl Into<String>) -> Self {
        Self::new(AutomationStoreErrorKind::InvalidInput, message)
    }

    pub fn not_found(message: impl Into<String>) -> Self {
        Self::new(AutomationStoreErrorKind::NotFound, message)
    }

    pub fn permission_denied(message: impl Into<String>) -> Self {
        Self::new(AutomationStoreErrorKind::PermissionDenied, message)
    }

    pub fn limit_reached(message: impl Into<String>) -> Self {
        Self::new(AutomationStoreErrorKind::LimitReached, message)
    }

    pub fn storage(message: impl Into<String>) -> Self {
        Self::new(AutomationStoreErrorKind::Storage, message)
    }

    pub fn kind(&self) -> AutomationStoreErrorKind {
        self.kind
    }

    pub fn message(&self) -> &str {
        &self.message
    }

    pub fn into_message(self) -> String {
        self.message
    }

    /// Maps the failure to the RPC error shape used by the `witcode-agent`
    /// channel (keeping the existing message prefixes stable).
    pub(crate) fn into_rpc_error(self) -> Error {
        match self.kind {
            AutomationStoreErrorKind::InvalidInput => invalid_params(self.message),
            AutomationStoreErrorKind::LimitReached => {
                plain(format!("{AUTOMATION_CREATE_LIMIT_CODE}: {}", self.message))
            }
            AutomationStoreErrorKind::NotFound
            | AutomationStoreErrorKind::PermissionDenied
            | AutomationStoreErrorKind::Storage => plain(self.message),
        }
    }
}

impl fmt::Display for AutomationStoreError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for AutomationStoreError {}

/// Request to create an automation record.
#[derive(Debug, Clone)]
pub struct AutomationCreateRequest {
    pub workspace: AutomationWorkspace,
    /// Canonical record payload (`prompt`, `cronExpr`, `scheduleRule`,
    /// `relativeDelayMinutes`, `intervalUnit`, `interval`, `recurring`,
    /// `maxRuns`, `modelSelection`, ...).
    pub params: Json,
}

impl AutomationCreateRequest {
    pub fn new(workspace: AutomationWorkspace, params: Json) -> Self {
        Self { workspace, params }
    }
}

/// Request to update an automation record.
#[derive(Debug, Clone)]
pub struct AutomationUpdateRequest {
    pub workspace: AutomationWorkspace,
    pub automation_id: String,
    /// Patch payload using canonical field names (`title`, `cronExpr`,
    /// `prompt`, `scheduleRule`, `intervalUnit`, `interval`, `recurring`,
    /// `maxRuns`, ...).
    pub params: Json,
}

impl AutomationUpdateRequest {
    pub fn new(
        workspace: AutomationWorkspace,
        automation_id: impl Into<String>,
        params: Json,
    ) -> Self {
        Self {
            workspace,
            automation_id: automation_id.into(),
            params,
        }
    }
}

/// Request to delete an automation record.
///
/// Deletion is always workspace-scoped on the public RPC/store surface: a
/// missing workspace is rejected (never treated as a global delete).
#[derive(Debug, Clone)]
pub struct AutomationDeleteRequest {
    /// Required workspace scope; `None` is rejected with `InvalidInput`.
    pub workspace: Option<AutomationWorkspace>,
    pub automation_id: String,
}

impl AutomationDeleteRequest {
    /// Legacy constructor kept for API compatibility; the resulting request
    /// is rejected by [`AutomationStore::delete`] because it carries no scope.
    pub fn new(automation_id: impl Into<String>) -> Self {
        Self {
            workspace: None,
            automation_id: automation_id.into(),
        }
    }

    pub fn in_workspace(workspace: AutomationWorkspace, automation_id: impl Into<String>) -> Self {
        Self {
            workspace: Some(workspace),
            automation_id: automation_id.into(),
        }
    }
}

/// Request to conditionally pause an active automation.
#[derive(Debug, Clone)]
pub struct AutomationPauseRequest {
    pub workspace: AutomationWorkspace,
    pub automation_id: String,
}

impl AutomationPauseRequest {
    pub fn new(workspace: AutomationWorkspace, automation_id: impl Into<String>) -> Self {
        Self {
            workspace,
            automation_id: automation_id.into(),
        }
    }
}

/// Request to list automation run history.
#[derive(Debug, Clone)]
pub struct AutomationRunListRequest {
    /// Required workspace scope; `None` is rejected with `InvalidInput`.
    pub workspace: Option<AutomationWorkspace>,
    pub automation_id: String,
}

impl AutomationRunListRequest {
    /// Legacy constructor kept for API compatibility; the resulting request
    /// is rejected by [`AutomationStore::list_runs`] because it carries no scope.
    pub fn new(automation_id: impl Into<String>) -> Self {
        Self {
            workspace: None,
            automation_id: automation_id.into(),
        }
    }

    pub fn in_workspace(workspace: AutomationWorkspace, automation_id: impl Into<String>) -> Self {
        Self {
            workspace: Some(workspace),
            automation_id: automation_id.into(),
        }
    }
}

/// Storage boundary for scheduled automations.
///
/// Both the `witcode-agent` RPC methods and the tool-facing automation port go
/// through this trait so there is a single source of truth for the SQLite
/// schema, workspace scoping, and schedule calculation.
pub trait AutomationStore: Send + Sync {
    fn create(
        &self,
        request: &AutomationCreateRequest,
    ) -> Result<AutomationRecord, AutomationStoreError>;
    fn update(
        &self,
        request: &AutomationUpdateRequest,
    ) -> Result<AutomationRecord, AutomationStoreError>;
    fn delete(&self, request: &AutomationDeleteRequest) -> Result<bool, AutomationStoreError>;
    fn list(
        &self,
        workspace: &AutomationWorkspace,
    ) -> Result<Vec<AutomationRecord>, AutomationStoreError>;
    fn list_all(&self) -> Result<Vec<AutomationRecord>, AutomationStoreError>;
    /// Enables/disables an automation owned by `workspace`. Records outside
    /// the workspace are reported as not found.
    fn set_enabled(
        &self,
        workspace: &AutomationWorkspace,
        automation_id: &str,
        enabled: bool,
    ) -> Result<(), AutomationStoreError>;
    /// Manually restarts a failed (or legacy paused) automation owned by
    /// `workspace`; terminal `completed` records are left untouched.
    fn restart(
        &self,
        workspace: &AutomationWorkspace,
        automation_id: &str,
    ) -> Result<(), AutomationStoreError>;
    /// Conditionally pauses an active + enabled automation in the workspace.
    /// Returns the updated automation when the state changed, `None` when the
    /// automation is missing, belongs to another workspace, or is not active.
    fn pause(
        &self,
        request: &AutomationPauseRequest,
    ) -> Result<Option<AutomationRecord>, AutomationStoreError>;
    fn list_runs(
        &self,
        request: &AutomationRunListRequest,
    ) -> Result<Vec<AutomationRunRecord>, AutomationStoreError>;
    /// Deletes a run only when it belongs to `workspace`.
    fn delete_run(
        &self,
        workspace: &AutomationWorkspace,
        run_id: &str,
    ) -> Result<bool, AutomationStoreError>;
    /// Shared `CronCreate` binding query (mirrors upstream
    /// `automation/checkTaskBinding`): whether `target_task_id` is already the
    /// bound session of any automation in `workspace`.
    fn has_task_binding(
        &self,
        workspace: &AutomationWorkspace,
        target_task_id: &str,
    ) -> Result<bool, AutomationStoreError> {
        let _ = (workspace, target_task_id);
        Err(AutomationStoreError::storage(
            "automation store does not support task binding checks",
        ))
    }
    /// Single-flight manual run claim: inside one write transaction verifies
    /// workspace ownership, acquires the `running` lock, inserts the manual
    /// run row, and increments the cosmetic `run_count` / `last_run_at`
    /// counters without touching the schedule plan. Returns `None` when a run
    /// is already active (duplicate), or `Some(automation)` when claimed.
    fn begin_manual_run(
        &self,
        workspace: &AutomationWorkspace,
        automation_id: &str,
        run_id: &str,
        session_id: &str,
        now: i64,
    ) -> Result<Option<AutomationRecord>, AutomationStoreError> {
        let _ = (workspace, automation_id, run_id, session_id, now);
        Err(AutomationStoreError::storage(
            "automation store does not support manual runs",
        ))
    }
    /// Settles a manual run outcome and releases the single-flight `running`
    /// lock; the automation's cron/lifecycle plan is intentionally untouched.
    fn finish_manual_run(
        &self,
        workspace: &AutomationWorkspace,
        automation_id: &str,
        run_id: &str,
        session_id: &str,
        outcome: &str,
        error: Option<&str>,
    ) -> Result<(), AutomationStoreError> {
        let _ = (workspace, automation_id, run_id, session_id, outcome, error);
        Err(AutomationStoreError::storage(
            "automation store does not support manual runs",
        ))
    }
    /// Claims all due scheduled automations (`lifecycle_status = 'active'`,
    /// `enabled = 1`, `running = 0`, `next_run_at` or `retry_at` due) in one
    /// `BEGIN IMMEDIATE` transaction. Also completes records past `end_at` and
    /// reclaims stale claims. Each claim atomically flips `running` 0→1 and
    /// upserts the `automation_runs` row keyed by `"{automationId}:{scheduledAt}"`
    /// (incrementing `attempts` when the same round is retried).
    fn claim_due(&self, now: i64) -> Result<Vec<AutomationScheduledClaim>, AutomationStoreError> {
        let _ = now;
        Err(AutomationStoreError::storage(
            "automation store does not support scheduled dispatch",
        ))
    }
    /// Settles a scheduled run after a successful turn: increments
    /// `run_count` / `scheduled_run_count`, records `last_run_at`, reschedules
    /// `next_run_at` from `now`, completes exhausted / ended plans, and marks
    /// the run row `dispatched` / `succeeded`. `attempt` must match the
    /// current claim's run attempt; late settlements from a stale attempt are
    /// ignored without touching the current lock/schedule/run row.
    #[allow(clippy::too_many_arguments)]
    fn finish_scheduled_run(
        &self,
        workspace: &AutomationWorkspace,
        automation_id: &str,
        run_id: &str,
        session_id: &str,
        attempt: i64,
        now: i64,
    ) -> Result<(), AutomationStoreError> {
        let _ = (workspace, automation_id, run_id, session_id, attempt, now);
        Err(AutomationStoreError::storage(
            "automation store does not support scheduled dispatch",
        ))
    }
    /// Records a failed scheduled dispatch / turn: transient failures back off
    /// via `retry_at` (keeping `next_run_at` so the retry reuses the same run
    /// id and session) up to [`DISPATCH_MAX_ATTEMPTS`]; after the cap recurring
    /// automations skip the round and reschedule, finite ones become `failed`.
    /// Permanent failures transition directly to `failed`.
    #[allow(clippy::too_many_arguments)]
    fn fail_scheduled_run(
        &self,
        workspace: &AutomationWorkspace,
        automation_id: &str,
        run_id: &str,
        session_id: &str,
        error: Option<&str>,
        permanent: bool,
        attempt: i64,
        now: i64,
    ) -> Result<(), AutomationStoreError> {
        let _ = (
            workspace,
            automation_id,
            run_id,
            session_id,
            error,
            permanent,
            attempt,
            now,
        );
        Err(AutomationStoreError::storage(
            "automation store does not support scheduled dispatch",
        ))
    }
    /// Records a cancelled scheduled turn: releases the claim and records the
    /// run row outcome as `stopped`, applying the same transient retry/backoff
    /// escalation as a failed dispatch so the round cannot spin.
    #[allow(clippy::too_many_arguments)]
    fn cancel_scheduled_run(
        &self,
        workspace: &AutomationWorkspace,
        automation_id: &str,
        run_id: &str,
        session_id: &str,
        error: Option<&str>,
        attempt: i64,
        now: i64,
    ) -> Result<(), AutomationStoreError> {
        self.fail_scheduled_run(
            workspace,
            automation_id,
            run_id,
            session_id,
            error,
            false,
            attempt,
            now,
        )
    }
    /// Releases a claimed scheduled run without counting a failed attempt
    /// (used when the agent service/runtime is shutting down). Keeps
    /// `next_run_at` intact so the round is dispatched again after restart.
    fn release_scheduled_claim(
        &self,
        workspace: &AutomationWorkspace,
        automation_id: &str,
        run_id: &str,
        attempt: i64,
        now: i64,
    ) -> Result<bool, AutomationStoreError> {
        let _ = (workspace, automation_id, run_id, attempt, now);
        Ok(false)
    }
    /// Refreshes `claimed_at` for a still-running claim (heartbeat), so long
    /// turns are not reclaimed as stale by [`AutomationStore::claim_due`].
    /// Returns `false` when the claim is no longer owned by `owner` (stale
    /// attempt / reclaimed / deleted); no row is refreshed in that case.
    fn touch_claim(
        &self,
        workspace: &AutomationWorkspace,
        automation_id: &str,
        owner: &AutomationClaimOwner,
        now: i64,
    ) -> Result<bool, AutomationStoreError> {
        let _ = (workspace, automation_id, owner, now);
        Ok(true)
    }
    /// Recovers claims left behind by a previous process/crash on scheduler
    /// startup: marks the orphaned run failed, releases the lock, and applies
    /// transient failure accounting so repeated crashes are bounded. Returns
    /// the number of recovered claims.
    fn recover_orphaned_claims(&self, now: i64) -> Result<usize, AutomationStoreError> {
        let _ = now;
        Ok(0)
    }
}

/// SQLite implementation backed by `tasks-index.sqlite`.
///
/// The opened database (which already ran/validated migrations) is cached and
/// reused by every operation on this store instance. The scheduler keeps one
/// shared store across its lifetime, so background ticks, claim heartbeats and
/// settlements no longer reopen SQLite and re-run migration checks on every
/// call. A fresh `SqliteAutomationStore::new(path)` still opens lazily once.
#[derive(Clone)]
pub struct SqliteAutomationStore {
    db_path: PathBuf,
    cached_db: Arc<Mutex<Option<TasksIndexDatabase>>>,
}

impl fmt::Debug for SqliteAutomationStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SqliteAutomationStore")
            .field("db_path", &self.db_path)
            .field(
                "open",
                &self
                    .cached_db
                    .lock()
                    .map(|db| db.is_some())
                    .unwrap_or(false),
            )
            .finish()
    }
}

struct OpenedTasksIndexDatabase<'a> {
    guard: MutexGuard<'a, Option<TasksIndexDatabase>>,
}

impl Deref for OpenedTasksIndexDatabase<'_> {
    type Target = TasksIndexDatabase;

    fn deref(&self) -> &Self::Target {
        self.guard
            .as_ref()
            .expect("cached automation database is initialized")
    }
}

impl DerefMut for OpenedTasksIndexDatabase<'_> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.guard
            .as_mut()
            .expect("cached automation database is initialized")
    }
}

impl SqliteAutomationStore {
    pub fn new(db_path: impl Into<PathBuf>) -> Self {
        Self {
            db_path: db_path.into(),
            cached_db: Arc::new(Mutex::new(None)),
        }
    }

    pub fn db_path(&self) -> &Path {
        &self.db_path
    }

    fn open(&self) -> Result<OpenedTasksIndexDatabase<'_>, AutomationStoreError> {
        let mut guard = self
            .cached_db
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if guard.is_none() {
            let database = open_db_at(&self.db_path).map_err(|error| {
                AutomationStoreError::storage(format!(
                    "automation database is unavailable: {error}"
                ))
            })?;
            *guard = Some(database);
        }
        Ok(OpenedTasksIndexDatabase { guard })
    }
}

impl AutomationStore for SqliteAutomationStore {
    fn create(
        &self,
        request: &AutomationCreateRequest,
    ) -> Result<AutomationRecord, AutomationStoreError> {
        let params = &request.params;
        let target = &request.workspace;
        let prompt = require_non_empty_param(params, "prompt")?.to_string();
        let title_param = match params.get("title") {
            None | Some(Json::Null) => None,
            Some(Json::String(text)) => {
                let trimmed = text.trim();
                if trimmed.is_empty() {
                    None
                } else {
                    Some(trimmed.to_string())
                }
            }
            Some(_) => return Err(invalid_input("`title` must be a string")),
        };
        let title = title_param.unwrap_or_else(|| {
            prompt
                .lines()
                .next()
                .unwrap_or("Automation")
                .chars()
                .take(80)
                .collect()
        });
        let now = now_ms();

        let relative_delay = parse_optional_relative_delay(params)?;
        let (interval_unit, interval) = parse_optional_interval_params(params)?;
        let has_carrier = interval_unit.is_some();
        let direct_rule_json: Option<&Json> = match params.get("scheduleRule") {
            None | Some(Json::Null) => None,
            Some(value @ Json::Object(_)) => Some(value),
            Some(_) => return Err(invalid_input("scheduleRule must be an object or null")),
        };
        let recurring_param = strict_opt_bool(params, "recurring")?;
        let max_runs_param = parse_optional_nullable_max_runs(params)?.flatten();
        let cron_param = parse_create_cron_param(params)?;

        // A recurring automation is unbounded; combining `recurring=true` (or
        // leaving it at the default `true`) with a numeric `maxRuns` writes a
        // contradictory record that updates reject and the scheduler ignores.
        // Relative-delay and carrier branches keep their more specific errors.
        if relative_delay.is_none()
            && !has_carrier
            && recurring_param != Some(false)
            && max_runs_param.is_some()
        {
            return Err(invalid_input(
                "recurring=true cannot be combined with a numeric maxRuns",
            ));
        }

        let mut effective_recurring = recurring_param.unwrap_or(true);
        let mut effective_max_runs = max_runs_param;

        let (effective_cron, effective_rule): (Option<String>, Option<RuleSpec>) = if let Some(
            delay,
        ) =
            relative_delay
        {
            if has_carrier {
                return Err(invalid_input(
                    "intervalUnit is a recurring carrier and cannot combine with a relative delayMinutes",
                ));
            }
            if direct_rule_json.is_some() {
                return Err(invalid_input(
                    "cannot combine a relative delay with scheduleRule",
                ));
            }
            if recurring_param == Some(true) {
                return Err(invalid_input(
                    "a relative delay creates a one-shot automation and cannot use recurring=true",
                ));
            }
            if max_runs_param.is_some() {
                return Err(invalid_input(
                    "a relative delay runs once and cannot use maxRuns",
                ));
            }
            let (cron, rule) = build_relative_delay_schedule(delay, now)?;
            effective_recurring = false;
            effective_max_runs = None;
            (Some(cron), Some(rule))
        } else if has_carrier {
            if direct_rule_json.is_some() {
                return Err(invalid_input(
                    "intervalUnit carrier cannot combine with scheduleRule",
                ));
            }
            if recurring_param == Some(false) {
                return Err(invalid_input(
                    "intervalUnit is a recurring carrier and requires recurring=true",
                ));
            }
            if max_runs_param.is_some() {
                return Err(invalid_input(
                    "intervalUnit is a recurring carrier and cannot combine with maxRuns",
                ));
            }
            let unit = interval_unit
                .ok_or_else(|| invalid_input("intervalUnit and interval must be set together"))?;
            let interval = interval
                .ok_or_else(|| invalid_input("intervalUnit and interval must be set together"))?;
            let build_cron = match &cron_param {
                Some(cron) => {
                    validate_cron_expr(cron, now)?;
                    cron.clone()
                }
                None => String::new(),
            };
            let rule = build_interval_schedule_rule(unit, interval, &build_cron, now);
            rule.validate_for_storage()?;
            let cron = if build_cron.trim().is_empty() {
                compat_cron_for_rule(&rule)
            } else {
                build_cron
            };
            validate_cron_expr(&cron, now)?;
            effective_recurring = true;
            effective_max_runs = None;
            (Some(cron), Some(rule))
        } else if let Some(rule_json) = direct_rule_json {
            let mut rule = RuleSpec::from_json_strict(rule_json)?;
            rule.anchor_at = now;
            rule.validate_for_storage()?;
            let cron = match &cron_param {
                Some(cron) => {
                    validate_cron_expr(cron, now)?;
                    cron.clone()
                }
                None => compat_cron_for_rule(&rule),
            };
            validate_cron_expr(&cron, now)?;
            (Some(cron), Some(rule))
        } else {
            let Some(cron) = cron_param else {
                return Err(invalid_input(
                    "cronExpr, scheduleRule or relativeDelayMinutes is required",
                ));
            };
            validate_cron_expr(&cron, now)?;
            let inferred = infer_minute_interval_rule(&cron, now);
            if let Some(rule) = &inferred {
                rule.validate_for_storage()?;
            }
            (Some(cron), inferred)
        };

        let effective_cron = effective_cron.unwrap_or_default();
        let next_run_at = match &effective_rule {
            Some(rule) => compute_rule_next_run_at(rule, now)
                .ok_or_else(|| invalid_input("scheduleRule does not produce a future run time"))?,
            None => next_cron_time(now, &effective_cron)
                .ok_or_else(|| invalid_input("cronExpr is not a valid 5-field cron expression"))?,
        };
        let end_at = parse_optional_nullable_end_at(params)?.flatten();
        let ended_before_first_run = end_at.is_some_and(|end| next_run_at > end);
        let (next_run_at, lifecycle_status, enabled) = if ended_before_first_run {
            (None, "completed", false)
        } else {
            (
                Some(next_run_at),
                "active",
                strict_opt_bool(params, "enabled")?.unwrap_or(true),
            )
        };
        let schedule_rule_text = match &effective_rule {
            Some(rule) => Some(serde_json::to_string(&rule.to_json()).map_err(|error| {
                AutomationStoreError::storage(format!(
                    "schedule rule serialization failed: {error}"
                ))
            })?),
            None => None,
        };
        let model_selection = match params
            .get("modelSelection")
            .filter(|value| value.is_object())
        {
            Some(value) => Some(serde_json::to_string(value).map_err(|error| {
                AutomationStoreError::storage(format!(
                    "model selection serialization failed: {error}"
                ))
            })?),
            None => None,
        };
        let mode = opt_str(params, "mode");
        let schedule_edited = strict_opt_bool(params, "scheduleEditedByUser")?.unwrap_or(false);
        let project_id = opt_str(params, "projectId");
        let host_id = opt_str(params, "hostId");
        let target_task_id = opt_non_empty_str(params, "targetTaskId");
        let additional_directories = params
            .get("additionalDirectories")
            .filter(|value| value.is_array())
            .cloned()
            .unwrap_or_else(|| json!([]));
        let additional_directories_text =
            serde_json::to_string(&additional_directories).unwrap_or_else(|_| "[]".to_string());
        let automation_id = format!("auto_{}", uuid::Uuid::new_v4().simple());

        let mut db = self.open()?;
        let conn = db.connection_mut();
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| {
                AutomationStoreError::storage(format!("automation transaction failed: {error}"))
            })?;

        if let Some(session_id) = target_task_id.as_deref() {
            let bound: Option<i64> = tx
                .query_row(
                    "SELECT 1 FROM automations WHERE workspace_key = ?1 AND target_task_id = ?2 LIMIT 1",
                    params![target.workspace_key, session_id],
                    |row| row.get(0),
                )
                .optional()
                .map_err(|error| {
                    AutomationStoreError::storage(format!("automation query failed: {error}"))
                })?;
            if bound.is_some() {
                return Err(AutomationStoreError::permission_denied(
                    BOUND_SESSION_CREATE_ERROR,
                ));
            }
        }

        // Global limit across all workspaces and lifecycle states (upstream
        // `automation-create-limit.md`); serialized by BEGIN IMMEDIATE.
        let existing: i64 = tx
            .query_row("SELECT COUNT(*) FROM automations", [], |row| row.get(0))
            .map_err(|error| {
                AutomationStoreError::storage(format!("automation query failed: {error}"))
            })?;
        if existing >= AUTOMATION_CREATE_LIMIT {
            return Err(AutomationStoreError::limit_reached(format!(
                "automation limit reached (max {AUTOMATION_CREATE_LIMIT})"
            )));
        }
        tx.execute(
            "INSERT INTO automations (\
                automation_id, title, cron_expr, prompt, mode, model_selection, workspace_key, \
                workspace_path, workspace_identity, target_task_id, location_kind, recurring, \
                max_runs, end_at, schedule_rule, schedule_edited_by_user, run_count, \
                scheduled_run_count, enabled, lifecycle_status, next_run_at, last_run_at, running, \
                dispatch_status, dispatch_attempts, created_at, updated_at, project_id, host_id, \
                additional_directories\
             ) VALUES (\
                ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, 'local', ?11, ?12, ?13, ?14, ?15, 0, 0, \
                ?16, ?17, ?18, NULL, 0, 'idle', 0, ?19, ?19, ?20, ?21, ?22\
             )",
            params![
                automation_id,
                title,
                effective_cron.trim(),
                prompt,
                mode,
                model_selection,
                target.workspace_key,
                target.workspace_path,
                target.workspace_identity,
                target_task_id,
                if effective_recurring { 1 } else { 0 },
                effective_max_runs,
                end_at,
                schedule_rule_text,
                if schedule_edited { 1 } else { 0 },
                if enabled { 1 } else { 0 },
                lifecycle_status,
                next_run_at,
                now,
                project_id,
                host_id,
                additional_directories_text,
            ],
        )
        .map_err(|error| {
            AutomationStoreError::storage(format!("automation insert failed: {error}"))
        })?;
        let created = fetch_automation(&tx, &automation_id)?
            .ok_or_else(|| AutomationStoreError::storage("automation was not persisted"))?;
        tx.commit().map_err(|error| {
            AutomationStoreError::storage(format!("automation insert failed: {error}"))
        })?;
        Ok(created)
    }

    fn update(
        &self,
        request: &AutomationUpdateRequest,
    ) -> Result<AutomationRecord, AutomationStoreError> {
        let automation_id = require_non_empty_str(request.automation_id.as_str(), "automationId")?;
        let target = &request.workspace;
        let params = &request.params;
        let now = now_ms();

        let mut db = self.open()?;
        let conn = db.connection_mut();
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| {
                AutomationStoreError::storage(format!("automation transaction failed: {error}"))
            })?;
        let existing =
            fetch_automation(&tx, automation_id)?.ok_or_else(|| not_found(automation_id))?;
        if existing.get("workspaceKey").and_then(Json::as_str)
            != Some(target.workspace_key.as_str())
        {
            return Err(not_found(automation_id));
        }
        let (scheduled_run_count, existing_schedule_rule_text): (i64, Option<String>) = tx
            .query_row(
                "SELECT scheduled_run_count, schedule_rule FROM automations WHERE automation_id = ?1",
                params![automation_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()
            .map_err(|error| {
                AutomationStoreError::storage(format!("automation query failed: {error}"))
            })?
            .ok_or_else(|| not_found(automation_id))?;
        let existing_schedule_rule_text = existing_schedule_rule_text
            .map(|text| text.trim().to_string())
            .filter(|text| !text.is_empty());
        let has_existing_rule = existing_schedule_rule_text.is_some();

        let title_param = parse_update_non_empty_string(params, "title")?;
        let prompt_param = parse_update_non_empty_string(params, "prompt")?;
        let cron_param = parse_update_cron_param(params)?;
        let schedule_rule_param: Option<Option<RuleSpec>> = match params.get("scheduleRule") {
            None => None,
            Some(Json::Null) => Some(None),
            Some(value @ Json::Object(_)) => Some(Some(RuleSpec::from_json_strict(value)?)),
            Some(_) => return Err(invalid_input("scheduleRule must be an object or null")),
        };
        let recurring_param = strict_opt_bool(params, "recurring")?;
        let max_runs_param = parse_optional_nullable_max_runs(params)?;
        let end_at_key_present = params.get("endAt").is_some();
        let end_at_param = parse_optional_nullable_end_at(params)?;
        let (interval_unit, interval) = parse_optional_interval_params(params)?;
        let has_carrier = interval_unit.is_some();
        if params
            .get("relativeDelayMinutes")
            .is_some_and(|value| !value.is_null())
        {
            return Err(invalid_input(
                "relativeDelayMinutes is only supported when creating an automation",
            ));
        }

        if has_carrier {
            if schedule_rule_param.is_some() {
                return Err(invalid_input(
                    "intervalUnit carrier cannot combine with scheduleRule",
                ));
            }
            if recurring_param == Some(false) {
                return Err(invalid_input(
                    "intervalUnit is a recurring carrier and cannot combine with recurring=false",
                ));
            }
            if matches!(max_runs_param, Some(Some(_))) {
                return Err(invalid_input(
                    "intervalUnit is a recurring carrier and cannot combine with maxRuns",
                ));
            }
        } else {
            if matches!(max_runs_param, Some(None)) && recurring_param != Some(true) {
                return Err(invalid_input(
                    "Clearing maxRuns requires recurring=true in the same update",
                ));
            }
            if recurring_param == Some(true) && matches!(max_runs_param, Some(Some(_))) {
                return Err(invalid_input(
                    "recurring=true cannot be combined with a numeric maxRuns",
                ));
            }
        }

        let existing_title = existing
            .get("title")
            .and_then(Json::as_str)
            .unwrap_or("")
            .to_string();
        let existing_prompt = existing
            .get("prompt")
            .and_then(Json::as_str)
            .unwrap_or("")
            .to_string();
        let existing_cron = existing
            .get("cronExpr")
            .and_then(Json::as_str)
            .unwrap_or("")
            .trim()
            .to_string();
        let existing_recurring = existing
            .get("recurring")
            .and_then(Json::as_bool)
            .unwrap_or(true);
        let existing_max_runs = existing.get("maxRuns").and_then(Json::as_i64);
        let existing_end_at = existing.get("endAt").and_then(Json::as_i64);
        let existing_lifecycle = existing
            .get("lifecycleStatus")
            .and_then(Json::as_str)
            .unwrap_or("active")
            .to_string();
        let existing_enabled = existing
            .get("enabled")
            .and_then(Json::as_bool)
            .unwrap_or(true);
        let existing_next = existing.get("nextRunAt").and_then(Json::as_i64);
        let existing_rule_obj: Option<&Json> = existing
            .get("scheduleRule")
            .filter(|value| value.is_object());
        let existing_dispatch_status = existing
            .get("dispatchStatus")
            .and_then(Json::as_str)
            .unwrap_or("idle")
            .to_string();
        let existing_dispatch_attempts = existing
            .get("dispatchAttempts")
            .and_then(Json::as_i64)
            .unwrap_or(0);
        let existing_retry_at = existing.get("retryAt").and_then(Json::as_i64);

        if let Some(cron) = &cron_param {
            validate_cron_expr(cron, now)?;
        }
        let cron_changed = cron_param
            .as_deref()
            .map(|cron| cron != existing_cron.as_str())
            .unwrap_or(false);
        let mut effective_cron = cron_param.clone().unwrap_or_else(|| existing_cron.clone());

        let rule_input_present = schedule_rule_param.is_some() || has_carrier;
        let mut explicit_rule: Option<Option<RuleSpec>> = None;
        if let Some(rule_opt) = &schedule_rule_param {
            explicit_rule = Some(match rule_opt {
                Some(rule) => {
                    let mut adjusted = rule.clone();
                    let existing_spec = existing_rule_obj
                        .and_then(|value| RuleSpec::from_json_tolerant(value, now));
                    let preserve_anchor = existing_spec
                        .as_ref()
                        .is_some_and(|spec| spec.definition() == adjusted.definition());
                    adjusted.anchor_at = if preserve_anchor {
                        existing_spec.map(|spec| spec.anchor_at).unwrap_or(now)
                    } else {
                        now
                    };
                    adjusted.validate_for_storage()?;
                    Some(adjusted)
                }
                None => None,
            });
        } else if has_carrier {
            let unit = interval_unit
                .ok_or_else(|| invalid_input("intervalUnit and interval must be set together"))?;
            let interval = interval
                .ok_or_else(|| invalid_input("intervalUnit and interval must be set together"))?;
            let build_cron = cron_param.clone().unwrap_or_else(|| existing_cron.clone());
            let mut rule = build_interval_schedule_rule(unit, interval, &build_cron, now);
            rule.anchor_at = now;
            rule.validate_for_storage()?;
            if effective_cron.trim().is_empty() {
                effective_cron = compat_cron_for_rule(&rule);
                validate_cron_expr(&effective_cron, now)?;
            }
            explicit_rule = Some(Some(rule));
        } else if cron_changed {
            let inferred = infer_minute_interval_rule(&effective_cron, now);
            if let Some(rule) = &inferred {
                rule.validate_for_storage()?;
            }
            explicit_rule = Some(inferred);
        }
        if effective_cron.trim().is_empty() {
            if let Some(Some(rule)) = &explicit_rule {
                effective_cron = compat_cron_for_rule(rule);
                validate_cron_expr(&effective_cron, now)?;
            }
        }

        let next_recurring = if has_carrier {
            true
        } else {
            recurring_param.unwrap_or(existing_recurring)
        };
        if next_recurring && matches!(max_runs_param, Some(Some(_))) {
            return Err(invalid_input(
                "recurring=true cannot be combined with a numeric maxRuns",
            ));
        }
        let normalized_max_runs_param: Option<Option<i64>> = if has_carrier
            || (next_recurring
                && max_runs_param.is_none()
                && (recurring_param == Some(true) || existing_max_runs.is_some()))
        {
            Some(None)
        } else {
            max_runs_param
        };
        let effective_max_runs = match normalized_max_runs_param {
            Some(value) => value,
            None => existing_max_runs,
        };

        let recompute_next = cron_changed || end_at_key_present || rule_input_present;
        let mut has_next_override = recompute_next;
        let mut override_next: Option<i64> = if recompute_next {
            Some(compute_update_next_run_at(
                now,
                &effective_cron,
                explicit_rule.as_ref(),
                existing_rule_obj,
                has_existing_rule,
            )?)
        } else {
            None
        };
        let mut lifecycle_override: Option<&'static str> = None;

        let effective_end_at = if end_at_key_present {
            end_at_param.flatten()
        } else {
            existing_end_at
        };
        let end_conflict = effective_end_at.is_some_and(|end| {
            let candidate = if has_next_override {
                override_next.or(existing_next)
            } else {
                existing_next
            };
            candidate.is_none_or(|next| next > end)
        });
        if end_conflict {
            has_next_override = true;
            override_next = None;
            lifecycle_override = Some("completed");
        } else if end_at_key_present
            && matches!(existing_lifecycle.as_str(), "completed" | "failed")
        {
            lifecycle_override = Some("active");
        }

        let recurring_block =
            has_carrier || recurring_param.is_some() || normalized_max_runs_param.is_some();
        if recurring_block {
            let limit_max_runs = match normalized_max_runs_param {
                Some(value) => value,
                None => existing_max_runs,
            };
            let reached_max = !next_recurring && scheduled_run_count >= limit_max_runs.unwrap_or(1);
            if reached_max {
                lifecycle_override = Some("completed");
            } else if matches!(existing_lifecycle.as_str(), "completed" | "failed") {
                lifecycle_override = Some("active");
                if !has_next_override {
                    override_next = Some(compute_update_next_run_at(
                        now,
                        &effective_cron,
                        explicit_rule.as_ref(),
                        existing_rule_obj,
                        has_existing_rule,
                    )?);
                    has_next_override = true;
                }
            }
        }

        let next_run_at = if has_next_override {
            override_next
        } else {
            existing_next
        };
        let lifecycle_status = lifecycle_override.unwrap_or(existing_lifecycle.as_str());
        let enabled = if lifecycle_override.is_some() {
            lifecycle_status == "active"
        } else {
            existing_enabled
        };
        let schedule_rule_text: Option<String> = match &explicit_rule {
            Some(Some(rule)) => Some(serde_json::to_string(&rule.to_json()).map_err(|error| {
                AutomationStoreError::storage(format!(
                    "schedule rule serialization failed: {error}"
                ))
            })?),
            Some(None) => None,
            None => existing_schedule_rule_text,
        };
        let title = title_param.unwrap_or(existing_title);
        let prompt = prompt_param.unwrap_or(existing_prompt);
        let mode_present = params.get("mode").is_some();
        let mode_value: Option<String> = match params.get("mode") {
            Some(Json::Null) => None,
            Some(Json::String(value)) => Some(value.clone()),
            Some(_) => existing
                .get("mode")
                .and_then(Json::as_str)
                .map(str::to_string),
            None => existing
                .get("mode")
                .and_then(Json::as_str)
                .map(str::to_string),
        };
        let model_selection_present = params.get("modelSelection").is_some();
        let model_selection_text = if model_selection_present {
            match params
                .get("modelSelection")
                .filter(|value| value.is_object())
            {
                Some(value) => Some(serde_json::to_string(value).map_err(|error| {
                    AutomationStoreError::storage(format!(
                        "model selection serialization failed: {error}"
                    ))
                })?),
                None => None,
            }
        } else {
            existing
                .get("modelSelection")
                .filter(|value| value.is_object())
                .map(|value| {
                    serde_json::to_string(value).map_err(|error| {
                        AutomationStoreError::storage(format!(
                            "model selection serialization failed: {error}"
                        ))
                    })
                })
                .transpose()?
        };
        let schedule_edited = strict_opt_bool(params, "scheduleEditedByUser")?
            .or_else(|| existing.get("scheduleEditedByUser").and_then(Json::as_bool))
            .unwrap_or(false);
        let (dispatch_status, dispatch_attempts, retry_at) = if recompute_next {
            ("idle".to_string(), 0, None)
        } else {
            (
                existing_dispatch_status,
                existing_dispatch_attempts,
                existing_retry_at,
            )
        };

        tx.execute(
            "UPDATE automations SET \
                title = ?2, \
                cron_expr = ?3, \
                prompt = ?4, \
                mode = CASE WHEN ?5 THEN ?6 ELSE mode END, \
                model_selection = CASE WHEN ?7 THEN ?8 ELSE model_selection END, \
                recurring = ?9, \
                max_runs = ?10, \
                end_at = ?11, \
                schedule_rule = ?12, \
                schedule_edited_by_user = ?13, \
                lifecycle_status = ?14, \
                enabled = ?15, \
                next_run_at = ?16, \
                dispatch_status = CASE \
                    WHEN running = 1 AND dispatch_status = 'claimed' THEN 'claimed' \
                    ELSE ?17 \
                END, \
                dispatch_attempts = CASE WHEN running = 1 THEN dispatch_attempts ELSE ?18 END, \
                retry_at = CASE WHEN running = 1 THEN retry_at ELSE ?19 END, \
                updated_at = ?20 \
             WHERE automation_id = ?1 AND workspace_key = ?21",
            params![
                automation_id,
                title,
                effective_cron.trim(),
                prompt,
                if mode_present { 1 } else { 0 },
                mode_value,
                if model_selection_present { 1 } else { 0 },
                model_selection_text,
                if next_recurring { 1 } else { 0 },
                effective_max_runs,
                effective_end_at,
                schedule_rule_text,
                if schedule_edited { 1 } else { 0 },
                lifecycle_status,
                if enabled { 1 } else { 0 },
                next_run_at,
                dispatch_status,
                dispatch_attempts,
                retry_at,
                now,
                target.workspace_key,
            ],
        )
        .map_err(|error| {
            AutomationStoreError::storage(format!("automation update failed: {error}"))
        })?;
        let updated =
            fetch_automation(&tx, automation_id)?.ok_or_else(|| not_found(automation_id))?;
        tx.commit().map_err(|error| {
            AutomationStoreError::storage(format!("automation update failed: {error}"))
        })?;
        Ok(updated)
    }

    fn delete(&self, request: &AutomationDeleteRequest) -> Result<bool, AutomationStoreError> {
        let automation_id = require_non_empty_str(request.automation_id.as_str(), "automationId")?;
        let target = request
            .workspace
            .as_ref()
            .ok_or_else(|| invalid_input("workspacePath is required"))?;
        let mut db = self.open()?;
        let conn = db.connection_mut();
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| {
                AutomationStoreError::storage(format!("automation transaction failed: {error}"))
            })?;
        let Some(existing) = fetch_automation(&tx, automation_id)? else {
            return Ok(false);
        };
        if existing.get("workspaceKey").and_then(Json::as_str)
            != Some(target.workspace_key.as_str())
        {
            return Ok(false);
        }
        tx.execute(
            "DELETE FROM automation_runs WHERE automation_id = ?1",
            params![automation_id],
        )
        .map_err(|error| {
            AutomationStoreError::storage(format!("automation delete failed: {error}"))
        })?;
        let removed = tx
            .execute(
                "DELETE FROM automations WHERE automation_id = ?1 AND workspace_key = ?2",
                params![automation_id, target.workspace_key],
            )
            .map_err(|error| {
                AutomationStoreError::storage(format!("automation delete failed: {error}"))
            })?;
        tx.commit().map_err(|error| {
            AutomationStoreError::storage(format!("automation delete failed: {error}"))
        })?;
        Ok(removed > 0)
    }

    fn list(
        &self,
        workspace: &AutomationWorkspace,
    ) -> Result<Vec<AutomationRecord>, AutomationStoreError> {
        let db = self.open()?;
        list_rows(
            db.connection(),
            &format!(
                "SELECT {AUTOMATION_COLUMNS} FROM automations WHERE workspace_key = ?1 \
                 ORDER BY created_at DESC, automation_id DESC"
            ),
            &[&workspace.workspace_key],
        )
    }

    fn list_all(&self) -> Result<Vec<AutomationRecord>, AutomationStoreError> {
        let db = self.open()?;
        list_rows(
            db.connection(),
            &format!(
                "SELECT {AUTOMATION_COLUMNS} FROM automations \
                 ORDER BY created_at DESC, automation_id DESC"
            ),
            &[],
        )
    }

    fn set_enabled(
        &self,
        workspace: &AutomationWorkspace,
        automation_id: &str,
        enabled: bool,
    ) -> Result<(), AutomationStoreError> {
        let automation_id = require_non_empty_str(automation_id, "automationId")?;
        let mut db = self.open()?;
        let conn = db.connection_mut();
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| {
                AutomationStoreError::storage(format!("automation transaction failed: {error}"))
            })?;
        let existing =
            fetch_automation(&tx, automation_id)?.ok_or_else(|| not_found(automation_id))?;
        if existing.get("workspaceKey").and_then(Json::as_str)
            != Some(workspace.workspace_key.as_str())
        {
            return Err(not_found(automation_id));
        }
        let now = now_ms();
        let next_run_at = if enabled {
            Some(compute_record_next_run_at(&existing, now)?)
        } else {
            None
        };
        let lifecycle_status = if enabled { "active" } else { "paused" };
        // Re-enabling starts a fresh dispatch cycle: old retry backoff and
        // failure counters from a previous round must not leak into the new
        // schedule (otherwise the automation fires early or inherits failures).
        // While a scheduled turn is in flight keep its claim markers intact so
        // the late settlement still owns the lock.
        tx.execute(
            "UPDATE automations SET enabled = ?2, lifecycle_status = ?3, next_run_at = ?4, \
                dispatch_status = CASE \
                    WHEN running = 1 AND dispatch_status = 'claimed' THEN 'claimed' \
                    ELSE 'idle' \
                END, \
                dispatch_attempts = CASE WHEN running = 1 THEN dispatch_attempts ELSE 0 END, \
                retry_at = CASE WHEN running = 1 THEN retry_at ELSE NULL END, \
                last_error = CASE \
                    WHEN running = 1 THEN last_error \
                    WHEN ?2 = 1 THEN NULL \
                    ELSE last_error \
                END, \
                updated_at = ?5 WHERE automation_id = ?1 AND workspace_key = ?6",
            params![
                automation_id,
                if enabled { 1 } else { 0 },
                lifecycle_status,
                next_run_at,
                now,
                workspace.workspace_key,
            ],
        )
        .map_err(|error| {
            AutomationStoreError::storage(format!("automation update failed: {error}"))
        })?;
        tx.commit().map_err(|error| {
            AutomationStoreError::storage(format!("automation update failed: {error}"))
        })?;
        Ok(())
    }

    fn restart(
        &self,
        workspace: &AutomationWorkspace,
        automation_id: &str,
    ) -> Result<(), AutomationStoreError> {
        let automation_id = require_non_empty_str(automation_id, "automationId")?;
        let mut db = self.open()?;
        let conn = db.connection_mut();
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| {
                AutomationStoreError::storage(format!("automation transaction failed: {error}"))
            })?;
        let existing =
            fetch_automation(&tx, automation_id)?.ok_or_else(|| not_found(automation_id))?;
        if existing.get("workspaceKey").and_then(Json::as_str)
            != Some(workspace.workspace_key.as_str())
        {
            return Err(not_found(automation_id));
        }
        let lifecycle = existing
            .get("lifecycleStatus")
            .and_then(Json::as_str)
            .unwrap_or("active");
        // Upstream restart only recovers `failed` automations; `completed` is a
        // terminal exhausted plan and must never be revived here. `paused`
        // keeps the historical RPC resume behaviour exercised by existing
        // callers (`service_groups`), while `active` is a no-op.
        if lifecycle != "failed" && lifecycle != "paused" {
            return Ok(());
        }
        // Never reset an in-flight claim while the automation is paused with a
        // running turn: the turn still owns the `running` lock and must settle
        // through its own finish/fail path. (A stale `failed` row with a
        // leftover `running=1` flag from an old crash is still restartable.)
        let running: i64 = tx
            .query_row(
                "SELECT running FROM automations WHERE automation_id = ?1 AND workspace_key = ?2",
                params![automation_id, workspace.workspace_key],
                |row| row.get(0),
            )
            .optional()
            .map_err(|error| {
                AutomationStoreError::storage(format!("automation query failed: {error}"))
            })?
            .unwrap_or(0);
        if running != 0 && lifecycle == "paused" {
            return Ok(());
        }
        let now = now_ms();
        let next_run_at = compute_record_next_run_at(&existing, now)?;
        tx.execute(
            "UPDATE automations SET lifecycle_status = 'active', enabled = 1, \
                run_count = 0, scheduled_run_count = 0, dispatch_attempts = 0, retry_at = NULL, \
                dispatch_status = 'idle', running = 0, claimed_at = NULL, next_run_at = ?2, \
                last_error = NULL, updated_at = ?3 \
             WHERE automation_id = ?1 AND workspace_key = ?4",
            params![
                automation_id,
                Some(next_run_at),
                now,
                workspace.workspace_key,
            ],
        )
        .map_err(|error| {
            AutomationStoreError::storage(format!("automation restart failed: {error}"))
        })?;
        tx.commit().map_err(|error| {
            AutomationStoreError::storage(format!("automation restart failed: {error}"))
        })?;
        Ok(())
    }

    fn pause(
        &self,
        request: &AutomationPauseRequest,
    ) -> Result<Option<AutomationRecord>, AutomationStoreError> {
        let automation_id = require_non_empty_str(request.automation_id.as_str(), "automationId")?;
        let mut db = self.open()?;
        let conn = db.connection_mut();
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| {
                AutomationStoreError::storage(format!("automation transaction failed: {error}"))
            })?;
        let now = now_ms();
        // Conditional pause: only active + enabled records in the caller's
        // workspace change state. Terminal or paused records are untouched
        // (upstream `AutomationService.pause` semantics).
        let changed = tx
            .execute(
                "UPDATE automations SET enabled = 0, lifecycle_status = 'paused', \
                    dispatch_status = CASE WHEN running = 1 THEN dispatch_status ELSE 'idle' END, \
                    dispatch_attempts = CASE WHEN running = 1 THEN dispatch_attempts ELSE 0 END, \
                    retry_at = CASE WHEN running = 1 THEN retry_at ELSE NULL END, \
                    updated_at = ?3 \
                 WHERE automation_id = ?1 AND workspace_key = ?2 \
                   AND lifecycle_status = 'active' AND enabled = 1",
                params![automation_id, request.workspace.workspace_key, now],
            )
            .map_err(|error| {
                AutomationStoreError::storage(format!("automation update failed: {error}"))
            })?;
        if changed == 0 {
            return Ok(None);
        }
        let updated = fetch_automation(&tx, automation_id)?.ok_or_else(|| {
            AutomationStoreError::storage(format!("Automation not found: {automation_id}"))
        })?;
        tx.commit().map_err(|error| {
            AutomationStoreError::storage(format!("automation update failed: {error}"))
        })?;
        Ok(Some(updated))
    }

    fn list_runs(
        &self,
        request: &AutomationRunListRequest,
    ) -> Result<Vec<AutomationRunRecord>, AutomationStoreError> {
        let automation_id = require_non_empty_str(request.automation_id.as_str(), "automationId")?;
        let target = request
            .workspace
            .as_ref()
            .ok_or_else(|| invalid_input("workspacePath is required"))?;
        let db = self.open()?;
        let conn = db.connection();
        let existing =
            fetch_automation(conn, automation_id)?.ok_or_else(|| not_found(automation_id))?;
        if existing.get("workspaceKey").and_then(Json::as_str)
            != Some(target.workspace_key.as_str())
        {
            return Err(not_found(automation_id));
        }
        let mut statement = conn
            .prepare(&format!(
                "SELECT {RUN_COLUMNS} FROM automation_runs \
                 WHERE automation_id = ?1 AND workspace_key = ?2 \
                 ORDER BY created_at DESC, run_id DESC LIMIT 50"
            ))
            .map_err(|error| {
                AutomationStoreError::storage(format!("automation runs query failed: {error}"))
            })?;
        let rows = statement
            .query_map(
                params![automation_id, target.workspace_key],
                run_json_from_row,
            )
            .map_err(|error| {
                AutomationStoreError::storage(format!("automation runs query failed: {error}"))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(|error| {
                AutomationStoreError::storage(format!("automation runs query failed: {error}"))
            })?;
        Ok(rows)
    }

    fn delete_run(
        &self,
        workspace: &AutomationWorkspace,
        run_id: &str,
    ) -> Result<bool, AutomationStoreError> {
        let run_id = require_non_empty_str(run_id, "runId")?;
        let mut db = self.open()?;
        let removed = db
            .connection_mut()
            .execute(
                "DELETE FROM automation_runs WHERE run_id = ?1 AND workspace_key = ?2",
                params![run_id, workspace.workspace_key],
            )
            .map_err(|error| {
                AutomationStoreError::storage(format!("automation run delete failed: {error}"))
            })?;
        Ok(removed > 0)
    }

    fn has_task_binding(
        &self,
        workspace: &AutomationWorkspace,
        target_task_id: &str,
    ) -> Result<bool, AutomationStoreError> {
        let target_task_id = require_non_empty_str(target_task_id, "targetTaskId")?;
        let db = self.open()?;
        let bound: Option<i64> = db
            .connection()
            .query_row(
                "SELECT 1 FROM automations WHERE workspace_key = ?1 AND target_task_id = ?2 LIMIT 1",
                params![workspace.workspace_key, target_task_id],
                |row| row.get(0),
            )
            .optional()
            .map_err(|error| {
                AutomationStoreError::storage(format!("automation query failed: {error}"))
            })?;
        Ok(bound.is_some())
    }

    fn begin_manual_run(
        &self,
        workspace: &AutomationWorkspace,
        automation_id: &str,
        run_id: &str,
        session_id: &str,
        now: i64,
    ) -> Result<Option<AutomationRecord>, AutomationStoreError> {
        let automation_id = require_non_empty_str(automation_id, "automationId")?;
        let run_id = require_non_empty_str(run_id, "runId")?;
        let session_id = require_non_empty_str(session_id, "sessionId")?;
        let mut db = self.open()?;
        let conn = db.connection_mut();
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| {
                AutomationStoreError::storage(format!("automation transaction failed: {error}"))
            })?;
        let existing =
            fetch_automation(&tx, automation_id)?.ok_or_else(|| not_found(automation_id))?;
        if existing.get("workspaceKey").and_then(Json::as_str)
            != Some(workspace.workspace_key.as_str())
        {
            return Err(not_found(automation_id));
        }
        // Reclaim a stale claim from a crashed holder (upstream CLAIM_STALE_MS)
        // in a way that invalidates the old owner's late settlements.
        let stale_before = now.saturating_sub(MANUAL_CLAIM_STALE_MS);
        let stale_claimed: Option<i64> = tx
            .query_row(
                "SELECT 1 FROM automations WHERE automation_id = ?1 AND workspace_key = ?2 \
                   AND running = 1 AND (claimed_at IS NULL OR claimed_at <= ?3)",
                params![automation_id, workspace.workspace_key, stale_before],
                |row| row.get(0),
            )
            .optional()
            .map_err(|error| {
                AutomationStoreError::storage(format!("automation query failed: {error}"))
            })?;
        if stale_claimed.is_some() {
            reclaim_stale_automation(
                &tx,
                automation_id,
                workspace.workspace_key.as_str(),
                now,
                "automation claim expired before manual run",
                false,
            )?;
        }
        let claimed = tx
            .execute(
                "UPDATE automations SET running = 1, claimed_at = ?3, updated_at = ?3, \
                    dispatch_status = CASE \
                        WHEN dispatch_status = 'claimed' THEN 'idle' \
                        ELSE dispatch_status \
                    END \
                 WHERE automation_id = ?1 AND workspace_key = ?2 AND running = 0",
                params![automation_id, workspace.workspace_key, now],
            )
            .map_err(|error| {
                AutomationStoreError::storage(format!("automation update failed: {error}"))
            })?;
        if claimed != 1 {
            return Ok(None);
        }
        let selection_text = existing
            .get("modelSelection")
            .filter(|value| value.is_object())
            .map(|value| {
                serde_json::to_string(value).map_err(|error| {
                    AutomationStoreError::storage(format!(
                        "model selection serialization failed: {error}"
                    ))
                })
            })
            .transpose()?;
        // Resume the automation's bound session when present; otherwise use
        // the caller-provided fresh session id.
        let bound_session = existing
            .get("targetTaskId")
            .and_then(Json::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty());
        let effective_session = bound_session.unwrap_or(session_id);
        tx.execute(
            "INSERT INTO automation_runs (\
                run_id, automation_id, workspace_key, scheduled_at, trigger, model_selection, \
                dispatch_status, outcome, session_id, error, attempts, created_at, updated_at\
             ) VALUES (?1, ?2, ?3, ?4, 'manual', ?5, 'dispatched', 'running', ?6, NULL, 1, ?4, ?4)",
            params![
                run_id,
                automation_id,
                workspace.workspace_key,
                now,
                selection_text,
                effective_session,
            ],
        )
        .map_err(|error| {
            AutomationStoreError::storage(format!("automation run insert failed: {error}"))
        })?;
        tx.execute(
            "UPDATE automations SET run_count = run_count + 1, last_run_at = ?3, updated_at = ?3 \
             WHERE automation_id = ?1 AND workspace_key = ?2",
            params![automation_id, workspace.workspace_key, now],
        )
        .map_err(|error| {
            AutomationStoreError::storage(format!("automation update failed: {error}"))
        })?;
        let updated = fetch_automation(&tx, automation_id)?
            .ok_or_else(|| AutomationStoreError::storage("automation was not persisted"))?;
        tx.commit().map_err(|error| {
            AutomationStoreError::storage(format!("automation update failed: {error}"))
        })?;
        Ok(Some(updated))
    }

    fn finish_manual_run(
        &self,
        workspace: &AutomationWorkspace,
        automation_id: &str,
        run_id: &str,
        session_id: &str,
        outcome: &str,
        error: Option<&str>,
    ) -> Result<(), AutomationStoreError> {
        let automation_id = require_non_empty_str(automation_id, "automationId")?;
        let run_id = require_non_empty_str(run_id, "runId")?;
        let session_id = require_non_empty_str(session_id, "sessionId")?;
        let mut db = self.open()?;
        let conn = db.connection_mut();
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| {
                AutomationStoreError::storage(format!("automation transaction failed: {error}"))
            })?;
        let now = now_ms();
        // Ownership: this run row must still be the active manual claim and the
        // automation's lock must still belong to a manual run (not a scheduled
        // claim). Late settlements from a reclaimed attempt are ignored.
        if !manual_claim_current(&tx, &workspace.workspace_key, automation_id, run_id)? {
            tracing::warn!(
                automation_id,
                run_id,
                "ignoring stale manual run settlement"
            );
            return Ok(());
        }
        let updated_run = tx
            .execute(
                "UPDATE automation_runs SET outcome = ?2, session_id = ?3, error = ?4, updated_at = ?5 \
                 WHERE run_id = ?1 AND automation_id = ?6 AND workspace_key = ?7 \
                   AND trigger = 'manual' AND outcome = 'running'",
                params![
                    run_id,
                    outcome,
                    session_id,
                    error,
                    now,
                    automation_id,
                    workspace.workspace_key,
                ],
            )
            .map_err(|error| {
                AutomationStoreError::storage(format!("automation update failed: {error}"))
            })?;
        if updated_run == 0 {
            tracing::warn!(
                automation_id,
                run_id,
                "ignoring stale manual run settlement"
            );
            return Ok(());
        }
        // Only release the single-flight lock; manual runs never mutate the
        // automation's schedule plan / lifecycle (upstream `releaseManualClaim`).
        tx.execute(
            "UPDATE automations SET running = 0, claimed_at = NULL, updated_at = ?3 \
             WHERE automation_id = ?1 AND workspace_key = ?2 AND running = 1 \
               AND dispatch_status <> 'claimed'",
            params![automation_id, workspace.workspace_key, now],
        )
        .map_err(|error| {
            AutomationStoreError::storage(format!("automation update failed: {error}"))
        })?;
        tx.commit().map_err(|error| {
            AutomationStoreError::storage(format!("automation update failed: {error}"))
        })?;
        Ok(())
    }

    fn claim_due(&self, now: i64) -> Result<Vec<AutomationScheduledClaim>, AutomationStoreError> {
        let mut db = self.open()?;
        let conn = db.connection_mut();
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| {
                AutomationStoreError::storage(format!("automation transaction failed: {error}"))
            })?;
        // `end_at` is the plan boundary: expired automations become terminal
        // before any cron/retry claim can observe them (upstream `claimDue`).
        // In-flight turns keep their `running`/`claimed_at` lock and claim
        // marker so the settlement path still owns the lock and single-flight
        // is not broken (a manual run must not start concurrently).
        tx.execute(
            "UPDATE automations SET lifecycle_status = 'completed', enabled = 0, \
                next_run_at = NULL, retry_at = NULL, updated_at = ?1 \
             WHERE enabled = 1 AND end_at IS NOT NULL AND end_at < ?1",
            params![now],
        )
        .map_err(|error| storage_err("automation update failed", error))?;
        // Reclaim stale claims left behind by a crashed or stalled holder.
        // The old run is settled as failed (or escalated after repeated
        // crashes) and the old owner's attempt identity becomes invalid.
        let stale_before = now.saturating_sub(CLAIM_STALE_MS);
        let stale_ids: Vec<String> = {
            let mut stmt = tx
                .prepare(
                    "SELECT automation_id FROM automations \
                     WHERE running = 1 AND (claimed_at IS NULL OR claimed_at <= ?1)",
                )
                .map_err(|error| storage_err("automation query failed", error))?;
            let rows = stmt
                .query_map(params![stale_before], |row| row.get::<_, String>(0))
                .map_err(|error| storage_err("automation query failed", error))?
                .collect::<rusqlite::Result<Vec<_>>>()
                .map_err(|error| storage_err("automation query failed", error))?;
            rows
        };
        for automation_id in stale_ids {
            let existing = fetch_automation(&tx, &automation_id)?;
            let workspace_key = existing
                .as_ref()
                .and_then(|row| row.get("workspaceKey"))
                .and_then(Json::as_str)
                .unwrap_or("");
            if workspace_key.is_empty() {
                continue;
            }
            reclaim_stale_automation(
                &tx,
                &automation_id,
                workspace_key,
                now,
                "automation claim expired before settlement",
                true,
            )?;
        }
        // Repair malformed `active` rows that have no next/retry time (for
        // example produced by an older conflicting update): compute a future
        // run from the stored schedule, or quarantine them as failed so they
        // are never silently ignored forever.
        let missing_next = list_rows(
            &tx,
            &format!(
                "SELECT {AUTOMATION_COLUMNS} FROM automations \
                 WHERE lifecycle_status = 'active' AND enabled = 1 AND running = 0 \
                   AND next_run_at IS NULL"
            ),
            &[],
        )?;
        for row in missing_next {
            let Some(automation_id) = row
                .get("automationId")
                .and_then(Json::as_str)
                .map(str::to_string)
            else {
                continue;
            };
            match compute_record_next_run_at(&row, now) {
                Ok(next_run_at) => {
                    tracing::warn!(
                        automation_id = %automation_id,
                        next_run_at,
                        "repaired active automation with a missing next run time"
                    );
                    tx.execute(
                        "UPDATE automations SET next_run_at = ?2, updated_at = ?3 \
                         WHERE automation_id = ?1 AND next_run_at IS NULL",
                        params![automation_id, next_run_at, now],
                    )
                    .map_err(|error| storage_err("automation update failed", error))?;
                }
                Err(error) => {
                    tracing::warn!(
                        automation_id = %automation_id,
                        error = %error.message(),
                        "quarantining active automation without a computable schedule"
                    );
                    quarantine_malformed_automation(&tx, &automation_id, error.message(), now)?;
                }
            }
        }
        // Due rows: active + enabled + not running. Rows in retry backoff are
        // only due via `retry_at` (ignoring the past `next_run_at`) so the
        // backoff cannot be bypassed; `next_run_at` is also kept stable so the
        // retry reuses the same run id (`automationId:scheduledAt`).
        let due_rows = list_rows(
            &tx,
            &format!(
                "SELECT {AUTOMATION_COLUMNS} FROM automations \
                 WHERE lifecycle_status = 'active' AND enabled = 1 AND running = 0 \
                   AND next_run_at IS NOT NULL \
                   AND ((retry_at IS NOT NULL AND retry_at <= ?1) \
                     OR (retry_at IS NULL AND next_run_at <= ?1)) \
                 ORDER BY next_run_at ASC, automation_id ASC"
            ),
            &[&now],
        )?;
        let mut claims = Vec::new();
        for row in due_rows {
            let Some(automation_id) = row
                .get("automationId")
                .and_then(Json::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_string)
            else {
                continue;
            };
            let workspace_path = row
                .get("workspacePath")
                .and_then(Json::as_str)
                .unwrap_or("");
            let workspace_identity = row
                .get("workspaceIdentity")
                .and_then(Json::as_str)
                .map(str::to_string);
            let Ok(workspace) = AutomationWorkspace::new(workspace_path, workspace_identity) else {
                tracing::warn!(
                    automation_id = %automation_id,
                    "quarantining due automation with invalid workspace path"
                );
                quarantine_malformed_automation(
                    &tx,
                    &automation_id,
                    "automation workspace path is invalid",
                    now,
                )?;
                continue;
            };
            if row.get("workspaceKey").and_then(Json::as_str)
                != Some(workspace.workspace_key.as_str())
            {
                tracing::warn!(
                    automation_id = %automation_id,
                    "quarantining due automation with mismatched workspace key"
                );
                quarantine_malformed_automation(
                    &tx,
                    &automation_id,
                    "automation workspace key does not match its workspace path and identity",
                    now,
                )?;
                continue;
            }
            let Some(scheduled_at) = row.get("nextRunAt").and_then(Json::as_i64) else {
                continue;
            };
            let claimed = tx
                .execute(
                    "UPDATE automations SET running = 1, claimed_at = ?2, dispatch_status = 'claimed', \
                        updated_at = ?2 \
                     WHERE automation_id = ?1 AND running = 0 AND enabled = 1 \
                       AND lifecycle_status = 'active' AND workspace_key = ?3",
                    params![automation_id, now, workspace.workspace_key],
                )
                .map_err(|error| storage_err("automation update failed", error))?;
            if claimed != 1 {
                continue;
            }
            let run_id = format!("{automation_id}:{scheduled_at}");
            let existing_run: Option<(Option<String>, i64)> = tx
                .query_row(
                    "SELECT session_id, attempts FROM automation_runs \
                     WHERE run_id = ?1 AND automation_id = ?2 AND workspace_key = ?3",
                    params![run_id, automation_id, workspace.workspace_key],
                    |run_row| Ok((run_row.get(0)?, run_row.get(1)?)),
                )
                .optional()
                .map_err(|error| storage_err("automation run query failed", error))?;
            let target_task_id = row
                .get("targetTaskId")
                .and_then(Json::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty());
            let existing_session = existing_run
                .as_ref()
                .and_then(|(session, _)| session.as_deref())
                .map(str::trim)
                .filter(|value| !value.is_empty());
            let session_id = target_task_id
                .map(str::to_string)
                .or_else(|| existing_session.map(str::to_string))
                .unwrap_or_else(|| format!("sess_{}", uuid::Uuid::new_v4().simple()));
            let attempts = existing_run
                .as_ref()
                .map(|(_, attempts)| attempts.saturating_add(1))
                .unwrap_or(1);
            let model_selection_text = row
                .get("modelSelection")
                .filter(|value| value.is_object())
                .map(|value| {
                    serde_json::to_string(value)
                        .map_err(|error| storage_err("model selection serialization failed", error))
                })
                .transpose()?;
            tx.execute(
                "INSERT INTO automation_runs (\
                    run_id, automation_id, workspace_key, scheduled_at, trigger, model_selection, \
                    dispatch_status, outcome, session_id, error, attempts, created_at, updated_at\
                 ) VALUES (?1, ?2, ?3, ?4, 'schedule', ?5, 'claimed', NULL, ?6, NULL, 1, ?7, ?7) \
                 ON CONFLICT(run_id) DO UPDATE SET \
                    dispatch_status = 'claimed', \
                    outcome = NULL, \
                    error = NULL, \
                    model_selection = COALESCE(automation_runs.model_selection, excluded.model_selection), \
                    session_id = excluded.session_id, \
                    scheduled_at = excluded.scheduled_at, \
                    attempts = attempts + 1, \
                    updated_at = excluded.updated_at",
                params![
                    run_id,
                    automation_id,
                    workspace.workspace_key,
                    scheduled_at,
                    model_selection_text,
                    session_id,
                    now,
                ],
            )
            .map_err(|error| storage_err("automation run upsert failed", error))?;
            let fixed_selection: Option<String> = tx
                .query_row(
                    "SELECT model_selection FROM automation_runs WHERE run_id = ?1",
                    params![run_id],
                    |run_row| run_row.get(0),
                )
                .optional()
                .map_err(|error| storage_err("automation run query failed", error))?
                .flatten();
            let model_selection = fixed_selection
                .as_deref()
                .and_then(|raw| serde_json::from_str::<Json>(raw).ok())
                .filter(Json::is_object);
            let automation = fetch_automation(&tx, &automation_id)?
                .ok_or_else(|| AutomationStoreError::storage("claimed automation disappeared"))?;
            claims.push(AutomationScheduledClaim {
                automation,
                automation_id,
                workspace,
                run_id,
                scheduled_at,
                session_id,
                attempts,
                model_selection,
            });
        }
        tx.commit()
            .map_err(|error| storage_err("automation transaction commit failed", error))?;
        Ok(claims)
    }

    fn finish_scheduled_run(
        &self,
        workspace: &AutomationWorkspace,
        automation_id: &str,
        run_id: &str,
        session_id: &str,
        attempt: i64,
        now: i64,
    ) -> Result<(), AutomationStoreError> {
        let automation_id = require_non_empty_str(automation_id, "automationId")?;
        let run_id = require_non_empty_str(run_id, "runId")?;
        let session_id = session_id.trim();
        let mut db = self.open()?;
        let conn = db.connection_mut();
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| {
                AutomationStoreError::storage(format!("automation transaction failed: {error}"))
            })?;
        // Late settlements from a stale attempt (reclaimed claim, newer retry
        // attempt, or a deleted automation) are ignored: they must never
        // release the current owner's lock, advance the schedule or overwrite
        // the shared run row.
        if !scheduled_claim_current(
            &tx,
            &workspace.workspace_key,
            automation_id,
            run_id,
            attempt,
        )? {
            tracing::warn!(
                automation_id,
                run_id,
                attempt,
                "ignoring stale scheduled run settlement"
            );
            return Ok(());
        }
        let existing = fetch_automation(&tx, automation_id)?.filter(|row| {
            row.get("workspaceKey").and_then(Json::as_str) == Some(workspace.workspace_key.as_str())
        });
        if let Some(existing) = existing {
            let recurring = existing
                .get("recurring")
                .and_then(Json::as_bool)
                .unwrap_or(true);
            let max_runs = existing.get("maxRuns").and_then(Json::as_i64);
            let end_at = existing.get("endAt").and_then(Json::as_i64);
            let scheduled_run_count: i64 = tx
                .query_row(
                    "SELECT scheduled_run_count FROM automations WHERE automation_id = ?1",
                    params![automation_id],
                    |row| row.get(0),
                )
                .optional()
                .map_err(|error| storage_err("automation query failed", error))?
                .unwrap_or(0);
            let scheduled_after = scheduled_run_count.saturating_add(1);
            // Finite runs complete once `scheduled_run_count` reaches
            // `max_runs` (default 1 for one-shot `recurring = false`).
            let reached_max = !recurring && scheduled_after >= max_runs.unwrap_or(1);
            let computed_next = compute_record_next_run_at(&existing, now);
            let schedule_error = computed_next
                .as_ref()
                .err()
                .map(|error| error.message().to_string());
            let next_run = computed_next.as_ref().ok().copied();
            let reached_end = matches!((next_run, end_at), (Some(next), Some(end)) if next > end);
            let completed = reached_max || reached_end || next_run.is_none();
            if let Some(schedule_error) = schedule_error {
                // The stored schedule can no longer be computed: stop
                // rescheduling and surface the failure instead of reviving.
                tx.execute(
                    "UPDATE automations SET run_count = run_count + 1, \
                        scheduled_run_count = scheduled_run_count + 1, last_run_at = ?2, \
                        dispatch_status = 'dispatched', dispatch_attempts = 0, retry_at = NULL, \
                        last_error = ?3, running = 0, claimed_at = NULL, \
                        lifecycle_status = 'failed', enabled = 0, next_run_at = NULL, \
                        updated_at = ?2 \
                     WHERE automation_id = ?1 AND workspace_key = ?4",
                    params![automation_id, now, schedule_error, workspace.workspace_key],
                )
                .map_err(|error| storage_err("automation update failed", error))?;
            } else {
                // Single UPDATE mirrors upstream `markDispatched`: completed
                // wins; otherwise rows paused during the dispatch window
                // (`enabled = 0`) keep their lifecycle/enabled and only record
                // this dispatch; the rest return to active.
                tx.execute(
                    "UPDATE automations SET \
                        run_count = run_count + 1, \
                        scheduled_run_count = scheduled_run_count + 1, \
                        last_run_at = ?2, \
                        dispatch_status = 'dispatched', \
                        dispatch_attempts = 0, \
                        retry_at = NULL, \
                        last_error = NULL, \
                        running = 0, \
                        claimed_at = NULL, \
                        lifecycle_status = CASE \
                            WHEN ?3 = 1 THEN 'completed' \
                            WHEN enabled = 0 THEN lifecycle_status \
                            ELSE 'active' \
                        END, \
                        enabled = CASE WHEN ?3 = 1 THEN 0 ELSE enabled END, \
                        next_run_at = CASE WHEN ?3 = 1 THEN NULL ELSE ?4 END, \
                        updated_at = ?2 \
                     WHERE automation_id = ?1 AND workspace_key = ?5",
                    params![
                        automation_id,
                        now,
                        if completed { 1_i64 } else { 0_i64 },
                        next_run,
                        workspace.workspace_key,
                    ],
                )
                .map_err(|error| storage_err("automation update failed", error))?;
            }
        }
        let updated_run = tx
            .execute(
                "UPDATE automation_runs SET dispatch_status = 'dispatched', outcome = 'succeeded', \
                    session_id = CASE WHEN length(trim(?2)) > 0 THEN ?2 ELSE session_id END, \
                    error = NULL, updated_at = ?3 \
                 WHERE run_id = ?1 AND automation_id = ?4 AND workspace_key = ?5 \
                   AND trigger = 'schedule' AND attempts = ?6",
                params![
                    run_id,
                    session_id,
                    now,
                    automation_id,
                    workspace.workspace_key,
                    attempt,
                ],
            )
            .map_err(|error| storage_err("automation run update failed", error))?;
        if updated_run == 0 {
            tracing::warn!(
                automation_id,
                run_id,
                attempt,
                "scheduled run row missing while settling"
            );
        }
        tx.commit()
            .map_err(|error| storage_err("automation transaction commit failed", error))?;
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn fail_scheduled_run(
        &self,
        workspace: &AutomationWorkspace,
        automation_id: &str,
        run_id: &str,
        session_id: &str,
        error: Option<&str>,
        permanent: bool,
        attempt: i64,
        now: i64,
    ) -> Result<(), AutomationStoreError> {
        self.settle_scheduled_failure(
            workspace,
            automation_id,
            run_id,
            session_id,
            error,
            permanent,
            attempt,
            now,
            "failed",
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn cancel_scheduled_run(
        &self,
        workspace: &AutomationWorkspace,
        automation_id: &str,
        run_id: &str,
        session_id: &str,
        error: Option<&str>,
        attempt: i64,
        now: i64,
    ) -> Result<(), AutomationStoreError> {
        self.settle_scheduled_failure(
            workspace,
            automation_id,
            run_id,
            session_id,
            error,
            false,
            attempt,
            now,
            "stopped",
        )
    }

    fn release_scheduled_claim(
        &self,
        workspace: &AutomationWorkspace,
        automation_id: &str,
        run_id: &str,
        attempt: i64,
        now: i64,
    ) -> Result<bool, AutomationStoreError> {
        let automation_id = require_non_empty_str(automation_id, "automationId")?;
        let run_id = require_non_empty_str(run_id, "runId")?;
        let mut db = self.open()?;
        let conn = db.connection_mut();
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| {
                AutomationStoreError::storage(format!("automation transaction failed: {error}"))
            })?;
        if !scheduled_claim_current(
            &tx,
            &workspace.workspace_key,
            automation_id,
            run_id,
            attempt,
        )? {
            return Ok(false);
        }
        let released = tx
            .execute(
                "UPDATE automations SET running = 0, claimed_at = NULL, dispatch_status = 'idle', \
                    updated_at = ?4 \
                 WHERE automation_id = ?1 AND workspace_key = ?2 AND running = 1 \
                   AND dispatch_status = 'claimed'",
                params![automation_id, workspace.workspace_key, run_id, now],
            )
            .map_err(|error| storage_err("automation update failed", error))?;
        tx.commit()
            .map_err(|error| storage_err("automation transaction commit failed", error))?;
        Ok(released == 1)
    }

    fn touch_claim(
        &self,
        workspace: &AutomationWorkspace,
        automation_id: &str,
        owner: &AutomationClaimOwner,
        now: i64,
    ) -> Result<bool, AutomationStoreError> {
        let automation_id = require_non_empty_str(automation_id, "automationId")?;
        let mut db = self.open()?;
        let conn = db.connection_mut();
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| {
                AutomationStoreError::storage(format!("automation transaction failed: {error}"))
            })?;
        let owned = match owner {
            AutomationClaimOwner::Scheduled { run_id, attempt } => scheduled_claim_current(
                &tx,
                &workspace.workspace_key,
                automation_id,
                run_id.trim(),
                *attempt,
            )?,
            AutomationClaimOwner::Manual { run_id } => {
                manual_claim_current(&tx, &workspace.workspace_key, automation_id, run_id.trim())?
            }
        };
        if !owned {
            return Ok(false);
        }
        let changed = tx
            .execute(
                "UPDATE automations SET claimed_at = ?3, updated_at = ?3 \
                 WHERE automation_id = ?1 AND workspace_key = ?2 AND running = 1",
                params![automation_id, workspace.workspace_key, now],
            )
            .map_err(|error| storage_err("automation update failed", error))?;
        tx.commit()
            .map_err(|error| storage_err("automation transaction commit failed", error))?;
        Ok(changed == 1)
    }

    fn recover_orphaned_claims(&self, now: i64) -> Result<usize, AutomationStoreError> {
        let mut db = self.open()?;
        let conn = db.connection_mut();
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| {
                AutomationStoreError::storage(format!("automation transaction failed: {error}"))
            })?;
        let stale: Vec<(String, String)> = {
            let mut stmt = tx
                .prepare("SELECT automation_id, workspace_key FROM automations WHERE running = 1")
                .map_err(|error| storage_err("automation query failed", error))?;
            let rows = stmt
                .query_map([], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                })
                .map_err(|error| storage_err("automation query failed", error))?
                .collect::<rusqlite::Result<Vec<_>>>()
                .map_err(|error| storage_err("automation query failed", error))?;
            rows
        };
        let count = stale.len();
        for (automation_id, workspace_key) in stale {
            reclaim_stale_automation(
                &tx,
                &automation_id,
                &workspace_key,
                now,
                "automation claim recovered after restart",
                true,
            )?;
        }
        tx.commit()
            .map_err(|error| storage_err("automation transaction commit failed", error))?;
        Ok(count)
    }
}

impl SqliteAutomationStore {
    #[allow(clippy::too_many_arguments)]
    fn settle_scheduled_failure(
        &self,
        workspace: &AutomationWorkspace,
        automation_id: &str,
        run_id: &str,
        session_id: &str,
        error: Option<&str>,
        permanent: bool,
        attempt: i64,
        now: i64,
        run_outcome: &str,
    ) -> Result<(), AutomationStoreError> {
        let automation_id = require_non_empty_str(automation_id, "automationId")?;
        let run_id = require_non_empty_str(run_id, "runId")?;
        let session_id = session_id.trim();
        let error_text = error.map(str::trim).filter(|value| !value.is_empty());
        let mut db = self.open()?;
        let conn = db.connection_mut();
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| {
                AutomationStoreError::storage(format!("automation transaction failed: {error}"))
            })?;
        if !scheduled_claim_current(
            &tx,
            &workspace.workspace_key,
            automation_id,
            run_id,
            attempt,
        )? {
            tracing::warn!(
                automation_id,
                run_id,
                attempt,
                "ignoring stale scheduled run failure settlement"
            );
            return Ok(());
        }
        let existing = fetch_automation(&tx, automation_id)?.filter(|row| {
            row.get("workspaceKey").and_then(Json::as_str) == Some(workspace.workspace_key.as_str())
        });
        if let Some(existing) = existing {
            let recurring = existing
                .get("recurring")
                .and_then(Json::as_bool)
                .unwrap_or(true);
            let attempts = existing
                .get("dispatchAttempts")
                .and_then(Json::as_i64)
                .unwrap_or(0);
            let lifecycle = existing
                .get("lifecycleStatus")
                .and_then(Json::as_str)
                .unwrap_or("active");
            let enabled = existing
                .get("enabled")
                .and_then(Json::as_bool)
                .unwrap_or(true);
            if !permanent && (lifecycle != "active" || !enabled) {
                // The automation was paused, completed (e.g. `end_at` swept
                // while the turn was in flight) or disabled during the turn:
                // record the failure, release the lock, and do not schedule a
                // retry for a paused/completed plan.
                tx.execute(
                    "UPDATE automations SET running = 0, claimed_at = NULL, \
                        dispatch_status = CASE WHEN dispatch_status = 'claimed' THEN 'idle' ELSE dispatch_status END, \
                        dispatch_attempts = 0, retry_at = NULL, last_error = ?2, updated_at = ?3 \
                     WHERE automation_id = ?1 AND workspace_key = ?4",
                    params![automation_id, error_text, now, workspace.workspace_key],
                )
                .map_err(|error| storage_err("automation update failed", error))?;
            } else if permanent {
                tx.execute(
                    "UPDATE automations SET dispatch_status = 'failed_to_dispatch', \
                        lifecycle_status = 'failed', enabled = 0, running = 0, claimed_at = NULL, \
                        next_run_at = NULL, retry_at = NULL, dispatch_attempts = 0, \
                        last_error = ?2, updated_at = ?3 \
                     WHERE automation_id = ?1 AND workspace_key = ?4",
                    params![automation_id, error_text, now, workspace.workspace_key],
                )
                .map_err(|error| storage_err("automation update failed", error))?;
            } else {
                let attempt_number = attempts.saturating_add(1);
                if attempt_number >= DISPATCH_MAX_ATTEMPTS {
                    if recurring {
                        // Recurring automation: abandon this round and skip to
                        // the next normal schedule (reset backoff state).
                        match compute_record_next_run_at(&existing, now) {
                            Ok(next_run_at) => {
                                tx.execute(
                                    "UPDATE automations SET dispatch_status = 'idle', \
                                        dispatch_attempts = 0, retry_at = NULL, running = 0, \
                                        claimed_at = NULL, next_run_at = ?2, last_error = ?3, \
                                        updated_at = ?4 \
                                     WHERE automation_id = ?1 AND workspace_key = ?5",
                                    params![
                                        automation_id,
                                        next_run_at,
                                        error_text,
                                        now,
                                        workspace.workspace_key,
                                    ],
                                )
                                .map_err(|error| storage_err("automation update failed", error))?;
                            }
                            Err(_) => {
                                tx.execute(
                                    "UPDATE automations SET dispatch_status = 'failed_to_dispatch', \
                                        lifecycle_status = 'failed', enabled = 0, \
                                        dispatch_attempts = 0, retry_at = NULL, running = 0, \
                                        claimed_at = NULL, next_run_at = NULL, last_error = ?2, \
                                        updated_at = ?3 \
                                     WHERE automation_id = ?1 AND workspace_key = ?4",
                                    params![
                                        automation_id,
                                        error_text,
                                        now,
                                        workspace.workspace_key,
                                    ],
                                )
                                .map_err(|error| {
                                    storage_err("automation update failed", error)
                                })?;
                            }
                        }
                    } else {
                        // Finite / one-shot automation exhausted its retries:
                        // clear the terminal record so no stale next/retry time
                        // or failure counter leaks into UI or restart logic.
                        tx.execute(
                            "UPDATE automations SET dispatch_status = 'failed_to_dispatch', \
                                lifecycle_status = 'failed', enabled = 0, running = 0, \
                                claimed_at = NULL, next_run_at = NULL, retry_at = NULL, \
                                dispatch_attempts = 0, last_error = ?2, updated_at = ?3 \
                             WHERE automation_id = ?1 AND workspace_key = ?4",
                            params![automation_id, error_text, now, workspace.workspace_key,],
                        )
                        .map_err(|error| storage_err("automation update failed", error))?;
                    }
                } else {
                    let retry_at = compute_retry_at(now, attempt_number);
                    tx.execute(
                        "UPDATE automations SET dispatch_status = 'failed_to_dispatch', \
                            dispatch_attempts = ?2, retry_at = ?3, running = 0, claimed_at = NULL, \
                            last_error = ?4, updated_at = ?5 \
                         WHERE automation_id = ?1 AND workspace_key = ?6",
                        params![
                            automation_id,
                            attempt_number,
                            retry_at,
                            error_text,
                            now,
                            workspace.workspace_key,
                        ],
                    )
                    .map_err(|error| storage_err("automation update failed", error))?;
                }
            }
        }
        let updated_run = tx
            .execute(
                "UPDATE automation_runs SET dispatch_status = 'failed_to_dispatch', outcome = ?7, \
                    session_id = CASE WHEN length(trim(?2)) > 0 THEN ?2 ELSE session_id END, \
                    error = ?3, updated_at = ?4 \
                 WHERE run_id = ?1 AND automation_id = ?5 AND workspace_key = ?6 \
                   AND trigger = 'schedule' AND attempts = ?8",
                params![
                    run_id,
                    session_id,
                    error_text,
                    now,
                    automation_id,
                    workspace.workspace_key,
                    run_outcome,
                    attempt,
                ],
            )
            .map_err(|error| storage_err("automation run update failed", error))?;
        if updated_run == 0 {
            tracing::warn!(
                automation_id,
                run_id,
                attempt,
                "scheduled run row missing while recording failure"
            );
        }
        tx.commit()
            .map_err(|error| storage_err("automation transaction commit failed", error))?;
        Ok(())
    }
}

fn scheduled_claim_current(
    conn: &rusqlite::Connection,
    workspace_key: &str,
    automation_id: &str,
    run_id: &str,
    attempt: i64,
) -> Result<bool, AutomationStoreError> {
    let current: Option<i64> = conn
        .query_row(
            "SELECT 1 FROM automations a \
             JOIN automation_runs r \
               ON r.automation_id = a.automation_id AND r.workspace_key = a.workspace_key \
             WHERE a.automation_id = ?1 AND a.workspace_key = ?2 \
               AND a.running = 1 AND a.dispatch_status = 'claimed' \
               AND r.run_id = ?3 AND r.trigger = 'schedule' \
               AND r.dispatch_status = 'claimed' AND r.outcome IS NULL \
               AND r.attempts = ?4 \
             LIMIT 1",
            params![automation_id, workspace_key, run_id, attempt],
            |row| row.get(0),
        )
        .optional()
        .map_err(|error| storage_err("automation claim query failed", error))?;
    Ok(current.is_some())
}

fn manual_claim_current(
    conn: &rusqlite::Connection,
    workspace_key: &str,
    automation_id: &str,
    run_id: &str,
) -> Result<bool, AutomationStoreError> {
    let current: Option<i64> = conn
        .query_row(
            "SELECT 1 FROM automations a \
             JOIN automation_runs r \
               ON r.automation_id = a.automation_id AND r.workspace_key = a.workspace_key \
             WHERE a.automation_id = ?1 AND a.workspace_key = ?2 \
               AND a.running = 1 AND a.dispatch_status <> 'claimed' \
               AND r.run_id = ?3 AND r.trigger = 'manual' AND r.outcome = 'running' \
             LIMIT 1",
            params![automation_id, workspace_key, run_id],
            |row| row.get(0),
        )
        .optional()
        .map_err(|error| storage_err("automation claim query failed", error))?;
    Ok(current.is_some())
}

fn quarantine_malformed_automation(
    conn: &rusqlite::Connection,
    automation_id: &str,
    reason: &str,
    now: i64,
) -> Result<(), AutomationStoreError> {
    conn.execute(
        "UPDATE automations SET lifecycle_status = 'failed', enabled = 0, running = 0, \
            claimed_at = NULL, next_run_at = NULL, retry_at = NULL, \
            dispatch_status = 'failed_to_dispatch', dispatch_attempts = 0, \
            last_error = ?2, updated_at = ?3 \
         WHERE automation_id = ?1",
        params![automation_id, reason, now],
    )
    .map_err(|error| storage_err("automation update failed", error))?;
    Ok(())
}

/// Settles a stale/recovered claim: marks the orphaned run failed, releases
/// the lock, invalidates the old attempt, and (when `count_attempt` is set,
/// i.e. for scheduled crash recovery) applies transient failure accounting so
/// repeated crashes are bounded instead of retrying forever.
fn reclaim_stale_automation(
    conn: &rusqlite::Connection,
    automation_id: &str,
    workspace_key: &str,
    now: i64,
    reason: &str,
    count_attempt: bool,
) -> Result<(), AutomationStoreError> {
    let Some(existing) = fetch_automation(conn, automation_id)? else {
        return Ok(());
    };
    let row_workspace_key = existing
        .get("workspaceKey")
        .and_then(Json::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or(workspace_key)
        .to_string();
    let dispatch_status = existing
        .get("dispatchStatus")
        .and_then(Json::as_str)
        .unwrap_or("idle")
        .to_string();
    if dispatch_status == "claimed" {
        if let Some(scheduled_at) = existing.get("nextRunAt").and_then(Json::as_i64) {
            let run_id = format!("{automation_id}:{scheduled_at}");
            conn.execute(
                "UPDATE automation_runs SET dispatch_status = 'failed_to_dispatch', \
                    outcome = 'failed', \
                    error = CASE WHEN error IS NOT NULL AND trim(error) <> '' THEN error ELSE ?4 END, \
                    updated_at = ?5 \
                 WHERE run_id = ?1 AND automation_id = ?2 AND workspace_key = ?3 \
                   AND trigger = 'schedule' AND dispatch_status = 'claimed' AND outcome IS NULL",
                params![run_id, automation_id, row_workspace_key, reason, now],
            )
            .map_err(|error| storage_err("automation run update failed", error))?;
        }
    }
    conn.execute(
        "UPDATE automation_runs SET dispatch_status = 'failed_to_dispatch', outcome = 'failed', \
            error = CASE WHEN error IS NOT NULL AND trim(error) <> '' THEN error ELSE ?3 END, \
            updated_at = ?4 \
         WHERE automation_id = ?1 AND workspace_key = ?2 \
           AND trigger = 'manual' AND outcome = 'running'",
        params![automation_id, row_workspace_key, reason, now],
    )
    .map_err(|error| storage_err("automation run update failed", error))?;

    if dispatch_status == "claimed" && count_attempt {
        let recurring = existing
            .get("recurring")
            .and_then(Json::as_bool)
            .unwrap_or(true);
        let attempts = existing
            .get("dispatchAttempts")
            .and_then(Json::as_i64)
            .unwrap_or(0);
        let attempt_number = attempts.saturating_add(1);
        if attempt_number >= DISPATCH_MAX_ATTEMPTS {
            if recurring {
                match compute_record_next_run_at(&existing, now) {
                    Ok(next_run_at) => {
                        conn.execute(
                            "UPDATE automations SET dispatch_status = 'idle', \
                                dispatch_attempts = 0, retry_at = NULL, running = 0, \
                                claimed_at = NULL, next_run_at = ?2, last_error = ?3, \
                                updated_at = ?4 \
                             WHERE automation_id = ?1 AND workspace_key = ?5",
                            params![automation_id, next_run_at, reason, now, row_workspace_key,],
                        )
                        .map_err(|error| storage_err("automation update failed", error))?;
                    }
                    Err(_) => {
                        conn.execute(
                            "UPDATE automations SET dispatch_status = 'failed_to_dispatch', \
                                lifecycle_status = 'failed', enabled = 0, \
                                dispatch_attempts = 0, retry_at = NULL, running = 0, \
                                claimed_at = NULL, next_run_at = NULL, last_error = ?2, \
                                updated_at = ?3 \
                             WHERE automation_id = ?1 AND workspace_key = ?4",
                            params![automation_id, reason, now, row_workspace_key],
                        )
                        .map_err(|error| storage_err("automation update failed", error))?;
                    }
                }
            } else {
                conn.execute(
                    "UPDATE automations SET dispatch_status = 'failed_to_dispatch', \
                        lifecycle_status = 'failed', enabled = 0, dispatch_attempts = 0, \
                        retry_at = NULL, running = 0, claimed_at = NULL, next_run_at = NULL, \
                        last_error = ?2, updated_at = ?3 \
                     WHERE automation_id = ?1 AND workspace_key = ?4",
                    params![automation_id, reason, now, row_workspace_key],
                )
                .map_err(|error| storage_err("automation update failed", error))?;
            }
        } else {
            let retry_at = compute_retry_at(now, attempt_number);
            conn.execute(
                "UPDATE automations SET dispatch_status = 'failed_to_dispatch', \
                    dispatch_attempts = ?2, retry_at = ?3, running = 0, claimed_at = NULL, \
                    last_error = ?4, updated_at = ?5 \
                 WHERE automation_id = ?1 AND workspace_key = ?6",
                params![
                    automation_id,
                    attempt_number,
                    retry_at,
                    reason,
                    now,
                    row_workspace_key,
                ],
            )
            .map_err(|error| storage_err("automation update failed", error))?;
        }
    } else if dispatch_status == "claimed" {
        conn.execute(
            "UPDATE automations SET running = 0, claimed_at = NULL, dispatch_status = 'idle', \
                updated_at = ?2 \
             WHERE automation_id = ?1 AND workspace_key = ?3 \
               AND running = 1 AND dispatch_status = 'claimed'",
            params![automation_id, now, row_workspace_key],
        )
        .map_err(|error| storage_err("automation update failed", error))?;
    } else {
        conn.execute(
            "UPDATE automations SET running = 0, claimed_at = NULL, updated_at = ?2 \
             WHERE automation_id = ?1 AND workspace_key = ?3 AND running = 1",
            params![automation_id, now, row_workspace_key],
        )
        .map_err(|error| storage_err("automation update failed", error))?;
    }
    Ok(())
}

// ── shared helpers (also used by `automation_methods` run dispatch) ─────────

fn storage_err(context: &str, error: impl fmt::Display) -> AutomationStoreError {
    AutomationStoreError::storage(format!("{context}: {error}"))
}

fn invalid_input(message: impl Into<String>) -> AutomationStoreError {
    AutomationStoreError::invalid_input(message)
}

/// Extracts an integer from JSON, accepting integral finite `f64` values too:
/// the RPC wire codec transports integers outside `i32` as doubles (matching
/// JavaScript callers sending millisecond timestamps such as `anchorAt`).
fn json_int(value: &Json) -> Option<i64> {
    if let Some(integer) = value.as_i64() {
        return Some(integer);
    }
    let float = value.as_f64()?;
    if !float.is_finite() || float.fract() != 0.0 || float.abs() > 9_007_199_254_740_991.0 {
        return None;
    }
    Some(float as i64)
}

fn not_found(automation_id: &str) -> AutomationStoreError {
    AutomationStoreError::not_found(format!("Automation not found: {automation_id}"))
}

fn require_non_empty_str<'a>(value: &'a str, key: &str) -> Result<&'a str, AutomationStoreError> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Err(invalid_input(format!("{key} must be a non-empty string")));
    }
    Ok(trimmed)
}

fn require_non_empty_param<'a>(
    params: &'a Json,
    key: &str,
) -> Result<&'a str, AutomationStoreError> {
    params
        .get(key)
        .and_then(Json::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| invalid_input(format!("{key} must be a non-empty string")))
}

fn opt_non_empty_str(params: &Json, key: &str) -> Option<String> {
    params
        .get(key)
        .and_then(Json::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
}

fn opt_str(params: &Json, key: &str) -> Option<String> {
    params.get(key).and_then(Json::as_str).map(str::to_string)
}

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

fn strict_opt_bool(params: &Json, key: &str) -> Result<Option<bool>, AutomationStoreError> {
    match params.get(key) {
        None | Some(Json::Null) => Ok(None),
        Some(Json::Bool(value)) => Ok(Some(*value)),
        Some(_) => Err(invalid_input(format!("`{key}` must be a boolean"))),
    }
}

fn parse_optional_relative_delay(params: &Json) -> Result<Option<i64>, AutomationStoreError> {
    match params.get("relativeDelayMinutes") {
        None | Some(Json::Null) => Ok(None),
        Some(value) => match json_int(value) {
            Some(minutes) if (1..=MAX_DELAY_MINUTES).contains(&minutes) => Ok(Some(minutes)),
            _ => Err(invalid_input(
                "`relativeDelayMinutes` must be a positive integer up to 525600",
            )),
        },
    }
}

fn parse_optional_interval_params(
    params: &Json,
) -> Result<(Option<ScheduleUnit>, Option<i64>), AutomationStoreError> {
    let unit = match params.get("intervalUnit") {
        None | Some(Json::Null) => None,
        Some(Json::String(text)) => Some(ScheduleUnit::parse_canonical(text).ok_or_else(|| {
            invalid_input(
                "`intervalUnit` must be one of minute, hourly, daily, weekly, monthly, yearly",
            )
        })?),
        Some(_) => return Err(invalid_input("`intervalUnit` must be a string")),
    };
    let interval = match params.get("interval") {
        None | Some(Json::Null) => None,
        Some(value) => match json_int(value) {
            Some(interval) => Some(validate_carrier_interval(interval)?),
            None => {
                return Err(invalid_input(
                    "`interval` must be an integer between 1 and 200",
                ))
            }
        },
    };
    if unit.is_some() != interval.is_some() {
        return Err(invalid_input(
            "intervalUnit and interval must be set together",
        ));
    }
    Ok((unit, interval))
}

fn parse_optional_nullable_max_runs(
    params: &Json,
) -> Result<Option<Option<i64>>, AutomationStoreError> {
    match params.get("maxRuns") {
        None => Ok(None),
        Some(Json::Null) => Ok(Some(None)),
        Some(value) => match json_int(value) {
            Some(max_runs) if max_runs > 0 => Ok(Some(Some(max_runs))),
            _ => Err(invalid_input(
                "`maxRuns` must be a positive integer or null",
            )),
        },
    }
}

fn parse_optional_nullable_end_at(
    params: &Json,
) -> Result<Option<Option<i64>>, AutomationStoreError> {
    match params.get("endAt") {
        None => Ok(None),
        Some(Json::Null) => Ok(Some(None)),
        Some(value) => match json_int(value) {
            Some(end_at) => Ok(Some(Some(end_at))),
            None => Err(invalid_input("`endAt` must be an integer or null")),
        },
    }
}

fn parse_create_cron_param(params: &Json) -> Result<Option<String>, AutomationStoreError> {
    match params.get("cronExpr") {
        None | Some(Json::Null) => Ok(None),
        Some(Json::String(text)) => {
            let trimmed = text.trim();
            if trimmed.is_empty() {
                Ok(None)
            } else {
                Ok(Some(trimmed.to_string()))
            }
        }
        Some(_) => Err(invalid_input("`cronExpr` must be a string")),
    }
}

fn parse_update_cron_param(params: &Json) -> Result<Option<String>, AutomationStoreError> {
    match params.get("cronExpr") {
        None => Ok(None),
        Some(Json::String(text)) => {
            let trimmed = text.trim();
            if trimmed.is_empty() {
                Err(invalid_input(
                    "`cronExpr` must contain at least 1 character",
                ))
            } else {
                Ok(Some(trimmed.to_string()))
            }
        }
        Some(_) => Err(invalid_input("`cronExpr` must be a non-empty string")),
    }
}

fn parse_update_non_empty_string(
    params: &Json,
    key: &str,
) -> Result<Option<String>, AutomationStoreError> {
    match params.get(key) {
        None => Ok(None),
        Some(Json::String(text)) => {
            let trimmed = text.trim();
            if trimmed.is_empty() {
                Err(invalid_input(format!(
                    "`{key}` must contain at least 1 character"
                )))
            } else {
                Ok(Some(trimmed.to_string()))
            }
        }
        Some(_) => Err(invalid_input(format!("`{key}` must be a non-empty string"))),
    }
}

pub(crate) fn open_db_at(path: &Path) -> Result<TasksIndexDatabase, String> {
    TasksIndexDatabase::open(path, TasksIndexOptions::default()).map_err(|error| error.to_string())
}

fn opt_trimmed(row: &Row<'_>, index: usize) -> rusqlite::Result<Option<String>> {
    let value: Option<String> = row.get(index)?;
    Ok(value
        .map(|text| text.trim().to_string())
        .filter(|text| !text.is_empty()))
}

fn automation_json_from_row(row: &Row<'_>) -> rusqlite::Result<Json> {
    let automation_id: String = row.get(0)?;
    let title: String = row.get(1)?;
    let cron_expr: String = row.get(2)?;
    let prompt: String = row.get(3)?;
    let model: Option<String> = opt_trimmed(row, 4)?;
    let provider: Option<String> = opt_trimmed(row, 5)?;
    let mode: Option<String> = opt_trimmed(row, 6)?;
    let _thought_level: Option<String> = opt_trimmed(row, 7)?;
    let model_selection_raw: Option<String> = opt_trimmed(row, 8)?;
    let workspace_key: String = row.get(9)?;
    let workspace_path: String = row.get(10)?;
    let workspace_identity: Option<String> = opt_trimmed(row, 11)?;
    let target_task_id: Option<String> = opt_trimmed(row, 12)?;
    let _bot: Option<String> = opt_trimmed(row, 13)?;
    let location_kind: String = row.get(14)?;
    let recurring: i64 = row.get(15)?;
    let max_runs: Option<i64> = row.get(16)?;
    let end_at: Option<i64> = row.get(17)?;
    let schedule_rule_raw: Option<String> = opt_trimmed(row, 18)?;
    let schedule_edited: i64 = row.get(19)?;
    let run_count: i64 = row.get(20)?;
    let _scheduled_run_count: i64 = row.get(21)?;
    let enabled: i64 = row.get(22)?;
    let lifecycle_status: String = row.get(23)?;
    let next_run_at: Option<i64> = row.get(24)?;
    let last_run_at: Option<i64> = row.get(25)?;
    let _running: i64 = row.get(26)?;
    let _claimed_at: Option<i64> = row.get(27)?;
    let dispatch_status: String = row.get(28)?;
    let dispatch_attempts: i64 = row.get(29)?;
    let retry_at: Option<i64> = row.get(30)?;
    let last_error: Option<String> = opt_trimmed(row, 31)?;
    let created_at: i64 = row.get(32)?;
    let updated_at: i64 = row.get(33)?;
    let project_id: Option<String> = opt_trimmed(row, 34)?;
    let host_id: Option<String> = opt_trimmed(row, 35)?;
    let additional_directories_raw: Option<String> = opt_trimmed(row, 36)?;

    let mut map = Map::new();
    if let Some(project_id) = project_id {
        map.insert("projectId".to_string(), Json::String(project_id));
    }
    if let Some(host_id) = host_id {
        map.insert("hostId".to_string(), Json::String(host_id));
    }
    if let Some(raw) = additional_directories_raw {
        if let Ok(value @ Json::Array(_)) = serde_json::from_str::<Json>(&raw) {
            map.insert("additionalDirectories".to_string(), value);
        }
    }
    map.insert("automationId".to_string(), Json::String(automation_id));
    map.insert("title".to_string(), Json::String(title));
    map.insert("cronExpr".to_string(), Json::String(cron_expr));
    map.insert("prompt".to_string(), Json::String(prompt));
    let model_selection = model_selection_raw
        .as_deref()
        .and_then(|raw| serde_json::from_str::<Json>(raw).ok())
        .filter(Json::is_object)
        .or_else(|| match (provider, model) {
            (Some(provider), Some(model)) => {
                Some(json!({"providerId": provider, "modelId": model}))
            }
            _ => None,
        });
    if let Some(selection) = model_selection {
        map.insert("modelSelection".to_string(), selection);
    }
    if let Some(mode) = mode {
        map.insert("mode".to_string(), Json::String(mode));
    }
    map.insert("workspaceKey".to_string(), Json::String(workspace_key));
    map.insert("workspacePath".to_string(), Json::String(workspace_path));
    if let Some(identity) = workspace_identity {
        map.insert("workspaceIdentity".to_string(), Json::String(identity));
    }
    if let Some(target_task_id) = target_task_id {
        map.insert("targetTaskId".to_string(), Json::String(target_task_id));
    }
    map.insert("locationKind".to_string(), Json::String(location_kind));
    map.insert("recurring".to_string(), Json::Bool(recurring != 0));
    if let Some(max_runs) = max_runs {
        map.insert("maxRuns".to_string(), json!(max_runs));
    }
    if let Some(end_at) = end_at {
        map.insert("endAt".to_string(), json!(end_at));
    }
    if let Some(raw) = schedule_rule_raw {
        if let Ok(value @ Json::Object(_)) = serde_json::from_str::<Json>(&raw) {
            map.insert("scheduleRule".to_string(), value);
        }
    }
    if schedule_edited != 0 {
        map.insert("scheduleEditedByUser".to_string(), Json::Bool(true));
    }
    map.insert("runCount".to_string(), json!(run_count));
    map.insert("enabled".to_string(), Json::Bool(enabled != 0));
    map.insert(
        "lifecycleStatus".to_string(),
        Json::String(lifecycle_status),
    );
    if let Some(next_run_at) = next_run_at {
        map.insert("nextRunAt".to_string(), json!(next_run_at));
    }
    if let Some(last_run_at) = last_run_at {
        map.insert("lastRunAt".to_string(), json!(last_run_at));
    }
    map.insert("dispatchStatus".to_string(), Json::String(dispatch_status));
    map.insert("dispatchAttempts".to_string(), json!(dispatch_attempts));
    if let Some(retry_at) = retry_at {
        map.insert("retryAt".to_string(), json!(retry_at));
    }
    if let Some(last_error) = last_error {
        map.insert("lastError".to_string(), Json::String(last_error));
    }
    map.insert("createdAt".to_string(), json!(created_at));
    map.insert("updatedAt".to_string(), json!(updated_at));
    Ok(Json::Object(map))
}

fn run_json_from_row(row: &Row<'_>) -> rusqlite::Result<Json> {
    let run_id: String = row.get(0)?;
    let automation_id: String = row.get(1)?;
    let workspace_key: String = row.get(2)?;
    let scheduled_at: Option<i64> = row.get(3)?;
    let trigger: String = row.get(4)?;
    let model_selection_raw: Option<String> = opt_trimmed(row, 5)?;
    let dispatch_status: String = row.get(6)?;
    let outcome: Option<String> = opt_trimmed(row, 7)?;
    let session_id: Option<String> = opt_trimmed(row, 8)?;
    let error: Option<String> = opt_trimmed(row, 9)?;
    let attempts: i64 = row.get(10)?;
    let created_at: i64 = row.get(11)?;
    let updated_at: i64 = row.get(12)?;
    let mut map = Map::new();
    map.insert("runId".to_string(), Json::String(run_id));
    map.insert("automationId".to_string(), Json::String(automation_id));
    map.insert("workspaceKey".to_string(), Json::String(workspace_key));
    if let Some(scheduled_at) = scheduled_at {
        map.insert("scheduledAt".to_string(), json!(scheduled_at));
    }
    map.insert("trigger".to_string(), Json::String(trigger));
    if let Some(raw) = model_selection_raw {
        if let Ok(value @ Json::Object(_)) = serde_json::from_str::<Json>(&raw) {
            map.insert("modelSelection".to_string(), value);
        }
    }
    map.insert("dispatchStatus".to_string(), Json::String(dispatch_status));
    if let Some(outcome) = outcome {
        map.insert("outcome".to_string(), Json::String(outcome));
    }
    if let Some(session_id) = session_id {
        map.insert("sessionId".to_string(), Json::String(session_id));
    }
    if let Some(error) = error {
        map.insert("error".to_string(), Json::String(error));
    }
    map.insert("attempts".to_string(), json!(attempts));
    map.insert("createdAt".to_string(), json!(created_at));
    map.insert("updatedAt".to_string(), json!(updated_at));
    Ok(Json::Object(map))
}

pub(crate) fn fetch_automation(
    conn: &rusqlite::Connection,
    automation_id: &str,
) -> Result<Option<Json>, AutomationStoreError> {
    conn.query_row(
        &format!("SELECT {AUTOMATION_COLUMNS} FROM automations WHERE automation_id = ?1"),
        params![automation_id],
        automation_json_from_row,
    )
    .optional()
    .map_err(|error| AutomationStoreError::storage(format!("automation query failed: {error}")))
}

fn list_rows(
    conn: &rusqlite::Connection,
    sql: &str,
    bind: &[&dyn rusqlite::ToSql],
) -> Result<Vec<Json>, AutomationStoreError> {
    let mut statement = conn.prepare(sql).map_err(|error| {
        AutomationStoreError::storage(format!("automation query failed: {error}"))
    })?;
    let rows = statement
        .query_map(bind, automation_json_from_row)
        .map_err(|error| {
            AutomationStoreError::storage(format!("automation query failed: {error}"))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(|error| {
            AutomationStoreError::storage(format!("automation query failed: {error}"))
        })?;
    Ok(rows)
}

// ── schedule rule model / validation ───────────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ScheduleUnit {
    Minute,
    Hourly,
    Daily,
    Weekly,
    Monthly,
    Yearly,
}

impl ScheduleUnit {
    fn parse_canonical(value: &str) -> Option<Self> {
        match value {
            "minute" => Some(Self::Minute),
            "hourly" => Some(Self::Hourly),
            "daily" => Some(Self::Daily),
            "weekly" => Some(Self::Weekly),
            "monthly" => Some(Self::Monthly),
            "yearly" => Some(Self::Yearly),
            _ => None,
        }
    }

    /// Tolerant parser for historical records written by earlier builds that
    /// used singular unit names (`hour/day/week/month/year`). New writes only
    /// produce canonical names via [`Self::as_str`].
    fn parse_tolerant(value: &str) -> Option<Self> {
        if let Some(unit) = Self::parse_canonical(value) {
            return Some(unit);
        }
        match value {
            "hour" => Some(Self::Hourly),
            "day" => Some(Self::Daily),
            "week" => Some(Self::Weekly),
            "month" => Some(Self::Monthly),
            "year" => Some(Self::Yearly),
            _ => None,
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::Minute => "minute",
            Self::Hourly => "hourly",
            Self::Daily => "daily",
            Self::Weekly => "weekly",
            Self::Monthly => "monthly",
            Self::Yearly => "yearly",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MonthlyMode {
    Date,
    Weekday,
}

impl MonthlyMode {
    fn as_str(self) -> &'static str {
        match self {
            Self::Date => "date",
            Self::Weekday => "weekday",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct RuleSpec {
    unit: ScheduleUnit,
    interval: i64,
    hour: i64,
    minute: i64,
    anchor_at: i64,
    weekdays: Option<Vec<i64>>,
    month_days: Option<Vec<i64>>,
    months: Option<Vec<i64>>,
    monthly_mode: Option<MonthlyMode>,
}

/// Anchor-independent identity of a schedule rule definition.
type RuleDefinition = (
    ScheduleUnit,
    i64,
    i64,
    i64,
    Option<Vec<i64>>,
    Option<Vec<i64>>,
    Option<Vec<i64>>,
    Option<MonthlyMode>,
);

const RULE_KEYS: [&str; 9] = [
    "unit",
    "interval",
    "hour",
    "minute",
    "anchorAt",
    "weekdays",
    "monthDays",
    "months",
    "monthlyMode",
];

fn strict_rule_int(object: &Map<String, Json>, key: &str) -> Result<i64, AutomationStoreError> {
    object
        .get(key)
        .ok_or_else(|| invalid_input(format!("scheduleRule.{key} is required")))
        .and_then(|value| {
            json_int(value)
                .ok_or_else(|| invalid_input(format!("scheduleRule.{key} must be an integer")))
        })
}

fn parse_strict_int_array(
    value: &Json,
    key: &str,
    min: i64,
    max: i64,
) -> Result<Vec<i64>, AutomationStoreError> {
    let array = value
        .as_array()
        .ok_or_else(|| invalid_input(format!("scheduleRule.{key} must be an array of integers")))?;
    if array.is_empty() {
        return Err(invalid_input(format!(
            "scheduleRule.{key} must not be empty"
        )));
    }
    let mut values = Vec::with_capacity(array.len());
    for item in array {
        let value = json_int(item).ok_or_else(|| {
            invalid_input(format!("scheduleRule.{key} must contain only integers"))
        })?;
        if value < min || value > max {
            return Err(invalid_input(format!(
                "scheduleRule.{key} values must be between {min} and {max}"
            )));
        }
        values.push(value);
    }
    Ok(values)
}

fn tolerant_opt_array(
    object: &Map<String, Json>,
    key: &str,
    min: i64,
    max: i64,
) -> Option<Option<Vec<i64>>> {
    match object.get(key) {
        None | Some(Json::Null) => Some(None),
        Some(value) => {
            let array = value.as_array()?;
            if array.is_empty() {
                return Some(None);
            }
            let mut values = Vec::with_capacity(array.len());
            for item in array {
                let value = json_int(item)?;
                if value < min || value > max {
                    return None;
                }
                values.push(value);
            }
            Some(Some(values))
        }
    }
}

impl RuleSpec {
    fn from_json_strict(rule: &Json) -> Result<Self, AutomationStoreError> {
        let object = rule
            .as_object()
            .ok_or_else(|| invalid_input("scheduleRule must be an object"))?;
        if let Some(unknown) = object.keys().find(|key| !RULE_KEYS.contains(&key.as_str())) {
            return Err(invalid_input(format!(
                "scheduleRule contains unsupported field `{unknown}`"
            )));
        }
        let unit_text = object
            .get("unit")
            .and_then(Json::as_str)
            .ok_or_else(|| invalid_input("scheduleRule.unit is required"))?;
        let unit = ScheduleUnit::parse_canonical(unit_text)
            .ok_or_else(|| invalid_input("scheduleRule.unit is not supported"))?;
        let interval = strict_rule_int(object, "interval")?;
        let hour = strict_rule_int(object, "hour")?;
        let minute = strict_rule_int(object, "minute")?;
        let anchor_at = strict_rule_int(object, "anchorAt")?;
        if local_dt(anchor_at).is_none() {
            return Err(invalid_input("scheduleRule.anchorAt is out of range"));
        }
        let weekdays = match object.get("weekdays") {
            None => None,
            Some(value) => Some(parse_strict_int_array(value, "weekdays", 0, 6)?),
        };
        let month_days = match object.get("monthDays") {
            None => None,
            Some(value) => Some(parse_strict_int_array(value, "monthDays", 1, 31)?),
        };
        let months = match object.get("months") {
            None => None,
            Some(value) => Some(parse_strict_int_array(value, "months", 1, 12)?),
        };
        let monthly_mode = match object.get("monthlyMode") {
            None => None,
            Some(Json::String(value)) if value == "date" => Some(MonthlyMode::Date),
            Some(Json::String(value)) if value == "weekday" => Some(MonthlyMode::Weekday),
            Some(_) => return Err(invalid_input("scheduleRule.monthlyMode is not supported")),
        };
        let rule = Self {
            unit,
            interval,
            hour,
            minute,
            anchor_at,
            weekdays,
            month_days,
            months,
            monthly_mode,
        };
        rule.validate_for_storage()?;
        Ok(rule)
    }

    /// Tolerant parser used when reading historical SQLite rows or computing
    /// against legacy rules (`hour/day/week/month/year` aliases and missing
    /// optional display fields). Returns `None` for unknown units / values.
    fn from_json_tolerant(rule: &Json, now: i64) -> Option<Self> {
        let object = rule.as_object()?;
        let unit_text = object.get("unit")?.as_str()?;
        let unit = ScheduleUnit::parse_tolerant(unit_text)?;
        let interval = json_int(object.get("interval")?)?;
        let max_interval = max_rule_interval(unit);
        if !(1..=max_interval).contains(&interval) {
            return None;
        }
        let hour = match object.get("hour") {
            None | Some(Json::Null) => 0,
            Some(value) => {
                let hour = json_int(value)?;
                if !(0..=23).contains(&hour) {
                    return None;
                }
                hour
            }
        };
        let minute = match object.get("minute") {
            None | Some(Json::Null) => 0,
            Some(value) => {
                let minute = json_int(value)?;
                if !(0..=59).contains(&minute) {
                    return None;
                }
                minute
            }
        };
        let anchor_at = match object.get("anchorAt") {
            None | Some(Json::Null) => now,
            Some(value) => {
                let anchor = json_int(value)?;
                local_dt(anchor)?;
                anchor
            }
        };
        let weekdays = tolerant_opt_array(object, "weekdays", 0, 6)?;
        let month_days = tolerant_opt_array(object, "monthDays", 1, 31)?;
        let months = tolerant_opt_array(object, "months", 1, 12)?;
        let monthly_mode = match object.get("monthlyMode") {
            None | Some(Json::Null) => None,
            Some(Json::String(value)) if value == "date" => Some(MonthlyMode::Date),
            Some(Json::String(value)) if value == "weekday" => Some(MonthlyMode::Weekday),
            Some(_) => return None,
        };
        Some(Self {
            unit,
            interval,
            hour,
            minute,
            anchor_at,
            weekdays,
            month_days,
            months,
            monthly_mode,
        })
    }

    fn validate_with_max_interval(&self, max_interval: i64) -> Result<(), AutomationStoreError> {
        if !(1..=max_interval).contains(&self.interval) {
            return Err(invalid_input(format!(
                "scheduleRule.interval must be between 1 and {max_interval}"
            )));
        }
        if !(0..=23).contains(&self.hour) {
            return Err(invalid_input("scheduleRule.hour must be between 0 and 23"));
        }
        if !(0..=59).contains(&self.minute) {
            return Err(invalid_input(
                "scheduleRule.minute must be between 0 and 59",
            ));
        }
        if local_dt(self.anchor_at).is_none() {
            return Err(invalid_input("scheduleRule.anchorAt is out of range"));
        }
        if let Some(weekdays) = &self.weekdays {
            if weekdays.is_empty() || weekdays.iter().any(|day| !(0..=6).contains(day)) {
                return Err(invalid_input(
                    "scheduleRule.weekdays must be a non-empty array of 0-6",
                ));
            }
        }
        match self.unit {
            ScheduleUnit::Weekly => {
                if self.weekdays.is_none() {
                    return Err(invalid_input(
                        "scheduleRule.weekdays is required for weekly rules",
                    ));
                }
            }
            ScheduleUnit::Monthly => {
                if self.monthly_mode == Some(MonthlyMode::Weekday) {
                    if self.weekdays.is_none() {
                        return Err(invalid_input(
                            "scheduleRule.weekdays is required for monthly weekday rules",
                        ));
                    }
                } else if self.month_days.is_none() {
                    return Err(invalid_input(
                        "scheduleRule.monthDays is required for monthly date rules",
                    ));
                }
            }
            _ => {}
        }
        if let Some(month_days) = &self.month_days {
            if month_days.is_empty() || month_days.iter().any(|day| !(1..=31).contains(day)) {
                return Err(invalid_input(
                    "scheduleRule.monthDays must be a non-empty array of 1-31",
                ));
            }
        }
        if let Some(months) = &self.months {
            if months.is_empty() || months.iter().any(|month| !(1..=12).contains(month)) {
                return Err(invalid_input(
                    "scheduleRule.months must be a non-empty array of 1-12",
                ));
            }
        }
        Ok(())
    }

    fn validate_for_storage(&self) -> Result<(), AutomationStoreError> {
        self.validate_with_max_interval(max_rule_interval(self.unit))
    }

    fn definition(&self) -> RuleDefinition {
        let normalize = |values: &Option<Vec<i64>>| {
            values.as_ref().map(|values| {
                let mut sorted = values.clone();
                sorted.sort_unstable();
                sorted.dedup();
                sorted
            })
        };
        (
            self.unit,
            self.interval,
            self.hour,
            self.minute,
            normalize(&self.weekdays),
            normalize(&self.month_days),
            normalize(&self.months),
            self.monthly_mode,
        )
    }

    fn to_json(&self) -> Json {
        let mut map = Map::new();
        map.insert("unit".to_string(), json!(self.unit.as_str()));
        map.insert("interval".to_string(), json!(self.interval));
        map.insert("hour".to_string(), json!(self.hour));
        map.insert("minute".to_string(), json!(self.minute));
        map.insert("anchorAt".to_string(), json!(self.anchor_at));
        if let Some(weekdays) = &self.weekdays {
            map.insert("weekdays".to_string(), json!(weekdays));
        }
        if let Some(month_days) = &self.month_days {
            map.insert("monthDays".to_string(), json!(month_days));
        }
        if let Some(months) = &self.months {
            map.insert("months".to_string(), json!(months));
        }
        if let Some(mode) = self.monthly_mode {
            map.insert("monthlyMode".to_string(), json!(mode.as_str()));
        }
        Json::Object(map)
    }
}

fn build_relative_delay_schedule(
    delay_minutes: i64,
    anchor_at: i64,
) -> Result<(String, RuleSpec), AutomationStoreError> {
    let step = delay_minutes
        .checked_mul(MINUTE_MS)
        .ok_or_else(|| invalid_input("relative delay is out of range"))?;
    let target = anchor_at
        .checked_add(step)
        .ok_or_else(|| invalid_input("relative delay is out of range"))?;
    let local =
        local_dt(target).ok_or_else(|| invalid_input("relative delay target is out of range"))?;
    let cron = format!(
        "{} {} {} {} *",
        local.minute(),
        local.hour(),
        local.day(),
        local.month()
    );
    let rule = RuleSpec {
        unit: ScheduleUnit::Minute,
        interval: delay_minutes,
        hour: local.hour() as i64,
        minute: local.minute() as i64,
        anchor_at,
        weekdays: None,
        month_days: None,
        months: None,
        monthly_mode: None,
    };
    rule.validate_for_storage()?;
    Ok((cron, rule))
}

#[derive(Debug, Default)]
struct CarrierCronFields {
    minute: Option<i64>,
    hour: Option<i64>,
    month_days: Option<Vec<i64>>,
    months: Option<Vec<i64>>,
    weekdays: Option<Vec<i64>>,
}

fn parse_single_cron_token(token: &str, min: i64, max: i64) -> Option<i64> {
    if token == "*" || token == "?" {
        return None;
    }
    let value = token.parse::<i64>().ok()?;
    if value < min || value > max {
        return None;
    }
    Some(value)
}

fn parse_list_cron_token(token: &str, min: i64, max: i64) -> Option<Vec<i64>> {
    if token == "*" || token == "?" {
        return None;
    }
    let mut values = Vec::new();
    for piece in token.split(',') {
        if let Ok(value) = piece.trim().parse::<i64>() {
            if value >= min && value <= max {
                values.push(value);
            }
        }
    }
    if values.is_empty() {
        None
    } else {
        Some(values)
    }
}

/// Mirrors upstream `parseCronFields` for the interval carrier: only plain
/// single/list numeric tokens are carried into the schedule rule; wildcards,
/// steps and ranges fall back to anchor/upstream defaults.
fn parse_cron_fields_for_carrier(cron_expr: &str) -> CarrierCronFields {
    let parts: Vec<&str> = cron_expr.split_whitespace().collect();
    if parts.len() < 5 {
        return CarrierCronFields::default();
    }
    let weekdays = parse_list_cron_token(parts[4], 0, 7).map(|values| {
        let mut normalized: Vec<i64> = values
            .into_iter()
            .map(|value| if value == 7 { 0 } else { value })
            .collect();
        normalized.sort_unstable();
        normalized.dedup();
        normalized
    });
    CarrierCronFields {
        minute: parse_single_cron_token(parts[0], 0, 59),
        hour: parse_single_cron_token(parts[1], 0, 23),
        month_days: parse_list_cron_token(parts[2], 1, 31),
        months: parse_list_cron_token(parts[3], 1, 12),
        weekdays,
    }
}

/// Builds the authoritative canonical rule for an `intervalUnit + interval`
/// carrier, using the submitted compatible cron for its time/day fields
/// (upstream `buildIntervalScheduleRule`).
fn build_interval_schedule_rule(
    unit: ScheduleUnit,
    interval: i64,
    cron_expr: &str,
    anchor_at: i64,
) -> RuleSpec {
    let anchor = local_dt(anchor_at);
    let anchor_hour = anchor.map(|value| value.hour() as i64).unwrap_or(0);
    let anchor_minute = anchor.map(|value| value.minute() as i64).unwrap_or(0);
    let anchor_day = anchor.map(|value| value.day() as i64).unwrap_or(1);
    let anchor_month = anchor.map(|value| value.month() as i64).unwrap_or(1);
    let fields = parse_cron_fields_for_carrier(cron_expr);
    let minute = fields.minute.unwrap_or(anchor_minute);
    let hour = fields.hour.unwrap_or(anchor_hour);
    let month_days = fields.month_days.unwrap_or_else(|| vec![anchor_day]);
    let months = fields.months.unwrap_or_else(|| vec![anchor_month]);
    let weekdays = fields.weekdays.unwrap_or_else(|| vec![1]);
    match unit {
        ScheduleUnit::Minute => RuleSpec {
            unit,
            interval,
            hour: anchor_hour,
            minute: anchor_minute,
            anchor_at,
            weekdays: None,
            month_days: None,
            months: None,
            monthly_mode: None,
        },
        ScheduleUnit::Hourly => RuleSpec {
            unit,
            interval,
            hour: 0,
            minute,
            anchor_at,
            weekdays: None,
            month_days: None,
            months: None,
            monthly_mode: None,
        },
        ScheduleUnit::Daily => RuleSpec {
            unit,
            interval,
            hour,
            minute,
            anchor_at,
            weekdays: None,
            month_days: None,
            months: None,
            monthly_mode: None,
        },
        ScheduleUnit::Weekly => RuleSpec {
            unit,
            interval,
            hour,
            minute,
            anchor_at,
            weekdays: Some(weekdays),
            month_days: None,
            months: None,
            monthly_mode: None,
        },
        ScheduleUnit::Monthly => RuleSpec {
            unit,
            interval,
            hour,
            minute,
            anchor_at,
            weekdays: None,
            month_days: Some(month_days),
            months: None,
            monthly_mode: Some(MonthlyMode::Date),
        },
        ScheduleUnit::Yearly => RuleSpec {
            unit,
            interval,
            hour,
            minute,
            anchor_at,
            weekdays: None,
            month_days: Some(month_days),
            months: Some(months),
            monthly_mode: None,
        },
    }
}

/// Upstream `inferMinuteIntervalScheduleRule`: `*/N * * * *` schedules are
/// anchored to the creation/update instant instead of wall-clock ticks.
fn infer_minute_interval_rule(cron_expr: &str, anchor_at: i64) -> Option<RuleSpec> {
    let parts: Vec<&str> = cron_expr.split_whitespace().collect();
    if parts.len() != 5 {
        return None;
    }
    if parts[1] != "*" || parts[2] != "*" || parts[3] != "*" || parts[4] != "*" {
        return None;
    }
    let interval_token = parts[0].strip_prefix("*/")?;
    if interval_token.is_empty()
        || !interval_token.chars().all(|ch| ch.is_ascii_digit())
        || interval_token.starts_with('0')
    {
        return None;
    }
    let interval = interval_token.parse::<i64>().ok()?;
    if !(1..=max_rule_interval(ScheduleUnit::Minute)).contains(&interval) {
        return None;
    }
    let anchor = local_dt(anchor_at)?;
    Some(RuleSpec {
        unit: ScheduleUnit::Minute,
        interval,
        hour: anchor.hour() as i64,
        minute: anchor.minute() as i64,
        anchor_at,
        weekdays: None,
        month_days: None,
        months: None,
        monthly_mode: None,
    })
}

/// Generates a legal 5-field cron display placeholder when no compatible cron
/// was supplied (scheduleRule remains authoritative). Long intervals that cron
/// cannot express fall back to the anchor calendar slot instead of claiming a
/// wrong cadence.
fn compat_cron_for_rule(rule: &RuleSpec) -> String {
    let minute = rule.minute.clamp(0, 59);
    let hour = rule.hour.clamp(0, 23);
    let (anchor_hour, anchor_day, anchor_month) = match local_dt(rule.anchor_at) {
        Some(value) => (
            value.hour() as i64,
            value.day() as i64,
            value.month() as i64,
        ),
        None => (0, 1, 1),
    };
    let placeholder = || format!("{minute} {hour} {anchor_day} {anchor_month} *");
    match rule.unit {
        ScheduleUnit::Minute => {
            if rule.interval == 1 {
                "* * * * *".to_string()
            } else if (2..=59).contains(&rule.interval) {
                format!("*/{} * * * *", rule.interval)
            } else {
                placeholder()
            }
        }
        ScheduleUnit::Hourly => {
            if rule.interval == 1 {
                format!("{minute} * * * *")
            } else if (2..=23).contains(&rule.interval) {
                format!("{minute} */{} * * *", rule.interval)
            } else {
                format!("{minute} {anchor_hour} {anchor_day} {anchor_month} *")
            }
        }
        ScheduleUnit::Daily => {
            if rule.interval == 1 {
                format!("{minute} {hour} * * *")
            } else if (2..=31).contains(&rule.interval) {
                format!("{minute} {hour} */{} * *", rule.interval)
            } else {
                placeholder()
            }
        }
        ScheduleUnit::Weekly => {
            if rule.interval == 1 {
                let dow = rule
                    .weekdays
                    .as_ref()
                    .and_then(|values| values.first())
                    .copied()
                    .unwrap_or(1)
                    .clamp(0, 6);
                format!("{minute} {hour} * * {dow}")
            } else {
                placeholder()
            }
        }
        ScheduleUnit::Monthly => {
            if rule.interval == 1 && rule.monthly_mode != Some(MonthlyMode::Weekday) {
                let day = rule
                    .month_days
                    .as_ref()
                    .and_then(|values| values.first())
                    .copied()
                    .unwrap_or(1)
                    .clamp(1, 31);
                format!("{minute} {hour} {day} * *")
            } else {
                placeholder()
            }
        }
        ScheduleUnit::Yearly => {
            let month = rule
                .months
                .as_ref()
                .and_then(|values| values.first())
                .copied()
                .unwrap_or(anchor_month)
                .clamp(1, 12);
            let day = rule
                .month_days
                .as_ref()
                .and_then(|values| values.first())
                .copied()
                .unwrap_or(anchor_day)
                .clamp(1, 31);
            format!("{minute} {hour} {day} {month} *")
        }
    }
}

// ── 5-field cron parsing / validation ──────────────────────────────────────

#[derive(Debug, Clone, Copy)]
struct CronSchedule {
    minute: u64,
    hour: u64,
    day_of_month: u64,
    month: u64,
    day_of_week: u64,
}

fn parse_cron_field(field: &str, min: i64, max: i64, sunday_seven: bool) -> Option<u64> {
    let mut bits = 0u64;
    for part in field.split(',') {
        let part = part.trim();
        if part.is_empty() {
            return None;
        }
        let (range_part, step) = match part.split_once('/') {
            Some((base, step_text)) => {
                let step = step_text.parse::<i64>().ok().filter(|step| *step > 0)?;
                (base.trim(), step)
            }
            None => (part, 1),
        };
        if range_part.is_empty() {
            return None;
        }
        let (start, end) = if range_part == "*" {
            (min, max)
        } else if let Some((start_text, end_text)) = range_part.split_once('-') {
            let start = start_text.trim().parse::<i64>().ok()?;
            let end = end_text.trim().parse::<i64>().ok()?;
            if start > end || start < min || end > max {
                return None;
            }
            (start, end)
        } else {
            let value = range_part.parse::<i64>().ok()?;
            if value < min || value > max {
                return None;
            }
            if step != 1 || part.contains('/') {
                (value, max)
            } else {
                (value, value)
            }
        };
        let mut value = start;
        loop {
            let bit = if sunday_seven && value == 7 { 0 } else { value };
            if !(0..64).contains(&bit) {
                return None;
            }
            bits |= 1u64 << (bit as u32);
            if value >= end {
                break;
            }
            let next = value.checked_add(step)?;
            if next <= value || next > end {
                break;
            }
            value = next;
        }
    }
    if bits == 0 {
        None
    } else {
        Some(bits)
    }
}

impl CronSchedule {
    fn parse(expr: &str) -> Option<Self> {
        let fields: Vec<&str> = expr.split_whitespace().collect();
        if fields.len() != 5 {
            return None;
        }
        Some(Self {
            minute: parse_cron_field(fields[0], 0, 59, false)?,
            hour: parse_cron_field(fields[1], 0, 23, false)?,
            day_of_month: parse_cron_field(fields[2], 1, 31, false)?,
            month: parse_cron_field(fields[3], 1, 12, false)?,
            day_of_week: parse_cron_field(fields[4], 0, 7, true)?,
        })
    }

    fn next_after(&self, now: i64) -> Option<i64> {
        let local = local_dt(now)?;
        let start_date = local.date_naive();
        // Cover leap-year gaps across non-leap century years with a bounded
        // day scan; impossible dates fail fast without minute-by-minute loops.
        for day_offset in 0..=(366 * 9) {
            let date = start_date.checked_add_days(Days::new(day_offset))?;
            if self.month & (1u64 << date.month()) == 0 {
                continue;
            }
            if self.day_of_month & (1u64 << date.day()) == 0 {
                continue;
            }
            let dow = date.weekday().num_days_from_sunday();
            if self.day_of_week & (1u64 << dow) == 0 {
                continue;
            }
            for hour in 0..24u32 {
                if self.hour & (1u64 << hour) == 0 {
                    continue;
                }
                for minute in 0..60u32 {
                    if self.minute & (1u64 << minute) == 0 {
                        continue;
                    }
                    if let Some(ms) = local_ms_for_date(date, hour as i64, minute as i64) {
                        if ms > now {
                            return Some(ms);
                        }
                    }
                }
            }
        }
        None
    }
}

fn next_cron_time(now: i64, expr: &str) -> Option<i64> {
    CronSchedule::parse(expr)?.next_after(now)
}

fn validate_cron_expr(expr: &str, now: i64) -> Result<(), AutomationStoreError> {
    let schedule = CronSchedule::parse(expr)
        .ok_or_else(|| invalid_input("cronExpr is not a valid 5-field cron expression"))?;
    if schedule.next_after(now).is_none() {
        return Err(invalid_input(
            "cronExpr is not a valid 5-field cron expression",
        ));
    }
    Ok(())
}

// ── anchor-based calendar next-run computation ──────────────────────────────

fn local_dt(ms: i64) -> Option<chrono::DateTime<Local>> {
    Local.timestamp_millis_opt(ms).single()
}

fn local_ms_from_naive(naive: chrono::NaiveDateTime) -> Option<i64> {
    match Local.from_local_datetime(&naive) {
        chrono::LocalResult::Single(datetime) => Some(datetime.timestamp_millis()),
        chrono::LocalResult::Ambiguous(earliest, latest) => {
            Some(earliest.timestamp_millis().min(latest.timestamp_millis()))
        }
        chrono::LocalResult::None => None,
    }
}

fn local_ms_for_date(date: NaiveDate, hour: i64, minute: i64) -> Option<i64> {
    let hour = u32::try_from(hour).ok()?;
    let minute = u32::try_from(minute).ok()?;
    if hour > 23 || minute > 59 {
        return None;
    }
    let naive = date.and_hms_opt(hour, minute, 0)?;
    local_ms_from_naive(naive)
}

fn next_rule_minute(rule: &RuleSpec, now: i64) -> Option<i64> {
    let step = rule.interval.checked_mul(MINUTE_MS)?;
    if step <= 0 {
        return None;
    }
    let anchor = rule.anchor_at;
    let steps = if now < anchor {
        1
    } else {
        now.checked_sub(anchor)?.checked_div(step)?.checked_add(1)?
    };
    anchor.checked_add(steps.checked_mul(step)?)
}

fn next_rule_hourly(rule: &RuleSpec, now: i64) -> Option<i64> {
    let anchor = local_dt(rule.anchor_at)?;
    let minute = u32::try_from(rule.minute).ok()?;
    if minute > 59 {
        return None;
    }
    let base_naive = anchor.date_naive().and_hms_opt(anchor.hour(), minute, 0)?;
    let base = local_ms_from_naive(base_naive)?;
    let step = rule.interval.checked_mul(HOUR_MS)?;
    if step <= 0 {
        return None;
    }
    let diff = now.checked_sub(base)?;
    let steps = if diff < 0 {
        0
    } else {
        diff.checked_div(step)?.checked_add(1)?
    };
    base.checked_add(steps.checked_mul(step)?)
}

fn next_rule_daily(rule: &RuleSpec, now: i64) -> Option<i64> {
    let anchor = local_dt(rule.anchor_at)?;
    let now_dt = local_dt(now)?;
    let interval = rule.interval;
    if interval <= 0 {
        return None;
    }
    let anchor_date = anchor.date_naive();
    let now_date = now_dt.date_naive();
    let day_gap = now_date.signed_duration_since(anchor_date).num_days();
    let mut step = if day_gap <= 0 { 0 } else { day_gap / interval };
    for _ in 0..8 {
        let offset_days = step.checked_mul(interval)?;
        let days = u64::try_from(offset_days).ok()?;
        let date = anchor_date.checked_add_days(Days::new(days))?;
        if let Some(ms) = local_ms_for_date(date, rule.hour, rule.minute) {
            if ms > now {
                return Some(ms);
            }
        }
        step = step.checked_add(1)?;
    }
    None
}

fn next_rule_weekly(rule: &RuleSpec, now: i64) -> Option<i64> {
    let anchor = local_dt(rule.anchor_at)?;
    let now_dt = local_dt(now)?;
    let interval = rule.interval;
    if interval <= 0 {
        return None;
    }
    let weekdays = rule
        .weekdays
        .clone()
        .filter(|values| !values.is_empty())
        .unwrap_or_else(|| vec![1]);
    let mut offsets = Vec::with_capacity(weekdays.len());
    for day in weekdays {
        if !(0..=6).contains(&day) {
            return None;
        }
        offsets.push(((day + 6) % 7) as u64);
    }
    offsets.sort_unstable();
    offsets.dedup();
    let anchor_monday = anchor
        .date_naive()
        .checked_sub_days(Days::new(anchor.weekday().num_days_from_monday() as u64))?;
    let now_monday = now_dt
        .date_naive()
        .checked_sub_days(Days::new(now_dt.weekday().num_days_from_monday() as u64))?;
    let diff_days = now_monday.signed_duration_since(anchor_monday).num_days();
    let week_span = interval.checked_mul(7)?;
    if week_span <= 0 {
        return None;
    }
    let mut step_index = if diff_days <= 0 {
        0
    } else {
        diff_days / week_span
    };
    for _ in 0..6 {
        let week_days = step_index.checked_mul(week_span)?;
        let days = u64::try_from(week_days).ok()?;
        let week_monday = anchor_monday.checked_add_days(Days::new(days))?;
        for offset in &offsets {
            let date = week_monday.checked_add_days(Days::new(*offset))?;
            if let Some(ms) = local_ms_for_date(date, rule.hour, rule.minute) {
                if ms > now {
                    return Some(ms);
                }
            }
        }
        step_index = step_index.checked_add(1)?;
    }
    None
}

fn next_rule_monthly(rule: &RuleSpec, now: i64) -> Option<i64> {
    let anchor = local_dt(rule.anchor_at)?;
    let now_dt = local_dt(now)?;
    let interval = rule.interval;
    if !(1..=MAX_LEGACY_SCHEDULE_INTERVAL).contains(&interval) {
        return None;
    }
    let anchor_index = anchor.year() as i64 * 12 + (anchor.month() as i64 - 1);
    let now_index = now_dt.year() as i64 * 12 + (now_dt.month() as i64 - 1);
    let mut k = if now_index <= anchor_index {
        0
    } else {
        (now_index - anchor_index) / interval
    };
    let mut iterations = 0usize;
    loop {
        let offset = k.checked_mul(interval)?;
        if offset > MAX_MONTHLY_OFFSET {
            return None;
        }
        iterations += 1;
        if iterations > 1_300 {
            return None;
        }
        let month_index = anchor_index.checked_add(offset)?;
        let year = i32::try_from(month_index.div_euclid(12)).ok()?;
        let month = (month_index.rem_euclid(12) + 1) as u32;
        if rule.monthly_mode == Some(MonthlyMode::Weekday) {
            let weekday = rule
                .weekdays
                .as_ref()
                .and_then(|values| values.first())
                .copied()
                .unwrap_or(1);
            if !(0..=6).contains(&weekday) {
                return None;
            }
            let first = NaiveDate::from_ymd_opt(year, month, 1)?;
            let first_dow = first.weekday().num_days_from_sunday() as i64;
            let delta = (weekday - first_dow).rem_euclid(7);
            let date = first.checked_add_days(Days::new(delta as u64))?;
            if let Some(ms) = local_ms_for_date(date, rule.hour, rule.minute) {
                if ms > now {
                    return Some(ms);
                }
            }
        } else {
            let mut days = rule
                .month_days
                .clone()
                .filter(|values| !values.is_empty())
                .unwrap_or_else(|| vec![1]);
            for day in &days {
                if !(1..=31).contains(day) {
                    return None;
                }
            }
            days.sort_unstable();
            days.dedup();
            for day in days {
                let Ok(day) = u32::try_from(day) else {
                    continue;
                };
                let Some(date) = NaiveDate::from_ymd_opt(year, month, day) else {
                    continue;
                };
                if let Some(ms) = local_ms_for_date(date, rule.hour, rule.minute) {
                    if ms > now {
                        return Some(ms);
                    }
                }
            }
        }
        k = k.checked_add(1)?;
    }
}

fn next_rule_yearly(rule: &RuleSpec, now: i64) -> Option<i64> {
    let anchor = local_dt(rule.anchor_at)?;
    let now_dt = local_dt(now)?;
    let interval = rule.interval;
    if !(1..=MAX_LEGACY_SCHEDULE_INTERVAL).contains(&interval) {
        return None;
    }
    let target_month = rule
        .months
        .as_ref()
        .and_then(|values| values.first())
        .copied()
        .unwrap_or(anchor.month() as i64);
    if !(1..=12).contains(&target_month) {
        return None;
    }
    let target_day = rule
        .month_days
        .as_ref()
        .and_then(|values| values.first())
        .copied()
        .unwrap_or(anchor.day() as i64);
    if !(1..=31).contains(&target_day) {
        return None;
    }
    let anchor_year = anchor.year() as i64;
    let now_year = now_dt.year() as i64;
    let mut k = if now_year <= anchor_year {
        0
    } else {
        (now_year - anchor_year) / interval
    };
    let mut iterations = 0usize;
    loop {
        let offset = k.checked_mul(interval)?;
        if offset >= MAX_YEARLY_OFFSET {
            return None;
        }
        iterations += 1;
        if iterations > 500 {
            return None;
        }
        let year = anchor_year.checked_add(offset)?;
        let Ok(year) = i32::try_from(year) else {
            return None;
        };
        let Ok(month) = u32::try_from(target_month) else {
            return None;
        };
        let Ok(day) = u32::try_from(target_day) else {
            return None;
        };
        if let Some(date) = NaiveDate::from_ymd_opt(year, month, day) {
            if let Some(ms) = local_ms_for_date(date, rule.hour, rule.minute) {
                if ms > now {
                    return Some(ms);
                }
            }
        }
        k = k.checked_add(1)?;
    }
}

fn compute_rule_next_run_at(rule: &RuleSpec, now: i64) -> Option<i64> {
    if rule.interval <= 0 {
        return None;
    }
    match rule.unit {
        ScheduleUnit::Minute => next_rule_minute(rule, now),
        ScheduleUnit::Hourly => next_rule_hourly(rule, now),
        ScheduleUnit::Daily => next_rule_daily(rule, now),
        ScheduleUnit::Weekly => next_rule_weekly(rule, now),
        ScheduleUnit::Monthly => next_rule_monthly(rule, now),
        ScheduleUnit::Yearly => next_rule_yearly(rule, now),
    }
}

fn compute_record_next_run_at(existing: &Json, now: i64) -> Result<i64, AutomationStoreError> {
    let cron = existing
        .get("cronExpr")
        .and_then(Json::as_str)
        .unwrap_or("")
        .trim();
    let rule = existing
        .get("scheduleRule")
        .filter(|value| value.is_object());
    if rule.is_none() && cron.is_empty() {
        return Err(invalid_input(
            "cronExpr, scheduleRule or relativeDelayMinutes is required",
        ));
    }
    compute_next_run_at(now, cron, rule, None).ok_or_else(|| {
        if rule.is_some() {
            invalid_input("scheduleRule is not supported or invalid")
        } else {
            invalid_input("cronExpr is not a valid 5-field cron expression")
        }
    })
}

fn compute_update_next_run_at(
    now: i64,
    effective_cron: &str,
    explicit_rule: Option<&Option<RuleSpec>>,
    existing_rule_obj: Option<&Json>,
    has_existing_rule: bool,
) -> Result<i64, AutomationStoreError> {
    let compute_from_cron = |cron: &str| {
        if cron.trim().is_empty() {
            return Err(invalid_input(
                "cronExpr is not a valid 5-field cron expression",
            ));
        }
        next_cron_time(now, cron)
            .ok_or_else(|| invalid_input("cronExpr is not a valid 5-field cron expression"))
    };
    if let Some(rule_opt) = explicit_rule {
        return match rule_opt {
            Some(rule) => compute_rule_next_run_at(rule, now)
                .ok_or_else(|| invalid_input("scheduleRule does not produce a future run time")),
            None => compute_from_cron(effective_cron),
        };
    }
    if has_existing_rule {
        let rule_obj = existing_rule_obj
            .ok_or_else(|| invalid_input("scheduleRule is not supported or invalid"))?;
        let spec = RuleSpec::from_json_tolerant(rule_obj, now)
            .ok_or_else(|| invalid_input("scheduleRule is not supported or invalid"))?;
        return compute_rule_next_run_at(&spec, now)
            .ok_or_else(|| invalid_input("scheduleRule does not produce a future run time"));
    }
    compute_from_cron(effective_cron)
}

pub(crate) fn compute_next_run_at(
    now: i64,
    cron_expr: &str,
    schedule_rule: Option<&Json>,
    relative_delay_minutes: Option<i64>,
) -> Option<i64> {
    if let Some(rule) = schedule_rule {
        let spec = RuleSpec::from_json_tolerant(rule, now)?;
        return compute_rule_next_run_at(&spec, now);
    }
    let trimmed = cron_expr.trim();
    if !trimmed.is_empty() {
        return next_cron_time(now, trimmed);
    }
    let minutes = relative_delay_minutes?;
    if !(1..=MAX_DELAY_MINUTES).contains(&minutes) {
        return None;
    }
    now.checked_add(minutes.checked_mul(MINUTE_MS)?)
}

/// Helper used by `automation_methods` when building an `AutomationWorkspace`
/// from RPC parameters.
pub(crate) fn workspace_from_params(
    params: &Json,
) -> Result<AutomationWorkspace, witcode_rpc::Error> {
    let target = crate::wire::WorkspaceTarget::from_params(params)?;
    AutomationWorkspace::new(target.workspace_path, target.workspace_identity)
        .map_err(AutomationStoreError::into_rpc_error)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn local_ts(year: i32, month: u32, day: u32, hour: u32, minute: u32, second: u32) -> i64 {
        let date = NaiveDate::from_ymd_opt(year, month, day).expect("valid date");
        let naive = date
            .and_hms_opt(hour, minute, second)
            .expect("valid local time");
        match Local.from_local_datetime(&naive) {
            chrono::LocalResult::Single(datetime) => datetime.timestamp_millis(),
            chrono::LocalResult::Ambiguous(earliest, latest) => {
                earliest.timestamp_millis().min(latest.timestamp_millis())
            }
            chrono::LocalResult::None => panic!("local time does not exist in this timezone"),
        }
    }

    fn next_for(rule: Json, now: i64) -> Option<i64> {
        compute_next_run_at(now, "", Some(&rule), None)
    }

    #[test]
    fn workspace_key_prefers_trimmed_identity() {
        let workspace = AutomationWorkspace::new(" /tmp/ws ", Some(" remote-1 ".into()))
            .expect("valid workspace");
        assert_eq!(workspace.workspace_path, "/tmp/ws");
        assert_eq!(workspace.workspace_identity.as_deref(), Some("remote-1"));
        assert_eq!(workspace.workspace_key, "remote-1");

        let local = AutomationWorkspace::new("/tmp/ws", Some("   ".into())).unwrap();
        assert_eq!(local.workspace_identity, None);
        assert_eq!(local.workspace_key, "/tmp/ws");
        assert!(AutomationWorkspace::new("  ", None).is_err());
    }

    #[test]
    fn compute_minute_and_hourly_rules_anchor_correctly() {
        let anchor = local_ts(2025, 6, 15, 10, 30, 0);
        let minute_rule = json!({
            "unit": "minute",
            "interval": 5,
            "hour": 10,
            "minute": 30,
            "anchorAt": anchor
        });
        let expected_5 = anchor + 5 * MINUTE_MS;
        assert_eq!(next_for(minute_rule.clone(), anchor), Some(expected_5));
        assert_eq!(
            next_for(minute_rule.clone(), anchor + 5 * MINUTE_MS),
            Some(anchor + 10 * MINUTE_MS)
        );
        assert_eq!(next_for(minute_rule.clone(), anchor + 1), Some(expected_5));
        assert_eq!(next_for(minute_rule, anchor - 1_000), Some(expected_5));
        // Legacy minute rules missing display fields still compute.
        let legacy_minute = json!({"unit": "minute", "interval": 5, "anchorAt": anchor});
        assert_eq!(next_for(legacy_minute, anchor), Some(expected_5));

        let hourly_anchor = local_ts(2025, 6, 15, 10, 30, 20);
        let hourly_rule = json!({
            "unit": "hourly",
            "interval": 2,
            "hour": 0,
            "minute": 15,
            "anchorAt": hourly_anchor
        });
        // Base is anchor's date/hour with minute=15 => 10:15:00; now 10:30
        // has passed the base, so the next 2-hour tick is 12:15.
        assert_eq!(
            next_for(hourly_rule.clone(), hourly_anchor),
            Some(local_ts(2025, 6, 15, 12, 15, 0))
        );
        // Before the base time the base itself is the next occurrence.
        assert_eq!(
            next_for(hourly_rule.clone(), local_ts(2025, 6, 15, 10, 0, 0)),
            Some(local_ts(2025, 6, 15, 10, 15, 0))
        );
        assert_eq!(
            next_for(hourly_rule, local_ts(2025, 6, 15, 12, 15, 0)),
            Some(local_ts(2025, 6, 15, 14, 15, 0))
        );
    }

    #[test]
    fn compute_daily_and_weekly_rules_with_interval_phase() {
        let anchor = local_ts(2025, 6, 15, 10, 30, 0);
        let daily_rule = json!({
            "unit": "daily",
            "interval": 3,
            "hour": 9,
            "minute": 0,
            "anchorAt": anchor
        });
        // 09:00 on the anchor day has passed -> anchor date + 3 days.
        assert_eq!(
            next_for(daily_rule.clone(), anchor),
            Some(local_ts(2025, 6, 18, 9, 0, 0))
        );
        assert_eq!(
            next_for(daily_rule.clone(), local_ts(2025, 6, 15, 8, 0, 0)),
            Some(local_ts(2025, 6, 15, 9, 0, 0))
        );
        assert_eq!(
            next_for(daily_rule, local_ts(2025, 6, 18, 10, 0, 0)),
            Some(local_ts(2025, 6, 21, 9, 0, 0))
        );

        let weekly_anchor = local_ts(2025, 6, 18, 10, 0, 0); // Wednesday
        let weekly_rule = json!({
            "unit": "weekly",
            "interval": 2,
            "hour": 9,
            "minute": 15,
            "weekdays": [1, 3],
            "anchorAt": weekly_anchor
        });
        // Week 0 is Jun 16-22; Wednesday 09:15 already passed, so the next
        // scheduled week is Jun 30 (week 2) Monday 09:15.
        assert_eq!(
            next_for(weekly_rule.clone(), weekly_anchor),
            Some(local_ts(2025, 6, 30, 9, 15, 0))
        );
        assert_eq!(
            next_for(weekly_rule.clone(), local_ts(2025, 6, 16, 8, 0, 0)),
            Some(local_ts(2025, 6, 16, 9, 15, 0))
        );

        // Sunday (0) sorts after Monday in offset order even though its numeric
        // weekday is lower; the earliest future slot must still win.
        let ordering_rule = json!({
            "unit": "weekly",
            "interval": 1,
            "hour": 9,
            "minute": 15,
            "weekdays": [0, 1],
            "anchorAt": weekly_anchor
        });
        assert_eq!(
            next_for(ordering_rule, local_ts(2025, 6, 22, 10, 0, 0)),
            Some(local_ts(2025, 6, 23, 9, 15, 0))
        );
    }

    #[test]
    fn compute_monthly_and_yearly_rules_with_modes() {
        let jan_anchor = local_ts(2025, 1, 15, 0, 0, 0);
        let monthly_rule = json!({
            "unit": "monthly",
            "interval": 2,
            "hour": 8,
            "minute": 30,
            "monthDays": [31, 1],
            "monthlyMode": "date",
            "anchorAt": jan_anchor
        });
        assert_eq!(
            next_for(monthly_rule.clone(), local_ts(2025, 1, 20, 0, 0, 0)),
            Some(local_ts(2025, 1, 31, 8, 30, 0))
        );
        // February is skipped (interval 2 => every other calendar month).
        assert_eq!(
            next_for(monthly_rule, local_ts(2025, 2, 1, 9, 0, 0)),
            Some(local_ts(2025, 3, 1, 8, 30, 0))
        );

        // Day 31 is skipped in months without 31 days.
        let invalid_day_rule = json!({
            "unit": "monthly",
            "interval": 2,
            "hour": 9,
            "minute": 0,
            "monthDays": [31],
            "anchorAt": local_ts(2025, 4, 15, 0, 0, 0)
        });
        assert_eq!(
            next_for(invalid_day_rule, local_ts(2025, 4, 20, 0, 0, 0)),
            Some(local_ts(2025, 8, 31, 9, 0, 0))
        );

        let weekday_rule = json!({
            "unit": "monthly",
            "interval": 1,
            "hour": 9,
            "minute": 0,
            "weekdays": [1],
            "monthlyMode": "weekday",
            "anchorAt": jan_anchor
        });
        // First Monday of February 2025 is Feb 3.
        assert_eq!(
            next_for(weekday_rule, local_ts(2025, 1, 20, 0, 0, 0)),
            Some(local_ts(2025, 2, 3, 9, 0, 0))
        );

        let leap_rule = json!({
            "unit": "yearly",
            "interval": 1,
            "hour": 9,
            "minute": 0,
            "months": [2],
            "monthDays": [29],
            "anchorAt": local_ts(2024, 3, 1, 0, 0, 0)
        });
        // 2024-02-29 already passed; 2025-2027 have no Feb 29 => 2028.
        assert_eq!(
            next_for(leap_rule, local_ts(2024, 3, 1, 10, 0, 0)),
            Some(local_ts(2028, 2, 29, 9, 0, 0))
        );

        let yearly_rule = json!({
            "unit": "yearly",
            "interval": 1,
            "hour": 9,
            "minute": 0,
            "months": [6],
            "monthDays": [15],
            "anchorAt": local_ts(2025, 6, 15, 10, 0, 0)
        });
        assert_eq!(
            next_for(yearly_rule, local_ts(2025, 6, 15, 10, 0, 0)),
            Some(local_ts(2026, 6, 15, 9, 0, 0))
        );
    }

    #[test]
    fn compute_legacy_aliases_and_unknown_units() {
        let now = local_ts(2025, 6, 15, 10, 30, 0);
        for rule in [
            json!({"unit": "year", "interval": 1}),
            json!({"unit": "hour", "interval": 2}),
            json!({"unit": "day", "interval": 1, "hour": 9, "minute": 0}),
            json!({"unit": "week", "interval": 2, "hour": 9, "minute": 0, "weekdays": [1]}),
            json!({"unit": "month", "interval": 1}),
            json!({"unit": "monthly", "interval": 2, "hour": 0, "minute": 0, "monthDays": [15], "anchorAt": now}),
            json!({"unit": "yearly", "interval": 1, "hour": 0, "minute": 0, "anchorAt": now}),
        ] {
            let next = next_for(rule.clone(), now).unwrap_or_else(|| panic!("rule: {rule}"));
            assert!(next > now, "rule must yield a future run: {rule}");
        }

        assert_eq!(
            next_for(json!({"unit": "fortnight", "interval": 1}), now),
            None
        );
        assert_eq!(
            next_for(
                json!({"unit": "minute", "interval": 5, "anchorAt": i64::MAX}),
                now
            ),
            None
        );
        assert_eq!(
            next_for(
                json!({"unit": "minute", "interval": 5, "anchorAt": i64::MIN}),
                now
            ),
            None
        );
        assert_eq!(
            next_for(
                json!({"unit": "day", "interval": 9_000_000_000_000_000_000i64, "hour": 0, "minute": 0, "anchorAt": now}),
                now
            ),
            None
        );
        assert_eq!(
            next_for(
                json!({"unit": "minute", "interval": i64::MAX, "anchorAt": now}),
                now
            ),
            None
        );
        assert_eq!(
            next_for(
                json!({"unit": "day", "interval": -5, "hour": 0, "minute": 0, "anchorAt": now}),
                now
            ),
            None
        );
        assert_eq!(next_for(json!({"interval": 1}), now), None);
        assert_eq!(next_for(json!(42), now), None);
    }

    #[test]
    fn cron_parsing_and_bounds() {
        let now = local_ts(2025, 6, 15, 10, 0, 0);
        assert_eq!(
            next_cron_time(now, "0 9 * * *"),
            Some(local_ts(2025, 6, 16, 9, 0, 0))
        );
        assert_eq!(
            next_cron_time(local_ts(2025, 6, 15, 10, 3, 0), "*/5 * * * *"),
            Some(local_ts(2025, 6, 15, 10, 5, 0))
        );
        assert_eq!(
            next_cron_time(local_ts(2025, 3, 1, 0, 0, 0), "0 0 29 2 *"),
            Some(local_ts(2028, 2, 29, 0, 0, 0))
        );
        // Sunday 7 and numeric 0 are equivalent.
        assert_eq!(
            next_cron_time(now, "0 9 * * 7"),
            Some(local_ts(2025, 6, 22, 9, 0, 0))
        );
        // Ranges: Saturday -> next Monday.
        assert_eq!(
            next_cron_time(local_ts(2025, 6, 14, 10, 0, 0), "0 9 * * 1-5"),
            Some(local_ts(2025, 6, 16, 9, 0, 0))
        );

        assert_eq!(next_cron_time(now, "0 0 31 2 *"), None);
        assert_eq!(next_cron_time(now, "not a cron"), None);
        assert_eq!(next_cron_time(now, "60 * * * *"), None);
        assert_eq!(next_cron_time(now, "* * * *"), None);
        assert_eq!(next_cron_time(now, "*/0 * * * *"), None);
        assert_eq!(next_cron_time(now, "5-1 * * * *"), None);
        assert!(validate_cron_expr("0 0 31 2 *", now).is_err());
        assert!(validate_cron_expr("0 9 * * *", now).is_ok());
    }

    #[test]
    fn schedule_rule_strict_validation() {
        let anchor = local_ts(2025, 6, 15, 10, 0, 0);
        let valid_rules = [
            json!({"unit": "minute", "interval": 5, "hour": 10, "minute": 0, "anchorAt": anchor}),
            json!({"unit": "hourly", "interval": 2, "hour": 0, "minute": 15, "anchorAt": anchor}),
            json!({"unit": "daily", "interval": 3, "hour": 9, "minute": 0, "anchorAt": anchor}),
            json!({"unit": "weekly", "interval": 2, "hour": 9, "minute": 0, "weekdays": [1], "anchorAt": anchor}),
            json!({"unit": "monthly", "interval": 2, "hour": 9, "minute": 0, "monthDays": [1, 15], "monthlyMode": "date", "anchorAt": anchor}),
            json!({"unit": "monthly", "interval": 2, "hour": 9, "minute": 0, "weekdays": [1], "monthlyMode": "weekday", "anchorAt": anchor}),
            json!({"unit": "yearly", "interval": 1, "hour": 9, "minute": 0, "months": [6], "monthDays": [15], "anchorAt": anchor}),
        ];
        for rule in valid_rules {
            RuleSpec::from_json_strict(&rule)
                .unwrap_or_else(|error| panic!("rule should be valid {rule}: {error}"));
        }
        // Boundary values: minute rules share the 525600 delay bound (300/1440
        // delay rewrites must round-trip); other units use 1200 (monthly
        // upstream bound) and daily 201 is legal again.
        for rule in [
            json!({"unit": "minute", "interval": 300, "hour": 9, "minute": 0, "anchorAt": anchor}),
            json!({"unit": "minute", "interval": 1440, "hour": 9, "minute": 0, "anchorAt": anchor}),
            json!({"unit": "minute", "interval": 525600, "hour": 9, "minute": 0, "anchorAt": anchor}),
            json!({"unit": "daily", "interval": 201, "hour": 9, "minute": 0, "anchorAt": anchor}),
            json!({"unit": "daily", "interval": 1200, "hour": 9, "minute": 0, "anchorAt": anchor}),
            json!({"unit": "monthly", "interval": 1200, "hour": 9, "minute": 0, "monthDays": [1], "anchorAt": anchor}),
        ] {
            RuleSpec::from_json_strict(&rule)
                .unwrap_or_else(|error| panic!("boundary rule should be valid {rule}: {error}"));
        }

        let invalid_rules = [
            json!({"unit": "day", "interval": 1, "hour": 9, "minute": 0, "anchorAt": anchor}),
            json!({"unit": "bogus", "interval": 1, "hour": 9, "minute": 0, "anchorAt": anchor}),
            json!({"unit": "daily", "interval": 1, "hour": 9, "anchorAt": anchor}),
            json!({"unit": "daily", "interval": 1, "hour": 9, "minute": 0}),
            json!({"unit": "daily", "interval": 0, "hour": 9, "minute": 0, "anchorAt": anchor}),
            json!({"unit": "daily", "interval": -1, "hour": 9, "minute": 0, "anchorAt": anchor}),
            json!({"unit": "daily", "interval": 1201, "hour": 9, "minute": 0, "anchorAt": anchor}),
            json!({"unit": "minute", "interval": 525601, "hour": 9, "minute": 0, "anchorAt": anchor}),
            json!({"unit": "daily", "interval": i64::MAX, "hour": 9, "minute": 0, "anchorAt": anchor}),
            json!({"unit": "daily", "interval": "5", "hour": 9, "minute": 0, "anchorAt": anchor}),
            json!({"unit": "daily", "interval": 1.5, "hour": 9, "minute": 0, "anchorAt": anchor}),
            json!({"unit": "daily", "interval": 1, "hour": 24, "minute": 0, "anchorAt": anchor}),
            json!({"unit": "daily", "interval": 1, "hour": 9, "minute": 60, "anchorAt": anchor}),
            json!({"unit": "daily", "interval": 1, "hour": 9, "minute": 0, "anchorAt": anchor, "extra": 1}),
            json!({"unit": "daily", "interval": 1, "hour": 9, "minute": 0, "anchorAt": i64::MAX}),
            json!({"unit": "weekly", "interval": 1, "hour": 9, "minute": 0, "anchorAt": anchor}),
            json!({"unit": "weekly", "interval": 1, "hour": 9, "minute": 0, "weekdays": [], "anchorAt": anchor}),
            json!({"unit": "weekly", "interval": 1, "hour": 9, "minute": 0, "weekdays": [7], "anchorAt": anchor}),
            json!({"unit": "monthly", "interval": 1, "hour": 9, "minute": 0, "anchorAt": anchor}),
            json!({"unit": "monthly", "interval": 1, "hour": 9, "minute": 0, "monthDays": [32], "anchorAt": anchor}),
            json!({"unit": "monthly", "interval": 1, "hour": 9, "minute": 0, "monthDays": [1], "monthlyMode": "weekday", "anchorAt": anchor}),
            json!({"unit": "monthly", "interval": 1, "hour": 9, "minute": 0, "monthDays": [1], "monthlyMode": "yearly", "anchorAt": anchor}),
            json!({"unit": "yearly", "interval": 1, "hour": 9, "minute": 0, "months": [13], "anchorAt": anchor}),
        ];
        for rule in invalid_rules {
            let error = RuleSpec::from_json_strict(&rule)
                .err()
                .unwrap_or_else(|| panic!("rule should be rejected: {rule}"));
            assert_eq!(error.kind(), AutomationStoreErrorKind::InvalidInput);
        }
    }

    #[test]
    fn builders_produce_canonical_shared_schema_rules() {
        let anchor = local_ts(2025, 6, 18, 10, 30, 20);

        let (cron, delay_rule) = build_relative_delay_schedule(7, anchor).expect("delay rule");
        assert_eq!(cron.split_whitespace().count(), 5);
        let delay_json = delay_rule.to_json();
        assert_eq!(delay_json["unit"], json!("minute"));
        assert_eq!(delay_json["interval"], json!(7));
        assert!(delay_json["hour"].as_i64().is_some());
        assert!(delay_json["minute"].as_i64().is_some());
        assert_eq!(delay_json["anchorAt"], json!(anchor));
        assert!(CronSchedule::parse(&cron).is_some());

        let daily = build_interval_schedule_rule(ScheduleUnit::Daily, 40, "0 9 * * *", anchor);
        let daily_json = daily.to_json();
        assert_eq!(daily_json["unit"], json!("daily"));
        assert_eq!(daily_json["interval"], json!(40));
        assert_eq!(daily_json["hour"], json!(9));
        assert_eq!(daily_json["minute"], json!(0));
        assert_eq!(daily_json["anchorAt"], json!(anchor));

        let hourly = build_interval_schedule_rule(ScheduleUnit::Hourly, 2, "20 * * * *", anchor);
        let hourly_json = hourly.to_json();
        assert_eq!(hourly_json["unit"], json!("hourly"));
        assert_eq!(hourly_json["hour"], json!(0));
        assert_eq!(hourly_json["minute"], json!(20));

        let weekly = build_interval_schedule_rule(ScheduleUnit::Weekly, 2, "30 8 * * 1,3", anchor);
        let weekly_json = weekly.to_json();
        assert_eq!(weekly_json["unit"], json!("weekly"));
        assert_eq!(weekly_json["hour"], json!(8));
        assert_eq!(weekly_json["minute"], json!(30));
        assert_eq!(weekly_json["weekdays"], json!([1, 3]));

        let monthly =
            build_interval_schedule_rule(ScheduleUnit::Monthly, 2, "15 7 1,15 * *", anchor);
        let monthly_json = monthly.to_json();
        assert_eq!(monthly_json["unit"], json!("monthly"));
        assert_eq!(monthly_json["monthDays"], json!([1, 15]));
        assert_eq!(monthly_json["monthlyMode"], json!("date"));

        let yearly = build_interval_schedule_rule(ScheduleUnit::Yearly, 1, "0 6 15 6 *", anchor);
        let yearly_json = yearly.to_json();
        assert_eq!(yearly_json["unit"], json!("yearly"));
        assert_eq!(yearly_json["months"], json!([6]));
        assert_eq!(yearly_json["monthDays"], json!([15]));

        for rule in [&daily, &hourly, &weekly, &monthly, &yearly] {
            let cron = compat_cron_for_rule(rule);
            assert!(
                CronSchedule::parse(&cron).is_some(),
                "compat cron must be legal: {cron}"
            );
            assert!(validate_cron_expr(&cron, anchor).is_ok());
        }

        let inferred = infer_minute_interval_rule("*/10 * * * *", anchor).expect("inferred");
        assert_eq!(inferred.unit, ScheduleUnit::Minute);
        assert_eq!(inferred.interval, 10);
        assert_eq!(inferred.to_json()["unit"], json!("minute"));
        assert!(infer_minute_interval_rule("*/0 * * * *", anchor).is_none());
        let inferred_large =
            infer_minute_interval_rule("*/300 * * * *", anchor).expect("minute interval 300");
        assert_eq!(inferred_large.interval, 300);
        let inferred_max =
            infer_minute_interval_rule("*/525600 * * * *", anchor).expect("max minute interval");
        assert_eq!(inferred_max.interval, 525600);
        assert!(infer_minute_interval_rule("*/525601 * * * *", anchor).is_none());
        assert!(infer_minute_interval_rule("0 9 * * *", anchor).is_none());
    }
}
