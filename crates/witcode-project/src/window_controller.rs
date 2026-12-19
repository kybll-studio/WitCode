//! `window-controller` service: dynamic task list projection and controller V4
//! subscription protocol.
//!
//! Mirrors `packages/desktop/src/host/windowHostControllerService.ts` and
//! `windowHostControllerProjection.ts`, scoped to the local Host (remote source
//! connections are supplied elsewhere). Window/Tauri integration is isolated
//! behind the injectable [`WindowBackend`] trait.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value as Json};
use witcode_rpc::{EventListener, Subscription, Value};
use witcode_storage::paths::{WitcodePaths, WitcodePaths as Paths};
use witcode_storage::sqlite::project_identity::resolve_workspace_key;

use crate::db::{sql_error, write_transaction, SharedDb};
use crate::error::{plain, ProjectResult};
use crate::hub::ChangeHub;
use crate::project_data::{
    LocalProjectDataPort, ProjectDataPort, SessionDeletionPreview, SessionDeletionResult,
};
use crate::project_repo::{
    now_ms, row_to_meta_with_defaults, task_row_from_row, ProjectRepository, ProjectTaskRow,
    WITCODE_AGENT_PROVIDER,
};
use crate::wire::{
    event_not_found, expect_object, invalid_input, json_to_value, optional_bool,
    reject_unknown_fields, required_nonempty_string, required_string,
};

pub const CONTROLLER_TASKS_INDEX_TOPIC: &str = "controller/tasks-index";
pub const CONTROLLER_WORKSPACES_TOPIC: &str = "controller/workspaces";

// ── Display order store / window backend ────────────────────────────────────

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProjectDisplayOrderKey {
    pub host_id: String,
    pub project_id: String,
}

/// Shared in-memory store for the desktop sidebar project display order.
#[derive(Default)]
pub struct DisplayOrderStore {
    inner: Mutex<Option<Vec<ProjectDisplayOrderKey>>>,
}

impl DisplayOrderStore {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    pub fn get(&self) -> Option<Vec<ProjectDisplayOrderKey>> {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    /// Stores `order`; returns true when the value changed.
    pub fn set(&self, order: Vec<ProjectDisplayOrderKey>) -> bool {
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if guard.as_deref() == Some(order.as_slice()) {
            return false;
        }
        *guard = Some(order);
        true
    }
}

/// Normalizes renderer-reported project display order (upstream
/// `normalizeProjectDisplayOrder`): keeps non-empty string keys, dedupes by
/// `[hostId, projectId]`, caps at 5000 entries.
pub fn normalize_project_display_order(input: Option<&Json>) -> Vec<ProjectDisplayOrderKey> {
    const MAX_PROJECT_ORDER: usize = 5000;
    let Some(Json::Array(items)) = input else {
        return Vec::new();
    };
    let mut seen: HashSet<String> = HashSet::new();
    let mut order = Vec::new();
    for item in items {
        if order.len() >= MAX_PROJECT_ORDER {
            break;
        }
        let Some(object) = item.as_object() else {
            continue;
        };
        let Some(host_id) = object.get("hostId").and_then(Json::as_str) else {
            continue;
        };
        let Some(project_id) = object.get("projectId").and_then(Json::as_str) else {
            continue;
        };
        if host_id.is_empty() || project_id.is_empty() {
            continue;
        }
        let key = format!(
            "[{}]",
            [
                Json::String(host_id.to_owned()),
                Json::String(project_id.to_owned())
            ]
            .iter()
            .map(|value| serde_json::to_string(value).unwrap_or_default())
            .collect::<Vec<_>>()
            .join(",")
        );
        if !seen.insert(key) {
            continue;
        }
        order.push(ProjectDisplayOrderKey {
            host_id: host_id.to_owned(),
            project_id: project_id.to_owned(),
        });
    }
    order
}

/// Injectable window integration boundary (Tauri/window ops implemented outside
/// this crate). The default [`InMemoryWindowBackend`] records calls for tests.
pub trait WindowBackend: Send + Sync {
    /// Persists/applies the desktop sidebar project display order.
    fn set_project_display_order(&self, _order: &[ProjectDisplayOrderKey]) {}
    /// Reports tasks removed from active lists (archive/delete/permanent delete).
    fn on_tasks_removed(&self, _signal: &Json) {}
    /// Reports background terminal unread signals.
    fn on_task_unread(&self, _signal: &Json) {}
    /// Reports controller V4 frames sent to subscribers.
    fn on_controller_frame(&self, _frame: &Json) {}
}

/// No-op backend for headless hosts.
#[derive(Default)]
pub struct NoopWindowBackend;

impl WindowBackend for NoopWindowBackend {}

/// In-memory backend recording every callback (default for tests/headless).
#[derive(Default)]
pub struct InMemoryWindowBackend {
    order: Mutex<Vec<ProjectDisplayOrderKey>>,
    removed: Mutex<Vec<Json>>,
    unread: Mutex<Vec<Json>>,
    frame_count: AtomicU64,
}

impl InMemoryWindowBackend {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn project_display_order(&self) -> Vec<ProjectDisplayOrderKey> {
        self.order
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    pub fn tasks_removed(&self) -> Vec<Json> {
        self.removed
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    pub fn unread_signals(&self) -> Vec<Json> {
        self.unread
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    pub fn frame_count(&self) -> u64 {
        self.frame_count.load(Ordering::SeqCst)
    }
}

impl WindowBackend for InMemoryWindowBackend {
    fn set_project_display_order(&self, order: &[ProjectDisplayOrderKey]) {
        *self
            .order
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = order.to_vec();
    }

    fn on_tasks_removed(&self, signal: &Json) {
        self.removed
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push(signal.clone());
    }

    fn on_task_unread(&self, signal: &Json) {
        self.unread
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push(signal.clone());
    }

    fn on_controller_frame(&self, _frame: &Json) {
        self.frame_count.fetch_add(1, Ordering::SeqCst);
    }
}

// ── Protocol types ──────────────────────────────────────────────────────────

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TaskAddress {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_server_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub remote_session_id: Option<String>,
    pub workspace_path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub workspace_identity: Option<String>,
    pub task_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TaskMembership {
    pub pinned: bool,
    pub archived: bool,
    pub active: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WindowHostControllerTaskRow {
    pub address: TaskAddress,
    pub meta: Json,
    pub membership: TaskMembership,
    pub source_availability: String,
    pub live_status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub activity: Option<Json>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub search_snippets: Option<Vec<String>>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceFact {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_server_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub server_display_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub remote_session_id: Option<String>,
    pub workspace_path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub workspace_identity: Option<String>,
    pub source_availability: String,
    pub connection_state: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct LocalScope {
    workspace_path: String,
    workspace_identity: Option<String>,
}

fn source_key(scope: &LocalScope) -> String {
    let identity = scope
        .workspace_identity
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty());
    let workspace_key = identity.unwrap_or(&scope.workspace_path);
    format!("local\0{workspace_key}")
}

fn address_for(scope: &LocalScope, task_id: &str) -> TaskAddress {
    TaskAddress {
        source_server_id: None,
        remote_session_id: None,
        workspace_path: scope.workspace_path.clone(),
        workspace_identity: scope.workspace_identity.clone(),
        task_id: task_id.to_owned(),
    }
}

fn task_address_key(address: &TaskAddress) -> String {
    let source = address
        .source_server_id
        .as_deref()
        .or(address.remote_session_id.as_deref())
        .unwrap_or("local");
    let identity = address
        .workspace_identity
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or(&address.workspace_path);
    format!("{source}\0{identity}\0{}", address.task_id)
}

fn meta_task_key(meta: &Json) -> Option<String> {
    let task_id = meta.get("taskId")?.as_str()?;
    let workspace_path = meta.get("workspacePath")?.as_str()?;
    let identity = meta
        .get("workspaceIdentity")
        .and_then(Json::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or(workspace_path);
    Some(format!("local\0{identity}\0{task_id}"))
}

fn default_live_status(meta: &Json) -> String {
    match meta.get("status").and_then(Json::as_str) {
        Some("completed") => "completed".to_owned(),
        Some("error") => "error".to_owned(),
        _ => "idle".to_owned(),
    }
}

fn is_remote_identity(identity: Option<&str>) -> bool {
    identity.is_some_and(|value| value.trim().starts_with("remote:"))
}

#[derive(Debug, Clone)]
struct MembershipEntry {
    meta: Json,
    membership: TaskMembership,
    search_snippets: Option<Vec<String>>,
}

struct SourceState {
    scope: LocalScope,
    source_availability: String,
    connection_state: String,
    memberships: HashMap<String, MembershipEntry>,
    rows: HashMap<String, WindowHostControllerTaskRow>,
}

impl SourceState {
    fn new(scope: LocalScope) -> Self {
        Self {
            scope,
            source_availability: "offline".to_owned(),
            connection_state: "connecting".to_owned(),
            memberships: HashMap::new(),
            rows: HashMap::new(),
        }
    }

    fn workspace_fact(&self) -> WorkspaceFact {
        WorkspaceFact {
            source_server_id: None,
            server_display_name: None,
            remote_session_id: None,
            workspace_path: self.scope.workspace_path.clone(),
            workspace_identity: self.scope.workspace_identity.clone(),
            source_availability: self.source_availability.clone(),
            connection_state: self.connection_state.clone(),
        }
    }

    fn build_rows(&self) -> HashMap<String, WindowHostControllerTaskRow> {
        let mut rows = HashMap::new();
        for entry in self.memberships.values() {
            let task_id = match entry.meta.get("taskId").and_then(Json::as_str) {
                Some(task_id) => task_id.to_owned(),
                None => continue,
            };
            let address = address_for(&self.scope, &task_id);
            let key = task_address_key(&address);
            rows.insert(
                key,
                WindowHostControllerTaskRow {
                    address,
                    meta: entry.meta.clone(),
                    membership: entry.membership.clone(),
                    source_availability: self.source_availability.clone(),
                    live_status: default_live_status(&entry.meta),
                    activity: None,
                    search_snippets: entry.search_snippets.clone(),
                },
            );
        }
        rows
    }
}

struct ProjectionState {
    tasks_epoch: String,
    workspaces_epoch: String,
    tasks_seq: i64,
    workspaces_seq: i64,
    sources: HashMap<String, SourceState>,
    subscriptions: HashMap<String, String>,
}

impl ProjectionState {
    fn new() -> Self {
        Self {
            tasks_epoch: crate::wire::new_uuid(),
            workspaces_epoch: crate::wire::new_uuid(),
            tasks_seq: 0,
            workspaces_seq: 0,
            sources: HashMap::new(),
            subscriptions: HashMap::new(),
        }
    }

    fn all_rows(&self) -> Vec<WindowHostControllerTaskRow> {
        let mut rows: Vec<WindowHostControllerTaskRow> = self
            .sources
            .values()
            .flat_map(|source| source.rows.values().cloned())
            .collect();
        rows.sort_by(|left, right| {
            let left_at = left
                .meta
                .get("updatedAt")
                .and_then(Json::as_i64)
                .unwrap_or(0);
            let right_at = right
                .meta
                .get("updatedAt")
                .and_then(Json::as_i64)
                .unwrap_or(0);
            right_at.cmp(&left_at).then_with(|| {
                task_address_key(&left.address).cmp(&task_address_key(&right.address))
            })
        });
        rows
    }

    fn all_workspace_facts(&self) -> Vec<WorkspaceFact> {
        let mut facts: Vec<(String, WorkspaceFact)> = self
            .sources
            .values()
            .map(|source| {
                let fact = source.workspace_fact();
                let key = format!(
                    "local\0{}",
                    fact.workspace_identity
                        .as_deref()
                        .unwrap_or(&fact.workspace_path)
                );
                (key, fact)
            })
            .collect();
        facts.sort_by(|left, right| left.0.cmp(&right.0));
        facts.into_iter().map(|(_, fact)| fact).collect()
    }

    fn snapshot_payload(&self, topic: &str) -> (Json, String, i64) {
        let is_tasks = topic == CONTROLLER_TASKS_INDEX_TOPIC;
        let (epoch, seq) = if is_tasks {
            (self.tasks_epoch.clone(), self.tasks_seq)
        } else {
            (self.workspaces_epoch.clone(), self.workspaces_seq)
        };
        let snapshot = if is_tasks {
            let rows: Vec<Json> = self
                .all_rows()
                .into_iter()
                .filter_map(|row| serde_json::to_value(row).ok())
                .collect();
            json!({
                "protocolVersion": 1,
                "logEpoch": epoch,
                "tasks": rows,
            })
        } else {
            let workspaces: Vec<Json> = self
                .all_workspace_facts()
                .into_iter()
                .filter_map(|fact| serde_json::to_value(fact).ok())
                .collect();
            json!({
                "protocolVersion": 1,
                "logEpoch": epoch,
                "workspaces": workspaces,
            })
        };
        (snapshot, epoch, seq)
    }

    fn snapshot_frame(&self, subscription_id: &str, topic: &str) -> Json {
        let (snapshot, epoch, seq) = self.snapshot_payload(topic);
        json!({
            "topic": topic,
            "subscriptionId": subscription_id,
            "logEpoch": epoch,
            "fromSeq": 0,
            "toSeq": seq,
            "sentAt": now_ms(),
            "payload": {
                "kind": "snapshot",
                "snapshot": snapshot,
            },
        })
    }

    fn publish_task_deltas(&mut self, deltas: Vec<Json>) -> Vec<Json> {
        if deltas.is_empty() {
            return Vec::new();
        }
        let from_seq = self.tasks_seq;
        self.tasks_seq += 1;
        let to_seq = self.tasks_seq;
        let epoch = self.tasks_epoch.clone();
        self.subscriptions
            .iter()
            .filter(|(_, topic)| topic.as_str() == CONTROLLER_TASKS_INDEX_TOPIC)
            .map(|(subscription_id, topic)| {
                json!({
                    "topic": topic,
                    "subscriptionId": subscription_id,
                    "logEpoch": epoch,
                    "fromSeq": from_seq,
                    "toSeq": to_seq,
                    "sentAt": now_ms(),
                    "payload": { "kind": "deltas", "deltas": deltas },
                })
            })
            .collect()
    }

    fn publish_workspace_deltas(&mut self, deltas: Vec<Json>) -> Vec<Json> {
        if deltas.is_empty() {
            return Vec::new();
        }
        let from_seq = self.workspaces_seq;
        self.workspaces_seq += 1;
        let to_seq = self.workspaces_seq;
        let epoch = self.workspaces_epoch.clone();
        self.subscriptions
            .iter()
            .filter(|(_, topic)| topic.as_str() == CONTROLLER_WORKSPACES_TOPIC)
            .map(|(subscription_id, topic)| {
                json!({
                    "topic": topic,
                    "subscriptionId": subscription_id,
                    "logEpoch": epoch,
                    "fromSeq": from_seq,
                    "toSeq": to_seq,
                    "sentAt": now_ms(),
                    "payload": { "kind": "deltas", "deltas": deltas },
                })
            })
            .collect()
    }
}

#[derive(Clone, Default)]
struct ListenerRegistry {
    next_id: Arc<AtomicU64>,
    listeners: Arc<Mutex<HashMap<u64, EventListener>>>,
}

impl ListenerRegistry {
    fn subscribe(&self, listener: EventListener) -> Subscription {
        let id = self.next_id.fetch_add(1, Ordering::SeqCst) + 1;
        self.listeners
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(id, listener);
        let listeners = Arc::clone(&self.listeners);
        Subscription::new(move || {
            listeners
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .remove(&id);
        })
    }

    fn emit_value(&self, value: Value) {
        let listeners: Vec<EventListener> = {
            let guard = self
                .listeners
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            guard.values().cloned().collect()
        };
        for listener in listeners {
            listener(value.clone());
        }
    }

    fn emit_json(&self, value: &Json) {
        self.emit_value(json_to_value(value.clone()));
    }
}

// ── Service options / service ───────────────────────────────────────────────

pub struct WindowControllerServiceOptions {
    pub paths: WitcodePaths,
    pub owner_host_id: String,
    pub shared_db: Option<Arc<SharedDb>>,
    pub repository: Option<Arc<ProjectRepository>>,
    pub change_hub: Option<Arc<ChangeHub>>,
    pub data_port: Option<Arc<dyn ProjectDataPort>>,
    pub backend: Option<Arc<dyn WindowBackend>>,
    pub display_order: Option<Arc<DisplayOrderStore>>,
}

impl WindowControllerServiceOptions {
    pub fn from_paths(paths: Paths) -> Self {
        Self {
            paths,
            owner_host_id: "local".to_owned(),
            shared_db: None,
            repository: None,
            change_hub: None,
            data_port: None,
            backend: None,
            display_order: None,
        }
    }
}

pub struct WindowControllerService {
    paths: WitcodePaths,
    owner_host_id: String,
    db: Arc<SharedDb>,
    changes: Arc<ChangeHub>,
    data_port: Arc<dyn ProjectDataPort>,
    backend: Arc<dyn WindowBackend>,
    display_order: Arc<DisplayOrderStore>,
    state: Mutex<ProjectionState>,
    frame_listeners: ListenerRegistry,
    unread_listeners: ListenerRegistry,
    removed_listeners: ListenerRegistry,
}

impl WindowControllerService {
    pub fn new(paths: WitcodePaths) -> ProjectResult<Self> {
        Self::with_options(WindowControllerServiceOptions::from_paths(paths))
    }

    pub fn with_options(options: WindowControllerServiceOptions) -> ProjectResult<Self> {
        let paths = options.paths.clone();
        let db = match options.shared_db {
            Some(db) => db,
            None => Arc::new(SharedDb::open(&paths)?),
        };
        let changes = options.change_hub.unwrap_or_default();
        let data_port = options
            .data_port
            .unwrap_or_else(|| Arc::new(LocalProjectDataPort::new(paths.clone())));
        let backend = options
            .backend
            .unwrap_or_else(|| Arc::new(InMemoryWindowBackend::new()));
        let display_order = options.display_order.unwrap_or_default();
        Ok(Self {
            paths,
            owner_host_id: options.owner_host_id,
            db,
            changes,
            data_port,
            backend,
            display_order,
            state: Mutex::new(ProjectionState::new()),
            frame_listeners: ListenerRegistry::default(),
            unread_listeners: ListenerRegistry::default(),
            removed_listeners: ListenerRegistry::default(),
        })
    }

    /// Creates a controller service sharing an existing project service's
    /// database/repository/change hub/data port.
    pub fn from_project_service(
        project: &crate::project_service::ProjectService,
        backend: Option<Arc<dyn WindowBackend>>,
        display_order: Option<Arc<DisplayOrderStore>>,
    ) -> ProjectResult<Self> {
        let mut options = WindowControllerServiceOptions::from_paths(project.paths().clone());
        options.owner_host_id = project.owner_host_id().to_owned();
        options.shared_db = Some(Arc::clone(project.shared_db()));
        options.repository = Some(Arc::clone(project.repository()));
        options.change_hub = Some(Arc::clone(project.change_hub()));
        options.data_port = Some(project.data_port());
        options.backend = backend;
        options.display_order = display_order;
        Self::with_options(options)
    }

    pub fn paths(&self) -> &WitcodePaths {
        &self.paths
    }

    pub fn backend(&self) -> &Arc<dyn WindowBackend> {
        &self.backend
    }

    pub fn display_order_store(&self) -> &Arc<DisplayOrderStore> {
        &self.display_order
    }

    // ── Event subscriptions ────────────────────────────────────────────────

    pub fn subscribe_frames(&self, listener: EventListener) -> Subscription {
        self.frame_listeners.subscribe(listener)
    }

    pub fn subscribe_unread(&self, listener: EventListener) -> Subscription {
        self.unread_listeners.subscribe(listener)
    }

    pub fn subscribe_tasks_removed(&self, listener: EventListener) -> Subscription {
        let disposed = Arc::new(AtomicBool::new(false));
        let disposed_for_listener = Arc::clone(&disposed);
        let wrapped: EventListener = Arc::new(move |value: Value| {
            if !disposed_for_listener.load(Ordering::SeqCst) {
                listener(value);
            }
        });
        let inner = self.removed_listeners.subscribe(Arc::clone(&wrapped));
        // Replay permanent-removal receipts for every registered source.
        let scopes: Vec<LocalScope> = {
            let state = self.lock_state();
            state
                .sources
                .values()
                .map(|source| source.scope.clone())
                .collect()
        };
        for scope in scopes {
            if let Ok(task_ids) = self.permanently_deleted_ids(&scope) {
                if !task_ids.is_empty() {
                    let signal = self.removed_signal_json(&scope, task_ids, true);
                    wrapped(json_to_value(signal));
                }
            }
        }
        Subscription::new(move || {
            disposed.store(true, Ordering::SeqCst);
            drop(inner);
        })
    }

    pub fn subscribe_event(
        &self,
        event: &str,
        listener: EventListener,
    ) -> ProjectResult<Subscription> {
        match event {
            "onDynamicControllerFrame" => Ok(self.subscribe_frames(listener)),
            "onDynamicTaskUnreadSignal" => Ok(self.subscribe_unread(listener)),
            "onDynamicTasksRemovedSignal" => Ok(self.subscribe_tasks_removed(listener)),
            other => Err(event_not_found(other)),
        }
    }

    /// Emits a dynamic task unread signal to listeners and the window backend.
    /// Host runtime integrations call this when a background terminal completes.
    pub fn notify_task_unread(&self, address: &TaskAddress, updated_at: i64, status: &str) {
        let signal = json!({
            "address": address,
            "updatedAt": updated_at,
            "status": status,
        });
        self.backend.on_task_unread(&signal);
        self.unread_listeners.emit_json(&signal);
    }

    fn lock_state(&self) -> std::sync::MutexGuard<'_, ProjectionState> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn emit_frames(&self, frames: Vec<Json>) {
        for frame in frames {
            self.backend.on_controller_frame(&frame);
            self.frame_listeners.emit_json(&frame);
        }
    }

    // ── Source refresh / projection ────────────────────────────────────────

    fn local_scope_for_address(&self, address: &TaskAddress) -> ProjectResult<LocalScope> {
        if address.source_server_id.is_some() || address.remote_session_id.is_some() {
            return Err(plain("任务地址与 source 不匹配"));
        }
        if is_remote_identity(address.workspace_identity.as_deref()) {
            return Err(plain("任务 source 当前不可用"));
        }
        Ok(LocalScope {
            workspace_path: address.workspace_path.clone(),
            workspace_identity: address.workspace_identity.clone(),
        })
    }

    fn read_source_memberships(&self, scope: &LocalScope) -> ProjectResult<Vec<MembershipEntry>> {
        let workspace_key =
            resolve_workspace_key(&scope.workspace_path, scope.workspace_identity.as_deref());
        self.db.with(|conn| {
            let mut stmt = conn
                .prepare(
                    "SELECT * FROM tasks WHERE workspace_key=? AND provider=? AND deleted=0 AND coalesce(cli_deleted,0)=0 AND cli_created_at IS NOT NULL ORDER BY cli_updated_at DESC, task_id DESC",
                )
                .map_err(sql_error)?;
            let rows = stmt
                .query_map(params![workspace_key, WITCODE_AGENT_PROVIDER], task_row_from_row)
                .map_err(sql_error)?;
            let mut all_rows = Vec::new();
            for row in rows {
                all_rows.push(row.map_err(sql_error)?);
            }
            let mut active = Vec::new();
            let mut pinned = Vec::new();
            let mut archived = Vec::new();
            for row in all_rows {
                if row.archived == 1 {
                    archived.push(row);
                } else if row.pinned == 1 {
                    pinned.push(row);
                } else {
                    active.push(row);
                }
            }
            let mut entries = Vec::new();
            let mut push_row = |row: ProjectTaskRow, membership: TaskMembership| {
                let mut meta = row_to_meta_with_defaults(&row);
                if let Some(object) = meta.as_object_mut() {
                    object.insert(
                        "workspacePath".to_owned(),
                        Json::String(scope.workspace_path.clone()),
                    );
                    match &scope.workspace_identity {
                        Some(identity) => {
                            object.insert(
                                "workspaceIdentity".to_owned(),
                                Json::String(identity.clone()),
                            );
                        }
                        None => {
                            object.remove("workspaceIdentity");
                        }
                    }
                }
                entries.push(MembershipEntry {
                    meta,
                    membership,
                    search_snippets: None,
                });
            };
            for row in active {
                push_row(
                    row,
                    TaskMembership {
                        pinned: false,
                        archived: false,
                        active: true,
                    },
                );
            }
            for row in pinned {
                push_row(
                    row,
                    TaskMembership {
                        pinned: true,
                        archived: false,
                        active: true,
                    },
                );
            }
            for row in archived {
                push_row(
                    row,
                    TaskMembership {
                        pinned: false,
                        archived: true,
                        active: false,
                    },
                );
            }
            Ok(entries)
        })
    }

    /// Refreshes a local source snapshot and publishes task/workspace deltas.
    fn refresh_local_source(&self, scope: &LocalScope) -> ProjectResult<()> {
        let entries = self.read_source_memberships(scope)?;
        let mut memberships: HashMap<String, MembershipEntry> = HashMap::new();
        for entry in entries {
            let Some(task_id) = entry.meta.get("taskId").and_then(Json::as_str) else {
                continue;
            };
            let address = address_for(scope, task_id);
            memberships.insert(task_address_key(&address), entry);
        }
        let mut frames = Vec::new();
        {
            let mut state = self.lock_state();
            let key = source_key(scope);
            let previous_workspace = state.sources.get(&key).map(SourceState::workspace_fact);
            let source = state
                .sources
                .entry(key)
                .or_insert_with(|| SourceState::new(scope.clone()));
            source.scope = scope.clone();
            let previous_rows = source.rows.clone();
            source.memberships = memberships;
            source.source_availability = "online".to_owned();
            source.connection_state = "online".to_owned();
            let next_rows = source.build_rows();
            source.rows = next_rows.clone();
            let next_workspace = source.workspace_fact();

            let mut task_deltas = Vec::new();
            for (row_key, previous) in &previous_rows {
                if !next_rows.contains_key(row_key) {
                    task_deltas.push(json!({
                        "op": "task.removed",
                        "address": previous.address,
                    }));
                }
            }
            let mut next_keys: Vec<&String> = next_rows.keys().collect();
            next_keys.sort();
            for row_key in next_keys {
                let row = &next_rows[row_key];
                let changed = previous_rows
                    .get(row_key)
                    .is_none_or(|previous| previous != row);
                if changed {
                    task_deltas.push(json!({
                        "op": "task.upserted",
                        "task": row,
                    }));
                }
            }
            frames.extend(state.publish_task_deltas(task_deltas));
            if previous_workspace.as_ref() != Some(&next_workspace) {
                let workspace_deltas = vec![json!({
                    "op": "workspace.upserted",
                    "workspace": next_workspace,
                })];
                frames.extend(state.publish_workspace_deltas(workspace_deltas));
            }
        }
        self.emit_frames(frames);
        Ok(())
    }

    fn ensure_source(&self, scope: &LocalScope) {
        let mut state = self.lock_state();
        state
            .sources
            .entry(source_key(scope))
            .or_insert_with(|| SourceState::new(scope.clone()));
    }

    fn source_matches_address(address: &TaskAddress, scope: &LocalScope) -> bool {
        address.source_server_id.is_none()
            && address.remote_session_id.is_none()
            && address.workspace_path == scope.workspace_path
            && address.workspace_identity == scope.workspace_identity
    }

    // ── RPC methods ────────────────────────────────────────────────────────

    pub fn subscribe_controller_v4(&self, params: &Json) -> ProjectResult<Json> {
        let object = expect_object(params, "subscribeControllerV4 params")?;
        reject_unknown_fields(
            object,
            &["topic", "base", "visibility"],
            "subscribeControllerV4",
        )?;
        let topic = required_nonempty_string(object, "topic", "subscribeControllerV4")?;
        if topic != CONTROLLER_TASKS_INDEX_TOPIC && topic != CONTROLLER_WORKSPACES_TOPIC {
            return Err(invalid_input("Invalid topic"));
        }
        if let Some(base) = object.get("base") {
            if !base.is_null() {
                validate_cursor_base(base)?;
            }
        }
        if let Some(visibility) = object.get("visibility") {
            match visibility {
                Json::Null => {}
                Json::String(value) if value == "foreground" || value == "background" => {}
                _ => return Err(invalid_input("visibility must be foreground or background")),
            }
        }
        let subscription_id = crate::wire::new_uuid();
        let (ack, frame) = {
            let mut state = self.lock_state();
            state
                .subscriptions
                .insert(subscription_id.clone(), topic.clone());
            let epoch = if topic == CONTROLLER_TASKS_INDEX_TOPIC {
                state.tasks_epoch.clone()
            } else {
                state.workspaces_epoch.clone()
            };
            let ack = json!({
                "subscriptionId": subscription_id,
                "mode": "snapshot",
                "logEpoch": epoch,
            });
            let frame = state.snapshot_frame(&subscription_id, &topic);
            (ack, frame)
        };
        self.emit_frames(vec![frame]);
        Ok(json!({ "ack": ack }))
    }

    pub fn resync_controller_v4(&self, params: &Json) -> ProjectResult<Json> {
        let object = expect_object(params, "resyncControllerV4 params")?;
        reject_unknown_fields(
            object,
            &["subscriptionId", "base", "forceSnapshot"],
            "resyncControllerV4",
        )?;
        let subscription_id =
            required_nonempty_string(object, "subscriptionId", "resyncControllerV4")?;
        if let Some(base) = object.get("base") {
            if !base.is_null() {
                validate_cursor_base(base)?;
            }
        }
        if optional_bool(object, "forceSnapshot")?.is_some() {
            // Accepted for protocol compatibility; resync always emits a snapshot.
        }
        let scopes: Vec<LocalScope> = {
            let state = self.lock_state();
            if !state.subscriptions.contains_key(&subscription_id) {
                return Err(plain(format!(
                    "未找到 Controller subscription，subscriptionId={subscription_id}"
                )));
            }
            state
                .sources
                .values()
                .map(|source| source.scope.clone())
                .collect()
        };
        for scope in scopes {
            if let Ok(task_ids) = self.permanently_deleted_ids(&scope) {
                if !task_ids.is_empty() {
                    self.notify_tasks_removed(&scope, task_ids, true);
                }
            }
        }
        let (ack, frame) = {
            let state = self.lock_state();
            let topic = state
                .subscriptions
                .get(&subscription_id)
                .cloned()
                .ok_or_else(|| {
                    plain(format!(
                        "未找到 Controller subscription，subscriptionId={subscription_id}"
                    ))
                })?;
            let epoch = if topic == CONTROLLER_TASKS_INDEX_TOPIC {
                state.tasks_epoch.clone()
            } else {
                state.workspaces_epoch.clone()
            };
            let ack = json!({
                "subscriptionId": subscription_id,
                "mode": "snapshot",
                "logEpoch": epoch,
            });
            let frame = state.snapshot_frame(&subscription_id, &topic);
            (ack, frame)
        };
        self.emit_frames(vec![frame]);
        Ok(json!({ "ack": ack }))
    }

    pub fn unsubscribe_controller_v4(&self, params: &Json) -> ProjectResult<()> {
        let object = expect_object(params, "unsubscribeControllerV4 params")?;
        reject_unknown_fields(object, &["subscriptionId"], "unsubscribeControllerV4")?;
        let subscription_id =
            required_nonempty_string(object, "subscriptionId", "unsubscribeControllerV4")?;
        let mut state = self.lock_state();
        state.subscriptions.remove(&subscription_id);
        Ok(())
    }

    pub fn list_task_list(&self, query_json: &Json) -> ProjectResult<Json> {
        let query = parse_list_query(query_json)?;
        match &query.scopes {
            ListScopes::Host => {
                let (items, total, has_more) =
                    self.query_list_db(&query, true, &[], query.limit)?;
                let projected: HashMap<String, WindowHostControllerTaskRow> = {
                    let state = self.lock_state();
                    state
                        .all_rows()
                        .into_iter()
                        .filter(|row| {
                            row.address.source_server_id.is_none()
                                && row.address.remote_session_id.is_none()
                        })
                        .filter_map(|row| meta_task_key(&row.meta).map(|key| (key, row)))
                        .collect()
                };
                let mapped: Vec<Json> = items
                    .into_iter()
                    .map(|item| {
                        let mut object = item.as_object().cloned().unwrap_or_default();
                        let projected = meta_task_key(&item).and_then(|key| projected.get(&key));
                        object.insert(
                            "sourceAvailability".to_owned(),
                            Json::String("online".to_owned()),
                        );
                        let live_status = projected
                            .map(|row| row.live_status.clone())
                            .unwrap_or_else(|| default_live_status(&item));
                        object.insert("liveStatus".to_owned(), Json::String(live_status));
                        if let Some(activity) = projected.and_then(|row| row.activity.clone()) {
                            object.insert("activity".to_owned(), activity);
                        }
                        Json::Object(object)
                    })
                    .collect();
                Ok(json!({
                    "items": mapped,
                    "total": total,
                    "hasMore": has_more,
                }))
            }
            ListScopes::Scopes(scopes) => {
                let mut resolved: Vec<LocalScope> = Vec::new();
                let mut seen_sources: HashSet<String> = HashSet::new();
                for scope in scopes {
                    if is_remote_identity(scope.workspace_identity.as_deref()) {
                        continue;
                    }
                    let local = LocalScope {
                        workspace_path: scope.workspace_path.clone(),
                        workspace_identity: scope.workspace_identity.clone(),
                    };
                    let key = source_key(&local);
                    if seen_sources.insert(key) {
                        resolved.push(local);
                    }
                }
                for scope in &resolved {
                    let _ = self.refresh_local_source(scope);
                }
                let search = query
                    .search
                    .as_deref()
                    .map(str::trim)
                    .filter(|text| !text.is_empty());
                let mut items: Vec<Json> = Vec::new();
                if let Some(_search) = search {
                    for scope in &resolved {
                        let scope_list = [WorkspaceScope {
                            workspace_path: scope.workspace_path.clone(),
                            workspace_identity: scope.workspace_identity.clone(),
                            workspace_purpose: scopes
                                .iter()
                                .find(|candidate| {
                                    resolve_workspace_key(
                                        &candidate.workspace_path,
                                        candidate.workspace_identity.as_deref(),
                                    ) == resolve_workspace_key(
                                        &scope.workspace_path,
                                        scope.workspace_identity.as_deref(),
                                    )
                                })
                                .and_then(|candidate| candidate.workspace_purpose.clone()),
                        }];
                        let result = self.query_list_db(&query, false, &scope_list, None);
                        let Ok((scope_items, _, _)) = result else {
                            continue;
                        };
                        let projected_rows = {
                            let state = self.lock_state();
                            let source_entry = state
                                .sources
                                .get(&source_key(scope))
                                .map(|source| source.rows.clone())
                                .unwrap_or_default();
                            source_entry
                        };
                        for item in scope_items {
                            let mut normalized = item.clone();
                            if let Some(object) = normalized.as_object_mut() {
                                object.insert(
                                    "workspacePath".to_owned(),
                                    Json::String(scope.workspace_path.clone()),
                                );
                                match &scope.workspace_identity {
                                    Some(identity) => {
                                        object.insert(
                                            "workspaceIdentity".to_owned(),
                                            Json::String(identity.clone()),
                                        );
                                    }
                                    None => {
                                        object.remove("workspaceIdentity");
                                    }
                                }
                            }
                            let address = TaskAddress {
                                source_server_id: None,
                                remote_session_id: None,
                                workspace_path: scope.workspace_path.clone(),
                                workspace_identity: scope.workspace_identity.clone(),
                                task_id: item
                                    .get("taskId")
                                    .and_then(Json::as_str)
                                    .unwrap_or_default()
                                    .to_owned(),
                            };
                            let projected = projected_rows.get(&task_address_key(&address));
                            let base = projected
                                .map(|row| row.meta.clone())
                                .unwrap_or_else(|| normalized.clone());
                            let mut object = base.as_object().cloned().unwrap_or_default();
                            object.insert(
                                "sourceAvailability".to_owned(),
                                Json::String("online".to_owned()),
                            );
                            let live_status = projected
                                .map(|row| row.live_status.clone())
                                .unwrap_or_else(|| default_live_status(&normalized));
                            object.insert("liveStatus".to_owned(), Json::String(live_status));
                            if let Some(activity) = projected.and_then(|row| row.activity.clone()) {
                                object.insert("activity".to_owned(), activity);
                            }
                            if let Some(snippets) = item.get("searchSnippets") {
                                object.insert("searchSnippets".to_owned(), snippets.clone());
                            }
                            if let Some(snippet) = item.get("searchSnippet") {
                                object.insert("searchSnippet".to_owned(), snippet.clone());
                            }
                            items.push(Json::Object(object));
                        }
                    }
                } else {
                    let selected: HashSet<String> = resolved.iter().map(source_key).collect();
                    let rows = {
                        let state = self.lock_state();
                        state.all_rows()
                    };
                    for row in rows {
                        if !selected.contains(&format!(
                            "local\0{}",
                            row.address
                                .workspace_identity
                                .as_deref()
                                .map(str::trim)
                                .filter(|value| !value.is_empty())
                                .unwrap_or(&row.address.workspace_path)
                        )) {
                            continue;
                        }
                        if !matches_membership_kind(&row.membership, &query.kind) {
                            continue;
                        }
                        if let Some(task_ids) = &query.task_ids {
                            if !task_ids.iter().any(|id| id == &row.address.task_id) {
                                continue;
                            }
                        }
                        items.push(row_to_list_item(&row));
                    }
                }
                let sort_by = query.sort_by.clone();
                items.sort_by(|left, right| compare_list_items(left, right, &sort_by));
                let total = items.len();
                let limit = query.limit;
                let visible = match limit {
                    Some(limit) => items.into_iter().take(limit).collect::<Vec<_>>(),
                    None => items,
                };
                Ok(json!({
                    "items": visible,
                    "total": total,
                    "hasMore": total > visible.len(),
                }))
            }
        }
    }

    pub fn get_task_meta(&self, params: &Json) -> ProjectResult<Json> {
        let object = expect_object(params, "getTaskMeta params")?;
        reject_unknown_fields(object, &["address"], "getTaskMeta")?;
        let address = parse_address(
            object
                .get("address")
                .ok_or_else(|| invalid_input("address is required"))?,
        )?;
        let scope = self.local_scope_for_address(&address)?;
        if scope.workspace_path != address.workspace_path {
            return Err(plain("任务地址与 source 不匹配"));
        }
        let key = resolve_workspace_key(
            &address.workspace_path,
            address.workspace_identity.as_deref(),
        );
        let row = self.db.with(|conn| {
            conn.query_row(
                "SELECT * FROM tasks WHERE workspace_key=? AND task_id=?",
                params![key, address.task_id],
                task_row_from_row,
            )
            .optional()
            .map_err(sql_error)
        })?;
        let Some(row) = row else {
            return Ok(Json::Null);
        };
        if row.deleted != 0 {
            return Ok(Json::Null);
        }
        let mut meta = row_to_meta_with_defaults(&row);
        if let Some(object) = meta.as_object_mut() {
            object.insert(
                "workspacePath".to_owned(),
                Json::String(address.workspace_path.clone()),
            );
            match &address.workspace_identity {
                Some(identity) => {
                    object.insert(
                        "workspaceIdentity".to_owned(),
                        Json::String(identity.clone()),
                    );
                }
                None => {
                    object.remove("workspaceIdentity");
                }
            }
        }
        Ok(meta)
    }

    pub fn mutate_task(&self, params: &Json) -> ProjectResult<Json> {
        let object = expect_object(params, "mutateTask params")?;
        reject_unknown_fields(object, &["address", "mutation"], "mutateTask")?;
        let address = parse_address(
            object
                .get("address")
                .ok_or_else(|| invalid_input("address is required"))?,
        )?;
        let mutation = parse_mutation(
            object
                .get("mutation")
                .ok_or_else(|| invalid_input("mutation is required"))?,
        )?;
        let scope = self.local_scope_for_address(&address)?;
        self.ensure_source(&scope);
        // Refresh before validating the projected row.
        let _ = self.refresh_local_source(&scope);
        let row_exists = {
            let state = self.lock_state();
            state
                .sources
                .values()
                .find(|source| Self::source_matches_address(&address, &source.scope))
                .and_then(|source| source.rows.get(&task_address_key(&address)))
                .is_some()
        };
        if !row_exists && !matches!(mutation, Mutation::DeleteArchived) {
            return Err(plain("没有与任务地址匹配的 source"));
        }
        let workspace_key = resolve_workspace_key(
            &address.workspace_path,
            address.workspace_identity.as_deref(),
        );
        match mutation {
            Mutation::Rename { title } => {
                self.mutate_rename(&workspace_key, &address.task_id, &title)?;
                let _ = self.refresh_local_source(&scope);
                Ok(self.projected_meta(&address).unwrap_or(Json::Null))
            }
            Mutation::Pin { pinned } => {
                self.mutate_pin(&workspace_key, &address.task_id, pinned)?;
                let _ = self.refresh_local_source(&scope);
                Ok(self.projected_meta(&address).unwrap_or(Json::Null))
            }
            Mutation::Archive { archived } => {
                self.mutate_archive(&workspace_key, &address.task_id, archived)?;
                if archived {
                    self.notify_tasks_removed(&scope, vec![address.task_id.clone()], false);
                }
                let _ = self.refresh_local_source(&scope);
                Ok(self.projected_meta(&address).unwrap_or(Json::Null))
            }
            Mutation::Delete => {
                self.mutate_delete(&workspace_key, &address.task_id)?;
                self.notify_tasks_removed(&scope, vec![address.task_id.clone()], false);
                let _ = self.refresh_local_source(&scope);
                Ok(self.projected_meta(&address).unwrap_or(Json::Null))
            }
            Mutation::DeleteArchived => {
                let deleted = self.delete_archived_row(&workspace_key, &address.task_id)?;
                if deleted {
                    self.notify_tasks_removed(&scope, vec![address.task_id.clone()], false);
                }
                let _ = self.refresh_local_source(&scope);
                Ok(self.projected_meta(&address).unwrap_or(Json::Null))
            }
            Mutation::MarkRead { expected_unread_at } => {
                let meta =
                    self.mutate_mark_read(&workspace_key, &address.task_id, expected_unread_at)?;
                let _ = self.refresh_local_source(&scope);
                Ok(normalize_meta_for_scope(meta, &address))
            }
            Mutation::MarkUnread => {
                let meta = self.mutate_mark_unread(&workspace_key, &address.task_id)?;
                let _ = self.refresh_local_source(&scope);
                Ok(normalize_meta_for_scope(meta, &address))
            }
            Mutation::Open | Mutation::Resume => {
                let _ = self.refresh_local_source(&scope);
                Ok(self.projected_meta(&address).unwrap_or(Json::Null))
            }
        }
    }

    fn projected_meta(&self, address: &TaskAddress) -> Option<Json> {
        let state = self.lock_state();
        state
            .sources
            .values()
            .filter(|source| Self::source_matches_address(address, &source.scope))
            .find_map(|source| {
                source
                    .rows
                    .get(&task_address_key(address))
                    .map(|row| row.meta.clone())
            })
    }

    pub fn delete_archived_task(&self, params: &Json) -> ProjectResult<bool> {
        let object = expect_object(params, "deleteArchivedTask params")?;
        reject_unknown_fields(object, &["address"], "deleteArchivedTask")?;
        let address = parse_address(
            object
                .get("address")
                .ok_or_else(|| invalid_input("address is required"))?,
        )?;
        let scope = self.local_scope_for_address(&address)?;
        self.ensure_source(&scope);
        let _ = self.refresh_local_source(&scope);
        let workspace_key = resolve_workspace_key(
            &address.workspace_path,
            address.workspace_identity.as_deref(),
        );
        let deleted = self.delete_archived_row(&workspace_key, &address.task_id)?;
        if deleted {
            self.notify_tasks_removed(&scope, vec![address.task_id.clone()], false);
        }
        let _ = self.refresh_local_source(&scope);
        Ok(deleted)
    }

    pub fn delete_archived_tasks(&self, params: &Json) -> ProjectResult<Json> {
        let object = expect_object(params, "deleteArchivedTasks params")?;
        reject_unknown_fields(object, &["address", "taskIds"], "deleteArchivedTasks")?;
        let address = parse_address(
            object
                .get("address")
                .ok_or_else(|| invalid_input("address is required"))?,
        )?;
        let task_ids_value = object
            .get("taskIds")
            .ok_or_else(|| invalid_input("taskIds is required"))?;
        let raw_ids = crate::wire::string_array(task_ids_value, "taskIds", "deleteArchivedTasks")?;
        let mut task_ids: Vec<String> = Vec::new();
        let mut seen = HashSet::new();
        for id in raw_ids {
            if seen.insert(id.clone()) {
                task_ids.push(id);
            }
        }
        if task_ids.is_empty() {
            return Ok(json!({
                "deletedTaskIds": [],
                "skippedTaskIds": [],
                "failedTaskIds": [],
            }));
        }
        let scope = self.local_scope_for_address(&address)?;
        self.ensure_source(&scope);
        let _ = self.refresh_local_source(&scope);
        let workspace_key = resolve_workspace_key(
            &address.workspace_path,
            address.workspace_identity.as_deref(),
        );
        let mut deleted_task_ids = Vec::new();
        let mut skipped_task_ids = Vec::new();
        let mut failed_task_ids = Vec::new();
        for task_id in &task_ids {
            match self.delete_archived_row(&workspace_key, task_id) {
                Ok(true) => deleted_task_ids.push(task_id.clone()),
                Ok(false) => skipped_task_ids.push(task_id.clone()),
                Err(_) => failed_task_ids.push(task_id.clone()),
            }
        }
        if !deleted_task_ids.is_empty() {
            self.notify_tasks_removed(&scope, deleted_task_ids.clone(), false);
        }
        let _ = self.refresh_local_source(&scope);
        Ok(json!({
            "deletedTaskIds": deleted_task_ids,
            "skippedTaskIds": skipped_task_ids,
            "failedTaskIds": failed_task_ids,
        }))
    }

    pub fn preview_archived_task_deletion(&self, params: &Json) -> ProjectResult<Json> {
        let object = expect_object(params, "previewArchivedTaskDeletion params")?;
        reject_unknown_fields(object, &["address"], "previewArchivedTaskDeletion")?;
        let address = parse_address(
            object
                .get("address")
                .ok_or_else(|| invalid_input("address is required"))?,
        )?;
        let preview = self.preview_one(&address)?;
        serde_json::to_value(preview)
            .map_err(|error| plain(format!("Unable to serialize preview: {error}")))
    }

    pub fn preview_archived_task_deletions(&self, params: &Json) -> ProjectResult<Json> {
        let object = expect_object(params, "previewArchivedTaskDeletions params")?;
        reject_unknown_fields(object, &["addresses"], "previewArchivedTaskDeletions")?;
        let addresses_value = object
            .get("addresses")
            .ok_or_else(|| invalid_input("addresses is required"))?;
        let addresses = addresses_value
            .as_array()
            .ok_or_else(|| invalid_input("addresses must be an array"))?;
        let mut results: Vec<Json> = Vec::with_capacity(addresses.len());
        for value in addresses {
            match self.preview_one_json(value) {
                Ok(item) => results.push(json!({ "preview": item })),
                Err(error) => results.push(json!({ "error": { "code": error.message() } })),
            }
        }
        Ok(json!({ "results": results }))
    }

    fn preview_one_json(&self, address_value: &Json) -> ProjectResult<Json> {
        let address = parse_address(address_value)?;
        let preview = self.preview_one(&address)?;
        serde_json::to_value(preview)
            .map_err(|error| plain(format!("Unable to serialize preview: {error}")))
    }

    fn preview_one(&self, address: &TaskAddress) -> ProjectResult<SessionDeletionPreview> {
        self.deletion_source(address)?;
        let archived = self.is_task_archived(address);
        let mut preview = self.data_port.preview_session_deletion(
            &address.task_id,
            &address.workspace_path,
            address.workspace_identity.as_deref(),
        )?;
        if !archived && !preview.completed && !preview.incomplete {
            preview.blocked_reason = Some("not-archived".to_owned());
        }
        Ok(preview)
    }

    fn deletion_source(&self, address: &TaskAddress) -> ProjectResult<LocalScope> {
        // Local attachment: resolveSource always resolves a local scope.
        if address.source_server_id.is_some() || address.remote_session_id.is_some() {
            return Err(plain("session-data.identity-mismatch"));
        }
        if is_remote_identity(address.workspace_identity.as_deref()) {
            return Err(plain("session-data.unavailable"));
        }
        Ok(LocalScope {
            workspace_path: address.workspace_path.clone(),
            workspace_identity: address.workspace_identity.clone(),
        })
    }

    fn is_task_archived(&self, address: &TaskAddress) -> bool {
        let key = resolve_workspace_key(
            &address.workspace_path,
            address.workspace_identity.as_deref(),
        );
        let row: Option<ProjectTaskRow> = self
            .db
            .with(|conn| {
                conn.query_row(
                    "SELECT * FROM tasks WHERE workspace_key=? AND task_id=?",
                    params![key, address.task_id],
                    task_row_from_row,
                )
                .optional()
                .map_err(sql_error)
            })
            .ok()
            .flatten();
        row.is_some_and(|row| row.archived == 1 && row.deleted == 0)
    }

    pub fn permanently_delete_archived_task(&self, params: &Json) -> ProjectResult<Json> {
        let object = expect_object(params, "permanentlyDeleteArchivedTask params")?;
        reject_unknown_fields(
            object,
            &["address", "revision", "operationId"],
            "permanentlyDeleteArchivedTask",
        )?;
        let address = parse_address(
            object
                .get("address")
                .ok_or_else(|| invalid_input("address is required"))?,
        )?;
        let revision =
            required_nonempty_string(object, "revision", "permanentlyDeleteArchivedTask")?;
        let operation_id =
            required_nonempty_string(object, "operationId", "permanentlyDeleteArchivedTask")?;
        let scope = self.deletion_source(&address)?;
        let reserved = self.reserve_permanent_deletion(&address)?;
        if !reserved {
            let result = SessionDeletionResult {
                session_id: address.task_id.clone(),
                status: "blocked".to_owned(),
                session_ids: Vec::new(),
                retained_artifacts: 0,
                reason: Some("not-archived".to_owned()),
            };
            return serde_json::to_value(result)
                .map_err(|error| plain(format!("Unable to serialize deletion result: {error}")));
        }
        let result = self.data_port.execute_session_deletion(
            &address.task_id,
            &address.workspace_path,
            address.workspace_identity.as_deref(),
            &revision,
            &operation_id,
        )?;
        match result.status.as_str() {
            "deleted" => {
                self.complete_permanent_deletion(&address, &result.session_ids)?;
                self.notify_tasks_removed(&scope, result.session_ids.clone(), true);
                let _ = self.refresh_local_source(&scope);
            }
            "blocked" => {
                self.release_permanent_deletion(&address)?;
            }
            _ => {}
        }
        serde_json::to_value(result)
            .map_err(|error| plain(format!("Unable to serialize deletion result: {error}")))
    }

    pub fn set_project_display_order(&self, params: &Json) -> ProjectResult<()> {
        let object = expect_object(params, "setProjectDisplayOrder params")?;
        let order = normalize_project_display_order(object.get("order"));
        if self.display_order.set(order.clone()) {
            self.backend.set_project_display_order(&order);
            self.changes.notify_projects();
        }
        Ok(())
    }

    // ── Task index mutations ───────────────────────────────────────────────

    fn mutate_rename(&self, workspace_key: &str, task_id: &str, title: &str) -> ProjectResult<()> {
        self.db.with(|conn| {
            write_transaction(conn, |conn| {
                let row: Option<ProjectTaskRow> = conn
                    .query_row(
                        "SELECT * FROM tasks WHERE workspace_key=? AND task_id=?",
                        params![workspace_key, task_id],
                        task_row_from_row,
                    )
                    .optional()
                    .map_err(sql_error)?;
                let Some(row) = row else {
                    return Err(plain("task.not-found"));
                };
                if row.deleted != 0 {
                    return Err(plain("task.not-found"));
                }
                let updated_meta = {
                    let mut map = row
                        .meta_json
                        .as_deref()
                        .and_then(|text| serde_json::from_str::<Json>(text).ok())
                        .and_then(|value| value.as_object().cloned())
                        .unwrap_or_default();
                    map.insert("taskId".to_owned(), Json::String(row.task_id.clone()));
                    map.insert("workspacePath".to_owned(), Json::String(row.workspace_path.clone()));
                    map.insert("title".to_owned(), Json::String(title.to_owned()));
                    map.insert("titleOverridden".to_owned(), Json::Bool(true));
                    Json::Object(map)
                };
                conn.execute(
                    "UPDATE tasks SET title=?, title_overridden=1, handoff_pending=handoff_pending | 2, meta_json=? WHERE workspace_key=? AND task_id=?",
                    params![
                        title,
                        serde_json::to_string(&updated_meta).unwrap_or_default(),
                        workspace_key,
                        task_id
                    ],
                )
                .map_err(sql_error)?;
                Ok(())
            })
        })
    }

    fn mutate_pin(&self, workspace_key: &str, task_id: &str, pinned: bool) -> ProjectResult<()> {
        self.db.with(|conn| {
            write_transaction(conn, |conn| {
                let row: Option<ProjectTaskRow> = conn
                    .query_row(
                        "SELECT * FROM tasks WHERE workspace_key=? AND task_id=?",
                        params![workspace_key, task_id],
                        task_row_from_row,
                    )
                    .optional()
                    .map_err(sql_error)?;
                match row {
                    Some(row) if row.deleted == 0 => {}
                    _ => return Err(plain(format!("task index 中不存在 task: {task_id}"))),
                }
                conn.execute(
                    "UPDATE tasks SET pinned=? WHERE workspace_key=? AND task_id=?",
                    params![if pinned { 1 } else { 0 }, workspace_key, task_id],
                )
                .map_err(sql_error)?;
                Ok(())
            })
        })
    }

    fn mutate_archive(
        &self,
        workspace_key: &str,
        task_id: &str,
        archived: bool,
    ) -> ProjectResult<()> {
        self.db.with(|conn| {
            write_transaction(conn, |conn| {
                let row: Option<ProjectTaskRow> = conn
                    .query_row(
                        "SELECT * FROM tasks WHERE workspace_key=? AND task_id=?",
                        params![workspace_key, task_id],
                        task_row_from_row,
                    )
                    .optional()
                    .map_err(sql_error)?;
                let row = match row {
                    Some(row) if row.deleted == 0 => row,
                    _ => return Err(plain(format!("task index 中不存在 task: {task_id}"))),
                };
                conn.execute(
                    "UPDATE tasks SET archived=? WHERE workspace_key=? AND task_id=?",
                    params![if archived { 1 } else { 0 }, workspace_key, task_id],
                )
                .map_err(sql_error)?;
                if !archived && row.archived == 1 {
                    conn.execute(
                        "UPDATE tasks SET unarchived_at=? WHERE workspace_key=? AND task_id=?",
                        params![now_ms(), workspace_key, task_id],
                    )
                    .map_err(sql_error)?;
                }
                if archived && row.archived != 1 {
                    conn.execute(
                        "UPDATE automations SET enabled=0, lifecycle_status='paused', updated_at=? WHERE workspace_key=? AND target_task_id=? AND enabled=1 AND lifecycle_status='active'",
                        params![now_ms(), workspace_key, task_id],
                    )
                    .map_err(sql_error)?;
                }
                Ok(())
            })
        })
    }

    fn mutate_delete(&self, workspace_key: &str, task_id: &str) -> ProjectResult<()> {
        self.db.with(|conn| {
            conn.execute(
                "UPDATE tasks SET deleted=1, cli_deleted=1, handoff_pending=handoff_pending & ~1 WHERE workspace_key=? AND task_id=?",
                params![workspace_key, task_id],
            )
            .map_err(sql_error)?;
            Ok(())
        })
    }

    fn delete_archived_row(&self, workspace_key: &str, task_id: &str) -> ProjectResult<bool> {
        self.db.with(|conn| {
            write_transaction(conn, |conn| {
                let row: Option<ProjectTaskRow> = conn
                    .query_row(
                        "SELECT * FROM tasks WHERE workspace_key=? AND task_id=?",
                        params![workspace_key, task_id],
                        task_row_from_row,
                    )
                    .optional()
                    .map_err(sql_error)?;
                let Some(row) = row else {
                    return Ok(false);
                };
                if row.deleted != 0 || row.archived != 1 {
                    return Ok(false);
                }
                conn.execute(
                    "UPDATE tasks SET deleted=1, cli_deleted=1, handoff_pending=handoff_pending | 1 WHERE workspace_key=? AND task_id=?",
                    params![workspace_key, task_id],
                )
                .map_err(sql_error)?;
                Ok(true)
            })
        })
    }

    fn mutate_mark_read(
        &self,
        workspace_key: &str,
        task_id: &str,
        expected_unread_at: Option<i64>,
    ) -> ProjectResult<Json> {
        self.db.with(|conn| {
            write_transaction(conn, |conn| {
                if let Some(expected) = expected_unread_at {
                    conn.execute(
                        "UPDATE tasks SET last_unread_at=max(last_unread_at,unread_at), unread_at=NULL WHERE workspace_key=? AND task_id=? AND deleted=0 AND unread_at=?",
                        params![workspace_key, task_id, expected],
                    )
                    .map_err(sql_error)?;
                } else {
                    let row = read_task_row_conn(conn, workspace_key, task_id)?;
                    match row {
                        Some(row) if row.deleted == 0 => {}
                        _ => return Err(plain(format!("task index 中不存在 task: {task_id}"))),
                    }
                    conn.execute(
                        "UPDATE tasks SET unread_at=NULL WHERE workspace_key=? AND task_id=?",
                        params![workspace_key, task_id],
                    )
                    .map_err(sql_error)?;
                }
                let row = read_task_row_conn(conn, workspace_key, task_id)?;
                match row {
                    Some(row) if row.deleted == 0 => Ok(row_to_meta_with_defaults(&row)),
                    _ => Err(plain(format!("task index 中不存在 task: {task_id}"))),
                }
            })
        })
    }

    fn mutate_mark_unread(&self, workspace_key: &str, task_id: &str) -> ProjectResult<Json> {
        self.db.with(|conn| {
            write_transaction(conn, |conn| {
                let row = read_task_row_conn(conn, workspace_key, task_id)?;
                let row = match row {
                    Some(row) if row.deleted == 0 => row,
                    _ => return Err(plain(format!("task index 中不存在 task: {task_id}"))),
                };
                let now = now_ms();
                let watermark = row.last_unread_at + 1;
                let previous = row.unread_at.unwrap_or(0) + 1;
                let unread = now.max(watermark).max(previous);
                conn.execute(
                    "UPDATE tasks SET unread_at=?, last_unread_at=max(last_unread_at, ?) WHERE workspace_key=? AND task_id=?",
                    params![unread, unread, workspace_key, task_id],
                )
                .map_err(sql_error)?;
                let row = read_task_row_conn(conn, workspace_key, task_id)?;
                match row {
                    Some(row) => Ok(row_to_meta_with_defaults(&row)),
                    None => Err(plain(format!("task index 中不存在 task: {task_id}"))),
                }
            })
        })
    }

    // ── Permanent deletion receipts ────────────────────────────────────────

    fn permanently_deleted_ids(&self, scope: &LocalScope) -> ProjectResult<Vec<String>> {
        let key = resolve_workspace_key(&scope.workspace_path, scope.workspace_identity.as_deref());
        self.db.with(|conn| {
            let mut stmt = conn
                .prepare("SELECT task_id FROM task_purge WHERE workspace_key=? AND state='deleted'")
                .map_err(sql_error)?;
            let rows = stmt
                .query_map(params![key], |row| row.get::<_, String>(0))
                .map_err(sql_error)?;
            let mut ids = Vec::new();
            for row in rows {
                ids.push(row.map_err(sql_error)?);
            }
            Ok(ids)
        })
    }

    fn removed_signal_json(
        &self,
        scope: &LocalScope,
        task_ids: Vec<String>,
        permanently_deleted: bool,
    ) -> Json {
        let mut signal = Map::new();
        signal.insert(
            "workspacePath".to_owned(),
            Json::String(scope.workspace_path.clone()),
        );
        if let Some(identity) = &scope.workspace_identity {
            signal.insert(
                "workspaceIdentity".to_owned(),
                Json::String(identity.clone()),
            );
        }
        signal.insert(
            "taskIds".to_owned(),
            Json::Array(task_ids.into_iter().map(Json::String).collect()),
        );
        signal.insert(
            "permanentlyDeleted".to_owned(),
            Json::Bool(permanently_deleted),
        );
        Json::Object(signal)
    }

    fn notify_tasks_removed(
        &self,
        scope: &LocalScope,
        task_ids: Vec<String>,
        permanently_deleted: bool,
    ) {
        let signal = self.removed_signal_json(scope, task_ids, permanently_deleted);
        self.backend.on_tasks_removed(&signal);
        self.removed_listeners.emit_json(&signal);
    }

    fn reserve_permanent_deletion(&self, address: &TaskAddress) -> ProjectResult<bool> {
        let key = resolve_workspace_key(
            &address.workspace_path,
            address.workspace_identity.as_deref(),
        );
        self.db.with(|conn| {
            write_transaction(conn, |conn| {
                let receipt: Option<String> = conn
                    .query_row(
                        "SELECT state FROM task_purge WHERE workspace_key=? AND task_id=?",
                        params![key, address.task_id],
                        |row| row.get(0),
                    )
                    .optional()
                    .map_err(sql_error)?;
                let row = read_task_row_conn(conn, &key, &address.task_id)?;
                let archived = row
                    .as_ref()
                    .is_some_and(|row| row.archived == 1 && row.deleted == 0);
                if receipt.is_none() && !archived {
                    return Ok(false);
                }
                conn.execute(
                    "INSERT OR IGNORE INTO task_purge(workspace_key,task_id,state) VALUES(?,?,'pending')",
                    params![key, address.task_id],
                )
                .map_err(sql_error)?;
                Ok(true)
            })
        })
    }

    fn release_permanent_deletion(&self, address: &TaskAddress) -> ProjectResult<()> {
        let key = resolve_workspace_key(
            &address.workspace_path,
            address.workspace_identity.as_deref(),
        );
        self.db.with(|conn| {
            conn.execute(
                "DELETE FROM task_purge WHERE workspace_key=? AND task_id=? AND state='pending'",
                params![key, address.task_id],
            )
            .map_err(sql_error)?;
            Ok(())
        })
    }

    fn complete_permanent_deletion(
        &self,
        address: &TaskAddress,
        session_ids: &[String],
    ) -> ProjectResult<()> {
        let key = resolve_workspace_key(
            &address.workspace_path,
            address.workspace_identity.as_deref(),
        );
        self.db.with(|conn| {
            write_transaction(conn, |conn| {
                for id in session_ids {
                    conn.execute(
                        "INSERT INTO task_purge(workspace_key,task_id,state) VALUES(?,?,'deleted') ON CONFLICT(workspace_key,task_id) DO UPDATE SET state='deleted'",
                        params![key, id],
                    )
                    .map_err(sql_error)?;
                    for table in ["tasks", "task_group_members", "task_group_admissions"] {
                        conn.execute(
                            &format!("DELETE FROM {table} WHERE workspace_key=? AND task_id=?"),
                            params![key, id],
                        )
                        .map_err(sql_error)?;
                    }
                }
                Ok(())
            })
        })
    }

    // ── Query helpers ──────────────────────────────────────────────────────

    fn query_list_db(
        &self,
        query: &ListQuery,
        host_mode: bool,
        scopes: &[WorkspaceScope],
        limit: Option<usize>,
    ) -> ProjectResult<(Vec<Json>, usize, bool)> {
        self.db.with(|conn| {
            query_task_list_sql(conn, query, host_mode, scopes, limit, &self.owner_host_id)
        })
    }
}

// ── Parsing helpers ─────────────────────────────────────────────────────────

pub fn parse_address(value: &Json) -> ProjectResult<TaskAddress> {
    let object = expect_object(value, "address")?;
    reject_unknown_fields(
        object,
        &[
            "sourceServerId",
            "remoteSessionId",
            "workspacePath",
            "workspaceIdentity",
            "taskId",
        ],
        "address",
    )?;
    let source_server_id = optional_nonempty_string_field(object, "sourceServerId")?;
    let remote_session_id = optional_nonempty_string_field(object, "remoteSessionId")?;
    let workspace_path = required_nonempty_string(object, "workspacePath", "address")?;
    let workspace_identity = optional_nonempty_string_field(object, "workspaceIdentity")?;
    let task_id = required_nonempty_string(object, "taskId", "address")?;
    if remote_session_id.is_some() && workspace_identity.is_none() {
        return Err(plain("remote task address requires workspaceIdentity"));
    }
    Ok(TaskAddress {
        source_server_id,
        remote_session_id,
        workspace_path,
        workspace_identity,
        task_id,
    })
}

fn optional_nonempty_string_field(
    object: &Map<String, Json>,
    key: &str,
) -> ProjectResult<Option<String>> {
    match object.get(key) {
        None | Some(Json::Null) => Ok(None),
        Some(Json::String(text)) if !text.trim().is_empty() => Ok(Some(text.trim().to_owned())),
        Some(_) => Err(invalid_input(format!("{key} must be a non-empty string"))),
    }
}

fn validate_cursor_base(value: &Json) -> ProjectResult<()> {
    let object = expect_object(value, "base")?;
    reject_unknown_fields(object, &["logEpoch", "seq"], "base")?;
    let _ = required_nonempty_string(object, "logEpoch", "base")?;
    match object.get("seq").and_then(json_nonnegative_integer) {
        Some(_) => Ok(()),
        None => Err(invalid_input("seq must be a non-negative integer")),
    }
}

/// JSON numbers larger than i32 arrive through the RPC layer as integral
/// floats (`Value` only has an i32 integer tag). Accept any non-negative
/// integral JSON number for integer protocol fields.
fn json_nonnegative_integer(value: &Json) -> Option<i64> {
    value.as_i64().filter(|integer| *integer >= 0).or_else(|| {
        value.as_f64().and_then(|number| {
            if number.is_finite() && number >= 0.0 && number.fract() == 0.0 {
                Some(number as i64)
            } else {
                None
            }
        })
    })
}

#[derive(Debug, Clone)]
enum Mutation {
    Rename { title: String },
    Pin { pinned: bool },
    Archive { archived: bool },
    Delete,
    DeleteArchived,
    MarkRead { expected_unread_at: Option<i64> },
    MarkUnread,
    Open,
    Resume,
}

fn parse_mutation(value: &Json) -> ProjectResult<Mutation> {
    let object = expect_object(value, "mutation")?;
    let kind = required_nonempty_string(object, "kind", "mutation")?;
    match kind.as_str() {
        "rename" => {
            reject_unknown_fields(object, &["kind", "title"], "mutation.rename")?;
            let title = required_string(object, "title", "mutation.rename")?;
            Ok(Mutation::Rename { title })
        }
        "pin" => {
            reject_unknown_fields(object, &["kind", "pinned"], "mutation.pin")?;
            let pinned = optional_bool(object, "pinned")?
                .ok_or_else(|| invalid_input("pinned is required"))?;
            Ok(Mutation::Pin { pinned })
        }
        "archive" => {
            reject_unknown_fields(object, &["kind", "archived"], "mutation.archive")?;
            let archived = optional_bool(object, "archived")?
                .ok_or_else(|| invalid_input("archived is required"))?;
            Ok(Mutation::Archive { archived })
        }
        "delete" => {
            reject_unknown_fields(object, &["kind"], "mutation.delete")?;
            Ok(Mutation::Delete)
        }
        "delete-archived" => {
            reject_unknown_fields(object, &["kind"], "mutation.delete-archived")?;
            Ok(Mutation::DeleteArchived)
        }
        "mark-read" => {
            reject_unknown_fields(object, &["kind", "expectedUnreadAt"], "mutation.mark-read")?;
            let expected = match object.get("expectedUnreadAt") {
                None | Some(Json::Null) => None,
                Some(value) => match json_nonnegative_integer(value) {
                    Some(integer) => Some(integer),
                    None => {
                        return Err(invalid_input(
                            "expectedUnreadAt must be a non-negative integer",
                        ))
                    }
                },
            };
            Ok(Mutation::MarkRead {
                expected_unread_at: expected,
            })
        }
        "mark-unread" => {
            reject_unknown_fields(object, &["kind"], "mutation.mark-unread")?;
            Ok(Mutation::MarkUnread)
        }
        "open" => {
            reject_unknown_fields(object, &["kind"], "mutation.open")?;
            Ok(Mutation::Open)
        }
        "resume" => {
            reject_unknown_fields(object, &["kind"], "mutation.resume")?;
            Ok(Mutation::Resume)
        }
        other => Err(plain(format!("未知 Controller mutation: {other}"))),
    }
}

#[derive(Debug, Clone)]
struct WorkspaceScope {
    workspace_path: String,
    workspace_identity: Option<String>,
    workspace_purpose: Option<String>,
}

#[derive(Debug, Clone)]
enum ListScopes {
    Host,
    Scopes(Vec<WorkspaceScope>),
}

#[derive(Debug, Clone)]
struct ListQuery {
    kind: String,
    scopes: ListScopes,
    sort_by: String,
    search: Option<String>,
    limit: Option<usize>,
    task_ids: Option<Vec<String>>,
}

fn parse_list_query(value: &Json) -> ProjectResult<ListQuery> {
    let object = expect_object(value, "listTaskList query")?;
    reject_unknown_fields(
        object,
        &[
            "kind",
            "workspaceScopes",
            "sortBy",
            "search",
            "limit",
            "taskIds",
        ],
        "listTaskList",
    )?;
    let kind = required_nonempty_string(object, "kind", "listTaskList")?;
    if !matches!(
        kind.as_str(),
        "pinned" | "archived" | "timeline" | "active" | "all"
    ) {
        return Err(invalid_input("Invalid task list kind"));
    }
    let scopes_value = object
        .get("workspaceScopes")
        .ok_or_else(|| invalid_input("workspaceScopes is required"))?;
    let scopes = match scopes_value {
        Json::String(text) if text == "host" => ListScopes::Host,
        Json::Array(items) => {
            let mut scopes = Vec::with_capacity(items.len());
            for item in items {
                let scope_object = expect_object(item, "workspaceScope")?;
                reject_unknown_fields(
                    scope_object,
                    &["workspacePath", "workspaceIdentity", "workspacePurpose"],
                    "workspaceScope",
                )?;
                let workspace_path =
                    required_nonempty_string(scope_object, "workspacePath", "workspaceScope")?;
                let workspace_identity =
                    optional_nonempty_string_field(scope_object, "workspaceIdentity")?;
                let workspace_purpose = match scope_object.get("workspacePurpose") {
                    None | Some(Json::Null) => None,
                    Some(Json::String(text)) if text == "project" || text == "conversation" => {
                        Some(text.clone())
                    }
                    Some(_) => {
                        return Err(invalid_input(
                            "workspacePurpose must be project or conversation",
                        ))
                    }
                };
                scopes.push(WorkspaceScope {
                    workspace_path,
                    workspace_identity,
                    workspace_purpose,
                });
            }
            ListScopes::Scopes(scopes)
        }
        _ => return Err(invalid_input("workspaceScopes must be host or an array")),
    };
    let sort_by = required_nonempty_string(object, "sortBy", "listTaskList")?;
    if sort_by != "created" && sort_by != "updated" {
        return Err(invalid_input("sortBy must be created or updated"));
    }
    let search = match object.get("search") {
        None | Some(Json::Null) => None,
        Some(Json::String(text)) => Some(text.clone()),
        Some(_) => return Err(invalid_input("search must be a string")),
    };
    let limit = match object.get("limit") {
        None | Some(Json::Null) => None,
        Some(Json::Number(number)) => {
            let value = number.as_f64().unwrap_or(0.0);
            if value.is_finite() && value > 0.0 {
                Some(value.floor() as usize)
            } else {
                None
            }
        }
        Some(_) => return Err(invalid_input("limit must be a number")),
    };
    let task_ids = match object.get("taskIds") {
        None | Some(Json::Null) => None,
        Some(value) => Some(crate::wire::string_array(value, "taskIds", "listTaskList")?),
    };
    Ok(ListQuery {
        kind,
        scopes,
        sort_by,
        search,
        limit,
        task_ids,
    })
}

fn matches_membership_kind(membership: &TaskMembership, kind: &str) -> bool {
    match kind {
        "pinned" => membership.pinned && !membership.archived,
        "archived" => membership.archived,
        "timeline" => !membership.pinned && !membership.archived,
        "active" => !membership.archived,
        _ => true,
    }
}

fn row_to_list_item(row: &WindowHostControllerTaskRow) -> Json {
    let mut object = row.meta.as_object().cloned().unwrap_or_default();
    if let Some(source_server_id) = &row.address.source_server_id {
        object.insert(
            "sourceServerId".to_owned(),
            Json::String(source_server_id.clone()),
        );
    }
    if let Some(remote_session_id) = &row.address.remote_session_id {
        object.insert(
            "remoteSessionId".to_owned(),
            Json::String(remote_session_id.clone()),
        );
    }
    object.insert(
        "sourceAvailability".to_owned(),
        Json::String(row.source_availability.clone()),
    );
    object.insert(
        "liveStatus".to_owned(),
        Json::String(row.live_status.clone()),
    );
    if let Some(activity) = &row.activity {
        object.insert("activity".to_owned(), activity.clone());
    }
    if let Some(snippets) = &row.search_snippets {
        object.insert(
            "searchSnippets".to_owned(),
            Json::Array(snippets.iter().cloned().map(Json::String).collect()),
        );
    }
    Json::Object(object)
}

fn compare_list_items(left: &Json, right: &Json, sort_by: &str) -> std::cmp::Ordering {
    let field = if sort_by == "created" {
        "createdAt"
    } else {
        "updatedAt"
    };
    let left_at = left.get(field).and_then(Json::as_i64).unwrap_or(0);
    let right_at = right.get(field).and_then(Json::as_i64).unwrap_or(0);
    right_at.cmp(&left_at).then_with(|| {
        let left_id = left.get("taskId").and_then(Json::as_str).unwrap_or("");
        let right_id = right.get("taskId").and_then(Json::as_str).unwrap_or("");
        locale_compare(left_id, right_id)
    })
}

fn locale_compare(left: &str, right: &str) -> std::cmp::Ordering {
    crate::paths::locale_compare(left, right)
}

fn read_task_row_conn(
    conn: &Connection,
    workspace_key: &str,
    task_id: &str,
) -> ProjectResult<Option<ProjectTaskRow>> {
    conn.query_row(
        "SELECT * FROM tasks WHERE workspace_key=? AND task_id=?",
        params![workspace_key, task_id],
        task_row_from_row,
    )
    .optional()
    .map_err(sql_error)
}

fn normalize_meta_for_scope(meta: Json, address: &TaskAddress) -> Json {
    let mut meta = meta;
    if let Some(object) = meta.as_object_mut() {
        object.insert(
            "workspacePath".to_owned(),
            Json::String(address.workspace_path.clone()),
        );
        match &address.workspace_identity {
            Some(identity) => {
                object.insert(
                    "workspaceIdentity".to_owned(),
                    Json::String(identity.clone()),
                );
            }
            None => {
                object.remove("workspaceIdentity");
            }
        }
    }
    meta
}

// ── Task list SQL (mirrors taskIndexRepo.queryTaskList + rowToTaskListItem) ─

const TASK_SEARCH_SNIPPET_PREFIX_RADIUS: usize = 20;
const TASK_SEARCH_SNIPPET_SUFFIX_RADIUS: usize = 72;
const TASK_SEARCH_SNIPPET_MAX_CHARS: usize = 140;
const TASK_SEARCH_SNIPPET_LIMIT: usize = 4;

fn normalize_snippet_text(text: &str) -> String {
    let collapsed = text.split_whitespace().collect::<Vec<_>>().join(" ");
    collapsed
        .chars()
        .take(TASK_SEARCH_SNIPPET_MAX_CHARS)
        .collect()
}

fn lowercase_chars(text: &str) -> Vec<char> {
    text.chars()
        .map(|ch| ch.to_lowercase().next().unwrap_or(ch))
        .collect()
}

fn build_search_snippets(searchable_text: &str, search: Option<&str>) -> Vec<String> {
    let Some(search) = search else {
        return Vec::new();
    };
    if search.is_empty() || searchable_text.trim().is_empty() {
        return Vec::new();
    }
    let original: Vec<char> = searchable_text.chars().collect();
    let lowered = lowercase_chars(searchable_text);
    let needle = lowercase_chars(search);
    if needle.is_empty() || needle.len() > lowered.len() {
        return Vec::new();
    }
    let mut snippets: Vec<String> = Vec::new();
    let mut ranges: Vec<(usize, usize)> = Vec::new();
    let mut cursor = 0usize;
    while snippets.len() < TASK_SEARCH_SNIPPET_LIMIT && cursor < lowered.len() {
        let match_index = (cursor..=lowered.len() - needle.len())
            .find(|&index| lowered[index..index + needle.len()] == needle[..]);
        let Some(match_index) = match_index else {
            break;
        };
        let start = match_index.saturating_sub(TASK_SEARCH_SNIPPET_PREFIX_RADIUS);
        let end =
            (match_index + needle.len() + TASK_SEARCH_SNIPPET_SUFFIX_RADIUS).min(original.len());
        let prefix = if start > 0 { "..." } else { "" };
        let suffix = if end < original.len() { "..." } else { "" };
        let window: String = original[start..end].iter().collect();
        let snippet = normalize_snippet_text(&format!("{prefix}{window}{suffix}"));
        let overlaps = ranges
            .iter()
            .any(|&(range_start, range_end)| range_end.min(end) > range_start.max(start));
        if !snippet.is_empty() && !overlaps {
            snippets.push(snippet);
            ranges.push((start, end));
        }
        cursor = match_index + needle.len();
    }
    if snippets.is_empty() {
        let fallback = normalize_snippet_text(searchable_text);
        if !fallback.is_empty() {
            return vec![fallback];
        }
    }
    snippets
}

fn query_task_list_sql(
    conn: &Connection,
    query: &ListQuery,
    host_mode: bool,
    scopes: &[WorkspaceScope],
    limit: Option<usize>,
    owner_host_id: &str,
) -> ProjectResult<(Vec<Json>, usize, bool)> {
    use rusqlite::types::Value as SqlValue;
    let mut where_clauses: Vec<String> = vec![
        "deleted = 0".to_owned(),
        "coalesce(cli_deleted,0) = 0".to_owned(),
        "cli_created_at IS NOT NULL".to_owned(),
        "provider = ?".to_owned(),
    ];
    let mut args: Vec<SqlValue> = vec![SqlValue::Text(WITCODE_AGENT_PROVIDER.to_owned())];
    if host_mode {
        where_clauses.push("host_id = ?".to_owned());
        args.push(SqlValue::Text(owner_host_id.to_owned()));
    } else {
        let mut keys: Vec<String> = scopes
            .iter()
            .map(|scope| {
                resolve_workspace_key(&scope.workspace_path, scope.workspace_identity.as_deref())
            })
            .filter(|key| !key.trim().is_empty())
            .collect();
        keys.sort();
        keys.dedup();
        if keys.is_empty() {
            return Ok((Vec::new(), 0, false));
        }
        let marks = vec!["?"; keys.len()].join(",");
        where_clauses.push(format!("workspace_key IN ({marks})"));
        for key in keys {
            args.push(SqlValue::Text(key));
        }
    }
    if let Some(task_ids) = &query.task_ids {
        if task_ids.is_empty() {
            return Ok((Vec::new(), 0, false));
        }
        let marks = vec!["?"; task_ids.len()].join(",");
        where_clauses.push(format!("task_id IN ({marks})"));
        for task_id in task_ids {
            args.push(SqlValue::Text(task_id.clone()));
        }
    }
    match query.kind.as_str() {
        "pinned" => {
            where_clauses.push("pinned = 1".to_owned());
            where_clauses.push("archived = 0".to_owned());
        }
        "archived" => {
            where_clauses.push("archived = 1".to_owned());
        }
        "all" => {}
        _ => {
            where_clauses.push("pinned = 0".to_owned());
            where_clauses.push("archived = 0".to_owned());
        }
    }
    let search = query
        .search
        .as_deref()
        .map(str::trim)
        .filter(|text| !text.is_empty());
    if let Some(search) = search {
        where_clauses.push(
            "(LOWER(CASE WHEN title_overridden=1 THEN title ELSE cli_title END) LIKE ? OR LOWER(searchable_text) LIKE ?)"
                .to_owned(),
        );
        let pattern = format!("%{}%", search.to_lowercase());
        args.push(SqlValue::Text(pattern.clone()));
        args.push(SqlValue::Text(pattern));
    }
    let where_clause = where_clauses.join(" AND ");
    let total: i64 = conn
        .query_row(
            &format!("SELECT COUNT(1) AS total FROM tasks WHERE {where_clause}"),
            rusqlite::params_from_iter(args.iter()),
            |row| row.get(0),
        )
        .map_err(sql_error)?;
    let order_by = if query.sort_by == "created" {
        "cli_created_at DESC, cli_updated_at DESC, task_id DESC"
    } else {
        "cli_updated_at DESC, cli_created_at DESC, task_id DESC"
    };
    let limit_clause = match limit {
        Some(limit) => format!(" LIMIT {limit}"),
        None => String::new(),
    };
    let mut stmt = conn
        .prepare(&format!(
            "SELECT * FROM tasks WHERE {where_clause} ORDER BY {order_by}{limit_clause}"
        ))
        .map_err(sql_error)?;
    let rows = stmt
        .query_map(rusqlite::params_from_iter(args.iter()), task_row_from_row)
        .map_err(sql_error)?;
    let purpose_by_key: HashMap<String, String> = scopes
        .iter()
        .filter_map(|scope| {
            let purpose = scope.workspace_purpose.clone()?;
            Some((
                resolve_workspace_key(&scope.workspace_path, scope.workspace_identity.as_deref()),
                purpose,
            ))
        })
        .collect();
    let mut items = Vec::new();
    for row in rows {
        let row = row.map_err(sql_error)?;
        let mut item = row_to_meta_with_defaults(&row);
        let snippets = build_search_snippets(&row.searchable_text, search);
        if !snippets.is_empty() {
            if let Some(object) = item.as_object_mut() {
                object.insert(
                    "searchSnippet".to_owned(),
                    Json::String(snippets[0].clone()),
                );
                object.insert(
                    "searchSnippets".to_owned(),
                    Json::Array(snippets.into_iter().map(Json::String).collect()),
                );
            }
        }
        if let Some(purpose) = purpose_by_key.get(&row.workspace_key) {
            if let Some(object) = item.as_object_mut() {
                object.insert("workspacePurpose".to_owned(), Json::String(purpose.clone()));
            }
        }
        items.push(item);
    }
    let total_usize = total.max(0) as usize;
    let has_more = total_usize > items.len();
    Ok((items, total_usize, has_more))
}
