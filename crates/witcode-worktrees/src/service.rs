//! Managed worktree creation orchestration (`managed-worktrees` service).
//!
//! Mirrors `packages/services/src/managed-worktree-tasks/service.ts`: creation
//! records live only in Host memory and are the single source of truth for the
//! creation phase; progress is pushed through `onDidChangeCreations` and
//! completions through `onDidSettleCreation` (`docs/git/worktree.md` §3.3–§3.6,
//! §8). The inventory service is created from the same [`WorktreeCore`] so both
//! share creation records, removal records and the removal lease.

use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::sync::{Arc, Mutex};

use serde::Deserialize;
use serde_json::{json, Map as JsonMap, Value as Json};
use tokio::sync::watch;
use witcode_rpc::{ChannelServer, Error, EventListener, Subscription, Value};
use witcode_storage::paths::WitcodePaths;
use witcode_v4::command::{
    CommandAck, CommandAckStatus, CommandKey, CommandQueryResultValue, CommandResult,
};

use crate::events::WireEmitter;
use crate::git_backend::{GitCreateOptions, NativeGitWorktreeBackend, WorktreeGitBackend};
use crate::inventory::ManagedWorktreeInventoryService;
use crate::layout::{is_same_path, map_project_roots_into_worktree};
use crate::ports::{
    NativeWorktreeRuntimePort, UnsupportedWorktreeAgentPort, WorktreeAgentPort, WorktreeRuntimePort,
};
use crate::project_repo::{
    ReserveCreatedTaskInput, TaskReleaseOutcome, TasksIndexProjectRepository, WorktreeProject,
    WorktreeProjectRepository, WorktreeTaskRef,
};
use crate::removal_gate::WorktreeRemovalGate;
use crate::types::{
    creation_snapshot_value, worktree_error, CommandQueryTarget, CreateManagedWorktreeRequest,
    CreateManagedWorktreeResult, CreatedManagedWorktree, ManagedWorktreeActivity,
    ManagedWorktreeActivityKind, ManagedWorktreeCommand, ManagedWorktreeCreation,
    ManagedWorktreeCreationKind, ManagedWorktreeCreationPhase, ManagedWorktreeCreationSettlement,
    ManagedWorktreeError, ManagedWorktreeErrorCode, ManagedWorktreeRemoval,
    ManagedWorktreeStartRefs, ManagedWorktreeWorkspace, RemoveManagedWorktreeRequest,
    RemoveManagedWorktreeResult, StartManagedWorktreeCreationResult,
    COMMAND_QUERY_UNAVAILABLE_REASON, COMMAND_UNCONFIRMED_ERROR, GIT_BINARY_UNAVAILABLE_ERROR,
    MANAGED_WORKTREE_OUTPUT_LIMIT, SESSION_CLOSE_FAILED_ERROR, SESSION_ID_PREFIX,
    WORKTREE_IN_USE_ERROR,
};
use crate::wire::json_to_value;

/// Activity report callback (`reportActivity` port). Only invoked when the list changes.
pub type ActivityReporter = Arc<dyn Fn(&[ManagedWorktreeActivity]) + Send + Sync>;
/// Post-change hook (`afterChange` port), e.g. publishing a project change.
pub type AfterChangeHook = Arc<dyn Fn() + Send + Sync>;
/// Injectable clock for creation timestamps.
pub type NowFn = Arc<dyn Fn() -> i64 + Send + Sync>;

const REJECTED_ACTION_ERRORS: [&str; 3] = [
    COMMAND_UNCONFIRMED_ERROR,
    WORKTREE_IN_USE_ERROR,
    SESSION_CLOSE_FAILED_ERROR,
];

/// All injectable ports and options for the managed worktree services.
#[derive(Clone)]
pub struct ManagedWorktreeOptions {
    pub paths: WitcodePaths,
    pub git: Arc<dyn WorktreeGitBackend>,
    pub repository: Arc<dyn WorktreeProjectRepository>,
    pub agent: Arc<dyn WorktreeAgentPort>,
    pub runtime: Arc<dyn WorktreeRuntimePort>,
    pub removal_gate: Arc<WorktreeRemovalGate>,
    pub now: NowFn,
    pub report_activity: Option<ActivityReporter>,
    pub after_change: Option<AfterChangeHook>,
}

impl ManagedWorktreeOptions {
    /// Default ports: native git CLI backend, tasks-index repository, native
    /// directory measurement and the fail-closed agent port (unsupported until a
    /// real Host agent adapter is injected).
    pub fn new(paths: WitcodePaths) -> Self {
        let git: Arc<dyn WorktreeGitBackend> =
            Arc::new(NativeGitWorktreeBackend::from_paths(&paths));
        let repository: Arc<dyn WorktreeProjectRepository> =
            Arc::new(TasksIndexProjectRepository::new(paths.clone()));
        let agent: Arc<dyn WorktreeAgentPort> = Arc::new(UnsupportedWorktreeAgentPort::new());
        let runtime: Arc<dyn WorktreeRuntimePort> = Arc::new(NativeWorktreeRuntimePort::new());
        let now: NowFn = Arc::new(|| {
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|duration| duration.as_millis() as i64)
                .unwrap_or(0)
        });
        Self {
            paths,
            git,
            repository,
            agent,
            runtime,
            removal_gate: WorktreeRemovalGate::shared(),
            now,
            report_activity: None,
            after_change: None,
        }
    }

    pub fn with_git(mut self, git: Arc<dyn WorktreeGitBackend>) -> Self {
        self.git = git;
        self
    }

    pub fn with_repository(mut self, repository: Arc<dyn WorktreeProjectRepository>) -> Self {
        self.repository = repository;
        self
    }

    pub fn with_agent(mut self, agent: Arc<dyn WorktreeAgentPort>) -> Self {
        self.agent = agent;
        self
    }

    pub fn with_runtime(mut self, runtime: Arc<dyn WorktreeRuntimePort>) -> Self {
        self.runtime = runtime;
        self
    }

    pub fn with_removal_gate(mut self, removal_gate: Arc<WorktreeRemovalGate>) -> Self {
        self.removal_gate = removal_gate;
        self
    }

    pub fn with_now(mut self, now: impl Fn() -> i64 + Send + Sync + 'static) -> Self {
        self.now = Arc::new(now);
        self
    }

    pub fn with_report_activity(
        mut self,
        reporter: impl Fn(&[ManagedWorktreeActivity]) + Send + Sync + 'static,
    ) -> Self {
        self.report_activity = Some(Arc::new(reporter));
        self
    }

    pub fn with_after_change(mut self, hook: impl Fn() + Send + Sync + 'static) -> Self {
        self.after_change = Some(Arc::new(hook));
        self
    }
}

// ── Parameter types (wire objects) ───────────────────────────────────────────

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StartNewTaskParams {
    pub workspace_path: String,
    #[serde(default)]
    pub workspace_identity: Option<String>,
    #[serde(rename = "ref", default)]
    pub start_ref: Option<String>,
    pub project_id: String,
    pub envelope: Json,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ForkToWorktreeParams {
    pub workspace_path: String,
    #[serde(default)]
    pub workspace_identity: Option<String>,
    pub envelope: Json,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RetryCreationParams {
    pub creation_id: String,
    #[serde(default)]
    pub initialize_branch: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreationIdParams {
    pub creation_id: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ListStartRefsParams {
    pub project_id: String,
    #[serde(default)]
    pub workspace_identity: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IsWorktreeAvailableParams {
    pub worktree_root: String,
    #[serde(default)]
    pub workspace_identity: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SupportsWorktreeCwdParams {
    pub workspace_path: String,
    #[serde(default)]
    pub workspace_identity: Option<String>,
}

// ── Internal state ───────────────────────────────────────────────────────────

#[derive(Debug, Clone)]
pub(crate) struct CreatedWorktree {
    pub worktree: CreatedManagedWorktree,
    pub cwd: String,
}

#[derive(Debug, Clone)]
struct SentCommand {
    key: CommandKey,
    session_id: String,
}

#[derive(Debug, Clone)]
struct CreationState {
    record: ManagedWorktreeCreation,
    /// Original command envelope (new task: createSession, fork: forkAssistant).
    envelope: Json,
    /// Original `envelope.commandId` for startOnce idempotency lookups.
    original_command_id: String,
    /// Original top-level `envelope.sessionId` (fork only).
    envelope_session_id: Option<String>,
    /// Checkout source directory: project primary root (new task) or parent cwd (fork).
    source_path: String,
    /// Saved once the worktree exists; reused when retrying session creation.
    created: Option<CreatedWorktree>,
    session_id: String,
    sent_command: Option<SentCommand>,
    command_id: String,
    local_mode: bool,
    running: bool,
}

#[derive(Default)]
struct CoreState {
    creations: Vec<CreationState>,
    removals: BTreeMap<String, ManagedWorktreeRemoval>,
    reported_activity_key: String,
}

type StartResult = Result<StartManagedWorktreeCreationResult, Error>;

/// Shared state of both managed worktree services.
pub(crate) struct WorktreeCore {
    pub(crate) options: ManagedWorktreeOptions,
    state: Mutex<CoreState>,
    starts: Mutex<HashMap<String, watch::Sender<Option<StartResult>>>>,
    creation_events: WireEmitter,
    settle_events: WireEmitter,
    inventory_events: WireEmitter,
    queues: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
}

impl WorktreeCore {
    pub(crate) fn new(options: ManagedWorktreeOptions) -> Self {
        Self {
            options,
            state: Mutex::new(CoreState::default()),
            starts: Mutex::new(HashMap::new()),
            creation_events: WireEmitter::new(),
            settle_events: WireEmitter::new(),
            inventory_events: WireEmitter::new(),
            queues: Mutex::new(HashMap::new()),
        }
    }

    fn lock_state(&self) -> std::sync::MutexGuard<'_, CoreState> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn lock_starts(
        &self,
    ) -> std::sync::MutexGuard<'_, HashMap<String, watch::Sender<Option<StartResult>>>> {
        self.starts
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn lock_queues(
        &self,
    ) -> std::sync::MutexGuard<'_, HashMap<String, Arc<tokio::sync::Mutex<()>>>> {
        self.queues
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub(crate) fn snapshot(&self) -> Vec<ManagedWorktreeCreation> {
        self.lock_state()
            .creations
            .iter()
            .map(|state| state.record.clone())
            .collect()
    }

    fn read_creation<R>(&self, id: &str, f: impl FnOnce(&CreationState) -> R) -> Option<R> {
        let state = self.lock_state();
        state
            .creations
            .iter()
            .find(|entry| entry.record.id == id)
            .map(f)
    }

    fn mutate_creation<R>(&self, id: &str, f: impl FnOnce(&mut CreationState) -> R) -> Option<R> {
        let mut state = self.lock_state();
        state
            .creations
            .iter_mut()
            .find(|entry| entry.record.id == id)
            .map(f)
    }

    /// Fires `onDidChangeCreations` with a complete snapshot, then reports activity.
    fn publish(&self) {
        let snapshot = self.snapshot();
        self.creation_events
            .fire(json_to_value(creation_snapshot_value(&snapshot)));
        self.report_activity();
    }

    /// Reports the in-progress operation list only when its JSON content changed.
    fn report_activity(&self) {
        let outcome = {
            let mut state = self.lock_state();
            let mut activities: Vec<ManagedWorktreeActivity> = Vec::new();
            for entry in &state.creations {
                if entry.record.phase != ManagedWorktreeCreationPhase::Failed {
                    activities.push(ManagedWorktreeActivity {
                        kind: ManagedWorktreeActivityKind::WorktreeCreating,
                        path: entry
                            .record
                            .worktree_path
                            .clone()
                            .unwrap_or_else(|| entry.record.workspace_path.clone()),
                    });
                }
            }
            for (path, removal) in &state.removals {
                if removal.is_removing() {
                    activities.push(ManagedWorktreeActivity {
                        kind: ManagedWorktreeActivityKind::WorktreeRemoving,
                        path: path.clone(),
                    });
                }
            }
            let key = serde_json::to_string(&activities).unwrap_or_default();
            if key == state.reported_activity_key {
                None
            } else {
                state.reported_activity_key = key;
                Some(activities)
            }
        };
        if let (Some(activities), Some(reporter)) = (outcome, &self.options.report_activity) {
            reporter(&activities);
        }
    }

    pub(crate) fn notify_inventory_changed(&self) {
        self.inventory_events.fire(Value::Undefined);
    }

    pub(crate) fn subscribe_creation_changes(&self, listener: EventListener) -> Subscription {
        let subscription = self.creation_events.subscribe(Arc::clone(&listener));
        let snapshot = self.snapshot();
        listener(json_to_value(creation_snapshot_value(&snapshot)));
        subscription
    }

    pub(crate) fn subscribe_settlement(&self, listener: EventListener) -> Subscription {
        self.settle_events.subscribe(listener)
    }

    pub(crate) fn subscribe_inventory_changes(&self, listener: EventListener) -> Subscription {
        let subscription = self.inventory_events.subscribe(Arc::clone(&listener));
        listener(Value::Undefined);
        subscription
    }

    /// Appends creation output, keeping the trailing [`MANAGED_WORKTREE_OUTPUT_LIMIT`] bytes.
    pub(crate) fn append_output(&self, id: &str, text: &str) {
        self.mutate_creation(id, |state| {
            state.record.output.push_str(text);
            truncate_output_tail(&mut state.record.output);
        });
        self.publish();
    }

    fn on_path_allocated(&self, id: &str, path: &str) {
        self.mutate_creation(id, |state| {
            state.record.worktree_path = Some(path.to_owned());
        });
        self.publish();
        // The settings page shows the freshly allocated directory as "creating".
        self.notify_inventory_changed();
    }

    fn fail(&self, id: &str, error: ManagedWorktreeError) {
        let found = self
            .mutate_creation(id, |state| {
                state.record.phase = ManagedWorktreeCreationPhase::Failed;
                state.record.error = Some(error.clone());
                // Observers of the failed record may immediately retry/dismiss; the
                // operation has ended even though the caller's cleanup runs next.
                state.running = false;
                state.record.kind
            })
            .is_some();
        tracing::warn!(
            creation_id = id,
            code = error.code.as_str(),
            detail = error.detail.as_deref().unwrap_or(""),
            "managed worktree creation failed"
        );
        if found {
            self.publish();
            self.notify_inventory_changed();
        }
    }

    /// Removes the creation record, then fires `onDidSettleCreation` before the
    /// updated creations snapshot (renderers switch to the real session first).
    pub(crate) fn settle(&self, creation_id: &str, settlement: ManagedWorktreeCreationSettlement) {
        {
            let mut state = self.lock_state();
            state
                .creations
                .retain(|entry| entry.record.id != creation_id);
        }
        let value = serde_json::to_value(&settlement)
            .map(json_to_value)
            .unwrap_or(Value::Undefined);
        self.settle_events.fire(value);
        self.publish();
        self.notify_inventory_changed();
        if let Some(hook) = &self.options.after_change {
            hook();
        }
    }

    pub(crate) fn creating_paths(&self) -> Vec<String> {
        self.lock_state()
            .creations
            .iter()
            .filter_map(|entry| entry.record.worktree_path.clone())
            .collect()
    }

    pub(crate) fn removal_of(&self, path: &str) -> Option<ManagedWorktreeRemoval> {
        let state = self.lock_state();
        state
            .removals
            .iter()
            .find(|(root, _)| is_same_path(Path::new(root), Path::new(path)))
            .map(|(_, removal)| removal.clone())
    }

    pub(crate) fn remove_removal_record(&self, root: &str) -> bool {
        self.lock_state().removals.remove(root).is_some()
    }

    pub(crate) fn set_removal(&self, root: &str, removal: Option<ManagedWorktreeRemoval>) {
        {
            let mut state = self.lock_state();
            match removal {
                Some(removal) => {
                    state.removals.insert(root.to_owned(), removal);
                }
                None => {
                    state.removals.remove(root);
                }
            }
        }
        // onRemovingChanged -> reportActivity, then notifyChanged.
        self.report_activity();
        self.notify_inventory_changed();
    }

    pub(crate) fn enqueue_removal(
        self: &Arc<Self>,
        target: crate::removal::WorktreeRemovalTarget,
        force: bool,
    ) {
        let key = target.queue_key.clone();
        let handle = {
            let mut queues = self.lock_queues();
            let entry = queues
                .entry(key.clone())
                .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())));
            Arc::clone(entry)
        };
        let core = Arc::clone(self);
        tokio::spawn(async move {
            let lock_handle = Arc::clone(&handle);
            let guard = lock_handle.lock_owned().await;
            core.execute_removal(target, force).await;
            drop(guard);
            drop(handle);
            let mut queues = core.lock_queues();
            if queues
                .get(&key)
                .is_some_and(|existing| Arc::strong_count(existing) == 1)
            {
                queues.remove(&key);
            }
        });
    }

    async fn execute_removal(&self, target: crate::removal::WorktreeRemovalTarget, force: bool) {
        let result = match self
            .options
            .git
            .remove(&RemoveManagedWorktreeRequest {
                path: target.worktree_root.clone(),
                expected_source_missing: Some(target.source_missing),
                force,
            })
            .await
        {
            Ok(result) => result,
            Err(error) => RemoveManagedWorktreeResult::failure(
                ManagedWorktreeErrorCode::GitFailed,
                Some(error.message()),
            ),
        };
        self.options.removal_gate.release(&target.worktree_root);
        match result {
            RemoveManagedWorktreeResult::Ok => {
                // Fail closed: a backend that reports success while the directory
                // (empty or not) is still present must not look like a completed
                // removal; an empty residue would otherwise be listed by every
                // scan as a removal leftover.
                match crate::git_backend::cleanup_removed_worktree_root(Path::new(
                    &target.worktree_root,
                ))
                .await
                {
                    Ok(()) => {
                        tracing::info!(worktree_root = %target.worktree_root, "managed worktree removed");
                        self.set_removal(&target.worktree_root, None);
                        if let Some(hook) = &self.options.after_change {
                            hook();
                        }
                    }
                    Err(detail) => {
                        let error =
                            worktree_error(ManagedWorktreeErrorCode::RemoveFailed, Some(detail));
                        tracing::warn!(
                            worktree_root = %target.worktree_root,
                            code = error.code.as_str(),
                            detail = error.detail.as_deref().unwrap_or(""),
                            "background managed worktree removal left residue"
                        );
                        self.set_removal(
                            &target.worktree_root,
                            Some(ManagedWorktreeRemoval::Failed { error }),
                        );
                    }
                }
            }
            RemoveManagedWorktreeResult::Err { error } => {
                tracing::warn!(
                    worktree_root = %target.worktree_root,
                    code = error.code.as_str(),
                    detail = error.detail.as_deref().unwrap_or(""),
                    "background managed worktree removal failed"
                );
                self.set_removal(
                    &target.worktree_root,
                    Some(ManagedWorktreeRemoval::Failed { error }),
                );
            }
        }
    }

    pub(crate) async fn resolve_target(
        &self,
        path: &str,
    ) -> Result<Option<crate::removal::WorktreeRemovalTarget>, Error> {
        if let Some(managed) = self
            .options
            .git
            .resolve_managed_worktree(path)
            .await
            .map_err(|error| Error::new(error.message()))?
        {
            return Ok(Some(crate::removal::WorktreeRemovalTarget {
                worktree_root: managed.worktree_root,
                queue_key: managed.source_root,
                source_missing: false,
                leftover: false,
            }));
        }
        if let Some(orphan) = self
            .options
            .git
            .resolve_orphan_worktree(path)
            .await
            .map_err(|error| Error::new(error.message()))?
        {
            return Ok(Some(crate::removal::WorktreeRemovalTarget {
                worktree_root: orphan.worktree_root.clone(),
                queue_key: orphan.worktree_root,
                source_missing: true,
                leftover: orphan.state == crate::types::ManagedWorktreeState::RemovalLeftover,
            }));
        }
        Ok(None)
    }

    async fn ensure_started_once<Fut>(
        &self,
        command_id: &str,
        start: Fut,
    ) -> Result<StartManagedWorktreeCreationResult, Error>
    where
        Fut: std::future::Future<Output = StartResult>,
    {
        // Replayed command: reuse the existing creation record.
        {
            let state = self.lock_state();
            if let Some(existing) = state
                .creations
                .iter()
                .find(|entry| entry.original_command_id == command_id)
            {
                return Ok(StartManagedWorktreeCreationResult::Ok {
                    creation_id: existing.record.id.clone(),
                });
            }
        }
        enum Role {
            Waiter(watch::Receiver<Option<StartResult>>),
            Leader(watch::Sender<Option<StartResult>>),
        }
        // Registration happens synchronously before the start future is polled.
        let role = {
            let mut starts = self.lock_starts();
            if let Some(sender) = starts.get(command_id) {
                Role::Waiter(sender.subscribe())
            } else {
                let (sender, _receiver) = watch::channel(None);
                starts.insert(command_id.to_owned(), sender.clone());
                Role::Leader(sender)
            }
        };
        match role {
            Role::Waiter(mut receiver) => match receiver.wait_for(|value| value.is_some()).await {
                Ok(guard) => guard
                    .clone()
                    .unwrap_or_else(|| Err(Error::new("worktree.start-cancelled"))),
                Err(_) => Err(Error::new("worktree.start-cancelled")),
            },
            Role::Leader(sender) => {
                let result = start.await;
                sender.send_replace(Some(result.clone()));
                self.lock_starts().remove(command_id);
                result
            }
        }
    }
}

// ── Free helper functions ─────────────────────────────────────────────────────

fn truncate_output_tail(output: &mut String) {
    if output.len() <= MANAGED_WORKTREE_OUTPUT_LIMIT {
        return;
    }
    let mut start = output.len() - MANAGED_WORKTREE_OUTPUT_LIMIT;
    while start < output.len() && !output.is_char_boundary(start) {
        start += 1;
    }
    *output = output[start..].to_owned();
}

fn new_session_id() -> String {
    format!("{SESSION_ID_PREFIX}{}", uuid::Uuid::new_v4())
}

fn new_command_id() -> String {
    uuid::Uuid::new_v4().to_string()
}

fn workspace_identity_field(
    workspace_path: &str,
    workspace_identity: Option<&str>,
) -> Option<String> {
    let _ = workspace_path;
    workspace_identity
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
}

fn is_js_truthy(value: &Json) -> bool {
    match value {
        Json::Null => false,
        Json::Bool(inner) => *inner,
        Json::Number(number) => number
            .as_f64()
            .is_some_and(|inner| inner != 0.0 && !inner.is_nan()),
        Json::String(text) => !text.is_empty(),
        Json::Array(_) | Json::Object(_) => true,
    }
}

fn envelope_command_id(envelope: &Json) -> Option<String> {
    envelope
        .get("commandId")
        .and_then(Json::as_str)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
}

fn envelope_session_id(envelope: &Json) -> Option<String> {
    envelope
        .get("sessionId")
        .and_then(Json::as_str)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
}

fn payload_session_id(envelope: &Json) -> Option<String> {
    envelope
        .get("payload")
        .and_then(|payload| payload.get("sessionId"))
        .and_then(Json::as_str)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
}

fn is_accepted(ack: &CommandAck) -> bool {
    matches!(
        ack.status,
        CommandAckStatus::Accepted | CommandAckStatus::Duplicate
    )
}

fn started_session_id(ack: &CommandAck, expected: &str) -> String {
    match &ack.result {
        Some(CommandResult::ForkAssistant { session_id, .. })
        | Some(CommandResult::CreateSession { session_id, .. }) => session_id.clone(),
        _ => expected.to_owned(),
    }
}

fn status_str(status: CommandAckStatus) -> &'static str {
    match status {
        CommandAckStatus::Accepted => "accepted",
        CommandAckStatus::Rejected => "rejected",
        CommandAckStatus::Stale => "stale",
        CommandAckStatus::Duplicate => "duplicate",
        CommandAckStatus::Noop => "noop",
        CommandAckStatus::Failed => "failed",
    }
}

fn ack_failure_detail(ack: &CommandAck) -> String {
    ack.reason_code
        .clone()
        .unwrap_or_else(|| status_str(ack.status).to_owned())
}

fn error_of(code: ManagedWorktreeErrorCode, detail: Option<String>) -> ManagedWorktreeError {
    match detail {
        Some(detail) if !detail.is_empty() => worktree_error(code, Some(detail)),
        _ => ManagedWorktreeError::new(code),
    }
}

fn run_failure(code: ManagedWorktreeErrorCode, detail: Option<String>) -> ManagedWorktreeError {
    error_of(code, detail)
}

fn map_run_error(error: &Error) -> ManagedWorktreeError {
    let message = error.message();
    if message == GIT_BINARY_UNAVAILABLE_ERROR {
        ManagedWorktreeError::new(ManagedWorktreeErrorCode::GitUnavailable)
    } else {
        error_of(ManagedWorktreeErrorCode::SessionFailed, Some(message))
    }
}

fn require_project(
    repository: &dyn WorktreeProjectRepository,
    project_id: &str,
) -> Result<WorktreeProject, Error> {
    repository
        .read_projects()?
        .into_iter()
        .find(|project| project.id == project_id)
        .ok_or_else(|| Error::new("project.not-found"))
}

fn require_state(core: &WorktreeCore, creation_id: &str) -> Result<(), Error> {
    if core.read_creation(creation_id, |_| ()).is_none() {
        return Err(Error::new("worktree.creation-not-found"));
    }
    Ok(())
}

fn assert_failed(core: &WorktreeCore, creation_id: &str) -> Result<(), Error> {
    let (phase, running) = core
        .read_creation(creation_id, |state| (state.record.phase, state.running))
        .ok_or_else(|| Error::new("worktree.creation-not-found"))?;
    if phase != ManagedWorktreeCreationPhase::Failed || running {
        return Err(Error::new("worktree.creation-not-failed"));
    }
    Ok(())
}

async fn explicit_directories(
    repository: &dyn WorktreeProjectRepository,
    project_id: &str,
    source_root: &str,
    worktree_root: &str,
    cwd: &str,
) -> Result<Vec<String>, Error> {
    let project = require_project(repository, project_id)?;
    let roots: Vec<String> = project
        .roots
        .iter()
        .map(|root| root.root_path.clone())
        .collect();
    let candidates = map_project_roots_into_worktree(&roots, source_root, worktree_root, cwd);
    let mut directories = Vec::new();
    for candidate in candidates {
        let exists = tokio::fs::metadata(Path::new(&candidate))
            .await
            .map(|metadata| metadata.is_dir())
            .unwrap_or(false);
        if exists {
            directories.push(candidate);
        }
    }
    Ok(directories)
}

async fn unload_failed_sessions_in(
    core: &WorktreeCore,
    creation_id: &str,
    worktree_path: &str,
) -> Result<(), Error> {
    let release = match core
        .options
        .runtime
        .release_sessions_under(worktree_path)
        .await
    {
        Ok(release) => release,
        Err(error) => {
            tracing::warn!(
                creation_id = creation_id,
                error = %error,
                "failed to unload sessions from failed worktree"
            );
            return Err(Error::new(SESSION_CLOSE_FAILED_ERROR));
        }
    };
    if !release.busy.is_empty() {
        return Err(Error::new(WORKTREE_IN_USE_ERROR));
    }
    Ok(())
}

async fn discard_worktree(core: &WorktreeCore, creation_id: &str) -> Result<bool, Error> {
    let (workspace_path, workspace_identity, session_id) = core
        .read_creation(creation_id, |state| {
            (
                state.record.workspace_path.clone(),
                state.record.workspace_identity.clone(),
                state.session_id.clone(),
            )
        })
        .ok_or_else(|| Error::new("worktree.creation-not-found"))?;
    let release = core
        .options
        .repository
        .release_reserved_task(&WorktreeTaskRef {
            workspace_path,
            workspace_identity,
            task_id: session_id,
        })?;
    // `kept` = the row already has CLI facts, so the session exists: keep the worktree.
    if release == TaskReleaseOutcome::Kept {
        return Ok(false);
    }
    let path = core
        .read_creation(creation_id, |state| {
            state
                .created
                .as_ref()
                .map(|created| created.worktree.path.clone())
                .or_else(|| state.record.worktree_path.clone())
        })
        .flatten();
    let Some(path) = path else {
        return Ok(true);
    };
    // Unload resident draft sessions before deleting the directory.
    unload_failed_sessions_in(core, creation_id, &path).await?;
    match core
        .options
        .git
        .remove(&RemoveManagedWorktreeRequest {
            path: path.clone(),
            expected_source_missing: None,
            force: true,
        })
        .await
    {
        Ok(RemoveManagedWorktreeResult::Err { error }) => {
            if error.code != ManagedWorktreeErrorCode::NotManaged {
                tracing::warn!(
                    creation_id = creation_id,
                    code = error.code.as_str(),
                    "failed to clean up leftover worktree; leaving it to the settings page"
                );
            }
        }
        Ok(RemoveManagedWorktreeResult::Ok) => {}
        Err(error) => return Err(Error::new(error.message())),
    }
    core.mutate_creation(creation_id, |state| {
        state.created = None;
        state.record.worktree_path = None;
    });
    core.notify_inventory_changed();
    Ok(true)
}

async fn query_previous_command(
    core: &WorktreeCore,
    target: &CommandQueryTarget,
) -> Result<CommandQueryResultValue, Error> {
    match core.options.agent.query_command_result(target).await {
        Ok(value) => Ok(value),
        Err(error) => {
            tracing::warn!(error = %error, "failed to query session command result");
            Err(Error::new(COMMAND_UNCONFIRMED_ERROR))
        }
    }
}

fn settle_started(core: &WorktreeCore, creation_id: &str, session_id: &str) {
    let Some((workspace_path, workspace_identity, kind)) =
        core.read_creation(creation_id, |state| {
            (
                state.record.workspace_path.clone(),
                state.record.workspace_identity.clone(),
                state.record.kind,
            )
        })
    else {
        return;
    };
    tracing::info!(
        creation_id = creation_id,
        kind = ?kind,
        session_id = session_id,
        "managed worktree task started"
    );
    core.settle(
        creation_id,
        ManagedWorktreeCreationSettlement::SessionStarted {
            creation_id: creation_id.to_owned(),
            workspace_path,
            workspace_identity,
            session_id: session_id.to_owned(),
        },
    );
}

/// Before abandoning / continuing locally / retrying, ask the CLI whether the
/// last session command was executed (`docs/git/worktree.md` §3.5).
///
/// - Executed: settles as "session started" and returns `true`.
/// - Unconfirmable: returns `worktree.command-unconfirmed` and keeps the failed record.
/// - Confirmed not executed: revokes the old reservation, rotates session/command IDs,
///   returns `false`.
async fn resolve_previous_attempt(core: &WorktreeCore, creation_id: &str) -> Result<bool, Error> {
    let Some((sent, workspace_path, workspace_identity)) =
        core.read_creation(creation_id, |state| {
            (
                state.sent_command.clone(),
                state.record.workspace_path.clone(),
                state.record.workspace_identity.clone(),
            )
        })
    else {
        return Err(Error::new("worktree.creation-not-found"));
    };
    let Some(sent) = sent else {
        return Ok(false);
    };
    let target = CommandQueryTarget {
        workspace_path: workspace_path.clone(),
        workspace_identity: workspace_identity.clone(),
        key: sent.key.clone(),
    };
    let result = query_previous_command(core, &target).await?;
    if let CommandQueryResultValue::Ack(ack) = &result {
        if is_accepted(ack) {
            settle_started(
                core,
                creation_id,
                &started_session_id(ack, &sent.session_id),
            );
            return Ok(true);
        }
        if ack.reason_code.as_deref() == Some(COMMAND_QUERY_UNAVAILABLE_REASON) {
            return Err(Error::new(COMMAND_UNCONFIRMED_ERROR));
        }
    }
    // Confirmed not executed: revoke the old reservation. If the row already has
    // CLI facts the session exists after all, so settle as started.
    let current_session_id = core
        .read_creation(creation_id, |state| state.session_id.clone())
        .ok_or_else(|| Error::new("worktree.creation-not-found"))?;
    let release = core
        .options
        .repository
        .release_reserved_task(&WorktreeTaskRef {
            workspace_path,
            workspace_identity,
            task_id: current_session_id.clone(),
        })?;
    if release == TaskReleaseOutcome::Kept {
        settle_started(core, creation_id, &current_session_id);
        return Ok(true);
    }
    let (local_mode, created_path) = core
        .read_creation(creation_id, |state| {
            (
                state.local_mode,
                state
                    .created
                    .as_ref()
                    .map(|created| created.worktree.path.clone()),
            )
        })
        .ok_or_else(|| Error::new("worktree.creation-not-found"))?;
    // In worktree mode unload the draft the failed command may have left behind.
    if !local_mode {
        if let Some(path) = created_path {
            unload_failed_sessions_in(core, creation_id, &path).await?;
        }
    }
    let session_id = new_session_id();
    let command_id = new_command_id();
    core.mutate_creation(creation_id, |state| {
        state.session_id = session_id;
        state.command_id = command_id;
        state.sent_command = None;
    });
    Ok(false)
}

async fn create_worktree(
    core: &Arc<WorktreeCore>,
    creation_id: &str,
    initialize_branch: Option<String>,
) -> Result<bool, Error> {
    let (source_path, start_ref, kind) = core
        .read_creation(creation_id, |state| {
            (
                state.source_path.clone(),
                state.record.start_ref.clone(),
                state.record.kind,
            )
        })
        .ok_or_else(|| Error::new("worktree.creation-not-found"))?;
    let request = CreateManagedWorktreeRequest {
        source_path,
        start_ref: start_ref.filter(|value| !value.is_empty()),
        carry_changes: kind == ManagedWorktreeCreationKind::Fork,
        initialize_branch: initialize_branch.filter(|value| !value.is_empty()),
    };
    let output_core = Arc::clone(core);
    let output_id = creation_id.to_owned();
    let on_output: Arc<dyn Fn(&str) + Send + Sync> = Arc::new(move |text: &str| {
        output_core.append_output(&output_id, text);
    });
    let alloc_core = Arc::clone(core);
    let alloc_id = creation_id.to_owned();
    let on_path_allocated: Arc<dyn Fn(&str) + Send + Sync> = Arc::new(move |path: &str| {
        alloc_core.on_path_allocated(&alloc_id, path);
    });
    let options = GitCreateOptions {
        on_output: Some(on_output),
        on_path_allocated: Some(on_path_allocated),
    };
    match core.options.git.create(&request, &options).await {
        Err(error) => Err(Error::new(error.message())),
        Ok(CreateManagedWorktreeResult::Err { error }) => {
            core.mutate_creation(creation_id, |state| {
                state.record.worktree_path = None;
            });
            core.fail(creation_id, error);
            Ok(false)
        }
        Ok(CreateManagedWorktreeResult::Ok { worktree, cwd }) => {
            let created = CreatedWorktree {
                worktree: worktree.clone(),
                cwd,
            };
            let path = worktree.path.clone();
            core.mutate_creation(creation_id, |state| {
                state.created = Some(created);
                state.record.worktree_path = Some(path);
            });
            Ok(true)
        }
    }
}

async fn start_session(core: &WorktreeCore, creation_id: &str) -> Result<(), Error> {
    let Some((created, record)) = core.read_creation(creation_id, |state| {
        (state.created.clone(), state.record.clone())
    }) else {
        return Err(Error::new("worktree.creation-not-found"));
    };
    let Some(created) = created else {
        return Err(Error::new("worktree.creation-not-found"));
    };
    core.mutate_creation(creation_id, |state| {
        state.record.phase = ManagedWorktreeCreationPhase::StartingSession;
        state.record.error = None;
    });
    core.publish();

    let worktree_creation = json!({
        "path": created.worktree.path,
        "sha": created.worktree.head,
        "ref": record.start_ref,
        "output": record.output,
    });
    // Write the task row before the CLI sees the session: workspace = project,
    // cwd and worktree_root are written only here.
    let additional_directories = explicit_directories(
        core.options.repository.as_ref(),
        &record.project_id,
        &created.worktree.source_root,
        &created.worktree.path,
        &created.cwd,
    )
    .await?;
    core.options
        .repository
        .reserve_created_task(&ReserveCreatedTaskInput {
            task: WorktreeTaskRef {
                workspace_path: record.workspace_path.clone(),
                workspace_identity: record.workspace_identity.clone(),
                task_id: record_session_id(core, creation_id)?,
            },
            project_id: Some(record.project_id.clone()),
            cwd: created.cwd.clone(),
            worktree_root: created.worktree.path.clone(),
            additional_directories: Some(additional_directories),
        })?;

    let (envelope_original, session_id, command_id, envelope_session_id) = core
        .read_creation(creation_id, |state| {
            (
                state.envelope.clone(),
                state.session_id.clone(),
                state.command_id.clone(),
                state.envelope_session_id.clone(),
            )
        })
        .ok_or_else(|| Error::new("worktree.creation-not-found"))?;
    let Some(mut envelope_object) = envelope_original.as_object().cloned() else {
        return Err(Error::new("worktree.invalid-command"));
    };
    let Some(mut payload_object) = envelope_object
        .get("payload")
        .and_then(Json::as_object)
        .cloned()
    else {
        return Err(Error::new("worktree.invalid-command"));
    };
    match record.kind {
        ManagedWorktreeCreationKind::NewTask => {
            payload_object.insert("sessionId".to_owned(), Json::String(session_id.clone()));
            payload_object.insert("cwd".to_owned(), Json::String(created.cwd.clone()));
            payload_object.insert("worktreeCreation".to_owned(), worktree_creation);
        }
        ManagedWorktreeCreationKind::Fork => {
            payload_object.insert(
                "targetCwd".to_owned(),
                json!({
                    "cwd": created.cwd,
                    "childSessionId": session_id,
                    "worktreeCreation": worktree_creation,
                }),
            );
        }
    }
    envelope_object.insert("commandId".to_owned(), Json::String(command_id.clone()));
    envelope_object.insert("payload".to_owned(), Json::Object(payload_object));
    let outgoing = Json::Object(envelope_object);

    let key_session_id = match record.kind {
        ManagedWorktreeCreationKind::NewTask => None,
        ManagedWorktreeCreationKind::Fork => envelope_session_id,
    };
    core.mutate_creation(creation_id, |state| {
        state.sent_command = Some(SentCommand {
            key: CommandKey {
                session_id: key_session_id,
                command_id: command_id.clone(),
            },
            session_id: session_id.clone(),
        });
    });
    let command = ManagedWorktreeCommand {
        workspace_path: record.workspace_path.clone(),
        workspace_identity: record.workspace_identity.clone(),
        project_id: match record.kind {
            ManagedWorktreeCreationKind::NewTask => Some(record.project_id.clone()),
            ManagedWorktreeCreationKind::Fork => None,
        },
        envelope: outgoing,
    };
    let ack = core.options.agent.send_command(&command).await?;
    if !is_accepted(&ack) {
        core.fail(
            creation_id,
            error_of(
                ManagedWorktreeErrorCode::SessionFailed,
                Some(ack_failure_detail(&ack)),
            ),
        );
        return Ok(());
    }
    settle_started(core, creation_id, &started_session_id(&ack, &session_id));
    Ok(())
}

fn record_session_id(core: &WorktreeCore, creation_id: &str) -> Result<String, Error> {
    core.read_creation(creation_id, |state| state.session_id.clone())
        .ok_or_else(|| Error::new("worktree.creation-not-found"))
}

/// Sends the first message from the project primary directory ("continue without
/// worktree" and retries after it).
async fn send_local(core: &WorktreeCore, creation_id: &str) -> Result<(), Error> {
    let Some((record, envelope_original, session_id, command_id)) =
        core.read_creation(creation_id, |state| {
            (
                state.record.clone(),
                state.envelope.clone(),
                state.session_id.clone(),
                state.command_id.clone(),
            )
        })
    else {
        return Err(Error::new("worktree.creation-not-found"));
    };
    core.mutate_creation(creation_id, |state| {
        state.record.phase = ManagedWorktreeCreationPhase::StartingSession;
        state.record.error = None;
    });
    core.publish();
    core.mutate_creation(creation_id, |state| {
        state.sent_command = Some(SentCommand {
            key: CommandKey {
                session_id: None,
                command_id: command_id.clone(),
            },
            session_id: session_id.clone(),
        });
    });
    let Some(mut envelope_object) = envelope_original.as_object().cloned() else {
        return Err(Error::new("worktree.invalid-command"));
    };
    let mut payload_object: JsonMap<String, Json> = envelope_object
        .get("payload")
        .and_then(Json::as_object)
        .cloned()
        .unwrap_or_default();
    payload_object.insert("sessionId".to_owned(), Json::String(session_id.clone()));
    envelope_object.insert("commandId".to_owned(), Json::String(command_id));
    envelope_object.insert("payload".to_owned(), Json::Object(payload_object));
    let command = ManagedWorktreeCommand {
        workspace_path: record.workspace_path.clone(),
        workspace_identity: record.workspace_identity.clone(),
        project_id: Some(record.project_id.clone()),
        envelope: Json::Object(envelope_object),
    };
    let ack = core.options.agent.send_command(&command).await?;
    if !is_accepted(&ack) {
        core.fail(
            creation_id,
            error_of(
                ManagedWorktreeErrorCode::SessionFailed,
                Some(ack_failure_detail(&ack)),
            ),
        );
        return Ok(());
    }
    settle_started(core, creation_id, &started_session_id(&ack, &session_id));
    Ok(())
}

async fn run(core: &Arc<WorktreeCore>, creation_id: &str, initialize_branch: Option<String>) {
    let entered = core.mutate_creation(creation_id, |state| {
        if state.running {
            None
        } else {
            state.running = true;
            Some(state.created.is_some())
        }
    });
    let Some(has_created) = entered.flatten() else {
        return;
    };
    let outcome: Result<(), Error> = async {
        if !has_created {
            core.mutate_creation(creation_id, |state| {
                state.record.phase = ManagedWorktreeCreationPhase::Creating;
                state.record.error = None;
            });
            core.publish();
            if !create_worktree(core, creation_id, initialize_branch).await? {
                return Ok(());
            }
        }
        start_session(core, creation_id).await
    }
    .await;
    if let Err(error) = outcome {
        core.fail(creation_id, map_run_error(&error));
    }
    core.mutate_creation(creation_id, |state| {
        state.running = false;
    });
}

fn begin(core: &Arc<WorktreeCore>, state: CreationState) -> StartManagedWorktreeCreationResult {
    let creation_id = state.record.id.clone();
    {
        let mut core_state = core.lock_state();
        core_state.creations.push(state);
    }
    core.publish();
    let run_core = Arc::clone(core);
    let run_id = creation_id.clone();
    tokio::spawn(async move {
        run(&run_core, &run_id, None).await;
    });
    StartManagedWorktreeCreationResult::Ok { creation_id }
}

// ── Public services ───────────────────────────────────────────────────────────

/// The two managed worktree services sharing one core (creation records,
/// removal records and removal lease).
pub struct ManagedWorktreeServices {
    pub worktrees: Arc<ManagedWorktreesService>,
    pub inventory: Arc<ManagedWorktreeInventoryService>,
}

impl ManagedWorktreeServices {
    pub fn new(paths: WitcodePaths) -> Self {
        Self::with_options(ManagedWorktreeOptions::new(paths))
    }

    pub fn with_options(options: ManagedWorktreeOptions) -> Self {
        let core = Arc::new(WorktreeCore::new(options));
        Self {
            worktrees: Arc::new(ManagedWorktreesService {
                core: Arc::clone(&core),
            }),
            inventory: Arc::new(ManagedWorktreeInventoryService { core }),
        }
    }

    pub fn register<C: Send + Sync + 'static>(&self, server: &ChannelServer<C>) {
        crate::channels::register_all(server, self);
    }
}

/// `managed-worktrees` service: creation orchestration.
pub struct ManagedWorktreesService {
    pub(crate) core: Arc<WorktreeCore>,
}

impl ManagedWorktreesService {
    pub fn new(paths: WitcodePaths) -> Self {
        Self::with_options(ManagedWorktreeOptions::new(paths))
    }

    pub fn with_options(options: ManagedWorktreeOptions) -> Self {
        Self {
            core: Arc::new(WorktreeCore::new(options)),
        }
    }

    /// Returns the inventory service sharing this service's core state.
    pub fn inventory(&self) -> ManagedWorktreeInventoryService {
        ManagedWorktreeInventoryService {
            core: Arc::clone(&self.core),
        }
    }

    pub fn removal_gate(&self) -> Arc<WorktreeRemovalGate> {
        Arc::clone(&self.core.options.removal_gate)
    }

    pub fn subscribe_creations(&self, listener: EventListener) -> Subscription {
        self.core.subscribe_creation_changes(listener)
    }

    pub fn subscribe_settlement(&self, listener: EventListener) -> Subscription {
        self.core.subscribe_settlement(listener)
    }

    pub async fn start_new_task(
        &self,
        params: StartNewTaskParams,
    ) -> Result<StartManagedWorktreeCreationResult, Error> {
        let command_key = envelope_command_id(&params.envelope).unwrap_or_default();
        let core = Arc::clone(&self.core);
        self.core
            .ensure_started_once(&command_key, async move {
                start_new_task_now(&core, params).await
            })
            .await
    }

    pub async fn fork_to_worktree(
        &self,
        params: ForkToWorktreeParams,
    ) -> Result<StartManagedWorktreeCreationResult, Error> {
        let command_key = envelope_command_id(&params.envelope).unwrap_or_default();
        let core = Arc::clone(&self.core);
        self.core
            .ensure_started_once(&command_key, async move {
                fork_to_worktree_now(&core, params).await
            })
            .await
    }

    pub async fn retry_creation(&self, params: RetryCreationParams) -> Result<(), Error> {
        let creation_id = params.creation_id;
        require_state(&self.core, &creation_id)?;
        assert_failed(&self.core, &creation_id)?;
        let initialize_branch = params.initialize_branch.filter(|value| !value.is_empty());
        if let Some(branch) = &initialize_branch {
            let error = self
                .core
                .read_creation(&creation_id, |state| state.record.error.clone());
            let matches_unborn = error.flatten().is_some_and(|error| {
                error.code == ManagedWorktreeErrorCode::UnbornHead
                    && error.unborn_branch.as_deref() == Some(branch.as_str())
            });
            if !matches_unborn {
                return Err(Error::new("worktree.invalid-command"));
            }
        }
        // Confirm the previous command before resending.
        self.core.mutate_creation(&creation_id, |state| {
            state.running = true;
        });
        let resolved = resolve_previous_attempt(&self.core, &creation_id).await;
        self.core.mutate_creation(&creation_id, |state| {
            state.running = false;
        });
        if resolved? {
            return Ok(());
        }
        let local_mode = self
            .core
            .read_creation(&creation_id, |state| state.local_mode)
            .ok_or_else(|| Error::new("worktree.creation-not-found"))?;
        if !local_mode {
            run(&self.core, &creation_id, initialize_branch).await;
            return Ok(());
        }
        self.core.mutate_creation(&creation_id, |state| {
            state.running = true;
        });
        let sent = send_local(&self.core, &creation_id).await;
        if let Err(error) = sent {
            if self.core.read_creation(&creation_id, |_| ()).is_some() {
                self.core.fail(
                    &creation_id,
                    run_failure(
                        ManagedWorktreeErrorCode::SessionFailed,
                        Some(error.message()),
                    ),
                );
            }
        }
        self.core.mutate_creation(&creation_id, |state| {
            state.running = false;
        });
        Ok(())
    }

    pub async fn continue_without_worktree(&self, params: CreationIdParams) -> Result<(), Error> {
        let creation_id = params.creation_id;
        require_state(&self.core, &creation_id)?;
        assert_failed(&self.core, &creation_id)?;
        let kind = self
            .core
            .read_creation(&creation_id, |state| state.record.kind)
            .ok_or_else(|| Error::new("worktree.creation-not-found"))?;
        if kind != ManagedWorktreeCreationKind::NewTask {
            return Err(Error::new("worktree.invalid-command"));
        }
        self.core.mutate_creation(&creation_id, |state| {
            state.running = true;
        });
        let result: Result<(), Error> = async {
            if resolve_previous_attempt(&self.core, &creation_id).await? {
                return Ok(());
            }
            if !discard_worktree(&self.core, &creation_id).await? {
                let session_id = self
                    .core
                    .read_creation(&creation_id, |state| state.session_id.clone())
                    .ok_or_else(|| Error::new("worktree.creation-not-found"))?;
                settle_started(&self.core, &creation_id, &session_id);
                return Ok(());
            }
            let local_mode = self
                .core
                .read_creation(&creation_id, |state| state.local_mode)
                .ok_or_else(|| Error::new("worktree.creation-not-found"))?;
            if !local_mode {
                let session_id = new_session_id();
                let command_id = new_command_id();
                self.core.mutate_creation(&creation_id, |state| {
                    state.local_mode = true;
                    state.session_id = session_id;
                    state.command_id = command_id;
                });
            }
            send_local(&self.core, &creation_id).await
        }
        .await;
        match result {
            Ok(()) => {
                self.core.mutate_creation(&creation_id, |state| {
                    state.running = false;
                });
                Ok(())
            }
            Err(error) => {
                let message = error.message();
                if REJECTED_ACTION_ERRORS.contains(&message.as_str()) {
                    // Rejected action: keep the failed record and propagate as-is.
                    self.core.mutate_creation(&creation_id, |state| {
                        state.running = false;
                    });
                    Err(error)
                } else {
                    if self.core.read_creation(&creation_id, |_| ()).is_some() {
                        self.core.fail(
                            &creation_id,
                            error_of(ManagedWorktreeErrorCode::SessionFailed, Some(message)),
                        );
                    }
                    self.core.mutate_creation(&creation_id, |state| {
                        state.running = false;
                    });
                    Ok(())
                }
            }
        }
    }

    pub async fn dismiss_creation(&self, params: CreationIdParams) -> Result<(), Error> {
        let creation_id = params.creation_id;
        require_state(&self.core, &creation_id)?;
        assert_failed(&self.core, &creation_id)?;
        self.core.mutate_creation(&creation_id, |state| {
            state.running = true;
        });
        let step: Result<bool, Error> = async {
            if resolve_previous_attempt(&self.core, &creation_id).await? {
                return Ok(true);
            }
            if !discard_worktree(&self.core, &creation_id).await? {
                let session_id = self
                    .core
                    .read_creation(&creation_id, |state| state.session_id.clone())
                    .ok_or_else(|| Error::new("worktree.creation-not-found"))?;
                settle_started(&self.core, &creation_id, &session_id);
                return Ok(true);
            }
            Ok(false)
        }
        .await;
        self.core.mutate_creation(&creation_id, |state| {
            state.running = false;
        });
        if step? {
            return Ok(());
        }
        let Some((workspace_path, workspace_identity, prompt_text)) =
            self.core.read_creation(&creation_id, |state| {
                (
                    state.record.workspace_path.clone(),
                    state.record.workspace_identity.clone(),
                    state.record.prompt_text.clone(),
                )
            })
        else {
            return Ok(());
        };
        self.core.settle(
            &creation_id,
            ManagedWorktreeCreationSettlement::Dismissed {
                creation_id: creation_id.clone(),
                workspace_path,
                workspace_identity,
                prompt_text,
            },
        );
        Ok(())
    }

    pub async fn list_creations(&self) -> Result<Vec<ManagedWorktreeCreation>, Error> {
        Ok(self.core.snapshot())
    }

    pub async fn list_start_refs(
        &self,
        params: ListStartRefsParams,
    ) -> Result<Option<ManagedWorktreeStartRefs>, Error> {
        let project = require_project(self.core.options.repository.as_ref(), &params.project_id)?;
        let Some(primary) = project.primary_root().map(str::to_owned) else {
            return Ok(None);
        };
        self.core
            .options
            .git
            .list_start_refs(&primary)
            .await
            .map_err(|error| Error::new(error.message()))
    }

    pub async fn is_worktree_available(
        &self,
        params: IsWorktreeAvailableParams,
    ) -> Result<bool, Error> {
        let resolved = self
            .core
            .options
            .git
            .resolve_managed_worktree(&params.worktree_root)
            .await
            .map_err(|error| Error::new(error.message()))?;
        Ok(resolved.is_some())
    }

    pub async fn supports_worktree_cwd(
        &self,
        params: SupportsWorktreeCwdParams,
    ) -> Result<bool, Error> {
        let target = ManagedWorktreeWorkspace {
            workspace_path: params.workspace_path,
            workspace_identity: params.workspace_identity,
        };
        self.core.options.agent.supports_worktree_cwd(&target).await
    }

    /// Reports current activity state (diagnostics/tests): same data sent to
    /// `reportActivity`.
    pub fn activity_snapshot(&self) -> Vec<ManagedWorktreeActivity> {
        let state = self.core.lock_state();
        let mut activities = Vec::new();
        for entry in &state.creations {
            if entry.record.phase != ManagedWorktreeCreationPhase::Failed {
                activities.push(ManagedWorktreeActivity {
                    kind: ManagedWorktreeActivityKind::WorktreeCreating,
                    path: entry
                        .record
                        .worktree_path
                        .clone()
                        .unwrap_or_else(|| entry.record.workspace_path.clone()),
                });
            }
        }
        for (path, removal) in &state.removals {
            if removal.is_removing() {
                activities.push(ManagedWorktreeActivity {
                    kind: ManagedWorktreeActivityKind::WorktreeRemoving,
                    path: path.clone(),
                });
            }
        }
        activities
    }
}

async fn start_new_task_now(
    core: &Arc<WorktreeCore>,
    params: StartNewTaskParams,
) -> Result<StartManagedWorktreeCreationResult, Error> {
    let envelope = params.envelope.clone();
    let payload = envelope.get("payload");
    let first_input = payload.and_then(|payload| payload.get("firstInput"));
    let is_create_session = envelope.get("type").and_then(Json::as_str) == Some("createSession");
    let has_first_input = first_input.is_some_and(is_js_truthy);
    if !is_create_session || !has_first_input {
        return Err(Error::new("worktree.invalid-command"));
    }
    let Some(command_id) = envelope_command_id(&envelope) else {
        return Err(Error::new("worktree.invalid-command"));
    };
    let project = require_project(core.options.repository.as_ref(), &params.project_id)?;
    let Some(primary) = project.primary_root().map(str::to_owned) else {
        return Err(Error::new("worktree.not-primary-root"));
    };
    if !is_same_path(Path::new(&primary), Path::new(&params.workspace_path)) {
        return Err(Error::new("worktree.not-primary-root"));
    }
    let workspace_identity =
        workspace_identity_field(&params.workspace_path, params.workspace_identity.as_deref());
    let supports = core
        .options
        .agent
        .supports_worktree_cwd(&ManagedWorktreeWorkspace {
            workspace_path: params.workspace_path.clone(),
            workspace_identity: params.workspace_identity.clone(),
        })
        .await?;
    if !supports {
        return Ok(StartManagedWorktreeCreationResult::failure(
            ManagedWorktreeErrorCode::UnsupportedAgent,
        ));
    }
    let prompt_text = first_input
        .and_then(|first_input| first_input.get("text"))
        .and_then(Json::as_str)
        .unwrap_or_default()
        .to_owned();
    let session_id = payload_session_id(&envelope).unwrap_or_else(new_session_id);
    let state = CreationState {
        record: ManagedWorktreeCreation {
            id: new_command_id(),
            kind: ManagedWorktreeCreationKind::NewTask,
            project_id: params.project_id.clone(),
            workspace_path: params.workspace_path.clone(),
            workspace_identity,
            phase: ManagedWorktreeCreationPhase::Creating,
            start_ref: params.start_ref.clone(),
            worktree_path: None,
            output: String::new(),
            error: None,
            prompt_text: Some(prompt_text),
            parent_session_id: None,
            created_at: (core.options.now)(),
        },
        envelope,
        original_command_id: command_id.clone(),
        envelope_session_id: None,
        source_path: params.workspace_path,
        created: None,
        session_id,
        sent_command: None,
        command_id,
        local_mode: false,
        running: false,
    };
    Ok(begin(core, state))
}

async fn fork_to_worktree_now(
    core: &Arc<WorktreeCore>,
    params: ForkToWorktreeParams,
) -> Result<StartManagedWorktreeCreationResult, Error> {
    let envelope = params.envelope.clone();
    let is_fork = envelope.get("type").and_then(Json::as_str) == Some("forkAssistant");
    let fork_session_id = envelope_session_id(&envelope);
    if !is_fork || fork_session_id.is_none() {
        return Err(Error::new("worktree.invalid-command"));
    }
    let Some(command_id) = envelope_command_id(&envelope) else {
        return Err(Error::new("worktree.invalid-command"));
    };
    let fork_session_id = fork_session_id.unwrap_or_default();
    let workspace_identity =
        workspace_identity_field(&params.workspace_path, params.workspace_identity.as_deref());
    let supports = core
        .options
        .agent
        .supports_worktree_cwd(&ManagedWorktreeWorkspace {
            workspace_path: params.workspace_path.clone(),
            workspace_identity: params.workspace_identity.clone(),
        })
        .await?;
    if !supports {
        return Ok(StartManagedWorktreeCreationResult::failure(
            ManagedWorktreeErrorCode::UnsupportedAgent,
        ));
    }
    // Parent cwd and project come from tasks-index, never from the UI payload.
    let parent = core
        .options
        .repository
        .resolve_session_directories(&WorktreeTaskRef {
            workspace_path: params.workspace_path.clone(),
            workspace_identity: workspace_identity.clone(),
            task_id: fork_session_id.clone(),
        })?;
    let Some(project_id) = parent.project_id.clone() else {
        return Err(Error::new("worktree.requires-project"));
    };
    let source_path = parent.cwd.unwrap_or(parent.workspace_path);
    let state = CreationState {
        record: ManagedWorktreeCreation {
            id: new_command_id(),
            kind: ManagedWorktreeCreationKind::Fork,
            project_id,
            workspace_path: params.workspace_path.clone(),
            workspace_identity,
            phase: ManagedWorktreeCreationPhase::Creating,
            start_ref: None,
            worktree_path: None,
            output: String::new(),
            error: None,
            prompt_text: None,
            parent_session_id: Some(fork_session_id.clone()),
            created_at: (core.options.now)(),
        },
        envelope,
        original_command_id: command_id.clone(),
        envelope_session_id: Some(fork_session_id),
        source_path,
        created: None,
        session_id: new_session_id(),
        sent_command: None,
        command_id,
        local_mode: false,
        running: false,
    };
    Ok(begin(core, state))
}
