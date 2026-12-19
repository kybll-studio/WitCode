//! Background scheduler for persisted automations.
//!
//! The SQLite state machine lives in [`crate::automation_store`]
//! (`claim_due` / `finish_scheduled_run` / `fail_scheduled_run` /
//! `cancel_scheduled_run` / `release_scheduled_claim` / `touch_claim`). This
//! module provides:
//!
//! - [`AutomationScheduler`]: a clock-injectable single-step dispatcher
//!   ([`AutomationScheduler::tick`] for deterministic tests,
//!   [`AutomationScheduler::tick_and_spawn`] for the background loop);
//! - [`AutomationTurnRunner`] + the service-backed runner that executes a
//!   claimed automation as an `AgentTurnRequest` with `automation_id` /
//!   `automation_turn = true` (so `CronPauseSelf` works and automation turns
//!   cannot create/modify automations), returning a structured
//!   [`AutomationTurnOutcome`] derived from `TurnOutcome.result_type`/`error`;
//! - [`spawn_automation_scheduler_with_handle`]: attaches the polling loop to
//!   an explicit Tokio runtime handle (so hosts whose setup runs outside a
//!   Tokio context, such as Tauri's synchronous `.setup`, can still start it);
//!   [`spawn_automation_scheduler`] remains as a convenience wrapper for
//!   callers already inside a runtime and logs loudly when none is available;
//! - shared helpers reused by the manual `runAutomationNow` RPC so scheduled
//!   and manual runs build identical turn requests and settle with the same
//!   heartbeat / workspace-ready / conflict-safe mapping logic.
//!
//! Upstream semantics mirrored here:
//! - due = `lifecycle_status = 'active'`, `enabled = 1`, `running = 0`, and
//!   either `retry_at <= now` (backoff) or (`retry_at IS NULL` and
//!   `next_run_at <= now`);
//! - per-round run id is `"{automationId}:{scheduledAt}"` (`scheduledAt` =
//!   `next_run_at`, stable across retries), run `attempts` increments on every
//!   claim, and the session (`targetTaskId` → existing run session → fresh
//!   `sess_*`) is reused across retries;
//! - transient failures back off (`compute_retry_at`) up to
//!   [`DISPATCH_MAX_ATTEMPTS`]; after the cap recurring automations skip the
//!   round and reschedule, finite/one-shot automations become `failed`;
//! - long turns refresh `claimed_at` periodically using their claim/attempt
//!   token so the 10-minute stale-claim recovery never steals a live run.

use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Weak};
use std::time::Duration;

use serde_json::{json, Value as Json};
use witcode_agent::cancel::CancelToken;
use witcode_agent::error::ErrorPayload;
use witcode_agent::turn::TurnResultType;
use witcode_host::AgentTurnRequest;

use crate::automation_store::{
    AutomationClaimOwner, AutomationScheduledClaim, AutomationStore, AutomationWorkspace,
    SqliteAutomationStore,
};
use crate::service::WitCodeAgentService;
use crate::state::InnerState;
use crate::wire::now_ms;

/// Poll interval of the background scheduler loop.
pub const AUTOMATION_SCHEDULER_POLL_INTERVAL: Duration = Duration::from_secs(30);
/// Interval used to refresh `claimed_at` while a scheduled/manual turn runs.
/// Must stay well below [`crate::CLAIM_STALE_MS`] (10 minutes).
pub const AUTOMATION_CLAIM_HEARTBEAT: Duration = Duration::from_secs(60);

/// Structured outcome of one automation turn.
///
/// The host runtime returns `Ok(AgentTurnResult)` even when a turn was
/// cancelled or terminated by `ErrorMaxTurns` / `ErrorMaxBudget` /
/// `ErrorMaxToolCalls` / `ErrorDuringExecution`; automation settlement must
/// inspect `TurnOutcome.result_type`/`error` instead of treating every `Ok` as
/// success.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AutomationTurnOutcome {
    /// The turn completed with `TurnResultType::Success`.
    Succeeded,
    /// The turn was cancelled (user stop, session stop, shutdown, pause/delete
    /// cancellation). Settled as run outcome `stopped` and retried later.
    Cancelled(String),
    /// The turn failed (runtime error or non-success `result_type`). Enters
    /// the transient failure/backoff path.
    Failed(String),
    /// The backing service/runtime is no longer available (process shutdown or
    /// service dropped). The claim is released without consuming an attempt.
    Unavailable(String),
}

impl AutomationTurnOutcome {
    /// Whether the turn succeeded.
    pub fn is_success(&self) -> bool {
        matches!(self, Self::Succeeded)
    }

    /// Human readable failure/cancel/unavailable message (if any).
    pub fn message(&self) -> Option<&str> {
        match self {
            Self::Succeeded => None,
            Self::Cancelled(message) | Self::Failed(message) | Self::Unavailable(message) => {
                Some(message.as_str())
            }
        }
    }
}

/// Maps a runtime turn result type/error payload to the automation settlement
/// outcome. `Success` is the only success; `Cancelled` maps to `Cancelled`;
/// every `ErrorMax*` / `ErrorDuringExecution` maps to `Failed` with a
/// non-empty error message derived from `error.message` or the result type.
pub fn classify_turn_result(
    result_type: TurnResultType,
    error: Option<&ErrorPayload>,
) -> AutomationTurnOutcome {
    let message_or = |fallback: &str| {
        error
            .map(|payload| payload.message.trim())
            .filter(|message| !message.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| fallback.to_string())
    };
    match result_type {
        TurnResultType::Success => AutomationTurnOutcome::Succeeded,
        TurnResultType::Cancelled => {
            AutomationTurnOutcome::Cancelled(message_or("automation turn was cancelled"))
        }
        other => AutomationTurnOutcome::Failed(message_or(&format!(
            "automation turn failed: {}",
            other.as_str()
        ))),
    }
}

/// One claimed automation ready to be executed as an agent turn.
#[derive(Debug, Clone)]
pub struct AutomationTurnExecution {
    pub request: AgentTurnRequest,
    pub workspace: AutomationWorkspace,
    pub automation_id: String,
    pub run_id: String,
    pub session_id: String,
    /// Claim identity (scheduled run attempt or manual run id) used for
    /// ownership verification and settlement.
    pub owner: AutomationClaimOwner,
}

/// Executes one automation turn and reports its structured outcome.
pub trait AutomationTurnRunner: Send + Sync {
    fn run_turn<'a>(
        &'a self,
        execution: AutomationTurnExecution,
    ) -> Pin<Box<dyn Future<Output = AutomationTurnOutcome> + Send + 'a>>;
}

/// Runs automation turns against the real host agent runtime of a
/// [`WitCodeAgentService`]. Holds only a `Weak` reference so the scheduler never
/// keeps the service alive after shutdown.
struct ServiceAutomationTurnRunner {
    service: Weak<WitCodeAgentService>,
}

impl AutomationTurnRunner for ServiceAutomationTurnRunner {
    fn run_turn<'a>(
        &'a self,
        execution: AutomationTurnExecution,
    ) -> Pin<Box<dyn Future<Output = AutomationTurnOutcome> + Send + 'a>> {
        Box::pin(async move {
            let Some(service) = self.service.upgrade() else {
                return AutomationTurnOutcome::Unavailable(
                    "witcode agent service is no longer available".to_string(),
                );
            };
            run_automation_turn_on_service(
                &service,
                &execution.workspace,
                execution.request,
                &execution.run_id,
                &execution.owner,
            )
            .await
        })
    }
}

/// Summary of one scheduler `tick`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AutomationTickReport {
    /// Number of due automations claimed in this tick.
    pub claimed: usize,
    /// Runs whose turn succeeded and whose scheduled settlement completed.
    pub succeeded: usize,
    /// Runs whose turn (or settlement) failed/cancelled/unavailable and were
    /// marked for retry/failed or released.
    pub failed: usize,
}

/// Clock-injectable automations scheduler.
pub struct AutomationScheduler {
    store: Arc<dyn AutomationStore>,
    runner: Arc<dyn AutomationTurnRunner>,
    clock: Arc<dyn Fn() -> i64 + Send + Sync>,
    poll_interval: Duration,
    heartbeat_interval: Duration,
}

impl AutomationScheduler {
    pub fn new(store: Arc<dyn AutomationStore>, runner: Arc<dyn AutomationTurnRunner>) -> Self {
        Self {
            store,
            runner,
            clock: Arc::new(now_ms),
            poll_interval: AUTOMATION_SCHEDULER_POLL_INTERVAL,
            heartbeat_interval: AUTOMATION_CLAIM_HEARTBEAT,
        }
    }

    /// Builds a scheduler backed by the service's task-index database and host
    /// agent runtime (runner keeps a `Weak` service reference).
    pub fn from_service(service: &Arc<WitCodeAgentService>) -> Self {
        let store: Arc<dyn AutomationStore> = Arc::new(SqliteAutomationStore::new(
            service.paths().tasks_index_db_path(),
        ));
        let runner: Arc<dyn AutomationTurnRunner> = Arc::new(ServiceAutomationTurnRunner {
            service: Arc::downgrade(service),
        });
        Self::new(store, runner)
    }

    /// Replaces the wall clock used to stamp settlements and heartbeats.
    pub fn with_clock(mut self, clock: Arc<dyn Fn() -> i64 + Send + Sync>) -> Self {
        self.clock = clock;
        self
    }

    /// Sets the background poll interval (used by [`spawn_automation_scheduler`]).
    pub fn with_poll_interval(mut self, interval: Duration) -> Self {
        self.poll_interval = interval;
        self
    }

    /// Sets the claim heartbeat interval while a turn is running.
    pub fn with_heartbeat_interval(mut self, interval: Duration) -> Self {
        self.heartbeat_interval = interval;
        self
    }

    pub fn store(&self) -> &Arc<dyn AutomationStore> {
        &self.store
    }

    fn now(&self) -> i64 {
        (self.clock)()
    }

    /// Claims due automations at `now` and dispatches them **sequentially**,
    /// awaiting each settlement. Intended for deterministic tests and manual
    /// one-off ticks; the background loop uses [`Self::tick_and_spawn`].
    pub async fn tick(&self, now: i64) -> AutomationTickReport {
        let claims = match self.store.claim_due(now) {
            Ok(claims) => claims,
            Err(error) => {
                tracing::warn!(
                    error = %error.message(),
                    "automation scheduler claim_due failed"
                );
                return AutomationTickReport::default();
            }
        };
        let mut report = AutomationTickReport {
            claimed: claims.len(),
            ..AutomationTickReport::default()
        };
        for claim in claims {
            match self.dispatch_claim(claim).await {
                Ok(()) => report.succeeded += 1,
                Err(message) => {
                    report.failed += 1;
                    tracing::warn!(error = %message, "scheduled automation turn failed");
                }
            }
        }
        report
    }

    /// Claims due automations at `now` and spawns one task per claim so
    /// multiple due automations run concurrently without blocking the poller.
    /// Returns the number claimed (0 when no Tokio runtime is available; the
    /// store is not touched in that case).
    pub fn tick_and_spawn(self: &Arc<Self>, now: i64) -> usize {
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            tracing::warn!("automation scheduler tick skipped: no Tokio runtime context available");
            return 0;
        };
        let claims = match self.store.claim_due(now) {
            Ok(claims) => claims,
            Err(error) => {
                tracing::warn!(
                    error = %error.message(),
                    "automation scheduler claim_due failed"
                );
                return 0;
            }
        };
        let count = claims.len();
        for claim in claims {
            let scheduler = Arc::clone(self);
            handle.spawn(async move {
                if let Err(message) = scheduler.dispatch_claim(claim).await {
                    tracing::warn!(error = %message, "scheduled automation turn failed");
                }
            });
        }
        count
    }

    async fn dispatch_claim(&self, claim: AutomationScheduledClaim) -> Result<(), String> {
        let automation_id = claim.automation_id.clone();
        let run_id = claim.run_id.clone();
        let session_id = claim.session_id.clone();
        let owner = AutomationClaimOwner::Scheduled {
            run_id: run_id.clone(),
            attempt: claim.attempts,
        };
        let cancel = CancelToken::new();
        let request = build_automation_turn_request(
            &claim.automation,
            &automation_id,
            &claim.workspace,
            &session_id,
            claim.model_selection.as_ref(),
        )
        .with_cancel(cancel.clone());
        let execution = AutomationTurnExecution {
            request,
            workspace: claim.workspace.clone(),
            automation_id: automation_id.clone(),
            run_id: run_id.clone(),
            session_id: session_id.clone(),
            owner: owner.clone(),
        };
        let turn = self.runner.run_turn(execution);
        let outcome = await_with_claim_heartbeat(
            ClaimHeartbeat {
                store: &self.store,
                workspace: &claim.workspace,
                automation_id: &automation_id,
                owner: &owner,
                cancel_on_loss: Some(&cancel),
                interval: self.heartbeat_interval,
                clock: self.clock.as_ref(),
            },
            turn,
        )
        .await;
        let settle_at = self.now();
        match outcome {
            AutomationTurnOutcome::Succeeded => {
                if let Err(error) = self.store.finish_scheduled_run(
                    &claim.workspace,
                    &automation_id,
                    &run_id,
                    &session_id,
                    claim.attempts,
                    settle_at,
                ) {
                    tracing::warn!(
                        automation_id = %automation_id,
                        run_id = %run_id,
                        error = %error.message(),
                        "failed to settle scheduled automation dispatch"
                    );
                    return Err(error.into_message());
                }
                Ok(())
            }
            AutomationTurnOutcome::Cancelled(message) => {
                if let Err(error) = self.store.cancel_scheduled_run(
                    &claim.workspace,
                    &automation_id,
                    &run_id,
                    &session_id,
                    Some(message.as_str()),
                    claim.attempts,
                    settle_at,
                ) {
                    tracing::warn!(
                        automation_id = %automation_id,
                        run_id = %run_id,
                        error = %error.message(),
                        "failed to record cancelled scheduled automation dispatch"
                    );
                }
                Err(message)
            }
            AutomationTurnOutcome::Failed(message) => {
                if let Err(error) = self.store.fail_scheduled_run(
                    &claim.workspace,
                    &automation_id,
                    &run_id,
                    &session_id,
                    Some(message.as_str()),
                    false,
                    claim.attempts,
                    settle_at,
                ) {
                    tracing::warn!(
                        automation_id = %automation_id,
                        run_id = %run_id,
                        error = %error.message(),
                        "failed to record scheduled automation failure"
                    );
                }
                Err(message)
            }
            AutomationTurnOutcome::Unavailable(message) => {
                // The runtime/service is shutting down: release the claim
                // without consuming a failure attempt so the round is retried
                // after restart instead of burning retries.
                match self.store.release_scheduled_claim(
                    &claim.workspace,
                    &automation_id,
                    &run_id,
                    claim.attempts,
                    settle_at,
                ) {
                    Ok(true) => tracing::warn!(
                        automation_id = %automation_id,
                        run_id = %run_id,
                        error = %message,
                        "automation runtime unavailable; released scheduled claim without consuming an attempt"
                    ),
                    Ok(false) => tracing::warn!(
                        automation_id = %automation_id,
                        run_id = %run_id,
                        error = %message,
                        "automation runtime unavailable; scheduled claim was already released or reclaimed"
                    ),
                    Err(error) => tracing::warn!(
                        automation_id = %automation_id,
                        run_id = %run_id,
                        error = %error.message(),
                        "automation runtime unavailable and claim release failed"
                    ),
                }
                Err(message)
            }
        }
    }
}

/// Spawns the background automation polling loop on the current Tokio runtime.
/// Returns `None` when called outside a runtime (a warning is logged; callers
/// outside a runtime context must use
/// [`spawn_automation_scheduler_with_handle`] with an explicit handle). The
/// loop keeps only a `Weak<WitCodeAgentService>` and exits after the service is
/// dropped.
pub fn spawn_automation_scheduler(
    service: &Arc<WitCodeAgentService>,
) -> Option<tokio::task::JoinHandle<()>> {
    match tokio::runtime::Handle::try_current() {
        Ok(handle) => Some(spawn_automation_scheduler_with_handle(
            &handle,
            service,
            AUTOMATION_SCHEDULER_POLL_INTERVAL,
        )),
        Err(_) => {
            tracing::warn!(
                "automation scheduler was not started: no Tokio runtime context; pass an explicit runtime handle via spawn_automation_scheduler_with_handle"
            );
            None
        }
    }
}

/// Spawns the background automation polling loop on an explicit Tokio runtime
/// handle. Safe to call from a non-Tokio thread (e.g. Tauri's synchronous
/// `.setup` callback) as long as the handle belongs to a running runtime.
///
/// Startup behavior:
/// - immediately recovers claims orphaned by a previous crash/restart
///   (`recover_orphaned_claims`) so an orphaned automation is retried/advanced
///   right away instead of waiting out the 10-minute stale window;
/// - delays the first poll by one `poll_interval` so host assembly (extension
///   installation/channel validation) can finish before any due automation is
///   dispatched on a multi-threaded runtime.
pub fn spawn_automation_scheduler_with_handle(
    handle: &tokio::runtime::Handle,
    service: &Arc<WitCodeAgentService>,
    poll_interval: Duration,
) -> tokio::task::JoinHandle<()> {
    let poll_interval = if poll_interval.is_zero() {
        Duration::from_millis(1)
    } else {
        poll_interval
    };
    let scheduler =
        Arc::new(AutomationScheduler::from_service(service).with_poll_interval(poll_interval));
    let weak = Arc::downgrade(service);
    let handle = handle.clone();
    handle.spawn(async move {
        if let Some(service) = weak.upgrade() {
            service.mark_automation_scheduler_started();
        }
        let startup_at = scheduler.now();
        match scheduler.store.recover_orphaned_claims(startup_at) {
            Ok(0) => {}
            Ok(count) => {
                tracing::warn!(
                    recovered = count,
                    "recovered orphaned automation claims after scheduler startup"
                );
            }
            Err(error) => {
                tracing::warn!(
                    error = %error.message(),
                    "failed to recover orphaned automation claims on scheduler startup"
                );
            }
        }
        let first_tick = tokio::time::Instant::now() + scheduler.poll_interval;
        let mut interval = tokio::time::interval_at(first_tick, scheduler.poll_interval);
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            interval.tick().await;
            if weak.upgrade().is_none() {
                break;
            }
            let now = scheduler.now();
            scheduler.tick_and_spawn(now);
        }
    })
}

// ── shared automation turn helpers (manual + scheduled) ─────────────────────

/// Extracts `(providerId, modelId)` from a `modelSelection` JSON object.
pub(crate) fn parse_model_selection(value: Option<&Json>) -> Option<(String, String)> {
    let object = value?.as_object()?;
    let provider = object
        .get("providerId")
        .or_else(|| object.get("provider"))?
        .as_str()?;
    let model = object
        .get("modelId")
        .or_else(|| object.get("model"))?
        .as_str()?;
    if provider.trim().is_empty() || model.trim().is_empty() {
        return None;
    }
    Some((provider.trim().to_string(), model.trim().to_string()))
}

/// Builds the `AgentTurnRequest` for one automation run.
///
/// Always sets `automation_id` via `with_automation_id`, which also marks the
/// turn as `automation_turn = true` (required by `CronPauseSelf` and enforced
/// by the automation port to reject create/update/delete tools during
/// automation turns). `model_selection` overrides the record's current
/// selection when the run row fixed one on first claim.
pub(crate) fn build_automation_turn_request(
    automation: &Json,
    automation_id: &str,
    workspace: &AutomationWorkspace,
    session_id: &str,
    model_selection: Option<&Json>,
) -> AgentTurnRequest {
    let prompt = automation
        .get("prompt")
        .and_then(Json::as_str)
        .unwrap_or("")
        .to_string();
    let selection = model_selection.or_else(|| automation.get("modelSelection"));
    let model = parse_model_selection(selection);
    let mode = crate::session_methods::parse_mode(automation.get("mode").and_then(Json::as_str));
    let mut request = AgentTurnRequest::new(
        std::path::PathBuf::from(&workspace.workspace_path),
        session_id.to_string(),
        prompt,
    )
    .with_mode(mode)
    .with_automation_id(automation_id.to_string());
    if let Some(identity) = &workspace.workspace_identity {
        request = request.with_workspace_identity(identity.clone());
    }
    if let Some((provider_id, model_id)) = model {
        request = request.with_model(provider_id, model_id);
    }
    request
}

/// Ensures the session service and V4 runtime know about the automation's
/// workspace before running its turn.
pub(crate) async fn ensure_workspace_ready_for_run(
    service: &WitCodeAgentService,
    workspace: &AutomationWorkspace,
) {
    if let Err(error) = service
        .host
        .session_service
        .initialize_workspace(&json!({
            "workspacePath": workspace.workspace_path,
            "workspaceIdentity": workspace.workspace_identity,
        }))
        .await
    {
        tracing::warn!(
            workspace_key = %workspace.workspace_key,
            error = %error.message(),
            "failed to initialize session workspace before automation turn"
        );
    }
    service
        .v4_runtime()
        .ensure_workspace(&workspace.workspace_key);
}

/// Whether a recorded `(path, identity)` pair describes the same workspace as
/// `workspace` (normalized path + identity).
fn workspace_target_matches(
    recorded_path: &str,
    recorded_identity: Option<&str>,
    workspace: &AutomationWorkspace,
) -> bool {
    let normalize_identity = |value: Option<&str>| {
        value
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string)
    };
    let path_matches = crate::v4_methods::normalize_workspace_path_for_match(recorded_path)
        == crate::v4_methods::normalize_workspace_path_for_match(&workspace.workspace_path);
    let identity_matches = normalize_identity(recorded_identity)
        == normalize_identity(workspace.workspace_identity.as_deref());
    path_matches && identity_matches
}

#[derive(Debug)]
pub(crate) struct PreparedAutomationMapping {
    pub(crate) inserted_workspace_target: bool,
    pub(crate) inserted_session_mapping: bool,
}

/// Installs the per-run in-memory session→workspace and workspace→target
/// mapping used by the session-resolving automation port during automation
/// turns, refusing to overwrite an existing conflicting mapping.
pub(crate) fn prepare_automation_workspace_mapping(
    state: &mut InnerState,
    workspace: &AutomationWorkspace,
    session_id: &str,
) -> Result<PreparedAutomationMapping, String> {
    if let Some((path, identity)) = state.workspace_targets.get(&workspace.workspace_key) {
        if !workspace_target_matches(path, identity.as_deref(), workspace) {
            return Err(format!(
                "automation workspace target conflict for `{}`: registered path/identity does not match",
                workspace.workspace_key
            ));
        }
    }
    for (key, (path, identity)) in &state.workspace_targets {
        if key == &workspace.workspace_key {
            continue;
        }
        let same_path = crate::v4_methods::normalize_workspace_path_for_match(path)
            == crate::v4_methods::normalize_workspace_path_for_match(&workspace.workspace_path);
        let recorded_identity = identity
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty());
        let requested_identity = workspace
            .workspace_identity
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty());
        let same_identity = recorded_identity.is_some() && recorded_identity == requested_identity;
        if same_path || same_identity {
            return Err(format!(
                "automation workspace target conflict: workspace `{key}` is already registered with a different path/identity"
            ));
        }
    }
    if let Some(existing_key) = state.session_workspaces.get(session_id) {
        if existing_key.trim() != workspace.workspace_key {
            return Err(format!(
                "session `{session_id}` already belongs to another workspace"
            ));
        }
    }
    let inserted_workspace_target = if state
        .workspace_targets
        .contains_key(&workspace.workspace_key)
    {
        false
    } else {
        state.workspace_targets.insert(
            workspace.workspace_key.clone(),
            (
                workspace.workspace_path.clone(),
                workspace.workspace_identity.clone(),
            ),
        );
        true
    };
    let inserted_session_mapping = if state.session_workspaces.contains_key(session_id) {
        false
    } else {
        state
            .session_workspaces
            .insert(session_id.to_string(), workspace.workspace_key.clone());
        true
    };
    Ok(PreparedAutomationMapping {
        inserted_workspace_target,
        inserted_session_mapping,
    })
}

/// Removes only mapping entries this run inserted itself (never another
/// owner's pre-existing mapping).
pub(crate) fn rollback_automation_workspace_mapping(
    state: &mut InnerState,
    workspace: &AutomationWorkspace,
    session_id: &str,
    prepared: &PreparedAutomationMapping,
) {
    if prepared.inserted_session_mapping
        && state.session_workspaces.get(session_id).map(String::as_str)
            == Some(workspace.workspace_key.as_str())
    {
        state.session_workspaces.remove(session_id);
    }
    if prepared.inserted_workspace_target {
        let remove = state
            .workspace_targets
            .get(&workspace.workspace_key)
            .is_some_and(|(path, identity)| {
                path == &workspace.workspace_path && identity == &workspace.workspace_identity
            });
        if remove {
            state.workspace_targets.remove(&workspace.workspace_key);
        }
    }
}

/// Runs one automation turn on the service, verifies the claim is still owned
/// before any side effect, keeps workspace/session mappings conflict-safe
/// (rolling back entries inserted by this run when it does not succeed), and
/// maps the runtime `TurnOutcome` to a structured [`AutomationTurnOutcome`].
pub(crate) async fn run_automation_turn_on_service(
    service: &WitCodeAgentService,
    workspace: &AutomationWorkspace,
    request: AgentTurnRequest,
    run_id: &str,
    owner: &AutomationClaimOwner,
) -> AutomationTurnOutcome {
    let session_id = request.session_id.clone();
    let automation_id = request.automation_id.clone().unwrap_or_default();
    let prepared = {
        let mut state = service.lock_inner();
        match prepare_automation_workspace_mapping(&mut state, workspace, &session_id) {
            Ok(prepared) => prepared,
            Err(message) => {
                tracing::warn!(
                    automation_id = %automation_id,
                    session_id = %session_id,
                    error = %message,
                    "refusing to start automation turn with conflicting workspace mapping"
                );
                return AutomationTurnOutcome::Failed(message);
            }
        }
    };
    // The automation may have been deleted, paused/reclaimed or superseded
    // between claim and turn start; verify ownership before running.
    let claim_store = service.automation_store();
    match claim_store.touch_claim(workspace, &automation_id, owner, now_ms()) {
        Ok(true) => {}
        Ok(false) => {
            let mut state = service.lock_inner();
            rollback_automation_workspace_mapping(&mut state, workspace, &session_id, &prepared);
            return AutomationTurnOutcome::Cancelled(
                "automation claim is no longer active".to_string(),
            );
        }
        Err(error) => {
            tracing::warn!(
                automation_id = %automation_id,
                run_id = %run_id,
                error = %error.message(),
                "failed to verify automation claim before starting turn"
            );
            let mut state = service.lock_inner();
            rollback_automation_workspace_mapping(&mut state, workspace, &session_id, &prepared);
            return AutomationTurnOutcome::Failed(error.into_message());
        }
    }
    if let Some(cancel) = request.cancel.clone() {
        if !automation_id.is_empty() {
            service.register_automation_turn(&automation_id, run_id, cancel);
        }
    }
    ensure_workspace_ready_for_run(service, workspace).await;
    let result = service.host.agent.run_turn(request).await;
    if !automation_id.is_empty() {
        service.unregister_automation_turn(&automation_id, run_id);
    }
    let outcome = match result {
        Ok(turn_result) => classify_turn_result(
            turn_result.outcome.result_type,
            turn_result.outcome.error.as_ref(),
        ),
        Err(error) => {
            let message = error.message.trim();
            AutomationTurnOutcome::Failed(if message.is_empty() {
                "automation turn failed".to_string()
            } else {
                message.to_string()
            })
        }
    };
    match &outcome {
        AutomationTurnOutcome::Succeeded => {
            service.record_session_workspace(&session_id, &workspace.workspace_key);
        }
        _ => {
            let mut state = service.lock_inner();
            rollback_automation_workspace_mapping(&mut state, workspace, &session_id, &prepared);
        }
    }
    outcome
}

/// Heartbeat target and policy for [`await_with_claim_heartbeat`].
pub(crate) struct ClaimHeartbeat<'a> {
    pub store: &'a Arc<dyn AutomationStore>,
    pub workspace: &'a AutomationWorkspace,
    pub automation_id: &'a str,
    pub owner: &'a AutomationClaimOwner,
    pub cancel_on_loss: Option<&'a CancelToken>,
    pub interval: Duration,
    pub clock: &'a (dyn Fn() -> i64 + Send + Sync),
}

/// Awaits `future` while refreshing the automation's `claimed_at` heartbeat at
/// `heartbeat.interval` using `heartbeat.clock`. The heartbeat is scoped to
/// `heartbeat.owner`: if the claim was reclaimed/replaced the store returns
/// `false`, the heartbeat stops refreshing and the local turn's cancel token is
/// cancelled so a stale turn cannot keep running alongside the new owner. Used
/// for both scheduled claims and manual runs so long turns are never reclaimed
/// as stale.
pub(crate) async fn await_with_claim_heartbeat<F, T>(heartbeat: ClaimHeartbeat<'_>, future: F) -> T
where
    F: Future<Output = T>,
{
    let ClaimHeartbeat {
        store,
        workspace,
        automation_id,
        owner,
        cancel_on_loss,
        interval: heartbeat_interval,
        clock,
    } = heartbeat;
    if heartbeat_interval.is_zero() {
        return future.await;
    }
    tokio::pin!(future);
    let start = tokio::time::Instant::now() + heartbeat_interval;
    let mut interval = tokio::time::interval_at(start, heartbeat_interval);
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut heartbeat_active = true;
    loop {
        tokio::select! {
            result = &mut future => return result,
            _ = interval.tick(), if heartbeat_active => {
                let now = clock();
                match store.touch_claim(workspace, automation_id, owner, now) {
                    Ok(true) => {}
                    Ok(false) => {
                        heartbeat_active = false;
                        tracing::warn!(
                            automation_id = %automation_id,
                            run_id = %owner.run_id(),
                            "automation claim is no longer owned; cancelling the stale local turn"
                        );
                        if let Some(cancel) = cancel_on_loss {
                            cancel.cancel();
                        }
                    }
                    Err(error) => {
                        tracing::warn!(
                            automation_id = %automation_id,
                            error = %error.message(),
                            "failed to refresh automation claim heartbeat"
                        );
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use witcode_agent::error::ErrorPayload;

    fn error_payload(message: &str) -> ErrorPayload {
        ErrorPayload {
            code: None,
            detail: None,
            underlying_error_message: None,
            underlying_error_detail: None,
            error_type: "test".to_string(),
            message: message.to_string(),
            attribution: None,
            retryable: None,
            stack: None,
            data: None,
        }
    }

    #[test]
    fn classify_turn_result_maps_every_non_success_type() {
        assert_eq!(
            classify_turn_result(TurnResultType::Success, None),
            AutomationTurnOutcome::Succeeded
        );
        assert_eq!(
            classify_turn_result(TurnResultType::Cancelled, None),
            AutomationTurnOutcome::Cancelled("automation turn was cancelled".into())
        );
        assert_eq!(
            classify_turn_result(
                TurnResultType::Cancelled,
                Some(&error_payload("  user stopped  "))
            ),
            AutomationTurnOutcome::Cancelled("user stopped".into())
        );
        for (result_type, fallback) in [
            (
                TurnResultType::ErrorMaxTurns,
                "automation turn failed: error_max_turns",
            ),
            (
                TurnResultType::ErrorMaxBudget,
                "automation turn failed: error_max_budget",
            ),
            (
                TurnResultType::ErrorMaxToolCalls,
                "automation turn failed: error_max_tool_calls",
            ),
            (
                TurnResultType::ErrorDuringExecution,
                "automation turn failed: error_during_execution",
            ),
        ] {
            assert_eq!(
                classify_turn_result(result_type, None),
                AutomationTurnOutcome::Failed(fallback.to_string()),
                "unexpected fallback for {}",
                result_type.as_str()
            );
            assert_eq!(
                classify_turn_result(result_type, Some(&error_payload("provider exhausted"))),
                AutomationTurnOutcome::Failed("provider exhausted".into())
            );
        }
    }

    #[test]
    fn mapping_preparation_refuses_conflicts_and_rolls_back_inserted_entries() {
        let workspace_a =
            AutomationWorkspace::new("/tmp/ws-a", Some("identity-a".into())).expect("workspace");
        let workspace_b =
            AutomationWorkspace::new("/tmp/ws-b", Some("identity-b".into())).expect("workspace");

        let mut state = InnerState::new();
        let prepared = prepare_automation_workspace_mapping(&mut state, &workspace_a, "sess-fresh")
            .expect("fresh mapping");
        assert_eq!(
            state
                .session_workspaces
                .get("sess-fresh")
                .map(String::as_str),
            Some("identity-a")
        );
        assert!(state.workspace_targets.contains_key("identity-a"));

        // Another automation cannot overwrite the fresh session's mapping.
        let conflict = prepare_automation_workspace_mapping(&mut state, &workspace_b, "sess-fresh")
            .expect_err("cross-workspace session must be rejected");
        assert!(conflict.contains("another workspace"), "{conflict}");

        // Same path with a different identity (or vice versa) is rejected too.
        let mismatched =
            AutomationWorkspace::new("/tmp/ws-a", Some("identity-b".into())).expect("workspace");
        let conflict = prepare_automation_workspace_mapping(&mut state, &mismatched, "sess-other")
            .expect_err("path/identity mismatch must be rejected");
        assert!(conflict.contains("conflict"), "{conflict}");
        assert!(!state.session_workspaces.contains_key("sess-other"));

        // Rollback removes only what this run inserted.
        rollback_automation_workspace_mapping(&mut state, &workspace_a, "sess-fresh", &prepared);
        assert!(!state.session_workspaces.contains_key("sess-fresh"));
        assert!(!state.workspace_targets.contains_key("identity-a"));

        // Pre-existing mappings are preserved even when the run fails.
        state.session_workspaces.insert(
            "sess-existing".to_string(),
            workspace_a.workspace_key.clone(),
        );
        state.workspace_targets.insert(
            workspace_a.workspace_key.clone(),
            (
                workspace_a.workspace_path.clone(),
                workspace_a.workspace_identity.clone(),
            ),
        );
        let prepared_existing =
            prepare_automation_workspace_mapping(&mut state, &workspace_a, "sess-existing")
                .expect("existing matching mapping");
        rollback_automation_workspace_mapping(
            &mut state,
            &workspace_a,
            "sess-existing",
            &prepared_existing,
        );
        assert_eq!(
            state
                .session_workspaces
                .get("sess-existing")
                .map(String::as_str),
            Some("identity-a")
        );
        assert!(state.workspace_targets.contains_key("identity-a"));
    }
}
