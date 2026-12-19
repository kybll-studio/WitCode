//! Source Server management service: connection lifecycle, directory
//! mutations, operation logs, update/stop/restart control and migration
//! forwarding.
//!
//! Mirrors upstream `sourceServerManagement.ts` and the supporting desktop host
//! modules (`sourceServerConnectionManager.ts`, `sourceServerDirectory.ts`,
//! `sourceServerOperationLogs.ts`). Connections are executed exclusively
//! through an injected [`SourceServerTransport`].

use std::cell::Cell;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use serde_json::{json, Value as Json};
use witcode_storage::paths::WitcodePaths;

use crate::codes::*;
use crate::compat::{
    compare_compatibility_versions, evaluate_source_server_compatibility, CompatibilityManifest,
};
use crate::credentials::{create_store_access, load_usable, CredentialAccess};
use crate::error::{ServiceError, ServiceResult};
use crate::identity::build_server_remote_workspace_identity;
use crate::listeners::ListenerRegistry;
use crate::model::{
    is_valid_wsl_user, parse_running_tasks_result, ConnectionProfile, ConnectionStateSnapshot,
    DeclaredWorkspace, HandshakeRecord, InstallPreview, ManagementSnapshot, MigrationCount,
    MigrationPathAction, MigrationReport, OperationLog, ProfileTarget, ServerInfo,
    SourceServerRecord, SourceServerUpdateRequest, UpdateConnectionProfileInput,
    WorkspaceHistoryEntry,
};
use crate::normalize::{normalize_remote_connection_error, sanitize_remote_connection_log};
use crate::operation_logs::{OperationCompletion, OperationLogs};
use crate::settings_store::{now_ms, DirectorySettings, SettingsPatch, SettingsStore};
use crate::transport::{
    read_server_command_result, BoxFuture, InstallOrUpdateOptions, ProbeResult, ReleaseAsset,
    ResolvedTarget, SourceServerTransport, TransportContext, TransportLogSink,
};
use crate::workspace::SourceServerWorkspaceService;

pub const PROFILE_LIFECYCLE_ACTIVE: &str = "active";
pub const PROFILE_LIFECYCLE_RETIRED: &str = "retired";
pub const INSTALL_STATE_INSTALLED: &str = "installed";
pub const INSTALL_STATE_UNINSTALLED: &str = "uninstalled";

const MAX_DECLARED_WORKSPACES: usize = 20;

/// Options passed to a [`ReleaseResolver`] invocation.
#[derive(Clone, Default)]
pub struct ReleaseResolveOptions {
    pub signal: Option<Arc<AtomicBool>>,
    pub on_log: Option<TransportLogSink>,
    /// True while only resolving release metadata (for the install preview).
    pub metadata_only: bool,
}

/// Resolves download/install metadata for a Source Server release. The default
/// management service has no resolver and therefore reports updates as
/// unavailable rather than pretending to download.
pub type ReleaseResolver = Arc<
    dyn Fn(
            ProbeResult,
            ProfileTarget,
            ReleaseResolveOptions,
        ) -> BoxFuture<'static, ServiceResult<Option<ReleaseAsset>>>
        + Send
        + Sync,
>;

/// Callback invoked before a Source Server record and its profiles are removed.
pub type BeforeSourceServerRemovedHook =
    Arc<dyn Fn(String) -> BoxFuture<'static, ServiceResult<()>> + Send + Sync>;

/// Callback invoked when a profile is updated or removed and may have been the
/// last profile bound to a remote-project host.
pub type ReleaseUnboundProfileHostHook = Arc<
    dyn Fn(ConnectionProfile, Vec<ConnectionProfile>) -> BoxFuture<'static, ServiceResult<()>>
        + Send
        + Sync,
>;

struct FailingCredentialAccess {
    message: String,
}

impl CredentialAccess for FailingCredentialAccess {
    fn load(&self, _key: &str) -> ServiceResult<Option<String>> {
        Err(ServiceError::new(self.message.clone()))
    }

    fn save(&self, _key: &str, _value: &str) -> ServiceResult<()> {
        Err(ServiceError::new(self.message.clone()))
    }

    fn delete(&self, _key: &str) -> ServiceResult<()> {
        Err(ServiceError::new(self.message.clone()))
    }
}

/// Injectable configuration for [`SourceServerManagementService`].
pub struct ManagementOptions {
    pub paths: WitcodePaths,
    pub settings_file: Option<PathBuf>,
    pub credentials: Option<Arc<dyn CredentialAccess>>,
    pub transport: Arc<dyn SourceServerTransport>,
    pub workspace_service: Option<Arc<SourceServerWorkspaceService>>,
    pub release_resolver: Option<ReleaseResolver>,
    pub now: Arc<dyn Fn() -> i64 + Send + Sync>,
    pub compatibility_manifest: CompatibilityManifest,
    pub on_before_source_server_removed: Option<BeforeSourceServerRemovedHook>,
    pub release_unbound_profile_host: Option<ReleaseUnboundProfileHostHook>,
    pub on_connection_log: Option<TransportLogSink>,
}

impl ManagementOptions {
    pub fn new(paths: &WitcodePaths, transport: Arc<dyn SourceServerTransport>) -> Self {
        let version = env!("CARGO_PKG_VERSION").to_owned();
        Self {
            paths: paths.clone(),
            settings_file: None,
            credentials: None,
            transport,
            workspace_service: Some(Arc::new(SourceServerWorkspaceService::new(paths.clone()))),
            release_resolver: None,
            now: Arc::new(now_ms),
            compatibility_manifest: CompatibilityManifest::new(version.clone(), version),
            on_before_source_server_removed: None,
            release_unbound_profile_host: None,
            on_connection_log: None,
        }
    }

    pub fn with_settings_file(mut self, settings_file: PathBuf) -> Self {
        self.settings_file = Some(settings_file);
        self
    }

    pub fn with_credentials(mut self, credentials: Arc<dyn CredentialAccess>) -> Self {
        self.credentials = Some(credentials);
        self
    }

    pub fn with_workspace_service(
        mut self,
        workspace_service: Arc<SourceServerWorkspaceService>,
    ) -> Self {
        self.workspace_service = Some(workspace_service);
        self
    }

    pub fn without_workspace_service(mut self) -> Self {
        self.workspace_service = None;
        self
    }

    pub fn with_release_resolver(mut self, resolver: ReleaseResolver) -> Self {
        self.release_resolver = Some(resolver);
        self
    }

    pub fn with_now(mut self, now: Arc<dyn Fn() -> i64 + Send + Sync>) -> Self {
        self.now = now;
        self
    }

    pub fn with_compatibility_manifest(mut self, manifest: CompatibilityManifest) -> Self {
        self.compatibility_manifest = manifest;
        self
    }

    pub fn with_on_before_source_server_removed(
        mut self,
        hook: BeforeSourceServerRemovedHook,
    ) -> Self {
        self.on_before_source_server_removed = Some(hook);
        self
    }

    pub fn with_release_unbound_profile_host(
        mut self,
        hook: ReleaseUnboundProfileHostHook,
    ) -> Self {
        self.release_unbound_profile_host = Some(hook);
        self
    }

    pub fn with_on_connection_log(mut self, sink: TransportLogSink) -> Self {
        self.on_connection_log = Some(sink);
        self
    }
}

#[derive(Clone)]
struct Route {
    profile: ConnectionProfile,
    target: ResolvedTarget,
}

struct OnlineConnection {
    #[allow(dead_code)]
    source_server_id: String,
    profile_id: String,
    #[allow(dead_code)]
    profile: ConnectionProfile,
    target: ResolvedTarget,
    #[allow(dead_code)]
    server_info: ServerInfo,
    profile_ids: HashSet<String>,
}

#[derive(Clone)]
struct LifecycleFlight {
    id: u64,
    kind: &'static str,
    profile_id: String,
    source_server_id: Option<String>,
    abort: Arc<AtomicBool>,
    transport_signal: Arc<AtomicBool>,
    local_cancel_active: Arc<AtomicBool>,
    local_canceled: Arc<AtomicBool>,
}

#[derive(Debug, Clone, Default)]
struct CompatibilityFields {
    update_availability: Option<String>,
    current_version: Option<String>,
    available_version: Option<String>,
    minimum_version: Option<String>,
    upgrade_target: Option<String>,
    downgraded_from: Option<String>,
}

impl CompatibilityFields {
    fn from_snapshot(snapshot: &ConnectionStateSnapshot) -> Self {
        Self {
            update_availability: snapshot.update_availability.clone(),
            current_version: snapshot.current_version.clone(),
            available_version: snapshot.available_version.clone(),
            minimum_version: snapshot.minimum_version.clone(),
            upgrade_target: snapshot.upgrade_target.clone(),
            downgraded_from: snapshot.downgraded_from.clone(),
        }
    }

    fn apply_to(&self, fields: &mut StateFields) {
        if fields.update_availability.is_none() {
            fields.update_availability = self.update_availability.clone();
        }
        if fields.current_version.is_none() {
            fields.current_version = self.current_version.clone();
        }
        if fields.available_version.is_none() {
            fields.available_version = self.available_version.clone();
        }
        if fields.minimum_version.is_none() {
            fields.minimum_version = self.minimum_version.clone();
        }
        if fields.upgrade_target.is_none() {
            fields.upgrade_target = self.upgrade_target.clone();
        }
        if fields.downgraded_from.is_none() {
            fields.downgraded_from = self.downgraded_from.clone();
        }
    }
}

#[derive(Debug, Clone, Default)]
struct StateFields {
    source_server_id: Option<String>,
    error: Option<String>,
    update_availability: Option<String>,
    current_version: Option<String>,
    available_version: Option<String>,
    minimum_version: Option<String>,
    upgrade_target: Option<String>,
    downgraded_from: Option<String>,
    error_code: Option<String>,
    retryable: Option<bool>,
    install_preview: Option<InstallPreview>,
    running_tasks: Option<Vec<Json>>,
    pending_source_server_id: Option<String>,
}

struct ManagerState {
    generation: u64,
    next_flight_id: u64,
    states: Vec<ConnectionStateSnapshot>,
    compatibility: HashMap<String, CompatibilityFields>,
    online: HashMap<String, OnlineConnection>,
    reconnect_inputs: HashMap<String, Route>,
    flights: Vec<LifecycleFlight>,
    profile_ids_by_source: HashMap<String, HashSet<String>>,
}

impl ManagerState {
    fn new() -> Self {
        Self {
            generation: 0,
            next_flight_id: 1,
            states: Vec::new(),
            compatibility: HashMap::new(),
            online: HashMap::new(),
            reconnect_inputs: HashMap::new(),
            flights: Vec::new(),
            profile_ids_by_source: HashMap::new(),
        }
    }

    fn remember_profile(&mut self, source_server_id: &str, profile_id: &str) {
        self.profile_ids_by_source
            .entry(source_server_id.to_owned())
            .or_default()
            .insert(profile_id.to_owned());
    }
}

struct HandshakeOutcome {
    identity_changed: bool,
    effective_profile: ConnectionProfile,
}

/// Source Server management service backing the `source-server-management`
/// ServiceChannel.
pub struct SourceServerManagementService {
    settings: SettingsStore,
    credentials: Arc<dyn CredentialAccess>,
    transport: Arc<dyn SourceServerTransport>,
    workspace_service: Option<Arc<SourceServerWorkspaceService>>,
    release_resolver: Option<ReleaseResolver>,
    logs: Arc<OperationLogs>,
    state: Mutex<ManagerState>,
    state_listeners: Arc<ListenerRegistry<Json>>,
    directory_listeners: Arc<ListenerRegistry<Json>>,
    now: Arc<dyn Fn() -> i64 + Send + Sync>,
    compatibility_manifest: CompatibilityManifest,
    on_before_source_server_removed: Option<BeforeSourceServerRemovedHook>,
    release_unbound_profile_host: Option<ReleaseUnboundProfileHostHook>,
    on_connection_log: Option<TransportLogSink>,
}

impl SourceServerManagementService {
    pub fn new(paths: WitcodePaths, transport: Arc<dyn SourceServerTransport>) -> Self {
        Self::with_options(ManagementOptions::new(&paths, transport))
    }

    pub fn with_options(options: ManagementOptions) -> Self {
        let credentials = match options.credentials {
            Some(credentials) => credentials,
            None => match create_store_access(&options.paths) {
                Ok(access) => access,
                Err(error) => Arc::new(FailingCredentialAccess {
                    message: error.message,
                }),
            },
        };
        let settings = SettingsStore::new(&options.paths, options.settings_file);
        let logs = Arc::new(OperationLogs::new(Arc::clone(&options.now)));
        Self {
            settings,
            credentials,
            transport: options.transport,
            workspace_service: options.workspace_service,
            release_resolver: options.release_resolver,
            logs,
            state: Mutex::new(ManagerState::new()),
            state_listeners: Arc::new(ListenerRegistry::new()),
            directory_listeners: Arc::new(ListenerRegistry::new()),
            now: options.now,
            compatibility_manifest: options.compatibility_manifest,
            on_before_source_server_removed: options.on_before_source_server_removed,
            release_unbound_profile_host: options.release_unbound_profile_host,
            on_connection_log: options.on_connection_log,
        }
    }

    pub fn settings_file(&self) -> &std::path::Path {
        self.settings.settings_file()
    }

    fn now(&self) -> i64 {
        (self.now)()
    }

    fn lock_state(&self) -> MutexGuard<'_, ManagerState> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn transport_context(&self) -> TransportContext {
        TransportContext {
            signal: None,
            on_log: self.on_connection_log.clone(),
        }
    }

    // ── Listener plumbing ────────────────────────────────────────────────────

    pub fn subscribe_state_delta(&self, listener: Arc<dyn Fn(Json) + Send + Sync>) -> u64 {
        self.state_listeners
            .subscribe(Arc::new(move |value: &Json| listener(value.clone())))
    }

    pub fn unsubscribe_state_delta(&self, subscription: u64) {
        self.state_listeners.unsubscribe(subscription);
    }

    pub fn subscribe_directory_delta(&self, listener: Arc<dyn Fn(Json) + Send + Sync>) -> u64 {
        self.directory_listeners
            .subscribe(Arc::new(move |value: &Json| listener(value.clone())))
    }

    pub fn unsubscribe_directory_delta(&self, subscription: u64) {
        self.directory_listeners.unsubscribe(subscription);
    }

    pub fn subscribe_operation_log(&self, listener: Arc<dyn Fn(Json) + Send + Sync>) -> u64 {
        let logs = self.logs.listeners();
        logs.subscribe(Arc::new(move |entry: &OperationLog| {
            listener(entry.to_json());
        }))
    }

    pub fn unsubscribe_operation_log(&self, subscription: u64) {
        self.logs.listeners().unsubscribe(subscription);
    }

    fn emit_state_delta(&self, generation: u64, snapshot: &ConnectionStateSnapshot) {
        let payload = json!({
            "generation": generation,
            "state": snapshot.to_json(),
        });
        self.state_listeners.emit(&payload);
    }

    fn publish_directory_change(&self) {
        let generation = {
            let mut state = self.lock_state();
            state.generation += 1;
            state.generation
        };
        self.directory_listeners
            .emit(&json!({ "generation": generation }));
    }

    // ── Settings helpers ─────────────────────────────────────────────────────

    /// Runs a directory transaction through [`SettingsStore::update_directory`]
    /// and publishes `onDidChangeDirectory` only when a patch was persisted.
    fn update_directory<T>(
        &self,
        operation: impl FnOnce(&mut DirectorySettings) -> ServiceResult<(T, Option<SettingsPatch>)>,
    ) -> ServiceResult<T> {
        let persisted = Cell::new(false);
        let value = self.settings.update_directory(|directory| {
            let (value, patch) = operation(directory)?;
            persisted.set(patch.as_ref().is_some_and(|patch| !patch.is_empty()));
            Ok((value, patch))
        })?;
        if persisted.get() {
            self.publish_directory_change();
        }
        Ok(value)
    }

    fn read_profile(&self, profile_id: &str) -> ServiceResult<ConnectionProfile> {
        let directory = self.settings.read_directory()?;
        directory
            .profile(profile_id)
            .cloned()
            .ok_or_else(|| ServiceError::new(format!("Unknown Connection Profile: {profile_id}")))
    }

    // ── Credential helpers ───────────────────────────────────────────────────

    fn credential_remember(
        &self,
        previous: &mut BTreeMap<String, Option<String>>,
        key: &str,
    ) -> ServiceResult<()> {
        if key.is_empty() {
            return Err(ServiceError::new("Credential key is required"));
        }
        if !previous.contains_key(key) {
            let value = load_usable(&*self.credentials, key);
            previous.insert(key.to_owned(), value);
        }
        Ok(())
    }

    fn credential_save(
        &self,
        previous: &mut BTreeMap<String, Option<String>>,
        key: &str,
        value: &str,
    ) -> ServiceResult<()> {
        self.credential_remember(previous, key)?;
        self.credentials.save(key, value)
    }

    fn credential_delete(
        &self,
        previous: &mut BTreeMap<String, Option<String>>,
        key: Option<&str>,
    ) -> ServiceResult<()> {
        let Some(key) = key else { return Ok(()) };
        if key.is_empty() {
            return Ok(());
        }
        self.credential_remember(previous, key)?;
        self.credentials.delete(key)
    }

    fn restore_credentials(&self, previous: &BTreeMap<String, Option<String>>) {
        for (key, value) in previous {
            let result = match value {
                Some(value) => self.credentials.save(key, value),
                None => self.credentials.delete(key),
            };
            if let Err(error) = result {
                tracing::warn!(
                    "Failed to restore a connection profile credential: {}",
                    error.message
                );
            }
        }
    }

    // ── Connection state helpers ─────────────────────────────────────────────

    fn get_state_by_profile(&self, profile_id: &str) -> ConnectionStateSnapshot {
        let now = self.now();
        self.lock_state()
            .states
            .iter()
            .find(|state| state.profile_id == profile_id)
            .cloned()
            .unwrap_or_else(|| ConnectionStateSnapshot {
                profile_id: profile_id.to_owned(),
                source_server_id: None,
                state: "absent".to_owned(),
                error: None,
                update_availability: None,
                current_version: None,
                available_version: None,
                minimum_version: None,
                upgrade_target: None,
                downgraded_from: None,
                update_cancelable: None,
                error_code: None,
                retryable: None,
                install_preview: None,
                running_tasks: None,
                pending_source_server_id: None,
                recovery_attempt: None,
                recovery_limit: None,
                recovery_budget_exhausted: None,
                updated_at: now,
            })
    }

    fn list_states(&self) -> Vec<ConnectionStateSnapshot> {
        self.lock_state().states.clone()
    }

    fn set_state(
        &self,
        profile_id: &str,
        state_name: &str,
        mut fields: StateFields,
    ) -> ConnectionStateSnapshot {
        let now = self.now();
        let (snapshot, state_generation, record_source) = {
            let mut guard = self.lock_state();
            let previous = guard
                .states
                .iter()
                .find(|state| state.profile_id == profile_id)
                .cloned();
            let inherited = if matches!(state_name, "retrying" | "offline" | "updating") {
                guard
                    .compatibility
                    .get(profile_id)
                    .cloned()
                    .or_else(|| previous.as_ref().map(CompatibilityFields::from_snapshot))
            } else {
                None
            };
            if let Some(inherited) = inherited {
                inherited.apply_to(&mut fields);
            }
            let update_cancelable = if state_name == "updating"
                && guard.flights.iter().any(|flight| {
                    flight.kind == "update"
                        && flight.profile_id == profile_id
                        && flight.local_cancel_active.load(Ordering::SeqCst)
                        && !flight.local_canceled.load(Ordering::SeqCst)
                }) {
                Some(true)
            } else {
                None
            };
            let snapshot = ConnectionStateSnapshot {
                profile_id: profile_id.to_owned(),
                source_server_id: fields.source_server_id,
                state: state_name.to_owned(),
                error: fields.error,
                update_availability: fields.update_availability,
                current_version: fields.current_version,
                available_version: fields.available_version,
                minimum_version: fields.minimum_version,
                upgrade_target: fields.upgrade_target,
                downgraded_from: fields.downgraded_from,
                update_cancelable,
                error_code: fields.error_code,
                retryable: fields.retryable,
                install_preview: fields.install_preview,
                running_tasks: fields.running_tasks,
                pending_source_server_id: fields.pending_source_server_id,
                recovery_attempt: None,
                recovery_limit: None,
                recovery_budget_exhausted: None,
                updated_at: now,
            };
            if snapshot.current_version.is_some() || snapshot.update_availability.is_some() {
                guard.compatibility.insert(
                    profile_id.to_owned(),
                    CompatibilityFields::from_snapshot(&snapshot),
                );
            }
            if let Some(existing) = guard
                .states
                .iter_mut()
                .find(|state| state.profile_id == profile_id)
            {
                *existing = snapshot.clone();
            } else {
                guard.states.push(snapshot.clone());
            }
            guard.generation += 1;
            let generation = guard.generation;
            let record_source = previous
                .as_ref()
                .filter(|previous| previous.state == "online" && state_name != "online")
                .and_then(|previous| previous.source_server_id.clone());
            (snapshot, generation, record_source)
        };
        self.emit_state_delta(state_generation, &snapshot);
        if let Some(source_server_id) = record_source {
            if let Err(error) = self.record_last_online(&source_server_id, now) {
                tracing::warn!(
                    "Failed to persist last online timestamp for a Source Server: {}",
                    error.message
                );
            }
        }
        snapshot
    }

    fn record_last_online(&self, source_server_id: &str, timestamp: i64) -> ServiceResult<()> {
        self.update_directory(|directory| {
            let should_update = directory.server(source_server_id).is_some_and(|server| {
                server
                    .last_online_at
                    .is_none_or(|previous| timestamp > previous)
            });
            if !should_update {
                return Ok(((), None));
            }
            if let Some(server) = directory.server_mut(source_server_id) {
                server.last_online_at = Some(timestamp);
            }
            let servers = directory.servers.clone();
            Ok((
                (),
                Some(SettingsPatch {
                    source_servers: Some(servers),
                    ..Default::default()
                }),
            ))
        })
    }

    fn remove_state_for_profile(&self, profile_id: &str) {
        let mut state = self.lock_state();
        state.states.retain(|entry| entry.profile_id != profile_id);
        state.compatibility.remove(profile_id);
    }

    fn remove_flight(&self, flight_id: u64) {
        self.lock_state()
            .flights
            .retain(|flight| flight.id != flight_id);
    }

    fn register_flight(
        &self,
        kind: &'static str,
        profile_id: &str,
        source_server_id: Option<String>,
        local_cancel_active: bool,
    ) -> LifecycleFlight {
        let mut state = self.lock_state();
        let id = state.next_flight_id;
        state.next_flight_id += 1;
        let flight = LifecycleFlight {
            id,
            kind,
            profile_id: profile_id.to_owned(),
            source_server_id,
            abort: Arc::new(AtomicBool::new(false)),
            transport_signal: Arc::new(AtomicBool::new(false)),
            local_cancel_active: Arc::new(AtomicBool::new(local_cancel_active)),
            local_canceled: Arc::new(AtomicBool::new(false)),
        };
        state.flights.push(flight.clone());
        flight
    }

    fn disable_local_cancel(&self, flight_id: u64) {
        let state = self.lock_state();
        if let Some(flight) = state.flights.iter().find(|flight| flight.id == flight_id) {
            flight.local_cancel_active.store(false, Ordering::SeqCst);
        }
    }

    // ── Public queries ───────────────────────────────────────────────────────

    pub fn get_snapshot(
        &self,
        _refresh_migration_counts: Option<bool>,
    ) -> ServiceResult<ManagementSnapshot> {
        for attempt in 0..4 {
            let start = self.lock_state().generation;
            let directory = self.settings.read_directory()?;
            let states = self.list_states();
            let migration_counts = self.compute_migration_counts(&directory.servers);
            let end = self.lock_state().generation;
            if start == end || attempt == 3 {
                let failed_path_count = migration_counts
                    .iter()
                    .map(|count| match count {
                        MigrationCount::Available {
                            failed_path_count, ..
                        } => *failed_path_count,
                        _ => 0,
                    })
                    .sum::<u64>();
                let abandoned_path_count = migration_counts
                    .iter()
                    .map(|count| match count {
                        MigrationCount::Available {
                            abandoned_path_count,
                            ..
                        } => *abandoned_path_count,
                        _ => 0,
                    })
                    .sum::<u64>();
                return Ok(ManagementSnapshot {
                    generation: end,
                    profiles: directory.profiles,
                    servers: directory.servers,
                    workspace_history: directory.workspace_history,
                    states,
                    failed_path_count,
                    abandoned_path_count,
                    migration_counts,
                });
            }
        }
        unreachable!("snapshot loop returns on the final attempt")
    }

    fn compute_migration_counts(&self, servers: &[SourceServerRecord]) -> Vec<MigrationCount> {
        let mut counts = Vec::with_capacity(servers.len());
        for server in servers {
            let source_server_id = server.source_server_id.clone();
            let online = {
                let state = self.lock_state();
                state.online.contains_key(&source_server_id)
            };
            if !online {
                counts.push(MigrationCount::RequiresConnection { source_server_id });
                continue;
            }
            let Some(workspace_service) = &self.workspace_service else {
                counts.push(MigrationCount::Unavailable { source_server_id });
                continue;
            };
            match (
                workspace_service.get_failed_path_count(),
                workspace_service.get_abandoned_path_count(),
            ) {
                (Ok(failed_path_count), Ok(abandoned_path_count)) => {
                    counts.push(MigrationCount::Available {
                        source_server_id,
                        failed_path_count,
                        abandoned_path_count,
                    });
                }
                _ => counts.push(MigrationCount::Unavailable { source_server_id }),
            }
        }
        counts
    }

    pub fn get_recent_operation_logs(&self, profile_id: &str) -> ServiceResult<Vec<OperationLog>> {
        let directory = self.settings.read_directory()?;
        let logs = match directory.profile(profile_id) {
            Some(profile) => self
                .logs
                .read(profile_id, profile.source_server_id.as_deref()),
            None => self.logs.read(profile_id, None),
        };
        Ok(logs)
    }

    // ── Directory mutations ──────────────────────────────────────────────────

    pub async fn rename_source(
        &self,
        source_server_id: &str,
        display_name: &str,
    ) -> ServiceResult<ManagementSnapshot> {
        let display_name = display_name.trim();
        if display_name.is_empty() {
            return Err(ServiceError::new("Source Server display name is required"));
        }
        let display_name = display_name.to_owned();
        self.update_directory(|directory| {
            let Some(server) = directory
                .servers
                .iter_mut()
                .find(|server| server.source_server_id == source_server_id)
            else {
                return Err(ServiceError::new(format!(
                    "Unknown Source Server: {source_server_id}"
                )));
            };
            server.display_name = display_name;
            let servers = directory.servers.clone();
            Ok((
                (),
                Some(SettingsPatch {
                    source_servers: Some(servers),
                    ..Default::default()
                }),
            ))
        })?;
        self.get_snapshot(None)
    }

    pub async fn rename_profile(
        &self,
        profile_id: &str,
        display_name: &str,
    ) -> ServiceResult<ManagementSnapshot> {
        let display_name = display_name.trim();
        if display_name.is_empty() {
            return Err(ServiceError::new(
                "Connection Profile display name is required",
            ));
        }
        let display_name = display_name.to_owned();
        self.update_directory(|directory| {
            let Some(profile) = directory
                .profiles
                .iter_mut()
                .find(|profile| profile.profile_id == profile_id)
            else {
                return Err(ServiceError::new(format!(
                    "Unknown Connection Profile: {profile_id}"
                )));
            };
            profile.display_name = Some(display_name);
            let profiles = directory.profiles.clone();
            Ok((
                (),
                Some(SettingsPatch {
                    connection_profiles: Some(profiles),
                    ..Default::default()
                }),
            ))
        })?;
        self.get_snapshot(None)
    }

    pub async fn set_preferred_profile(
        &self,
        source_server_id: &str,
        profile_id: &str,
    ) -> ServiceResult<ManagementSnapshot> {
        self.update_directory(|directory| {
            let Some(server_index) = directory
                .servers
                .iter()
                .position(|server| server.source_server_id == source_server_id)
            else {
                return Err(ServiceError::new(format!(
                    "Unknown Source Server: {source_server_id}"
                )));
            };
            let belongs = directory.profiles.iter().any(|profile| {
                profile.profile_id == profile_id
                    && profile.is_active()
                    && profile.source_server_id.as_deref() == Some(source_server_id)
            });
            if !belongs {
                return Err(ServiceError::new(format!(
                    "Connection Profile {profile_id} does not belong to {source_server_id}"
                )));
            }
            directory.servers[server_index].preferred_profile_id = Some(profile_id.to_owned());
            let servers = directory.servers.clone();
            Ok((
                (),
                Some(SettingsPatch {
                    source_servers: Some(servers),
                    ..Default::default()
                }),
            ))
        })?;
        self.get_snapshot(None)
    }

    pub async fn update_profile(
        &self,
        input: UpdateConnectionProfileInput,
    ) -> ServiceResult<ManagementSnapshot> {
        let profile_display_name = input.profile_display_name.trim().to_owned();
        if profile_display_name.is_empty() {
            return Err(ServiceError::new(
                "Connection Profile display name is required",
            ));
        }
        let source_display_name = match &input.source_display_name {
            Some(value) => {
                let trimmed = value.trim();
                if trimmed.is_empty() {
                    return Err(ServiceError::new("Source Server display name is required"));
                }
                Some(trimmed.to_owned())
            }
            None => None,
        };
        let normalized_target = normalize_profile_target_for_update(&input.target)?;
        let previous_profile = self
            .settings
            .read_directory()?
            .profile(&input.profile_id)
            .cloned();
        let mut previous_credentials: BTreeMap<String, Option<String>> = BTreeMap::new();
        let result = self.settings.update_directory(|directory| {
            let Some(index) = directory
                .profiles
                .iter()
                .position(|profile| profile.profile_id == input.profile_id)
            else {
                return Err(ServiceError::new(format!(
                    "Unknown Connection Profile: {}",
                    input.profile_id
                )));
            };
            let current = directory.profiles[index].clone();
            if !current.is_active() {
                return Err(ServiceError::new(format!(
                    "Connection Profile is retired: {}",
                    input.profile_id
                )));
            }
            if current.transport != normalized_target.kind() {
                return Err(ServiceError::new(
                    "Connection Profile transport cannot be changed",
                ));
            }
            let mut next_target = normalized_target.clone();
            if let (ProfileTarget::Ssh(current_ssh), ProfileTarget::Ssh(next_ssh)) =
                (&current.target, &mut next_target)
            {
                let Some(method) = input.ssh_auth_method.as_deref() else {
                    return Err(ServiceError::new("SSH authentication method is required"));
                };
                if method == "password" {
                    next_ssh.private_key_path = None;
                    next_ssh.resource_packages = None;
                    let password_key = current_ssh
                        .password_credential_key
                        .clone()
                        .unwrap_or_else(|| credential_key(&input.profile_id, "password"));
                    let saved_password = current_ssh
                        .password_credential_key
                        .as_deref()
                        .and_then(|key| load_usable(&*self.credentials, key));
                    let transient_password = input
                        .transient_secrets
                        .password
                        .as_deref()
                        .map(str::trim)
                        .filter(|value| !value.is_empty());
                    if transient_password.is_none() && saved_password.is_none() {
                        return Err(ServiceError::new("SSH password is required"));
                    }
                    if let Some(password) = transient_password {
                        self.credential_save(&mut previous_credentials, &password_key, password)?;
                    }
                    self.credential_delete(
                        &mut previous_credentials,
                        current_ssh.private_key_passphrase_credential_key.as_deref(),
                    )?;
                    next_ssh.password_credential_key = Some(password_key);
                    next_ssh.private_key_passphrase_credential_key = None;
                } else {
                    let private_key_path = next_ssh
                        .private_key_path
                        .as_deref()
                        .map(str::trim)
                        .filter(|value| !value.is_empty())
                        .map(ToOwned::to_owned);
                    let Some(private_key_path) = private_key_path else {
                        return Err(ServiceError::new("SSH private key path is required"));
                    };
                    next_ssh.private_key_path = Some(private_key_path);
                    next_ssh.resource_packages = None;
                    self.credential_delete(
                        &mut previous_credentials,
                        current_ssh.password_credential_key.as_deref(),
                    )?;
                    let transient_passphrase = input
                        .transient_secrets
                        .private_key_passphrase
                        .as_deref()
                        .map(str::trim)
                        .filter(|value| !value.is_empty());
                    let passphrase_key = if let Some(passphrase) = transient_passphrase {
                        let key = current_ssh
                            .private_key_passphrase_credential_key
                            .clone()
                            .unwrap_or_else(|| {
                                credential_key(&input.profile_id, "private-key-passphrase")
                            });
                        self.credential_save(&mut previous_credentials, &key, passphrase)?;
                        Some(key)
                    } else if current_ssh.private_key_path == next_ssh.private_key_path
                        && current_ssh.private_key_passphrase_credential_key.is_some()
                    {
                        current_ssh.private_key_passphrase_credential_key.clone()
                    } else {
                        self.credential_delete(
                            &mut previous_credentials,
                            current_ssh.private_key_passphrase_credential_key.as_deref(),
                        )?;
                        None
                    };
                    next_ssh.password_credential_key = None;
                    next_ssh.private_key_passphrase_credential_key = passphrase_key;
                }
            }
            if let ProfileTarget::Wsl(wsl) = &mut next_target {
                if let Some(user) = &wsl.user {
                    if !is_valid_wsl_user(user) {
                        return Err(ServiceError::new("WSL user is invalid"));
                    }
                }
            }
            let mut updated = current.clone();
            updated.display_name = Some(profile_display_name.clone());
            updated.target = next_target;
            updated.last_connect_error = None;
            directory.profiles[index] = updated.clone();
            let mut servers_patch = None;
            if let Some(source_display_name) = &source_display_name {
                let Some(source_id) = current.source_server_id.as_deref() else {
                    return Err(ServiceError::new(
                        "Unidentified Connection Profile cannot rename a Source Server",
                    ));
                };
                let Some(server) = directory
                    .servers
                    .iter_mut()
                    .find(|server| server.source_server_id == source_id)
                else {
                    return Err(ServiceError::new(format!(
                        "Unknown Source Server: {source_id}"
                    )));
                };
                server.display_name = source_display_name.clone();
                servers_patch = Some(directory.servers.clone());
            }
            let profiles = directory.profiles.clone();
            Ok((
                updated,
                Some(SettingsPatch {
                    connection_profiles: Some(profiles),
                    source_servers: servers_patch,
                    workspace_history: None,
                    conversation_workspaces: None,
                }),
            ))
        });
        match result {
            Ok(_) => self.publish_directory_change(),
            Err(error) => {
                self.restore_credentials(&previous_credentials);
                return Err(error);
            }
        }
        if let (Some(previous), Some(hook)) =
            (previous_profile, self.release_unbound_profile_host.clone())
        {
            let after = self.settings.read_directory()?;
            hook(previous, after.profiles).await?;
        }
        self.get_snapshot(None)
    }

    pub async fn remove_profile(&self, profile_id: &str) -> ServiceResult<ManagementSnapshot> {
        let before = self.settings.read_directory()?;
        if let (Some(removed), Some(hook)) = (
            before.profile(profile_id).cloned(),
            self.release_unbound_profile_host.clone(),
        ) {
            let remaining = before
                .profiles
                .iter()
                .filter(|profile| profile.profile_id != profile_id)
                .cloned()
                .collect();
            hook(removed, remaining).await?;
        }
        let mut previous_credentials: BTreeMap<String, Option<String>> = BTreeMap::new();
        let result = self.settings.update_directory(|directory| {
            let Some(index) = directory
                .profiles
                .iter()
                .position(|profile| profile.profile_id == profile_id)
            else {
                return Ok((false, None));
            };
            let removed = directory.profiles[index].clone();
            for key in profile_credential_keys(&removed) {
                self.credential_delete(&mut previous_credentials, Some(&key))?;
            }
            let remaining_profiles: Vec<ConnectionProfile> = directory
                .profiles
                .iter()
                .filter(|profile| profile.profile_id != profile_id)
                .cloned()
                .collect();
            let history: Vec<WorkspaceHistoryEntry> = directory
                .workspace_history
                .iter()
                .filter(|entry| entry.profile_id != profile_id)
                .cloned()
                .collect();
            let servers: Vec<SourceServerRecord> = directory
                .servers
                .iter()
                .map(|server| {
                    let mut next = server.clone();
                    if next.preferred_profile_id.as_deref() == Some(profile_id) {
                        next.preferred_profile_id = remaining_profiles
                            .iter()
                            .find(|candidate| {
                                candidate.is_active()
                                    && candidate.source_server_id.as_deref()
                                        == Some(server.source_server_id.as_str())
                            })
                            .map(|candidate| candidate.profile_id.clone());
                    }
                    next
                })
                .collect();
            Ok((
                true,
                Some(SettingsPatch {
                    connection_profiles: Some(remaining_profiles),
                    source_servers: Some(servers),
                    workspace_history: Some(history),
                    conversation_workspaces: None,
                }),
            ))
        });
        let persisted = match result {
            Ok(persisted) => persisted,
            Err(error) => {
                self.restore_credentials(&previous_credentials);
                return Err(error);
            }
        };
        if persisted {
            self.publish_directory_change();
        }
        self.remove_profile_runtime(profile_id);
        self.get_snapshot(None)
    }

    pub async fn remove_source_server(
        &self,
        source_server_id: &str,
    ) -> ServiceResult<ManagementSnapshot> {
        let before = self.settings.read_directory()?;
        let exists = before
            .servers
            .iter()
            .any(|server| server.source_server_id == source_server_id)
            || before
                .profiles
                .iter()
                .any(|profile| profile.source_server_id.as_deref() == Some(source_server_id))
            || before
                .workspace_history
                .iter()
                .any(|entry| entry.source_server_id.as_deref() == Some(source_server_id));
        if !exists {
            return self.get_snapshot(None);
        }
        let Some(callback) = self.on_before_source_server_removed.clone() else {
            return Err(removal_error(
                SOURCE_SERVER_REMOVE_CALLBACK_MISSING,
                "Source Server removal requires the Host attachment cleanup callback",
            ));
        };
        self.disconnect_source_runtime(source_server_id, None);
        if let Err(error) = callback(source_server_id.to_owned()).await {
            return Err(removal_error(
                SOURCE_SERVER_REMOVE_CALLBACK_FAILED,
                error.message,
            ));
        }
        let before_remove = self.settings.read_directory()?;
        let removed_profiles: Vec<ConnectionProfile> = before_remove
            .profiles
            .iter()
            .filter(|profile| profile.source_server_id.as_deref() == Some(source_server_id))
            .cloned()
            .collect();
        let mut previous_credentials: BTreeMap<String, Option<String>> = BTreeMap::new();
        let update = self.settings.update_directory(|directory| {
            let profiles_to_remove: Vec<ConnectionProfile> = directory
                .profiles
                .iter()
                .filter(|profile| profile.source_server_id.as_deref() == Some(source_server_id))
                .cloned()
                .collect();
            let removed_profile_ids: HashSet<String> = profiles_to_remove
                .iter()
                .map(|profile| profile.profile_id.clone())
                .collect();
            let has_any = !profiles_to_remove.is_empty()
                || directory
                    .servers
                    .iter()
                    .any(|server| server.source_server_id == source_server_id)
                || directory
                    .workspace_history
                    .iter()
                    .any(|entry| entry.source_server_id.as_deref() == Some(source_server_id))
                || directory
                    .conversation_workspaces
                    .contains_key(source_server_id);
            if !has_any {
                return Ok((false, None));
            }
            for profile in &profiles_to_remove {
                for key in profile_credential_keys(profile) {
                    self.credential_delete(&mut previous_credentials, Some(&key))?;
                }
            }
            let profiles: Vec<ConnectionProfile> = directory
                .profiles
                .iter()
                .filter(|profile| profile.source_server_id.as_deref() != Some(source_server_id))
                .cloned()
                .collect();
            let servers: Vec<SourceServerRecord> = directory
                .servers
                .iter()
                .filter(|server| server.source_server_id != source_server_id)
                .cloned()
                .collect();
            let history: Vec<WorkspaceHistoryEntry> = directory
                .workspace_history
                .iter()
                .filter(|entry| {
                    entry.source_server_id.as_deref() != Some(source_server_id)
                        && !removed_profile_ids.contains(&entry.profile_id)
                })
                .cloned()
                .collect();
            let mut conversation_workspaces = directory.conversation_workspaces.clone();
            conversation_workspaces.remove(source_server_id);
            Ok((
                true,
                Some(SettingsPatch {
                    connection_profiles: Some(profiles),
                    source_servers: Some(servers),
                    workspace_history: Some(history),
                    conversation_workspaces: Some(conversation_workspaces),
                }),
            ))
        });
        let persistence: ServiceResult<bool> = match update {
            Ok(persisted) => Ok(persisted),
            Err(error) => Err(removal_error(
                SOURCE_SERVER_REMOVE_PERSIST_FAILED,
                error.message,
            )),
        };
        let persisted = match persistence {
            Ok(persisted) => persisted,
            Err(error) => {
                self.restore_credentials(&previous_credentials);
                return Err(error);
            }
        };
        if persisted {
            self.publish_directory_change();
        }
        for profile in &removed_profiles {
            self.remove_profile_runtime(&profile.profile_id);
        }
        self.get_snapshot(None)
    }

    pub async fn ensure_conversation_workspace(
        &self,
        source_server_id: &str,
    ) -> ServiceResult<Json> {
        let online_target = {
            let state = self.lock_state();
            state
                .online
                .get(source_server_id)
                .map(|online| online.target.clone())
        };
        let Some(target) = online_target else {
            return Err(ServiceError::new(format!(
                "Source Server must be connected: {source_server_id}"
            )));
        };
        let path = self
            .transport
            .prepare_conversation_workspace(&target, self.transport_context())
            .await?;
        let path = path.trim().to_owned();
        if path.is_empty() {
            return Err(ServiceError::new(
                "Remote host did not report a conversation workspace path",
            ));
        }
        let now = self.now();
        let source_id = source_server_id.to_owned();
        let path_for_store = path.clone();
        self.update_directory(|directory| {
            let mut conversation_workspaces = directory.conversation_workspaces.clone();
            conversation_workspaces.insert(
                source_id.clone(),
                json!({
                    "workspacePath": path_for_store.clone(),
                    "lastResolvedAt": now,
                }),
            );
            let history: Vec<WorkspaceHistoryEntry> = directory
                .workspace_history
                .iter()
                .filter(|entry| {
                    !(entry.source_server_id.as_deref() == Some(source_id.as_str())
                        && entry.workspace_path == path_for_store)
                })
                .cloned()
                .collect();
            Ok((
                (),
                Some(SettingsPatch {
                    connection_profiles: None,
                    source_servers: None,
                    workspace_history: Some(history),
                    conversation_workspaces: Some(conversation_workspaces),
                }),
            ))
        })?;
        Ok(json!({
            "path": path,
            "created": true,
            "workspacePurpose": "conversation",
        }))
    }

    // ── Connection lifecycle ─────────────────────────────────────────────────

    fn resolve_profile_target(&self, profile: &ConnectionProfile) -> ServiceResult<ResolvedTarget> {
        let (password, private_key_passphrase) = match &profile.target {
            ProfileTarget::Ssh(ssh) => (
                ssh.password_credential_key
                    .as_deref()
                    .and_then(|key| load_usable(&*self.credentials, key)),
                ssh.private_key_passphrase_credential_key
                    .as_deref()
                    .and_then(|key| load_usable(&*self.credentials, key)),
            ),
            _ => (None, None),
        };
        Ok(ResolvedTarget {
            target: profile.target.clone(),
            password,
            private_key_passphrase,
        })
    }

    fn update_in_progress_error_for(&self, profile: &ConnectionProfile) -> Option<ServiceError> {
        let state = self.lock_state();
        let in_progress = state.flights.iter().any(|flight| {
            flight.kind == "update"
                && (flight.profile_id == profile.profile_id
                    || (profile.source_server_id.is_some()
                        && flight.source_server_id.as_deref()
                            == profile.source_server_id.as_deref()))
        });
        in_progress.then(update_in_progress_error)
    }

    pub async fn connect_profile(
        &self,
        profile_id: &str,
        _retained_only: bool,
    ) -> ServiceResult<ManagementSnapshot> {
        match self.connect_profile_internal(profile_id, false).await {
            Ok(()) => self.get_snapshot(None),
            Err(error) if error.code() == Some(SOURCE_SERVER_IDENTITY_CHANGE_PENDING) => {
                self.get_snapshot(None)
            }
            Err(error) => Err(error),
        }
    }

    pub async fn confirm_identity_change(
        &self,
        profile_id: &str,
    ) -> ServiceResult<ManagementSnapshot> {
        self.connect_profile_internal(profile_id, true).await?;
        self.get_snapshot(None)
    }

    async fn connect_profile_internal(
        &self,
        profile_id: &str,
        confirm_identity_change: bool,
    ) -> ServiceResult<()> {
        let profile = self.read_profile(profile_id)?;
        let target = self.resolve_profile_target(&profile)?;
        if let Some(error) = self.update_in_progress_error_for(&profile) {
            return Err(error);
        }
        let logs = Arc::clone(&self.logs);
        let secrets = target.secret_values();
        let context = self.transport_context();
        logs.run("connect", &profile, secrets, Some(context), |ctx| {
            let profile = profile.clone();
            let target = target.clone();
            Box::pin(async move {
                self.connect_once(profile, target, confirm_identity_change, ctx)
                    .await
            })
        })
        .await?;
        Ok(())
    }

    async fn connect_once(
        &self,
        profile: ConnectionProfile,
        target: ResolvedTarget,
        confirm_identity_change: bool,
        context: TransportContext,
    ) -> ServiceResult<OperationCompletion> {
        if profile.transport != target.kind() {
            return Err(ServiceError::new(format!(
                "Connection Profile {} transport does not match target {}",
                profile.profile_id,
                target.kind()
            )));
        }
        if let Some(source_server_id) = &profile.source_server_id {
            let existing = {
                self.lock_state()
                    .online
                    .get(source_server_id)
                    .map(|online| (online.profile_id.clone(), online.source_server_id.clone()))
            };
            if let Some((owner_profile_id, owner_source_id)) = existing {
                context.throw_if_aborted()?;
                {
                    let mut state = self.lock_state();
                    if let Some(online) = state.online.get_mut(source_server_id) {
                        online.profile_ids.insert(profile.profile_id.clone());
                    }
                    state.remember_profile(source_server_id, &profile.profile_id);
                }
                self.set_state(
                    &profile.profile_id,
                    "online",
                    StateFields {
                        source_server_id: Some(source_server_id.clone()),
                        ..Default::default()
                    },
                );
                return Ok(OperationCompletion {
                    source_server_id: owner_source_id,
                    profile_id: owner_profile_id,
                });
            }
        }
        self.set_state(
            &profile.profile_id,
            "bootstrapping",
            StateFields {
                source_server_id: profile.source_server_id.clone(),
                ..Default::default()
            },
        );
        let secrets = target.secret_values();
        let result: ServiceResult<OperationCompletion> = async {
            context.throw_if_aborted()?;
            let probe = self.transport.probe(&target, context.clone()).await?;
            context.throw_if_aborted()?;
            if probe.installed {
                let installed_version = probe
                    .installed_version
                    .as_deref()
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                    .unwrap_or("unknown")
                    .to_owned();
                let compatible = compare_compatibility_versions(
                    &installed_version,
                    &self.compatibility_manifest.min_compatible_version,
                )
                .map(|ordering| ordering != std::cmp::Ordering::Less)
                .unwrap_or(false);
                if !compatible {
                    self.set_state(
                        &profile.profile_id,
                        "needs-upgrade",
                        StateFields {
                            source_server_id: profile.source_server_id.clone(),
                            update_availability: Some("required".to_owned()),
                            current_version: Some(installed_version.clone()),
                            available_version: Some(
                                self.compatibility_manifest.product_version.clone(),
                            ),
                            minimum_version: Some(
                                self.compatibility_manifest.min_compatible_version.clone(),
                            ),
                            upgrade_target: Some("server".to_owned()),
                            downgraded_from: probe.downgraded_from.clone(),
                            error_code: Some(SOURCE_SERVER_UPGRADE_REQUIRED.to_owned()),
                            retryable: Some(false),
                            ..Default::default()
                        },
                    );
                    return Err(upgrade_required_error(
                        "server",
                        &installed_version,
                        &self.compatibility_manifest.min_compatible_version,
                    ));
                }
            } else {
                if profile.source_server_id.is_some() {
                    self.mark_source_uninstalled(&profile.profile_id)?;
                }
                let preview = if let Some(resolver) = self.release_resolver.clone() {
                    resolver(
                        probe.clone(),
                        target.target.clone(),
                        ReleaseResolveOptions {
                            signal: None,
                            on_log: None,
                            metadata_only: true,
                        },
                    )
                    .await
                    .ok()
                    .flatten()
                } else {
                    None
                };
                let install_preview = preview.map(|release| InstallPreview {
                    version: release.version,
                    install_path: probe.install_path.clone(),
                    size_bytes: release.size_bytes,
                });
                self.set_state(
                    &profile.profile_id,
                    "needs-install",
                    StateFields {
                        source_server_id: profile.source_server_id.clone(),
                        error_code: Some(SOURCE_SERVER_INSTALL_REQUIRED.to_owned()),
                        retryable: Some(false),
                        install_preview,
                        ..Default::default()
                    },
                );
                return Err(install_required_error());
            }
            let mut ingress = self
                .transport
                .ensure_daemon(&target, probe.daemon_status.clone(), context.clone())
                .await?;
            context.throw_if_aborted()?;
            let handshake = match self
                .transport
                .handshake(&target, &ingress, context.clone())
                .await
            {
                Ok(info) => info,
                Err(error) => {
                    if !ingress.reused_probe_status {
                        return Err(error);
                    }
                    tracing::warn!(
                        "Reused Source Server did not respond; checking it with serve --daemon"
                    );
                    context.log(
                        "daemon",
                        "Reused Source Server did not respond; checking it with serve --daemon",
                        None,
                        None,
                    );
                    ingress = self
                        .transport
                        .ensure_daemon(&target, None, context.clone())
                        .await?;
                    context.throw_if_aborted()?;
                    self.transport
                        .handshake(&target, &ingress, context.clone())
                        .await?
                }
            };
            let Some(server_compatibility) = handshake.compatibility.clone() else {
                self.set_state(
                    &profile.profile_id,
                    "needs-upgrade",
                    StateFields {
                        source_server_id: profile.source_server_id.clone(),
                        error_code: Some(SOURCE_SERVER_UPGRADE_REQUIRED.to_owned()),
                        retryable: Some(false),
                        ..Default::default()
                    },
                );
                return Err(upgrade_required_error(
                    "server",
                    &handshake.version,
                    &self.compatibility_manifest.min_compatible_version,
                ));
            };
            let evaluation = evaluate_source_server_compatibility(
                &self.compatibility_manifest,
                &server_compatibility,
            );
            let mut compat_fields = compatibility_state_fields(&evaluation);
            if !evaluation.compatible && evaluation.upgrade_target.is_some() {
                compat_fields.error_code = Some(SOURCE_SERVER_UPGRADE_REQUIRED.to_owned());
                compat_fields.retryable = Some(false);
                compat_fields.source_server_id = profile.source_server_id.clone();
                self.set_state(&profile.profile_id, "needs-upgrade", compat_fields);
                return Err(upgrade_required_error(
                    evaluation.upgrade_target.as_deref().unwrap_or("server"),
                    &evaluation.older_version,
                    &evaluation.required_minimum_version,
                ));
            }
            let connected_at = self.now();
            let record = HandshakeRecord {
                source_server_id: handshake.server_id.clone(),
                os_user: handshake
                    .identity
                    .as_ref()
                    .map(|identity| identity.os_user.clone()),
                hostname: handshake
                    .identity
                    .as_ref()
                    .map(|identity| identity.hostname.clone()),
                version: server_compatibility.product_version.clone(),
                connected_at: Some(connected_at),
                workspaces: handshake.workspaces.clone(),
            };
            let outcome =
                self.record_handshake(&profile.profile_id, record, confirm_identity_change)?;
            if outcome.identity_changed && !confirm_identity_change {
                self.set_state(
                    &profile.profile_id,
                    "identity-change-pending",
                    StateFields {
                        source_server_id: profile.source_server_id.clone(),
                        pending_source_server_id: Some(handshake.server_id.clone()),
                        error_code: Some(SOURCE_SERVER_IDENTITY_CHANGE_PENDING.to_owned()),
                        retryable: Some(false),
                        ..Default::default()
                    },
                );
                return Err(ServiceError::new(handshake_server_identity_message(
                    &profile.profile_id,
                    &handshake.server_id,
                ))
                .with_code(SOURCE_SERVER_IDENTITY_CHANGE_PENDING)
                .with_retryable(false));
            }
            let effective_profile = outcome.effective_profile;
            if effective_profile.profile_id != profile.profile_id {
                self.set_state(
                    &profile.profile_id,
                    "offline",
                    StateFields {
                        source_server_id: profile.source_server_id.clone(),
                        ..Default::default()
                    },
                );
            }
            context.throw_if_aborted()?;
            let source_server_id = handshake.server_id.clone();
            let mut fields = compat_fields;
            fields.source_server_id = Some(source_server_id.clone());
            let existing = {
                let state = self.lock_state();
                state
                    .online
                    .get(&source_server_id)
                    .map(|online| (online.source_server_id.clone(), online.profile_id.clone()))
            };
            if let Some((owner_source_id, owner_profile_id)) = existing {
                {
                    let mut state = self.lock_state();
                    if let Some(online) = state.online.get_mut(&source_server_id) {
                        online
                            .profile_ids
                            .insert(effective_profile.profile_id.clone());
                    }
                    state.remember_profile(&source_server_id, &effective_profile.profile_id);
                }
                self.set_state(&effective_profile.profile_id, "online", fields);
                return Ok(OperationCompletion {
                    source_server_id: owner_source_id,
                    profile_id: owner_profile_id,
                });
            }
            {
                let mut state = self.lock_state();
                let mut profile_ids = HashSet::new();
                profile_ids.insert(effective_profile.profile_id.clone());
                state.online.insert(
                    source_server_id.clone(),
                    OnlineConnection {
                        source_server_id: source_server_id.clone(),
                        profile_id: effective_profile.profile_id.clone(),
                        profile: effective_profile.clone(),
                        target: target.clone(),
                        server_info: handshake.clone(),
                        profile_ids,
                    },
                );
                state.reconnect_inputs.insert(
                    source_server_id.clone(),
                    Route {
                        profile: effective_profile.clone(),
                        target: target.clone(),
                    },
                );
                state.remember_profile(&source_server_id, &effective_profile.profile_id);
            }
            self.set_state(&effective_profile.profile_id, "online", fields);
            Ok(OperationCompletion {
                source_server_id,
                profile_id: effective_profile.profile_id,
            })
        }
        .await;
        match result {
            Ok(completion) => Ok(completion),
            Err(error) => {
                let code = error.code();
                if code == Some(SOURCE_SERVER_INSTALL_REQUIRED)
                    || code == Some(SOURCE_SERVER_UPGRADE_REQUIRED)
                    || code == Some(SOURCE_SERVER_IDENTITY_CHANGE_PENDING)
                {
                    return Err(error);
                }
                let failure = normalize_remote_connection_error(&error, None);
                let sanitized = sanitize_remote_connection_log(&failure.message, &secrets);
                let message = if sanitized.is_empty() {
                    "Remote connection failed".to_owned()
                } else {
                    sanitized
                };
                let mut fields = StateFields {
                    source_server_id: profile.source_server_id.clone(),
                    error: Some(message),
                    retryable: error.retryable,
                    ..Default::default()
                };
                if is_public_witcode_error_code(&failure.code) {
                    fields.error_code = Some(failure.code.clone());
                }
                if fields.retryable.is_none() {
                    fields.retryable = failure.retryable;
                }
                self.set_state(&profile.profile_id, "failed", fields);
                Err(error)
            }
        }
    }

    fn mark_source_uninstalled(&self, profile_id: &str) -> ServiceResult<()> {
        self.update_directory(|directory| {
            let Some(profile) = directory.profile(profile_id).cloned() else {
                return Ok(((), None));
            };
            let Some(source_server_id) = profile.source_server_id.clone() else {
                return Ok(((), None));
            };
            let Some(server_snapshot) = directory.server(&source_server_id).cloned() else {
                return Ok(((), None));
            };
            let needs_preferred = server_snapshot.preferred_profile_id.is_none();
            let preferred = if needs_preferred {
                directory
                    .profiles
                    .iter()
                    .find(|candidate| {
                        candidate.is_active()
                            && candidate.source_server_id.as_deref()
                                == Some(source_server_id.as_str())
                    })
                    .map(|candidate| candidate.profile_id.clone())
            } else {
                None
            };
            let Some(server) = directory.server_mut(&source_server_id) else {
                return Ok(((), None));
            };
            server.install_state = INSTALL_STATE_UNINSTALLED.to_owned();
            if needs_preferred {
                server.preferred_profile_id = preferred;
            }
            let servers = directory.servers.clone();
            Ok((
                (),
                Some(SettingsPatch {
                    source_servers: Some(servers),
                    ..Default::default()
                }),
            ))
        })?;
        Ok(())
    }

    fn record_handshake(
        &self,
        profile_id: &str,
        record: HandshakeRecord,
        confirm_identity_change: bool,
    ) -> ServiceResult<HandshakeOutcome> {
        let connected_at = record.connected_at.unwrap_or_else(|| self.now());
        let mut created_keys: Vec<String> = Vec::new();
        let update = self.settings.update_directory(|directory| {
            let Some(index) = directory
                .profiles
                .iter()
                .position(|profile| profile.profile_id == profile_id)
            else {
                return Err(ServiceError::new(format!(
                    "Unknown Connection Profile: {profile_id}"
                )));
            };
            let existing = directory.profiles[index].clone();
            let identity_changed = existing
                .source_server_id
                .as_deref()
                .is_some_and(|id| id != record.source_server_id);
            if identity_changed && !confirm_identity_change {
                return Ok((
                    HandshakeOutcome {
                        identity_changed: true,
                        effective_profile: existing,
                    },
                    None,
                ));
            }
            let os_user = record
                .os_user
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(ToOwned::to_owned);
            let hostname = record
                .hostname
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(ToOwned::to_owned);
            let declared_workspaces = project_declared_workspaces(&record);
            let mut next_profiles = directory.profiles.clone();
            let mut next_servers = directory.servers.clone();
            let effective_profile = if identity_changed {
                let old_source_id = existing
                    .source_server_id
                    .clone()
                    .unwrap_or_else(|| record.source_server_id.clone());
                let new_profile_id = uuid::Uuid::new_v4().to_string();
                let mut new_profile = existing.clone();
                new_profile.profile_id = new_profile_id.clone();
                new_profile.source_server_id = Some(record.source_server_id.clone());
                new_profile.lifecycle_state = PROFILE_LIFECYCLE_ACTIVE.to_owned();
                new_profile.retired_reason = None;
                new_profile.retired_at = None;
                new_profile.last_connected_at = Some(connected_at);
                new_profile.last_connect_error = None;
                new_profile.created_at = connected_at;
                if let (ProfileTarget::Ssh(old_ssh), ProfileTarget::Ssh(new_ssh)) =
                    (&existing.target, &mut new_profile.target)
                {
                    let old_password_key = old_ssh.password_credential_key.clone();
                    let old_passphrase_key = old_ssh.private_key_passphrase_credential_key.clone();
                    new_ssh.password_credential_key = None;
                    new_ssh.private_key_passphrase_credential_key = None;
                    if let Some(old_key) = old_password_key.as_deref() {
                        if let Some(value) = load_usable(&*self.credentials, old_key) {
                            let key = credential_key(&new_profile_id, "password");
                            self.credentials.save(&key, &value)?;
                            created_keys.push(key.clone());
                            new_ssh.password_credential_key = Some(key);
                        }
                    }
                    if let Some(old_key) = old_passphrase_key.as_deref() {
                        if let Some(value) = load_usable(&*self.credentials, old_key) {
                            let key = credential_key(&new_profile_id, "private-key-passphrase");
                            self.credentials.save(&key, &value)?;
                            created_keys.push(key.clone());
                            new_ssh.private_key_passphrase_credential_key = Some(key);
                        }
                    }
                }
                let mut retired = existing.clone();
                retired.lifecycle_state = PROFILE_LIFECYCLE_RETIRED.to_owned();
                retired.retired_reason = Some("source-reinstalled".to_owned());
                retired.retired_at = Some(connected_at);
                retired.last_connect_error = None;
                next_profiles[index] = retired;
                next_profiles.push(new_profile.clone());
                let old_candidates: Vec<String> = next_profiles
                    .iter()
                    .filter(|profile| {
                        profile.is_active()
                            && profile.source_server_id.as_deref() == Some(old_source_id.as_str())
                    })
                    .map(|profile| profile.profile_id.clone())
                    .collect();
                let old_server_display_name = next_servers
                    .iter()
                    .find(|server| server.source_server_id == old_source_id)
                    .map(|server| server.display_name.clone());
                if let Some(server) = next_servers
                    .iter_mut()
                    .find(|server| server.source_server_id == old_source_id)
                {
                    server.install_state = INSTALL_STATE_UNINSTALLED.to_owned();
                    let previous_preferred = server.preferred_profile_id.clone();
                    server.preferred_profile_id = previous_preferred
                        .filter(|preferred| old_candidates.contains(preferred))
                        .or_else(|| old_candidates.first().cloned());
                }
                let new_server_existing_name = next_servers
                    .iter()
                    .find(|server| server.source_server_id == record.source_server_id)
                    .map(|server| server.display_name.clone())
                    .filter(|name| !name.trim().is_empty());
                let display_name = new_server_existing_name
                    .or_else(|| old_server_display_name.filter(|name| !name.trim().is_empty()))
                    .unwrap_or_else(|| {
                        default_server_display_name(
                            &existing,
                            &os_user,
                            &hostname,
                            &record.source_server_id,
                        )
                    });
                upsert_server(
                    &mut next_servers,
                    &record.source_server_id,
                    display_name,
                    os_user.clone(),
                    hostname.clone(),
                    record.version.clone(),
                    connected_at,
                    Some(new_profile_id.clone()),
                    INSTALL_STATE_INSTALLED.to_owned(),
                    declared_workspaces,
                );
                new_profile
            } else {
                let mut updated = existing.clone();
                updated.source_server_id = Some(record.source_server_id.clone());
                updated.last_connected_at = Some(connected_at);
                updated.last_connect_error = None;
                updated.lifecycle_state = PROFILE_LIFECYCLE_ACTIVE.to_owned();
                updated.retired_reason = None;
                updated.retired_at = None;
                next_profiles[index] = updated.clone();
                let existing_server = next_servers
                    .iter()
                    .find(|server| server.source_server_id == record.source_server_id)
                    .cloned();
                let display_name = existing_server
                    .as_ref()
                    .map(|server| server.display_name.clone())
                    .filter(|name| !name.trim().is_empty())
                    .unwrap_or_else(|| {
                        default_server_display_name(
                            &updated,
                            &os_user,
                            &hostname,
                            &record.source_server_id,
                        )
                    });
                let preferred = existing_server
                    .as_ref()
                    .and_then(|server| server.preferred_profile_id.clone())
                    .filter(|preferred| !preferred.trim().is_empty())
                    .or_else(|| Some(profile_id.to_owned()));
                upsert_server(
                    &mut next_servers,
                    &record.source_server_id,
                    display_name,
                    os_user.clone(),
                    hostname.clone(),
                    record.version.clone(),
                    connected_at,
                    preferred,
                    INSTALL_STATE_INSTALLED.to_owned(),
                    declared_workspaces,
                );
                updated
            };
            let history: Vec<WorkspaceHistoryEntry> = directory
                .workspace_history
                .iter()
                .map(|entry| {
                    let mut next = entry.clone();
                    if next.profile_id == profile_id {
                        next.source_server_id = Some(record.source_server_id.clone());
                        next.workspace_identity =
                            Some(crate::identity::build_remote_workspace_identity(
                                &next.workspace_path,
                                &effective_profile.target,
                            ));
                    }
                    next
                })
                .collect();
            directory.profiles = next_profiles;
            directory.servers = next_servers;
            directory.workspace_history = history;
            Ok((
                HandshakeOutcome {
                    identity_changed: false,
                    effective_profile,
                },
                Some(SettingsPatch {
                    connection_profiles: Some(directory.profiles.clone()),
                    source_servers: Some(directory.servers.clone()),
                    workspace_history: Some(directory.workspace_history.clone()),
                    conversation_workspaces: None,
                }),
            ))
        });
        match update {
            Ok(outcome) => {
                if !(outcome.identity_changed && !confirm_identity_change) {
                    self.publish_directory_change();
                }
                Ok(outcome)
            }
            Err(error) => {
                for key in created_keys {
                    let _ = self.credentials.delete(&key);
                }
                Err(error)
            }
        }
    }

    pub async fn disconnect_source(
        &self,
        source_server_id: &str,
    ) -> ServiceResult<ManagementSnapshot> {
        self.disconnect_source_runtime(source_server_id, None);
        self.get_snapshot(None)
    }

    fn disconnect_source_runtime(&self, source_server_id: &str, removed_profile_id: Option<&str>) {
        let mut profile_ids: Vec<String> = {
            let mut state = self.lock_state();
            let online = state.online.remove(source_server_id);
            let reconnect = state.reconnect_inputs.remove(source_server_id);
            let mut ids: HashSet<String> = state
                .profile_ids_by_source
                .remove(source_server_id)
                .unwrap_or_default();
            if let Some(online) = &online {
                ids.insert(online.profile_id.clone());
                ids.extend(online.profile_ids.iter().cloned());
            }
            if let Some(route) = &reconnect {
                ids.insert(route.profile.profile_id.clone());
            }
            let aborted: Vec<String> = state
                .flights
                .iter()
                .filter(|flight| flight.source_server_id.as_deref() == Some(source_server_id))
                .map(|flight| flight.profile_id.clone())
                .collect();
            state.flights.retain(|flight| {
                if flight.source_server_id.as_deref() == Some(source_server_id) {
                    flight.abort.store(true, Ordering::SeqCst);
                    flight.transport_signal.store(true, Ordering::SeqCst);
                    false
                } else {
                    true
                }
            });
            ids.extend(aborted);
            ids.into_iter().collect()
        };
        profile_ids.sort();
        for profile_id in &profile_ids {
            if removed_profile_id == Some(profile_id.as_str()) {
                continue;
            }
            self.set_state(
                profile_id,
                "offline",
                StateFields {
                    source_server_id: Some(source_server_id.to_owned()),
                    ..Default::default()
                },
            );
        }
        if let Some(removed) = removed_profile_id {
            self.remove_state_for_profile(removed);
        }
    }

    fn remove_profile_runtime(&self, profile_id: &str) {
        self.logs.remove_profile(profile_id);
        let current_source = {
            let mut state = self.lock_state();
            state.flights.retain(|flight| {
                if flight.profile_id == profile_id {
                    flight.abort.store(true, Ordering::SeqCst);
                    flight.transport_signal.store(true, Ordering::SeqCst);
                    false
                } else {
                    true
                }
            });
            state
                .reconnect_inputs
                .iter()
                .find(|(_, route)| route.profile.profile_id == profile_id)
                .map(|(source_id, _)| source_id.clone())
                .or_else(|| {
                    state
                        .online
                        .values()
                        .find(|online| online.profile_id == profile_id)
                        .map(|online| online.source_server_id.clone())
                })
        };
        if let Some(source_server_id) = current_source {
            self.disconnect_source_runtime(&source_server_id, Some(profile_id));
            return;
        }
        let mut state = self.lock_state();
        for online in state.online.values_mut() {
            online.profile_ids.remove(profile_id);
        }
        state.profile_ids_by_source.retain(|_, ids| {
            ids.remove(profile_id);
            !ids.is_empty()
        });
        state.states.retain(|entry| entry.profile_id != profile_id);
        state.compatibility.remove(profile_id);
    }

    // ── Update / stop / restart ──────────────────────────────────────────────

    pub async fn update_source(
        &self,
        request: SourceServerUpdateRequest,
    ) -> ServiceResult<ManagementSnapshot> {
        let profile = self.read_profile(&request.profile_id)?;
        assert_update_target(&profile.target, request.expected_target.as_ref())?;
        let target = self.resolve_profile_target(&profile)?;
        assert_update_target(&target.target, request.expected_target.as_ref())?;
        self.update_server(
            profile,
            target,
            request.force.unwrap_or(false),
            request.allow_downgrade.unwrap_or(false),
        )
        .await?;
        self.get_snapshot(None)
    }

    async fn update_server(
        &self,
        profile: ConnectionProfile,
        target: ResolvedTarget,
        force: bool,
        allow_downgrade: bool,
    ) -> ServiceResult<()> {
        if let Some(source_server_id) = &profile.source_server_id {
            self.assert_lifecycle_operation_can_start(source_server_id, "update")?;
        }
        let has_same_profile_update = {
            let state = self.lock_state();
            state
                .flights
                .iter()
                .any(|flight| flight.kind == "update" && flight.profile_id == profile.profile_id)
        };
        if has_same_profile_update {
            return Err(lifecycle_in_progress_error(&format!(
                "Profile {}",
                profile.profile_id
            )));
        }
        let flight = self.register_flight(
            "update",
            &profile.profile_id,
            profile.source_server_id.clone(),
            true,
        );
        let logs = Arc::clone(&self.logs);
        let secrets = target.secret_values();
        let context = Some(TransportContext {
            signal: Some(Arc::clone(&flight.transport_signal)),
            on_log: None,
        });
        let result = logs
            .run("update", &profile, secrets, context, |ctx| {
                let profile = profile.clone();
                let target = target.clone();
                let flight = flight.clone();
                Box::pin(async move {
                    self.update_server_once(&profile, &target, force, allow_downgrade, &flight, ctx)
                        .await
                })
            })
            .await;
        self.remove_flight(flight.id);
        result.map(|_| ())
    }

    #[allow(clippy::too_many_arguments)]
    async fn update_server_once(
        &self,
        profile: &ConnectionProfile,
        target: &ResolvedTarget,
        force: bool,
        allow_downgrade: bool,
        flight: &LifecycleFlight,
        context: TransportContext,
    ) -> ServiceResult<OperationCompletion> {
        let profile_id = profile.profile_id.clone();
        let source_server_id = profile.source_server_id.clone();
        let previous_state = self.get_state_by_profile(&profile_id);
        self.set_state(
            &profile_id,
            "updating",
            StateFields {
                source_server_id: source_server_id.clone(),
                ..Default::default()
            },
        );
        let outcome: ServiceResult<OperationCompletion> = async {
            context.throw_if_aborted()?;
            if flight.local_canceled.load(Ordering::SeqCst) {
                return Err(update_canceled_error());
            }
            let probe = self.transport.probe(target, context.clone()).await?;
            context.throw_if_aborted()?;
            if flight.local_canceled.load(Ordering::SeqCst) {
                return Err(update_canceled_error());
            }
            let release = match self.release_resolver.clone() {
                Some(resolver) => {
                    resolver(
                        probe,
                        target.target.clone(),
                        ReleaseResolveOptions {
                            signal: context.signal.clone(),
                            on_log: context.on_log.clone(),
                            metadata_only: false,
                        },
                    )
                    .await?
                }
                None => None,
            };
            context.throw_if_aborted()?;
            if flight.local_canceled.load(Ordering::SeqCst) {
                return Err(update_canceled_error());
            }
            let release = release
                .ok_or_else(|| ServiceError::new("Source Server update release is unavailable"))?;
            self.disable_local_cancel(flight.id);
            self.set_state(
                &profile_id,
                "updating",
                StateFields {
                    source_server_id: source_server_id.clone(),
                    ..Default::default()
                },
            );
            self.transport
                .install_or_update(
                    target,
                    &release,
                    InstallOrUpdateOptions {
                        force,
                        allow_downgrade,
                    },
                    context.clone(),
                )
                .await?;
            context.throw_if_aborted()?;
            if let Some(source_server_id) = &source_server_id {
                let online = {
                    let state = self.lock_state();
                    state
                        .online
                        .get(source_server_id)
                        .map(|online| (online.profile_id.clone(), online.profile_ids.clone()))
                };
                if let Some((owner_profile_id, profile_ids)) = online {
                    self.invalidate_online(
                        source_server_id,
                        &owner_profile_id,
                        &profile_ids,
                        "updating",
                    );
                }
            }
            context.throw_if_aborted()?;
            self.connect_once(profile.clone(), target.clone(), false, context.clone())
                .await
        }
        .await;
        match outcome {
            Ok(completion) => Ok(completion),
            Err(error) => {
                if flight.abort.load(Ordering::SeqCst) {
                    return Err(disconnect_canceled_error());
                }
                if flight.local_canceled.load(Ordering::SeqCst) {
                    let canceled = update_canceled_error();
                    self.settle_failed_lifecycle(
                        "update",
                        profile,
                        source_server_id,
                        previous_state,
                        None,
                        &canceled,
                        true,
                    );
                    return Err(canceled);
                }
                let mut running_tasks = None;
                if error.code() == Some(SOURCE_SERVER_UPDATE_RUNNING_TASKS) {
                    running_tasks = self.read_running_tasks(target, &context).await;
                }
                if flight.abort.load(Ordering::SeqCst) {
                    return Err(disconnect_canceled_error());
                }
                let mut state_error = error.clone();
                let sanitized =
                    sanitize_remote_connection_log(&error.message, &target.secret_values());
                if !sanitized.is_empty() {
                    state_error.message = sanitized;
                }
                self.settle_failed_lifecycle(
                    "update",
                    profile,
                    source_server_id,
                    previous_state,
                    running_tasks,
                    &state_error,
                    false,
                );
                Err(error)
            }
        }
    }

    pub fn cancel_source_update(&self, profile_id: &str) -> ServiceResult<Json> {
        parse_uuid_arg(profile_id, "profileId")?;
        let state = self.lock_state();
        for flight in &state.flights {
            if flight.kind == "update"
                && flight.profile_id == profile_id
                && flight.local_cancel_active.load(Ordering::SeqCst)
                && !flight.local_canceled.load(Ordering::SeqCst)
            {
                flight.local_canceled.store(true, Ordering::SeqCst);
                flight.transport_signal.store(true, Ordering::SeqCst);
                return Ok(json!({ "canceled": true }));
            }
        }
        Ok(json!({ "canceled": false }))
    }

    async fn read_running_tasks(
        &self,
        target: &ResolvedTarget,
        context: &TransportContext,
    ) -> Option<Vec<Json>> {
        let result = self
            .transport
            .exec(
                target,
                vec!["running-tasks".to_owned(), "--json".to_owned()],
                context.clone(),
            )
            .await
            .ok()?;
        if result.exit_code != 0 {
            return None;
        }
        parse_running_tasks_result(&result.stdout)
    }

    #[allow(clippy::too_many_arguments)]
    fn settle_failed_lifecycle(
        &self,
        kind: &'static str,
        profile: &ConnectionProfile,
        source_server_id: Option<String>,
        previous_state: ConnectionStateSnapshot,
        running_tasks: Option<Vec<Json>>,
        error: &ServiceError,
        canceled: bool,
    ) {
        let mut fields = StateFields {
            source_server_id: source_server_id.clone(),
            ..Default::default()
        };
        CompatibilityFields::from_snapshot(&previous_state).apply_to(&mut fields);
        if let Some(tasks) = running_tasks {
            fields.running_tasks = Some(tasks);
        }
        if !canceled {
            let failure = normalize_remote_connection_error(error, None);
            fields.error = Some(failure.message);
            if is_public_witcode_error_code(&failure.code) {
                fields.error_code = Some(failure.code);
            }
            fields.retryable = Some(failure.retryable.unwrap_or(true));
        }
        let online_missing = match &source_server_id {
            Some(source_server_id) => {
                let state = self.lock_state();
                !state.online.contains_key(source_server_id)
            }
            None => true,
        };
        let state_name = if !online_missing {
            if previous_state.state == "absent" && !canceled {
                "failed"
            } else {
                previous_state.state.as_str()
            }
        } else {
            let has_reconnect = source_server_id.as_ref().is_some_and(|source_server_id| {
                let state = self.lock_state();
                state.reconnect_inputs.contains_key(source_server_id)
            });
            if has_reconnect {
                // Upstream schedules an automatic reconnect with a bounded
                // retry budget. This crate does not install background timers,
                // so the failed attempt stays terminal and non-retryable until
                // the caller explicitly reconnects.
                fields.retryable = Some(false);
                "failed"
            } else if kind == "restart" {
                "failed"
            } else {
                "offline"
            }
        };
        self.set_state(&profile.profile_id, state_name, fields);
    }

    fn assert_lifecycle_operation_can_start(
        &self,
        source_server_id: &str,
        kind: &'static str,
    ) -> ServiceResult<()> {
        let state = self.lock_state();
        if let Some(existing) = state.flights.iter().find(|flight| {
            flight.source_server_id.as_deref() == Some(source_server_id)
                && (kind != "update" || flight.kind != "update")
        }) {
            return Err(lifecycle_in_progress_error(&format!(
                "Source Server {}",
                existing
                    .source_server_id
                    .as_deref()
                    .unwrap_or(source_server_id)
            )));
        }
        Ok(())
    }

    fn resolve_source_lifecycle_route(&self, source_server_id: &str) -> ServiceResult<Route> {
        let directory = self.settings.read_directory()?;
        let Some(server) = directory.server(source_server_id) else {
            return Err(ServiceError::new(format!(
                "Unknown Source Server: {source_server_id}"
            )));
        };
        let mut candidates: Vec<&ConnectionProfile> = directory
            .profiles
            .iter()
            .filter(|profile| {
                profile.is_active() && profile.source_server_id.as_deref() == Some(source_server_id)
            })
            .collect();
        candidates.sort_by(|left, right| {
            let left_preferred =
                server.preferred_profile_id.as_deref() == Some(left.profile_id.as_str());
            let right_preferred =
                server.preferred_profile_id.as_deref() == Some(right.profile_id.as_str());
            right_preferred
                .cmp(&left_preferred)
                .then_with(|| {
                    right
                        .last_connected_at
                        .unwrap_or(i64::MIN)
                        .cmp(&left.last_connected_at.unwrap_or(i64::MIN))
                })
                .then_with(|| left.profile_id.cmp(&right.profile_id))
        });
        for candidate in candidates {
            if let Ok(target) = self.resolve_lifecycle_route_target(candidate) {
                return Ok(Route {
                    profile: candidate.clone(),
                    target,
                });
            }
        }
        Err(ServiceError::new(format!(
            "Source Server requires interactive credentials: {source_server_id}"
        ))
        .with_code("credentials-required"))
    }

    fn resolve_lifecycle_route_target(
        &self,
        profile: &ConnectionProfile,
    ) -> ServiceResult<ResolvedTarget> {
        match &profile.target {
            ProfileTarget::Ssh(ssh) => {
                let has_password = ssh
                    .password_credential_key
                    .as_deref()
                    .and_then(|key| load_usable(&*self.credentials, key))
                    .is_some();
                let has_passphrase = ssh
                    .private_key_passphrase_credential_key
                    .as_deref()
                    .and_then(|key| load_usable(&*self.credentials, key))
                    .is_some();
                let has_private_key = ssh
                    .private_key_path
                    .as_deref()
                    .is_some_and(|path| !path.trim().is_empty());
                let has_alias = ssh
                    .ssh_config_alias
                    .as_deref()
                    .is_some_and(|alias| !alias.trim().is_empty());
                let has_password_key = ssh.password_credential_key.is_some();
                let has_passphrase_key = ssh.private_key_passphrase_credential_key.is_some();
                let can_use_silently = has_private_key
                    || has_alias
                    || (has_password_key && has_password)
                    || (has_passphrase_key && has_passphrase)
                    || (!has_password_key && !has_passphrase_key);
                if !can_use_silently {
                    return Err(ServiceError::new("Interactive credentials required")
                        .with_code("credentials-required"));
                }
                self.resolve_profile_target(profile)
            }
            ProfileTarget::Wsl(wsl) => {
                let missing_distro = wsl
                    .distro
                    .as_deref()
                    .map(str::trim)
                    .is_none_or(str::is_empty);
                let missing_user = wsl.user.as_deref().map(str::trim).is_none_or(str::is_empty);
                if missing_distro || missing_user {
                    return Err(ServiceError::new("Interactive credentials required")
                        .with_code("credentials-required"));
                }
                self.resolve_profile_target(profile)
            }
            ProfileTarget::Docker(_) => self.resolve_profile_target(profile),
        }
    }

    fn resolve_source_operation_route(&self, source_server_id: &str) -> ServiceResult<Route> {
        {
            let state = self.lock_state();
            if let Some(route) = state.reconnect_inputs.get(source_server_id) {
                return Ok(route.clone());
            }
        }
        self.resolve_source_lifecycle_route(source_server_id)
    }

    fn invalidate_online(
        &self,
        source_server_id: &str,
        owner_profile_id: &str,
        profile_ids: &HashSet<String>,
        next_state: &str,
    ) {
        {
            let mut state = self.lock_state();
            state.online.remove(source_server_id);
        }
        let mut ids: Vec<String> = profile_ids.iter().cloned().collect();
        if !ids.iter().any(|id| id == owner_profile_id) {
            ids.push(owner_profile_id.to_owned());
        }
        ids.sort();
        for profile_id in ids {
            self.set_state(
                &profile_id,
                next_state,
                StateFields {
                    source_server_id: Some(source_server_id.to_owned()),
                    ..Default::default()
                },
            );
        }
    }

    pub async fn stop_source(&self, source_server_id: &str) -> ServiceResult<ManagementSnapshot> {
        let source_server_id = parse_uuid_arg(source_server_id, "sourceServerId")?;
        self.assert_lifecycle_operation_can_start(&source_server_id, "stop")?;
        let route = self.resolve_source_operation_route(&source_server_id)?;
        self.assert_lifecycle_operation_can_start(&source_server_id, "stop")?;
        self.disconnect_source_runtime(&source_server_id, None);
        let profile_id = route.profile.profile_id.clone();
        let flight =
            self.register_flight("stop", &profile_id, Some(source_server_id.clone()), false);
        self.set_state(
            &profile_id,
            "offline",
            StateFields {
                source_server_id: Some(source_server_id.clone()),
                ..Default::default()
            },
        );
        let logs = Arc::clone(&self.logs);
        let secrets = route.target.secret_values();
        let context = Some(TransportContext {
            signal: Some(Arc::clone(&flight.transport_signal)),
            on_log: None,
        });
        let result = logs
            .run("stop", &route.profile, secrets, context, |ctx| {
                let route = route.clone();
                let source_server_id = source_server_id.clone();
                Box::pin(async move {
                    let response = self
                        .transport
                        .exec(
                            &route.target,
                            vec!["stop".to_owned(), "--wait".to_owned(), "--json".to_owned()],
                            ctx.clone(),
                        )
                        .await?;
                    let status =
                        read_server_command_result(&response, "Remote service failed to stop")?;
                    let state = status.get("state").and_then(Json::as_str);
                    if state != Some("stopped") && state != Some("uninstalled") {
                        return Err(ServiceError::new(
                            "Remote service did not confirm that it stopped",
                        ));
                    }
                    ctx.throw_if_aborted()?;
                    Ok(OperationCompletion {
                        source_server_id,
                        profile_id: route.profile.profile_id.clone(),
                    })
                })
            })
            .await;
        self.remove_flight(flight.id);
        if let Err(error) = result {
            if flight.abort.load(Ordering::SeqCst) {
                return Err(disconnect_canceled_error());
            }
            let failure = normalize_remote_connection_error(&error, None);
            let mut fields = StateFields {
                source_server_id: Some(source_server_id.clone()),
                error: Some(failure.message),
                ..Default::default()
            };
            if is_public_witcode_error_code(&failure.code) {
                fields.error_code = Some(failure.code);
            }
            fields.retryable = Some(failure.retryable.unwrap_or(true));
            self.set_state(&profile_id, "offline", fields);
            return Err(error);
        }
        self.get_snapshot(None)
    }

    pub async fn restart_source(
        &self,
        source_server_id: &str,
    ) -> ServiceResult<ManagementSnapshot> {
        let source_server_id = parse_uuid_arg(source_server_id, "sourceServerId")?;
        self.assert_lifecycle_operation_can_start(&source_server_id, "restart")?;
        let route = self.resolve_source_operation_route(&source_server_id)?;
        self.assert_lifecycle_operation_can_start(&source_server_id, "restart")?;
        let flight = self.register_flight(
            "restart",
            &route.profile.profile_id,
            Some(source_server_id.clone()),
            false,
        );
        let logs = Arc::clone(&self.logs);
        let secrets = route.target.secret_values();
        let context = Some(TransportContext {
            signal: Some(Arc::clone(&flight.transport_signal)),
            on_log: None,
        });
        let result = logs
            .run("restart", &route.profile, secrets, context, |ctx| {
                let route = route.clone();
                let source_server_id = source_server_id.clone();
                let flight = flight.clone();
                Box::pin(async move {
                    self.restart_source_once(&route, &source_server_id, &flight, ctx)
                        .await
                })
            })
            .await;
        self.remove_flight(flight.id);
        result?;
        self.get_snapshot(None)
    }

    async fn restart_source_once(
        &self,
        route: &Route,
        source_server_id: &str,
        flight: &LifecycleFlight,
        context: TransportContext,
    ) -> ServiceResult<OperationCompletion> {
        let profile_id = route.profile.profile_id.clone();
        let previous_state = self.get_state_by_profile(&profile_id);
        self.set_state(
            &profile_id,
            "bootstrapping",
            StateFields {
                source_server_id: Some(source_server_id.to_owned()),
                ..Default::default()
            },
        );
        let outcome: ServiceResult<OperationCompletion> = async {
            let response = self
                .transport
                .exec(
                    &route.target,
                    vec!["restart".to_owned(), "--json".to_owned()],
                    context.clone(),
                )
                .await?;
            let status = read_server_command_result(&response, "Remote service failed to restart")?;
            if status.get("state").and_then(Json::as_str) != Some("ready") {
                return Err(ServiceError::new(
                    "Remote service did not confirm that it restarted",
                ));
            }
            context.throw_if_aborted()?;
            let online = {
                let state = self.lock_state();
                state
                    .online
                    .get(source_server_id)
                    .map(|online| (online.profile_id.clone(), online.profile_ids.clone()))
            };
            if let Some((owner_profile_id, profile_ids)) = online {
                self.invalidate_online(
                    source_server_id,
                    &owner_profile_id,
                    &profile_ids,
                    "bootstrapping",
                );
            }
            context.throw_if_aborted()?;
            self.connect_once(
                route.profile.clone(),
                route.target.clone(),
                false,
                context.clone(),
            )
            .await
        }
        .await;
        match outcome {
            Ok(completion) => Ok(completion),
            Err(error) => {
                if flight.abort.load(Ordering::SeqCst) {
                    return Err(disconnect_canceled_error());
                }
                let mut state_error = error.clone();
                let sanitized =
                    sanitize_remote_connection_log(&error.message, &route.target.secret_values());
                if !sanitized.is_empty() {
                    state_error.message = sanitized;
                }
                self.settle_failed_lifecycle(
                    "restart",
                    &route.profile,
                    Some(source_server_id.to_owned()),
                    previous_state,
                    None,
                    &state_error,
                    false,
                );
                Err(error)
            }
        }
    }

    #[allow(clippy::unused_async)]
    pub async fn get_source_running_tasks(&self, source_server_id: &str) -> ServiceResult<Json> {
        let source_server_id = parse_uuid_arg(source_server_id, "sourceServerId")?;
        let route = self.resolve_source_operation_route(&source_server_id)?;
        let result = self
            .transport
            .exec(
                &route.target,
                vec!["running-tasks".to_owned(), "--json".to_owned()],
                TransportContext::new(),
            )
            .await;
        let tasks = result.ok().and_then(|result| {
            if result.exit_code == 0 {
                parse_running_tasks_result(&result.stdout)
            } else {
                None
            }
        });
        match tasks {
            Some(tasks) => Ok(json!({ "available": true, "tasks": tasks })),
            None => Ok(json!({ "available": false })),
        }
    }

    // ── Migration forwarding ─────────────────────────────────────────────────

    fn require_online_source(
        &self,
        source_server_id: &str,
    ) -> ServiceResult<Arc<SourceServerWorkspaceService>> {
        let online = {
            let state = self.lock_state();
            state.online.contains_key(source_server_id)
        };
        if !online {
            return Err(ServiceError::new(format!(
                "Source Server must be connected: {source_server_id}"
            )));
        }
        let Some(workspace_service) = &self.workspace_service else {
            return Err(ServiceError::new(format!(
                "Source Server workspace service is unavailable: {source_server_id}"
            )));
        };
        Ok(Arc::clone(workspace_service))
    }

    pub fn get_migration_report(&self, source_server_id: &str) -> ServiceResult<MigrationReport> {
        let workspace_service = self.require_online_source(source_server_id)?;
        workspace_service.list_migration_reports()
    }

    pub fn export_migration_report(&self, source_server_id: &str) -> ServiceResult<String> {
        let workspace_service = self.require_online_source(source_server_id)?;
        let report = workspace_service.list_migration_reports()?;
        let mut text = serde_json::to_string_pretty(&report.to_json()).map_err(|error| {
            ServiceError::new(format!("Failed to export migration report: {error}"))
        })?;
        text.push('\n');
        Ok(text)
    }

    pub async fn abandon_workspace_migration(
        &self,
        source_server_id: &str,
        workspace_path: &str,
        migration_id: &str,
    ) -> ServiceResult<MigrationReport> {
        let action = migration_path_action(workspace_path, migration_id)?;
        let result = (|| {
            let workspace_service = self.require_online_source(source_server_id)?;
            workspace_service.abandon_failed_workspace(&action)
        })();
        self.publish_directory_change();
        result
    }

    pub async fn retry_workspace_migration(
        &self,
        source_server_id: &str,
        workspace_path: &str,
        migration_id: &str,
    ) -> ServiceResult<MigrationReport> {
        let action = migration_path_action(workspace_path, migration_id)?;
        let result = (|| {
            let workspace_service = self.require_online_source(source_server_id)?;
            workspace_service.retry_workspace_migration(&action)
        })();
        self.publish_directory_change();
        result
    }
}

// ── Free helpers ─────────────────────────────────────────────────────────────

fn credential_key(profile_id: &str, suffix: &str) -> String {
    format!("connection-profile:{profile_id}:{suffix}")
}

fn profile_credential_keys(profile: &ConnectionProfile) -> Vec<String> {
    match &profile.target {
        ProfileTarget::Ssh(ssh) => {
            let mut keys = Vec::new();
            if let Some(key) = ssh.password_credential_key.as_deref() {
                if !key.is_empty() {
                    keys.push(key.to_owned());
                }
            }
            if let Some(key) = ssh.private_key_passphrase_credential_key.as_deref() {
                if !key.is_empty() && !keys.iter().any(|existing| existing == key) {
                    keys.push(key.to_owned());
                }
            }
            keys
        }
        _ => Vec::new(),
    }
}

fn normalize_profile_target_for_update(target: &ProfileTarget) -> ServiceResult<ProfileTarget> {
    match target {
        ProfileTarget::Ssh(ssh) => {
            let host = ssh.host.trim().to_lowercase();
            let username = ssh.username.trim().to_owned();
            let port = ssh.port.unwrap_or(22);
            if host.is_empty() || username.is_empty() || !(1..=65_535).contains(&port) {
                return Err(ServiceError::new("SSH connection details are invalid"));
            }
            Ok(ProfileTarget::Ssh(crate::model::SshTarget {
                host,
                port: Some(port),
                username,
                ssh_config_alias: ssh
                    .ssh_config_alias
                    .as_deref()
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                    .map(ToOwned::to_owned),
                private_key_path: ssh
                    .private_key_path
                    .as_deref()
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                    .map(ToOwned::to_owned),
                asset_install_mode: ssh.asset_install_mode.clone(),
                resource_packages: None,
                password_credential_key: None,
                private_key_passphrase_credential_key: None,
            }))
        }
        ProfileTarget::Wsl(wsl) => {
            let distro = wsl
                .distro
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(ToOwned::to_owned);
            let user = wsl
                .user
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(ToOwned::to_owned);
            if let Some(user) = &user {
                if !is_valid_wsl_user(user) {
                    return Err(ServiceError::new("WSL user is invalid"));
                }
            }
            Ok(ProfileTarget::Wsl(crate::model::WslTarget { distro, user }))
        }
        ProfileTarget::Docker(docker) => {
            let container = docker.container.trim().to_owned();
            if container.is_empty() {
                return Err(ServiceError::new("Docker container is required"));
            }
            Ok(ProfileTarget::Docker(crate::model::DockerTarget {
                container,
            }))
        }
    }
}

fn compatibility_state_fields(
    evaluation: &crate::compat::SourceServerCompatibilityResult,
) -> StateFields {
    let (update_availability, available_version, upgrade_target) =
        if let Some(target) = &evaluation.upgrade_target {
            (
                "required",
                evaluation.newer_version.clone(),
                Some(target.clone()),
            )
        } else if evaluation.update_available {
            (
                "available",
                evaluation.newer_version.clone(),
                Some(
                    if evaluation.newer_endpoint == "controller" {
                        "server"
                    } else {
                        "controller"
                    }
                    .to_owned(),
                ),
            )
        } else {
            ("none", evaluation.newer_version.clone(), None)
        };
    StateFields {
        update_availability: Some(update_availability.to_owned()),
        current_version: Some(evaluation.older_version.clone()),
        available_version: Some(available_version),
        minimum_version: Some(evaluation.required_minimum_version.clone()),
        upgrade_target,
        downgraded_from: None,
        ..Default::default()
    }
}

fn project_declared_workspaces(record: &HandshakeRecord) -> Vec<DeclaredWorkspace> {
    let mut seen = HashSet::new();
    let mut declared = Vec::new();
    for workspace in &record.workspaces {
        let path = workspace.path.trim();
        if path.is_empty() {
            continue;
        }
        let identity = build_server_remote_workspace_identity(&record.source_server_id, path)
            .or_else(|_| {
                workspace
                    .workspace_identity
                    .clone()
                    .filter(|value| !value.trim().is_empty())
                    .ok_or_else(|| "invalid workspace identity".to_owned())
            })
            .unwrap_or_else(|_| path.to_owned());
        if !seen.insert(identity.clone()) {
            continue;
        }
        declared.push(DeclaredWorkspace {
            workspace_path: path.to_owned(),
            workspace_identity: identity,
            label: workspace
                .label
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(ToOwned::to_owned),
        });
        if declared.len() >= MAX_DECLARED_WORKSPACES {
            break;
        }
    }
    declared
}

fn default_server_display_name(
    profile: &ConnectionProfile,
    os_user: &Option<String>,
    hostname: &Option<String>,
    source_server_id: &str,
) -> String {
    if let ProfileTarget::Ssh(ssh) = &profile.target {
        if let Some(alias) = ssh
            .ssh_config_alias
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            return alias.to_owned();
        }
    }
    let mut parts = Vec::new();
    if let Some(value) = hostname
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        parts.push(value);
    }
    if let Some(value) = os_user
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        parts.push(value);
    }
    if parts.is_empty() {
        source_server_id.to_owned()
    } else {
        parts.join(" · ")
    }
}

#[allow(clippy::too_many_arguments)]
fn upsert_server(
    servers: &mut Vec<SourceServerRecord>,
    source_server_id: &str,
    display_name: String,
    os_user: Option<String>,
    hostname: Option<String>,
    version: String,
    connected_at: i64,
    preferred_profile_id: Option<String>,
    install_state: String,
    declared_workspaces: Vec<DeclaredWorkspace>,
) {
    if let Some(server) = servers
        .iter_mut()
        .find(|server| server.source_server_id == source_server_id)
    {
        server.display_name = display_name;
        server.os_user = os_user;
        server.hostname = hostname;
        server.last_seen_version = Some(version);
        server.last_online_at = Some(connected_at);
        server.preferred_profile_id = preferred_profile_id;
        server.install_state = install_state;
        server.declared_workspaces = declared_workspaces;
        return;
    }
    servers.push(SourceServerRecord {
        source_server_id: source_server_id.to_owned(),
        display_name,
        os_user,
        hostname,
        last_seen_version: Some(version),
        last_online_at: Some(connected_at),
        preferred_profile_id,
        install_state,
        declared_workspaces,
    });
}

fn parse_uuid_arg(value: &str, field: &str) -> ServiceResult<String> {
    let trimmed = value.trim();
    match uuid::Uuid::parse_str(trimmed) {
        Ok(parsed) => Ok(parsed.to_string()),
        Err(_) => Err(ServiceError::new(format!("{field} must be a valid UUID"))),
    }
}

fn migration_path_action(
    workspace_path: &str,
    migration_id: &str,
) -> ServiceResult<MigrationPathAction> {
    let workspace_path = workspace_path.trim();
    if workspace_path.is_empty() {
        return Err(ServiceError::new(
            "sourceServerMigrationPathAction.workspacePath must be a non-empty string",
        ));
    }
    let migration_id = migration_id.trim();
    if migration_id.is_empty() {
        return Err(ServiceError::new(
            "sourceServerMigrationPathAction.migrationId must be a non-empty string",
        ));
    }
    Ok(MigrationPathAction {
        workspace_path: workspace_path.to_owned(),
        migration_id: Some(migration_id.to_owned()),
    })
}

fn assert_update_target(
    target: &ProfileTarget,
    expected: Option<&crate::model::SourceServerUpdateTarget>,
) -> ServiceResult<()> {
    if let Some(expected) = expected {
        if !crate::model::is_same_source_server_update_target(target, expected) {
            return Err(
                ServiceError::new("Connection target changed; retry the connection")
                    .with_code("remote-target-changed"),
            );
        }
    }
    Ok(())
}

fn upgrade_required_error(
    upgrade_target: &str,
    current_version: &str,
    minimum_version: &str,
) -> ServiceError {
    let message = format!(
        "Source Server version {current_version} is older than the minimum compatible version {minimum_version}; update the {upgrade_target}"
    );
    ServiceError::new(message)
        .with_code(SOURCE_SERVER_UPGRADE_REQUIRED)
        .with_retryable(false)
}

fn install_required_error() -> ServiceError {
    ServiceError::new(
        "Source Server is not installed on the remote device; install it before connecting",
    )
    .with_code(SOURCE_SERVER_INSTALL_REQUIRED)
    .with_retryable(false)
}

fn update_in_progress_error() -> ServiceError {
    ServiceError::new("Source Server update is in progress; connect after the update finishes")
        .with_code(SOURCE_SERVER_UPDATE_IN_PROGRESS)
        .with_retryable(true)
}

fn update_canceled_error() -> ServiceError {
    ServiceError::new("Source Server update canceled")
        .with_code(REMOTE_CONNECTION_CANCELED)
        .with_retryable(true)
}

fn disconnect_canceled_error() -> ServiceError {
    ServiceError::new("Remote connection canceled")
        .with_code(REMOTE_CONNECTION_CANCELED)
        .with_retryable(true)
}

fn lifecycle_in_progress_error(subject: &str) -> ServiceError {
    ServiceError::new(format!(
        "Source Server lifecycle operation is already in progress for {subject}"
    ))
    .with_code("source-server-lifecycle-in-progress")
    .with_retryable(true)
}

fn removal_error(code: &str, message: impl Into<String>) -> ServiceError {
    ServiceError::named("SourceServerRemovalError", message)
        .with_code(code)
        .with_retryable(true)
}

fn handshake_server_identity_message(profile_id: &str, source_server_id: &str) -> String {
    format!(
        "Connection Profile {profile_id} is bound to a different Source Server; confirm the identity change to {source_server_id}"
    )
}
