//! Tool-facing [`AutomationPort`] implementation backed by the local
//! `tasks-index.sqlite` automation store.
//!
//! `witcode-host`/`src-tauri` cannot depend on the reverse direction (`host` is
//! a dependency of this crate), so the port lives here and is attached to the
//! host tool runtime from the desktop host assembly. All record reads/writes
//! go through [`AutomationStore`] so the RPC methods (`automation_methods.rs`)
//! and the Cron tools share one source of truth.
//!
//! Workspace scope is mandatory: a port is either constructed/bound for a
//! specific turn workspace ([`HostAutomationPort::bind_workspace`],
//! [`HostAutomationPort::for_service_in_workspace`],
//! [`automation_port_for_workspace`]) or resolves the turn's workspace from
//! the `ToolContext::session_id` ([`HostAutomationPort::for_service_resolving_sessions`],
//! [`automation_port_for_sessions`], used by the desktop host where
//! `ToolContext` does not yet carry `workspaceIdentity`) and fails closed with
//! `PermissionDenied` for unknown sessions. An unbound port never falls back to
//! `ToolContext::workspace_root`, because that path loses remote
//! `workspaceIdentity` and silently splits the tool view from the RPC view.
//!
//! Direct port calls mirror the field validation of the `witcode-tools` Cron
//! handlers and report violations as `CoreErrorType::InvalidInput`; handler
//! invocations validate first and surface `ToolHandlerFailure` before reaching
//! the port.

use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::{Arc, Mutex};

use serde_json::{json, Map, Value as Json};

use witcode_tools::{AutomationPort, CoreError, CoreErrorType, ToolContext};

use crate::automation_store::{
    AutomationCreateRequest, AutomationDeleteRequest, AutomationPauseRequest, AutomationStore,
    AutomationStoreError, AutomationStoreErrorKind, AutomationUpdateRequest, AutomationWorkspace,
    SqliteAutomationStore, AUTOMATION_CREATE_LIMIT_CODE, MAX_CARRIER_INTERVAL,
};
use crate::service::WitCodeAgentService;
use crate::state::InnerState;

const CREATE_ALLOWED_FIELDS: &[&str] = &[
    "cron",
    "delayMinutes",
    "prompt",
    "title",
    "recurring",
    "maxRuns",
    "intervalUnit",
    "interval",
];

const UPDATE_ALLOWED_FIELDS: &[&str] = &[
    "id",
    "cron",
    "prompt",
    "title",
    "recurring",
    "maxRuns",
    "intervalUnit",
    "interval",
];

const INTERVAL_UNITS: &[&str] = &["minute", "hourly", "daily", "weekly", "monthly", "yearly"];

const PAUSE_SELF_UNAVAILABLE: &str =
    "CronPauseSelf is only available while running a scheduled automation.";

const UNBOUND_WORKSPACE_ERROR: &str = "AutomationPort is not bound to a workspace; bind the turn's workspace (workspacePath + workspaceIdentity) with HostAutomationPort::bind_workspace or automation_port_for_workspace before invoking automation tools.";

/// [`AutomationPort`] implementation using [`SqliteAutomationStore`].
///
/// The workspace scope must be bound explicitly with
/// [`HostAutomationPort::bind_workspace`] (or by constructing the port via
/// [`HostAutomationPort::for_service_in_workspace`] /
/// [`automation_port_for_workspace`]). Hosts that support remote workspace
/// identities should construct a per-turn port bound to the turn's
/// `workspace_path` + `workspace_identity` so
/// `workspace_key = workspaceIdentity || workspacePath` stays identical to
/// the RPC methods. An unbound port rejects every operation.
pub struct HostAutomationPort {
    store: Arc<dyn AutomationStore>,
    workspace: Option<AutomationWorkspace>,
    /// When set (and no explicit `workspace` is bound), each tool call
    /// resolves the workspace from `ToolContext::session_id` via the persisted
    /// session row (`directory` + `workspace_id`, rejecting soft-deleted rows)
    /// or the service's in-memory session→workspace map. Unknown sessions
    /// still fail closed.
    session_resolver: Option<Arc<SessionWorkspaceResolver>>,
    /// Shared service state used to cancel in-flight automation turns when a
    /// CronDelete/CronPauseSelf tool pauses or deletes an automation.
    inner_state: Option<Arc<Mutex<InnerState>>>,
}

/// Resolves a session's workspace excluding `ToolContext::workspace_root`
/// (which loses remote `workspaceIdentity`). Checks the persisted
/// `session.directory` + `session.workspace_id` row first (soft-deleted rows
/// are rejected and storage failures are surfaced, never folded into
/// "unknown"), then falls back to the service's recorded
/// `session_workspaces` + `workspace_targets` pairs for sessions that have
/// not been persisted yet.
struct SessionWorkspaceResolver {
    inner: Arc<Mutex<InnerState>>,
    session_db_path: PathBuf,
}

enum SqliteWorkspaceLookup {
    Missing,
    Deleted,
    Found(AutomationWorkspace),
}

impl SessionWorkspaceResolver {
    fn resolve(&self, session_id: &str) -> Result<AutomationWorkspace, AutomationStoreError> {
        match self.workspace_from_sqlite(session_id)? {
            SqliteWorkspaceLookup::Found(workspace) => return Ok(workspace),
            SqliteWorkspaceLookup::Deleted => {
                return Err(AutomationStoreError::permission_denied(format!(
                    "AutomationPort cannot resolve a workspace for session `{session_id}`; the session has been deleted."
                )));
            }
            SqliteWorkspaceLookup::Missing => {}
        }
        self.workspace_from_memory(session_id).ok_or_else(|| {
            AutomationStoreError::permission_denied(format!(
                "AutomationPort cannot resolve a workspace for session `{session_id}`; the session is not bound to a known workspace (workspacePath + workspaceIdentity)."
            ))
        })
    }

    fn workspace_from_memory(&self, session_id: &str) -> Option<AutomationWorkspace> {
        let state = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let key = state.workspace_for_session(session_id)?;
        let (path, identity) = state.workspace_targets.get(key)?;
        let workspace = AutomationWorkspace::new(path.clone(), identity.clone()).ok()?;
        (workspace.workspace_key == key).then_some(workspace)
    }

    fn workspace_from_sqlite(
        &self,
        session_id: &str,
    ) -> Result<SqliteWorkspaceLookup, AutomationStoreError> {
        let binding = crate::session_methods::read_persisted_session_workspace_binding(
            &self.session_db_path,
            session_id,
        )
        .map_err(AutomationStoreError::storage)?;
        let Some(binding) = binding else {
            return Ok(SqliteWorkspaceLookup::Missing);
        };
        if binding.deleted {
            return Ok(SqliteWorkspaceLookup::Deleted);
        }
        let Some(directory) = binding.directory else {
            return Ok(SqliteWorkspaceLookup::Missing);
        };
        match AutomationWorkspace::new(directory, binding.workspace_id) {
            Ok(workspace) => Ok(SqliteWorkspaceLookup::Found(workspace)),
            Err(_) => Ok(SqliteWorkspaceLookup::Missing),
        }
    }
}

impl HostAutomationPort {
    /// Creates a port backed by `tasks-index.sqlite` at `db_path`.
    ///
    /// The returned port is unbound; call [`HostAutomationPort::bind_workspace`]
    /// before using it.
    pub fn new(db_path: impl Into<PathBuf>) -> Self {
        Self::with_store(Arc::new(SqliteAutomationStore::new(db_path)))
    }

    /// Creates a port over an arbitrary [`AutomationStore`] (tests/fakes).
    ///
    /// The returned port is unbound; call [`HostAutomationPort::bind_workspace`]
    /// before using it.
    pub fn with_store(store: Arc<dyn AutomationStore>) -> Self {
        Self {
            store,
            workspace: None,
            session_resolver: None,
            inner_state: None,
        }
    }

    /// Creates an unbound port using the service's task-index database path.
    ///
    /// Bind it per turn with [`HostAutomationPort::bind_workspace`].
    pub fn for_service(service: &WitCodeAgentService) -> Self {
        let mut port = Self::with_store(Arc::new(SqliteAutomationStore::new(
            service.paths().tasks_index_db_path(),
        )));
        port.inner_state = Some(Arc::clone(&service.inner));
        port
    }

    /// Creates a port that resolves each call's workspace from
    /// `ToolContext::session_id` (persisted session row first, then the
    /// in-memory session→workspace target). Sessions without a known workspace
    /// and soft-deleted sessions fail closed. Call
    /// [`HostAutomationPort::bind_workspace`] to override with a fixed
    /// workspace.
    pub fn for_service_resolving_sessions(service: &WitCodeAgentService) -> Self {
        let mut port = Self::for_service(service);
        port.session_resolver = Some(Arc::new(SessionWorkspaceResolver {
            inner: Arc::clone(&service.inner),
            session_db_path: service.paths().session_db_path(),
        }));
        port
    }

    fn cancel_in_flight_turns(&self, automation_id: &str) -> usize {
        let Some(inner) = &self.inner_state else {
            return 0;
        };
        let mut state = inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state.cancel_automation_turns(automation_id)
    }

    /// Creates a port bound to a specific workspace (identity-aware key).
    pub fn for_service_in_workspace(
        service: &WitCodeAgentService,
        workspace_path: impl Into<String>,
        workspace_identity: Option<String>,
    ) -> Result<Self, AutomationStoreError> {
        let workspace = AutomationWorkspace::new(workspace_path, workspace_identity)?;
        Ok(Self::for_service(service).bind_workspace(workspace))
    }

    /// Binds the port to an explicit workspace scope.
    pub fn bind_workspace(mut self, workspace: AutomationWorkspace) -> Self {
        self.workspace = Some(workspace);
        self
    }

    /// Returns the explicitly bound workspace, if any.
    pub fn workspace(&self) -> Option<&AutomationWorkspace> {
        self.workspace.as_ref()
    }

    /// Returns the underlying store.
    pub fn store(&self) -> &Arc<dyn AutomationStore> {
        &self.store
    }

    fn resolve_workspace(
        &self,
        context: &ToolContext,
    ) -> Result<AutomationWorkspace, AutomationStoreError> {
        if let Some(workspace) = &self.workspace {
            return Ok(workspace.clone());
        }
        if let Some(resolver) = &self.session_resolver {
            let session_id = context.session_id.trim();
            if session_id.is_empty() {
                return Err(AutomationStoreError::permission_denied(
                    "AutomationPort cannot resolve a workspace for a turn with an empty session id; bind the turn's workspace (workspacePath + workspaceIdentity) before invoking automation tools.",
                ));
            }
            return resolver.resolve(session_id);
        }
        Err(AutomationStoreError::permission_denied(
            UNBOUND_WORKSPACE_ERROR,
        ))
    }

    fn create_tool(
        &self,
        input: &Json,
        context: &ToolContext,
    ) -> Result<Json, AutomationStoreError> {
        assert_not_automation_turn(context, "CronCreate")?;
        let workspace = self.resolve_workspace(context)?;
        let params = tool_create_params(input, context)?;
        self.store
            .create(&AutomationCreateRequest::new(workspace, params))
    }

    fn update_tool(
        &self,
        input: &Json,
        context: &ToolContext,
    ) -> Result<Json, AutomationStoreError> {
        assert_not_automation_turn(context, "CronUpdate")?;
        let workspace = self.resolve_workspace(context)?;
        let (automation_id, params) = tool_update_params(input)?;
        self.store.update(&AutomationUpdateRequest::new(
            workspace,
            automation_id,
            params,
        ))
    }

    fn delete_tool(&self, id: &str, context: &ToolContext) -> Result<bool, AutomationStoreError> {
        assert_not_automation_turn(context, "CronDelete")?;
        let id = id.trim();
        if id.is_empty() {
            return Err(AutomationStoreError::invalid_input(
                "id must be a non-empty string",
            ));
        }
        let workspace = self.resolve_workspace(context)?;
        let removed = self.store.delete(&AutomationDeleteRequest::in_workspace(
            workspace,
            id.to_string(),
        ))?;
        if removed {
            let cancelled = self.cancel_in_flight_turns(id);
            if cancelled > 0 {
                tracing::info!(
                    automation_id = %id,
                    cancelled,
                    "cancelled in-flight automation turns after CronDelete"
                );
            }
        }
        Ok(removed)
    }

    fn list_tool(&self, context: &ToolContext) -> Result<Vec<Json>, AutomationStoreError> {
        let workspace = self.resolve_workspace(context)?;
        self.store.list(&workspace)
    }

    fn pause_self_tool(
        &self,
        id: &str,
        context: &ToolContext,
    ) -> Result<Option<Json>, AutomationStoreError> {
        let id = id.trim();
        if id.is_empty() {
            return Err(AutomationStoreError::invalid_input(
                "automationId must be a non-empty string",
            ));
        }
        let current = context
            .automation_id
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty());
        if current != Some(id) || !context.automation_turn {
            return Err(AutomationStoreError::permission_denied(
                PAUSE_SELF_UNAVAILABLE,
            ));
        }
        let workspace = self.resolve_workspace(context)?;
        let paused = self
            .store
            .pause(&AutomationPauseRequest::new(workspace, id))?;
        if paused.is_some() {
            let cancelled = self.cancel_in_flight_turns(id);
            if cancelled > 0 {
                tracing::info!(
                    automation_id = %id,
                    cancelled,
                    "cancelled in-flight automation turns after CronPauseSelf"
                );
            }
        }
        Ok(paused)
    }
}

fn assert_not_automation_turn(
    context: &ToolContext,
    tool_name: &str,
) -> Result<(), AutomationStoreError> {
    let has_automation_id = context
        .automation_id
        .as_deref()
        .is_some_and(|value| !value.trim().is_empty());
    if context.automation_turn || has_automation_id {
        return Err(AutomationStoreError::permission_denied(format!(
            "{tool_name} is not allowed while running a scheduled automation."
        )));
    }
    Ok(())
}

fn map_store_error(error: AutomationStoreError) -> CoreError {
    let kind = error.kind();
    let message = error.into_message();
    match kind {
        AutomationStoreErrorKind::InvalidInput => {
            CoreError::new(CoreErrorType::InvalidInput, message)
        }
        AutomationStoreErrorKind::NotFound => CoreError::tool_execution(message),
        AutomationStoreErrorKind::PermissionDenied => CoreError::permission_denied(message),
        AutomationStoreErrorKind::LimitReached => CoreError::new(
            CoreErrorType::ToolExecutionFailed,
            format!("{AUTOMATION_CREATE_LIMIT_CODE}: {message}"),
        )
        .code(AUTOMATION_CREATE_LIMIT_CODE)
        .recoverable(true),
        AutomationStoreErrorKind::Storage => CoreError::new(CoreErrorType::StorageError, message),
    }
}

// ── tool input → canonical record payload mapping ──────────────────────────

fn invalid_input(message: impl Into<String>) -> AutomationStoreError {
    AutomationStoreError::invalid_input(message)
}

fn check_allowed_fields<'a>(
    input: &'a Json,
    allowed: &[&str],
) -> Result<&'a Map<String, Json>, AutomationStoreError> {
    let object = input
        .as_object()
        .ok_or_else(|| invalid_input("input must be an object"))?;
    if let Some(unknown) = object.keys().find(|key| !allowed.contains(&key.as_str())) {
        return Err(invalid_input(format!("Unexpected field `{unknown}`")));
    }
    Ok(object)
}

fn require_trimmed(object: &Map<String, Json>, key: &str) -> Result<String, AutomationStoreError> {
    match object.get(key) {
        None => Err(invalid_input(format!("`{key}` is required"))),
        Some(Json::String(text)) if !text.trim().is_empty() => Ok(text.trim().to_string()),
        Some(Json::String(_)) => Err(invalid_input(format!(
            "`{key}` must contain at least 1 character"
        ))),
        Some(_) => Err(invalid_input(format!("`{key}` must be a string"))),
    }
}

fn optional_trimmed(
    object: &Map<String, Json>,
    key: &str,
) -> Result<Option<String>, AutomationStoreError> {
    match object.get(key) {
        None | Some(Json::Null) => Ok(None),
        Some(Json::String(text)) if text.trim().is_empty() => Err(invalid_input(format!(
            "`{key}` must contain at least 1 character"
        ))),
        Some(Json::String(text)) => Ok(Some(text.trim().to_string())),
        Some(_) => Err(invalid_input(format!("`{key}` must be a string"))),
    }
}

fn optional_bool(
    object: &Map<String, Json>,
    key: &str,
) -> Result<Option<bool>, AutomationStoreError> {
    match object.get(key) {
        None | Some(Json::Null) => Ok(None),
        Some(Json::Bool(value)) => Ok(Some(*value)),
        Some(_) => Err(invalid_input(format!("`{key}` must be a boolean"))),
    }
}

/// Validates and extracts the interval carrier fields individually. Pairing
/// and cross-field conflict checks happen at the same positions as the
/// `witcode-tools` handler validators.
fn optional_interval_parts(
    object: &Map<String, Json>,
) -> Result<(Option<&'static str>, Option<i64>), AutomationStoreError> {
    let unit = match object.get("intervalUnit").filter(|value| !value.is_null()) {
        None => None,
        Some(Json::String(text)) => Some(
            INTERVAL_UNITS
                .iter()
                .copied()
                .find(|unit| *unit == text.as_str())
                .ok_or_else(|| {
                    invalid_input(
                        "`intervalUnit` must be one of minute, hourly, daily, weekly, monthly, yearly",
                    )
                })?,
        ),
        Some(_) => return Err(invalid_input("`intervalUnit` must be a string")),
    };
    let interval = match object.get("interval").filter(|value| !value.is_null()) {
        None => None,
        Some(Json::Number(number)) => Some(
            number
                .as_i64()
                .filter(|value| (1..=MAX_CARRIER_INTERVAL).contains(value))
                .ok_or_else(|| invalid_input("`interval` must be between 1 and 200"))?,
        ),
        Some(_) => return Err(invalid_input("`interval` must be an integer")),
    };
    Ok((unit, interval))
}

fn normalize_mode(mode: witcode_tools::CollaborationMode) -> &'static str {
    match mode.as_str() {
        // Upstream maps the legacy "auto" mode to "build" for automations.
        "auto" => "build",
        other => match other {
            "plan" => "plan",
            "edit" => "edit",
            "yolo" => "yolo",
            "guarded" => "guarded",
            _ => "build",
        },
    }
}

fn tool_create_params(input: &Json, context: &ToolContext) -> Result<Json, AutomationStoreError> {
    let object = check_allowed_fields(input, CREATE_ALLOWED_FIELDS)?;
    let prompt = require_trimmed(object, "prompt")?;
    let title = require_trimmed(object, "title")?;
    let cron = optional_trimmed(object, "cron")?;
    let delay_minutes: Option<i64> = match object.get("delayMinutes") {
        None | Some(Json::Null) => None,
        Some(Json::Number(number)) => Some(
            number
                .as_i64()
                .filter(|value| *value > 0 && *value <= 525_600)
                .ok_or_else(|| {
                    invalid_input("`delayMinutes` must be a positive integer up to 525600")
                })?,
        ),
        Some(_) => return Err(invalid_input("`delayMinutes` must be an integer")),
    };
    let max_runs: Option<i64> = match object.get("maxRuns") {
        None | Some(Json::Null) => None,
        Some(Json::Number(number)) => Some(
            number
                .as_i64()
                .filter(|value| *value > 0)
                .ok_or_else(|| invalid_input("`maxRuns` must be a positive integer"))?,
        ),
        Some(_) => return Err(invalid_input("`maxRuns` must be an integer")),
    };
    let recurring = optional_bool(object, "recurring")?;
    let (interval_unit, interval) = optional_interval_parts(object)?;
    let has_delay = delay_minutes.is_some();
    let max_runs_present = max_runs.is_some();
    if !has_delay && cron.is_none() {
        return Err(invalid_input(
            "cron is required when delayMinutes is not set",
        ));
    }
    if has_delay && cron.is_some() {
        return Err(invalid_input(
            "a relative delay must omit cron; the host computes the schedule from its real clock",
        ));
    }
    if has_delay && recurring == Some(true) {
        return Err(invalid_input(
            "a relative delay creates a one-shot automation and cannot use recurring=true",
        ));
    }
    if has_delay && max_runs_present {
        return Err(invalid_input(
            "a relative delay runs once and cannot use maxRuns",
        ));
    }
    if interval_unit.is_some() && has_delay {
        return Err(invalid_input(
            "intervalUnit is a recurring carrier and cannot combine with a relative delayMinutes",
        ));
    }
    if interval_unit.is_some() != interval.is_some() {
        return Err(invalid_input(
            "intervalUnit and interval must be set together",
        ));
    }
    if interval_unit.is_some() && recurring == Some(false) {
        return Err(invalid_input(
            "intervalUnit is a recurring carrier and requires recurring=true",
        ));
    }
    if interval_unit.is_some() && max_runs_present {
        return Err(invalid_input(
            "intervalUnit is a recurring carrier and cannot combine with maxRuns",
        ));
    }

    let mut params = Map::new();
    params.insert("prompt".to_string(), json!(prompt));
    params.insert("title".to_string(), json!(title));
    params.insert("mode".to_string(), json!(normalize_mode(context.mode)));
    let session_id = context.session_id.trim();
    if !session_id.is_empty() {
        params.insert("targetTaskId".to_string(), json!(session_id));
    }
    // NOTE(G12 tool slice): upstream also injects the current runtime model
    // selection (`modelSelection`) on CronCreate. `ToolContext` has no
    // model/thought-level fields yet, so the record keeps `modelSelection =
    // null` and follows the workspace default model until host WP-2 exposes a
    // model-selection source on `ToolContext`.
    if let Some(delay) = delay_minutes {
        // The store canonicalizes this into `cronExpr` + a shared-schema
        // minute `scheduleRule` anchored at the host's real clock.
        params.insert("relativeDelayMinutes".to_string(), json!(delay));
        params.insert("recurring".to_string(), json!(false));
    } else if let Some(unit) = interval_unit {
        let cron = cron.expect("cron is required when delayMinutes is not set");
        let interval = interval.expect("intervalUnit and interval are paired");
        // Carrier: the submitted compatible cron supplies display fields while
        // the store builds the authoritative shared-schema `scheduleRule`.
        params.insert("cronExpr".to_string(), json!(cron));
        params.insert("intervalUnit".to_string(), json!(unit));
        params.insert("interval".to_string(), json!(interval));
        params.insert("recurring".to_string(), json!(true));
    } else {
        let cron = cron.expect("cron is required when delayMinutes is not set");
        params.insert("cronExpr".to_string(), json!(cron));
        if let Some(value) = recurring {
            params.insert("recurring".to_string(), json!(value));
        }
        if let Some(value) = max_runs {
            params.insert("maxRuns".to_string(), json!(value));
        }
    }
    Ok(Json::Object(params))
}

fn tool_update_params(input: &Json) -> Result<(String, Json), AutomationStoreError> {
    let object = check_allowed_fields(input, UPDATE_ALLOWED_FIELDS)?;
    let automation_id = require_trimmed(object, "id")?;
    let title = require_trimmed(object, "title")?;
    let cron = optional_trimmed(object, "cron")?;
    let prompt = optional_trimmed(object, "prompt")?;
    let recurring = optional_bool(object, "recurring")?;
    let max_runs: Option<Option<i64>> = match object.get("maxRuns") {
        None => None,
        Some(Json::Null) => Some(None),
        Some(Json::Number(number)) => Some(Some(
            number
                .as_i64()
                .filter(|value| *value > 0)
                .ok_or_else(|| invalid_input("`maxRuns` must be a positive integer"))?,
        )),
        Some(_) => return Err(invalid_input("`maxRuns` must be an integer or null")),
    };
    let (interval_unit, interval) = optional_interval_parts(object)?;
    let max_runs_is_null = matches!(max_runs, Some(None));
    let max_runs_is_number = matches!(max_runs, Some(Some(_)));
    if !(object.get("cron").is_some()
        || object.get("prompt").is_some()
        || object.get("title").is_some()
        || object.get("recurring").is_some()
        || object.get("maxRuns").is_some()
        || object.get("intervalUnit").is_some()
        || object.get("interval").is_some())
    {
        return Err(invalid_input(
            "CronUpdate requires at least one field to update",
        ));
    }
    if max_runs_is_null && recurring != Some(true) {
        return Err(invalid_input(
            "Clearing maxRuns requires recurring=true in the same update",
        ));
    }
    if recurring == Some(true) && max_runs_is_number {
        return Err(invalid_input(
            "recurring=true cannot be combined with a numeric maxRuns",
        ));
    }
    if interval_unit.is_some() != interval.is_some() {
        return Err(invalid_input(
            "intervalUnit and interval must be set together",
        ));
    }
    if interval_unit.is_some() && recurring == Some(false) {
        return Err(invalid_input(
            "intervalUnit is a recurring carrier and cannot combine with recurring=false",
        ));
    }
    if interval_unit.is_some()
        && object.get("maxRuns").is_some()
        && !(max_runs_is_null && recurring == Some(true))
    {
        return Err(invalid_input(
            "intervalUnit is a recurring carrier and only allows maxRuns=null with recurring=true",
        ));
    }

    let mut params = Map::new();
    params.insert("title".to_string(), json!(title));
    if let Some(cron) = cron {
        params.insert("cronExpr".to_string(), json!(cron));
    }
    if let Some(prompt) = prompt {
        params.insert("prompt".to_string(), json!(prompt));
    }
    if let Some(unit) = interval_unit {
        let interval = interval.expect("intervalUnit and interval are paired");
        params.insert("intervalUnit".to_string(), json!(unit));
        params.insert("interval".to_string(), json!(interval));
        params.insert("recurring".to_string(), json!(true));
        params.insert("maxRuns".to_string(), Json::Null);
    } else {
        if let Some(value) = recurring {
            params.insert("recurring".to_string(), json!(value));
            // Upstream normalization: `recurring=true` without maxRuns clears
            // any previous finite run limit atomically.
            if value && max_runs.is_none() {
                params.insert("maxRuns".to_string(), Json::Null);
            }
        }
        if let Some(max_runs) = max_runs {
            params.insert(
                "maxRuns".to_string(),
                match max_runs {
                    Some(value) => json!(value),
                    None => Json::Null,
                },
            );
        }
    }
    Ok((automation_id, Json::Object(params)))
}

// ── witcode_tools::AutomationPort implementation ──────────────────────────────
//
// Manual expansion of the `async_trait` signatures (this crate intentionally
// has no `async-trait` dependency; same pattern as `witcode-host`).

impl AutomationPort for HostAutomationPort {
    fn create<'life0, 'life1, 'life2, 'async_trait>(
        &'life0 self,
        input: &'life1 Json,
        context: &'life2 ToolContext,
    ) -> Pin<Box<dyn Future<Output = Result<Json, CoreError>> + Send + 'async_trait>>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        'life2: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async move { self.create_tool(input, context).map_err(map_store_error) })
    }

    fn update<'life0, 'life1, 'life2, 'async_trait>(
        &'life0 self,
        input: &'life1 Json,
        context: &'life2 ToolContext,
    ) -> Pin<Box<dyn Future<Output = Result<Json, CoreError>> + Send + 'async_trait>>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        'life2: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async move { self.update_tool(input, context).map_err(map_store_error) })
    }

    fn delete<'life0, 'life1, 'life2, 'async_trait>(
        &'life0 self,
        id: &'life1 str,
        context: &'life2 ToolContext,
    ) -> Pin<Box<dyn Future<Output = Result<bool, CoreError>> + Send + 'async_trait>>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        'life2: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async move { self.delete_tool(id, context).map_err(map_store_error) })
    }

    fn list<'life0, 'life1, 'async_trait>(
        &'life0 self,
        context: &'life1 ToolContext,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<Json>, CoreError>> + Send + 'async_trait>>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async move { self.list_tool(context).map_err(map_store_error) })
    }

    fn pause_self<'life0, 'life1, 'life2, 'async_trait>(
        &'life0 self,
        id: &'life1 str,
        context: &'life2 ToolContext,
    ) -> Pin<Box<dyn Future<Output = Result<Option<Json>, CoreError>> + Send + 'async_trait>>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        'life2: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async move { self.pause_self_tool(id, context).map_err(map_store_error) })
    }
}

/// Returns an unbound automation port backed by `service`'s task-index
/// database.
///
/// The returned port fails closed until bound: use
/// [`automation_port_for_workspace`] or
/// [`HostAutomationPort::for_service_in_workspace`] to bind the turn's
/// `workspacePath` + `workspaceIdentity`. Prefer
/// [`HostAutomationPort::for_service`] + `bind_workspace` when constructing a
/// per-turn port directly.
pub fn automation_port_for_service(service: &WitCodeAgentService) -> Arc<dyn AutomationPort> {
    Arc::new(HostAutomationPort::for_service(service))
}

/// Returns an automation port that resolves the workspace from each tool
/// call's `ToolContext::session_id` (for host wiring where `ToolContext` does
/// not carry `workspaceIdentity`). Unknown sessions fail closed with
/// `PermissionDenied`; it never falls back to `ToolContext::workspace_root`.
pub fn automation_port_for_sessions(service: &WitCodeAgentService) -> Arc<dyn AutomationPort> {
    Arc::new(HostAutomationPort::for_service_resolving_sessions(service))
}

/// Returns an automation port bound to a specific workspace identity scope.
pub fn automation_port_for_workspace(
    service: &WitCodeAgentService,
    workspace_path: impl Into<String>,
    workspace_identity: Option<String>,
) -> Result<Arc<dyn AutomationPort>, AutomationStoreError> {
    let port =
        HostAutomationPort::for_service_in_workspace(service, workspace_path, workspace_identity)?;
    Ok(Arc::new(port))
}

/// Creates a bare [`AutomationStore`] for the service's task-index database.
pub fn automation_store_for_service(service: &WitCodeAgentService) -> SqliteAutomationStore {
    SqliteAutomationStore::new(service.paths().tasks_index_db_path())
}
