//! `off-peak-task` service channel (mirrors upstream `offPeakTaskService.ts`).

pub mod client;
pub mod repo;
pub mod types;

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::Value as Json;
use tokio::sync::Notify;
use tokio::task::JoinHandle;
use uuid::Uuid;
use witcode_rpc::{
    BoxFuture, CancellationToken, ChannelServer, Error, EventListener, ServerChannel, Subscription,
    Value,
};
use witcode_shared::channels::service_channels::OFF_PEAK_TASK;
use witcode_storage::paths::WitcodePaths;

use crate::error::{ServiceError, ServiceResult};
use crate::model_selection::ModelSelection;
use crate::util::{lock, now_ms, StaticFuture};
use crate::wire::{
    args_from_value, event_not_found, json_to_value, method_not_found, object_arg, required_arg,
    required_string_arg, value_to_json,
};

pub use crate::off_peak::client::{
    invalid_response_error, is_off_peak_server_error, off_peak_error_biz_code,
    off_peak_error_http_status, HttpOffPeakServerClient, HttpOffPeakServerClientOptions,
    OffPeakCredentials, OffPeakServerClient, OFF_PEAK_INVALID_RESPONSE_NAME,
    OFF_PEAK_REQUEST_TIMEOUT_MS, OFF_PEAK_SERVER_ERROR_NAME,
};
pub use crate::off_peak::repo::{
    is_off_peak_bound_session_conflict, CreateTaskOptions, MarkTerminalOptions, OffPeakTaskRepo,
    SchedulingSnapshotPatch,
};
pub use crate::off_peak::types::{
    resolve_workspace_key, OffPeakBatchStatusResult, OffPeakCodingPlanSupport, OffPeakCreateParams,
    OffPeakModelSelectionIssue, OffPeakProjectExecutionSnapshot, OffPeakTakeNumberAvailability,
    OffPeakTakeTicketResult, OffPeakTask, OffPeakTaskCreateFailure, OffPeakTaskCreateResult,
    OffPeakTaskCreateSuccess, OffPeakTaskStatus, OffPeakTicketState, OffPeakTicketStatusEntry,
    OffPeakUpdateParams, OFF_PEAK_CLAIM_STALE_MS, OFF_PEAK_PROVIDER_ID_BIGMODEL,
    OFF_PEAK_PROVIDER_ID_ZAI, OFF_PEAK_SYNC_FAILURE_BASE_MS, OFF_PEAK_SYNC_MAX_INTERVAL_MS,
    OFF_PEAK_SYNC_MIN_INTERVAL_MS, OFF_PEAK_TICKET_EXPIRED_MARKER, VALID_CREATE_PERMISSION_MODES,
};

pub type OffPeakCodingPlanSupportResolver =
    Arc<dyn Fn() -> StaticFuture<ServiceResult<OffPeakCodingPlanSupport>> + Send + Sync>;
pub type OffPeakTelemetryProviderNameResolver =
    Arc<dyn Fn() -> StaticFuture<ServiceResult<String>> + Send + Sync>;
pub type OffPeakModelSelectionResolver = Arc<
    dyn Fn(OffPeakModelSelectionQuery) -> StaticFuture<ServiceResult<Option<ModelSelection>>>
        + Send
        + Sync,
>;
pub type OffPeakPrepareProjectExecution = Arc<
    dyn Fn(String) -> StaticFuture<ServiceResult<OffPeakProjectExecutionSnapshot>> + Send + Sync,
>;
pub type OffPeakStopRunningTaskHook =
    Arc<dyn Fn(OffPeakStopRunningTaskParams) -> StaticFuture<ServiceResult<()>> + Send + Sync>;
pub type OffPeakTasksChangedHook = Arc<dyn Fn() + Send + Sync>;
pub type OffPeakSchedulerWakeHook = Arc<dyn Fn() + Send + Sync>;
pub type OffPeakNowFn = Arc<dyn Fn() -> i64 + Send + Sync>;
/// Observer invoked by the task service when an externally tracked execution
/// needs attention (`"cancelled"`, `"failed"`, `"ticket_expired"`).
pub type OffPeakExecutionHook = Arc<dyn Fn(&str, &str) + Send + Sync>;
/// Wake hook installed after construction by the executor controller.
pub type OffPeakExecutorWakeHook = Arc<dyn Fn() + Send + Sync>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OffPeakModelSelectionQuery {
    pub model_id: String,
    pub reasoning_level: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OffPeakStopRunningTaskParams {
    pub conversation_id: String,
    pub workspace_path: String,
    pub workspace_identity: Option<String>,
}

pub struct OffPeakTaskServiceOptions {
    pub db_path: PathBuf,
    pub client: Arc<dyn OffPeakServerClient>,
    pub prepare_project_execution: Option<OffPeakPrepareProjectExecution>,
    pub resolve_coding_plan_support: OffPeakCodingPlanSupportResolver,
    pub resolve_telemetry_provider_name: OffPeakTelemetryProviderNameResolver,
    pub resolve_model_selection: OffPeakModelSelectionResolver,
    pub stop_running_task: Option<OffPeakStopRunningTaskHook>,
    pub on_tasks_changed: Option<OffPeakTasksChangedHook>,
    pub request_scheduler_wake: Option<OffPeakSchedulerWakeHook>,
    pub now: Option<OffPeakNowFn>,
}

impl OffPeakTaskServiceOptions {
    pub fn new(db_path: impl Into<PathBuf>, client: Arc<dyn OffPeakServerClient>) -> Self {
        Self {
            db_path: db_path.into(),
            client,
            prepare_project_execution: None,
            resolve_coding_plan_support: Arc::new(|| {
                Box::pin(async {
                    Ok(OffPeakCodingPlanSupport::unsupported(
                        "connection_unselected",
                    ))
                })
            }),
            resolve_telemetry_provider_name: Arc::new(|| Box::pin(async { Ok(String::new()) })),
            resolve_model_selection: Arc::new(|_| Box::pin(async { Ok(None) })),
            stop_running_task: None,
            on_tasks_changed: None,
            request_scheduler_wake: None,
            now: None,
        }
    }

    pub fn for_paths(paths: &WitcodePaths, client: Arc<dyn OffPeakServerClient>) -> Self {
        Self::new(paths.tasks_index_db_path(), client)
    }

    pub fn with_prepare_project_execution(
        mut self,
        resolver: OffPeakPrepareProjectExecution,
    ) -> Self {
        self.prepare_project_execution = Some(resolver);
        self
    }

    pub fn with_resolve_coding_plan_support(
        mut self,
        resolver: OffPeakCodingPlanSupportResolver,
    ) -> Self {
        self.resolve_coding_plan_support = resolver;
        self
    }

    pub fn with_resolve_telemetry_provider_name(
        mut self,
        resolver: OffPeakTelemetryProviderNameResolver,
    ) -> Self {
        self.resolve_telemetry_provider_name = resolver;
        self
    }

    pub fn with_resolve_model_selection(mut self, resolver: OffPeakModelSelectionResolver) -> Self {
        self.resolve_model_selection = resolver;
        self
    }

    pub fn with_stop_running_task(mut self, hook: OffPeakStopRunningTaskHook) -> Self {
        self.stop_running_task = Some(hook);
        self
    }

    pub fn with_on_tasks_changed(mut self, hook: OffPeakTasksChangedHook) -> Self {
        self.on_tasks_changed = Some(hook);
        self
    }

    pub fn with_request_scheduler_wake(mut self, hook: OffPeakSchedulerWakeHook) -> Self {
        self.request_scheduler_wake = Some(hook);
        self
    }

    pub fn with_now(mut self, now: OffPeakNowFn) -> Self {
        self.now = Some(now);
        self
    }
}

struct Inner {
    repo: OffPeakTaskRepo,
    client: Arc<dyn OffPeakServerClient>,
    prepare_project_execution: Option<OffPeakPrepareProjectExecution>,
    resolve_coding_plan_support: OffPeakCodingPlanSupportResolver,
    resolve_telemetry_provider_name: OffPeakTelemetryProviderNameResolver,
    resolve_model_selection: OffPeakModelSelectionResolver,
    stop_running_task: Option<OffPeakStopRunningTaskHook>,
    on_tasks_changed: Option<OffPeakTasksChangedHook>,
    request_scheduler_wake: Option<OffPeakSchedulerWakeHook>,
    executor_wake: Mutex<Option<OffPeakExecutorWakeHook>>,
    execution_hook: Mutex<Option<OffPeakExecutionHook>>,
    now: OffPeakNowFn,
    released_ticket_outbox: Mutex<HashSet<String>>,
    sync_enabled: AtomicBool,
    sync_running: AtomicBool,
    consecutive_sync_failures: AtomicU32,
    next_sync_delay_ms: AtomicI64,
    sync_wake: Notify,
    sync_task: Mutex<Option<JoinHandle<()>>>,
}

impl Inner {
    fn now(&self) -> i64 {
        (self.now)()
    }

    fn emit_changed(&self) {
        if let Some(hook) = &self.on_tasks_changed {
            hook();
        }
    }

    fn request_scheduler_wake(&self) {
        if let Some(hook) = &self.request_scheduler_wake {
            hook();
        }
        if let Some(hook) = lock(&self.executor_wake).as_ref() {
            hook();
        }
    }

    fn notify_execution(&self, task_id: &str, event: &str) {
        if let Some(hook) = lock(&self.execution_hook).as_ref() {
            hook(task_id, event);
        }
    }

    async fn resolve_provider_name(&self) -> String {
        (self.resolve_telemetry_provider_name)()
            .await
            .unwrap_or_default()
    }

    async fn resolve_selection(
        &self,
        selection: &ModelSelection,
    ) -> ServiceResult<Option<ModelSelection>> {
        (self.resolve_model_selection)(OffPeakModelSelectionQuery {
            model_id: selection.model_id.clone(),
            reasoning_level: selection.reasoning_level().map(str::to_owned),
        })
        .await
    }

    async fn validate_dispatch_model_selection(
        &self,
        selection: &ModelSelection,
    ) -> ServiceResult<bool> {
        let resolved = self.resolve_selection(selection).await?;
        Ok(resolved.is_some_and(|resolved| {
            resolved.provider_id == selection.provider_id && resolved.model_id == selection.model_id
        }))
    }

    fn client_validation_failure(provider_name: String) -> OffPeakTaskCreateResult {
        OffPeakTaskCreateResult::failure(
            "client_validation",
            "client_validation",
            "",
            provider_name,
        )
    }

    fn session_bound_failure(provider_name: String) -> OffPeakTaskCreateResult {
        OffPeakTaskCreateResult::failure(
            "client_validation",
            "client_validation",
            "session_bound",
            provider_name,
        )
    }

    fn classify_ticket_failure(
        error: &ServiceError,
        provider_name: String,
    ) -> OffPeakTaskCreateResult {
        let mut category = "unknown";
        let mut error_code = String::new();
        if is_off_peak_server_error(error) {
            if let Some(biz_code) = off_peak_error_biz_code(error) {
                error_code = biz_code.to_string();
                if biz_code == 3101 {
                    category = "eligibility_3101";
                } else if biz_code == 3103 {
                    category = "quota_3103";
                }
            }
        } else if error.name == OFF_PEAK_INVALID_RESPONSE_NAME {
            category = "invalid_response";
        } else {
            category = "network";
        }
        OffPeakTaskCreateResult::failure("ticket_request", category, error_code, provider_name)
    }

    pub async fn get_coding_plan_support(&self) -> ServiceResult<OffPeakCodingPlanSupport> {
        (self.resolve_coding_plan_support)().await
    }

    pub async fn get_take_number_availability(
        &self,
    ) -> ServiceResult<OffPeakTakeNumberAvailability> {
        self.client.get_take_number_availability().await
    }

    pub async fn create_task(
        &self,
        params: OffPeakCreateParams,
    ) -> ServiceResult<OffPeakTaskCreateResult> {
        let provider_name = self.resolve_provider_name().await;
        self.create_task_with_provider_name(params, provider_name)
            .await
    }

    pub async fn create_task_from_json(
        &self,
        value: &Json,
    ) -> ServiceResult<OffPeakTaskCreateResult> {
        let provider_name = self.resolve_provider_name().await;
        let params = match OffPeakCreateParams::from_json(value) {
            Ok(params) => params,
            Err(_) => return Ok(Self::client_validation_failure(provider_name)),
        };
        self.create_task_with_provider_name(params, provider_name)
            .await
    }

    async fn create_task_with_provider_name(
        &self,
        params: OffPeakCreateParams,
        provider_name: String,
    ) -> ServiceResult<OffPeakTaskCreateResult> {
        if !params.is_valid_for_create() {
            return Ok(Self::client_validation_failure(provider_name));
        }
        let resolved_selection = match self.resolve_selection(&params.model_selection).await? {
            Some(selection) => selection,
            None => return Ok(Self::client_validation_failure(provider_name)),
        };
        let mut normalized = params.clone();
        normalized.model_selection = resolved_selection;
        // Truthiness mirrors JS: an empty string is falsy, any non-empty value is truthy.
        if let Some(project_id) = params
            .project_id
            .as_deref()
            .filter(|value| !value.is_empty())
        {
            let execution = match &self.prepare_project_execution {
                Some(prepare) if params.bound_session_id.is_none() => {
                    match prepare(project_id.to_owned()).await {
                        Ok(execution) => execution,
                        Err(_) => return Ok(Self::client_validation_failure(provider_name)),
                    }
                }
                _ => return Ok(Self::client_validation_failure(provider_name)),
            };
            normalized.project_id = execution.project_id;
            normalized.host_id = Some(execution.host_id);
            normalized.workspace_path = execution.workspace_path;
            if execution.workspace_identity.is_some() {
                normalized.workspace_identity = execution.workspace_identity;
            }
            normalized.additional_directories = Some(execution.additional_directories);
        }
        if let Some(bound_session_id) = params
            .bound_session_id
            .as_deref()
            .filter(|value| !value.is_empty())
        {
            let workspace_key =
                resolve_workspace_key(&params.workspace_path, params.workspace_identity.as_deref());
            if self
                .repo
                .has_active_bound_task(&workspace_key, bound_session_id)?
            {
                return Ok(Self::session_bound_failure(provider_name));
            }
        }
        let off_peak_task_id = format!("offpeak-{}", Uuid::new_v4());
        let ticket = match self.client.take_ticket(off_peak_task_id.clone()).await {
            Ok(ticket) => ticket,
            Err(error) => return Ok(Self::classify_ticket_failure(&error, provider_name)),
        };
        let now = self.now();
        let created = match self.repo.create(
            &normalized,
            &CreateTaskOptions {
                off_peak_task_id: Some(off_peak_task_id.clone()),
                server_ticket_id: Some(ticket.ticket_id.clone()),
                registered_at: Some(ticket.registered_at),
                queue_position: ticket.position,
                schedulable: ticket.state == OffPeakTicketState::Ready,
                now: Some(now),
            },
        ) {
            Ok(task) => task,
            Err(error) => {
                if is_off_peak_bound_session_conflict(&error) {
                    return Ok(Self::session_bound_failure(provider_name));
                }
                return Ok(OffPeakTaskCreateResult::failure(
                    "local_persist",
                    "local_persist",
                    "",
                    provider_name,
                ));
            }
        };
        if let Some(next_poll_after_ms) = ticket.next_poll_after_ms {
            if let Err(error) = self.repo.update_scheduling_snapshot(
                &created.off_peak_task_id,
                &SchedulingSnapshotPatch {
                    next_poll_at: Some(Some(self.now() + next_poll_after_ms)),
                    ..SchedulingSnapshotPatch::default()
                },
                self.now(),
            ) {
                tracing::warn!(%error, "off-peak next poll snapshot update failed");
                return Ok(OffPeakTaskCreateResult::failure(
                    "local_persist",
                    "local_persist",
                    "",
                    provider_name,
                ));
            }
        }
        self.emit_changed();
        self.ensure_sync_scheduled(0);
        if ticket.state == OffPeakTicketState::Ready {
            self.request_scheduler_wake();
        }
        Ok(OffPeakTaskCreateResult::Success(Box::new(
            OffPeakTaskCreateSuccess {
                ok: true,
                task: created,
                ticket_initial_state: ticket.state,
                queue_position: ticket.position,
                provider_name,
            },
        )))
    }

    pub async fn cancel_task(
        self: &Arc<Self>,
        off_peak_task_id: &str,
    ) -> ServiceResult<Option<OffPeakTask>> {
        let Some(existing) = self.repo.get(off_peak_task_id)? else {
            return Ok(None);
        };
        if existing.status.is_terminal() {
            return Ok(Some(existing));
        }
        let cancelled = self.repo.mark_terminal(
            off_peak_task_id,
            &MarkTerminalOptions {
                status: OffPeakTaskStatus::Cancelled,
                ended_at: self.now(),
                failure_reason: None,
                files_changed: None,
                dispatch_error: None,
                expected: None,
            },
        )?;
        let Some(cancelled) = cancelled else {
            return self.repo.get(off_peak_task_id);
        };
        self.notify_execution(off_peak_task_id, "cancelled");
        if existing.status == OffPeakTaskStatus::Running {
            if let (Some(conversation_id), Some(stop)) =
                (&existing.conversation_id, &self.stop_running_task)
            {
                if let Err(error) = stop(OffPeakStopRunningTaskParams {
                    conversation_id: conversation_id.clone(),
                    workspace_path: existing.workspace_path.clone(),
                    workspace_identity: existing.workspace_identity.clone(),
                })
                .await
                {
                    tracing::warn!(%error, task_id = off_peak_task_id, "off-peak cancel stop loop failed");
                }
            }
        }
        self.emit_changed();
        let inner = Arc::clone(self);
        let settle_task = cancelled.clone();
        tokio::spawn(async move {
            if let Err(error) = inner.settle_one(settle_task).await {
                tracing::warn!(%error, "off-peak cancel settle failed");
            }
        });
        Ok(Some(cancelled))
    }

    pub async fn pause_task(&self, off_peak_task_id: &str) -> ServiceResult<Option<OffPeakTask>> {
        let paused = self.repo.set_paused(off_peak_task_id, true, self.now())?;
        if paused.is_some() {
            self.emit_changed();
        }
        Ok(paused)
    }

    pub async fn continue_task(
        self: &Arc<Self>,
        off_peak_task_id: &str,
    ) -> ServiceResult<Option<OffPeakTask>> {
        let Some(resumed) = self.repo.set_paused(off_peak_task_id, false, self.now())? else {
            return Ok(None);
        };
        let mut ticket_alive = false;
        if let Some(server_ticket_id) = resumed.server_ticket_id.clone() {
            match self
                .client
                .batch_status(vec![server_ticket_id.clone()])
                .await
            {
                Ok(status) => {
                    if let Some(entry) = status
                        .tickets
                        .iter()
                        .find(|entry| entry.ticket_id == server_ticket_id)
                    {
                        ticket_alive = entry.state != OffPeakTicketState::Expired
                            && entry.state != OffPeakTicketState::NotFound;
                        if ticket_alive {
                            self.repo.update_scheduling_snapshot(
                                off_peak_task_id,
                                &SchedulingSnapshotPatch {
                                    schedulable: Some(entry.state == OffPeakTicketState::Ready),
                                    queue_position: Some(entry.position),
                                    ..SchedulingSnapshotPatch::default()
                                },
                                self.now(),
                            )?;
                        }
                    }
                }
                Err(error) => {
                    tracing::warn!(%error, task_id = off_peak_task_id, "off-peak continue status check failed");
                    ticket_alive = true;
                }
            }
        }
        if !ticket_alive {
            self.retake_ticket(off_peak_task_id).await;
        }
        self.emit_changed();
        self.ensure_sync_scheduled(0);
        self.repo.get(off_peak_task_id)
    }

    async fn retake_ticket(&self, off_peak_task_id: &str) {
        let ticket = match self.client.take_ticket(off_peak_task_id.to_owned()).await {
            Ok(ticket) => ticket,
            Err(error) => {
                tracing::warn!(%error, task_id = off_peak_task_id, "off-peak re-take ticket failed");
                return;
            }
        };
        let task = match self.repo.get(off_peak_task_id) {
            Ok(Some(task)) => task,
            Ok(None) => {
                self.release_execution_ticket(&ticket.ticket_id).await;
                return;
            }
            Err(error) => {
                tracing::warn!(%error, task_id = off_peak_task_id, "off-peak re-take ticket read failed");
                return;
            }
        };
        if task.status.is_terminal() {
            self.release_execution_ticket(&ticket.ticket_id).await;
            return;
        }
        let now = self.now();
        let next_poll_at = ticket.next_poll_after_ms.map(|ms| Some(now + ms));
        if let Err(error) = self.repo.update_scheduling_snapshot(
            off_peak_task_id,
            &SchedulingSnapshotPatch {
                server_ticket_id: Some(ticket.ticket_id.clone()),
                registered_at: Some(ticket.registered_at),
                schedulable: Some(ticket.state == OffPeakTicketState::Ready),
                queue_position: Some(ticket.position),
                next_poll_at,
            },
            now,
        ) {
            tracing::warn!(%error, task_id = off_peak_task_id, "off-peak re-take ticket snapshot failed");
            return;
        }
        if ticket.state == OffPeakTicketState::Ready {
            self.request_scheduler_wake();
        }
    }

    async fn release_execution_ticket(&self, ticket_id: &str) {
        lock(&self.released_ticket_outbox).insert(ticket_id.to_owned());
        match self.client.settle(ticket_id.to_owned()).await {
            Ok(()) => {
                lock(&self.released_ticket_outbox).remove(ticket_id);
            }
            Err(error) => {
                let acknowledged = is_off_peak_server_error(&error)
                    && off_peak_error_http_status(&error).is_some_and(|status| status < 500);
                if acknowledged {
                    lock(&self.released_ticket_outbox).remove(ticket_id);
                } else {
                    tracing::warn!(%error, ticket_id, "off-peak execution ticket release failed");
                }
            }
        }
    }

    pub async fn delete_task(self: &Arc<Self>, off_peak_task_id: &str) -> ServiceResult<()> {
        let Some(existing) = self.repo.get(off_peak_task_id)? else {
            return Ok(());
        };
        if !existing.status.is_terminal() {
            self.cancel_task(off_peak_task_id).await?;
        }
        self.repo.delete(off_peak_task_id)?;
        self.emit_changed();
        Ok(())
    }

    pub fn delete_history(&self, off_peak_task_id: &str) -> ServiceResult<Option<OffPeakTask>> {
        let updated = self
            .repo
            .mark_history_deleted(off_peak_task_id, self.now())?;
        if updated.is_some() {
            self.emit_changed();
        }
        Ok(updated)
    }

    pub async fn update_task(
        &self,
        off_peak_task_id: &str,
        params: &OffPeakUpdateParams,
    ) -> ServiceResult<Option<OffPeakTask>> {
        let Some(existing) = self.repo.get(off_peak_task_id)? else {
            return Ok(None);
        };
        if existing.status != OffPeakTaskStatus::Queued
            && existing.status != OffPeakTaskStatus::Paused
        {
            return Ok(None);
        }
        if params.model_selection_invalid {
            return Ok(None);
        }
        if matches!(params.model_selection, Some(None)) {
            return Ok(None);
        }
        let candidate = match &params.model_selection {
            Some(Some(selection)) => selection.clone(),
            Some(None) => return Ok(None),
            None => match &existing.model_selection {
                Some(selection) => selection.clone(),
                None => return Ok(None),
            },
        };
        let Some(selection) = self.resolve_selection(&candidate).await? else {
            return Ok(None);
        };
        let updated = self.repo.update_editable_fields(
            off_peak_task_id,
            params.title.as_deref(),
            params.prompt.as_deref(),
            params.permission_mode.as_deref(),
            &selection,
            self.now(),
        )?;
        if updated.is_some() {
            self.emit_changed();
        }
        Ok(updated)
    }

    async fn project_model_selection_issues(
        &self,
        tasks: Vec<OffPeakTask>,
    ) -> ServiceResult<Vec<OffPeakTask>> {
        let mut repaired = Vec::with_capacity(tasks.len());
        for mut task in tasks {
            if let Some(selection) = task.model_selection.clone() {
                let usable = task.status.is_terminal()
                    || self.validate_dispatch_model_selection(&selection).await?;
                if !usable {
                    task.schedulable = false;
                    task.model_selection_issue = Some(OffPeakModelSelectionIssue {
                        code: "repair-required".to_owned(),
                        legacy_model_id: Some(selection.model_id.clone()),
                        legacy_reasoning_level: selection.reasoning_level().map(str::to_owned),
                    });
                }
                repaired.push(task);
            } else {
                task.schedulable = false;
                repaired.push(task);
            }
        }
        Ok(repaired)
    }

    pub async fn list(&self) -> ServiceResult<Vec<OffPeakTask>> {
        let tasks = self.repo.list()?;
        self.project_model_selection_issues(tasks).await
    }

    pub async fn get(&self, off_peak_task_id: &str) -> ServiceResult<Option<OffPeakTask>> {
        let Some(task) = self.repo.get(off_peak_task_id)? else {
            return Ok(None);
        };
        let mut repaired = self.project_model_selection_issues(vec![task]).await?;
        Ok(repaired.pop())
    }

    pub async fn handle_ticket_expired_during_run(
        &self,
        off_peak_task_id: &str,
        snapshot: Option<OffPeakTask>,
    ) -> ServiceResult<()> {
        let task = match snapshot {
            Some(task) => task,
            None => match self.repo.get(off_peak_task_id)? {
                Some(task) => task,
                None => return Ok(()),
            },
        };
        if task.status != OffPeakTaskStatus::Running && task.status != OffPeakTaskStatus::Queued {
            return Ok(());
        }
        let failed = self.repo.mark_terminal(
            off_peak_task_id,
            &MarkTerminalOptions {
                status: OffPeakTaskStatus::Failed,
                ended_at: self.now(),
                failure_reason: Some(OFF_PEAK_TICKET_EXPIRED_MARKER.to_owned()),
                files_changed: None,
                dispatch_error: None,
                expected: Some((task.status, task.server_ticket_id.clone())),
            },
        )?;
        let Some(failed) = failed else {
            return Ok(());
        };
        if task.status == OffPeakTaskStatus::Running {
            self.notify_execution(off_peak_task_id, "failed");
            if let (Some(conversation_id), Some(stop)) =
                (&task.conversation_id, &self.stop_running_task)
            {
                if let Err(error) = stop(OffPeakStopRunningTaskParams {
                    conversation_id: conversation_id.clone(),
                    workspace_path: task.workspace_path.clone(),
                    workspace_identity: task.workspace_identity.clone(),
                })
                .await
                {
                    tracing::warn!(%error, task_id = off_peak_task_id, "off-peak expired execution stop failed");
                }
            }
        }
        self.emit_changed();
        self.settle_one(failed).await
    }

    async fn settle_one(&self, task: OffPeakTask) -> ServiceResult<()> {
        let Some(ticket_id) = task.server_ticket_id.clone() else {
            self.repo.mark_settled(&task.off_peak_task_id, self.now())?;
            return Ok(());
        };
        match self.client.settle(ticket_id.clone()).await {
            Ok(()) => {
                self.repo.mark_settled(&task.off_peak_task_id, self.now())?;
            }
            Err(error) => {
                if is_off_peak_server_error(&error)
                    && off_peak_error_http_status(&error).is_some_and(|status| status < 500)
                {
                    self.repo.mark_settled(&task.off_peak_task_id, self.now())?;
                } else {
                    tracing::warn!(%error, ticket_id, "off-peak settle failed");
                }
            }
        }
        Ok(())
    }

    async fn flush_settle_outbox(&self) -> ServiceResult<()> {
        let unsettled = self.repo.list_unsettled_terminal()?;
        for task in unsettled {
            self.settle_one(task).await?;
        }
        Ok(())
    }

    async fn apply_ticket_status(
        &self,
        task: &OffPeakTask,
        state: OffPeakTicketState,
        position: Option<i64>,
    ) -> ServiceResult<bool> {
        let now = self.now();
        match state {
            OffPeakTicketState::Ready => {
                let became = !task.schedulable && task.status == OffPeakTaskStatus::Queued;
                self.repo.update_scheduling_snapshot(
                    &task.off_peak_task_id,
                    &SchedulingSnapshotPatch {
                        schedulable: Some(true),
                        queue_position: Some(position),
                        next_poll_at: Some(Some(now + OFF_PEAK_SYNC_MIN_INTERVAL_MS)),
                        ..SchedulingSnapshotPatch::default()
                    },
                    now,
                )?;
                Ok(became)
            }
            OffPeakTicketState::Queued => {
                self.repo.update_scheduling_snapshot(
                    &task.off_peak_task_id,
                    &SchedulingSnapshotPatch {
                        schedulable: Some(false),
                        queue_position: Some(position),
                        ..SchedulingSnapshotPatch::default()
                    },
                    now,
                )?;
                Ok(false)
            }
            OffPeakTicketState::Active => {
                self.repo.update_scheduling_snapshot(
                    &task.off_peak_task_id,
                    &SchedulingSnapshotPatch {
                        queue_position: Some(None),
                        ..SchedulingSnapshotPatch::default()
                    },
                    now,
                )?;
                Ok(false)
            }
            OffPeakTicketState::Expired => {
                if task.status == OffPeakTaskStatus::Queued {
                    self.handle_ticket_expired_during_run(
                        &task.off_peak_task_id,
                        Some(task.clone()),
                    )
                    .await?;
                } else if task.status == OffPeakTaskStatus::Running {
                    // Running executions are settled by the resident executor:
                    // it emits `ticket_needed`, waits for a bounded renewal or
                    // fails the task with the expiry marker. Polling alone must
                    // not interrupt an in-flight response without notice.
                    self.notify_execution(&task.off_peak_task_id, "ticket_expired");
                }
                Ok(false)
            }
            OffPeakTicketState::Settled | OffPeakTicketState::NotFound => Ok(false),
        }
    }

    fn ensure_sync_scheduled(&self, delay_ms: i64) {
        if !self.sync_enabled.load(Ordering::SeqCst) {
            return;
        }
        self.next_sync_delay_ms
            .store(delay_ms.max(0), Ordering::SeqCst);
        self.sync_wake.notify_one();
    }

    pub async fn run_sync_cycle(&self) {
        if self.sync_running.swap(true, Ordering::SeqCst) {
            return;
        }
        let mut next_delay = OFF_PEAK_SYNC_MAX_INTERVAL_MS;
        let cycle: ServiceResult<()> = async {
            self.flush_settle_outbox().await?;
            let released: Vec<String> =
                lock(&self.released_ticket_outbox).iter().cloned().collect();
            for ticket_id in released {
                self.release_execution_ticket(&ticket_id).await;
            }
            let non_terminal = self
                .project_model_selection_issues(self.repo.list_non_terminal()?)
                .await?;
            let with_tickets: Vec<OffPeakTask> = non_terminal
                .iter()
                .filter(|task| task.server_ticket_id.is_some())
                .cloned()
                .collect();
            for task in &non_terminal {
                if task.server_ticket_id.is_none() && task.status == OffPeakTaskStatus::Queued {
                    self.handle_ticket_expired_during_run(
                        &task.off_peak_task_id,
                        Some(task.clone()),
                    )
                    .await?;
                }
            }
            if with_tickets.is_empty() && non_terminal.is_empty() {
                self.consecutive_sync_failures.store(0, Ordering::SeqCst);
                return Ok(());
            }
            if !with_tickets.is_empty() {
                let ticket_ids: Vec<String> = with_tickets
                    .iter()
                    .filter_map(|task| task.server_ticket_id.clone())
                    .collect();
                let status = self.client.batch_status(ticket_ids).await?;
                let mut any_became_schedulable = false;
                for task in &with_tickets {
                    let Some(server_ticket_id) = task.server_ticket_id.as_deref() else {
                        continue;
                    };
                    let Some(entry) = status
                        .tickets
                        .iter()
                        .find(|entry| entry.ticket_id == server_ticket_id)
                    else {
                        continue;
                    };
                    if self
                        .apply_ticket_status(task, entry.state, entry.position)
                        .await?
                    {
                        any_became_schedulable = true;
                    }
                }
                if any_became_schedulable {
                    self.request_scheduler_wake();
                }
                next_delay = status
                    .next_poll_after_ms
                    .unwrap_or(OFF_PEAK_SYNC_MIN_INTERVAL_MS);
                self.emit_changed();
            } else {
                next_delay = OFF_PEAK_SYNC_MIN_INTERVAL_MS;
            }
            self.consecutive_sync_failures.store(0, Ordering::SeqCst);
            Ok(())
        }
        .await;
        if let Err(error) = cycle {
            let failures = self
                .consecutive_sync_failures
                .fetch_add(1, Ordering::SeqCst)
                + 1;
            let exponent = failures.saturating_sub(1).min(20);
            next_delay = OFF_PEAK_SYNC_FAILURE_BASE_MS
                .saturating_mul(1_i64 << exponent)
                .min(OFF_PEAK_SYNC_MAX_INTERVAL_MS);
            tracing::warn!(%error, failures, "off-peak sync cycle failed");
        }
        let clamped =
            next_delay.clamp(OFF_PEAK_SYNC_MIN_INTERVAL_MS, OFF_PEAK_SYNC_MAX_INTERVAL_MS);
        self.next_sync_delay_ms.store(clamped, Ordering::SeqCst);
        self.sync_running.store(false, Ordering::SeqCst);
    }
}

async fn sync_loop(inner: Arc<Inner>) {
    loop {
        if !inner.sync_enabled.load(Ordering::SeqCst) {
            break;
        }
        let delay = inner.next_sync_delay_ms.load(Ordering::SeqCst).max(0) as u64;
        tokio::select! {
            _ = tokio::time::sleep(Duration::from_millis(delay)) => {}
            _ = inner.sync_wake.notified() => {}
        }
        if !inner.sync_enabled.load(Ordering::SeqCst) {
            break;
        }
        inner.run_sync_cycle().await;
    }
}

/// `off-peak-task` service implementation.
pub struct OffPeakTaskService {
    inner: Arc<Inner>,
}

impl OffPeakTaskService {
    pub fn new(options: OffPeakTaskServiceOptions) -> Self {
        Self::with_options(options)
    }

    pub fn with_options(options: OffPeakTaskServiceOptions) -> Self {
        let inner = Arc::new(Inner {
            repo: OffPeakTaskRepo::new(options.db_path),
            client: options.client,
            prepare_project_execution: options.prepare_project_execution,
            resolve_coding_plan_support: options.resolve_coding_plan_support,
            resolve_telemetry_provider_name: options.resolve_telemetry_provider_name,
            resolve_model_selection: options.resolve_model_selection,
            stop_running_task: options.stop_running_task,
            on_tasks_changed: options.on_tasks_changed,
            request_scheduler_wake: options.request_scheduler_wake,
            executor_wake: Mutex::new(None),
            execution_hook: Mutex::new(None),
            now: options.now.unwrap_or_else(|| Arc::new(now_ms)),
            released_ticket_outbox: Mutex::new(HashSet::new()),
            sync_enabled: AtomicBool::new(false),
            sync_running: AtomicBool::new(false),
            consecutive_sync_failures: AtomicU32::new(0),
            next_sync_delay_ms: AtomicI64::new(0),
            sync_wake: Notify::new(),
            sync_task: Mutex::new(None),
        });
        Self { inner }
    }

    pub fn repo(&self) -> &OffPeakTaskRepo {
        &self.inner.repo
    }

    pub fn start_sync(&self) {
        if self.inner.sync_enabled.swap(true, Ordering::SeqCst) {
            return;
        }
        let inner = Arc::clone(&self.inner);
        self.inner.next_sync_delay_ms.store(0, Ordering::SeqCst);
        let handle = tokio::spawn(sync_loop(inner));
        *lock(&self.inner.sync_task) = Some(handle);
    }

    pub fn stop_sync(&self) {
        self.inner.sync_enabled.store(false, Ordering::SeqCst);
        self.inner.sync_wake.notify_waiters();
        if let Some(handle) = lock(&self.inner.sync_task).take() {
            handle.abort();
        }
    }

    pub fn dispose_all(&self) {
        self.stop_sync();
    }

    pub async fn run_sync_cycle(&self) {
        self.inner.run_sync_cycle().await;
    }

    pub async fn get_coding_plan_support(&self) -> ServiceResult<OffPeakCodingPlanSupport> {
        self.inner.get_coding_plan_support().await
    }

    pub async fn get_take_number_availability(
        &self,
    ) -> ServiceResult<OffPeakTakeNumberAvailability> {
        self.inner.get_take_number_availability().await
    }

    pub async fn create_task(
        &self,
        params: OffPeakCreateParams,
    ) -> ServiceResult<OffPeakTaskCreateResult> {
        self.inner.create_task(params).await
    }

    pub async fn create_task_from_json(
        &self,
        value: &Json,
    ) -> ServiceResult<OffPeakTaskCreateResult> {
        self.inner.create_task_from_json(value).await
    }

    pub async fn cancel_task(&self, off_peak_task_id: &str) -> ServiceResult<Option<OffPeakTask>> {
        self.inner.cancel_task(off_peak_task_id).await
    }

    pub async fn pause_task(&self, off_peak_task_id: &str) -> ServiceResult<Option<OffPeakTask>> {
        self.inner.pause_task(off_peak_task_id).await
    }

    pub async fn continue_task(
        &self,
        off_peak_task_id: &str,
    ) -> ServiceResult<Option<OffPeakTask>> {
        self.inner.continue_task(off_peak_task_id).await
    }

    pub async fn delete_task(&self, off_peak_task_id: &str) -> ServiceResult<()> {
        self.inner.delete_task(off_peak_task_id).await
    }

    pub async fn delete_history(
        &self,
        off_peak_task_id: &str,
    ) -> ServiceResult<Option<OffPeakTask>> {
        self.inner.delete_history(off_peak_task_id)
    }

    pub async fn update_task(
        &self,
        off_peak_task_id: &str,
        params: OffPeakUpdateParams,
    ) -> ServiceResult<Option<OffPeakTask>> {
        self.inner.update_task(off_peak_task_id, &params).await
    }

    pub async fn list(&self) -> ServiceResult<Vec<OffPeakTask>> {
        self.inner.list().await
    }

    pub async fn get(&self, off_peak_task_id: &str) -> ServiceResult<Option<OffPeakTask>> {
        self.inner.get(off_peak_task_id).await
    }

    pub async fn handle_ticket_expired_during_run(
        &self,
        off_peak_task_id: &str,
        snapshot: Option<OffPeakTask>,
    ) -> ServiceResult<()> {
        self.inner
            .handle_ticket_expired_during_run(off_peak_task_id, snapshot)
            .await
    }

    // ── Executor-facing API ─────────────────────────────────────────────────
    // The resident off-peak execution controller lives in the agent service
    // (next to the automation scheduler). These thin, JSON-typed entry points
    // keep the off-peak domain types private to this crate while exposing the
    // real ticket/task state machine to the controller.

    /// Installs a wake hook invoked whenever a ticket becomes schedulable or a
    /// task is created/continued; the executor loop uses it to tick promptly.
    pub fn set_executor_wake_hook(&self, hook: Option<OffPeakExecutorWakeHook>) {
        *lock(&self.inner.executor_wake) = hook;
    }

    /// Installs the observer notified with `(taskId, event)` when an
    /// execution must react to an external change:
    /// - `"cancelled"`: task was cancelled through the off-peak task channel;
    /// - `"failed"`: task was failed externally (for example ticket expiry);
    /// - `"ticket_expired"`: the poller observed the active ticket expired
    ///   while the task is running (the executor drives `ticket_needed`).
    pub fn set_execution_hook(&self, hook: Option<OffPeakExecutionHook>) {
        *lock(&self.inner.execution_hook) = hook;
    }

    /// Startup recovery: resets interrupted running tasks and stale claims back
    /// to queued so the executor can claim them again.
    pub fn recover_interrupted_for_executor(&self, now: i64) -> ServiceResult<u64> {
        self.inner.repo.recover_interrupted(now)
    }

    /// Atomically claims due queued/schedulable tasks for execution and returns
    /// their serialized (`OffPeakTask`) snapshots.
    pub fn claim_due_for_executor(&self, now: i64) -> ServiceResult<Vec<Json>> {
        let tasks = self.inner.repo.claim_due(now)?;
        tasks.iter().map(task_value).collect()
    }

    /// Transitions a claimed task to `running`, recording session/conversation
    /// identifiers and optionally the active ticket.
    pub fn mark_running_for_executor(
        &self,
        off_peak_task_id: &str,
        now: i64,
        conversation_id: Option<&str>,
        session_id: Option<&str>,
        server_ticket_id: Option<&str>,
    ) -> ServiceResult<Option<Json>> {
        let task = self.inner.repo.mark_running(
            off_peak_task_id,
            now,
            conversation_id,
            session_id,
            server_ticket_id,
        )?;
        match task {
            Some(task) => {
                self.inner.emit_changed();
                Ok(Some(task_value(&task)?))
            }
            None => Ok(None),
        }
    }

    /// Releases a claim without marking the task terminal (used when the turn
    /// could not start or the runtime is shutting down).
    pub fn release_claim_for_executor(
        &self,
        off_peak_task_id: &str,
        error: Option<&str>,
        now: i64,
    ) -> ServiceResult<()> {
        self.inner.repo.release_claim(off_peak_task_id, error, now)
    }

    /// Returns a running task to the queue (preserving its ticket) without
    /// consuming the task's terminal lifecycle (used on controller shutdown).
    pub fn requeue_running_for_executor(
        &self,
        off_peak_task_id: &str,
        now: i64,
    ) -> ServiceResult<Option<Json>> {
        let task = self
            .inner
            .repo
            .requeue_for_continuation(off_peak_task_id, now)?;
        match task {
            Some(task) => {
                self.inner.emit_changed();
                Ok(Some(task_value(&task)?))
            }
            None => Ok(None),
        }
    }

    /// Marks a running task terminal with the given executor outcome
    /// (`"succeeded"`, `"failed"` or `"stopped"`). The update is guarded by
    /// the running status and the expected active ticket so a late executor
    /// settlement can never overwrite an external cancellation/expiry. Returns
    /// the task snapshot (including an already-terminal row).
    pub fn finish_task_for_executor(
        &self,
        off_peak_task_id: &str,
        outcome: &str,
        error: Option<&str>,
        expected_ticket_id: Option<&str>,
        now: i64,
    ) -> ServiceResult<Option<Json>> {
        let status = match outcome {
            "succeeded" => OffPeakTaskStatus::Completed,
            "failed" => OffPeakTaskStatus::Failed,
            "stopped" | "cancelled" => OffPeakTaskStatus::Cancelled,
            other => {
                return Err(ServiceError::new(format!(
                    "invalid off-peak executor outcome: {other}"
                )))
            }
        };
        let failure_reason = if status == OffPeakTaskStatus::Failed {
            error
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_owned)
        } else {
            None
        };
        let finished = self.inner.repo.mark_terminal(
            off_peak_task_id,
            &MarkTerminalOptions {
                status,
                ended_at: now,
                failure_reason,
                files_changed: None,
                dispatch_error: None,
                expected: Some((
                    OffPeakTaskStatus::Running,
                    expected_ticket_id.map(str::to_owned),
                )),
            },
        )?;
        if let Some(task) = finished {
            self.inner.emit_changed();
            return Ok(Some(task_value(&task)?));
        }
        // The task may have been cancelled/failed externally while running;
        // return the current snapshot if it exists.
        match self.inner.repo.get(off_peak_task_id)? {
            Some(task) => Ok(Some(task_value(&task)?)),
            None => Ok(None),
        }
    }

    /// Replaces the active ticket id on a task after `replace_ticket`.
    pub fn update_ticket_for_executor(
        &self,
        off_peak_task_id: &str,
        ticket_id: &str,
        now: i64,
    ) -> ServiceResult<Option<Json>> {
        match self
            .inner
            .repo
            .update_running_ticket(off_peak_task_id, ticket_id, now)?
        {
            Some(task) => {
                self.inner.emit_changed();
                Ok(Some(task_value(&task)?))
            }
            None => Ok(None),
        }
    }

    /// Reads one task snapshot.
    pub fn get_task_for_executor(&self, off_peak_task_id: &str) -> ServiceResult<Option<Json>> {
        match self.inner.repo.get(off_peak_task_id)? {
            Some(task) => Ok(Some(task_value(&task)?)),
            None => Ok(None),
        }
    }

    /// Settles the server ticket for a terminal task (idempotent; keeps the
    /// task unsettled on retryable errors so the sync outbox can retry).
    pub async fn settle_terminal_task_for_executor(
        &self,
        off_peak_task_id: &str,
    ) -> ServiceResult<()> {
        let Some(task) = self.inner.repo.get(off_peak_task_id)? else {
            return Ok(());
        };
        if !task.status.is_terminal() || task.settled_at.is_some() {
            return Ok(());
        }
        self.inner.settle_one(task).await
    }
}

fn task_value(task: &OffPeakTask) -> ServiceResult<Json> {
    Ok(serde_json::to_value(task)?)
}

// ── Channel ───────────────────────────────────────────────────────────────────

pub struct OffPeakTaskChannel {
    service: Arc<OffPeakTaskService>,
}

impl OffPeakTaskChannel {
    pub fn new(service: Arc<OffPeakTaskService>) -> Self {
        Self { service }
    }

    pub fn channel_name() -> &'static str {
        OFF_PEAK_TASK
    }
}

fn task_json(task: Option<OffPeakTask>) -> Result<Value, Error> {
    match task {
        Some(task) => Ok(json_to_value(serde_json::to_value(task)?)),
        None => Ok(Value::Null),
    }
}

impl<C: Send + Sync + 'static> ServerChannel<C> for OffPeakTaskChannel {
    fn call<'a>(
        &'a self,
        _ctx: Arc<C>,
        command: &'a str,
        arg: Value,
        _cancellation_token: CancellationToken,
    ) -> BoxFuture<'a, Result<Value, Error>> {
        Box::pin(async move {
            let args = args_from_value(&arg);
            match command {
                "getCodingPlanSupport" => {
                    let support = self.service.get_coding_plan_support().await?;
                    Ok(json_to_value(serde_json::to_value(support)?))
                }
                "getTakeNumberAvailability" => {
                    let availability = self.service.get_take_number_availability().await?;
                    Ok(json_to_value(serde_json::to_value(availability)?))
                }
                "createTask" => {
                    let params = required_arg(&args, 0, "params")?;
                    let params_json = value_to_json(params);
                    let result = self.service.create_task_from_json(&params_json).await?;
                    Ok(json_to_value(serde_json::to_value(result)?))
                }
                "cancelTask" => {
                    let id = required_string_arg(&args, 0, "offPeakTaskId")?;
                    task_json(self.service.cancel_task(&id).await?)
                }
                "pauseTask" => {
                    let id = required_string_arg(&args, 0, "offPeakTaskId")?;
                    task_json(self.service.pause_task(&id).await?)
                }
                "continueTask" => {
                    let id = required_string_arg(&args, 0, "offPeakTaskId")?;
                    task_json(self.service.continue_task(&id).await?)
                }
                "deleteTask" => {
                    let id = required_string_arg(&args, 0, "offPeakTaskId")?;
                    self.service.delete_task(&id).await?;
                    Ok(Value::Undefined)
                }
                "deleteHistory" => {
                    let id = required_string_arg(&args, 0, "offPeakTaskId")?;
                    task_json(self.service.delete_history(&id).await?)
                }
                "updateTask" => {
                    let id = required_string_arg(&args, 0, "offPeakTaskId")?;
                    let params_value = required_arg(&args, 1, "params")?;
                    let params_json = object_arg(params_value, "params")?;
                    let params =
                        OffPeakUpdateParams::from_json(&params_json).map_err(Error::new)?;
                    task_json(self.service.update_task(&id, params).await?)
                }
                "list" => {
                    let tasks = self.service.list().await?;
                    Ok(json_to_value(serde_json::to_value(tasks)?))
                }
                "get" => {
                    let id = required_string_arg(&args, 0, "offPeakTaskId")?;
                    task_json(self.service.get(&id).await?)
                }
                other => Err(method_not_found(other)),
            }
        })
    }

    fn listen(
        &self,
        _ctx: Arc<C>,
        event: &str,
        _arg: Value,
        _listener: EventListener,
    ) -> Result<Subscription, Error> {
        Err(event_not_found(event))
    }
}

pub fn register_off_peak_task_channel<C: Send + Sync + 'static>(
    server: &ChannelServer<C>,
    service: Arc<OffPeakTaskService>,
) {
    server.register_channel(OFF_PEAK_TASK, Arc::new(OffPeakTaskChannel::new(service)));
}
