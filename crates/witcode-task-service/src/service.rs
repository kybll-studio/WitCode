//! Core state, options and shared helpers for [`WitCodeTaskService`].
//!
//! The service wires together:
//! - `tasks-index.sqlite` ([`TaskIndexStore`]) for task organization state,
//! - the shared `witcode-session` SQLite database ([`SessionAuxStore`]) for
//!   messages, usage and auxiliary tables,
//! - `witcode-session` ([`WitCodeSessionService`]) for session protocol snapshots,
//! - `witcode-host` ([`WorkspaceAgentRuntime`]) for real streamed agent turns,
//! - `witcode-v4`'s shared [`InMemoryRuntime`] for conversation command routing,
//! - fail-closed permissions through [`ManualPermissionBroker`].

use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, Weak};

use serde_json::{json, Map, Value as Json};
use sha2::{Digest, Sha256};
use witcode_agent::cancel::CancelToken;
use witcode_agent::error::CoreError;
use witcode_agent::BoxFuture as AgentBoxFuture;
use witcode_host::{
    AgentProviderRequest, AgentProviderResolver, AgentRuntimeUpdate, AgentRuntimeUpdateListener,
    ElicitationBroker, HostServices, PendingElicitation, ResolvedAgentProvider,
    RuntimeProviderResolver, WorkspaceAgentRuntime, WorkspaceAgentRuntimeOptions,
};
use witcode_project::LocalProjectDataPort;
use witcode_rpc::Error;
use witcode_session::v4_bridge::InMemoryV4Bridge;
use witcode_session::{WitCodeSessionService, WitCodeSessionServiceOptions};
use witcode_storage::paths::WitcodePaths;
use witcode_storage::sqlite::project_identity::resolve_workspace_key;
use witcode_tools::{ManualPermissionBroker, PermissionBroker};
use witcode_v4::runtime::InMemoryRuntime;

use crate::events::EventHub;
use crate::session_aux::{GoalRecord, SessionAuxStore};
use crate::task_index::TaskIndexStore;
use crate::wire::{
    format_model_picker_value, from_witcode_session_mode, parse_model_picker_value,
    settings_to_config_options,
};

// ---------------------------------------------------------------------------
// Injectable extension ports (bots / session mailbox)
// ---------------------------------------------------------------------------

/// Transport used by `deliverSessionMessage` to hand a mailbox message to the
/// local session runtime. Without an injected transport the method fails
/// explicitly instead of pretending success.
pub trait SessionMessageDeliveryPort: Send + Sync {
    fn deliver<'a>(&'a self, request: &'a Json) -> AgentBoxFuture<'a, Result<Json, String>>;
}

/// Uploads `submitBotGroupInput` attachments before the V4 `sendText` command
/// is dispatched. Without an injected uploader, attachments are rejected
/// explicitly instead of being silently dropped.
pub trait BotAttachmentUploader: Send + Sync {
    fn upload<'a>(
        &'a self,
        attachment: &'a Json,
        source: &'a Json,
    ) -> AgentBoxFuture<'a, Result<Json, String>>;
}

/// Fail-closed resolver used when no provider runtime/resolver is supplied.
pub(crate) struct UnconfiguredProviderResolver;

impl AgentProviderResolver for UnconfiguredProviderResolver {
    fn resolve<'a>(
        &'a self,
        _request: &'a AgentProviderRequest,
    ) -> AgentBoxFuture<'a, Result<ResolvedAgentProvider, CoreError>> {
        Box::pin(async move {
            Err(CoreError::configuration(
                "No provider runtime configured for witcode-task agent execution",
            ))
        })
    }
}

// ---------------------------------------------------------------------------
// Options
// ---------------------------------------------------------------------------

/// Construction options for [`WitCodeTaskService`].
pub struct WitCodeTaskServiceOptions {
    /// Storage path oracle (tasks-index, session DB, legacy snapshots, logs).
    pub paths: WitcodePaths,
    /// Optional fully wired host services (provider runtime, session service,
    /// shared V4 runtime). Used as fallback for the individual overrides below.
    pub host_services: Option<Arc<HostServices>>,
    /// Injectable provider resolver for the agent runtime.
    pub provider_resolver: Option<Arc<dyn AgentProviderResolver>>,
    /// Injectable permission broker. Defaults to a fail-closed
    /// [`ManualPermissionBroker`] resolved via `respondPermission`.
    pub permission_broker: Option<Arc<dyn PermissionBroker>>,
    /// Injectable manual permission broker shared with `respondPermission`.
    pub manual_permission_broker: Option<Arc<ManualPermissionBroker>>,
    /// Pre-built [`WorkspaceAgentRuntime`] (must share the same V4 runtime when
    /// combined with a custom session service).
    pub agent_runtime: Option<Arc<WorkspaceAgentRuntime>>,
    /// Pre-built `witcode-session` service.
    pub session_service: Option<Arc<WitCodeSessionService>>,
    /// Shared V4 conversation runtime.
    pub v4_runtime: Option<Arc<InMemoryRuntime>>,
    /// Explicit session SQLite database path override.
    pub session_db_path: Option<PathBuf>,
    /// Optional provider model catalog for `witcode-session` settings.
    pub model_catalog: Option<Arc<dyn witcode_session::ModelCatalog>>,
    /// Override Claude Code projects roots (tests). Defaults to
    /// `~/.claude/projects` candidates.
    pub claude_projects_roots: Option<Vec<PathBuf>>,
    /// Override model-io trajectory directories (tests).
    pub model_io_dirs: Option<Vec<PathBuf>>,
    /// Permission wait timeout for the agent runtime (ms).
    pub permission_timeout_ms: Option<u64>,
    /// Max agent steps per turn.
    pub max_steps: Option<u32>,
    /// Bot/session mailbox delivery transport.
    pub bot_message_transport: Option<Arc<dyn SessionMessageDeliveryPort>>,
    /// Bot attachment uploader.
    pub bot_attachment_uploader: Option<Arc<dyn BotAttachmentUploader>>,
}

impl WitCodeTaskServiceOptions {
    pub fn new(paths: WitcodePaths) -> Self {
        Self {
            paths,
            host_services: None,
            provider_resolver: None,
            permission_broker: None,
            manual_permission_broker: None,
            agent_runtime: None,
            session_service: None,
            v4_runtime: None,
            session_db_path: None,
            model_catalog: None,
            claude_projects_roots: None,
            model_io_dirs: None,
            permission_timeout_ms: None,
            max_steps: None,
            bot_message_transport: None,
            bot_attachment_uploader: None,
        }
    }
}

// ---------------------------------------------------------------------------
// Runtime state types
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub(crate) struct TaskTarget {
    pub task_id: String,
    pub workspace_path: String,
    pub workspace_identity: Option<String>,
    pub trace_id: Option<String>,
    pub cron_automation_id: Option<String>,
    pub off_peak_task_id: Option<String>,
    pub remote_session_id: Option<String>,
}

impl TaskTarget {
    pub(crate) fn new(
        task_id: impl Into<String>,
        workspace_path: impl Into<String>,
        workspace_identity: Option<String>,
    ) -> Self {
        Self {
            task_id: task_id.into(),
            workspace_path: workspace_path.into(),
            workspace_identity,
            trace_id: None,
            cron_automation_id: None,
            off_peak_task_id: None,
            remote_session_id: None,
        }
    }

    pub(crate) fn workspace_key(&self) -> String {
        resolve_workspace_key(&self.workspace_path, self.workspace_identity.as_deref())
    }

    pub(crate) fn task_key(&self) -> String {
        format!("{}\u{0}{}", self.workspace_key(), self.task_id)
    }

    pub(crate) fn trace_id_or_default(&self) -> String {
        self.trace_id
            .clone()
            .filter(|value| !value.trim().is_empty())
            .unwrap_or_else(|| format!("witcode-{}", self.task_id))
    }

    pub(crate) fn session_target_json(&self) -> Map<String, Json> {
        let mut map = Map::new();
        map.insert(
            "workspacePath".to_string(),
            Json::String(self.workspace_path.clone()),
        );
        if let Some(identity) = &self.workspace_identity {
            map.insert(
                "workspaceIdentity".to_string(),
                Json::String(identity.clone()),
            );
        }
        map.insert("sessionId".to_string(), Json::String(self.task_id.clone()));
        map
    }
}

#[derive(Debug, Clone)]
pub(crate) struct TopicAdmission {
    pub version: u64,
    pub in_flight: usize,
}

#[derive(Debug, Clone)]
pub(crate) struct PendingInput {
    pub content: String,
    pub trace_id: String,
    pub input_id: String,
    pub attachments: Vec<Json>,
    pub runtime_command_id: Option<String>,
    pub model_selection: Option<Json>,
    pub mode: Option<String>,
    pub source_command_id: Option<String>,
    pub bot_group_source: Option<Json>,
}

#[derive(Debug)]
pub(crate) struct ActiveTurn {
    pub task_id: String,
    pub workspace_key: String,
    pub trace_id: String,
    pub input_id: String,
    pub cancel: CancelToken,
    pub stopped: bool,
    pub current_assistant_message_id: Option<String>,
    pub tool_names: HashMap<String, String>,
    pub source_command_id: Option<String>,
    pub provider_id: Option<String>,
    pub model_id: Option<String>,
    pub mode: Option<String>,
    pub started_at: i64,
    pub terminal_waiters: Vec<tokio::sync::oneshot::Sender<Json>>,
}

#[derive(Default)]
pub(crate) struct RuntimeState {
    pub targets: HashMap<String, TaskTarget>,
    pub runtime_commands: HashMap<String, Vec<Json>>,
    pub active_turns: HashMap<String, ActiveTurn>,
    pub pending_inputs: HashMap<String, VecDeque<PendingInput>>,
    pub prepared_workspaces: HashMap<String, Json>,
    pub runtime_epochs: HashMap<String, u64>,
    pub topic_admissions: HashMap<String, TopicAdmission>,
    pub active_prompt_input_ids: HashMap<String, String>,
    pub pending_permissions: HashMap<String, Vec<Json>>,
    pub refs: HashMap<String, Json>,
}

// ---------------------------------------------------------------------------
// Inner
// ---------------------------------------------------------------------------

pub(crate) struct Inner {
    pub paths: WitcodePaths,
    pub v4: Arc<InMemoryRuntime>,
    pub session_service: Arc<WitCodeSessionService>,
    pub agent: Arc<WorkspaceAgentRuntime>,
    pub provider_resolver: Arc<dyn AgentProviderResolver>,
    pub manual_broker: Arc<ManualPermissionBroker>,
    /// Shared `AskUserQuestion` registry (same instance as the agent runtime's
    /// tool port). `respondElicitation` resolves answers here.
    pub elicitation: Arc<ElicitationBroker>,
    pub tasks: Mutex<TaskIndexStore>,
    pub aux: Mutex<SessionAuxStore>,
    pub hub: EventHub,
    pub state: Mutex<RuntimeState>,
    pub claude_projects_roots: Option<Vec<PathBuf>>,
    pub model_io_dirs: Option<Vec<PathBuf>>,
    pub bot_message_transport: Option<Arc<dyn SessionMessageDeliveryPort>>,
    pub bot_attachment_uploader: Option<Arc<dyn BotAttachmentUploader>>,
    pub agent_listener_id: AtomicU64,
    pub _host_services: Option<Arc<HostServices>>,
}

pub(crate) fn lock_unpoisoned<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

impl Inner {
    pub(crate) fn new(options: WitCodeTaskServiceOptions) -> Result<Arc<Self>, Error> {
        let paths = options.paths.clone();
        let host = options.host_services.clone();
        let v4 = options
            .v4_runtime
            .clone()
            .or_else(|| host.as_ref().map(|host| host.v4_runtime.clone()))
            .unwrap_or_else(|| Arc::new(InMemoryRuntime::with_defaults()));
        let session_db_path = options
            .session_db_path
            .clone()
            .unwrap_or_else(|| paths.session_db_path());
        let tasks = TaskIndexStore::open(&paths.tasks_index_db_path())?;
        let aux = SessionAuxStore::open(&session_db_path)?;
        let session_service = match options
            .session_service
            .clone()
            .or_else(|| host.as_ref().map(|host| host.session_service.clone()))
        {
            Some(service) => service,
            None => {
                let mut session_options = WitCodeSessionServiceOptions::new(paths.clone());
                session_options.session_db_path = Some(session_db_path.clone());
                session_options.v4_bridge =
                    Some(Arc::new(InMemoryV4Bridge::with_runtime(v4.clone())));
                session_options.model_catalog = options.model_catalog.clone();
                Arc::new(WitCodeSessionService::new(session_options))
            }
        };
        let resolver: Arc<dyn AgentProviderResolver> =
            if let Some(resolver) = options.provider_resolver.clone() {
                resolver
            } else if let Some(host) = &host {
                Arc::new(RuntimeProviderResolver::new(host.provider_runtime.clone()))
            } else {
                Arc::new(UnconfiguredProviderResolver)
            };
        let manual_broker = options
            .manual_permission_broker
            .clone()
            .unwrap_or_else(|| Arc::new(ManualPermissionBroker::new(Default::default())));
        let broker: Arc<dyn PermissionBroker> = match options.permission_broker.clone() {
            Some(broker) => broker,
            None => manual_broker.clone(),
        };
        let agent = match options.agent_runtime.clone() {
            Some(agent) => agent,
            None => {
                let mut agent_options = WorkspaceAgentRuntimeOptions::new(
                    paths.clone(),
                    v4.clone(),
                    resolver.clone(),
                    broker,
                );
                if let Some(max_steps) = options.max_steps {
                    agent_options.max_steps = max_steps;
                }
                if let Some(timeout) = options.permission_timeout_ms {
                    agent_options.permission_timeout_ms = Some(timeout);
                }
                WorkspaceAgentRuntime::new(agent_options).map_err(|error| {
                    Error::new(format!(
                        "WorkspaceAgentRuntime initialization failed: {error}"
                    ))
                })?
            }
        };
        // The tool port, `respondElicitation`, and the pending snapshot must
        // all observe the exact broker the agent runtime hands to
        // `AskUserQuestion`.
        let elicitation = agent.elicitation_broker().clone();
        let inner = Arc::new(Self {
            paths,
            v4,
            session_service,
            agent,
            provider_resolver: resolver.clone(),
            manual_broker,
            elicitation,
            tasks: Mutex::new(tasks),
            aux: Mutex::new(aux),
            hub: EventHub::new(),
            state: Mutex::new(RuntimeState::default()),
            claude_projects_roots: options.claude_projects_roots.clone(),
            model_io_dirs: options.model_io_dirs.clone(),
            bot_message_transport: options.bot_message_transport.clone(),
            bot_attachment_uploader: options.bot_attachment_uploader.clone(),
            agent_listener_id: AtomicU64::new(0),
            _host_services: host,
        });
        let weak: Weak<Self> = Arc::downgrade(&inner);
        let listener: AgentRuntimeUpdateListener = Arc::new(move |update: &AgentRuntimeUpdate| {
            if let Some(inner) = weak.upgrade() {
                inner.handle_agent_update(update);
            }
        });
        let listener_id = inner.agent.subscribe_updates(listener);
        inner.agent_listener_id.store(listener_id, Ordering::SeqCst);
        Ok(inner)
    }

    // ---- workspace / target helpers ------------------------------------

    pub(crate) fn resolve_workspace_key_value(
        &self,
        workspace_path: &str,
        workspace_identity: Option<&str>,
    ) -> String {
        resolve_workspace_key(workspace_path, workspace_identity)
    }

    pub(crate) fn remember_target(&self, target: &TaskTarget) {
        let mut state = lock_unpoisoned(&self.state);
        let mut merged = target.clone();
        if let Some(existing) = state.targets.get(&target.task_id) {
            if merged.remote_session_id.is_none() {
                merged.remote_session_id = existing.remote_session_id.clone();
            }
            if merged.cron_automation_id.is_none() {
                merged.cron_automation_id = existing.cron_automation_id.clone();
            }
            if merged.off_peak_task_id.is_none() {
                merged.off_peak_task_id = existing.off_peak_task_id.clone();
            }
            if merged.trace_id.is_none() {
                merged.trace_id = existing.trace_id.clone();
            }
        }
        state.targets.insert(target.task_id.clone(), merged);
    }

    /// Upstream `rememberIndexedTaskMeta`: the task index meta is authoritative
    /// for workspace binding and automation attribution (including clearing).
    pub(crate) fn remember_indexed_task_meta(&self, meta: &Json) {
        let Some(task_id) = meta.get("taskId").and_then(Json::as_str) else {
            return;
        };
        let Some(workspace_path) = meta.get("workspacePath").and_then(Json::as_str) else {
            return;
        };
        let workspace_identity = meta
            .get("workspaceIdentity")
            .and_then(Json::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string);
        let mut state = lock_unpoisoned(&self.state);
        let existing = state.targets.get(task_id).cloned();
        let target = TaskTarget {
            task_id: task_id.to_string(),
            workspace_path: workspace_path.to_string(),
            workspace_identity,
            trace_id: meta
                .get("traceId")
                .and_then(Json::as_str)
                .map(str::to_string)
                .or_else(|| existing.as_ref().and_then(|value| value.trace_id.clone())),
            cron_automation_id: meta
                .get("cronAutomationId")
                .and_then(Json::as_str)
                .map(str::to_string),
            off_peak_task_id: meta
                .get("offPeakTaskId")
                .and_then(Json::as_str)
                .map(str::to_string),
            remote_session_id: existing.and_then(|value| value.remote_session_id),
        };
        state.targets.insert(task_id.to_string(), target);
    }

    pub(crate) fn target_from_meta(meta: &Json) -> Option<TaskTarget> {
        let task_id = meta.get("taskId").and_then(Json::as_str)?.to_string();
        let workspace_path = meta
            .get("workspacePath")
            .and_then(Json::as_str)?
            .to_string();
        let workspace_identity = meta
            .get("workspaceIdentity")
            .and_then(Json::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string);
        Some(TaskTarget {
            task_id,
            workspace_path,
            workspace_identity,
            trace_id: meta
                .get("traceId")
                .and_then(Json::as_str)
                .map(str::to_string),
            cron_automation_id: meta
                .get("cronAutomationId")
                .and_then(Json::as_str)
                .map(str::to_string),
            off_peak_task_id: meta
                .get("offPeakTaskId")
                .and_then(Json::as_str)
                .map(str::to_string),
            remote_session_id: None,
        })
    }

    fn enrich_target_from_meta(&self, target: &mut TaskTarget) {
        let meta = {
            let ws_key = target.workspace_key();
            lock_unpoisoned(&self.tasks)
                .get_task_meta(&ws_key, &target.task_id)
                .ok()
                .flatten()
        };
        if let Some(meta) = meta {
            if target.trace_id.is_none() {
                target.trace_id = meta
                    .get("traceId")
                    .and_then(Json::as_str)
                    .map(str::to_string);
            }
            if target.cron_automation_id.is_none() {
                target.cron_automation_id = meta
                    .get("cronAutomationId")
                    .and_then(Json::as_str)
                    .map(str::to_string);
            }
            if target.off_peak_task_id.is_none() {
                target.off_peak_task_id = meta
                    .get("offPeakTaskId")
                    .and_then(Json::as_str)
                    .map(str::to_string);
            }
        }
    }

    /// Resolves the task target from explicit workspace params and/or the
    /// remembered target registry, falling back to a unique tasks-index row.
    pub(crate) fn resolve_target(
        &self,
        task_id: &str,
        workspace_path: Option<&str>,
        workspace_identity: Option<&str>,
    ) -> Result<TaskTarget, Error> {
        let stored = lock_unpoisoned(&self.state).targets.get(task_id).cloned();
        if let Some(workspace_path) = workspace_path {
            let workspace_identity = workspace_identity.map(str::to_string).or_else(|| {
                stored
                    .as_ref()
                    .filter(|stored| stored.workspace_path == workspace_path)
                    .and_then(|stored| stored.workspace_identity.clone())
            });
            let mut target = TaskTarget {
                task_id: task_id.to_string(),
                workspace_path: workspace_path.to_string(),
                workspace_identity,
                trace_id: None,
                cron_automation_id: None,
                off_peak_task_id: None,
                remote_session_id: None,
            };
            if let Some(stored) = &stored {
                if stored.workspace_key() == target.workspace_key() {
                    target.trace_id = stored.trace_id.clone();
                    target.cron_automation_id = stored.cron_automation_id.clone();
                    target.off_peak_task_id = stored.off_peak_task_id.clone();
                    target.remote_session_id = stored.remote_session_id.clone();
                }
            }
            self.enrich_target_from_meta(&mut target);
            self.remember_target(&target);
            return Ok(target);
        }
        if let Some(stored) = stored {
            return Ok(stored);
        }
        let found = {
            lock_unpoisoned(&self.tasks)
                .find_unique_task_meta(task_id)
                .ok()
                .flatten()
        };
        if let Some((_, meta)) = found {
            if let Some(target) = Self::target_from_meta(&meta) {
                self.remember_target(&target);
                return Ok(target);
            }
        }
        Err(Error::new(format!(
            "WitCode session target is not loaded: {task_id}"
        )))
    }

    // ---- event helpers -------------------------------------------------

    pub(crate) fn emit_workspace_config(&self, target: &TaskTarget, settings: &Json) {
        let mut event = Map::new();
        event.insert(
            "type".to_string(),
            Json::String("workspace_config_options_update".to_string()),
        );
        event.insert(
            "workspacePath".to_string(),
            Json::String(target.workspace_path.clone()),
        );
        if let Some(identity) = &target.workspace_identity {
            event.insert(
                "workspaceIdentity".to_string(),
                Json::String(identity.clone()),
            );
        }
        event.insert(
            "configOptions".to_string(),
            settings_to_config_options(settings),
        );
        self.hub
            .emit_workspace(&target.workspace_key(), &Json::Object(event));
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn emit_workspace_task_list_changed(
        &self,
        workspace_path: &str,
        workspace_identity: Option<&str>,
        task_id: Option<&str>,
        reason: &str,
        task_meta: Option<&Json>,
        unread_signal: Option<&str>,
    ) {
        let mut event = Map::new();
        event.insert(
            "type".to_string(),
            Json::String("workspace_task_list_changed".to_string()),
        );
        event.insert(
            "workspacePath".to_string(),
            Json::String(workspace_path.to_string()),
        );
        if let Some(identity) = workspace_identity.filter(|value| !value.trim().is_empty()) {
            event.insert(
                "workspaceIdentity".to_string(),
                Json::String(identity.to_string()),
            );
        }
        if let Some(task_id) = task_id {
            event.insert("taskId".to_string(), Json::String(task_id.to_string()));
        }
        event.insert("reason".to_string(), Json::String(reason.to_string()));
        if let Some(meta) = task_meta {
            event.insert("taskMeta".to_string(), meta.clone());
        }
        if let Some(signal) = unread_signal {
            event.insert("unreadSignal".to_string(), Json::String(signal.to_string()));
        }
        let ws_key = resolve_workspace_key(workspace_path, workspace_identity);
        self.hub.emit_workspace(&ws_key, &Json::Object(event));
    }

    pub(crate) fn emit_stream_event(&self, target: &TaskTarget, event: &Json) {
        self.hub.emit_task_scoped(&target.task_key(), event);
        self.hub.emit_global_task(&target.task_id, event);
    }

    pub(crate) fn emit_terminal_outcome(
        &self,
        task_id: &str,
        input_id: Option<&str>,
        outcome: &str,
        error: Option<&Json>,
    ) {
        let mut event = Map::new();
        event.insert("taskId".to_string(), Json::String(task_id.to_string()));
        if let Some(input_id) = input_id.filter(|value| !value.is_empty()) {
            event.insert("inputId".to_string(), Json::String(input_id.to_string()));
        }
        event.insert("outcome".to_string(), Json::String(outcome.to_string()));
        if let Some(error) = error.filter(|value| !value.is_null()) {
            let message = match error {
                Json::String(text) => text.clone(),
                other => other
                    .get("message")
                    .and_then(Json::as_str)
                    .unwrap_or("task failed")
                    .to_string(),
            };
            event.insert("error".to_string(), Json::String(message));
        }
        self.hub.emit_terminal(task_id, &Json::Object(event));
    }

    pub(crate) fn emit_ready(&self, task_id: &str, reason: &str) {
        self.hub
            .emit_ready(task_id, &json!({ "taskId": task_id, "reason": reason }));
    }

    pub(crate) fn emit_error_event(
        &self,
        code: &str,
        message: &str,
        trace_id: Option<&str>,
        task_id: Option<&str>,
    ) {
        let mut event = Map::new();
        event.insert("code".to_string(), Json::String(code.to_string()));
        event.insert("message".to_string(), Json::String(message.to_string()));
        if let Some(trace_id) = trace_id.filter(|value| !value.is_empty()) {
            event.insert("traceId".to_string(), Json::String(trace_id.to_string()));
        }
        if let Some(task_id) = task_id.filter(|value| !value.is_empty()) {
            event.insert("taskId".to_string(), Json::String(task_id.to_string()));
        }
        self.hub.emit_error(&Json::Object(event));
    }

    pub(crate) fn emit_task_snapshot_updated(
        &self,
        target: &TaskTarget,
        trace_id: &str,
        reason: Option<&str>,
        event_id: Option<&str>,
    ) {
        let mut event = Map::new();
        event.insert(
            "type".to_string(),
            Json::String("task_snapshot_updated".to_string()),
        );
        event.insert(
            "workspacePath".to_string(),
            Json::String(target.workspace_path.clone()),
        );
        if let Some(identity) = &target.workspace_identity {
            event.insert(
                "workspaceIdentity".to_string(),
                Json::String(identity.clone()),
            );
        }
        event.insert(
            "workspaceKey".to_string(),
            Json::String(target.workspace_key()),
        );
        event.insert("taskId".to_string(), Json::String(target.task_id.clone()));
        event.insert("traceId".to_string(), Json::String(trace_id.to_string()));
        if let Some(reason) = reason {
            event.insert("reason".to_string(), Json::String(reason.to_string()));
        }
        if let Some(event_id) = event_id {
            event.insert("eventId".to_string(), Json::String(event_id.to_string()));
        }
        self.emit_stream_event(target, &Json::Object(event));
    }

    pub(crate) fn emit_runtime_command_snapshot_updated(
        &self,
        target: &TaskTarget,
        trace_id: &str,
    ) {
        self.emit_task_snapshot_updated(target, trace_id, Some("task_status_changed"), None);
    }

    // ---- session snapshot helpers --------------------------------------

    pub(crate) fn is_session_missing_error(error: &Error) -> bool {
        let message = error.message().to_lowercase();
        message.contains("session not found:")
            || message.contains("session is not active:")
            || message.contains("session is not available:")
    }

    /// Upstream `resumeSnapshot`: resumes the persisted session via
    /// `witcode-session`, promoting a deferred draft first when needed.
    pub(crate) async fn resume_snapshot_for(
        &self,
        target: &TaskTarget,
        model: Option<&Json>,
        thought_level: Option<&str>,
    ) -> Result<Json, Error> {
        self.remember_target(target);
        let mut params = target.session_target_json();
        if let Some(model) = model {
            params.insert("model".to_string(), model.clone());
        }
        if let Some(thought_level) = thought_level
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            params.insert(
                "thoughtLevel".to_string(),
                Json::String(thought_level.to_string()),
            );
        }
        let params_json = Json::Object(params.clone());
        match self.session_service.resume_session(&params_json).await {
            Ok(snapshot) => Ok(snapshot),
            Err(error) if Self::is_session_missing_error(&error) => {
                // A deferred draft lives only in memory; promote it then resume.
                let promote_params = Json::Object(target.session_target_json());
                let _ = self
                    .session_service
                    .promote_deferred_draft_session(&promote_params)
                    .await;
                self.session_service.resume_session(&params_json).await
            }
            Err(error) => Err(error),
        }
    }

    /// Builds meta JSON from a `witcode-session` snapshot (upstream `snapshotToMeta`).
    pub(crate) fn meta_from_snapshot(snapshot: &Json) -> Option<Map<String, Json>> {
        let session = snapshot.get("session")?.as_object()?;
        let settings = snapshot.get("settings");
        let task_id = session.get("sessionId")?.as_str()?.to_string();
        let workspace = session.get("workspace")?.as_object()?;
        let workspace_path = workspace.get("workspacePath")?.as_str()?.to_string();
        let workspace_identity = workspace
            .get("workspaceIdentity")
            .and_then(Json::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string);
        let trace_id = session
            .get("traceId")
            .and_then(Json::as_str)
            .map(str::to_string)
            .unwrap_or_else(|| format!("witcode-{task_id}"));
        let mut title = session
            .get("title")
            .and_then(Json::as_str)
            .unwrap_or("")
            .to_string();
        if title.trim().is_empty() || title == "New session" {
            if let Some(derived) = Self::derive_title_from_protocol_messages(snapshot) {
                title = derived;
            }
        }
        let mode = from_witcode_session_mode(
            session
                .get("mode")
                .and_then(Json::as_str)
                .unwrap_or("build"),
        );
        let model = settings
            .and_then(|settings| settings.get("model"))
            .and_then(|model| model.get("current"))
            .filter(|value| !value.is_null())
            .and_then(|current| {
                let picker = format_model_picker_value(Some(current));
                if picker.is_empty() {
                    None
                } else {
                    Some(picker)
                }
            });
        let thought_level = settings
            .and_then(|settings| settings.get("thoughtLevel"))
            .and_then(|thought| thought.get("current"))
            .and_then(Json::as_str)
            .map(str::to_string);
        let status = match session.get("status").and_then(Json::as_str) {
            Some("running") => "running",
            Some("error") => "error",
            _ => "completed",
        };
        let mut meta = Map::new();
        meta.insert("taskId".to_string(), Json::String(task_id));
        meta.insert("traceId".to_string(), Json::String(trace_id));
        meta.insert("title".to_string(), Json::String(title));
        meta.insert("workspacePath".to_string(), Json::String(workspace_path));
        if let Some(identity) = workspace_identity {
            meta.insert("workspaceIdentity".to_string(), Json::String(identity));
        }
        meta.insert(
            "createdAt".to_string(),
            session.get("createdAt").cloned().unwrap_or(json!(0)),
        );
        meta.insert(
            "updatedAt".to_string(),
            session.get("updatedAt").cloned().unwrap_or(json!(0)),
        );
        meta.insert("mode".to_string(), Json::String(mode));
        if let Some(model) = model {
            meta.insert("model".to_string(), Json::String(model));
        }
        if let Some(thought_level) = thought_level {
            meta.insert("thoughtLevel".to_string(), Json::String(thought_level));
        }
        meta.insert("provider".to_string(), Json::String("glm".to_string()));
        meta.insert("status".to_string(), Json::String(status.to_string()));
        if let Some(last_error) = snapshot
            .get("projection")
            .and_then(|projection| projection.get("lastError"))
            .filter(|value| !value.is_null())
        {
            meta.insert("lastError".to_string(), last_error.clone());
        }
        if let Some(target) = snapshot
            .get("projection")
            .and_then(|projection| projection.get("target"))
        {
            meta.insert("target".to_string(), target.clone());
        }
        Some(meta)
    }

    fn derive_title_from_protocol_messages(snapshot: &Json) -> Option<String> {
        let messages = snapshot.get("messages")?.as_array()?;
        for message in messages {
            let info = message.get("info")?;
            if info.get("role").and_then(Json::as_str) != Some("user") {
                continue;
            }
            let mut text = String::new();
            if let Some(parts) = message.get("parts").and_then(Json::as_array) {
                for part in parts {
                    if part.get("type").and_then(Json::as_str) == Some("text") {
                        if let Some(chunk) = part.get("text").and_then(Json::as_str) {
                            text.push_str(chunk);
                        }
                    }
                }
            }
            let trimmed = text.trim();
            if !trimmed.is_empty() {
                return Some(crate::wire::derive_session_title(trimmed, &[]));
            }
        }
        None
    }

    /// Upserts the session snapshot into `tasks-index.sqlite`, remembers the
    /// target, optionally broadcasts a workspace list change, and returns the
    /// indexed meta (with organization state preserved).
    pub(crate) fn sync_snapshot_to_index(
        &self,
        snapshot: &Json,
        broadcast_reason: Option<&str>,
    ) -> Result<Json, Error> {
        let mut meta_map = Self::meta_from_snapshot(snapshot)
            .ok_or_else(|| Error::new("Invalid session snapshot: missing session info"))?;
        let mut title_source = snapshot
            .get("session")
            .and_then(|session| session.get("titleSource"))
            .and_then(Json::as_str)
            .unwrap_or("first_input")
            .to_string();
        let incoming_title = meta_map
            .get("title")
            .and_then(Json::as_str)
            .unwrap_or("")
            .to_string();
        let existing_meta = {
            let ws_key = meta_map
                .get("workspacePath")
                .and_then(Json::as_str)
                .map(|path| {
                    let identity = meta_map.get("workspaceIdentity").and_then(Json::as_str);
                    resolve_workspace_key(path, identity)
                })
                .unwrap_or_default();
            let task_id = meta_map
                .get("taskId")
                .and_then(Json::as_str)
                .unwrap_or("")
                .to_string();
            if ws_key.is_empty() || task_id.is_empty() {
                None
            } else {
                lock_unpoisoned(&self.tasks)
                    .get_task_meta(&ws_key, &task_id)
                    .ok()
                    .flatten()
            }
        };
        if let Some(existing) = &existing_meta {
            if incoming_title.trim().is_empty() || incoming_title == "New session" {
                if let Some(existing_title) = existing
                    .get("title")
                    .and_then(Json::as_str)
                    .filter(|title| !title.trim().is_empty())
                {
                    meta_map.insert(
                        "title".to_string(),
                        Json::String(existing_title.to_string()),
                    );
                    let existing_custom = existing
                        .get("titleOverridden")
                        .and_then(Json::as_bool)
                        .unwrap_or(false);
                    title_source = if existing_custom {
                        "custom".to_string()
                    } else {
                        "first_input".to_string()
                    };
                }
            }
            let incoming_status = meta_map
                .get("status")
                .and_then(Json::as_str)
                .unwrap_or("completed")
                .to_string();
            if incoming_status == "completed" {
                let existing_status = existing.get("status").and_then(Json::as_str).unwrap_or("");
                if matches!(existing_status, "error" | "stopped" | "running") {
                    meta_map.insert(
                        "status".to_string(),
                        Json::String(existing_status.to_string()),
                    );
                    if let Some(last_error) = existing.get("lastError") {
                        meta_map.insert("lastError".to_string(), last_error.clone());
                    }
                }
            }
        }
        let meta_value = Json::Object(meta_map.clone());
        let indexed = {
            let mut tasks = lock_unpoisoned(&self.tasks);
            tasks.upsert_task_meta(&meta_value, &title_source, None)?
        };
        self.remember_indexed_task_meta(&indexed);
        if let Some(reason) = broadcast_reason {
            let workspace_path = indexed
                .get("workspacePath")
                .and_then(Json::as_str)
                .unwrap_or("")
                .to_string();
            let workspace_identity = indexed
                .get("workspaceIdentity")
                .and_then(Json::as_str)
                .map(str::to_string);
            let task_id = indexed.get("taskId").and_then(Json::as_str);
            self.emit_workspace_task_list_changed(
                &workspace_path,
                workspace_identity.as_deref(),
                task_id,
                reason,
                Some(&indexed),
                None,
            );
        }
        Ok(indexed)
    }

    /// Mirrors a native V4 agent session into `tasks-index.sqlite`.
    ///
    /// `witcode-agent` owns V4 conversation sessions while the project sidebar
    /// (`project.readTree`, `window-controller.listTaskList`) reads the task
    /// index. Without this row a promoted V4 session never appears in the
    /// sidebar and the UI's draft-promotion barrier waits forever.
    ///
    /// Callers must not invoke this for in-memory draft sessions; only the
    /// promoted session is mirrored so cancelled drafts never leak into the
    /// task list.
    pub(crate) fn sync_agent_session_task(&self, params: &Json) -> Result<Json, Error> {
        let object = params
            .as_object()
            .ok_or_else(|| Error::new("task sync params must be an object"))?;
        let required = |key: &str| -> Result<String, Error> {
            object
                .get(key)
                .and_then(Json::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_string)
                .ok_or_else(|| Error::new(format!("{key} must be a non-empty string")))
        };
        let session_id = required("sessionId")?;
        let workspace_path = required("workspacePath")?;
        let workspace_identity = object
            .get("workspaceIdentity")
            .and_then(Json::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string);
        let workspace_key = resolve_workspace_key(&workspace_path, workspace_identity.as_deref());

        let existing = lock_unpoisoned(&self.tasks)
            .get_task_meta(&workspace_key, &session_id)
            .ok()
            .flatten();
        let existing_title = existing
            .as_ref()
            .and_then(|meta| meta.get("title"))
            .and_then(Json::as_str)
            .unwrap_or("")
            .trim()
            .to_string();
        let existing_custom = existing
            .as_ref()
            .and_then(|meta| meta.get("titleOverridden"))
            .and_then(Json::as_bool)
            .unwrap_or(false);
        let explicit_title = object
            .get("title")
            .and_then(Json::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty());
        let text = object.get("text").and_then(Json::as_str).unwrap_or("");
        let (title, title_source) = if let Some(title) = explicit_title {
            (title.to_string(), "first_input")
        } else if existing_custom && !existing_title.is_empty() {
            (existing_title, "custom")
        } else if !existing_title.is_empty() && existing_title != "New session" {
            (existing_title, "first_input")
        } else {
            let derived = crate::wire::derive_session_title(text, &[]);
            if derived.is_empty() {
                ("New session".to_string(), "default")
            } else {
                (derived, "first_input")
            }
        };

        let now = crate::wire::now_ms();
        let created_at = existing
            .as_ref()
            .and_then(|meta| meta.get("createdAt"))
            .and_then(Json::as_i64)
            .or_else(|| object.get("createdAt").and_then(Json::as_i64))
            .unwrap_or(now);
        let updated_at = object
            .get("updatedAt")
            .and_then(Json::as_i64)
            .unwrap_or(now)
            .max(created_at);
        let status = object
            .get("status")
            .and_then(Json::as_str)
            .map(str::to_string)
            .or_else(|| {
                existing
                    .as_ref()
                    .and_then(|meta| meta.get("status"))
                    .and_then(Json::as_str)
                    .map(str::to_string)
            })
            .unwrap_or_else(|| "completed".to_string());
        let mode = object
            .get("mode")
            .and_then(Json::as_str)
            .map(from_witcode_session_mode)
            .or_else(|| {
                existing
                    .as_ref()
                    .and_then(|meta| meta.get("mode"))
                    .and_then(Json::as_str)
                    .map(str::to_string)
            })
            .unwrap_or_else(|| "build".to_string());
        let model = object
            .get("model")
            .and_then(Json::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string)
            .or_else(|| {
                existing
                    .as_ref()
                    .and_then(|meta| meta.get("model"))
                    .and_then(Json::as_str)
                    .map(str::to_string)
            });
        let thought_level = object
            .get("thoughtLevel")
            .and_then(Json::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string)
            .or_else(|| {
                existing
                    .as_ref()
                    .and_then(|meta| meta.get("thoughtLevel"))
                    .and_then(Json::as_str)
                    .map(str::to_string)
            });

        let mut meta = Map::new();
        meta.insert("taskId".to_string(), Json::String(session_id.clone()));
        meta.insert(
            "traceId".to_string(),
            Json::String(format!("witcode-{session_id}")),
        );
        meta.insert("title".to_string(), Json::String(title));
        meta.insert(
            "workspacePath".to_string(),
            Json::String(workspace_path.clone()),
        );
        if let Some(identity) = &workspace_identity {
            meta.insert(
                "workspaceIdentity".to_string(),
                Json::String(identity.clone()),
            );
        }
        meta.insert("createdAt".to_string(), Json::from(created_at));
        meta.insert("updatedAt".to_string(), Json::from(updated_at));
        meta.insert("mode".to_string(), Json::String(mode));
        if let Some(model) = model {
            meta.insert("model".to_string(), Json::String(model));
        }
        if let Some(thought_level) = thought_level {
            meta.insert("thoughtLevel".to_string(), Json::String(thought_level));
        }
        meta.insert("provider".to_string(), Json::String("glm".to_string()));
        meta.insert("status".to_string(), Json::String(status));
        meta.insert("cwd".to_string(), Json::String(workspace_path.clone()));

        let indexed = {
            let mut tasks = lock_unpoisoned(&self.tasks);
            tasks.upsert_task_meta(&Json::Object(meta), title_source, Some(text))?
        };
        self.remember_indexed_task_meta(&indexed);
        self.emit_workspace_task_list_changed(
            &workspace_path,
            workspace_identity.as_deref(),
            Some(&session_id),
            "task_meta_changed",
            Some(&indexed),
            None,
        );
        Ok(indexed)
    }

    pub(crate) fn update_indexed_presentation(
        &self,
        target: &TaskTarget,
        presentation: &Map<String, Json>,
        searchable_text: Option<&str>,
    ) -> Result<Option<Json>, Error> {
        let ws_key = target.workspace_key();
        let updated = {
            let mut tasks = lock_unpoisoned(&self.tasks);
            tasks.update_task_presentation(
                &ws_key,
                &target.task_id,
                presentation,
                searchable_text,
            )?
        };
        if let Some(meta) = &updated {
            self.remember_indexed_task_meta(meta);
        }
        Ok(updated)
    }

    pub(crate) fn legacy_snapshot_file_path(&self, target: &TaskTarget, deleted: bool) -> PathBuf {
        if deleted {
            self.paths.legacy_deleted_task_session_snapshot_path(
                &target.workspace_path,
                &target.task_id,
                target.workspace_identity.as_deref(),
            )
        } else {
            self.paths.legacy_task_session_snapshot_path(
                &target.workspace_path,
                &target.task_id,
                target.workspace_identity.as_deref(),
            )
        }
    }

    pub(crate) fn read_legacy_snapshot(&self, target: &TaskTarget) -> Option<Json> {
        for deleted in [false, true] {
            let path = self.legacy_snapshot_file_path(target, deleted);
            let Ok(raw) = std::fs::read_to_string(&path) else {
                continue;
            };
            let Ok(Json::Object(mut parsed)) = serde_json::from_str::<Json>(&raw) else {
                continue;
            };
            if !parsed.get("meta").map(Json::is_object).unwrap_or(false) {
                continue;
            }
            if !parsed.get("messages").map(Json::is_array).unwrap_or(false) {
                parsed.insert("messages".to_string(), Json::Array(Vec::new()));
            }
            return Some(Json::Object(parsed));
        }
        None
    }

    pub(crate) fn build_legacy_task_snapshot(
        &self,
        target: &TaskTarget,
        legacy: Json,
    ) -> Result<Json, Error> {
        let mut legacy_map = match legacy {
            Json::Object(map) => map,
            _ => return Err(Error::new("Invalid legacy task snapshot")),
        };
        let legacy_meta = legacy_map
            .get("meta")
            .and_then(Json::as_object)
            .cloned()
            .unwrap_or_default();
        let indexed_meta = {
            let ws_key = target.workspace_key();
            lock_unpoisoned(&self.tasks)
                .get_task_meta(&ws_key, &target.task_id)
                .ok()
                .flatten()
        };
        let mut meta = legacy_meta.clone();
        meta.insert("taskId".to_string(), Json::String(target.task_id.clone()));
        meta.insert(
            "workspacePath".to_string(),
            Json::String(target.workspace_path.clone()),
        );
        let identity = target.workspace_identity.clone().or_else(|| {
            legacy_meta
                .get("workspaceIdentity")
                .and_then(Json::as_str)
                .map(str::to_string)
        });
        if let Some(identity) = &identity {
            meta.insert(
                "workspaceIdentity".to_string(),
                Json::String(identity.clone()),
            );
        } else {
            meta.remove("workspaceIdentity");
        }
        let indexed_title = indexed_meta
            .as_ref()
            .and_then(|meta| meta.get("title"))
            .and_then(Json::as_str)
            .map(str::to_string);
        match indexed_title {
            Some(title) => {
                meta.insert("title".to_string(), Json::String(title));
            }
            None => {
                if !meta.contains_key("title") {
                    meta.insert("title".to_string(), Json::String(String::new()));
                }
            }
        }
        if let Some(updated_at) = indexed_meta.as_ref().and_then(|meta| meta.get("updatedAt")) {
            meta.insert("updatedAt".to_string(), updated_at.clone());
        }
        if !meta
            .get("mode")
            .and_then(Json::as_str)
            .map(|value| !value.is_empty())
            .unwrap_or(false)
        {
            let mode = indexed_meta
                .as_ref()
                .and_then(|meta| meta.get("mode"))
                .and_then(Json::as_str)
                .unwrap_or("default")
                .to_string();
            meta.insert("mode".to_string(), Json::String(mode));
        }
        if !meta
            .get("provider")
            .and_then(Json::as_str)
            .map(|value| !value.is_empty())
            .unwrap_or(false)
        {
            let provider = indexed_meta
                .as_ref()
                .and_then(|meta| meta.get("provider"))
                .and_then(Json::as_str)
                .unwrap_or("glm")
                .to_string();
            meta.insert("provider".to_string(), Json::String(provider));
        }
        if !meta
            .get("status")
            .and_then(Json::as_str)
            .map(|value| !value.is_empty())
            .unwrap_or(false)
        {
            let status = indexed_meta
                .as_ref()
                .and_then(|meta| meta.get("status"))
                .and_then(Json::as_str)
                .unwrap_or("completed")
                .to_string();
            meta.insert("status".to_string(), Json::String(status));
        }
        if !meta.contains_key("lastError") {
            if let Some(last_error) = indexed_meta.as_ref().and_then(|meta| meta.get("lastError")) {
                meta.insert("lastError".to_string(), last_error.clone());
            }
        }
        if let Some(indexed) = &indexed_meta {
            if let Some(unread_at) = indexed.get("unreadAt") {
                meta.insert("unreadAt".to_string(), unread_at.clone());
            }
            if let Some(pinned) = indexed.get("pinned") {
                meta.insert("pinned".to_string(), pinned.clone());
            }
        }
        if let Some(meta_target) = Self::target_from_meta(&Json::Object(meta.clone())) {
            self.remember_target(&meta_target);
        }
        let pending_commands = self.runtime_commands_for(target).unwrap_or_default();
        legacy_map.insert("meta".to_string(), Json::Object(meta));
        legacy_map.insert(
            "runtime".to_string(),
            json!({
                "apiRetry": Json::Null,
                "pendingCommands": Json::Array(pending_commands),
            }),
        );
        Ok(Json::Object(legacy_map))
    }

    pub(crate) fn runtime_commands_for(&self, target: &TaskTarget) -> Option<Vec<Json>> {
        lock_unpoisoned(&self.state)
            .runtime_commands
            .get(&target.task_key())
            .cloned()
    }

    pub(crate) fn goal_target_json(session_id: &str, goal: &GoalRecord) -> Json {
        json!({
            "sessionID": session_id,
            "targetID": format!("goal-{session_id}"),
            "objective": goal.objective.clone().unwrap_or_default(),
            "summaryTitle": Json::Null,
            "status": goal.status,
            "tokenBudget": Json::Null,
            "tokensUsed": 0,
            "timeUsedSeconds": 0,
            "time": { "created": goal.updated_at, "updated": goal.updated_at },
        })
    }

    /// Builds the full `WitCodeTaskSnapshot` JSON from a session snapshot.
    pub(crate) fn build_session_task_snapshot(
        &self,
        target: &TaskTarget,
        session_snapshot: &Json,
        indexed_meta: &Json,
    ) -> Result<Json, Error> {
        let messages = {
            let aux = lock_unpoisoned(&self.aux);
            aux.read_persisted_messages(&target.task_id)?
        };
        let settings = session_snapshot
            .get("settings")
            .cloned()
            .unwrap_or_else(|| json!({}));
        let config_options = settings_to_config_options(&settings);
        let slash_commands = session_snapshot
            .get("slashCommands")
            .and_then(Json::as_array)
            .cloned()
            .unwrap_or_else(crate::wire::builtin_slash_commands);
        let pending_commands = self.runtime_commands_for(target).unwrap_or_default();
        let todos = session_snapshot
            .get("todos")
            .and_then(Json::as_array)
            .cloned()
            .unwrap_or_default();
        let plan: Json = if todos.is_empty() {
            Json::Null
        } else {
            Json::Array(
                todos
                    .iter()
                    .enumerate()
                    .map(|(index, todo)| {
                        json!({
                            "id": format!("todo-{index}"),
                            "status": todo.get("status").cloned().unwrap_or(Json::Null),
                            "title": todo.get("content").cloned().unwrap_or(Json::Null),
                        })
                    })
                    .collect(),
            )
        };
        let todo_groups = session_snapshot
            .get("todoGroups")
            .and_then(Json::as_array)
            .cloned()
            .unwrap_or_default();
        let pending_permissions = self.pending_permission_requests(target);
        let pending_elicitations = self.pending_elicitations(target);
        let active_turn_kind: Json = if lock_unpoisoned(&self.state)
            .active_turns
            .contains_key(&target.task_key())
        {
            Json::String("prompt".to_string())
        } else {
            Json::Null
        };
        let mut meta = indexed_meta.clone();
        let goal = {
            let aux = lock_unpoisoned(&self.aux);
            aux.get_goal(&target.task_id)?
        };
        if let Some(goal) = &goal {
            if let Some(meta_object) = meta.as_object_mut() {
                meta_object.insert(
                    "target".to_string(),
                    Self::goal_target_json(&target.task_id, goal),
                );
            }
        }
        Ok(json!({
            "meta": meta,
            "messages": Json::Array(messages),
            "fileChanges": [],
            "configOptions": config_options,
            "slashCommands": Json::Array(slash_commands),
            "runtime": {
                "activeTurnKind": active_turn_kind,
                "apiRetry": Json::Null,
                "pendingPermissions": Json::Array(pending_permissions),
                "pendingElicitations": Json::Array(pending_elicitations),
                "pendingCommands": Json::Array(pending_commands),
                "plan": plan,
                "goalStats": Json::Null,
                "goalVerifications": Json::Null,
                "goalVerificationTimeline": Json::Null,
                "todoGroups": Json::Array(todo_groups),
                "backgroundBashJobs": [],
            },
        }))
    }

    pub(crate) fn pending_permission_requests(&self, target: &TaskTarget) -> Vec<Json> {
        lock_unpoisoned(&self.state)
            .pending_permissions
            .get(&target.task_key())
            .cloned()
            .unwrap_or_default()
    }

    /// Projects unresolved `AskUserQuestion` registry entries into the task
    /// snapshot's `pendingElicitations` (same shape the task façade produces
    /// from agent projection events: `WitCodeElicitationRequest`).
    pub(crate) fn pending_elicitations(&self, target: &TaskTarget) -> Vec<Json> {
        self.elicitation
            .pending_for_session(&target.task_id)
            .iter()
            .map(|pending| elicitation_request_json(target, pending))
            .collect()
    }

    pub(crate) fn apply_snapshot_limits(
        &self,
        target: &TaskTarget,
        snapshot: &mut Json,
        message_limit: Option<i64>,
        byte_budget: Option<i64>,
        tool_limit: Option<i64>,
    ) -> Result<(), Error> {
        // messageLimit -> tail window + history
        if let Some(limit) = message_limit.filter(|limit| *limit > 0) {
            if let Some(object) = snapshot.as_object_mut() {
                let messages = object
                    .get("messages")
                    .and_then(Json::as_array)
                    .cloned()
                    .unwrap_or_default();
                let total = messages.len();
                let limit = limit as usize;
                let truncated = total > limit;
                let limited = if truncated {
                    messages[total - limit..].to_vec()
                } else {
                    messages
                };
                object.insert("messages".to_string(), Json::Array(limited));
                object.insert(
                    "history".to_string(),
                    json!({ "truncatedBefore": truncated, "totalMessages": total }),
                );
            }
        }
        let _ = byte_budget;
        // bodyRefs / tool refs / toolSlice
        let mut refs_to_store: Vec<(String, Json)> = Vec::new();
        if let Some(object) = snapshot.as_object_mut() {
            if let Some(messages) = object.get_mut("messages").and_then(Json::as_array_mut) {
                for (message_index, message) in messages.iter_mut().enumerate() {
                    let Some(message_object) = message.as_object_mut() else {
                        continue;
                    };
                    let mut body_refs: Vec<Json> = Vec::new();
                    for field in ["content", "thought"] {
                        let Some(Json::String(text)) = message_object.get(field).cloned() else {
                            continue;
                        };
                        if text.len() > 16_384 {
                            let ref_id =
                                format!("body-{}-{}-{}", target.task_id, message_index, field);
                            let hash = sha256_hex(text.as_bytes());
                            let full_bytes = text.len();
                            body_refs.push(json!({
                                "field": field,
                                "refId": ref_id,
                                "hash": hash,
                                "fullBytes": full_bytes,
                                "previewBytes": 512,
                            }));
                            refs_to_store.push((
                                ref_id.clone(),
                                json!({
                                    "taskId": target.task_id,
                                    "refId": ref_id,
                                    "field": field,
                                    "content": text,
                                    "hash": hash,
                                    "fullBytes": full_bytes,
                                }),
                            ));
                        }
                    }
                    if !body_refs.is_empty() {
                        message_object.insert("bodyRefs".to_string(), Json::Array(body_refs));
                    }
                    let Some(mut tools) = message_object.remove("tools") else {
                        continue;
                    };
                    if let Some(tool_array) = tools.as_array_mut() {
                        let total_tools = tool_array.len();
                        for (tool_index, tool) in tool_array.iter_mut().enumerate() {
                            let Some(tool_object) = tool.as_object_mut() else {
                                continue;
                            };
                            let mut snapshot_refs: Vec<Json> = Vec::new();
                            for field in ["input", "output", "error", "raw"] {
                                let Some(value) = tool_object.get(field).cloned() else {
                                    continue;
                                };
                                let serialized = serde_json::to_string(&value).unwrap_or_default();
                                if serialized.len() > 4_096 {
                                    let ref_id = format!(
                                        "tool-{}-{}-{}-{}",
                                        target.task_id, message_index, tool_index, field
                                    );
                                    let hash = sha256_hex(serialized.as_bytes());
                                    let full_bytes = serialized.len();
                                    snapshot_refs.push(json!({
                                        "field": field,
                                        "refId": ref_id,
                                        "hash": hash,
                                        "fullBytes": full_bytes,
                                        "previewBytes": 256,
                                    }));
                                    refs_to_store.push((
                                        ref_id.clone(),
                                        json!({
                                            "taskId": target.task_id,
                                            "kind": "tool_field",
                                            "refId": ref_id,
                                            "field": field,
                                            "content": value,
                                            "hash": hash,
                                            "fullBytes": full_bytes,
                                        }),
                                    ));
                                }
                            }
                            if !snapshot_refs.is_empty() {
                                tool_object
                                    .insert("snapshotRefs".to_string(), Json::Array(snapshot_refs));
                            }
                        }
                        if let Some(limit) = tool_limit.filter(|limit| *limit > 0) {
                            let limit = limit as usize;
                            if total_tools > limit {
                                tool_array.truncate(limit);
                                message_object.insert(
                                    "toolSlice".to_string(),
                                    json!({
                                        "persistedMessageIndex": message_index,
                                        "totalTools": total_tools,
                                        "startToolIndex": 0,
                                        "endToolIndexExclusive": limit,
                                    }),
                                );
                            }
                        }
                    }
                    message_object.insert("tools".to_string(), tools);
                }
            }
        }
        if !refs_to_store.is_empty() {
            let mut state = lock_unpoisoned(&self.state);
            if state.refs.len() > 4_000 {
                state.refs.clear();
            }
            for (id, value) in refs_to_store {
                state.refs.insert(id, value);
            }
        }
        Ok(())
    }

    /// Reads the task snapshot (session snapshot first, legacy file fallback),
    /// syncing the task index. Returns the full `WitCodeTaskSnapshot` JSON.
    pub(crate) async fn get_task_snapshot_internal(
        &self,
        target: &TaskTarget,
        message_limit: Option<i64>,
        byte_budget: Option<i64>,
        tool_limit: Option<i64>,
        model: Option<&Json>,
    ) -> Result<Json, Error> {
        match self.resume_snapshot_for(target, model, None).await {
            Ok(session_snapshot) => {
                let indexed_meta = self.sync_snapshot_to_index(&session_snapshot, None)?;
                let mut snapshot =
                    self.build_session_task_snapshot(target, &session_snapshot, &indexed_meta)?;
                self.apply_snapshot_limits(
                    target,
                    &mut snapshot,
                    message_limit,
                    byte_budget,
                    tool_limit,
                )?;
                Ok(snapshot)
            }
            Err(error) if Self::is_session_missing_error(&error) => {
                if let Some(legacy) = self.read_legacy_snapshot(target) {
                    let mut snapshot = self.build_legacy_task_snapshot(target, legacy)?;
                    self.apply_snapshot_limits(
                        target,
                        &mut snapshot,
                        message_limit,
                        byte_budget,
                        tool_limit,
                    )?;
                    return Ok(snapshot);
                }
                Err(error)
            }
            Err(error) => Err(error),
        }
    }
}

pub(crate) fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    witcode_storage::hex::encode(&digest)
}

fn elicitation_request_json(target: &TaskTarget, pending: &PendingElicitation) -> Json {
    let questions = pending.questions.as_array().cloned().unwrap_or_default();
    let first = questions.first().cloned().unwrap_or(Json::Null);
    let message = first
        .get("question")
        .and_then(Json::as_str)
        .unwrap_or("AskUserQuestion")
        .to_string();
    let header = first
        .get("header")
        .and_then(Json::as_str)
        .unwrap_or(message.as_str())
        .to_string();
    let options = first
        .get("options")
        .and_then(Json::as_array)
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .filter_map(|option| {
            let label = option.get("label").and_then(Json::as_str)?.to_string();
            let value = option
                .get("value")
                .and_then(Json::as_str)
                .filter(|value| !value.trim().is_empty())
                .unwrap_or(label.as_str())
                .to_string();
            let mut entry = Map::new();
            entry.insert("value".to_string(), Json::String(value));
            entry.insert("label".to_string(), Json::String(label));
            if let Some(description) = option.get("description").and_then(Json::as_str) {
                entry.insert(
                    "description".to_string(),
                    Json::String(description.to_string()),
                );
            }
            Some(Json::Object(entry))
        })
        .collect::<Vec<_>>();
    let mut request = Map::new();
    request.insert(
        "type".to_string(),
        Json::String("elicitation_request".to_string()),
    );
    request.insert("taskId".to_string(), Json::String(target.task_id.clone()));
    request.insert(
        "traceId".to_string(),
        Json::String(target.trace_id_or_default()),
    );
    request.insert(
        "requestId".to_string(),
        Json::String(pending.request_id.clone()),
    );
    request.insert("message".to_string(), Json::String(message));
    request.insert("header".to_string(), Json::String(header));
    request.insert("options".to_string(), Json::Array(options));
    if first.get("multiSelect").and_then(Json::as_bool) == Some(true) {
        request.insert("multiSelect".to_string(), Json::Bool(true));
    }
    if !questions.is_empty() {
        request.insert("questions".to_string(), Json::Array(questions));
    }
    request.insert(
        "schema".to_string(),
        json!({ "toolName": "AskUserQuestion" }),
    );
    Json::Object(request)
}

// ---------------------------------------------------------------------------
// Public service handle
// ---------------------------------------------------------------------------

/// WitCode Task service (`witcode-task` ServiceChannel, 66 methods + 6 events).
#[derive(Clone)]
pub struct WitCodeTaskService {
    pub(crate) inner: Arc<Inner>,
}

impl WitCodeTaskService {
    /// Creates a service from paths with default dependencies (shared V4
    /// runtime, in-memory session service, fail-closed manual permission
    /// broker and an unconfigured provider resolver).
    pub fn new(paths: WitcodePaths) -> Result<Self, Error> {
        Self::with_options(WitCodeTaskServiceOptions::new(paths))
    }

    /// Creates a service with injectable storage, session service, runtime,
    /// provider resolver and permission broker (tests / hosted usage).
    pub fn with_options(options: WitCodeTaskServiceOptions) -> Result<Self, Error> {
        let inner = Inner::new(options)?;
        Ok(Self { inner })
    }

    /// Mirrors a promoted native V4 agent session into the task index.
    ///
    /// Input: `{ sessionId, workspacePath, workspaceIdentity?, text?,
    /// title?, status?, mode?, model?, thoughtLevel?, createdAt?,
    /// updatedAt? }`. Returns the indexed task meta.
    pub fn sync_agent_session_task(&self, params: &Json) -> Result<Json, Error> {
        self.inner.sync_agent_session_task(params)
    }

    /// Returns the underlying `witcode-session` service (shared with callers
    /// that want to use the same active session store).
    pub fn session_service(&self) -> Arc<WitCodeSessionService> {
        self.inner.session_service.clone()
    }

    /// Returns the shared V4 in-memory runtime.
    pub fn v4_runtime(&self) -> Arc<InMemoryRuntime> {
        self.inner.v4.clone()
    }

    /// Returns the agent runtime powering streamed turns.
    pub fn agent_runtime(&self) -> Arc<WorkspaceAgentRuntime> {
        self.inner.agent.clone()
    }

    pub(crate) fn project_data_port(&self) -> LocalProjectDataPort {
        LocalProjectDataPort::new(self.inner.paths.clone())
    }

    // ---- shared param helpers ------------------------------------------

    pub(crate) fn parse_model_selection_from_params(
        params: &Map<String, Json>,
    ) -> Result<Option<Json>, Error> {
        if let Some(value) = params
            .get("modelSelection")
            .filter(|value| !value.is_null())
        {
            return crate::wire::normalize_model_selection(value).map(Some);
        }
        if let Some(model_value) = params.get("model").filter(|value| !value.is_null()) {
            let model_text = match model_value {
                Json::String(text) if !text.trim().is_empty() => text.trim(),
                Json::String(_) | Json::Null => return Ok(None),
                _ => {
                    return Err(crate::wire::invalid_params(
                        "model must be a string (provider/model[$reasoningLevel])",
                    ))
                }
            };
            let mut selection = parse_model_picker_value(model_text)?;
            if let Some(thought) = params
                .get("thoughtLevel")
                .and_then(Json::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
            {
                set_selection_reasoning_level(&mut selection, thought);
            }
            return Ok(Some(selection));
        }
        Ok(None)
    }
}

pub(crate) fn set_selection_reasoning_level(selection: &mut Json, level: &str) {
    let Some(object) = selection.as_object_mut() else {
        return;
    };
    let options = object
        .entry("options".to_string())
        .or_insert_with(|| Json::Object(Map::new()));
    if let Some(options_object) = options.as_object_mut() {
        options_object.insert(
            "reasoningLevel".to_string(),
            Json::String(level.to_string()),
        );
    }
}
