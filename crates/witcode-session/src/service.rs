//! Native implementation of the `witcode-session` Host service (16 methods).
//!
//! Behaviour mirrors upstream `packages/services/src/witcode-session/witcodeSessionService.ts`
//! and the CLI protocol operations/session-store adapters (Apache-2.0 reference,
//! no Node runtime is executed):
//! - sessions/messages/parts/session_entries live in the upstream-compatible SQLite
//!   session database created under `WitcodePaths` (via `witcode_storage::SessionDatabase`),
//! - session mutations are dispatched as V4 host command envelopes to `V4HostBridge`
//!   (default: `witcode-v4`'s `InMemoryRuntime`) and the resulting conversation
//!   snapshot projection + protocol events are persisted,
//! - deferred draft sessions only exist in memory until promoted/closed.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard};

use serde_json::{json, Map, Value as Json};
use uuid::Uuid;
use witcode_rpc::Error;
use witcode_storage::paths::WitcodePaths;

use crate::error::{
    invalid_params, protocol_error, revision_mismatch, session_not_active, session_not_available,
    session_not_found, ServiceResult,
};
use crate::message::{
    is_transcript_visible_protocol_message, map_core_message_to_protocol, plan_imported_history,
    total_parts, CoreMessageWithParts, ImportedHistoryPlan,
};
use crate::model::{
    normalize_model_selection, selection_model_id, selection_provider_id,
    selection_reasoning_level, session_entry_model_selection_data, set_selection_reasoning_level,
};
use crate::now_ms;
use crate::provider_headers::{
    ProviderRequestAuth, ProviderRuntimeHeadersRequest, ProviderRuntimeHeadersResponder,
    ProviderRuntimeHeadersResponderResponse,
};
use crate::store::{
    project_id_from_directory, NewSessionEntry, NewSessionRow, PersistedSession, RuntimeMeta,
    SessionRowBackfill, SessionStore,
};
use crate::types::{
    build_session_info, build_snapshot, builtin_slash_commands, is_task_list_session_kind,
    is_valid_delivery_kind, is_valid_mode, is_valid_session_kind, is_valid_title_source,
    projection_status, ActiveSession, ModelAvailability, ModelCatalog, SessionInfoInput,
    SessionPersistence, WorkspaceRuntimeState, WorkspaceTargetData, APP_VERSION,
    DEFAULT_SESSION_TITLE, PROTOCOL_NAME, PROTOCOL_VERSION,
};
use crate::v4_bridge::{
    create_session_payload, created_session_id_from_ack, submit_create_session_command,
    submit_create_session_command_tolerant, submit_delete_session_command,
    submit_switch_collaboration_mode_command, submit_switch_model_config_command, InMemoryV4Bridge,
    V4HostBridge,
};

/// Construction options for [`WitCodeSessionService`].
pub struct WitCodeSessionServiceOptions {
    /// Storage path oracle (also resolves the default session DB + workspace dir).
    pub paths: WitcodePaths,
    /// Explicit SQLite session DB path override (tests / hosted usage).
    pub session_db_path: Option<PathBuf>,
    /// Explicit conversation workspace directory override.
    pub conversation_workspace_dir: Option<PathBuf>,
    /// Injectable V4 host command bridge; defaults to `InMemoryV4Bridge`.
    pub v4_bridge: Option<Arc<dyn V4HostBridge>>,
    /// Optional provider model catalog (settings.model.available / thought levels).
    pub model_catalog: Option<Arc<dyn ModelCatalog>>,
    /// Optional provider runtime headers responder callback.
    pub provider_runtime_headers_responder: Option<Arc<dyn ProviderRuntimeHeadersResponder>>,
    /// Dynamic workflow gray-release gate (`None` keeps the builtin `workflow` command).
    pub dynamic_workflow_enabled: Option<bool>,
}

impl WitCodeSessionServiceOptions {
    pub fn new(paths: WitcodePaths) -> Self {
        Self {
            paths,
            session_db_path: None,
            conversation_workspace_dir: None,
            v4_bridge: None,
            model_catalog: None,
            provider_runtime_headers_responder: None,
            dynamic_workflow_enabled: None,
        }
    }
}

/// Input for [`WitCodeSessionService::ensure_session_for_turn`].
#[derive(Debug, Clone)]
pub struct EnsureSessionRequest {
    /// Workspace directory path (must be non-empty).
    pub workspace_path: String,
    /// Optional workspace identity; when present it becomes the workspace key.
    pub workspace_identity: Option<String>,
    /// Target session id (must be non-empty).
    pub session_id: String,
    /// Collaboration mode (`plan`, `build`, `edit`, `yolo`, `guarded`, `auto`).
    pub mode: String,
    /// Optional model selection object (same shape as `createSession` `model`).
    pub model: Option<Json>,
    /// Optional parent session id, applied only when the session row is created.
    pub parent_session_id: Option<String>,
    /// Optional trace id, applied only when the session row is created.
    pub trace_id: Option<String>,
}

/// Result of [`WitCodeSessionService::ensure_session_for_turn`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EnsuredSession {
    pub session_id: String,
    pub workspace_key: String,
    /// Whether this call newly created a persisted session row.
    pub created: bool,
    /// Whether this call promoted a deferred draft into a persisted session.
    pub promoted: bool,
    /// Whether this call recovered a persisted row into V4 and memory.
    pub resumed: bool,
    /// Current V4 conversation snapshot revision.
    pub snapshot_revision: i64,
}

struct EnsureContext {
    workspace: WorkspaceTargetData,
    workspace_key: String,
    session_id: String,
    mode: String,
    model: Option<Json>,
    parent_session_id: Option<String>,
    trace_id: Option<String>,
}

struct PendingProviderRuntimeHeadersEntry {
    request: ProviderRuntimeHeadersRequest,
    responding: bool,
}

struct ServiceState {
    store: Option<SessionStore>,
    sessions: HashMap<String, ActiveSession>,
    deferred_drafts: HashSet<String>,
    workspaces: HashMap<String, WorkspaceRuntimeState>,
    pending_provider_headers: HashMap<String, PendingProviderRuntimeHeadersEntry>,
}

impl ServiceState {
    fn new() -> Self {
        Self {
            store: None,
            sessions: HashMap::new(),
            deferred_drafts: HashSet::new(),
            workspaces: HashMap::new(),
            pending_provider_headers: HashMap::new(),
        }
    }
}

/// Native `witcode-session` service (16 RPC methods).
pub struct WitCodeSessionService {
    options: WitCodeSessionServiceOptions,
    bridge: Arc<dyn V4HostBridge>,
    state: Mutex<ServiceState>,
    /// Per-session async locks serializing `ensure_session_for_turn` calls.
    session_locks: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
}

impl WitCodeSessionService {
    /// Creates a service. `WitcodePaths` and dependencies (V4 bridge, model catalog,
    /// provider headers responder) are injectable through `options`.
    pub fn new(options: WitCodeSessionServiceOptions) -> Self {
        let bridge = options
            .v4_bridge
            .clone()
            .unwrap_or_else(|| Arc::new(InMemoryV4Bridge::new()));
        Self {
            options,
            bridge,
            state: Mutex::new(ServiceState::new()),
            session_locks: Mutex::new(HashMap::new()),
        }
    }

    /// Convenience constructor using default in-memory dependencies.
    pub fn with_paths(paths: WitcodePaths) -> Self {
        Self::new(WitCodeSessionServiceOptions::new(paths))
    }

    /// Returns the injected/default V4 host bridge.
    pub fn v4_bridge(&self) -> Arc<dyn V4HostBridge> {
        Arc::clone(&self.bridge)
    }

    fn lock_state(&self) -> MutexGuard<'_, ServiceState> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Builds the V4 `createSession` payload shared by create/resume/promote/ensure.
    pub fn build_create_session_payload(
        workspace_key: &str,
        workspace_path: &str,
        session_id: &str,
        mode: &str,
        model_selection: Option<&Json>,
    ) -> Json {
        create_session_payload(
            workspace_key,
            workspace_path,
            session_id,
            mode,
            model_selection,
        )
    }

    fn create_session_payload_for_active(active: &ActiveSession) -> Json {
        Self::build_create_session_payload(
            &active.workspace_key(),
            &active.workspace.workspace_path,
            &active.session_id,
            &active.mode,
            active.model.as_ref(),
        )
    }

    fn session_lock(&self, session_id: &str) -> Arc<tokio::sync::Mutex<()>> {
        let mut locks = self
            .session_locks
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        Arc::clone(
            locks
                .entry(session_id.to_string())
                .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(()))),
        )
    }

    fn release_session_lock(&self, session_id: &str, lock: &Arc<tokio::sync::Mutex<()>>) {
        let mut locks = self
            .session_locks
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let is_current = locks
            .get(session_id)
            .is_some_and(|entry| Arc::ptr_eq(entry, lock));
        // Map entry + this caller's local Arc are the only owners left.
        if is_current && Arc::strong_count(lock) <= 2 {
            locks.remove(session_id);
        }
    }

    /// Submits `createSession` when V4 does not already hold the session.
    ///
    /// `proto.sessionAlreadyExists` is tolerated (idempotent retry / concurrent
    /// creator); any other rejection is returned as an explicit error.
    async fn ensure_v4_session_present(
        &self,
        active: &ActiveSession,
        context: &str,
    ) -> Result<bool, Error> {
        if self
            .bridge
            .conversation_snapshot(&active.session_id)
            .await
            .is_some()
        {
            return Ok(false);
        }
        submit_create_session_command_tolerant(
            self.bridge.as_ref(),
            Self::create_session_payload_for_active(active),
            context,
        )
        .await?;
        Ok(true)
    }

    /// Ensures the V4 runtime holds `active` and returns the live snapshot JSON
    /// plus whether a `createSession` command was submitted.
    async fn ensure_active_v4_snapshot(
        &self,
        active: &ActiveSession,
        context: &str,
    ) -> Result<(Json, bool), Error> {
        let created = self.ensure_v4_session_present(active, context).await?;
        let snapshot = self
            .fetch_v4_snapshot(&active.session_id)
            .await
            .ok_or_else(|| v4_snapshot_unavailable_error(&active.session_id))?;
        Ok((snapshot, created))
    }

    fn ensure_store(&self) -> Result<(), Error> {
        let mut state = self.lock_state();
        if state.store.is_some() {
            return Ok(());
        }
        let path = self
            .options
            .session_db_path
            .clone()
            .unwrap_or_else(|| self.options.paths.session_db_path());
        let store = SessionStore::open(&path)?;
        state.store = Some(store);
        Ok(())
    }

    fn ensure_workspace_runtime(&self, workspace: &WorkspaceTargetData) -> WorkspaceRuntimeState {
        let key = workspace.workspace_key();
        let runtime = {
            let mut state = self.lock_state();
            let pid = std::process::id();
            let key_for_closure = key.clone();
            state
                .workspaces
                .entry(key.clone())
                .or_insert_with(|| WorkspaceRuntimeState {
                    generation: 1,
                    identity: format!("{key_for_closure}:1:{pid}"),
                    process_id: pid,
                })
                .clone()
        };
        self.bridge.ensure_workspace(&key);
        runtime
    }

    fn ensure_workspace_dirs(&self, workspace_path: &str) -> Result<(), Error> {
        let conversation_dir = self
            .options
            .conversation_workspace_dir
            .clone()
            .unwrap_or_else(|| self.options.paths.conversation_workspace_dir());
        std::fs::create_dir_all(&conversation_dir).map_err(|error| {
            Error::new(format!(
                "Unable to create conversation workspace directory {}: {error}",
                conversation_dir.display()
            ))
        })?;
        if !workspace_path.trim().is_empty() {
            std::fs::create_dir_all(workspace_path).map_err(|error| {
                Error::new(format!(
                    "Unable to create workspace directory {workspace_path}: {error}"
                ))
            })?;
        }
        Ok(())
    }

    async fn fetch_v4_snapshot(&self, session_id: &str) -> Option<Json> {
        self.bridge
            .conversation_snapshot(session_id)
            .await
            .and_then(|snapshot| serde_json::to_value(snapshot).ok())
    }

    fn require_active(
        &self,
        state: &ServiceState,
        workspace: &WorkspaceTargetData,
        session_id: &str,
    ) -> Result<ActiveSession, Error> {
        let active = state
            .sessions
            .get(session_id)
            .ok_or_else(|| session_not_active(session_id))?;
        if active.workspace_key() != workspace.workspace_key() {
            return Err(session_not_active(session_id));
        }
        Ok(active.clone())
    }

    fn active_core_messages(
        &self,
        state: &ServiceState,
        active: &ActiveSession,
    ) -> Result<Vec<CoreMessageWithParts>, Error> {
        match active.persistence {
            SessionPersistence::Immediate => {
                let store = state
                    .store
                    .as_ref()
                    .ok_or_else(|| Error::new("session store is not initialized"))?;
                store.read_messages(&active.session_id)
            }
            SessionPersistence::Deferred => Ok(active.pending_messages.clone()),
        }
    }

    fn build_snapshot_for_locked(
        &self,
        state: &ServiceState,
        active: &ActiveSession,
        availability: ModelAvailability,
        message_limit: Option<usize>,
    ) -> Result<Json, Error> {
        let core_messages = self.active_core_messages(state, active)?;
        let mut messages: Vec<Json> = core_messages
            .iter()
            .map(map_core_message_to_protocol)
            .collect();
        if let Some(limit) = message_limit {
            if limit > 0 && messages.len() > limit {
                messages = messages.split_off(messages.len() - limit);
            }
        }
        let catalog = self.options.model_catalog.as_deref();
        let slash_commands = builtin_slash_commands(self.options.dynamic_workflow_enabled);
        Ok(build_snapshot(
            active,
            messages,
            catalog,
            availability,
            slash_commands,
        ))
    }

    async fn snapshot_for_active(
        &self,
        session_id: &str,
        availability: ModelAvailability,
        message_limit: Option<usize>,
    ) -> Result<Json, Error> {
        self.ensure_store()?;
        let state = self.lock_state();
        let active = state
            .sessions
            .get(session_id)
            .ok_or_else(|| session_not_active(session_id))?;
        self.build_snapshot_for_locked(&state, active, availability, message_limit)
    }

    fn append_active_event(
        active: &mut ActiveSession,
        event_type: &str,
        payload: Json,
        now: i64,
    ) -> Json {
        let seq = active.event_seq + 1;
        active.event_seq = seq;
        let mut event = Map::new();
        event.insert(
            "eventId".to_string(),
            Json::String(format!("evt_{}", Uuid::new_v4())),
        );
        event.insert(
            "sessionId".to_string(),
            Json::String(active.session_id.clone()),
        );
        event.insert("seq".to_string(), json!(seq));
        if !active.trace_id.is_empty() {
            event.insert("traceId".to_string(), Json::String(active.trace_id.clone()));
        }
        event.insert("timestamp".to_string(), json!(now.max(0)));
        if let Some(delivery_kind) = &active.delivery_kind {
            event.insert(
                "deliveryKind".to_string(),
                Json::String(delivery_kind.clone()),
            );
        }
        event.insert("type".to_string(), Json::String(event_type.to_string()));
        if !payload.is_null() {
            event.insert("payload".to_string(), payload);
        }
        Json::Object(event)
    }

    fn commit_active_state(
        &self,
        state: &mut ServiceState,
        active: ActiveSession,
        event: Json,
        now: i64,
        persist_entries: bool,
    ) -> Result<ActiveSession, Error> {
        match active.persistence {
            SessionPersistence::Deferred => {
                let mut active = active;
                active.pending_events.push(event);
                state
                    .sessions
                    .insert(active.session_id.clone(), active.clone());
                Ok(active)
            }
            SessionPersistence::Immediate => {
                let store = state
                    .store
                    .as_ref()
                    .ok_or_else(|| Error::new("session store is not initialized"))?;
                store.append_event(&active.session_id, &event)?;
                if persist_entries {
                    persist_model_entry(store, &active, now)?;
                    persist_execution_entry(store, &active, now)?;
                }
                persist_runtime_meta(store, &active)?;
                state
                    .sessions
                    .insert(active.session_id.clone(), active.clone());
                Ok(active)
            }
        }
    }

    fn persisted_active(
        &self,
        state: &ServiceState,
        target: &WorkspaceTargetData,
        session_id: &str,
    ) -> Result<(ActiveSession, Vec<CoreMessageWithParts>), Error> {
        let store = state
            .store
            .as_ref()
            .ok_or_else(|| Error::new("session store is not initialized"))?;
        let row = store
            .read_session_row(session_id)?
            .ok_or_else(|| session_not_found(session_id))?;
        if row.time_deleted.is_some() {
            return Err(session_not_found(session_id));
        }
        let messages = store.read_messages(session_id)?;
        let meta = store.read_runtime_meta(session_id)?;
        let model = store.read_model_selection(session_id)?;
        let execution = store.read_execution_state(session_id)?;
        let persisted_message_mode = messages.iter().rev().find_map(|message| {
            if message.info.get("role").and_then(Json::as_str) == Some("assistant") {
                message
                    .info
                    .get("mode")
                    .and_then(Json::as_str)
                    .filter(|mode| is_valid_mode(mode))
                    .map(str::to_string)
            } else {
                None
            }
        });
        let mode = match execution {
            Some((_, Some(true))) => "plan".to_string(),
            Some((Some(mode), _)) if is_valid_mode(mode.as_str()) => mode,
            _ => persisted_message_mode.unwrap_or_else(|| "build".to_string()),
        };
        let workspace = WorkspaceTargetData {
            workspace_path: row.directory.clone(),
            workspace_identity: row
                .workspace_id
                .clone()
                .filter(|identity| !identity.trim().is_empty())
                .or_else(|| target.workspace_identity.clone()),
            remote_session_id: meta
                .as_ref()
                .and_then(|meta| meta.remote_session_id.clone())
                .or_else(|| target.remote_session_id.clone()),
        };
        let last_event_seq = store.last_event_seq(session_id)?;
        let meta = meta.unwrap_or(RuntimeMeta {
            state_revision: 0,
            event_seq: last_event_seq,
            delivery_kind: None,
            closed: false,
            remote_session_id: None,
            v4_snapshot: None,
            updated_at: row.time_updated,
        });
        let active = ActiveSession {
            session_id: row.id.clone(),
            workspace,
            kind: if is_valid_session_kind(&row.task_type) {
                row.task_type.clone()
            } else {
                "interactive".to_string()
            },
            parent_session_id: row.parent_id.clone(),
            trace_id: row.trace_id.clone().unwrap_or_default(),
            title: row.title.clone(),
            title_source: if is_valid_title_source(&row.title_source) {
                row.title_source.clone()
            } else {
                "first_input".to_string()
            },
            mode,
            model,
            state_revision: meta.state_revision.max(0),
            event_seq: meta.event_seq.max(last_event_seq).max(0),
            delivery_kind: meta.delivery_kind.clone(),
            persistence: SessionPersistence::Immediate,
            created_at: row.time_created.max(0),
            updated_at: meta.updated_at.max(row.time_updated).max(0),
            closed: false,
            v4_snapshot: meta.v4_snapshot.clone(),
            pending_messages: Vec::new(),
            pending_events: Vec::new(),
            pending_shared_context_entry: None,
        };
        Ok((active, messages))
    }

    fn session_info_from_row(
        &self,
        state: &ServiceState,
        row: &PersistedSession,
        workspace_hint: Option<&WorkspaceTargetData>,
    ) -> Result<Json, Error> {
        let store = state
            .store
            .as_ref()
            .ok_or_else(|| Error::new("session store is not initialized"))?;
        let meta = store.read_runtime_meta(&row.id)?.unwrap_or_default();
        let active = state.sessions.get(&row.id);
        let model = match active {
            Some(active) if active.persistence == SessionPersistence::Immediate => {
                active.model.clone()
            }
            _ => store.read_model_selection(&row.id)?,
        };
        let mode = match active {
            Some(active) => active.mode.clone(),
            None => match store.read_execution_state(&row.id)? {
                Some((_, Some(true))) => "plan".to_string(),
                Some((Some(mode), _)) if is_valid_mode(mode.as_str()) => mode,
                _ => "build".to_string(),
            },
        };
        let workspace = match workspace_hint {
            Some(hint) => hint.clone(),
            None => WorkspaceTargetData {
                workspace_path: row
                    .path
                    .clone()
                    .filter(|path| !path.trim().is_empty())
                    .unwrap_or_else(|| row.directory.clone()),
                workspace_identity: row
                    .workspace_id
                    .clone()
                    .filter(|identity| !identity.trim().is_empty()),
                remote_session_id: meta.remote_session_id.clone(),
            },
        };
        let status = active.map(projection_status).unwrap_or("idle");
        let title = active
            .map(|a| a.title.as_str())
            .unwrap_or(row.title.as_str());
        let title_source = active
            .map(|a| a.title_source.as_str())
            .unwrap_or(row.title_source.as_str());
        let parent_session_id = active
            .and_then(|a| a.parent_session_id.clone())
            .or_else(|| row.parent_id.clone());
        let trace_id = active
            .map(|a| a.trace_id.clone())
            .filter(|trace| !trace.is_empty())
            .or_else(|| row.trace_id.clone());
        let created_at = active.map(|a| a.created_at).unwrap_or(row.time_created);
        let updated_at = active.map(|a| a.updated_at).unwrap_or(row.time_updated);
        let model_ref = active.and_then(|a| a.model.as_ref()).or(model.as_ref());
        Ok(build_session_info(&SessionInfoInput {
            session_id: &row.id,
            workspace: &workspace,
            parent_session_id: parent_session_id.as_deref(),
            trace_id: trace_id.as_deref(),
            session_kind: &row.task_type,
            title,
            title_source: Some(title_source),
            mode: &mode,
            status,
            model: model_ref,
            created_at,
            updated_at,
        }))
    }

    async fn maybe_replay_thought_level(
        &self,
        workspace: &WorkspaceTargetData,
        session_id: &str,
        requested_thought_level: Option<String>,
    ) -> Result<Json, Error> {
        if let Some(level) = requested_thought_level {
            let (needs_apply, supported) = {
                let state = self.lock_state();
                let active = state
                    .sessions
                    .get(session_id)
                    .ok_or_else(|| session_not_active(session_id))?;
                let differs = active.current_thought_level().as_deref() != Some(level.as_str())
                    && active.model.is_some();
                let supported = match active.model.as_ref() {
                    Some(selection) if differs => thought_level_supported(
                        self.options.model_catalog.as_deref(),
                        selection,
                        &level,
                    ),
                    _ => false,
                };
                (differs, supported)
            };
            if needs_apply && supported {
                let mut params = Map::new();
                params.insert(
                    "workspacePath".to_string(),
                    Json::String(workspace.workspace_path.clone()),
                );
                if let Some(identity) = &workspace.workspace_identity {
                    params.insert(
                        "workspaceIdentity".to_string(),
                        Json::String(identity.clone()),
                    );
                }
                if let Some(remote) = &workspace.remote_session_id {
                    params.insert("remoteSessionId".to_string(), Json::String(remote.clone()));
                }
                params.insert(
                    "sessionId".to_string(),
                    Json::String(session_id.to_string()),
                );
                params.insert("thoughtLevel".to_string(), Json::String(level));
                return self.set_thought_level(&Json::Object(params)).await;
            }
            if needs_apply && !supported {
                tracing::warn!(
                    session_id,
                    requested_thought_level = %level,
                    "resumeSession skipped unsupported task thought level"
                );
            }
        }
        self.snapshot_for_active(session_id, ModelAvailability::All, None)
            .await
    }

    // ── workspace methods ──────────────────────────────────────────────────

    pub async fn initialize_workspace(&self, params: &Json) -> ServiceResult<Json> {
        let workspace = parse_workspace_target(params)?;
        let workspace_key = workspace.workspace_key();
        if let Err(error) = self.ensure_store() {
            return Ok(json!({
                "available": false,
                "workspaceKey": workspace_key,
                "protocolName": PROTOCOL_NAME,
                "protocolVersion": PROTOCOL_VERSION,
                "reason": error.message(),
                "reasonCode": "provider_not_ready"
            }));
        }
        {
            let mut state = self.lock_state();
            let pid = std::process::id();
            let key_for_closure = workspace_key.clone();
            state
                .workspaces
                .entry(workspace_key.clone())
                .or_insert_with(|| WorkspaceRuntimeState {
                    generation: 1,
                    identity: format!("{key_for_closure}:1:{pid}"),
                    process_id: pid,
                });
        }
        self.bridge.ensure_workspace(&workspace_key);
        Ok(json!({
            "available": true,
            "workspaceKey": workspace_key,
            "protocolName": PROTOCOL_NAME,
            "protocolVersion": PROTOCOL_VERSION
        }))
    }

    pub async fn get_workspace_runtime_identity(&self, params: &Json) -> ServiceResult<Json> {
        let workspace = parse_workspace_target(params)?;
        let workspace_key = workspace.workspace_key();
        let state = self.lock_state();
        let runtime = state
            .workspaces
            .get(&workspace_key)
            .cloned()
            .ok_or_else(|| Error::new("WitCode agent runtime identity is unavailable."))?;
        Ok(json!({
            "generation": runtime.generation,
            "identity": runtime.identity,
            "processId": runtime.process_id,
            "workspaceKey": workspace_key
        }))
    }

    pub async fn read_workspace_presentation(&self, params: &Json) -> ServiceResult<Json> {
        let workspace = parse_workspace_target(params)?;
        self.ensure_workspace_runtime(&workspace);
        Ok(json!({
            "workspace": workspace.to_ref_json(),
            "mode": "build",
            "slashCommands": builtin_slash_commands(self.options.dynamic_workflow_enabled)
        }))
    }

    // ── create / resume / list ─────────────────────────────────────────────

    /// Idempotently ensures a session exists across V4, SQLite and in-memory state.
    ///
    /// State machine:
    /// 1. deferred draft for this workspace → promote it (full persisted row,
    ///    entries, pending events, runtime meta; V4 `createSession` only when the
    ///    runtime does not already hold the session);
    /// 2. resident immediate session → return it (re-create V4 only when missing);
    /// 3. persisted row (not resident) → recover it, re-create V4 if missing,
    ///    backfill only missing/legacy row fields and entries, never overwrite
    ///    title/trace/soft-delete state and never append `session.resumed`;
    /// 4. no persisted row → create V4 session unless it already exists, then
    ///    persist the full row/entries/`session.created` event/runtime meta.
    ///
    /// Concurrent calls for the same session id are serialized by a per-session
    /// async lock; `proto.sessionAlreadyExists` from V4 is treated as success.
    pub async fn ensure_session_for_turn(
        &self,
        request: EnsureSessionRequest,
    ) -> ServiceResult<EnsuredSession> {
        let workspace_path = request.workspace_path.trim().to_string();
        if workspace_path.is_empty() {
            return Err(invalid_params("workspacePath must be a non-empty string"));
        }
        let session_id = request.session_id.trim().to_string();
        if session_id.is_empty() {
            return Err(invalid_params("sessionId must be a non-empty string"));
        }
        let mode = request.mode;
        if !is_valid_mode(&mode) {
            return Err(invalid_params(format!(
                "mode must be one of plan, build, edit, yolo, guarded, auto (got {mode})"
            )));
        }
        let workspace_identity = request
            .workspace_identity
            .as_deref()
            .map(str::trim)
            .filter(|identity| !identity.is_empty())
            .map(str::to_string);
        let model = match request.model {
            None | Some(Json::Null) => None,
            Some(value) => Some(
                normalize_model_selection(&value)
                    .map_err(|message| invalid_params(format!("model: {message}")))?,
            ),
        };
        let parent_session_id = request
            .parent_session_id
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string);
        let trace_id = request
            .trace_id
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string);
        let workspace = WorkspaceTargetData {
            workspace_path,
            workspace_identity,
            remote_session_id: None,
        };
        let workspace_key = workspace.workspace_key();
        let context = EnsureContext {
            workspace,
            workspace_key,
            session_id: session_id.clone(),
            mode,
            model,
            parent_session_id,
            trace_id,
        };
        let lock = self.session_lock(&session_id);
        let guard = lock.lock().await;
        let result = self.ensure_session_for_turn_locked(&context).await;
        drop(guard);
        self.release_session_lock(&session_id, &lock);
        result
    }

    async fn ensure_session_for_turn_locked(
        &self,
        ctx: &EnsureContext,
    ) -> Result<EnsuredSession, Error> {
        self.ensure_store()?;

        // 1) Deferred draft belonging to this workspace → promote it.
        let key = session_key(&ctx.workspace_key, &ctx.session_id);
        let has_draft = {
            let state = self.lock_state();
            state.deferred_drafts.contains(&key)
                && state.sessions.get(&ctx.session_id).is_some_and(|active| {
                    active.persistence == SessionPersistence::Deferred
                        && active.workspace_key() == ctx.workspace_key
                })
        };
        if has_draft {
            let promoted = self
                .promote_deferred_draft_locked(&ctx.workspace, &ctx.session_id)
                .await?;
            if promoted {
                let snapshot = self
                    .fetch_v4_snapshot(&ctx.session_id)
                    .await
                    .ok_or_else(|| v4_snapshot_unavailable_error(&ctx.session_id))?;
                return Ok(EnsuredSession {
                    session_id: ctx.session_id.clone(),
                    workspace_key: ctx.workspace_key.clone(),
                    created: true,
                    promoted: true,
                    resumed: false,
                    snapshot_revision: snapshot_revision(&snapshot),
                });
            }
        }

        // 2) Resident immediate session → idempotent return.
        let resident = {
            let state = self.lock_state();
            state.sessions.get(&ctx.session_id).cloned()
        };
        if let Some(active) = resident {
            if active.workspace_key() != ctx.workspace_key {
                return Err(workspace_mismatch_error(&ctx.session_id));
            }
            if active.persistence == SessionPersistence::Deferred {
                return Err(Error::new(format!(
                    "Deferred draft session `{}` is missing its workspace draft marker",
                    ctx.session_id
                )));
            }
            let context = format!("session={} ensure", ctx.session_id);
            let (snapshot, recreated) = self.ensure_active_v4_snapshot(&active, &context).await?;
            if recreated {
                let mut state = self.lock_state();
                if let Some(current) = state.sessions.get(&ctx.session_id) {
                    let mut updated = current.clone();
                    updated.v4_snapshot = Some(snapshot.clone());
                    if let Some(store) = state.store.as_ref() {
                        persist_runtime_meta(store, &updated)?;
                    }
                    state.sessions.insert(ctx.session_id.clone(), updated);
                }
            }
            return Ok(EnsuredSession {
                session_id: ctx.session_id.clone(),
                workspace_key: ctx.workspace_key.clone(),
                created: false,
                promoted: false,
                resumed: false,
                snapshot_revision: snapshot_revision(&snapshot),
            });
        }

        // 3) Persisted row (cold recovery).
        let row = {
            let state = self.lock_state();
            let store = state
                .store
                .as_ref()
                .ok_or_else(|| Error::new("session store is not initialized"))?;
            store.read_session_row(&ctx.session_id)?
        };
        if let Some(row) = row {
            if row.time_deleted.is_some() {
                return Err(session_not_found(&ctx.session_id));
            }
            ensure_row_workspace_matches(&row, &ctx.workspace)?;
            let (mut active, _messages) = {
                let state = self.lock_state();
                self.persisted_active(&state, &ctx.workspace, &ctx.session_id)?
            };
            // Fill missing metadata from the request; existing values win.
            if active.trace_id.is_empty() {
                if let Some(trace_id) = &ctx.trace_id {
                    active.trace_id = trace_id.clone();
                }
            }
            if active.parent_session_id.is_none() {
                if let Some(parent) = &ctx.parent_session_id {
                    active.parent_session_id = Some(parent.clone());
                }
            }
            if active.model.is_none() {
                if let Some(model) = &ctx.model {
                    active.model = Some(model.clone());
                }
            }
            self.ensure_workspace_runtime(&active.workspace);
            self.ensure_workspace_dirs(&active.workspace.workspace_path)?;
            let context = format!("session={} ensureResume", ctx.session_id);
            let (snapshot, _recreated) = self.ensure_active_v4_snapshot(&active, &context).await?;
            active.v4_snapshot = Some(snapshot.clone());
            let now = now_ms();
            {
                let mut state = self.lock_state();
                let store = state
                    .store
                    .as_ref()
                    .ok_or_else(|| Error::new("session store is not initialized"))?;
                let backfill = SessionRowBackfill {
                    project_id: Some(project_id_from_directory(&active.workspace.workspace_path)),
                    workspace_id: active.workspace.workspace_identity.clone(),
                    parent_id: active.parent_session_id.clone(),
                    trace_id: Some(active.trace_id.clone()).filter(|trace| !trace.is_empty()),
                    task_type: Some(active.kind.clone()),
                    path: Some(active.workspace.workspace_path.clone()),
                    permission_mode: Some(active.mode.clone()),
                    version: Some(APP_VERSION.to_string()),
                };
                store.backfill_session_row(&ctx.session_id, &backfill)?;
                let has_model_entry = store.read_model_selection(&ctx.session_id)?.is_some();
                if !has_model_entry && active.model.is_some() {
                    persist_model_entry(store, &active, now)?;
                }
                if !execution_entry_usable(store.read_execution_state(&ctx.session_id)?) {
                    persist_execution_entry(store, &active, now)?;
                }
                persist_runtime_meta(store, &active)?;
                state.sessions.insert(ctx.session_id.clone(), active);
            }
            return Ok(EnsuredSession {
                session_id: ctx.session_id.clone(),
                workspace_key: ctx.workspace_key.clone(),
                created: false,
                promoted: false,
                resumed: true,
                snapshot_revision: snapshot_revision(&snapshot),
            });
        }

        // 4) New session: create V4 session when missing, then persist everything.
        self.ensure_workspace_runtime(&ctx.workspace);
        self.ensure_workspace_dirs(&ctx.workspace.workspace_path)?;
        let now = now_ms();
        let mut active = ActiveSession {
            session_id: ctx.session_id.clone(),
            workspace: ctx.workspace.clone(),
            kind: "interactive".to_string(),
            parent_session_id: ctx.parent_session_id.clone(),
            trace_id: ctx
                .trace_id
                .clone()
                .unwrap_or_else(|| Uuid::new_v4().to_string()),
            title: DEFAULT_SESSION_TITLE.to_string(),
            title_source: "default".to_string(),
            mode: ctx.mode.clone(),
            model: ctx.model.clone(),
            state_revision: if ctx.model.is_some() { 1 } else { 0 },
            event_seq: 0,
            delivery_kind: None,
            persistence: SessionPersistence::Immediate,
            created_at: now,
            updated_at: now,
            closed: false,
            v4_snapshot: None,
            pending_messages: Vec::new(),
            pending_events: Vec::new(),
            pending_shared_context_entry: None,
        };
        let context = format!("session={} ensureCreate", ctx.session_id);
        let (snapshot, _v4_created) = self.ensure_active_v4_snapshot(&active, &context).await?;
        active.v4_snapshot = Some(snapshot.clone());
        {
            let mut state = self.lock_state();
            if state.sessions.contains_key(&ctx.session_id) {
                return Err(invalid_params("sessionId already exists"));
            }
            let store = state
                .store
                .as_ref()
                .ok_or_else(|| Error::new("session store is not initialized"))?;
            if store.read_session_row(&ctx.session_id)?.is_some() {
                return Err(invalid_params("sessionId already exists"));
            }
            persist_new_session_row(store, &active)?;
            persist_model_entry(store, &active, now)?;
            persist_execution_entry(store, &active, now)?;
            let event_payload = json!({ "mode": ctx.mode, "contextWindow": 0 });
            let event =
                Self::append_active_event(&mut active, "session.created", event_payload, now);
            store.append_event(&ctx.session_id, &event)?;
            persist_runtime_meta(store, &active)?;
            state.sessions.insert(ctx.session_id.clone(), active);
        }
        Ok(EnsuredSession {
            session_id: ctx.session_id.clone(),
            workspace_key: ctx.workspace_key.clone(),
            created: true,
            promoted: false,
            resumed: false,
            snapshot_revision: snapshot_revision(&snapshot),
        })
    }

    pub async fn create_session(&self, params: &Json) -> ServiceResult<Json> {
        self.ensure_store()?;
        let object = parse_object(params)?;
        let workspace = parse_workspace_target(params)?;
        let workspace_key = workspace.workspace_key();
        let session_id = optional_non_empty_string_param(object, "sessionId")?
            .unwrap_or_else(|| format!("sess_{}", Uuid::new_v4()));
        let persistence = match optional_string_param(object, "persistence")?.as_deref() {
            None | Some("immediate") => SessionPersistence::Immediate,
            Some("deferred") => SessionPersistence::Deferred,
            Some(other) => {
                return Err(invalid_params(format!(
                    "persistence must be immediate or deferred (got {other})"
                )))
            }
        };
        let mode = optional_string_param(object, "mode")?.unwrap_or_else(|| "build".to_string());
        if !is_valid_mode(&mode) {
            return Err(invalid_params(format!(
                "mode must be one of plan, build, edit, yolo, guarded, auto (got {mode})"
            )));
        }
        let parent_session_id = optional_non_empty_string_param(object, "parentSessionId")?;
        let trace_id = optional_non_empty_string_param(object, "sessionTraceId")?
            .unwrap_or_else(|| Uuid::new_v4().to_string());
        let requested_thought_level =
            optional_trimmed_non_empty_string_param(object, "thoughtLevel")?;
        let mut model = parse_model_param(object, "model", false)?;
        let extras = parse_create_extras(object)?;
        let imported_history = object
            .get("importedHistory")
            .filter(|value| !value.is_null());

        let mut thought_applied = false;
        if let Some(level) = &requested_thought_level {
            if let Some(selection) = model.as_mut() {
                if thought_level_supported(self.options.model_catalog.as_deref(), selection, level)
                {
                    set_selection_reasoning_level(selection, Some(level));
                    thought_applied = true;
                } else {
                    tracing::warn!(
                        requested_thought_level = %level,
                        "createSession skipped unsupported initial thought level"
                    );
                }
            } else {
                tracing::warn!(
                    requested_thought_level = %level,
                    "createSession skipped initial thought level without a model selection"
                );
            }
        }
        let now = now_ms();
        let imported_plan: Option<ImportedHistoryPlan> = match imported_history {
            Some(value) => plan_imported_history(
                &session_id,
                &workspace.workspace_path,
                value,
                model.as_ref(),
                &mode,
                now,
            )?,
            None => None,
        };
        // Duplicate check against resident sessions and any persisted row (including soft-deleted).
        {
            let state = self.lock_state();
            if state.sessions.contains_key(&session_id) {
                return Err(invalid_params("sessionId already exists"));
            }
            if state
                .deferred_drafts
                .contains(&session_key(&workspace_key, &session_id))
            {
                return Err(invalid_params("sessionId already exists"));
            }
            if let Some(store) = state.store.as_ref() {
                if store.read_session_row(&session_id)?.is_some() {
                    return Err(invalid_params("sessionId already exists"));
                }
            }
        }
        self.ensure_workspace_runtime(&workspace);
        self.ensure_workspace_dirs(&workspace.workspace_path)?;

        let (title, title_source, created_at, updated_at) = match &imported_plan {
            Some(plan) => (
                plan.title.clone(),
                plan.title_source.clone(),
                plan.created_at,
                plan.updated_at.max(plan.created_at),
            ),
            None => (
                DEFAULT_SESSION_TITLE.to_string(),
                "default".to_string(),
                now,
                now,
            ),
        };
        let mut state_revision = 0i64;
        if model.is_some() {
            state_revision += 1;
        }
        if thought_applied {
            state_revision += 1;
        }
        if imported_plan.is_some() {
            state_revision += 1;
        }

        let base_active = ActiveSession {
            session_id: session_id.clone(),
            workspace: workspace.clone(),
            kind: "interactive".to_string(),
            parent_session_id: parent_session_id.clone(),
            trace_id: trace_id.clone(),
            title: title.clone(),
            title_source: title_source.clone(),
            mode: mode.clone(),
            model: model.clone(),
            state_revision,
            event_seq: 0,
            delivery_kind: None,
            persistence,
            created_at,
            updated_at,
            closed: false,
            v4_snapshot: None,
            pending_messages: imported_plan
                .as_ref()
                .map(|plan| plan.messages.clone())
                .unwrap_or_default(),
            pending_events: Vec::new(),
            pending_shared_context_entry: imported_plan
                .as_ref()
                .and_then(|plan| plan.shared_context_entry.clone()),
        };

        if persistence == SessionPersistence::Deferred {
            let mut active = base_active;
            let event = Self::append_active_event(
                &mut active,
                "session.created",
                json!({ "mode": mode, "contextWindow": 0 }),
                now,
            );
            active.pending_events.push(event);
            let mut state = self.lock_state();
            state
                .deferred_drafts
                .insert(session_key(&workspace_key, &session_id));
            state.sessions.insert(session_id.clone(), active.clone());
            let snapshot =
                self.build_snapshot_for_locked(&state, &active, ModelAvailability::All, None)?;
            return Ok(snapshot);
        }

        // Immediate persistence: create the V4 runtime session first.
        let mut payload = Self::build_create_session_payload(
            &workspace_key,
            &workspace.workspace_path,
            &session_id,
            &mode,
            model.as_ref(),
        );
        if let Some(payload_object) = payload.as_object_mut() {
            if let Some(dirs) = &extras.additional_directories {
                payload_object.insert(
                    "additionalDirectories".to_string(),
                    Json::Array(dirs.iter().cloned().map(Json::String).collect()),
                );
            }
            if let Some(mcp_servers) = &extras.mcp_servers {
                payload_object.insert("mcpServers".to_string(), mcp_servers.clone());
            }
            if let Some(value) = extras.off_peak_tool_enabled {
                payload_object.insert("offPeakToolEnabled".to_string(), Json::Bool(value));
            }
            if let Some(value) = extras.dynamic_workflow_enabled {
                payload_object.insert("dynamicWorkflowEnabled".to_string(), Json::Bool(value));
            }
            if let Some(mode) = &extras.dynamic_workflow_mode {
                payload_object.insert(
                    "dynamicWorkflowMode".to_string(),
                    Json::String(mode.clone()),
                );
            }
        }
        let ack = submit_create_session_command(
            self.bridge.as_ref(),
            payload,
            &format!("session={session_id} create"),
        )
        .await?;
        let _created_id = created_session_id_from_ack(&ack, &session_id);
        let v4_snapshot = self.fetch_v4_snapshot(&session_id).await;
        let mut active = base_active;
        active.v4_snapshot = v4_snapshot;

        let mut state = self.lock_state();
        if state.sessions.contains_key(&session_id) {
            return Err(invalid_params("sessionId already exists"));
        }
        let store = state
            .store
            .as_ref()
            .ok_or_else(|| Error::new("session store is not initialized"))?;
        persist_new_session_row(store, &active)?;
        persist_model_entry(store, &active, now)?;
        persist_execution_entry(store, &active, now)?;
        if let Some(plan) = &imported_plan {
            for message in &plan.messages {
                store.upsert_message(&message.info)?;
                for part in &message.parts {
                    store.upsert_part(part)?;
                }
            }
            if let Some((entry_id, entry_data)) = &plan.shared_context_entry {
                store.upsert_session_entry(&NewSessionEntry {
                    id: entry_id.clone(),
                    session_id: session_id.clone(),
                    type_name: "v4/shared_context_import".to_string(),
                    time_created: plan.created_at,
                    time_updated: plan.updated_at,
                    data: entry_data.clone(),
                    is_model_selection: false,
                    touch_session: false,
                })?;
            }
        }
        let event = Self::append_active_event(
            &mut active,
            "session.created",
            json!({ "mode": mode, "contextWindow": 0 }),
            now,
        );
        store.append_event(&session_id, &event)?;
        persist_runtime_meta(store, &active)?;
        state.sessions.insert(session_id.clone(), active.clone());
        let snapshot =
            self.build_snapshot_for_locked(&state, &active, ModelAvailability::All, None)?;
        Ok(snapshot)
    }

    pub async fn resume_session(&self, params: &Json) -> ServiceResult<Json> {
        self.ensure_store()?;
        let object = parse_object(params)?;
        let (workspace_target, session_id) = parse_task_target(params)?;
        let requested_thought_level =
            optional_trimmed_non_empty_string_param(object, "thoughtLevel")?;
        let existing = {
            let state = self.lock_state();
            state
                .sessions
                .get(&session_id)
                .filter(|active| active.workspace_key() == workspace_target.workspace_key())
                .cloned()
        };
        if existing.is_some() {
            return self
                .maybe_replay_thought_level(&workspace_target, &session_id, requested_thought_level)
                .await;
        }
        let (mut active, messages) = {
            let state = self.lock_state();
            self.persisted_active(&state, &workspace_target, &session_id)?
        };
        self.ensure_workspace_runtime(&active.workspace);
        self.ensure_v4_session_present(&active, &format!("session={session_id} resume"))
            .await?;
        active.v4_snapshot = self.fetch_v4_snapshot(&session_id).await;
        let now = now_ms();
        let resumed_payload = json!({
            "directory": active.workspace.workspace_path,
            "interruptedToolCount": 0,
            "messageCount": messages.len(),
            "partCount": total_parts(&messages)
        });
        {
            let mut state = self.lock_state();
            let event =
                Self::append_active_event(&mut active, "session.resumed", resumed_payload, now);
            if let Some(store) = state.store.as_ref() {
                store.append_event(&session_id, &event)?;
                persist_runtime_meta(store, &active)?;
            }
            state.sessions.insert(session_id.clone(), active.clone());
        }
        let resume_workspace = WorkspaceTargetData {
            workspace_path: active.workspace.workspace_path.clone(),
            workspace_identity: active.workspace.workspace_identity.clone(),
            remote_session_id: active.workspace.remote_session_id.clone(),
        };
        self.maybe_replay_thought_level(&resume_workspace, &session_id, requested_thought_level)
            .await
    }

    pub async fn list_sessions(&self, params: &Json) -> ServiceResult<Json> {
        self.ensure_store()?;
        let object = parse_object(params)?;
        let workspace = parse_optional_workspace_target(params)?;
        // Upstream listSessions defaults the page size to 50.
        let limit = Some(optional_positive_limit_param(object, "limit")?.unwrap_or(50));
        let session_ids = optional_string_array_param(object, "sessionIds")?;
        let state = self.lock_state();
        let store = state
            .store
            .as_ref()
            .ok_or_else(|| Error::new("session store is not initialized"))?;
        let rows = store.list_session_rows(
            workspace
                .as_ref()
                .map(|workspace| workspace.workspace_path.as_str()),
            session_ids.as_deref(),
            limit,
        )?;
        let mut stored_ids: HashSet<String> = HashSet::new();
        let mut sessions = Vec::with_capacity(rows.len());
        for row in &rows {
            stored_ids.insert(row.id.clone());
            sessions.push(self.session_info_from_row(&state, row, workspace.as_ref())?);
        }
        if session_ids.is_none() {
            for active in state.sessions.values() {
                if active.persistence == SessionPersistence::Deferred {
                    continue;
                }
                if !is_task_list_session_kind(&active.kind) {
                    continue;
                }
                if stored_ids.contains(&active.session_id) {
                    continue;
                }
                if let Some(workspace) = &workspace {
                    if workspace.workspace_key() != active.workspace_key() {
                        continue;
                    }
                }
                let status = projection_status(active);
                sessions.push(build_session_info(&SessionInfoInput {
                    session_id: &active.session_id,
                    workspace: &active.workspace,
                    parent_session_id: active.parent_session_id.as_deref(),
                    trace_id: Some(active.trace_id.as_str()),
                    session_kind: &active.kind,
                    title: &active.title,
                    title_source: Some(active.title_source.as_str()),
                    mode: &active.mode,
                    status,
                    model: active.model.as_ref(),
                    created_at: active.created_at,
                    updated_at: active.updated_at,
                }));
            }
        }
        Ok(Json::Array(sessions))
    }

    // ── reads ──────────────────────────────────────────────────────────────

    pub async fn read_session(&self, params: &Json) -> ServiceResult<Json> {
        self.ensure_store()?;
        let object = parse_object(params)?;
        let (workspace, session_id) = parse_task_target(params)?;
        let delivery_kind = match optional_string_param(object, "deliveryKind")? {
            Some(value) => {
                if !is_valid_delivery_kind(&value) {
                    return Err(invalid_params(format!(
                        "deliveryKind must be desktop-continuous or web-remote-replayable (got {value})"
                    )));
                }
                Some(value)
            }
            None => None,
        };
        let message_limit = optional_positive_limit_param(object, "messageLimit")?;
        let mut state = self.lock_state();
        let mut active = self.require_active(&state, &workspace, &session_id)?;
        if let Some(delivery_kind) = delivery_kind {
            if active.delivery_kind.as_deref() != Some(delivery_kind.as_str()) {
                active.delivery_kind = Some(delivery_kind);
                if active.persistence == SessionPersistence::Immediate {
                    if let Some(store) = state.store.as_ref() {
                        persist_runtime_meta(store, &active)?;
                    }
                }
                state.sessions.insert(session_id.clone(), active.clone());
            }
        }
        self.build_snapshot_for_locked(&state, &active, ModelAvailability::Current, message_limit)
    }

    pub async fn read_session_messages(&self, params: &Json) -> ServiceResult<Json> {
        self.ensure_store()?;
        let object = parse_object(params)?;
        let (workspace, session_id) = parse_task_target(params)?;
        let after_message_id = optional_non_empty_string_param(object, "afterMessageId")?;
        let limit = optional_positive_limit_param(object, "limit")?;
        let direction = match optional_string_param(object, "direction")? {
            None => "backward".to_string(),
            Some(value) if value == "forward" || value == "backward" => value,
            Some(other) => {
                return Err(invalid_params(format!(
                    "direction must be forward or backward (got {other})"
                )))
            }
        };
        let state = self.lock_state();
        let active = state
            .sessions
            .get(&session_id)
            .filter(|active| active.workspace_key() == workspace.workspace_key())
            .cloned();
        let core_messages: Vec<CoreMessageWithParts> = match (&active, direction.as_str()) {
            (Some(active), _) => self.active_core_messages(&state, active)?,
            (None, "forward") => {
                let store = state
                    .store
                    .as_ref()
                    .ok_or_else(|| Error::new("session store is not initialized"))?;
                let row = store.read_session_row(&session_id)?;
                if row
                    .as_ref()
                    .map(|row| row.time_deleted.is_some())
                    .unwrap_or(true)
                {
                    return Err(session_not_available(&session_id));
                }
                store.read_messages(&session_id)?
            }
            (None, _) => return Err(session_not_active(&session_id)),
        };
        let mut messages: Vec<Json> = core_messages
            .iter()
            .map(map_core_message_to_protocol)
            .collect();
        if direction == "forward" {
            messages.retain(is_transcript_visible_protocol_message);
        }
        let cursor_index = after_message_id.as_ref().and_then(|cursor| {
            messages.iter().position(|message| {
                message.pointer("/info/messageId").and_then(Json::as_str) == Some(cursor.as_str())
            })
        });
        if direction == "forward" && after_message_id.is_some() && cursor_index.is_none() {
            return Err(invalid_params("Message cursor is no longer available"));
        }
        let mut messages = match cursor_index {
            Some(index) => messages.split_off(index + 1),
            None => messages,
        };
        if let Some(limit) = limit {
            if direction == "forward" {
                if messages.len() > limit {
                    messages.truncate(limit);
                }
            } else if messages.len() > limit {
                messages = messages.split_off(messages.len() - limit);
            }
        }
        Ok(Json::Array(messages))
    }

    pub async fn read_session_events(&self, params: &Json) -> ServiceResult<Json> {
        self.ensure_store()?;
        let object = parse_object(params)?;
        let (workspace, session_id) = parse_task_target(params)?;
        let after_seq = optional_i64_param(object, "afterSeq")?;
        if let Some(after_seq) = after_seq {
            if after_seq < 0 {
                return Err(invalid_params("afterSeq must be a non-negative integer"));
            }
        }
        let limit = optional_positive_limit_param(object, "limit")?;
        let state = self.lock_state();
        let active = self.require_active(&state, &workspace, &session_id)?;
        let events: Vec<Json> = match active.persistence {
            SessionPersistence::Deferred => active
                .pending_events
                .iter()
                .filter(|event| {
                    let seq = event.get("seq").and_then(Json::as_i64).unwrap_or(0);
                    after_seq.map(|after| seq > after).unwrap_or(true)
                })
                .take(limit.unwrap_or(usize::MAX))
                .cloned()
                .collect(),
            SessionPersistence::Immediate => {
                let store = state
                    .store
                    .as_ref()
                    .ok_or_else(|| Error::new("session store is not initialized"))?;
                store.read_events(&session_id, after_seq, limit)?
            }
        };
        Ok(Json::Array(events))
    }

    // ── deferred draft lifecycle ───────────────────────────────────────────

    pub async fn promote_deferred_draft_session(&self, params: &Json) -> ServiceResult<()> {
        self.ensure_store()?;
        let (workspace, session_id) = parse_task_target(params)?;
        self.promote_deferred_draft_locked(&workspace, &session_id)
            .await?;
        Ok(())
    }

    /// Promotes a matching deferred draft into a persisted immediate session.
    /// Returns `true` when a draft was promoted.
    async fn promote_deferred_draft_locked(
        &self,
        workspace: &WorkspaceTargetData,
        session_id: &str,
    ) -> Result<bool, Error> {
        let key = session_key(&workspace.workspace_key(), session_id);
        let draft = {
            let mut state = self.lock_state();
            let is_draft = state.deferred_drafts.contains(&key);
            let active = state.sessions.get(session_id).cloned();
            match active {
                Some(active) if is_draft && active.persistence == SessionPersistence::Deferred => {
                    Some(active)
                }
                _ => {
                    if is_draft {
                        state.deferred_drafts.remove(&key);
                    }
                    None
                }
            }
        };
        let Some(mut active) = draft else {
            return Ok(false);
        };
        if active.workspace_key() != workspace.workspace_key() {
            return Ok(false);
        }
        // The native agent service may create the in-memory V4 conversation for a
        // draft prewarm before promotion. Only submit `createSession` when the
        // runtime does not already hold that session; otherwise V4 rejects with
        // `proto.sessionAlreadyExists` and promotion would fail.
        self.ensure_v4_session_present(
            &active,
            &format!("session={session_id} promoteDeferredDraft"),
        )
        .await?;
        active.v4_snapshot = self.fetch_v4_snapshot(session_id).await;
        let now = now_ms();
        let mut state = self.lock_state();
        let store = state
            .store
            .as_ref()
            .ok_or_else(|| Error::new("session store is not initialized"))?;
        persist_new_session_row(store, &active)?;
        persist_model_entry(store, &active, now)?;
        persist_execution_entry(store, &active, now)?;
        for message in &active.pending_messages {
            store.upsert_message(&message.info)?;
            for part in &message.parts {
                store.upsert_part(part)?;
            }
        }
        if let Some((entry_id, entry_data)) = &active.pending_shared_context_entry {
            store.upsert_session_entry(&NewSessionEntry {
                id: entry_id.clone(),
                session_id: session_id.to_string(),
                type_name: "v4/shared_context_import".to_string(),
                time_created: active.created_at,
                time_updated: active.updated_at,
                data: entry_data.clone(),
                is_model_selection: false,
                touch_session: false,
            })?;
        }
        for event in &active.pending_events {
            store.append_event(session_id, event)?;
        }
        active.persistence = SessionPersistence::Immediate;
        active.pending_messages.clear();
        active.pending_shared_context_entry = None;
        active.pending_events.clear();
        persist_runtime_meta(store, &active)?;
        state.deferred_drafts.remove(&key);
        state.sessions.insert(session_id.to_string(), active);
        Ok(true)
    }

    pub async fn close_deferred_draft_session(&self, params: &Json) -> ServiceResult<bool> {
        let (workspace, session_id) = parse_task_target(params)?;
        let key = session_key(&workspace.workspace_key(), &session_id);
        let mut state = self.lock_state();
        let matches = state
            .sessions
            .get(&session_id)
            .map(|active| {
                active.persistence == SessionPersistence::Deferred
                    && active.workspace_key() == workspace.workspace_key()
            })
            .unwrap_or(false);
        if !matches {
            return Ok(false);
        }
        state.sessions.remove(&session_id);
        state.deferred_drafts.remove(&key);
        Ok(true)
    }

    pub async fn close_session(&self, params: &Json) -> ServiceResult<()> {
        self.ensure_store()?;
        let (workspace, session_id) = parse_task_target(params)?;
        let workspace_key = workspace.workspace_key();
        let key = session_key(&workspace_key, &session_id);
        let active = {
            let mut state = self.lock_state();
            state.deferred_drafts.remove(&key);
            state
                .sessions
                .get(&session_id)
                .filter(|active| active.workspace_key() == workspace_key)
                .cloned()
                .ok_or_else(|| session_not_active(&session_id))?
        };
        if active.persistence == SessionPersistence::Deferred {
            let mut state = self.lock_state();
            state.sessions.remove(&session_id);
            state.deferred_drafts.remove(&key);
            return Ok(());
        }
        submit_delete_session_command(
            self.bridge.as_ref(),
            &session_id,
            &format!("session={session_id} close"),
        )
        .await?;
        let now = now_ms();
        let mut state = self.lock_state();
        let Some(mut current) = state.sessions.get(&session_id).cloned() else {
            return Ok(());
        };
        current.closed = true;
        let event = Self::append_active_event(&mut current, "session.closed", json!({}), now);
        let store = state
            .store
            .as_ref()
            .ok_or_else(|| Error::new("session store is not initialized"))?;
        store.append_event(&session_id, &event)?;
        persist_runtime_meta(store, &current)?;
        state.sessions.remove(&session_id);
        Ok(())
    }

    // ── state mutations ────────────────────────────────────────────────────

    pub async fn set_model(&self, params: &Json) -> ServiceResult<Json> {
        self.ensure_store()?;
        let object = parse_object(params)?;
        let (workspace, session_id) = parse_task_target(params)?;
        let model = parse_model_param(object, "model", true)?
            .ok_or_else(|| invalid_params("model is required"))?;
        let expected_revision = optional_i64_param(object, "expectedRevision")?;
        let active = {
            let state = self.lock_state();
            let active = self.require_active(&state, &workspace, &session_id)?;
            if let Some(expected) = expected_revision {
                if expected != active.state_revision {
                    return Err(revision_mismatch(active.state_revision, expected));
                }
            }
            active
        };
        let mut v4_snapshot = active.v4_snapshot.clone();
        if active.persistence == SessionPersistence::Immediate {
            let provider = selection_provider_id(&model);
            let model_id = selection_model_id(&model);
            let thought = selection_reasoning_level(&model).unwrap_or("");
            // `switchModelConfig` may already have been applied by the UI
            // through the V4 command path. Skip the redundant CAS in that case
            // and only persist the selection into the session database.
            let already_applied = self
                .bridge
                .conversation_snapshot(&session_id)
                .await
                .is_some_and(|snapshot| {
                    snapshot.config.provider == provider
                        && snapshot.config.model == model_id
                        && (thought.is_empty() || snapshot.config.thought == thought)
                });
            if !already_applied {
                submit_switch_model_config_command(
                    self.bridge.as_ref(),
                    &session_id,
                    provider,
                    model_id,
                    thought,
                    &format!("session={session_id} model={provider}/{model_id}"),
                )
                .await?;
            }
            v4_snapshot = self.fetch_v4_snapshot(&session_id).await;
        }
        let now = now_ms();
        let mut state = self.lock_state();
        let current = state
            .sessions
            .get(&session_id)
            .cloned()
            .ok_or_else(|| session_not_active(&session_id))?;
        if current.workspace_key() != workspace.workspace_key() {
            return Err(session_not_active(&session_id));
        }
        if let Some(expected) = expected_revision {
            if expected != current.state_revision {
                return Err(revision_mismatch(current.state_revision, expected));
            }
        }
        let mut active = current;
        active.model = Some(model);
        active.state_revision += 1;
        active.v4_snapshot = v4_snapshot;
        let model_payload = active.model.clone().unwrap_or(Json::Null);
        let event = Self::append_active_event(
            &mut active,
            "session.updated",
            json!({ "reason": "model_changed", "model": model_payload }),
            now,
        );
        let active = self.commit_active_state(&mut state, active, event, now, true)?;
        self.build_snapshot_for_locked(&state, &active, ModelAvailability::Current, None)
    }

    pub async fn set_thought_level(&self, params: &Json) -> ServiceResult<Json> {
        self.ensure_store()?;
        let object = parse_object(params)?;
        let (workspace, session_id) = parse_task_target(params)?;
        let thought_level = match object.get("thoughtLevel") {
            None | Some(Json::Null) => {
                return Err(protocol_error(-32602, "thoughtLevel is required"))
            }
            Some(Json::String(text)) => {
                let trimmed = text.trim();
                if trimmed.is_empty() {
                    return Err(protocol_error(-32602, "thoughtLevel is required"));
                }
                trimmed.to_string()
            }
            Some(_) => return Err(invalid_params("thoughtLevel must be a string")),
        };
        let expected_revision = optional_i64_param(object, "expectedRevision")?;
        let active = {
            let state = self.lock_state();
            let active = self.require_active(&state, &workspace, &session_id)?;
            if let Some(expected) = expected_revision {
                if expected != active.state_revision {
                    return Err(revision_mismatch(active.state_revision, expected));
                }
            }
            active
        };
        let Some(current_model) = active.model.clone() else {
            return Err(Error::new(
                "Select a model before choosing reasoning effort",
            ));
        };
        if let Some(catalog) = self.options.model_catalog.as_deref() {
            let levels = catalog.thought_levels(&current_model);
            if !levels.iter().any(|level| level == &thought_level) {
                return Err(Error::new(format!(
                    "Unsupported reasoning effort: {thought_level}"
                )));
            }
        }
        let mut next_model = current_model;
        set_selection_reasoning_level(&mut next_model, Some(&thought_level));
        let mut v4_snapshot = active.v4_snapshot.clone();
        if active.persistence == SessionPersistence::Immediate {
            submit_switch_model_config_command(
                self.bridge.as_ref(),
                &session_id,
                selection_provider_id(&next_model),
                selection_model_id(&next_model),
                &thought_level,
                &format!("session={session_id} thought={thought_level}"),
            )
            .await?;
            v4_snapshot = self.fetch_v4_snapshot(&session_id).await;
        }
        let now = now_ms();
        let mut state = self.lock_state();
        let current = state
            .sessions
            .get(&session_id)
            .cloned()
            .ok_or_else(|| session_not_active(&session_id))?;
        if current.workspace_key() != workspace.workspace_key() {
            return Err(session_not_active(&session_id));
        }
        if let Some(expected) = expected_revision {
            if expected != current.state_revision {
                return Err(revision_mismatch(current.state_revision, expected));
            }
        }
        let mut active = current;
        active.model = Some(next_model);
        active.state_revision += 1;
        active.v4_snapshot = v4_snapshot;
        let event = Self::append_active_event(
            &mut active,
            "session.updated",
            json!({ "reason": "thought_level_changed", "thoughtLevel": thought_level }),
            now,
        );
        let active = self.commit_active_state(&mut state, active, event, now, true)?;
        self.build_snapshot_for_locked(&state, &active, ModelAvailability::Current, None)
    }

    pub async fn set_mode(&self, params: &Json) -> ServiceResult<Json> {
        self.ensure_store()?;
        let object = parse_object(params)?;
        let (workspace, session_id) = parse_task_target(params)?;
        let mode = optional_string_param(object, "mode")?.unwrap_or_default();
        if !is_valid_mode(&mode) {
            return Err(invalid_params(format!(
                "mode must be one of plan, build, edit, yolo, guarded, auto (got {mode})"
            )));
        }
        let expected_revision = optional_i64_param(object, "expectedRevision")?;
        let active = {
            let state = self.lock_state();
            let active = self.require_active(&state, &workspace, &session_id)?;
            if let Some(expected) = expected_revision {
                if expected != active.state_revision {
                    return Err(revision_mismatch(active.state_revision, expected));
                }
            }
            active
        };
        let mut v4_snapshot = active.v4_snapshot.clone();
        if active.persistence == SessionPersistence::Immediate && mode != "auto" {
            // v4 command value domain intentionally excludes `auto`; upstream keeps
            // auto on the legacy path, which we mirror by updating host state only.
            submit_switch_collaboration_mode_command(
                self.bridge.as_ref(),
                &session_id,
                &mode,
                &format!("session={session_id} mode={mode}"),
            )
            .await?;
            v4_snapshot = self.fetch_v4_snapshot(&session_id).await;
        }
        let now = now_ms();
        let mut state = self.lock_state();
        let current = state
            .sessions
            .get(&session_id)
            .cloned()
            .ok_or_else(|| session_not_active(&session_id))?;
        if current.workspace_key() != workspace.workspace_key() {
            return Err(session_not_active(&session_id));
        }
        if let Some(expected) = expected_revision {
            if expected != current.state_revision {
                return Err(revision_mismatch(current.state_revision, expected));
            }
        }
        let mut active = current;
        active.mode = mode.clone();
        active.state_revision += 1;
        active.v4_snapshot = v4_snapshot;
        let event = Self::append_active_event(
            &mut active,
            "session.updated",
            json!({ "reason": "mode_changed", "mode": mode }),
            now,
        );
        let active = self.commit_active_state(&mut state, active, event, now, true)?;
        if active.persistence == SessionPersistence::Immediate {
            if let Some(store) = state.store.as_ref() {
                store.update_session_permission_mode(&session_id, &mode)?;
            }
        }
        self.build_snapshot_for_locked(&state, &active, ModelAvailability::Current, None)
    }

    // ── provider runtime headers ───────────────────────────────────────────

    /// Registers a pending provider runtime headers request so the renderer can
    /// answer it through `respondProviderRuntimeHeaders`.
    pub fn register_provider_runtime_headers_request(
        &self,
        request: ProviderRuntimeHeadersRequest,
    ) {
        let key = request.pending_key();
        let mut state = self.lock_state();
        state.pending_provider_headers.insert(
            key,
            PendingProviderRuntimeHeadersEntry {
                request,
                responding: false,
            },
        );
    }

    pub async fn respond_provider_runtime_headers(&self, params: &Json) -> ServiceResult<()> {
        let object = parse_object(params)?;
        let (workspace, session_id) = parse_task_target(params)?;
        let request_id = optional_non_empty_string_param(object, "requestId")?
            .ok_or_else(|| invalid_params("requestId must be a non-empty string"))?;
        let response = object
            .get("response")
            .and_then(Json::as_object)
            .ok_or_else(|| invalid_params("response must be an object"))?;
        let headers_applied = match response.get("headersApplied") {
            Some(Json::Bool(value)) => *value,
            _ => return Err(invalid_params("response.headersApplied must be a boolean")),
        };
        let _runtime_provider_headers: BTreeMap<String, String> =
            match response.get("runtimeProviderHeaders") {
                None | Some(Json::Null) => BTreeMap::new(),
                Some(Json::Object(headers)) => {
                    let mut map = BTreeMap::new();
                    for (name, value) in headers {
                        match value {
                            Json::String(text) => {
                                map.insert(name.clone(), text.clone());
                            }
                            _ => {
                                return Err(invalid_params(
                                    "response.runtimeProviderHeaders values must be strings",
                                ))
                            }
                        }
                    }
                    map
                }
                Some(_) => {
                    return Err(invalid_params(
                        "response.runtimeProviderHeaders must be an object",
                    ))
                }
            };
        let error_message = match response.get("errorMessage") {
            None | Some(Json::Null) => None,
            Some(Json::String(text)) => Some(text.clone()),
            Some(_) => return Err(invalid_params("response.errorMessage must be a string")),
        };
        let key = format!(
            "{}\0{}\0{}",
            workspace.workspace_key(),
            session_id,
            request_id
        );
        let request = {
            let state = self.lock_state();
            state
                .pending_provider_headers
                .get(&key)
                .map(|entry| entry.request.clone())
        };
        let Some(request) = request else {
            return Err(Error::new(format!(
                "WitCode provider runtime headers request not found: {request_id}"
            )));
        };
        if !request.interaction_required {
            return Err(Error::new(
                "Provider runtime headers request does not require interaction",
            ));
        }
        {
            let mut state = self.lock_state();
            let Some(entry) = state.pending_provider_headers.get_mut(&key) else {
                return Err(Error::new(format!(
                    "WitCode provider runtime headers request not found: {request_id}"
                )));
            };
            if entry.responding {
                return Err(Error::new(format!(
                    "WitCode provider runtime headers response already pending: {request_id}"
                )));
            }
            if self.options.provider_runtime_headers_responder.is_none() {
                return Err(Error::new(
                    "Provider runtime headers responder is not configured",
                ));
            }
            entry.responding = true;
        }
        let responder = self
            .options
            .provider_runtime_headers_responder
            .as_ref()
            .expect("responder presence checked above");
        if !headers_applied {
            {
                let mut state = self.lock_state();
                state.pending_provider_headers.remove(&key);
            }
            return responder
                .respond(
                    &request,
                    ProviderRuntimeHeadersResponderResponse::NotApplied { error_message },
                )
                .await
                .map_err(|message| {
                    Error::new(format!(
                        "Provider runtime headers response failed: {message}"
                    ))
                });
        }
        // headersApplied = true: resolve account auth, then apply the request
        // verification allowlist (the upstream placeholder allows no UI headers,
        // so only resolved account auth headers are forwarded).
        let auth_result = responder.resolve_account_request_auth(&request).await;
        let responder_response = match auth_result {
            Ok(account_auth) => {
                let request_auth = account_auth.map(|mut auth| {
                    auth.headers.retain(|_, value| !value.is_empty());
                    auth
                });
                match request_auth.filter(ProviderRequestAuth::has_material) {
                    Some(auth) => {
                        ProviderRuntimeHeadersResponderResponse::Applied { request_auth: auth }
                    }
                    None => ProviderRuntimeHeadersResponderResponse::NotApplied {
                        error_message: Some("Provider request auth is missing".to_string()),
                    },
                }
            }
            Err(message) => ProviderRuntimeHeadersResponderResponse::NotApplied {
                error_message: Some(message),
            },
        };
        {
            let mut state = self.lock_state();
            state.pending_provider_headers.remove(&key);
        }
        responder
            .respond(&request, responder_response)
            .await
            .map_err(|message| {
                Error::new(format!(
                    "Provider runtime headers response failed: {message}"
                ))
            })?;
        Ok(())
    }
}

// ── persistence helpers ─────────────────────────────────────────────────────

fn session_key(workspace_key: &str, session_id: &str) -> String {
    format!("{workspace_key}\0{session_id}")
}

fn snapshot_revision(snapshot: &Json) -> i64 {
    snapshot.get("revision").and_then(Json::as_i64).unwrap_or(0)
}

fn execution_entry_usable(execution: Option<(Option<String>, Option<bool>)>) -> bool {
    match execution {
        Some((Some(mode), _)) if is_valid_mode(&mode) => true,
        Some((_, Some(true))) => true,
        _ => false,
    }
}

fn workspace_mismatch_error(session_id: &str) -> Error {
    invalid_params(format!(
        "sessionId `{session_id}` is bound to a different workspace"
    ))
}

fn v4_snapshot_unavailable_error(session_id: &str) -> Error {
    Error::new(format!(
        "V4 session `{session_id}` snapshot is unavailable after ensure"
    ))
}

/// Existing rows are bound to a workspace by `workspace_id` when present, or by
/// their directory for legacy/incomplete rows. Only a mismatch is rejected.
fn ensure_row_workspace_matches(
    row: &PersistedSession,
    workspace: &WorkspaceTargetData,
) -> Result<(), Error> {
    let row_identity = row
        .workspace_id
        .as_deref()
        .map(str::trim)
        .filter(|identity| !identity.is_empty());
    let matches = match row_identity {
        Some(identity) => workspace.workspace_identity.as_deref() == Some(identity),
        None => row.directory == workspace.workspace_path,
    };
    if matches {
        Ok(())
    } else {
        Err(workspace_mismatch_error(&row.id))
    }
}

fn persist_runtime_meta(store: &SessionStore, active: &ActiveSession) -> Result<(), Error> {
    store.upsert_runtime_meta(
        &active.session_id,
        &RuntimeMeta {
            state_revision: active.state_revision,
            event_seq: active.event_seq,
            delivery_kind: active.delivery_kind.clone(),
            closed: active.closed,
            remote_session_id: active.workspace.remote_session_id.clone(),
            v4_snapshot: active.v4_snapshot.clone(),
            updated_at: active.updated_at,
        },
    )
}

fn persist_model_entry(
    store: &SessionStore,
    active: &ActiveSession,
    now: i64,
) -> Result<(), Error> {
    let Some(selection) = &active.model else {
        return Ok(());
    };
    store.upsert_session_entry(&NewSessionEntry {
        id: format!("{}:runtime-model-selection", active.session_id),
        session_id: active.session_id.clone(),
        type_name: "runtime/model_selection".to_string(),
        time_created: now,
        time_updated: now,
        data: session_entry_model_selection_data(selection),
        is_model_selection: true,
        touch_session: false,
    })
}

fn execution_state_data(mode: &str) -> Json {
    if mode == "plan" {
        json!({ "mode": "build", "planEnabled": true })
    } else {
        json!({ "mode": mode, "planEnabled": false })
    }
}

fn persist_execution_entry(
    store: &SessionStore,
    active: &ActiveSession,
    now: i64,
) -> Result<(), Error> {
    store.upsert_session_entry(&NewSessionEntry {
        id: format!("{}:runtime-execution-state", active.session_id),
        session_id: active.session_id.clone(),
        type_name: "runtime/execution_state".to_string(),
        time_created: now,
        time_updated: now,
        data: execution_state_data(&active.mode),
        is_model_selection: false,
        touch_session: false,
    })
}

fn persist_new_session_row(store: &SessionStore, active: &ActiveSession) -> Result<(), Error> {
    let workspace = &active.workspace;
    store.insert_session_row(&NewSessionRow {
        id: active.session_id.clone(),
        project_id: project_id_from_directory(&workspace.workspace_path),
        workspace_id: workspace
            .workspace_identity
            .clone()
            .map(|identity| identity.trim().to_string())
            .filter(|identity| !identity.is_empty()),
        parent_id: active.parent_session_id.clone(),
        trace_id: Some(active.trace_id.clone()).filter(|trace| !trace.is_empty()),
        task_type: active.kind.clone(),
        directory: workspace.workspace_path.clone(),
        path: Some(workspace.workspace_path.clone()),
        title: active.title.clone(),
        title_source: active.title_source.clone(),
        version: APP_VERSION.to_string(),
        permission_mode: active.mode.clone(),
        time_created: active.created_at,
        time_updated: active.updated_at,
    })
}

// ── parameter parsing helpers ───────────────────────────────────────────────

fn parse_object(params: &Json) -> Result<&Map<String, Json>, Error> {
    params
        .as_object()
        .ok_or_else(|| invalid_params("params must be an object"))
}

fn json_to_i64(value: &Json) -> Option<i64> {
    if let Some(integer) = value.as_i64() {
        return Some(integer);
    }
    if let Some(integer) = value.as_u64() {
        return i64::try_from(integer).ok();
    }
    let float = value.as_f64()?;
    if float.is_finite() && float.fract() == 0.0 && float.abs() <= 9_007_199_254_740_991.0 {
        Some(float as i64)
    } else {
        None
    }
}

fn optional_i64_param(object: &Map<String, Json>, key: &str) -> Result<Option<i64>, Error> {
    match object.get(key) {
        None | Some(Json::Null) => Ok(None),
        Some(value) => json_to_i64(value)
            .map(Some)
            .ok_or_else(|| invalid_params(format!("{key} must be an integer"))),
    }
}

fn optional_positive_limit_param(
    object: &Map<String, Json>,
    key: &str,
) -> Result<Option<usize>, Error> {
    match optional_i64_param(object, key)? {
        None => Ok(None),
        Some(value) if value > 0 => usize::try_from(value)
            .map(Some)
            .map_err(|_| invalid_params(format!("{key} is too large"))),
        Some(_) => Err(invalid_params(format!("{key} must be a positive integer"))),
    }
}

fn optional_string_param(object: &Map<String, Json>, key: &str) -> Result<Option<String>, Error> {
    match object.get(key) {
        None | Some(Json::Null) => Ok(None),
        Some(Json::String(text)) => Ok(Some(text.clone())),
        Some(_) => Err(invalid_params(format!("{key} must be a string"))),
    }
}

fn optional_non_empty_string_param(
    object: &Map<String, Json>,
    key: &str,
) -> Result<Option<String>, Error> {
    match optional_string_param(object, key)? {
        None => Ok(None),
        Some(text) => {
            if text.trim().is_empty() {
                Err(invalid_params(format!("{key} must be a non-empty string")))
            } else {
                Ok(Some(text))
            }
        }
    }
}

fn optional_trimmed_non_empty_string_param(
    object: &Map<String, Json>,
    key: &str,
) -> Result<Option<String>, Error> {
    match optional_non_empty_string_param(object, key)? {
        None => Ok(None),
        Some(text) => Ok(Some(text.trim().to_string())),
    }
}

fn optional_bool_param(object: &Map<String, Json>, key: &str) -> Result<Option<bool>, Error> {
    match object.get(key) {
        None | Some(Json::Null) => Ok(None),
        Some(Json::Bool(value)) => Ok(Some(*value)),
        Some(_) => Err(invalid_params(format!("{key} must be a boolean"))),
    }
}

fn optional_string_array_param(
    object: &Map<String, Json>,
    key: &str,
) -> Result<Option<Vec<String>>, Error> {
    match object.get(key) {
        None | Some(Json::Null) => Ok(None),
        Some(Json::Array(items)) => {
            let mut values = Vec::with_capacity(items.len());
            for item in items {
                match item {
                    Json::String(text) if !text.trim().is_empty() => values.push(text.clone()),
                    _ => {
                        return Err(invalid_params(format!(
                            "{key} must be an array of non-empty strings"
                        )))
                    }
                }
            }
            Ok(Some(values))
        }
        Some(_) => Err(invalid_params(format!("{key} must be an array"))),
    }
}

fn parse_workspace_target(params: &Json) -> Result<WorkspaceTargetData, Error> {
    let object = parse_object(params)?;
    let source = workspace_source_object(object);
    let workspace_path = match source.get("workspacePath") {
        Some(Json::String(text)) if !text.trim().is_empty() => text.trim().to_string(),
        _ => return Err(invalid_params("workspacePath must be a non-empty string")),
    };
    let workspace_identity = match source.get("workspaceIdentity") {
        None | Some(Json::Null) => None,
        Some(Json::String(text)) => {
            let trimmed = text.trim();
            if trimmed.is_empty() {
                return Err(invalid_params(
                    "workspaceIdentity must be a non-empty string",
                ));
            }
            Some(trimmed.to_string())
        }
        Some(_) => return Err(invalid_params("workspaceIdentity must be a string")),
    };
    let remote_session_id = match source.get("remoteSessionId") {
        None | Some(Json::Null) => None,
        Some(Json::String(text)) => {
            let trimmed = text.trim();
            if trimmed.is_empty() {
                return Err(invalid_params("remoteSessionId must be a non-empty string"));
            }
            Some(trimmed.to_string())
        }
        Some(_) => return Err(invalid_params("remoteSessionId must be a string")),
    };
    Ok(WorkspaceTargetData {
        workspace_path,
        workspace_identity,
        remote_session_id,
    })
}

fn workspace_source_object(object: &Map<String, Json>) -> &Map<String, Json> {
    let has_top_level = object.contains_key("workspacePath")
        || object.contains_key("workspaceIdentity")
        || object.contains_key("remoteSessionId");
    if has_top_level {
        return object;
    }
    if let Some(Json::Object(inner)) = object.get("workspace") {
        return inner;
    }
    object
}

fn parse_optional_workspace_target(params: &Json) -> Result<Option<WorkspaceTargetData>, Error> {
    let object = parse_object(params)?;
    let source = workspace_source_object(object);
    let has_workspace_field = source.contains_key("workspacePath")
        || source.contains_key("workspaceIdentity")
        || source.contains_key("remoteSessionId");
    if !has_workspace_field {
        return Ok(None);
    }
    match source.get("workspacePath") {
        None | Some(Json::Null) => Ok(None),
        _ => parse_workspace_target(params).map(Some),
    }
}

fn parse_task_target(params: &Json) -> Result<(WorkspaceTargetData, String), Error> {
    let workspace = parse_workspace_target(params)?;
    let object = parse_object(params)?;
    let session_id = optional_non_empty_string_param(object, "sessionId")?
        .ok_or_else(|| invalid_params("sessionId must be a non-empty string"))?;
    Ok((workspace, session_id))
}

fn parse_model_param(
    object: &Map<String, Json>,
    key: &str,
    required: bool,
) -> Result<Option<Json>, Error> {
    match object.get(key) {
        None | Some(Json::Null) => {
            if required {
                Err(invalid_params(format!("{key} is required")))
            } else {
                Ok(None)
            }
        }
        Some(value) => normalize_model_selection(value)
            .map(Some)
            .map_err(|message| invalid_params(format!("{key}: {message}"))),
    }
}

struct CreateExtras {
    additional_directories: Option<Vec<String>>,
    mcp_servers: Option<Json>,
    off_peak_tool_enabled: Option<bool>,
    dynamic_workflow_enabled: Option<bool>,
    dynamic_workflow_mode: Option<String>,
}

fn parse_create_extras(object: &Map<String, Json>) -> Result<CreateExtras, Error> {
    let additional_directories = optional_string_array_param(object, "additionalDirectories")?;
    if let Some(dirs) = &additional_directories {
        if dirs.len() > 256 {
            return Err(invalid_params(
                "additionalDirectories supports at most 256 entries",
            ));
        }
    }
    let mcp_servers = match object.get("mcpServers") {
        None | Some(Json::Null) => None,
        Some(Json::Array(items)) => Some(Json::Array(items.clone())),
        Some(_) => return Err(invalid_params("mcpServers must be an array")),
    };
    let off_peak_tool_enabled = optional_bool_param(object, "offPeakToolEnabled")?;
    let dynamic_workflow_enabled = optional_bool_param(object, "dynamicWorkflowEnabled")?;
    let dynamic_workflow_mode = match optional_string_param(object, "dynamicWorkflowMode")? {
        None => None,
        Some(mode) if matches!(mode.as_str(), "disabled" | "onDemand" | "alwaysOn") => Some(mode),
        Some(other) => {
            return Err(invalid_params(format!(
                "dynamicWorkflowMode must be disabled, onDemand or alwaysOn (got {other})"
            )))
        }
    };
    Ok(CreateExtras {
        additional_directories,
        mcp_servers,
        off_peak_tool_enabled,
        dynamic_workflow_enabled,
        dynamic_workflow_mode,
    })
}

fn thought_level_supported(
    catalog: Option<&dyn ModelCatalog>,
    selection: &Json,
    level: &str,
) -> bool {
    match catalog {
        Some(catalog) => catalog
            .thought_levels(selection)
            .iter()
            .any(|candidate| candidate == level),
        None => true,
    }
}
