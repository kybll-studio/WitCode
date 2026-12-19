//! Native off-peak execution controller.
//!
//! Mirrors the upstream CLI-side resident off-peak execution manager: it
//! claims due tasks from the persisted off-peak queue (OffPeakTaskService),
//! runs each task as a real idle-time agent turn
//! (WorkspaceAgentRuntime::run_off_peak_turn), emits the strict
//! onDynamicOffPeakLifecycle lifecycle notifications and serves
//! controlOffPeakExecutionV4 (replace_ticket / cancel).
//!
//! The controller is transport-agnostic behind OffPeakExecutionStore and
//! OffPeakTurnRunner so the state machine can be unit tested without a live
//! host runtime.

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use serde_json::{json, Map, Value as Json};
use tokio::sync::Notify;
use uuid::Uuid;
use witcode_agent::cancel::CancelToken;
use witcode_agent::error::ErrorPayload;
use witcode_agent::turn::TurnResultType;
use witcode_host::AgentTurnRequest;
use witcode_v4::model::ModelExecutionRequestAuth;

use crate::automation_scheduler::{
    parse_model_selection, prepare_automation_workspace_mapping,
    rollback_automation_workspace_mapping, PreparedAutomationMapping,
};
use crate::automation_store::AutomationWorkspace;
use crate::service::WitCodeAgentService;
use crate::wire::{now_ms, WorkspaceTarget};

/// Background poll interval of the off-peak execution loop.
pub(crate) const OFF_PEAK_SCHEDULER_POLL_INTERVAL: Duration = Duration::from_secs(20);
/// Delay before the first background poll (later creations wake via the
/// executor wake hook installed on OffPeakTaskService).
pub(crate) const OFF_PEAK_SCHEDULER_INITIAL_DELAY: Duration = Duration::from_secs(20);
/// Hard upper bound an execution stays in waiting_ticket waiting for a
/// replace_ticket control before it fails with the ticket-expired marker.
pub(crate) const OFF_PEAK_RENEWAL_GRACE: Duration = Duration::from_secs(5);
/// Failure reason stored on tasks failed because the active ticket expired
/// and no replacement was delivered (same value as upstream).
pub(crate) const OFF_PEAK_TICKET_EXPIRED_MARKER: &str = "off-peak-ticket-expired";

pub(crate) type OffPeakClock = Arc<dyn Fn() -> i64 + Send + Sync>;
pub(crate) type OffPeakEventSink = Arc<dyn Fn(Json) + Send + Sync>;

/// Entries inserted into the in-memory workspace/session mapping so events can
/// be filtered; rollback only removes entries this execution inserted.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct OffPeakWorkspaceMapping {
    pub inserted_workspace_target: bool,
    pub inserted_session_mapping: bool,
}

pub(crate) type OffPeakRegisterWorkspace =
    Arc<dyn Fn(&str, Option<&str>, &str) -> Result<OffPeakWorkspaceMapping, String> + Send + Sync>;
pub(crate) type OffPeakRollbackWorkspace =
    Arc<dyn Fn(&str, Option<&str>, &str, &OffPeakWorkspaceMapping) + Send + Sync>;
pub(crate) type OffPeakInstallHooks = Arc<dyn Fn(Weak<OffPeakController>) + Send + Sync>;

/// Structured outcome of one off-peak turn.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum OffPeakTurnOutcome {
    Succeeded,
    Cancelled(String),
    Failed(String),
    Unavailable(String),
}

/// One claimed off-peak task ready to run as an idle-time agent turn.
#[derive(Debug, Clone)]
pub(crate) struct OffPeakTurnRequest {
    pub off_peak_task_id: String,
    pub execution_id: String,
    pub workspace_key: String,
    pub workspace_path: String,
    pub workspace_identity: Option<String>,
    pub session_id: String,
    pub prompt: String,
    pub permission_mode: String,
    pub model: Option<(String, String)>,
    pub cancel: CancelToken,
}

pub(crate) trait OffPeakTurnRunner: Send + Sync {
    fn run_turn<'a>(
        &'a self,
        request: OffPeakTurnRequest,
    ) -> Pin<Box<dyn Future<Output = OffPeakTurnOutcome> + Send + 'a>>;
}

/// Persisted task state machine used by the controller (JSON snapshots keep
/// the off-peak domain types private to witcode-misc-services).
pub(crate) trait OffPeakExecutionStore: Send + Sync {
    fn recover_interrupted(&self, now: i64) -> Result<u64, String>;
    fn claim_due(&self, now: i64) -> Result<Vec<Json>, String>;
    fn mark_running(
        &self,
        task_id: &str,
        now: i64,
        conversation_id: Option<&str>,
        session_id: Option<&str>,
        ticket_id: Option<&str>,
    ) -> Result<Option<Json>, String>;
    fn release_claim(&self, task_id: &str, error: Option<&str>, now: i64) -> Result<(), String>;
    fn requeue_running(&self, task_id: &str, now: i64) -> Result<Option<Json>, String>;
    fn finish_task(
        &self,
        task_id: &str,
        outcome: &str,
        error: Option<&str>,
        expected_ticket_id: Option<&str>,
        now: i64,
    ) -> Result<Option<Json>, String>;
    fn update_ticket(
        &self,
        task_id: &str,
        ticket_id: &str,
        now: i64,
    ) -> Result<Option<Json>, String>;
    fn settle_terminal<'a>(
        &'a self,
        task_id: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send + 'a>>;
}

/// Error classes surfaced by controlOffPeakExecutionV4.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum OffPeakControlError {
    /// Malformed control payload (maps to invalidParams: on the wire).
    Invalid(String),
    /// Store failure while applying an otherwise valid control.
    Internal(String),
}

impl std::fmt::Display for OffPeakControlError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Invalid(message) | Self::Internal(message) => formatter.write_str(message),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LifecycleState {
    RunningIdle,
    /// Schema-valid state that WitCode does not emit yet (no background
    /// takeover producer exists in this phase).
    #[allow(dead_code)]
    WaitingBackground,
    WaitingTicket,
    /// Schema-valid state that WitCode does not emit yet (no user-takeover
    /// producer exists in this phase).
    #[allow(dead_code)]
    RunningUser,
    Completed,
    Cancelled,
}

impl LifecycleState {
    fn as_str(self) -> &'static str {
        match self {
            Self::RunningIdle => "running_idle",
            Self::WaitingBackground => "waiting_background",
            Self::WaitingTicket => "waiting_ticket",
            Self::RunningUser => "running_user",
            Self::Completed => "completed",
            Self::Cancelled => "cancelled",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OffPeakOutcome {
    Succeeded,
    Failed,
    Stopped,
}

impl OffPeakOutcome {
    fn as_str(self) -> &'static str {
        match self {
            Self::Succeeded => "succeeded",
            Self::Failed => "failed",
            Self::Stopped => "stopped",
        }
    }
}

struct PendingRenewal {
    renewal_id: i64,
}

struct Execution {
    off_peak_task_id: String,
    execution_id: String,
    session_id: String,
    workspace_key: String,
    workspace_path: String,
    ticket_id: Option<String>,
    state: LifecycleState,
    cancel: CancelToken,
    user_owned: bool,
    pending_renewal: Option<PendingRenewal>,
    last_accepted_renewal: Option<(i64, String)>,
}

impl Execution {
    fn has_pending_renewal(&self, renewal_id: i64) -> bool {
        self.pending_renewal
            .as_ref()
            .is_some_and(|pending| pending.renewal_id == renewal_id)
    }
}

#[derive(Default)]
struct ControllerInner {
    executions: HashMap<String, Execution>,
}

struct FinalizedExecution {
    off_peak_task_id: String,
    execution_id: String,
    session_id: String,
    state: LifecycleState,
    ticket_id: Option<String>,
    outcome: OffPeakOutcome,
    failure_reason: Option<String>,
}

struct ParsedClaim {
    task_id: String,
    ticket_id: Option<String>,
    session_id: String,
    conversation_id: Option<String>,
    workspace_path: String,
    workspace_identity: Option<String>,
    workspace_key: String,
    prompt: String,
    permission_mode: String,
    model: (String, String),
    execution_id: String,
}

pub(crate) struct OffPeakControllerDeps {
    pub store: Arc<dyn OffPeakExecutionStore>,
    pub runner: Arc<dyn OffPeakTurnRunner>,
    pub emit: OffPeakEventSink,
    pub register_workspace: OffPeakRegisterWorkspace,
    pub rollback_workspace: OffPeakRollbackWorkspace,
    pub install_hooks: OffPeakInstallHooks,
    pub clock: OffPeakClock,
}

/// Resident off-peak execution controller owned by WitCodeAgentService.
pub(crate) struct OffPeakController {
    store: Arc<dyn OffPeakExecutionStore>,
    runner: Arc<dyn OffPeakTurnRunner>,
    emit: OffPeakEventSink,
    register_workspace: OffPeakRegisterWorkspace,
    rollback_workspace: OffPeakRollbackWorkspace,
    install_hooks: OffPeakInstallHooks,
    clock: OffPeakClock,
    poll_interval: Duration,
    initial_delay: Duration,
    renewal_grace: Duration,
    inner: Mutex<ControllerInner>,
    wake: Arc<Notify>,
    next_renewal_id: AtomicI64,
    hooks_installed: AtomicBool,
    loop_started: AtomicBool,
    stopping: AtomicBool,
    loop_task: Mutex<Option<tokio::task::JoinHandle<()>>>,
}

impl OffPeakController {
    pub(crate) fn new(deps: OffPeakControllerDeps) -> Self {
        Self {
            store: deps.store,
            runner: deps.runner,
            emit: deps.emit,
            register_workspace: deps.register_workspace,
            rollback_workspace: deps.rollback_workspace,
            install_hooks: deps.install_hooks,
            clock: deps.clock,
            poll_interval: OFF_PEAK_SCHEDULER_POLL_INTERVAL,
            initial_delay: OFF_PEAK_SCHEDULER_INITIAL_DELAY,
            renewal_grace: OFF_PEAK_RENEWAL_GRACE,
            inner: Mutex::new(ControllerInner::default()),
            wake: Arc::new(Notify::new()),
            next_renewal_id: AtomicI64::new(1),
            hooks_installed: AtomicBool::new(false),
            loop_started: AtomicBool::new(false),
            stopping: AtomicBool::new(false),
            loop_task: Mutex::new(None),
        }
    }

    /// Builds the controller backed by the real service, misc off-peak task
    /// store and host agent runtime (all held through Weak references so the
    /// controller never keeps the service alive).
    pub(crate) fn for_service(service: &Arc<WitCodeAgentService>) -> Self {
        let store: Arc<dyn OffPeakExecutionStore> = Arc::new(ServiceOffPeakStore {
            service: Arc::downgrade(service),
        });
        let runner: Arc<dyn OffPeakTurnRunner> = Arc::new(ServiceOffPeakTurnRunner {
            service: Arc::downgrade(service),
        });
        let emit: OffPeakEventSink = {
            let weak = Arc::downgrade(service);
            Arc::new(move |payload: Json| {
                if let Some(service) = weak.upgrade() {
                    service.emit_off_peak_lifecycle(&payload);
                }
            })
        };
        let register_workspace: OffPeakRegisterWorkspace = {
            let weak = Arc::downgrade(service);
            Arc::new(
                move |path: &str, identity: Option<&str>, session_id: &str| {
                    let Some(service) = weak.upgrade() else {
                        return Err("off-peak service is no longer available".to_string());
                    };
                    let workspace = AutomationWorkspace::new(path, identity.map(str::to_string))
                        .map_err(|error| error.to_string())?;
                    let mut state = service.lock_inner();
                    let prepared =
                        prepare_automation_workspace_mapping(&mut state, &workspace, session_id)?;
                    Ok(OffPeakWorkspaceMapping {
                        inserted_workspace_target: prepared.inserted_workspace_target,
                        inserted_session_mapping: prepared.inserted_session_mapping,
                    })
                },
            )
        };
        let rollback_workspace: OffPeakRollbackWorkspace = {
            let weak = Arc::downgrade(service);
            Arc::new(
                move |path: &str,
                      identity: Option<&str>,
                      session_id: &str,
                      mapping: &OffPeakWorkspaceMapping| {
                    let Some(service) = weak.upgrade() else {
                        return;
                    };
                    let Ok(workspace) =
                        AutomationWorkspace::new(path, identity.map(str::to_string))
                    else {
                        return;
                    };
                    let prepared = PreparedAutomationMapping {
                        inserted_workspace_target: mapping.inserted_workspace_target,
                        inserted_session_mapping: mapping.inserted_session_mapping,
                    };
                    let mut state = service.lock_inner();
                    rollback_automation_workspace_mapping(
                        &mut state, &workspace, session_id, &prepared,
                    );
                },
            )
        };
        let install_hooks: OffPeakInstallHooks = {
            let off_peak_task = Arc::clone(&service.host.misc_services.off_peak_task);
            Arc::new(move |weak: Weak<OffPeakController>| {
                let wake_weak = weak.clone();
                let wake_hook: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
                    if let Some(controller) = wake_weak.upgrade() {
                        controller.notify_wake();
                    }
                });
                off_peak_task.set_executor_wake_hook(Some(wake_hook));
                let event_weak = weak;
                off_peak_task.set_execution_hook(Some(Arc::new(
                    move |task_id: &str, event: &str| {
                        if let Some(controller) = event_weak.upgrade() {
                            controller.on_service_execution_event(task_id, event);
                        }
                    },
                )));
                if tokio::runtime::Handle::try_current().is_ok() {
                    off_peak_task.start_sync();
                }
            })
        };
        Self::new(OffPeakControllerDeps {
            store,
            runner,
            emit,
            register_workspace,
            rollback_workspace,
            install_hooks,
            clock: Arc::new(now_ms),
        })
    }

    #[cfg(test)]
    fn with_timing(mut self, poll_interval: Duration, renewal_grace: Duration) -> Self {
        self.poll_interval = poll_interval;
        self.renewal_grace = renewal_grace;
        self
    }

    fn now(&self) -> i64 {
        (self.clock)()
    }

    pub(crate) fn active_count(&self) -> usize {
        let guard = self.lock_inner();
        guard.executions.len()
    }

    fn lock_inner(&self) -> std::sync::MutexGuard<'_, ControllerInner> {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn notify_wake(&self) {
        self.wake.notify_one();
    }

    /// Installs the service hooks and starts the background scheduling loop on
    /// the current Tokio runtime (idempotent; can be called again from a later
    /// Tokio context when the service was built outside one).
    pub(crate) fn ensure_started(self: &Arc<Self>) {
        if self.stopping.load(Ordering::SeqCst) {
            return;
        }
        if !self.hooks_installed.swap(true, Ordering::SeqCst) {
            (self.install_hooks)(Arc::downgrade(self));
        }
        if self.loop_started.swap(true, Ordering::SeqCst) {
            return;
        }
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            self.loop_started.store(false, Ordering::SeqCst);
            tracing::warn!(
                "off-peak scheduler loop was not started: no Tokio runtime context available"
            );
            return;
        };
        let weak = Arc::downgrade(self);
        let join = handle.spawn(async move {
            {
                let Some(controller) = weak.upgrade() else {
                    return;
                };
                let now = controller.now();
                if let Err(error) = controller.store.recover_interrupted(now) {
                    tracing::warn!(
                        error = %error,
                        "failed to recover interrupted off-peak tasks on scheduler startup"
                    );
                }
            }
            let mut first = true;
            loop {
                let (wake, delay) = {
                    let Some(controller) = weak.upgrade() else {
                        break;
                    };
                    if controller.stopping.load(Ordering::SeqCst) {
                        break;
                    }
                    let delay = if first {
                        controller.initial_delay
                    } else {
                        controller.poll_interval
                    };
                    (controller.wake.clone(), delay)
                };
                first = false;
                tokio::select! {
                    _ = tokio::time::sleep(delay) => {}
                    _ = wake.notified() => {}
                }
                let Some(controller) = weak.upgrade() else {
                    break;
                };
                if controller.stopping.load(Ordering::SeqCst) {
                    break;
                }
                let now = controller.now();
                controller.tick_and_spawn(now);
            }
        });
        if let Ok(mut guard) = self.loop_task.lock() {
            *guard = Some(join);
        }
    }

    /// Stops scheduling and cancels all in-flight off-peak turns.
    pub(crate) fn stop(&self) {
        self.stopping.store(true, Ordering::SeqCst);
        {
            let guard = self.lock_inner();
            for execution in guard.executions.values() {
                execution.cancel.cancel();
            }
        }
        self.wake.notify_waiters();
        if let Ok(mut guard) = self.loop_task.lock() {
            if let Some(handle) = guard.take() {
                handle.abort();
            }
        }
    }

    /// Claims due off-peak tasks at now and spawns one execution turn per
    /// claimed task on the current Tokio runtime.
    pub(crate) fn tick_and_spawn(self: &Arc<Self>, now: i64) -> usize {
        if self.stopping.load(Ordering::SeqCst) {
            return 0;
        }
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            tracing::warn!("off-peak scheduler tick skipped: no Tokio runtime context available");
            return 0;
        };
        let claims = match self.store.claim_due(now) {
            Ok(claims) => claims,
            Err(error) => {
                tracing::warn!(error = %error, "off-peak scheduler claim_due failed");
                return 0;
            }
        };
        let mut spawned = 0;
        for claim in claims {
            match self.prepare_claim(&claim, now) {
                Ok(Some(request)) => {
                    spawned += 1;
                    let controller = Arc::clone(self);
                    handle.spawn(async move {
                        controller.run_execution(request).await;
                    });
                }
                Ok(None) => {}
                Err(message) => {
                    tracing::warn!(error = %message, "off-peak claimed task could not be prepared");
                    let Some(task_id) = claim
                        .get("offPeakTaskId")
                        .and_then(Json::as_str)
                        .map(str::trim)
                        .filter(|value| !value.is_empty())
                        .map(str::to_string)
                    else {
                        continue;
                    };
                    let ticket_id = claim_ticket_id(&claim);
                    self.fail_claim(&task_id, ticket_id.as_deref(), &message, now);
                }
            }
        }
        spawned
    }

    fn fail_claim(&self, task_id: &str, expected_ticket_id: Option<&str>, reason: &str, now: i64) {
        match self.store.mark_running(task_id, now, None, None, None) {
            Ok(Some(_)) => match self.store.finish_task(
                task_id,
                "failed",
                Some(reason),
                expected_ticket_id,
                now,
            ) {
                Ok(_) => self.spawn_settle(task_id.to_string()),
                Err(error) => {
                    tracing::warn!(
                        task_id,
                        error = %error,
                        "failed to mark invalid off-peak claim as failed"
                    );
                }
            },
            Ok(None) => {
                if let Err(error) = self.store.release_claim(task_id, Some(reason), now) {
                    tracing::warn!(
                        task_id,
                        error = %error,
                        "failed to release off-peak claim that was no longer queued"
                    );
                }
            }
            Err(error) => {
                tracing::warn!(
                    task_id,
                    error = %error,
                    "failed to transition invalid off-peak claim to running"
                );
                let _ = self.store.release_claim(task_id, Some(reason), now);
            }
        }
    }

    fn prepare_claim(&self, claim: &Json, now: i64) -> Result<Option<OffPeakTurnRequest>, String> {
        let parsed = parse_claim(claim)?;
        let Some(ticket_id) = parsed.ticket_id.clone() else {
            self.fail_claim(
                &parsed.task_id,
                None,
                "off-peak task has no active ticket",
                now,
            );
            return Ok(None);
        };
        let mapping = match (self.register_workspace)(
            &parsed.workspace_path,
            parsed.workspace_identity.as_deref(),
            &parsed.session_id,
        ) {
            Ok(mapping) => mapping,
            Err(message) => {
                self.fail_claim(&parsed.task_id, Some(&ticket_id), &message, now);
                return Ok(None);
            }
        };
        match self.store.mark_running(
            &parsed.task_id,
            now,
            parsed.conversation_id.as_deref(),
            Some(&parsed.session_id),
            Some(&ticket_id),
        ) {
            Ok(Some(_)) => {}
            Ok(None) => {
                (self.rollback_workspace)(
                    &parsed.workspace_path,
                    parsed.workspace_identity.as_deref(),
                    &parsed.session_id,
                    &mapping,
                );
                return Ok(None);
            }
            Err(error) => {
                (self.rollback_workspace)(
                    &parsed.workspace_path,
                    parsed.workspace_identity.as_deref(),
                    &parsed.session_id,
                    &mapping,
                );
                return Err(format!("failed to mark off-peak task running: {error}"));
            }
        }
        let cancel = CancelToken::new();
        let execution = Execution {
            off_peak_task_id: parsed.task_id.clone(),
            execution_id: parsed.execution_id.clone(),
            session_id: parsed.session_id.clone(),
            workspace_key: parsed.workspace_key.clone(),
            workspace_path: parsed.workspace_path.clone(),
            ticket_id: Some(ticket_id),
            state: LifecycleState::RunningIdle,
            cancel: cancel.clone(),
            user_owned: false,
            pending_renewal: None,
            last_accepted_renewal: None,
        };
        {
            let mut guard = self.lock_inner();
            if let Some(previous) = guard.executions.insert(parsed.task_id.clone(), execution) {
                // Should not happen with an atomic claim; cancel the stale
                // local turn so it cannot overlap the new execution.
                previous.cancel.cancel();
            }
        }
        (self.emit)(lifecycle_payload(
            &parsed.session_id,
            &parsed.execution_id,
            &parsed.task_id,
            json!({"type": "state_changed", "state": LifecycleState::RunningIdle.as_str()}),
        ));
        Ok(Some(OffPeakTurnRequest {
            off_peak_task_id: parsed.task_id,
            execution_id: parsed.execution_id,
            workspace_key: parsed.workspace_key,
            workspace_path: parsed.workspace_path,
            workspace_identity: parsed.workspace_identity,
            session_id: parsed.session_id,
            prompt: parsed.prompt,
            permission_mode: parsed.permission_mode,
            model: Some(parsed.model),
            cancel,
        }))
    }

    async fn run_execution(self: Arc<Self>, request: OffPeakTurnRequest) {
        let turn_request = request.clone();
        let outcome = self.runner.run_turn(turn_request).await;
        self.on_turn_finished(&request, outcome).await;
    }

    async fn on_turn_finished(&self, run: &OffPeakTurnRequest, outcome: OffPeakTurnOutcome) {
        let now = self.now();
        let unavailable = matches!(outcome, OffPeakTurnOutcome::Unavailable(_));
        if self.stopping.load(Ordering::SeqCst) || unavailable {
            if let OffPeakTurnOutcome::Unavailable(message) = &outcome {
                tracing::warn!(
                    task_id = %run.off_peak_task_id,
                    error = %message,
                    "off-peak turn runtime unavailable; requeueing task"
                );
            }
            if self.remove_execution(&run.execution_id) {
                if let Err(error) = self.store.requeue_running(&run.off_peak_task_id, now) {
                    tracing::warn!(
                        task_id = %run.off_peak_task_id,
                        error = %error,
                        "failed to requeue interrupted off-peak task"
                    );
                }
            }
            return;
        }
        let (outcome, failure_reason) = match outcome {
            OffPeakTurnOutcome::Succeeded => (OffPeakOutcome::Succeeded, None),
            OffPeakTurnOutcome::Cancelled(message) => {
                tracing::info!(
                    task_id = %run.off_peak_task_id,
                    message = %message,
                    "off-peak turn cancelled"
                );
                (OffPeakOutcome::Stopped, None)
            }
            OffPeakTurnOutcome::Failed(message) => {
                let reason = if message.trim().is_empty() {
                    "off-peak turn failed".to_string()
                } else {
                    message.trim().to_string()
                };
                (OffPeakOutcome::Failed, Some(reason))
            }
            OffPeakTurnOutcome::Unavailable(_) => unreachable!("handled above"),
        };
        if let Some(finalized) =
            self.take_execution_by_execution(&run.execution_id, |_| true, outcome, failure_reason)
        {
            let task_id = finalized.off_peak_task_id.clone();
            if self.complete_finalized(finalized, now) {
                self.settle_task(&task_id).await;
            }
        }
    }

    fn take_execution_by_execution<F>(
        &self,
        execution_id: &str,
        predicate: F,
        outcome: OffPeakOutcome,
        failure_reason: Option<String>,
    ) -> Option<FinalizedExecution>
    where
        F: Fn(&Execution) -> bool,
    {
        let mut guard = self.lock_inner();
        let key = guard.executions.iter().find_map(|(key, execution)| {
            (execution.execution_id == execution_id && predicate(execution)).then(|| key.clone())
        })?;
        take_execution_locked(&mut guard, &key, outcome, failure_reason)
    }

    fn take_execution_by_task<F>(
        &self,
        task_id: &str,
        predicate: F,
        outcome: OffPeakOutcome,
        failure_reason: Option<String>,
    ) -> Option<FinalizedExecution>
    where
        F: Fn(&Execution) -> bool,
    {
        let mut guard = self.lock_inner();
        let matches = guard.executions.get(task_id).is_some_and(predicate);
        if !matches {
            return None;
        }
        take_execution_locked(&mut guard, task_id, outcome, failure_reason)
    }

    fn remove_execution(&self, execution_id: &str) -> bool {
        let mut guard = self.lock_inner();
        let key = guard.executions.iter().find_map(|(key, execution)| {
            (execution.execution_id == execution_id).then(|| key.clone())
        });
        let Some(key) = key else {
            return false;
        };
        let Some(execution) = guard.executions.remove(&key) else {
            return false;
        };
        execution.cancel.cancel();
        true
    }

    /// Persists the terminal state, emits the lifecycle notifications and
    /// returns whether the persisted transition succeeded.
    fn complete_finalized(&self, finalized: FinalizedExecution, now: i64) -> bool {
        match self.store.finish_task(
            &finalized.off_peak_task_id,
            finalized.outcome.as_str(),
            finalized.failure_reason.as_deref(),
            finalized.ticket_id.as_deref(),
            now,
        ) {
            Ok(Some(_)) => {}
            Ok(None) => {
                tracing::warn!(
                    task_id = %finalized.off_peak_task_id,
                    "off-peak task disappeared before terminal state could be persisted"
                );
                return false;
            }
            Err(error) => {
                tracing::warn!(
                    task_id = %finalized.off_peak_task_id,
                    error = %error,
                    "failed to persist terminal off-peak task state"
                );
                return false;
            }
        }
        (self.emit)(lifecycle_payload(
            &finalized.session_id,
            &finalized.execution_id,
            &finalized.off_peak_task_id,
            json!({"type": "state_changed", "state": finalized.state.as_str()}),
        ));
        if let Some(ticket_id) = &finalized.ticket_id {
            (self.emit)(lifecycle_payload(
                &finalized.session_id,
                &finalized.execution_id,
                &finalized.off_peak_task_id,
                json!({"type": "ticket_released", "ticketId": ticket_id}),
            ));
        }
        (self.emit)(lifecycle_payload(
            &finalized.session_id,
            &finalized.execution_id,
            &finalized.off_peak_task_id,
            json!({"type": "completed", "outcome": finalized.outcome.as_str()}),
        ));
        true
    }

    async fn settle_task(&self, task_id: &str) {
        if let Err(error) = self.store.settle_terminal(task_id).await {
            tracing::warn!(
                task_id,
                error = %error,
                "failed to settle terminal off-peak task ticket"
            );
        }
    }

    fn spawn_settle(&self, task_id: String) {
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let store = Arc::clone(&self.store);
        handle.spawn(async move {
            if let Err(error) = store.settle_terminal(&task_id).await {
                tracing::warn!(
                    task_id,
                    error = %error,
                    "failed to settle terminal off-peak task ticket"
                );
            }
        });
    }

    /// Observer invoked by OffPeakTaskService when an execution tracked by
    /// the controller is cancelled/failed externally or its ticket expires.
    fn on_service_execution_event(self: &Arc<Self>, task_id: &str, event: &str) {
        match event {
            "cancelled" => {
                if let Some(finalized) =
                    self.take_execution_by_task(task_id, |_| true, OffPeakOutcome::Stopped, None)
                {
                    self.complete_finalized(finalized, self.now());
                }
            }
            "failed" => {
                if let Some(finalized) =
                    self.take_execution_by_task(task_id, |_| true, OffPeakOutcome::Failed, None)
                {
                    self.complete_finalized(finalized, self.now());
                }
            }
            "ticket_expired" => self.handle_ticket_expired(task_id),
            other => {
                tracing::warn!(task_id, event = other, "unknown off-peak execution event");
            }
        }
    }

    fn handle_ticket_expired(self: &Arc<Self>, task_id: &str) {
        enum Action {
            AwaitRenewal {
                execution_id: String,
                renewal_id: i64,
                payloads: Vec<Json>,
            },
            FailWithoutTicket(FinalizedExecution),
        }
        let now = self.now();
        let action = {
            let mut guard = self.lock_inner();
            let Some(execution) = guard.executions.get_mut(task_id) else {
                return;
            };
            if execution.user_owned || execution.pending_renewal.is_some() {
                return;
            }
            match execution.ticket_id.clone() {
                Some(expired_ticket_id) => {
                    let renewal_id = self.next_renewal_id.fetch_add(1, Ordering::SeqCst);
                    execution.pending_renewal = Some(PendingRenewal { renewal_id });
                    execution.state = LifecycleState::WaitingTicket;
                    let state_payload = lifecycle_payload(
                        &execution.session_id,
                        &execution.execution_id,
                        &execution.off_peak_task_id,
                        json!({
                            "type": "state_changed",
                            "state": LifecycleState::WaitingTicket.as_str(),
                        }),
                    );
                    let needed_payload = lifecycle_payload(
                        &execution.session_id,
                        &execution.execution_id,
                        &execution.off_peak_task_id,
                        json!({
                            "type": "ticket_needed",
                            "renewalId": renewal_id,
                            "expiredTicketId": expired_ticket_id,
                        }),
                    );
                    Action::AwaitRenewal {
                        execution_id: execution.execution_id.clone(),
                        renewal_id,
                        payloads: vec![state_payload, needed_payload],
                    }
                }
                None => {
                    let execution = guard
                        .executions
                        .remove(task_id)
                        .expect("execution checked above");
                    execution.cancel.cancel();
                    Action::FailWithoutTicket(FinalizedExecution {
                        off_peak_task_id: execution.off_peak_task_id,
                        execution_id: execution.execution_id,
                        session_id: execution.session_id,
                        state: LifecycleState::Completed,
                        ticket_id: None,
                        outcome: OffPeakOutcome::Failed,
                        failure_reason: Some(OFF_PEAK_TICKET_EXPIRED_MARKER.to_string()),
                    })
                }
            }
        };
        match action {
            Action::AwaitRenewal {
                execution_id,
                renewal_id,
                payloads,
            } => {
                for payload in payloads {
                    (self.emit)(payload);
                }
                if let Ok(handle) = tokio::runtime::Handle::try_current() {
                    let weak = Arc::downgrade(self);
                    let grace = self.renewal_grace;
                    let task_id = task_id.to_string();
                    handle.spawn(async move {
                        tokio::time::sleep(grace).await;
                        if let Some(controller) = weak.upgrade() {
                            controller.on_renewal_timeout(&task_id, &execution_id, renewal_id);
                        }
                    });
                } else if let Some(finalized) = self.take_execution_by_task(
                    task_id,
                    |execution| execution.has_pending_renewal(renewal_id),
                    OffPeakOutcome::Failed,
                    Some(OFF_PEAK_TICKET_EXPIRED_MARKER.to_string()),
                ) {
                    self.complete_finalized(finalized, now);
                }
            }
            Action::FailWithoutTicket(finalized) => {
                if self.complete_finalized(finalized, now) {
                    self.spawn_settle(task_id.to_string());
                }
            }
        }
    }

    fn on_renewal_timeout(&self, task_id: &str, execution_id: &str, renewal_id: i64) {
        let Some(finalized) = self.take_execution_by_task(
            task_id,
            |execution| {
                execution.execution_id == execution_id && execution.has_pending_renewal(renewal_id)
            },
            OffPeakOutcome::Failed,
            Some(OFF_PEAK_TICKET_EXPIRED_MARKER.to_string()),
        ) else {
            return;
        };
        let now = self.now();
        if self.complete_finalized(finalized, now) {
            self.spawn_settle(task_id.to_string());
        }
    }

    /// Serves controlOffPeakExecutionV4 against the active executions.
    pub(crate) async fn handle_control(
        &self,
        target: &WorkspaceTarget,
        control: &Json,
    ) -> Result<bool, OffPeakControlError> {
        let parsed = parse_control(control).map_err(OffPeakControlError::Invalid)?;
        let now = self.now();
        match parsed {
            OffPeakControl::Cancel {
                session_id,
                execution_id,
            } => {
                let Some(finalized) = self.take_execution_by_execution(
                    &execution_id,
                    |execution| {
                        execution.session_id == session_id && workspace_matches(execution, target)
                    },
                    OffPeakOutcome::Stopped,
                    None,
                ) else {
                    return Ok(false);
                };
                let task_id = finalized.off_peak_task_id.clone();
                if self.complete_finalized(finalized, now) {
                    self.settle_task(&task_id).await;
                }
                Ok(true)
            }
            OffPeakControl::ReplaceTicket {
                session_id,
                execution_id,
                renewal_id,
                ticket_id,
            } => self
                .replace_ticket(
                    target,
                    &session_id,
                    &execution_id,
                    renewal_id,
                    &ticket_id,
                    now,
                )
                .map_err(OffPeakControlError::Internal),
        }
    }

    fn replace_ticket(
        &self,
        target: &WorkspaceTarget,
        session_id: &str,
        execution_id: &str,
        renewal_id: i64,
        ticket_id: &str,
        now: i64,
    ) -> Result<bool, String> {
        let mut state_changed = None;
        let accepted = {
            let mut guard = self.lock_inner();
            let Some(execution) = guard.executions.values_mut().find(|execution| {
                execution.execution_id == execution_id
                    && execution.session_id == session_id
                    && workspace_matches(execution, target)
            }) else {
                return Ok(false);
            };
            if !execution.has_pending_renewal(renewal_id) {
                let idempotent_retry = execution.last_accepted_renewal.as_ref().is_some_and(
                    |(accepted_renewal, accepted_ticket)| {
                        *accepted_renewal == renewal_id && accepted_ticket == ticket_id
                    },
                );
                return Ok(idempotent_retry);
            }
            // Hold the controller lock across the synchronous ticket update so
            // the renewal timer cannot finalize the execution with a stale
            // ticket between the DB write and the in-memory handoff.
            match self
                .store
                .update_ticket(&execution.off_peak_task_id, ticket_id, now)?
            {
                Some(_) => {
                    execution.ticket_id = Some(ticket_id.to_string());
                    execution.pending_renewal = None;
                    execution.last_accepted_renewal = Some((renewal_id, ticket_id.to_string()));
                    execution.state = LifecycleState::RunningIdle;
                    state_changed = Some(lifecycle_payload(
                        &execution.session_id,
                        &execution.execution_id,
                        &execution.off_peak_task_id,
                        json!({
                            "type": "state_changed",
                            "state": LifecycleState::RunningIdle.as_str(),
                        }),
                    ));
                    true
                }
                None => false,
            }
        };
        if let Some(payload) = state_changed {
            (self.emit)(payload);
        }
        Ok(accepted)
    }
}

impl Drop for OffPeakController {
    fn drop(&mut self) {
        self.stop();
    }
}

fn take_execution_locked(
    guard: &mut ControllerInner,
    key: &str,
    outcome: OffPeakOutcome,
    failure_reason: Option<String>,
) -> Option<FinalizedExecution> {
    let execution = guard.executions.remove(key)?;
    execution.cancel.cancel();
    let state = match outcome {
        OffPeakOutcome::Stopped => LifecycleState::Cancelled,
        OffPeakOutcome::Succeeded | OffPeakOutcome::Failed => LifecycleState::Completed,
    };
    Some(FinalizedExecution {
        off_peak_task_id: execution.off_peak_task_id,
        execution_id: execution.execution_id,
        session_id: execution.session_id,
        state,
        ticket_id: execution.ticket_id,
        outcome,
        failure_reason,
    })
}

fn workspace_matches(execution: &Execution, target: &WorkspaceTarget) -> bool {
    execution.workspace_key == target.workspace_key
        && crate::v4_methods::normalize_workspace_path_for_match(&execution.workspace_path)
            == crate::v4_methods::normalize_workspace_path_for_match(&target.workspace_path)
}

fn lifecycle_payload(
    session_id: &str,
    execution_id: &str,
    off_peak_task_id: &str,
    fields: Json,
) -> Json {
    let mut object = Map::new();
    object.insert(
        "sessionId".to_string(),
        Json::String(session_id.to_string()),
    );
    object.insert(
        "executionId".to_string(),
        Json::String(execution_id.to_string()),
    );
    object.insert(
        "offPeakTaskId".to_string(),
        Json::String(off_peak_task_id.to_string()),
    );
    if let Json::Object(fields) = fields {
        for (key, value) in fields {
            object.insert(key, value);
        }
    }
    Json::Object(object)
}

fn claim_ticket_id(claim: &Json) -> Option<String> {
    claim
        .get("serverTicketId")
        .and_then(Json::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
}

fn parse_claim(claim: &Json) -> Result<ParsedClaim, String> {
    let task_id = non_empty_claim_string(claim, "offPeakTaskId")?;
    let ticket_id = claim_ticket_id(claim);
    let workspace_path = non_empty_claim_string(claim, "workspacePath")?;
    let workspace_identity = claim
        .get("workspaceIdentity")
        .and_then(Json::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string);
    let workspace_key = workspace_identity
        .clone()
        .unwrap_or_else(|| workspace_path.clone());
    let session_id = claim
        .get("sessionId")
        .and_then(Json::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| format!("sess_{}", Uuid::new_v4().simple()));
    let conversation_id = claim
        .get("conversationId")
        .and_then(Json::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string);
    let prompt = claim
        .get("prompt")
        .and_then(Json::as_str)
        .filter(|value| !value.trim().is_empty())
        .ok_or_else(|| "off-peak task prompt must be a non-empty string".to_string())?
        .to_string();
    let permission_mode = claim
        .get("permissionMode")
        .and_then(Json::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or("build")
        .to_string();
    let model = parse_model_selection(claim.get("modelSelection"))
        .ok_or_else(|| "off-peak task model selection is missing or invalid".to_string())?;
    Ok(ParsedClaim {
        task_id,
        ticket_id,
        session_id,
        conversation_id,
        workspace_path,
        workspace_identity,
        workspace_key,
        prompt,
        permission_mode,
        model,
        execution_id: format!("offpeak_{}", Uuid::new_v4().simple()),
    })
}

fn non_empty_claim_string(claim: &Json, field: &str) -> Result<String, String> {
    claim
        .get(field)
        .and_then(Json::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
        .ok_or_else(|| format!("{field} must be a non-empty string"))
}

enum OffPeakControl {
    ReplaceTicket {
        session_id: String,
        execution_id: String,
        renewal_id: i64,
        ticket_id: String,
    },
    Cancel {
        session_id: String,
        execution_id: String,
    },
}

fn parse_control(control: &Json) -> Result<OffPeakControl, String> {
    let Some(object) = control.as_object() else {
        return Err("control must be an object".to_string());
    };
    let action = object
        .get("action")
        .and_then(Json::as_str)
        .ok_or_else(|| "control.action must be a string".to_string())?;
    let session_id = required_control_string(object, "sessionId")?;
    let execution_id = required_control_string(object, "executionId")?;
    match action {
        "replace_ticket" => {
            reject_unknown_control_keys(
                object,
                &[
                    "sessionId",
                    "executionId",
                    "action",
                    "renewalId",
                    "ticketId",
                    "requestAuth",
                ],
            )?;
            let renewal_id = object
                .get("renewalId")
                .and_then(Json::as_i64)
                .filter(|value| *value > 0)
                .ok_or_else(|| "control.renewalId must be a positive integer".to_string())?;
            let ticket_id = required_control_string(object, "ticketId")?;
            let auth = object
                .get("requestAuth")
                .ok_or_else(|| "control.requestAuth is required".to_string())?;
            let Some(auth_object) = auth.as_object() else {
                return Err("control.requestAuth must be an object".to_string());
            };
            for key in ["apiKey", "apiKeyId", "accountScope", "headers"] {
                if auth_object.get(key).is_some_and(Json::is_null) {
                    return Err(format!("control.requestAuth.{key} must not be null"));
                }
            }
            let parsed_auth: ModelExecutionRequestAuth = serde_json::from_value(auth.clone())
                .map_err(|error| format!("control.requestAuth is invalid: {error}"))?;
            validate_request_auth(&parsed_auth)?;
            Ok(OffPeakControl::ReplaceTicket {
                session_id,
                execution_id,
                renewal_id,
                ticket_id,
            })
        }
        "cancel" => {
            reject_unknown_control_keys(object, &["sessionId", "executionId", "action"])?;
            Ok(OffPeakControl::Cancel {
                session_id,
                execution_id,
            })
        }
        other => Err(format!("unsupported off-peak control action: {other}")),
    }
}

fn required_control_string(object: &Map<String, Json>, field: &str) -> Result<String, String> {
    object
        .get(field)
        .and_then(Json::as_str)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
        .ok_or_else(|| format!("control.{field} must be a non-empty string"))
}

fn reject_unknown_control_keys(object: &Map<String, Json>, allowed: &[&str]) -> Result<(), String> {
    for key in object.keys() {
        if !allowed.contains(&key.as_str()) {
            return Err(format!("control has unsupported field: {key}"));
        }
    }
    Ok(())
}

fn validate_request_auth(auth: &ModelExecutionRequestAuth) -> Result<(), String> {
    if let Some(api_key) = &auth.api_key {
        if api_key.is_empty() {
            return Err("control.requestAuth.apiKey must be non-empty".to_string());
        }
    }
    if let Some(api_key_id) = &auth.api_key_id {
        if api_key_id.trim().is_empty() {
            return Err("control.requestAuth.apiKeyId must be non-empty".to_string());
        }
    }
    if let Some(scope) = &auth.account_scope {
        let valid = scope.len() == 64
            && scope
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte));
        if !valid {
            return Err(
                "control.requestAuth.accountScope must be 64 lowercase hex characters".to_string(),
            );
        }
    }
    if let Some(headers) = &auth.headers {
        for (key, value) in headers {
            if key.is_empty() || value.is_empty() {
                return Err("control.requestAuth.headers keys/values must be non-empty".to_string());
            }
        }
    }
    Ok(())
}

// ── Real service-backed store / runner ─────────────────────────────────────

struct ServiceOffPeakStore {
    service: Weak<WitCodeAgentService>,
}

impl ServiceOffPeakStore {
    fn service(&self) -> Result<Arc<WitCodeAgentService>, String> {
        self.service
            .upgrade()
            .ok_or_else(|| "off-peak runtime is no longer available".to_string())
    }
}

impl OffPeakExecutionStore for ServiceOffPeakStore {
    fn recover_interrupted(&self, now: i64) -> Result<u64, String> {
        let service = self.service()?;
        service
            .host
            .misc_services
            .off_peak_task
            .recover_interrupted_for_executor(now)
            .map_err(|error| error.to_string())
    }

    fn claim_due(&self, now: i64) -> Result<Vec<Json>, String> {
        let service = self.service()?;
        service
            .host
            .misc_services
            .off_peak_task
            .claim_due_for_executor(now)
            .map_err(|error| error.to_string())
    }

    fn mark_running(
        &self,
        task_id: &str,
        now: i64,
        conversation_id: Option<&str>,
        session_id: Option<&str>,
        ticket_id: Option<&str>,
    ) -> Result<Option<Json>, String> {
        let service = self.service()?;
        service
            .host
            .misc_services
            .off_peak_task
            .mark_running_for_executor(task_id, now, conversation_id, session_id, ticket_id)
            .map_err(|error| error.to_string())
    }

    fn release_claim(&self, task_id: &str, error: Option<&str>, now: i64) -> Result<(), String> {
        let service = self.service()?;
        service
            .host
            .misc_services
            .off_peak_task
            .release_claim_for_executor(task_id, error, now)
            .map_err(|error| error.to_string())
    }

    fn requeue_running(&self, task_id: &str, now: i64) -> Result<Option<Json>, String> {
        let service = self.service()?;
        service
            .host
            .misc_services
            .off_peak_task
            .requeue_running_for_executor(task_id, now)
            .map_err(|error| error.to_string())
    }

    fn finish_task(
        &self,
        task_id: &str,
        outcome: &str,
        error: Option<&str>,
        expected_ticket_id: Option<&str>,
        now: i64,
    ) -> Result<Option<Json>, String> {
        let service = self.service()?;
        service
            .host
            .misc_services
            .off_peak_task
            .finish_task_for_executor(task_id, outcome, error, expected_ticket_id, now)
            .map_err(|error| error.to_string())
    }

    fn update_ticket(
        &self,
        task_id: &str,
        ticket_id: &str,
        now: i64,
    ) -> Result<Option<Json>, String> {
        let service = self.service()?;
        service
            .host
            .misc_services
            .off_peak_task
            .update_ticket_for_executor(task_id, ticket_id, now)
            .map_err(|error| error.to_string())
    }

    fn settle_terminal<'a>(
        &'a self,
        task_id: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send + 'a>> {
        Box::pin(async move {
            let service = self.service()?;
            let task_service = Arc::clone(&service.host.misc_services.off_peak_task);
            drop(service);
            task_service
                .settle_terminal_task_for_executor(task_id)
                .await
                .map_err(|error| error.to_string())
        })
    }
}

struct ServiceOffPeakTurnRunner {
    service: Weak<WitCodeAgentService>,
}

impl OffPeakTurnRunner for ServiceOffPeakTurnRunner {
    fn run_turn<'a>(
        &'a self,
        request: OffPeakTurnRequest,
    ) -> Pin<Box<dyn Future<Output = OffPeakTurnOutcome> + Send + 'a>> {
        Box::pin(async move {
            let Some(service) = self.service.upgrade() else {
                return OffPeakTurnOutcome::Unavailable(
                    "off-peak runtime is no longer available".to_string(),
                );
            };
            run_off_peak_turn_on_service(&service, request).await
        })
    }
}

async fn run_off_peak_turn_on_service(
    service: &WitCodeAgentService,
    turn: OffPeakTurnRequest,
) -> OffPeakTurnOutcome {
    if let Err(error) = service
        .host
        .session_service
        .initialize_workspace(&json!({
            "workspacePath": turn.workspace_path,
            "workspaceIdentity": turn.workspace_identity,
        }))
        .await
    {
        tracing::warn!(
            task_id = %turn.off_peak_task_id,
            error = %error.message(),
            "failed to initialize session workspace before off-peak turn"
        );
    }
    service.v4_runtime().ensure_workspace(&turn.workspace_key);
    let mut request =
        AgentTurnRequest::new_off_peak(turn.workspace_path, turn.session_id, turn.prompt)
            .with_mode(crate::session_methods::parse_mode(Some(
                &turn.permission_mode,
            )))
            .with_cancel(turn.cancel);
    if let Some(identity) = turn.workspace_identity {
        request = request.with_workspace_identity(identity);
    }
    if let Some((provider_id, model_id)) = turn.model {
        request = request.with_model(provider_id, model_id);
    }
    match service.host.agent.run_off_peak_turn(request).await {
        Ok(result) => {
            classify_turn_result(result.outcome.result_type, result.outcome.error.as_ref())
        }
        Err(error) => {
            let message = error.message.trim();
            OffPeakTurnOutcome::Failed(if message.is_empty() {
                "off-peak turn failed".to_string()
            } else {
                message.to_string()
            })
        }
    }
}

fn classify_turn_result(
    result_type: TurnResultType,
    error: Option<&ErrorPayload>,
) -> OffPeakTurnOutcome {
    let message_or = |fallback: &str| {
        error
            .map(|payload| payload.message.trim())
            .filter(|message| !message.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| fallback.to_string())
    };
    match result_type {
        TurnResultType::Success => OffPeakTurnOutcome::Succeeded,
        TurnResultType::Cancelled => {
            OffPeakTurnOutcome::Cancelled(message_or("off-peak turn was cancelled"))
        }
        other => OffPeakTurnOutcome::Failed(message_or(&format!(
            "off-peak turn failed: {}",
            other.as_str()
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;
    use std::sync::atomic::{AtomicI64 as TestAtomicI64, AtomicUsize};
    use std::sync::Mutex as StdMutex;
    use tokio::sync::Semaphore;

    #[derive(Debug, Clone)]
    struct FakeTask {
        status: String,
        ticket_id: Option<String>,
        session_id: Option<String>,
        conversation_id: Option<String>,
        failure_reason: Option<String>,
        last_error: Option<String>,
    }

    impl FakeTask {
        fn queued(ticket_id: Option<&str>) -> Self {
            Self {
                status: "queued".to_string(),
                ticket_id: ticket_id.map(str::to_string),
                session_id: None,
                conversation_id: None,
                failure_reason: None,
                last_error: None,
            }
        }

        fn to_json(&self, task_id: &str) -> Json {
            json!({
                "offPeakTaskId": task_id,
                "status": self.status,
                "serverTicketId": self.ticket_id,
                "sessionId": self.session_id,
                "conversationId": self.conversation_id,
                "failureReason": self.failure_reason,
            })
        }
    }

    #[derive(Default)]
    struct FakeStoreInner {
        tasks: HashMap<String, FakeTask>,
        claims: VecDeque<Json>,
        calls: Vec<String>,
        settled: Vec<String>,
        fail_update_ticket: bool,
        fail_finish_task: bool,
    }

    struct FakeStore {
        inner: StdMutex<FakeStoreInner>,
    }

    impl FakeStore {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                inner: StdMutex::new(FakeStoreInner::default()),
            })
        }

        fn push_claim(&self, task_id: &str, ticket_id: Option<&str>, body: Json) {
            let mut inner = self.inner.lock().unwrap();
            inner
                .tasks
                .insert(task_id.to_string(), FakeTask::queued(ticket_id));
            let mut claim = body;
            if let Some(object) = claim.as_object_mut() {
                object.insert("offPeakTaskId".to_string(), json!(task_id));
                object.insert("serverTicketId".to_string(), json!(ticket_id));
            }
            inner.claims.push_back(claim);
        }

        fn task(&self, task_id: &str) -> Option<FakeTask> {
            self.inner.lock().unwrap().tasks.get(task_id).cloned()
        }

        fn set_status(&self, task_id: &str, status: &str, failure_reason: Option<&str>) {
            if let Some(task) = self.inner.lock().unwrap().tasks.get_mut(task_id) {
                task.status = status.to_string();
                task.failure_reason = failure_reason.map(str::to_string);
            }
        }

        fn calls(&self) -> Vec<String> {
            self.inner.lock().unwrap().calls.clone()
        }

        fn settled(&self) -> Vec<String> {
            self.inner.lock().unwrap().settled.clone()
        }

        fn set_fail_update_ticket(&self, fail: bool) {
            self.inner.lock().unwrap().fail_update_ticket = fail;
        }

        fn set_fail_finish_task(&self, fail: bool) {
            self.inner.lock().unwrap().fail_finish_task = fail;
        }
    }

    impl OffPeakExecutionStore for FakeStore {
        fn recover_interrupted(&self, now: i64) -> Result<u64, String> {
            self.inner
                .lock()
                .unwrap()
                .calls
                .push(format!("recover:{now}"));
            Ok(0)
        }

        fn claim_due(&self, now: i64) -> Result<Vec<Json>, String> {
            let mut inner = self.inner.lock().unwrap();
            inner.calls.push(format!("claim_due:{now}"));
            Ok(inner.claims.drain(..).collect())
        }

        fn mark_running(
            &self,
            task_id: &str,
            now: i64,
            conversation_id: Option<&str>,
            session_id: Option<&str>,
            ticket_id: Option<&str>,
        ) -> Result<Option<Json>, String> {
            let mut inner = self.inner.lock().unwrap();
            inner.calls.push(format!(
                "mark_running:{task_id}:{now}:{conversation_id:?}:{session_id:?}:{ticket_id:?}"
            ));
            let Some(task) = inner.tasks.get_mut(task_id) else {
                return Ok(None);
            };
            if task.status != "queued" {
                return Ok(None);
            }
            task.status = "running".to_string();
            if let Some(value) = conversation_id {
                task.conversation_id = Some(value.to_string());
            }
            if let Some(value) = session_id {
                task.session_id = Some(value.to_string());
            }
            if let Some(value) = ticket_id {
                task.ticket_id = Some(value.to_string());
            }
            Ok(Some(task.to_json(task_id)))
        }

        fn release_claim(
            &self,
            task_id: &str,
            error: Option<&str>,
            now: i64,
        ) -> Result<(), String> {
            let mut inner = self.inner.lock().unwrap();
            inner
                .calls
                .push(format!("release_claim:{task_id}:{now}:{error:?}"));
            if let Some(task) = inner.tasks.get_mut(task_id) {
                task.last_error = error.map(str::to_string);
            }
            Ok(())
        }

        fn requeue_running(&self, task_id: &str, now: i64) -> Result<Option<Json>, String> {
            let mut inner = self.inner.lock().unwrap();
            inner.calls.push(format!("requeue_running:{task_id}:{now}"));
            let Some(task) = inner.tasks.get_mut(task_id) else {
                return Ok(None);
            };
            if task.status != "running" {
                return Ok(None);
            }
            task.status = "queued".to_string();
            Ok(Some(task.to_json(task_id)))
        }

        fn finish_task(
            &self,
            task_id: &str,
            outcome: &str,
            error: Option<&str>,
            expected_ticket_id: Option<&str>,
            now: i64,
        ) -> Result<Option<Json>, String> {
            let mut inner = self.inner.lock().unwrap();
            inner.calls.push(format!(
                "finish_task:{task_id}:{outcome}:{error:?}:{expected_ticket_id:?}:{now}"
            ));
            if inner.fail_finish_task {
                return Err("finish task failed".to_string());
            }
            let Some(task) = inner.tasks.get_mut(task_id) else {
                return Ok(None);
            };
            if task.status == "running" && task.ticket_id.as_deref() == expected_ticket_id {
                task.status = match outcome {
                    "succeeded" => "completed",
                    "failed" => "failed",
                    "stopped" | "cancelled" => "cancelled",
                    other => return Err(format!("invalid outcome: {other}")),
                }
                .to_string();
                task.failure_reason = if outcome == "failed" {
                    error.map(str::to_string)
                } else {
                    None
                };
            }
            Ok(Some(task.to_json(task_id)))
        }

        fn update_ticket(
            &self,
            task_id: &str,
            ticket_id: &str,
            now: i64,
        ) -> Result<Option<Json>, String> {
            let mut inner = self.inner.lock().unwrap();
            inner
                .calls
                .push(format!("update_ticket:{task_id}:{ticket_id}:{now}"));
            if inner.fail_update_ticket {
                return Err("update ticket failed".to_string());
            }
            let Some(task) = inner.tasks.get_mut(task_id) else {
                return Ok(None);
            };
            if task.status != "running" {
                return Ok(None);
            }
            task.ticket_id = Some(ticket_id.to_string());
            Ok(Some(task.to_json(task_id)))
        }

        fn settle_terminal<'a>(
            &'a self,
            task_id: &'a str,
        ) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send + 'a>> {
            Box::pin(async move {
                let mut inner = self.inner.lock().unwrap();
                inner.calls.push(format!("settle:{task_id}"));
                inner.settled.push(task_id.to_string());
                Ok(())
            })
        }
    }

    struct FakeRunner {
        requests: StdMutex<Vec<OffPeakTurnRequest>>,
        outcomes: StdMutex<VecDeque<OffPeakTurnOutcome>>,
        gate: Option<Arc<Semaphore>>,
        started: Arc<Semaphore>,
    }

    impl FakeRunner {
        fn new(gate: Option<Arc<Semaphore>>) -> Arc<Self> {
            Arc::new(Self {
                requests: StdMutex::new(Vec::new()),
                outcomes: StdMutex::new(VecDeque::new()),
                gate,
                started: Arc::new(Semaphore::new(0)),
            })
        }

        fn push_outcome(&self, outcome: OffPeakTurnOutcome) {
            self.outcomes.lock().unwrap().push_back(outcome);
        }

        fn requests(&self) -> Vec<OffPeakTurnRequest> {
            self.requests.lock().unwrap().clone()
        }

        async fn wait_started(&self) {
            let permit = self
                .started
                .acquire()
                .await
                .expect("started semaphore closed");
            permit.forget();
        }
    }

    impl OffPeakTurnRunner for FakeRunner {
        fn run_turn<'a>(
            &'a self,
            request: OffPeakTurnRequest,
        ) -> Pin<Box<dyn Future<Output = OffPeakTurnOutcome> + Send + 'a>> {
            Box::pin(async move {
                let outcome = self
                    .outcomes
                    .lock()
                    .unwrap()
                    .pop_front()
                    .unwrap_or(OffPeakTurnOutcome::Succeeded);
                self.requests.lock().unwrap().push(request);
                self.started.add_permits(1);
                if let Some(gate) = &self.gate {
                    let permit = gate.acquire().await.expect("gate semaphore closed");
                    permit.forget();
                }
                outcome
            })
        }
    }

    type MappingCall = (String, Option<String>, String);

    struct Harness {
        controller: Arc<OffPeakController>,
        store: Arc<FakeStore>,
        runner: Arc<FakeRunner>,
        events: Arc<StdMutex<Vec<Json>>>,
        register_calls: Arc<StdMutex<Vec<MappingCall>>>,
        rollback_calls: Arc<StdMutex<Vec<MappingCall>>>,
        install_hooks_calls: Arc<AtomicUsize>,
        register_error: Arc<StdMutex<Option<String>>>,
    }

    impl Harness {
        fn new(gate: Option<Arc<Semaphore>>, renewal_grace_ms: u64) -> Self {
            let store = FakeStore::new();
            let runner = FakeRunner::new(gate);
            let events = Arc::new(StdMutex::new(Vec::new()));
            let register_calls = Arc::new(StdMutex::new(Vec::new()));
            let rollback_calls = Arc::new(StdMutex::new(Vec::new()));
            let install_hooks_calls = Arc::new(AtomicUsize::new(0));
            let register_error: Arc<StdMutex<Option<String>>> = Arc::new(StdMutex::new(None));
            let clock_now: TestAtomicI64 = TestAtomicI64::new(1_000);
            let clock_value = Arc::new(clock_now);
            let events_sink = Arc::clone(&events);
            let emit: OffPeakEventSink = Arc::new(move |payload: Json| {
                events_sink.lock().unwrap().push(payload);
            });
            let registered = Arc::clone(&register_calls);
            let registration_error = Arc::clone(&register_error);
            let register_workspace: OffPeakRegisterWorkspace = Arc::new(
                move |path: &str, identity: Option<&str>, session_id: &str| {
                    if let Some(message) = registration_error.lock().unwrap().clone() {
                        return Err(message);
                    }
                    registered.lock().unwrap().push((
                        path.to_string(),
                        identity.map(str::to_string),
                        session_id.to_string(),
                    ));
                    Ok(OffPeakWorkspaceMapping {
                        inserted_workspace_target: true,
                        inserted_session_mapping: true,
                    })
                },
            );
            let rolled_back = Arc::clone(&rollback_calls);
            let rollback_workspace: OffPeakRollbackWorkspace = Arc::new(
                move |path: &str,
                      identity: Option<&str>,
                      session_id: &str,
                      _mapping: &OffPeakWorkspaceMapping| {
                    rolled_back.lock().unwrap().push((
                        path.to_string(),
                        identity.map(str::to_string),
                        session_id.to_string(),
                    ));
                },
            );
            let hook_calls = Arc::clone(&install_hooks_calls);
            let install_hooks: OffPeakInstallHooks =
                Arc::new(move |_weak: Weak<OffPeakController>| {
                    hook_calls.fetch_add(1, Ordering::SeqCst);
                });
            let clock_source = Arc::clone(&clock_value);
            let clock: OffPeakClock = Arc::new(move || clock_source.load(Ordering::SeqCst));
            let store_dyn: Arc<dyn OffPeakExecutionStore> = store.clone();
            let runner_dyn: Arc<dyn OffPeakTurnRunner> = runner.clone();
            let controller = Arc::new(
                OffPeakController::new(OffPeakControllerDeps {
                    store: store_dyn,
                    runner: runner_dyn,
                    emit,
                    register_workspace,
                    rollback_workspace,
                    install_hooks,
                    clock,
                })
                .with_timing(
                    Duration::from_millis(5),
                    Duration::from_millis(renewal_grace_ms),
                ),
            );
            Self {
                controller,
                store,
                runner,
                events,
                register_calls,
                rollback_calls,
                install_hooks_calls,
                register_error,
            }
        }

        fn target(&self) -> WorkspaceTarget {
            WorkspaceTarget {
                workspace_path: "/ws/proj".to_string(),
                workspace_identity: Some("ident-1".to_string()),
                workspace_key: "ident-1".to_string(),
            }
        }

        fn claim_body(&self) -> Json {
            json!({
                "workspacePath": "/ws/proj",
                "workspaceIdentity": "ident-1",
                "sessionId": "sess-1",
                "conversationId": "conv-1",
                "prompt": "summarize the repository",
                "permissionMode": "build",
                "modelSelection": {
                    "providerId": "provider-a",
                    "modelId": "model-b",
                },
            })
        }

        fn queue_claim(&self, task_id: &str, ticket_id: Option<&str>) {
            self.store.push_claim(task_id, ticket_id, self.claim_body());
        }

        fn events(&self) -> Vec<Json> {
            self.events.lock().unwrap().clone()
        }

        async fn wait_settled(&self, count: usize) -> Vec<String> {
            for _ in 0..500 {
                let settled = self.store.settled();
                if settled.len() >= count {
                    return settled;
                }
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
            panic!(
                "timed out waiting for {count} settled tasks; got {:?}",
                self.store.settled()
            );
        }

        async fn wait_until<F: Fn() -> bool>(&self, condition: F, label: &str) {
            for _ in 0..500 {
                if condition() {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
            panic!("timed out waiting for {label}");
        }

        async fn wait_inactive(&self) {
            self.wait_until(
                || self.controller.active_count() == 0,
                "controller to become inactive",
            )
            .await;
        }
    }

    fn control_with(base: &Json, mutate: impl FnOnce(&mut Json)) -> Json {
        let mut value = base.clone();
        mutate(&mut value);
        value
    }

    #[tokio::test]
    async fn claim_runs_turn_and_emits_strict_success_lifecycle() {
        let harness = Harness::new(None, 40);
        harness.runner.push_outcome(OffPeakTurnOutcome::Succeeded);
        harness.queue_claim("task-1", Some("ticket-1"));

        assert_eq!(harness.controller.tick_and_spawn(1_000), 1);
        assert_eq!(harness.controller.active_count(), 1);
        harness.runner.wait_started().await;

        assert_eq!(
            harness.register_calls.lock().unwrap().clone(),
            vec![(
                "/ws/proj".to_string(),
                Some("ident-1".to_string()),
                "sess-1".to_string()
            )]
        );
        let requests = harness.runner.requests();
        assert_eq!(requests.len(), 1);
        let request = &requests[0];
        assert_eq!(request.off_peak_task_id, "task-1");
        assert_eq!(request.session_id, "sess-1");
        assert_eq!(request.workspace_key, "ident-1");
        assert_eq!(request.workspace_path, "/ws/proj");
        assert_eq!(request.workspace_identity.as_deref(), Some("ident-1"));
        assert_eq!(request.prompt, "summarize the repository");
        assert_eq!(request.permission_mode, "build");
        assert_eq!(
            request.model,
            Some(("provider-a".to_string(), "model-b".to_string()))
        );
        assert!(request.execution_id.starts_with("offpeak_"));
        let execution_id = request.execution_id.clone();

        assert_eq!(harness.wait_settled(1).await, vec!["task-1".to_string()]);
        harness.wait_inactive().await;

        let expected = vec![
            lifecycle_payload(
                "sess-1",
                &execution_id,
                "task-1",
                json!({"type": "state_changed", "state": "running_idle"}),
            ),
            lifecycle_payload(
                "sess-1",
                &execution_id,
                "task-1",
                json!({"type": "state_changed", "state": "completed"}),
            ),
            lifecycle_payload(
                "sess-1",
                &execution_id,
                "task-1",
                json!({"type": "ticket_released", "ticketId": "ticket-1"}),
            ),
            lifecycle_payload(
                "sess-1",
                &execution_id,
                "task-1",
                json!({"type": "completed", "outcome": "succeeded"}),
            ),
        ];
        assert_eq!(harness.events(), expected);

        let task = harness.store.task("task-1").unwrap();
        assert_eq!(task.status, "completed");
        assert_eq!(task.conversation_id.as_deref(), Some("conv-1"));
        assert_eq!(task.session_id.as_deref(), Some("sess-1"));
        assert_eq!(task.ticket_id.as_deref(), Some("ticket-1"));
        let calls = harness.store.calls();
        assert!(calls.iter().any(|call| {
            call.starts_with(
                "mark_running:task-1:1000:Some(\"conv-1\"):Some(\"sess-1\"):Some(\"ticket-1\")",
            )
        }));
        assert!(calls
            .iter()
            .any(|call| call == "finish_task:task-1:succeeded:None:Some(\"ticket-1\"):1000"));
        assert!(calls.iter().any(|call| call == "settle:task-1"));
    }

    #[tokio::test]
    async fn claim_without_ticket_fails_task_without_starting_turn() {
        let harness = Harness::new(None, 40);
        harness.queue_claim("task-1", None);

        assert_eq!(harness.controller.tick_and_spawn(1_000), 0);
        assert_eq!(harness.wait_settled(1).await, vec!["task-1".to_string()]);
        assert!(harness.runner.requests().is_empty());
        assert!(harness.events().is_empty());
        assert!(harness.register_calls.lock().unwrap().is_empty());

        let task = harness.store.task("task-1").unwrap();
        assert_eq!(task.status, "failed");
        assert_eq!(
            task.failure_reason.as_deref(),
            Some("off-peak task has no active ticket")
        );
        let calls = harness.store.calls();
        assert!(calls
            .iter()
            .any(|call| call.starts_with("mark_running:task-1:")));
        assert!(calls.iter().any(|call| {
            call == "finish_task:task-1:failed:Some(\"off-peak task has no active ticket\"):None:1000"
        }));
    }

    #[tokio::test]
    async fn invalid_claim_model_selection_fails_task_with_claim_ticket() {
        let harness = Harness::new(None, 40);
        let mut claim = harness.claim_body();
        claim.as_object_mut().unwrap().remove("modelSelection");
        harness.store.push_claim("task-1", Some("ticket-1"), claim);

        assert_eq!(harness.controller.tick_and_spawn(1_000), 0);
        assert_eq!(harness.wait_settled(1).await, vec!["task-1".to_string()]);
        assert!(harness.events().is_empty());
        assert!(harness.runner.requests().is_empty());

        let task = harness.store.task("task-1").unwrap();
        assert_eq!(task.status, "failed");
        assert_eq!(
            task.failure_reason.as_deref(),
            Some("off-peak task model selection is missing or invalid")
        );
        assert!(harness.store.calls().iter().any(|call| {
            call == "finish_task:task-1:failed:Some(\"off-peak task model selection is missing or invalid\"):Some(\"ticket-1\"):1000"
        }));
    }

    #[tokio::test]
    async fn workspace_registration_conflict_fails_claimed_task() {
        let harness = Harness::new(None, 40);
        *harness.register_error.lock().unwrap() = Some("workspace conflict".to_string());
        harness.queue_claim("task-1", Some("ticket-1"));

        assert_eq!(harness.controller.tick_and_spawn(1_000), 0);
        assert_eq!(harness.wait_settled(1).await, vec!["task-1".to_string()]);
        assert!(harness.rollback_calls.lock().unwrap().is_empty());
        assert!(harness.events().is_empty());

        let task = harness.store.task("task-1").unwrap();
        assert_eq!(task.status, "failed");
        assert_eq!(task.failure_reason.as_deref(), Some("workspace conflict"));
    }

    #[tokio::test]
    async fn claim_whose_task_is_no_longer_queued_rolls_back_mapping() {
        let harness = Harness::new(None, 40);
        harness.queue_claim("task-ghost", Some("ticket-1"));
        harness
            .store
            .inner
            .lock()
            .unwrap()
            .tasks
            .remove("task-ghost");

        assert_eq!(harness.controller.tick_and_spawn(1_000), 0);
        assert_eq!(
            harness.rollback_calls.lock().unwrap().clone(),
            vec![(
                "/ws/proj".to_string(),
                Some("ident-1".to_string()),
                "sess-1".to_string()
            )]
        );
        assert!(harness.events().is_empty());
        assert!(harness.runner.requests().is_empty());
        assert!(harness.store.settled().is_empty());
    }

    #[tokio::test]
    async fn ticket_expiry_waits_for_replace_ticket_and_resumes_running_idle() {
        let gate = Arc::new(Semaphore::new(0));
        let harness = Harness::new(Some(Arc::clone(&gate)), 500);
        harness.runner.push_outcome(OffPeakTurnOutcome::Succeeded);
        harness.queue_claim("task-1", Some("ticket-1"));

        assert_eq!(harness.controller.tick_and_spawn(1_000), 1);
        harness.runner.wait_started().await;
        let execution_id = harness.runner.requests()[0].execution_id.clone();

        harness
            .controller
            .on_service_execution_event("task-1", "ticket_expired");
        let after_expiry = vec![
            lifecycle_payload(
                "sess-1",
                &execution_id,
                "task-1",
                json!({"type": "state_changed", "state": "running_idle"}),
            ),
            lifecycle_payload(
                "sess-1",
                &execution_id,
                "task-1",
                json!({"type": "state_changed", "state": "waiting_ticket"}),
            ),
            lifecycle_payload(
                "sess-1",
                &execution_id,
                "task-1",
                json!({
                    "type": "ticket_needed",
                    "renewalId": 1,
                    "expiredTicketId": "ticket-1",
                }),
            ),
        ];
        assert_eq!(harness.events(), after_expiry);
        assert_eq!(harness.controller.active_count(), 1);

        let target = harness.target();
        let control = json!({
            "sessionId": "sess-1",
            "executionId": execution_id,
            "action": "replace_ticket",
            "renewalId": 1,
            "ticketId": "ticket-2",
            "requestAuth": {},
        });
        assert!(harness
            .controller
            .handle_control(&target, &control)
            .await
            .unwrap());
        assert_eq!(
            harness.store.task("task-1").unwrap().ticket_id.as_deref(),
            Some("ticket-2")
        );
        let events = harness.events();
        assert_eq!(events.len(), 4);
        assert_eq!(
            events[3],
            lifecycle_payload(
                "sess-1",
                &execution_id,
                "task-1",
                json!({"type": "state_changed", "state": "running_idle"}),
            )
        );
        assert_eq!(
            harness
                .store
                .calls()
                .iter()
                .filter(|call| call.starts_with("update_ticket:"))
                .count(),
            1
        );

        // Idempotent retry of the accepted renewal: no second DB write or event.
        assert!(harness
            .controller
            .handle_control(&target, &control)
            .await
            .unwrap());
        assert_eq!(
            harness
                .store
                .calls()
                .iter()
                .filter(|call| call.starts_with("update_ticket:"))
                .count(),
            1
        );
        assert_eq!(harness.events().len(), 4);

        let mut wrong_target = target.clone();
        wrong_target.workspace_path = "/ws/other".to_string();
        assert!(!harness
            .controller
            .handle_control(&wrong_target, &control)
            .await
            .unwrap());

        gate.add_permits(1);
        assert_eq!(harness.wait_settled(1).await, vec!["task-1".to_string()]);
        harness.wait_inactive().await;
        let events = harness.events();
        assert_eq!(events.len(), 7);
        assert_eq!(
            events[4],
            lifecycle_payload(
                "sess-1",
                &execution_id,
                "task-1",
                json!({"type": "state_changed", "state": "completed"}),
            )
        );
        assert_eq!(
            events[5],
            lifecycle_payload(
                "sess-1",
                &execution_id,
                "task-1",
                json!({"type": "ticket_released", "ticketId": "ticket-2"}),
            )
        );
        assert_eq!(
            events[6],
            lifecycle_payload(
                "sess-1",
                &execution_id,
                "task-1",
                json!({"type": "completed", "outcome": "succeeded"}),
            )
        );
        assert!(harness
            .store
            .calls()
            .iter()
            .any(|call| call == "finish_task:task-1:succeeded:None:Some(\"ticket-2\"):1000"));
    }

    #[tokio::test]
    async fn replace_ticket_requires_matching_pending_renewal() {
        let gate = Arc::new(Semaphore::new(0));
        let harness = Harness::new(Some(Arc::clone(&gate)), 500);
        harness
            .runner
            .push_outcome(OffPeakTurnOutcome::Cancelled("stopped by user".to_string()));
        harness.queue_claim("task-1", Some("ticket-1"));

        assert_eq!(harness.controller.tick_and_spawn(1_000), 1);
        harness.runner.wait_started().await;
        let execution_id = harness.runner.requests()[0].execution_id.clone();
        harness
            .controller
            .on_service_execution_event("task-1", "ticket_expired");

        let target = harness.target();
        let wrong_renewal = json!({
            "sessionId": "sess-1",
            "executionId": execution_id,
            "action": "replace_ticket",
            "renewalId": 2,
            "ticketId": "ticket-2",
            "requestAuth": {},
        });
        assert!(!harness
            .controller
            .handle_control(&target, &wrong_renewal)
            .await
            .unwrap());
        assert_eq!(
            harness.store.task("task-1").unwrap().ticket_id.as_deref(),
            Some("ticket-1")
        );
        assert_eq!(harness.events().len(), 3);

        let valid = json!({
            "sessionId": "sess-1",
            "executionId": execution_id,
            "action": "replace_ticket",
            "renewalId": 1,
            "ticketId": "ticket-2",
            "requestAuth": {},
        });
        assert!(harness
            .controller
            .handle_control(&target, &valid)
            .await
            .unwrap());
        assert_eq!(
            harness.store.task("task-1").unwrap().ticket_id.as_deref(),
            Some("ticket-2")
        );

        gate.add_permits(1);
        harness.wait_settled(1).await;
        harness.wait_inactive().await;
        let events = harness.events();
        assert_eq!(events.len(), 7);
        assert_eq!(
            events[4],
            lifecycle_payload(
                "sess-1",
                &execution_id,
                "task-1",
                json!({"type": "state_changed", "state": "cancelled"}),
            )
        );
        assert_eq!(
            events[5],
            lifecycle_payload(
                "sess-1",
                &execution_id,
                "task-1",
                json!({"type": "ticket_released", "ticketId": "ticket-2"}),
            )
        );
        assert_eq!(
            events[6],
            lifecycle_payload(
                "sess-1",
                &execution_id,
                "task-1",
                json!({"type": "completed", "outcome": "stopped"}),
            )
        );
        assert_eq!(harness.store.task("task-1").unwrap().status, "cancelled");
    }

    #[tokio::test]
    async fn renewal_timeout_fails_task_with_marker_and_ignores_late_turn() {
        let gate = Arc::new(Semaphore::new(0));
        let harness = Harness::new(Some(Arc::clone(&gate)), 30);
        harness.runner.push_outcome(OffPeakTurnOutcome::Succeeded);
        harness.queue_claim("task-1", Some("ticket-1"));

        assert_eq!(harness.controller.tick_and_spawn(1_000), 1);
        harness.runner.wait_started().await;
        let execution_id = harness.runner.requests()[0].execution_id.clone();
        harness
            .controller
            .on_service_execution_event("task-1", "ticket_expired");

        assert_eq!(harness.wait_settled(1).await, vec!["task-1".to_string()]);
        let task = harness.store.task("task-1").unwrap();
        assert_eq!(task.status, "failed");
        assert_eq!(
            task.failure_reason.as_deref(),
            Some(OFF_PEAK_TICKET_EXPIRED_MARKER)
        );
        let events_before_release = harness.events();
        assert_eq!(events_before_release.len(), 6);
        assert_eq!(
            events_before_release[3],
            lifecycle_payload(
                "sess-1",
                &execution_id,
                "task-1",
                json!({"type": "state_changed", "state": "completed"}),
            )
        );
        assert_eq!(
            events_before_release[4],
            lifecycle_payload(
                "sess-1",
                &execution_id,
                "task-1",
                json!({"type": "ticket_released", "ticketId": "ticket-1"}),
            )
        );
        assert_eq!(
            events_before_release[5],
            lifecycle_payload(
                "sess-1",
                &execution_id,
                "task-1",
                json!({"type": "completed", "outcome": "failed"}),
            )
        );

        gate.add_permits(1);
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert_eq!(harness.events(), events_before_release);
        let calls = harness.store.calls();
        assert_eq!(
            calls
                .iter()
                .filter(|call| call.starts_with("finish_task:"))
                .count(),
            1
        );
        assert_eq!(
            calls
                .iter()
                .filter(|call| call.starts_with("settle:"))
                .count(),
            1
        );
        assert_eq!(harness.controller.active_count(), 0);
    }

    #[tokio::test]
    async fn cancel_control_scopes_to_target_and_makes_late_turn_a_noop() {
        let gate = Arc::new(Semaphore::new(0));
        let harness = Harness::new(Some(Arc::clone(&gate)), 500);
        harness.runner.push_outcome(OffPeakTurnOutcome::Succeeded);
        harness.queue_claim("task-1", Some("ticket-1"));

        assert_eq!(harness.controller.tick_and_spawn(1_000), 1);
        harness.runner.wait_started().await;
        let execution_id = harness.runner.requests()[0].execution_id.clone();
        let target = harness.target();
        let cancel = json!({
            "sessionId": "sess-1",
            "executionId": execution_id,
            "action": "cancel",
        });

        let mut wrong_target = target.clone();
        wrong_target.workspace_key = "ident-other".to_string();
        assert!(!harness
            .controller
            .handle_control(&wrong_target, &cancel)
            .await
            .unwrap());
        let wrong_session = json!({
            "sessionId": "sess-other",
            "executionId": execution_id,
            "action": "cancel",
        });
        assert!(!harness
            .controller
            .handle_control(&target, &wrong_session)
            .await
            .unwrap());
        assert_eq!(harness.controller.active_count(), 1);

        assert!(harness
            .controller
            .handle_control(&target, &cancel)
            .await
            .unwrap());
        assert_eq!(harness.controller.active_count(), 0);
        assert_eq!(harness.store.settled(), vec!["task-1".to_string()]);
        let events = harness.events();
        assert_eq!(events.len(), 4);
        assert_eq!(
            events[1],
            lifecycle_payload(
                "sess-1",
                &execution_id,
                "task-1",
                json!({"type": "state_changed", "state": "cancelled"}),
            )
        );
        assert_eq!(
            events[2],
            lifecycle_payload(
                "sess-1",
                &execution_id,
                "task-1",
                json!({"type": "ticket_released", "ticketId": "ticket-1"}),
            )
        );
        assert_eq!(
            events[3],
            lifecycle_payload(
                "sess-1",
                &execution_id,
                "task-1",
                json!({"type": "completed", "outcome": "stopped"}),
            )
        );
        assert_eq!(harness.store.task("task-1").unwrap().status, "cancelled");

        assert!(!harness
            .controller
            .handle_control(&target, &cancel)
            .await
            .unwrap());
        gate.add_permits(1);
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert_eq!(harness.events(), events);
        assert_eq!(
            harness
                .store
                .calls()
                .iter()
                .filter(|call| call.starts_with("finish_task:"))
                .count(),
            1
        );
    }

    #[tokio::test]
    async fn service_cancelled_hook_finalizes_stopped_once() {
        let gate = Arc::new(Semaphore::new(0));
        let harness = Harness::new(Some(Arc::clone(&gate)), 500);
        harness.runner.push_outcome(OffPeakTurnOutcome::Succeeded);
        harness.queue_claim("task-1", Some("ticket-1"));

        assert_eq!(harness.controller.tick_and_spawn(1_000), 1);
        harness.runner.wait_started().await;
        let execution_id = harness.runner.requests()[0].execution_id.clone();
        harness.store.set_status("task-1", "cancelled", None);
        harness
            .controller
            .on_service_execution_event("task-1", "cancelled");
        assert_eq!(harness.controller.active_count(), 0);

        let events = harness.events();
        assert_eq!(events.len(), 4);
        assert_eq!(
            events[1],
            lifecycle_payload(
                "sess-1",
                &execution_id,
                "task-1",
                json!({"type": "state_changed", "state": "cancelled"}),
            )
        );
        assert_eq!(
            events[2],
            lifecycle_payload(
                "sess-1",
                &execution_id,
                "task-1",
                json!({"type": "ticket_released", "ticketId": "ticket-1"}),
            )
        );
        assert_eq!(
            events[3],
            lifecycle_payload(
                "sess-1",
                &execution_id,
                "task-1",
                json!({"type": "completed", "outcome": "stopped"}),
            )
        );
        assert_eq!(harness.store.task("task-1").unwrap().status, "cancelled");

        harness
            .controller
            .on_service_execution_event("task-1", "cancelled");
        assert_eq!(harness.events().len(), 4);
        gate.add_permits(1);
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert_eq!(harness.events().len(), 4);
    }

    #[tokio::test]
    async fn service_failed_hook_finalizes_failed_once() {
        let gate = Arc::new(Semaphore::new(0));
        let harness = Harness::new(Some(Arc::clone(&gate)), 500);
        harness.runner.push_outcome(OffPeakTurnOutcome::Succeeded);
        harness.queue_claim("task-1", Some("ticket-1"));

        assert_eq!(harness.controller.tick_and_spawn(1_000), 1);
        harness.runner.wait_started().await;
        let execution_id = harness.runner.requests()[0].execution_id.clone();
        harness
            .store
            .set_status("task-1", "failed", Some(OFF_PEAK_TICKET_EXPIRED_MARKER));
        harness
            .controller
            .on_service_execution_event("task-1", "failed");
        assert_eq!(harness.controller.active_count(), 0);

        let events = harness.events();
        assert_eq!(events.len(), 4);
        assert_eq!(
            events[1],
            lifecycle_payload(
                "sess-1",
                &execution_id,
                "task-1",
                json!({"type": "state_changed", "state": "completed"}),
            )
        );
        assert_eq!(
            events[2],
            lifecycle_payload(
                "sess-1",
                &execution_id,
                "task-1",
                json!({"type": "ticket_released", "ticketId": "ticket-1"}),
            )
        );
        assert_eq!(
            events[3],
            lifecycle_payload(
                "sess-1",
                &execution_id,
                "task-1",
                json!({"type": "completed", "outcome": "failed"}),
            )
        );
        gate.add_permits(1);
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert_eq!(harness.events().len(), 4);
        assert_eq!(harness.controller.active_count(), 0);
    }

    #[tokio::test]
    async fn unavailable_turn_requeues_task_without_terminal_events() {
        let harness = Harness::new(None, 40);
        harness.runner.push_outcome(OffPeakTurnOutcome::Unavailable(
            "runtime offline".to_string(),
        ));
        harness.queue_claim("task-1", Some("ticket-1"));

        assert_eq!(harness.controller.tick_and_spawn(1_000), 1);
        harness.runner.wait_started().await;
        harness
            .wait_until(
                || {
                    harness
                        .store
                        .task("task-1")
                        .is_some_and(|task| task.status == "queued")
                },
                "task requeued",
            )
            .await;
        harness.wait_inactive().await;

        let task = harness.store.task("task-1").unwrap();
        assert_eq!(task.status, "queued");
        assert_eq!(task.ticket_id.as_deref(), Some("ticket-1"));
        assert_eq!(harness.events().len(), 1);
        assert!(harness
            .store
            .calls()
            .iter()
            .any(|call| call == "requeue_running:task-1:1000"));
        assert!(!harness
            .store
            .calls()
            .iter()
            .any(|call| call.starts_with("finish_task:")));
        assert!(harness.store.settled().is_empty());
    }

    #[tokio::test]
    async fn stop_requeues_in_flight_turn_without_terminal_events() {
        let gate = Arc::new(Semaphore::new(0));
        let harness = Harness::new(Some(Arc::clone(&gate)), 500);
        harness.runner.push_outcome(OffPeakTurnOutcome::Succeeded);
        harness.queue_claim("task-1", Some("ticket-1"));

        assert_eq!(harness.controller.tick_and_spawn(1_000), 1);
        harness.runner.wait_started().await;
        assert_eq!(harness.controller.active_count(), 1);

        harness.controller.stop();
        assert_eq!(harness.controller.tick_and_spawn(1_100), 0);
        gate.add_permits(1);
        harness
            .wait_until(
                || {
                    harness
                        .store
                        .task("task-1")
                        .is_some_and(|task| task.status == "queued")
                },
                "task requeued after stop",
            )
            .await;
        harness.wait_inactive().await;

        assert_eq!(harness.events().len(), 1);
        assert!(harness
            .store
            .calls()
            .iter()
            .any(|call| call == "requeue_running:task-1:1000"));
        assert!(!harness
            .store
            .calls()
            .iter()
            .any(|call| call.starts_with("finish_task:")));
    }

    #[tokio::test]
    async fn finish_task_store_failure_skips_terminal_events_and_settle() {
        let gate = Arc::new(Semaphore::new(0));
        let harness = Harness::new(Some(Arc::clone(&gate)), 500);
        harness.runner.push_outcome(OffPeakTurnOutcome::Succeeded);
        harness.queue_claim("task-1", Some("ticket-1"));

        assert_eq!(harness.controller.tick_and_spawn(1_000), 1);
        harness.runner.wait_started().await;
        harness.store.set_fail_finish_task(true);
        gate.add_permits(1);
        harness.wait_inactive().await;

        assert_eq!(harness.events().len(), 1);
        assert!(harness.store.settled().is_empty());
        assert_eq!(harness.store.task("task-1").unwrap().status, "running");
    }

    #[tokio::test]
    async fn replace_ticket_store_failure_surfaces_internal_error() {
        let gate = Arc::new(Semaphore::new(0));
        let harness = Harness::new(Some(Arc::clone(&gate)), 500);
        harness.queue_claim("task-1", Some("ticket-1"));

        assert_eq!(harness.controller.tick_and_spawn(1_000), 1);
        harness.runner.wait_started().await;
        let execution_id = harness.runner.requests()[0].execution_id.clone();
        harness
            .controller
            .on_service_execution_event("task-1", "ticket_expired");
        harness.store.set_fail_update_ticket(true);

        let control = json!({
            "sessionId": "sess-1",
            "executionId": execution_id,
            "action": "replace_ticket",
            "renewalId": 1,
            "ticketId": "ticket-2",
            "requestAuth": {},
        });
        let error = harness
            .controller
            .handle_control(&harness.target(), &control)
            .await
            .unwrap_err();
        assert!(
            matches!(
                &error,
                OffPeakControlError::Internal(message) if message.contains("update ticket failed")
            ),
            "unexpected error: {error:?}"
        );
        assert_eq!(
            harness.store.task("task-1").unwrap().ticket_id.as_deref(),
            Some("ticket-1")
        );
        assert_eq!(harness.events().len(), 3);
        gate.add_permits(1);
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    #[tokio::test]
    async fn control_validation_rejects_malformed_payloads() {
        let harness = Harness::new(None, 40);
        let target = harness.target();
        let base = json!({
            "sessionId": "sess-1",
            "executionId": "offpeak_missing",
            "action": "replace_ticket",
            "renewalId": 1,
            "ticketId": "ticket-2",
            "requestAuth": {},
        });
        let invalid_cases: Vec<(&str, Json)> = vec![
            ("non-object", json!("nope")),
            (
                "missing requestAuth",
                control_with(&base, |value| {
                    value.as_object_mut().unwrap().remove("requestAuth");
                }),
            ),
            (
                "null requestAuth",
                control_with(&base, |value| value["requestAuth"] = Json::Null),
            ),
            (
                "unknown top-level key",
                control_with(&base, |value| value["extra"] = json!(true)),
            ),
            (
                "null apiKey",
                control_with(&base, |value| {
                    value["requestAuth"] = json!({"apiKey": null});
                }),
            ),
            (
                "empty apiKey",
                control_with(&base, |value| {
                    value["requestAuth"] = json!({"apiKey": ""});
                }),
            ),
            (
                "blank apiKeyId",
                control_with(&base, |value| {
                    value["requestAuth"] = json!({"apiKeyId": "   "});
                }),
            ),
            (
                "bad accountScope",
                control_with(&base, |value| {
                    value["requestAuth"] = json!({
                        "accountScope": "ABCDEF0123456789ABCDEF0123456789ABCDEF0123456789ABCDEF0123456789"
                    });
                }),
            ),
            (
                "short accountScope",
                control_with(&base, |value| {
                    value["requestAuth"] = json!({"accountScope": "abcd"});
                }),
            ),
            (
                "unknown requestAuth key",
                control_with(&base, |value| {
                    value["requestAuth"] = json!({"bogus": "x"});
                }),
            ),
            (
                "empty header value",
                control_with(&base, |value| {
                    value["requestAuth"] = json!({"headers": {"x-test": ""}});
                }),
            ),
            (
                "zero renewalId",
                control_with(&base, |value| value["renewalId"] = json!(0)),
            ),
            (
                "fractional renewalId",
                control_with(&base, |value| value["renewalId"] = json!(1.5)),
            ),
            (
                "empty ticketId",
                control_with(&base, |value| value["ticketId"] = json!("")),
            ),
            (
                "unknown action",
                control_with(&base, |value| value["action"] = json!("pause")),
            ),
            (
                "cancel with extra field",
                json!({
                    "sessionId": "sess-1",
                    "executionId": "offpeak_missing",
                    "action": "cancel",
                    "renewalId": 1,
                }),
            ),
        ];
        for (label, control) in invalid_cases {
            let error = harness
                .controller
                .handle_control(&target, &control)
                .await
                .expect_err(label);
            assert!(
                matches!(error, OffPeakControlError::Invalid(_)),
                "{label}: unexpected error {error:?}"
            );
        }
        assert!(harness.events().is_empty());
        assert!(harness.store.calls().is_empty());

        assert!(!harness
            .controller
            .handle_control(&target, &base)
            .await
            .unwrap());
        let cancel_missing = json!({
            "sessionId": "sess-1",
            "executionId": "offpeak_missing",
            "action": "cancel",
        });
        assert!(!harness
            .controller
            .handle_control(&target, &cancel_missing)
            .await
            .unwrap());
        assert!(harness.store.calls().is_empty());
    }

    #[tokio::test]
    async fn claim_without_identity_or_session_generates_routing_ids() {
        let harness = Harness::new(None, 40);
        harness.runner.push_outcome(OffPeakTurnOutcome::Succeeded);
        harness.store.push_claim(
            "task-1",
            Some("ticket-1"),
            json!({
                "workspacePath": "/ws/plain",
                "prompt": "do a thing",
                "modelSelection": {"provider": "provider-a", "model": "model-b"},
            }),
        );

        assert_eq!(harness.controller.tick_and_spawn(1_000), 1);
        harness.runner.wait_started().await;
        let request = harness.runner.requests()[0].clone();
        assert!(request.session_id.starts_with("sess_"));
        assert_eq!(request.session_id.len(), "sess_".len() + 32);
        assert_eq!(request.workspace_key, "/ws/plain");
        assert_eq!(request.workspace_identity, None);
        assert_eq!(request.permission_mode, "build");
        assert_eq!(
            request.model,
            Some(("provider-a".to_string(), "model-b".to_string()))
        );
        assert_eq!(
            harness.register_calls.lock().unwrap().clone(),
            vec![("/ws/plain".to_string(), None, request.session_id.clone())]
        );

        assert_eq!(harness.wait_settled(1).await, vec!["task-1".to_string()]);
        let events = harness.events();
        assert_eq!(events.len(), 4);
        assert_eq!(
            events[0].get("sessionId").and_then(Json::as_str),
            Some(request.session_id.as_str())
        );
    }

    #[tokio::test]
    async fn failed_turn_emits_failed_outcome_with_reason() {
        let harness = Harness::new(None, 40);
        harness
            .runner
            .push_outcome(OffPeakTurnOutcome::Failed("model exploded".to_string()));
        harness.queue_claim("task-1", Some("ticket-1"));

        assert_eq!(harness.controller.tick_and_spawn(1_000), 1);
        harness.runner.wait_started().await;
        assert_eq!(harness.wait_settled(1).await, vec!["task-1".to_string()]);
        harness.wait_inactive().await;

        let task = harness.store.task("task-1").unwrap();
        assert_eq!(task.status, "failed");
        assert_eq!(task.failure_reason.as_deref(), Some("model exploded"));
        let events = harness.events();
        assert_eq!(events.len(), 4);
        assert_eq!(
            events[1].get("type").and_then(Json::as_str),
            Some("state_changed")
        );
        assert_eq!(
            events[1].get("state").and_then(Json::as_str),
            Some("completed")
        );
        let execution_id = harness.runner.requests()[0].execution_id.clone();
        assert_eq!(
            events[3],
            lifecycle_payload(
                "sess-1",
                &execution_id,
                "task-1",
                json!({"type": "completed", "outcome": "failed"}),
            )
        );
    }

    #[tokio::test]
    async fn ensure_started_installs_hooks_once_and_stop_aborts_loop() {
        let harness = Harness::new(None, 40);
        harness.controller.ensure_started();
        harness.controller.ensure_started();
        assert_eq!(harness.install_hooks_calls.load(Ordering::SeqCst), 1);
        harness
            .wait_until(
                || {
                    harness
                        .store
                        .calls()
                        .iter()
                        .any(|call| call == "recover:1000")
                },
                "startup recovery",
            )
            .await;
        harness.controller.stop();
        assert_eq!(harness.controller.active_count(), 0);
    }
}
