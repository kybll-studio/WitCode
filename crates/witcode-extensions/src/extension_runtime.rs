//! Shared runtime for the `extensions`, `extension-views` and `extension-grants` services:
//! static table resolution, contribution stream, grants/audit persistence and request relays.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Weak};

use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value as Json};
use tokio::sync::oneshot;
use tracing::warn;
use uuid::Uuid;
use witcode_rpc::{Error, EventListener, Subscription};
use witcode_storage::paths::WitcodePaths;

use crate::events::{guard_into_subscription, EventBus};
use crate::extension_host::{
    ExtensionHostBackend, ExtensionHostError, ExtensionHostState, ExtensionHostStatus,
    ExtensionSandboxRegistrar, MentionToolBackend, UnavailableExtensionHostBackend,
};
use crate::extension_manifest::{
    find_static_view, grants_cover_all, normalize_grants, resolve_plugin_manifest, session_grants,
    static_table_json, ExtensionDeclaration, PluginSourceInfo, StaticPlugin, StaticSlotItem,
    StaticView,
};
use crate::plugin_store::{PluginMetadata, PluginStore};
use crate::util::{
    local_date_from_ms, now_ms, read_json_file_backup_corrupt, write_private_json_atomic,
};
use crate::wire::{ext_error, json_to_value};

/// Structured extension error used internally before conversion to an RPC error.
#[derive(Debug, Clone)]
pub struct ExtFailure {
    pub code: String,
    pub message: String,
}

impl ExtFailure {
    pub fn new(code: &str, message: impl Into<String>) -> Self {
        Self {
            code: code.to_owned(),
            message: message.into(),
        }
    }

    pub fn into_rpc(self) -> Error {
        ext_error(&self.code, self.message)
    }
}

impl From<ExtensionHostError> for ExtFailure {
    fn from(error: ExtensionHostError) -> Self {
        Self {
            code: error.code.unwrap_or_else(|| "internal".to_owned()),
            message: error.message,
        }
    }
}

/// Options shared by the three extension-family services.
#[derive(Clone)]
pub struct ExtensionOptions {
    pub paths: WitcodePaths,
    pub backend: Option<Arc<dyn ExtensionHostBackend>>,
    pub sandbox: Option<Arc<dyn ExtensionSandboxRegistrar>>,
    pub mention_tools: Option<Arc<dyn MentionToolBackend>>,
    pub inventory_workspace_path: Option<PathBuf>,
    pub plugin_store: Option<Arc<PluginStore>>,
}

impl ExtensionOptions {
    pub fn new(paths: WitcodePaths) -> Self {
        Self {
            paths,
            backend: None,
            sandbox: None,
            mention_tools: None,
            inventory_workspace_path: None,
            plugin_store: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct GrantRecord {
    grants: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    consented_version: Option<String>,
    #[serde(default)]
    consented_at: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    consent_revision: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    notifications_off: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ActivationRecord {
    state: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    version: Option<String>,
    #[serde(default)]
    at: i64,
}

#[derive(Debug, Clone)]
pub struct ViewInstance {
    pub gen: u32,
    pub plugin_id: String,
    pub view_id: String,
}

struct StaticSnapshot {
    table: Json,
    declarations: Json,
}

struct RuntimeState {
    static_rev: u64,
    resolved: Vec<(StaticPlugin, Option<ExtensionDeclaration>)>,
    table_plugins: Vec<StaticPlugin>,
    declarations: Json,
    records: BTreeMap<String, GrantRecord>,
    activations: BTreeMap<String, ActivationRecord>,
    static_plugins: BTreeMap<String, StaticPlugin>,
    grants_rev: u64,
    grants_snapshot_key: String,
    grants_snapshot: Json,
    effective_grants: BTreeMap<String, Vec<String>>,
    contribution_snapshot: Option<Json>,
    backend_running: bool,
    /// `PluginStore::revision()` the static table was built from. Queries rebuild the table when
    /// the store changed (install / enable / disable / trust / options).
    plugin_revision: u64,
    /// `true` once a static table build has succeeded. The first build establishes the baseline
    /// plugin set (startup must not treat existing plugins as fresh installs); later rebuilds
    /// detect plugin ids that appeared after the previous snapshot and hold them for activation
    /// confirmation (§17.7) when another plugin already holds session grants.
    static_initialized: bool,
}

struct Buses {
    contributions: EventBus,
    host_status: EventBus,
    logs: EventBus,
    grants: EventBus,
    grant_requests: EventBus,
    view_open_requests: EventBus,
    draft_requests: EventBus,
    notification_requests: EventBus,
    /// Latest Renderer `workbench` report updates (`reportWorkspace` → capability
    /// `workbench.visibleSessions` / `workbench.onDidChange`).
    workbench: EventBus,
    /// Latest Renderer `env` report updates (`reportEnv` → capability `env.get` /
    /// `env.onDidChange`).
    env: EventBus,
}

struct PendingGrant {
    plugin_id: String,
    request_id: String,
    waiters: Vec<oneshot::Sender<Result<Vec<String>, ExtFailure>>>,
}

struct PendingOpen {
    request_id: String,
    waiters: Vec<oneshot::Sender<Result<(), ExtFailure>>>,
}

struct PendingDraft {
    request_id: String,
    waiters: Vec<oneshot::Sender<Result<(), ExtFailure>>>,
}

struct PendingNotification {
    request_id: String,
    waiters: Vec<oneshot::Sender<Result<Json, ExtFailure>>>,
}

pub(crate) struct RuntimeInner {
    paths: WitcodePaths,
    pub(crate) plugin_store: Arc<PluginStore>,
    inventory_workspace: String,
    pub(crate) backend: Arc<dyn ExtensionHostBackend>,
    pub(crate) sandbox: Option<Arc<dyn ExtensionSandboxRegistrar>>,
    pub(crate) mention_tools: Option<Arc<dyn MentionToolBackend>>,
    state: Mutex<RuntimeState>,
    /// Serializes declaration snapshot construction and the `set_declarations` push to the
    /// extension host so concurrent `grant` / `revoke` / static-table refreshes can never
    /// deliver an older snapshot after a newer one. Lock order is always
    /// `publish_lock` -> `state`; `state` is released before calling the backend.
    publish_lock: Mutex<()>,
    /// `true` when the most recent `set_declarations` push failed (the host may still hold an
    /// older snapshot). Cleared by the next successful push. Retry via
    /// [`ExtensionRuntime::retry_publish_declarations`] or any later publish entry.
    declarations_dirty: AtomicBool,
    buses: Buses,
    view_instances: Mutex<HashMap<String, ViewInstance>>,
    view_notification_buses: Mutex<HashMap<String, EventBus>>,
    pending_grants: Mutex<Vec<PendingGrant>>,
    pending_opens: Mutex<Vec<PendingOpen>>,
    pending_drafts: Mutex<Vec<PendingDraft>>,
    pending_notifications: Mutex<Vec<PendingNotification>>,
    notification_history: Mutex<HashMap<String, Vec<i64>>>,
    notification_locks: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    workbench: Mutex<Option<Json>>,
    env: Mutex<Option<Json>>,
    /// Serializes `set_workbench` with `subscribe_workbench` so a subscriber
    /// never observes a stale initial snapshot or a duplicate/out-of-order
    /// update. Lock order: `workbench_emit_lock` -> `workbench`.
    /// Listener callbacks run while this lock is held and must not synchronously
    /// call `set_workbench`/`subscribe_workbench` (reentrancy would deadlock).
    workbench_emit_lock: Mutex<()>,
    /// Same serialization for the `env` slot/bus. Lock order:
    /// `env_emit_lock` -> `env`.
    env_emit_lock: Mutex<()>,
    _backend_subscriptions: Mutex<Vec<crate::extension_host::HostSubscription>>,
}

/// Cloneable handle around the shared runtime.
#[derive(Clone)]
pub struct ExtensionRuntime {
    inner: Arc<RuntimeInner>,
}

fn parse_grant_record(value: &Json) -> Option<GrantRecord> {
    let object = value.as_object()?;
    let grants = object
        .get("grants")
        .and_then(Json::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Json::as_str)
                .filter(|grant| crate::extension_manifest::is_valid_grant(grant))
                .map(ToOwned::to_owned)
                .collect()
        })
        .unwrap_or_default();
    Some(GrantRecord {
        grants,
        consented_version: object
            .get("consentedVersion")
            .and_then(Json::as_str)
            .map(ToOwned::to_owned),
        consented_at: object
            .get("consentedAt")
            .and_then(Json::as_i64)
            .unwrap_or(0),
        consent_revision: object.get("consentRevision").and_then(Json::as_i64),
        notifications_off: match object.get("notificationsOff") {
            Some(Json::Bool(true)) => Some(true),
            _ => None,
        },
    })
}

fn load_grants_file(
    path: &Path,
) -> (
    BTreeMap<String, GrantRecord>,
    BTreeMap<String, ActivationRecord>,
) {
    let mut records = BTreeMap::new();
    let mut activations = BTreeMap::new();
    let Some(raw) = read_json_file_backup_corrupt(path) else {
        return (records, activations);
    };
    if let Some(plugins) = raw.get("plugins").and_then(Json::as_object) {
        for (plugin_id, value) in plugins {
            if let Some(record) = parse_grant_record(value) {
                records.insert(plugin_id.clone(), record);
            }
        }
    }
    if let Some(activation_map) = raw.get("activations").and_then(Json::as_object) {
        for (plugin_id, value) in activation_map {
            let Some(object) = value.as_object() else {
                continue;
            };
            let state = match object.get("state").and_then(Json::as_str) {
                Some("pending") => "pending",
                Some("declined") => "declined",
                _ => continue,
            };
            activations.insert(
                plugin_id.clone(),
                ActivationRecord {
                    state: state.to_owned(),
                    version: object
                        .get("version")
                        .and_then(Json::as_str)
                        .map(ToOwned::to_owned),
                    at: object.get("at").and_then(Json::as_i64).unwrap_or(0),
                },
            );
        }
    }
    (records, activations)
}

fn needs_session_reconsent(declared: &[String], revision: Option<i64>) -> bool {
    let writes_sessions = declared
        .iter()
        .any(|grant| crate::extension_manifest::grant_covers(grant, "sessions.write"));
    writes_sessions
        && revision.unwrap_or(1) < crate::extension_manifest::EXTENSION_SESSION_CONSENT_REVISION
}

fn declared_grants_for(state: &RuntimeState, plugin_id: &str) -> Vec<String> {
    state
        .static_plugins
        .get(plugin_id)
        .and_then(|plugin| plugin.extension.as_ref())
        .map(|extension| extension.declared_grants().to_vec())
        .unwrap_or_default()
}

fn plugin_granted(state: &RuntimeState, plugin_id: &str, declared: &[String]) -> bool {
    if declared.is_empty() {
        return false;
    }
    match state.records.get(plugin_id) {
        Some(record) => {
            grants_cover_all(&record.grants, declared)
                && !needs_session_reconsent(declared, record.consent_revision)
        }
        None => false,
    }
}

/// Clones a resolved declaration and fills in the effective `grantedGrants` snapshot for the
/// current grant records. Fail-closed: any plugin that is not fully granted gets an empty list.
fn declaration_with_effective_grants(
    state: &RuntimeState,
    declaration: &ExtensionDeclaration,
) -> ExtensionDeclaration {
    let mut decl = declaration.clone();
    let declared = declared_grants_for(state, &decl.plugin_id);
    decl.granted_grants = if plugin_granted(state, &decl.plugin_id, &declared) {
        declared
    } else {
        Vec::new()
    };
    decl
}

/// Builds `{ plugins: [...] }` for every declaration that is not held for activation
/// confirmation, with policy fields (`grants`/`grantedGrants`/`protocols`) attached.
fn build_declarations(state: &RuntimeState) -> Json {
    let declarations: Vec<ExtensionDeclaration> = state
        .resolved
        .iter()
        .filter(|(base, _)| {
            base.activation.is_none() && !state.activations.contains_key(&base.plugin_id)
        })
        .filter_map(|(_, declaration)| declaration.as_ref())
        .map(|declaration| declaration_with_effective_grants(state, declaration))
        .collect();
    json!({
        "plugins": declarations,
    })
}

fn compute_plugin_states(state: &RuntimeState) -> Vec<(String, Json, Vec<String>)> {
    let mut ids: BTreeSet<String> = state.static_plugins.keys().cloned().collect();
    ids.extend(state.records.keys().cloned());
    let mut out = Vec::new();
    for plugin_id in ids {
        let static_plugin = state.static_plugins.get(&plugin_id);
        let declared = declared_grants_for(state, &plugin_id);
        let record = state.records.get(&plugin_id);
        if declared.is_empty() {
            let Some(record) = record else {
                continue;
            };
            let name = static_plugin
                .map(|plugin| plugin.name.clone())
                .unwrap_or_else(|| plugin_id.clone());
            let mut entry = Map::new();
            entry.insert("pluginId".to_owned(), Json::String(plugin_id.clone()));
            entry.insert("name".to_owned(), Json::String(name));
            entry.insert("declared".to_owned(), Json::Array(Vec::new()));
            entry.insert("granted".to_owned(), Json::Array(Vec::new()));
            entry.insert(
                "recorded".to_owned(),
                Json::Array(
                    normalize_grants(&record.grants)
                        .into_iter()
                        .map(Json::String)
                        .collect(),
                ),
            );
            entry.insert("status".to_owned(), Json::String("inactive".to_owned()));
            if let Some(version) = &record.consented_version {
                entry.insert("consentedVersion".to_owned(), Json::String(version.clone()));
            }
            entry.insert("consentedAt".to_owned(), json!(record.consented_at));
            out.push((plugin_id, Json::Object(entry), Vec::new()));
            continue;
        }
        let granted_active = plugin_granted(state, &plugin_id, &declared);
        let name = static_plugin
            .map(|plugin| plugin.name.clone())
            .unwrap_or_else(|| plugin_id.clone());
        let mut entry = Map::new();
        entry.insert("pluginId".to_owned(), Json::String(plugin_id.clone()));
        entry.insert("name".to_owned(), Json::String(name));
        entry.insert(
            "declared".to_owned(),
            Json::Array(declared.iter().cloned().map(Json::String).collect()),
        );
        let granted: Vec<String> = if granted_active {
            declared.clone()
        } else {
            Vec::new()
        };
        entry.insert(
            "granted".to_owned(),
            Json::Array(granted.iter().cloned().map(Json::String).collect()),
        );
        entry.insert(
            "recorded".to_owned(),
            Json::Array(
                record
                    .map(|record| normalize_grants(&record.grants))
                    .unwrap_or_default()
                    .into_iter()
                    .map(Json::String)
                    .collect(),
            ),
        );
        entry.insert(
            "status".to_owned(),
            Json::String(
                if granted_active {
                    "granted"
                } else {
                    "needs-consent"
                }
                .to_owned(),
            ),
        );
        if let Some(record) = record {
            if let Some(version) = &record.consented_version {
                entry.insert("consentedVersion".to_owned(), Json::String(version.clone()));
            }
            entry.insert("consentedAt".to_owned(), json!(record.consented_at));
            if granted_active && declared.iter().any(|grant| grant == "notifications") {
                entry.insert(
                    "notificationsEnabled".to_owned(),
                    Json::Bool(record.notifications_off != Some(true)),
                );
            }
        }
        out.push((plugin_id, Json::Object(entry), granted));
    }
    out
}

fn publish_grants_if_changed(state: &mut RuntimeState) -> Option<Json> {
    let states = compute_plugin_states(state);
    let plugins: Vec<Json> = states.into_iter().map(|(_, entry, _)| entry).collect();
    let key = Json::Array(plugins.clone()).to_string();
    if key != state.grants_snapshot_key {
        state.grants_snapshot_key = key;
        state.grants_rev += 1;
        state.grants_snapshot = json!({
            "rev": state.grants_rev,
            "plugins": plugins,
        });
        Some(state.grants_snapshot.clone())
    } else {
        None
    }
}

fn effective_grants_map(state: &RuntimeState) -> BTreeMap<String, Vec<String>> {
    let mut out = BTreeMap::new();
    for plugin_id in state.static_plugins.keys() {
        let declared = declared_grants_for(state, plugin_id);
        if plugin_granted(state, plugin_id, &declared) {
            out.insert(plugin_id.clone(), declared);
        }
    }
    out
}

fn has_other_session_holders(state: &RuntimeState, exclude: &str) -> bool {
    let effective = effective_grants_map(state);
    effective
        .iter()
        .any(|(plugin_id, grants)| plugin_id != exclude && !session_grants(grants).is_empty())
}

fn valid_slot_value(value: &Json) -> bool {
    let Some(map) = value.as_object() else {
        return false;
    };
    if let Some(field) = map
        .keys()
        .find(|key| !["text", "tooltip", "visible", "badge"].contains(&key.as_str()))
    {
        let _ = field;
        return false;
    }
    if let Some(text) = map.get("text") {
        match text {
            Json::String(text) if text.chars().count() <= 40 => {}
            _ => return false,
        }
    }
    if let Some(tooltip) = map.get("tooltip") {
        match tooltip {
            Json::String(text) if text.chars().count() <= 200 => {}
            _ => return false,
        }
    }
    if let Some(visible) = map.get("visible") {
        if !visible.is_boolean() {
            return false;
        }
    }
    if let Some(badge) = map.get("badge") {
        match badge {
            Json::String(text) if text == "dot" => {}
            Json::Number(number) => match number.as_i64() {
                Some(value) if (1..=9999).contains(&value) => {}
                _ => return false,
            },
            _ => return false,
        }
    }
    true
}

fn validate_contribution_snapshot(message: &Json) -> bool {
    let Some(object) = message.as_object() else {
        return false;
    };
    if object.get("kind").and_then(Json::as_str) != Some("snapshot") {
        return false;
    }
    if object.get("gen").and_then(Json::as_u64).is_none()
        || object.get("rev").and_then(Json::as_u64).is_none()
    {
        return false;
    }
    let Some(extensions) = object.get("extensions").and_then(Json::as_array) else {
        return false;
    };
    for extension in extensions {
        let Some(extension) = extension.as_object() else {
            return false;
        };
        if extension
            .get("pluginId")
            .and_then(Json::as_str)
            .map(|id| id.is_empty())
            .unwrap_or(true)
        {
            return false;
        }
        match extension.get("state").and_then(Json::as_str) {
            Some("resolved" | "activating" | "active" | "failed") => {}
            _ => return false,
        }
    }
    let Some(values) = object.get("values").and_then(Json::as_object) else {
        return false;
    };
    for item_values in values.values() {
        let Some(item_map) = item_values.as_object() else {
            return false;
        };
        if item_map.values().any(|value| !valid_slot_value(value)) {
            return false;
        }
    }
    true
}

fn apply_contribution_message(current: Option<&Json>, message: &Json) -> Option<Json> {
    let object = message.as_object()?;
    match object.get("kind").and_then(Json::as_str)? {
        "snapshot" => {
            if !validate_contribution_snapshot(message) {
                return None;
            }
            let gen = object.get("gen")?.as_u64()?;
            let rev = object.get("rev")?.as_u64()?;
            if let Some(current) = current {
                let cur_gen = current.get("gen").and_then(Json::as_u64).unwrap_or(0);
                let cur_rev = current.get("rev").and_then(Json::as_u64).unwrap_or(0);
                if gen < cur_gen || (gen == cur_gen && rev <= cur_rev) {
                    return None;
                }
            }
            let mut map = Map::new();
            map.insert("kind".to_owned(), Json::String("snapshot".to_owned()));
            map.insert("gen".to_owned(), json!(gen));
            map.insert("rev".to_owned(), json!(rev));
            map.insert(
                "extensions".to_owned(),
                object
                    .get("extensions")
                    .cloned()
                    .unwrap_or(Json::Array(Vec::new())),
            );
            map.insert(
                "values".to_owned(),
                object
                    .get("values")
                    .cloned()
                    .unwrap_or_else(|| Json::Object(Map::new())),
            );
            Some(Json::Object(map))
        }
        "delta" => {
            let current = current?;
            let gen = object.get("gen")?.as_u64()?;
            let rev = object.get("rev")?.as_u64()?;
            let item_id = object.get("itemId")?.as_str()?;
            let scope_key = object.get("scopeKey")?.as_str()?;
            if item_id.is_empty() || scope_key.is_empty() {
                return None;
            }
            let cur_gen = current.get("gen").and_then(Json::as_u64).unwrap_or(0);
            let cur_rev = current.get("rev").and_then(Json::as_u64).unwrap_or(0);
            if gen != cur_gen || rev <= cur_rev {
                return None;
            }
            let value = object.get("value")?;
            if !value.is_null() && !valid_slot_value(value) {
                return None;
            }
            let mut values = current
                .get("values")
                .and_then(Json::as_object)
                .cloned()
                .unwrap_or_default();
            if value.is_null() {
                let mut remove_item = false;
                if let Some(Json::Object(item_map)) = values.get_mut(item_id) {
                    item_map.remove(scope_key);
                    remove_item = item_map.is_empty();
                }
                if remove_item {
                    values.remove(item_id);
                }
            } else {
                let entry = values
                    .entry(item_id.to_owned())
                    .or_insert_with(|| Json::Object(Map::new()));
                if !entry.is_object() {
                    *entry = Json::Object(Map::new());
                }
                if let Json::Object(item_map) = entry {
                    item_map.insert(scope_key.to_owned(), value.clone());
                }
            }
            let mut map = Map::new();
            map.insert("kind".to_owned(), Json::String("snapshot".to_owned()));
            map.insert("gen".to_owned(), json!(gen));
            map.insert("rev".to_owned(), json!(rev));
            map.insert(
                "extensions".to_owned(),
                current
                    .get("extensions")
                    .cloned()
                    .unwrap_or(Json::Array(Vec::new())),
            );
            map.insert("values".to_owned(), Json::Object(values));
            Some(Json::Object(map))
        }
        _ => None,
    }
}

fn highest_grant(grants: &[String]) -> Option<String> {
    if grants.iter().any(|grant| grant == "sessions.fullAccess") {
        return Some("sessions.fullAccess".to_owned());
    }
    if grants.iter().any(|grant| grant == "sessions.write") {
        return Some("sessions.write".to_owned());
    }
    if grants.iter().any(|grant| grant == "sessions.read") {
        return Some("sessions.read".to_owned());
    }
    if grants.iter().any(|grant| grant == "notifications") {
        return Some("notifications".to_owned());
    }
    None
}

const NOTIFICATION_REASONS: [&str; 5] = [
    "muted",
    "rate-limited",
    "disabled",
    "focused",
    "unsupported",
];

fn validate_notification_result(result: &Json) -> Option<Json> {
    let object = result.as_object()?;
    if let Some(field) = object
        .keys()
        .find(|key| !["shown", "reason"].contains(&key.as_str()))
    {
        let _ = field;
        return None;
    }
    let shown = object.get("shown")?.as_bool()?;
    let mut out = Map::new();
    out.insert("shown".to_owned(), Json::Bool(shown));
    if let Some(reason) = object.get("reason") {
        let reason = reason.as_str()?;
        if !NOTIFICATION_REASONS.contains(&reason) {
            return None;
        }
        out.insert("reason".to_owned(), Json::String(reason.to_owned()));
    }
    Some(Json::Object(out))
}

impl RuntimeInner {
    fn grants_path(&self) -> PathBuf {
        self.paths.extensions_grants_file()
    }

    fn audit_dir(&self) -> PathBuf {
        self.paths.extensions_audit_dir()
    }

    fn persist_grants_state(&self, state: &RuntimeState) -> Result<(), String> {
        let mut plugins = Map::new();
        for (plugin_id, record) in &state.records {
            let value = serde_json::to_value(record).map_err(|error| error.to_string())?;
            plugins.insert(plugin_id.clone(), value);
        }
        let mut payload = Map::new();
        payload.insert("version".to_owned(), json!(1));
        payload.insert("plugins".to_owned(), Json::Object(plugins));
        if !state.activations.is_empty() {
            let mut activations = Map::new();
            for (plugin_id, record) in &state.activations {
                let value = serde_json::to_value(record).map_err(|error| error.to_string())?;
                activations.insert(plugin_id.clone(), value);
            }
            payload.insert("activations".to_owned(), Json::Object(activations));
        }
        write_private_json_atomic(&self.grants_path(), &Json::Object(payload))
    }

    fn audit_append(&self, entry: &Json) {
        let ts = entry
            .get("ts")
            .and_then(Json::as_i64)
            .unwrap_or_else(now_ms);
        let dir = self.audit_dir();
        if let Err(error) = fs::create_dir_all(&dir) {
            warn!(
                "failed to create extension audit dir {}: {error}",
                dir.display()
            );
            return;
        }
        let path = dir.join(format!("{}.jsonl", local_date_from_ms(ts)));
        let line = match serde_json::to_string(entry) {
            Ok(line) => line,
            Err(error) => {
                warn!("failed to serialize extension audit entry: {error}");
                return;
            }
        };
        use std::io::Write;
        match fs::OpenOptions::new().create(true).append(true).open(&path) {
            Ok(mut file) => {
                if let Err(error) = writeln!(file, "{line}") {
                    warn!("failed to append extension audit entry: {error}");
                }
            }
            Err(error) => warn!(
                "failed to open extension audit file {}: {error}",
                path.display()
            ),
        }
        self.audit_prune();
    }

    fn audit_prune(&self) {
        let dir = self.audit_dir();
        let Ok(entries) = fs::read_dir(&dir) else {
            return;
        };
        let cutoff_ms = now_ms() - 30 * 24 * 60 * 60 * 1000;
        let cutoff_date = local_date_from_ms(cutoff_ms);
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            let Some(date) = name.strip_suffix(".jsonl") else {
                continue;
            };
            if date.len() == 10 && date < cutoff_date.as_str() {
                let _ = fs::remove_file(entry.path());
            }
        }
    }

    fn audit_recent(&self, plugin_id: &str, limit: usize) -> Vec<Json> {
        let dir = self.audit_dir();
        let Ok(entries) = fs::read_dir(&dir) else {
            return Vec::new();
        };
        let mut files: Vec<(String, PathBuf)> = entries
            .flatten()
            .filter_map(|entry| {
                let name = entry.file_name().to_string_lossy().into_owned();
                if name.ends_with(".jsonl") {
                    Some((name, entry.path()))
                } else {
                    None
                }
            })
            .collect();
        files.sort_by(|left, right| right.0.cmp(&left.0));
        let mut out = Vec::new();
        'outer: for (_, path) in files {
            let Ok(text) = fs::read_to_string(&path) else {
                continue;
            };
            for line in text.lines().rev() {
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                let Ok(value) = serde_json::from_str::<Json>(trimmed) else {
                    continue;
                };
                if value.get("pluginId").and_then(Json::as_str) == Some(plugin_id) {
                    out.push(value);
                    if out.len() >= limit {
                        break 'outer;
                    }
                }
            }
        }
        out
    }

    fn audit_gen(&self) -> Json {
        let status = self.backend.status();
        if status.state == ExtensionHostState::Running {
            json!(status.gen)
        } else {
            Json::Null
        }
    }

    fn audit_entry(&self, plugin_id: &str, capability: &str, grant: Option<&str>) -> Json {
        json!({
            "v": 1,
            "ts": now_ms(),
            "gen": self.audit_gen(),
            "pluginId": plugin_id,
            "capability": capability,
            "grant": grant.unwrap_or("none"),
            "outcome": "ok",
        })
    }

    fn build_static_table(&self, state: &mut RuntimeState) -> StaticSnapshot {
        state.static_rev += 1;
        let mut plugins = Vec::new();
        for (base, _) in &state.resolved {
            let mut entry = base.clone();
            if let Some(hold) = state.activations.get(&base.plugin_id) {
                entry.activation = Some(hold.state.clone());
            }
            plugins.push(entry);
        }
        let declarations_json = build_declarations(state);
        let table = static_table_json(state.static_rev, &plugins);
        state.table_plugins = plugins;
        state.declarations = declarations_json.clone();
        StaticSnapshot {
            table,
            declarations: declarations_json,
        }
    }

    fn on_host_status(self: &Arc<Self>, status: ExtensionHostStatus) {
        let status_json = status.to_json();
        let detached = {
            let mut state = self.state.lock().unwrap();
            let was_running = state.backend_running;
            let running = status.state == ExtensionHostState::Running;
            state.backend_running = running;
            if was_running && !running {
                state.contribution_snapshot = None;
                true
            } else {
                false
            }
        };
        self.buses.host_status.emit(&status_json);
        if detached {
            self.buses
                .contributions
                .emit(&json!({ "kind": "detached" }));
        }
    }

    fn on_contribution_message(&self, message: Json) {
        let accepted = {
            let mut state = self.state.lock().unwrap();
            let next = apply_contribution_message(state.contribution_snapshot.as_ref(), &message);
            if next.is_some() {
                state.contribution_snapshot = next;
                true
            } else {
                false
            }
        };
        if accepted {
            self.buses.contributions.emit(&message);
        }
    }

    fn on_logs_batch(&self, entries: Vec<Json>) {
        let entries: Vec<Json> = entries
            .into_iter()
            .filter(|entry| entry.is_object())
            .collect();
        if !entries.is_empty() {
            self.buses.logs.emit(&Json::Array(entries));
        }
    }

    fn on_view_notification(&self, payload: Json) {
        let Some(object) = payload.as_object() else {
            return;
        };
        let Some(instance_id) = object.get("instanceId").and_then(Json::as_str) else {
            return;
        };
        let Some(method) = object.get("method").and_then(Json::as_str) else {
            return;
        };
        let current_gen = self.backend.status().gen;
        {
            let instances = self.view_instances.lock().unwrap();
            match instances.get(instance_id) {
                Some(record) if record.gen == current_gen => {}
                _ => return,
            }
        }
        let mut notification = Map::new();
        notification.insert("method".to_owned(), Json::String(method.to_owned()));
        if let Some(params) = object.get("params") {
            if params.is_object() {
                notification.insert("params".to_owned(), params.clone());
            }
        }
        let mut buses = self.view_notification_buses.lock().unwrap();
        let bus = buses.entry(instance_id.to_owned()).or_default().clone();
        drop(buses);
        bus.emit(&Json::Object(notification));
    }

    fn refresh_static_table(&self) {
        // Capture the store revision *before* reading so a concurrent plugin mutation is not
        // mistaken for part of this snapshot; the next query refreshes again in that case.
        let store_revision = self.plugin_store.revision();
        let outcome = match self
            .plugin_store
            .list_plugins(&self.inventory_workspace, Some("user"))
        {
            Ok(outcome) => outcome,
            Err(error) => {
                warn!("failed to read plugin inventory for extension static table: {error}");
                return;
            }
        };
        let plugins: Vec<&PluginMetadata> = outcome
            .plugins
            .iter()
            .filter(|plugin| {
                plugin.enabled
                    && plugin.enabled_source.as_deref() != Some("workspace")
                    && plugin.package_status.is_none()
            })
            .collect();
        let mut resolved: Vec<(StaticPlugin, Option<ExtensionDeclaration>)> = Vec::new();
        for plugin in plugins {
            let source = PluginSourceInfo {
                plugin_id: plugin.id.clone(),
                name: plugin.name.clone(),
                version: plugin.version.clone(),
                root_path: plugin.root_path.clone(),
                data_path: Some(plugin.data_path.clone()),
            };
            resolved.push(resolve_plugin_manifest(&source, Some(&plugin.manifest)));
        }
        // Hold the publish lock across the state snapshot, event emissions and the host push so
        // this static snapshot can never be delivered after a newer grant/revoke push. Lock
        // order: `publish_lock` -> `state`; `state` is released before emitting or pushing.
        let _publish = self.publish_lock.lock().unwrap();
        let (snapshot, grants_payload) = {
            let mut state = self.state.lock().unwrap();
            let initial_build = !state.static_initialized;
            let previous_ids: BTreeSet<String> = state
                .resolved
                .iter()
                .map(|(entry, _)| entry.plugin_id.clone())
                .collect();
            let mut holds_changed = false;
            // Any plugin id that was absent from the previous static snapshot counts as newly
            // installed (a plugin store revision change is not required: install, enable and
            // trust updates all funnel through this refresh). The startup build only establishes
            // the baseline and never holds existing plugins.
            if !initial_build {
                for (entry, declaration) in &resolved {
                    let is_new = !previous_ids.contains(&entry.plugin_id);
                    let has_main = declaration.is_some()
                        && entry
                            .extension
                            .as_ref()
                            .map(|extension| extension.has_main())
                            .unwrap_or(false);
                    if is_new
                        && has_main
                        && !state.activations.contains_key(&entry.plugin_id)
                        && has_other_session_holders(&state, &entry.plugin_id)
                    {
                        state.activations.insert(
                            entry.plugin_id.clone(),
                            ActivationRecord {
                                state: "pending".to_owned(),
                                version: entry.version.clone(),
                                at: now_ms(),
                            },
                        );
                        holds_changed = true;
                    }
                }
            }
            state.resolved = resolved;
            state.static_initialized = true;
            let entries: Vec<StaticPlugin> = state
                .resolved
                .iter()
                .map(|(entry, _)| entry.clone())
                .collect();
            state.static_plugins = entries
                .iter()
                .map(|entry| (entry.plugin_id.clone(), entry.clone()))
                .collect();
            // Reconcile records against the new static declarations.
            let mut persist_needed = holds_changed;
            let record_ids: Vec<String> = state.records.keys().cloned().collect();
            for plugin_id in record_ids {
                let declared = declared_grants_for(&state, &plugin_id);
                if declared.is_empty() {
                    state.records.remove(&plugin_id);
                    persist_needed = true;
                    continue;
                }
                let version = state
                    .static_plugins
                    .get(&plugin_id)
                    .and_then(|plugin| plugin.version.clone());
                let Some(record) = state.records.get_mut(&plugin_id) else {
                    continue;
                };
                if !grants_cover_all(&record.grants, &declared) {
                    continue;
                }
                if record.grants != declared || record.consented_version != version {
                    record.grants = declared;
                    record.consented_version = version;
                    persist_needed = true;
                }
            }
            let after = effective_grants_map(&state);
            state.effective_grants = after;
            state.plugin_revision = store_revision;
            let snapshot_payload = publish_grants_if_changed(&mut state);
            if persist_needed {
                if let Err(error) = self.persist_grants_state(&state) {
                    warn!("failed to persist extension grants: {error}");
                }
            }
            let snapshot = self.build_static_table(&mut state);
            (snapshot, snapshot_payload)
        };
        if let Some(payload) = grants_payload {
            self.buses.grants.emit(&payload);
        }
        self.buses.contributions.emit(&json!({
            "kind": "static",
            "table": snapshot.table,
        }));
        let _ = self.push_declarations_locked(&snapshot.declarations);
    }

    fn publish_static(&self) {
        let _publish = self.publish_lock.lock().unwrap();
        let snapshot = {
            let mut state = self.state.lock().unwrap();
            self.build_static_table(&mut state)
        };
        self.buses.contributions.emit(&json!({
            "kind": "static",
            "table": snapshot.table,
        }));
        let _ = self.push_declarations_locked(&snapshot.declarations);
    }

    /// Pushes only the declarations to the extension host (no static-table contribution event
    /// and no `static_rev` bump). Used after `grant`/`revoke` so `grantedGrants` takes effect
    /// immediately, including fail-closed revocation.
    fn publish_declarations(&self) {
        let _publish = self.publish_lock.lock().unwrap();
        let _ = self.publish_latest_declarations_locked();
    }

    /// Rebuilds the declarations from the latest state and pushes them to the host.
    ///
    /// The caller must hold `publish_lock`. Building from the current state (instead of pushing
    /// a snapshot captured earlier) guarantees the last push always reflects the latest grant
    /// records, regardless of how concurrent `grant` / `revoke` / refresh calls interleave.
    fn publish_latest_declarations_locked(&self) -> Result<(), ExtFailure> {
        let declarations = {
            let mut state = self.state.lock().unwrap();
            let declarations = build_declarations(&state);
            state.declarations = declarations.clone();
            declarations
        };
        self.push_declarations_locked(&declarations)
    }

    /// Pushes one declarations snapshot while `publish_lock` is held and maintains the dirty
    /// flag: a failed push keeps the host potentially stale until the next publish entry retries.
    fn push_declarations_locked(&self, declarations: &Json) -> Result<(), ExtFailure> {
        match self.backend.set_declarations(declarations) {
            Ok(()) => {
                self.declarations_dirty.store(false, Ordering::SeqCst);
                Ok(())
            }
            Err(error) => {
                self.declarations_dirty.store(true, Ordering::SeqCst);
                warn!("failed to push extension declarations to host: {error}");
                Err(error.into())
            }
        }
    }

    fn fail_all_pending_grants(&self, message: &str) {
        let pending: Vec<PendingGrant> = {
            let mut guard = self.pending_grants.lock().unwrap();
            guard.drain(..).collect()
        };
        for entry in pending {
            for waiter in entry.waiters {
                let _ = waiter.send(Err(ExtFailure::new("host-unavailable", message)));
            }
        }
    }

    fn fail_all_pending_opens(&self, message: &str) {
        let pending: Vec<PendingOpen> = {
            let mut guard = self.pending_opens.lock().unwrap();
            guard.drain(..).collect()
        };
        for entry in pending {
            for waiter in entry.waiters {
                let _ = waiter.send(Err(ExtFailure::new("host-unavailable", message)));
            }
        }
    }

    fn fail_all_pending_drafts(&self, message: &str) {
        let pending: Vec<PendingDraft> = {
            let mut guard = self.pending_drafts.lock().unwrap();
            guard.drain(..).collect()
        };
        for entry in pending {
            for waiter in entry.waiters {
                let _ = waiter.send(Err(ExtFailure::new("host-unavailable", message)));
            }
        }
    }

    fn fail_all_pending_notifications(&self, message: &str) {
        let pending: Vec<PendingNotification> = {
            let mut guard = self.pending_notifications.lock().unwrap();
            guard.drain(..).collect()
        };
        for entry in pending {
            for waiter in entry.waiters {
                let _ = waiter.send(Err(ExtFailure::new("host-unavailable", message)));
            }
        }
    }
}

impl ExtensionRuntime {
    pub fn new(options: ExtensionOptions) -> Arc<Self> {
        let paths = options.paths;
        let plugin_store = options
            .plugin_store
            .unwrap_or_else(|| Arc::new(PluginStore::new(paths.clone())));
        let backend = options
            .backend
            .unwrap_or_else(|| Arc::new(UnavailableExtensionHostBackend::new()));
        let inventory_workspace = options
            .inventory_workspace_path
            .map(|path| path.to_string_lossy().into_owned())
            .unwrap_or_else(|| paths.data_base_dir().to_string_lossy().into_owned());
        let grants_path = paths.extensions_grants_file();
        let (records, activations) = load_grants_file(&grants_path);
        let initial_status = backend.status();
        let initial_running = initial_status.state == ExtensionHostState::Running;
        let initial_snapshot = if initial_running {
            backend
                .contribution_snapshot()
                .filter(|raw| raw.get("kind").and_then(Json::as_str) == Some("snapshot"))
        } else {
            None
        };
        let inner = Arc::new(RuntimeInner {
            paths,
            plugin_store,
            inventory_workspace,
            backend: Arc::clone(&backend),
            sandbox: options.sandbox,
            mention_tools: options.mention_tools,
            publish_lock: Mutex::new(()),
            declarations_dirty: AtomicBool::new(false),
            state: Mutex::new(RuntimeState {
                static_rev: 0,
                resolved: Vec::new(),
                table_plugins: Vec::new(),
                declarations: json!({ "plugins": [] }),
                records,
                activations,
                static_plugins: BTreeMap::new(),
                grants_rev: 0,
                grants_snapshot_key: String::new(),
                grants_snapshot: json!({ "rev": 0, "plugins": [] }),
                effective_grants: BTreeMap::new(),
                contribution_snapshot: initial_snapshot,
                backend_running: initial_running,
                plugin_revision: u64::MAX,
                static_initialized: false,
            }),
            buses: Buses {
                contributions: EventBus::new(),
                host_status: EventBus::new(),
                logs: EventBus::new(),
                grants: EventBus::new(),
                grant_requests: EventBus::new(),
                view_open_requests: EventBus::new(),
                draft_requests: EventBus::new(),
                notification_requests: EventBus::new(),
                workbench: EventBus::new(),
                env: EventBus::new(),
            },
            view_instances: Mutex::new(HashMap::new()),
            view_notification_buses: Mutex::new(HashMap::new()),
            pending_grants: Mutex::new(Vec::new()),
            pending_opens: Mutex::new(Vec::new()),
            pending_drafts: Mutex::new(Vec::new()),
            pending_notifications: Mutex::new(Vec::new()),
            notification_history: Mutex::new(HashMap::new()),
            notification_locks: Mutex::new(HashMap::new()),
            workbench: Mutex::new(None),
            env: Mutex::new(None),
            workbench_emit_lock: Mutex::new(()),
            env_emit_lock: Mutex::new(()),
            _backend_subscriptions: Mutex::new(Vec::new()),
        });
        let weak = Arc::downgrade(&inner);
        let status_weak: Weak<RuntimeInner> = weak.clone();
        let contribution_weak = weak.clone();
        let logs_weak = weak.clone();
        let notification_weak = weak;
        let subscriptions = vec![
            backend.subscribe_status(Arc::new(move |status| {
                if let Some(inner) = status_weak.upgrade() {
                    inner.on_host_status(status);
                }
            })),
            backend.subscribe_contributions(Arc::new(move |message| {
                if let Some(inner) = contribution_weak.upgrade() {
                    inner.on_contribution_message(message);
                }
            })),
            backend.subscribe_logs(Arc::new(move |entries| {
                if let Some(inner) = logs_weak.upgrade() {
                    inner.on_logs_batch(entries);
                }
            })),
            backend.subscribe_view_notifications(Arc::new(move |payload| {
                if let Some(inner) = notification_weak.upgrade() {
                    inner.on_view_notification(payload);
                }
            })),
        ];
        inner
            ._backend_subscriptions
            .lock()
            .unwrap()
            .extend(subscriptions);
        let runtime = Arc::new(Self { inner });
        runtime.inner.refresh_static_table();
        runtime
    }

    pub fn from_options(options: ExtensionOptions) -> Arc<Self> {
        Self::new(options)
    }

    pub fn backend(&self) -> Arc<dyn ExtensionHostBackend> {
        Arc::clone(&self.inner.backend)
    }

    pub fn reload(&self) -> Result<(), ExtFailure> {
        if let Err(error) = self.inner.backend.reload() {
            return Err(error.into());
        }
        self.inner.refresh_static_table();
        Ok(())
    }

    /// Refreshes the static table and grants on demand, even when the plugin store revision is
    /// unchanged. Newly appearing extensions get a pending activation hold when other plugins
    /// already hold session grants; regular queries do the same automatically.
    pub fn refresh_for_plugins(&self) {
        self.inner.refresh_static_table();
    }

    /// `true` when the most recent declarations push to the extension host failed, so the host
    /// may still hold an older `grantedGrants` snapshot until the next successful publish or an
    /// explicit [`Self::retry_publish_declarations`]. The dirty flag is cleared on success.
    pub fn declarations_dirty(&self) -> bool {
        self.inner.declarations_dirty.load(Ordering::SeqCst)
    }

    /// Explicit retry entry for failed declaration pushes (e.g. after the host channel
    /// reconnects): rebuilds the latest declarations snapshot from the current state and pushes
    /// it to the host, without emitting static-table events. Returns the host error and keeps
    /// the dirty flag set when the push fails again.
    pub fn retry_publish_declarations(&self) -> Result<(), ExtFailure> {
        let _publish = self.inner.publish_lock.lock().unwrap();
        self.inner.publish_latest_declarations_locked()
    }

    /// Rebuilds the static table when the shared plugin store changed since the last build
    /// (install / enable / disable / trust / options updates). Cheap when nothing changed.
    fn ensure_plugin_table_current(&self) {
        let revision = self.inner.plugin_store.revision();
        let stale = {
            let state = self.inner.state.lock().unwrap();
            state.plugin_revision != revision
        };
        if stale {
            self.inner.refresh_static_table();
        }
    }

    /// True when `command_id` belongs to an extension of an enabled, activated plugin in the
    /// current static table. Untrusted / disabled plugins never reach the table and plugins
    /// waiting for activation confirmation (`pending` / `declined`) are excluded from the
    /// declarations pushed to the extension host, so they can never execute.
    pub fn command_declared(&self, command_id: &str) -> bool {
        self.ensure_plugin_table_current();
        let state = self.inner.state.lock().unwrap();
        state.table_plugins.iter().any(|plugin| {
            !state.activations.contains_key(&plugin.plugin_id)
                && plugin
                    .extension
                    .as_ref()
                    .map(|extension| {
                        extension
                            .commands()
                            .iter()
                            .any(|command| command.id == command_id)
                    })
                    .unwrap_or(false)
        })
    }

    // ── subscriptions ────────────────────────────────────────────────────────

    pub fn subscribe_contributions(&self, listener: EventListener) -> Subscription {
        self.ensure_plugin_table_current();
        let guard = self
            .inner
            .buses
            .contributions
            .subscribe_wire(Arc::clone(&listener));
        let initial = {
            let state = self.inner.state.lock().unwrap();
            let table = static_table_json(state.static_rev, &state.table_plugins);
            let snapshot = state.contribution_snapshot.clone();
            (table, snapshot)
        };
        listener(json_to_value(
            json!({ "kind": "static", "table": initial.0 }),
        ));
        match initial.1 {
            Some(snapshot) => listener(json_to_value(snapshot)),
            None => listener(json_to_value(json!({ "kind": "detached" }))),
        }
        guard_into_subscription(guard)
    }

    pub fn subscribe_host_status(&self, listener: EventListener) -> Subscription {
        let guard = self
            .inner
            .buses
            .host_status
            .subscribe_wire(Arc::clone(&listener));
        listener(json_to_value(self.inner.backend.status().to_json()));
        guard_into_subscription(guard)
    }

    pub fn subscribe_logs(&self, listener: EventListener) -> Subscription {
        guard_into_subscription(self.inner.buses.logs.subscribe_wire(listener))
    }

    pub fn subscribe_grants(&self, listener: EventListener) -> Subscription {
        self.ensure_plugin_table_current();
        let guard = self
            .inner
            .buses
            .grants
            .subscribe_wire(Arc::clone(&listener));
        let snapshot = self.inner.state.lock().unwrap().grants_snapshot.clone();
        listener(json_to_value(snapshot));
        guard_into_subscription(guard)
    }

    pub fn subscribe_grant_requests(&self, listener: EventListener) -> Subscription {
        self.subscribe_relay(
            &self.inner.buses.grant_requests,
            listener,
            RelayKind::Grants,
        )
    }

    pub fn subscribe_view_open_requests(&self, listener: EventListener) -> Subscription {
        self.subscribe_relay(
            &self.inner.buses.view_open_requests,
            listener,
            RelayKind::Opens,
        )
    }

    pub fn subscribe_draft_requests(&self, listener: EventListener) -> Subscription {
        self.subscribe_relay(
            &self.inner.buses.draft_requests,
            listener,
            RelayKind::Drafts,
        )
    }

    pub fn subscribe_notification_requests(&self, listener: EventListener) -> Subscription {
        self.subscribe_relay(
            &self.inner.buses.notification_requests,
            listener,
            RelayKind::Notifications,
        )
    }

    fn subscribe_relay(
        &self,
        bus: &EventBus,
        listener: EventListener,
        kind: RelayKind,
    ) -> Subscription {
        let weak = Arc::downgrade(&self.inner);
        let bus_clone = bus.clone();
        let guard = bus.subscribe_wire_with_dispose(
            listener,
            Box::new(move || {
                if bus_clone.listener_count() != 0 {
                    return;
                }
                let Some(inner) = weak.upgrade() else {
                    return;
                };
                match kind {
                    RelayKind::Grants => inner.fail_all_pending_grants("no window is listening"),
                    RelayKind::Opens => inner.fail_all_pending_opens("no window is listening"),
                    RelayKind::Drafts => inner.fail_all_pending_drafts("no window is listening"),
                    RelayKind::Notifications => {
                        inner.fail_all_pending_notifications("no window is listening")
                    }
                }
            }),
        );
        guard_into_subscription(guard)
    }

    pub fn subscribe_view_notifications(
        &self,
        instance_id: &str,
        listener: EventListener,
    ) -> Subscription {
        let mut buses = self.inner.view_notification_buses.lock().unwrap();
        let bus = buses.entry(instance_id.to_owned()).or_default().clone();
        drop(buses);
        guard_into_subscription(bus.subscribe_wire(listener))
    }

    /// Subscribes to Renderer workbench reports. The first event is the current
    /// report (or `{"sessions": []}` when Renderer has not reported yet), followed
    /// by one event per successful `reportWorkbench` update.
    ///
    /// Events carry the stored report shape (including `draftModel`); the
    /// extension capability projection strips it at the capability host boundary.
    pub fn subscribe_workbench(&self, listener: EventListener) -> Subscription {
        let _emit_guard = self
            .inner
            .workbench_emit_lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let guard = guard_into_subscription(
            self.inner
                .buses
                .workbench
                .subscribe_wire(Arc::clone(&listener)),
        );
        let initial = self
            .workbench()
            .unwrap_or_else(|| json!({ "sessions": [] }));
        listener(json_to_value(initial));
        guard
    }

    /// Subscribes to Renderer app-environment reports. When Renderer has already
    /// reported, the current value is delivered immediately; otherwise the first
    /// event arrives with the first `reportEnv` update.
    pub fn subscribe_env(&self, listener: EventListener) -> Subscription {
        let _emit_guard = self
            .inner
            .env_emit_lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let guard =
            guard_into_subscription(self.inner.buses.env.subscribe_wire(Arc::clone(&listener)));
        if let Some(current) = self.env() {
            listener(json_to_value(current));
        }
        guard
    }

    // ── static table lookups ─────────────────────────────────────────────────

    pub fn static_slot_item(&self, item_id: &str) -> Option<StaticSlotItem> {
        self.ensure_plugin_table_current();
        let state = self.inner.state.lock().unwrap();
        state
            .table_plugins
            .iter()
            .flat_map(|plugin| plugin.slot_items.iter())
            .find(|item| item.id == item_id)
            .cloned()
    }

    pub fn static_view(&self, view_id: &str) -> Option<(String, StaticView, String)> {
        self.ensure_plugin_table_current();
        let state = self.inner.state.lock().unwrap();
        let plugins = state.table_plugins.clone();
        let table_plugins: Vec<StaticPlugin> = plugins;
        find_static_view(&table_plugins, view_id)
            .map(|(plugin, view)| (plugin.plugin_id.clone(), view.clone(), plugin.name.clone()))
    }

    // ── grants ───────────────────────────────────────────────────────────────

    pub fn grants_snapshot(&self) -> Json {
        self.ensure_plugin_table_current();
        self.inner.state.lock().unwrap().grants_snapshot.clone()
    }

    pub fn grant(&self, plugin_id: &str, grants: &[String]) -> Result<(), ExtFailure> {
        self.ensure_plugin_table_current();
        if grants.is_empty() {
            return Err(ExtFailure::new(
                "invalid-input",
                "grants must be a non-empty array",
            ));
        }
        for grant in grants {
            if !crate::extension_manifest::is_valid_grant(grant) {
                return Err(ExtFailure::new(
                    "invalid-input",
                    format!("invalid grant: {grant}"),
                ));
            }
        }
        let requested = normalize_grants(grants);
        let payload = {
            let mut state = self.inner.state.lock().unwrap();
            let declared = declared_grants_for(&state, plugin_id);
            let exists = state
                .static_plugins
                .get(plugin_id)
                .map(|plugin| {
                    plugin
                        .extension
                        .as_ref()
                        .map(|extension| extension.state_name() == "ok")
                        .unwrap_or(false)
                })
                .unwrap_or(false);
            if !exists || declared.is_empty() || requested != declared {
                return Err(ExtFailure::new(
                    "invalid-input",
                    "the grant request does not match the plugin manifest",
                ));
            }
            let previous = state.records.get(plugin_id).cloned();
            let record = GrantRecord {
                grants: declared.clone(),
                consented_version: state
                    .static_plugins
                    .get(plugin_id)
                    .and_then(|plugin| plugin.version.clone()),
                consented_at: now_ms(),
                consent_revision: Some(
                    crate::extension_manifest::EXTENSION_SESSION_CONSENT_REVISION,
                ),
                notifications_off: previous
                    .as_ref()
                    .and_then(|record| record.notifications_off),
            };
            state.records.insert(plugin_id.to_owned(), record);
            if let Err(error) = self.inner.persist_grants_state(&state) {
                match previous {
                    Some(previous) => {
                        state.records.insert(plugin_id.to_owned(), previous);
                    }
                    None => {
                        state.records.remove(plugin_id);
                    }
                }
                return Err(ExtFailure::new(
                    "internal",
                    format!("Failed to persist extension grants: {error}"),
                ));
            }
            state.effective_grants = effective_grants_map(&state);
            publish_grants_if_changed(&mut state)
        };
        self.inner.audit_append(&self.inner.audit_entry(
            plugin_id,
            "grants.grant",
            highest_grant(&requested).as_deref(),
        ));
        if let Some(payload) = payload {
            self.inner.buses.grants.emit(&payload);
        }
        // State lock is released above; push the updated `grantedGrants` to the host.
        self.inner.publish_declarations();
        Ok(())
    }

    pub fn revoke(&self, plugin_id: &str) -> Result<(), ExtFailure> {
        self.ensure_plugin_table_current();
        let (payload, removed) = {
            let mut state = self.inner.state.lock().unwrap();
            let Some(previous) = state.records.remove(plugin_id) else {
                return Ok(());
            };
            if let Err(error) = self.inner.persist_grants_state(&state) {
                state.records.insert(plugin_id.to_owned(), previous.clone());
                return Err(ExtFailure::new(
                    "internal",
                    format!("Failed to persist extension grants: {error}"),
                ));
            }
            state.effective_grants = effective_grants_map(&state);
            let payload = publish_grants_if_changed(&mut state);
            (payload, previous.grants)
        };
        self.inner.audit_append(&self.inner.audit_entry(
            plugin_id,
            "grants.revoke",
            highest_grant(&removed).as_deref(),
        ));
        if let Some(payload) = payload {
            self.inner.buses.grants.emit(&payload);
        }
        // Revocation must take effect immediately (fail-closed): re-push declarations with
        // `grantedGrants` cleared.
        self.inner.publish_declarations();
        Ok(())
    }

    pub fn describe_enable(&self, plugin_id: &str) -> Json {
        self.ensure_plugin_table_current();
        let state = self.inner.state.lock().unwrap();
        let states = compute_plugin_states(&state);
        let holders: Vec<Json> = states
            .into_iter()
            .filter(|(id, _, granted)| id != plugin_id && !session_grants(granted).is_empty())
            .filter_map(|(id, entry, granted)| {
                entry.as_object().map(|object| {
                    json!({
                        "pluginId": id,
                        "name": object.get("name").cloned().unwrap_or(Json::String(id.clone())),
                        "granted": granted,
                    })
                })
            })
            .collect();
        if holders.is_empty() {
            return json!({ "confirm": false, "holders": [] });
        }
        let has_code = state
            .static_plugins
            .get(plugin_id)
            .and_then(|plugin| plugin.extension.as_ref())
            .map(|extension| extension.state_name() == "ok" && extension.has_main())
            .unwrap_or(false);
        json!({ "confirm": has_code, "holders": holders })
    }

    pub fn get_recent_actions(&self, plugin_id: &str, limit: usize) -> Vec<Json> {
        self.inner.audit_recent(plugin_id, limit.clamp(1, 50))
    }

    pub fn decide_activation(&self, plugin_id: &str, allow: bool) -> Result<(), ExtFailure> {
        self.ensure_plugin_table_current();
        {
            let mut state = self.inner.state.lock().unwrap();
            let Some(previous) = state.activations.get(plugin_id).cloned() else {
                return Err(ExtFailure::new(
                    "invalid-input",
                    "the extension is not waiting for activation",
                ));
            };
            if previous.state != "pending" {
                return Err(ExtFailure::new(
                    "invalid-input",
                    "the extension is not waiting for activation",
                ));
            }
            if allow {
                state.activations.remove(plugin_id);
            } else if let Some(record) = state.activations.get_mut(plugin_id) {
                record.state = "declined".to_owned();
            }
            if let Err(error) = self.inner.persist_grants_state(&state) {
                state.activations.insert(plugin_id.to_owned(), previous);
                return Err(ExtFailure::new(
                    "internal",
                    format!("Failed to persist extension grants: {error}"),
                ));
            }
        }
        self.inner.publish_static();
        Ok(())
    }

    pub fn set_notifications_enabled(
        &self,
        plugin_id: &str,
        enabled: bool,
    ) -> Result<(), ExtFailure> {
        self.ensure_plugin_table_current();
        let (payload, changed) = {
            let mut state = self.inner.state.lock().unwrap();
            let declared = declared_grants_for(&state, plugin_id);
            let granted = plugin_granted(&state, plugin_id, &declared);
            let notifications_granted =
                granted && declared.iter().any(|grant| grant == "notifications");
            let Some(previous) = state.records.get(plugin_id).cloned() else {
                return Err(ExtFailure::new(
                    "not-granted",
                    "notifications are not granted to this plugin",
                ));
            };
            if !notifications_granted {
                return Err(ExtFailure::new(
                    "not-granted",
                    "notifications are not granted to this plugin",
                ));
            }
            let current_enabled = previous.notifications_off != Some(true);
            if current_enabled == enabled {
                return Ok(());
            }
            if let Some(record) = state.records.get_mut(plugin_id) {
                record.notifications_off = if enabled { None } else { Some(true) };
            }
            if let Err(error) = self.inner.persist_grants_state(&state) {
                state.records.insert(plugin_id.to_owned(), previous);
                return Err(ExtFailure::new(
                    "internal",
                    format!("Failed to persist extension grants: {error}"),
                ));
            }
            state.effective_grants = effective_grants_map(&state);
            let payload = publish_grants_if_changed(&mut state);
            (payload, true)
        };
        if changed {
            let capability = if enabled {
                "grants.notifications.on"
            } else {
                "grants.notifications.off"
            };
            self.inner.audit_append(&self.inner.audit_entry(
                plugin_id,
                capability,
                Some("notifications"),
            ));
        }
        if let Some(payload) = payload {
            self.inner.buses.grants.emit(&payload);
        }
        Ok(())
    }

    fn granted_for(&self, plugin_id: &str) -> Vec<String> {
        let state = self.inner.state.lock().unwrap();
        let declared = declared_grants_for(&state, plugin_id);
        if plugin_granted(&state, plugin_id, &declared) {
            declared
        } else {
            Vec::new()
        }
    }

    pub async fn request_grant(&self, plugin_id: &str) -> Result<Vec<String>, ExtFailure> {
        self.ensure_plugin_table_current();
        let (needs_consent, granted) = {
            let state = self.inner.state.lock().unwrap();
            let declared = declared_grants_for(&state, plugin_id);
            if declared.is_empty() {
                (false, Vec::new())
            } else if plugin_granted(&state, plugin_id, &declared) {
                (false, declared)
            } else {
                (true, Vec::new())
            }
        };
        if !needs_consent {
            return Ok(granted);
        }
        if self.inner.buses.grant_requests.listener_count() == 0 {
            return Err(ExtFailure::new(
                "host-unavailable",
                "no window is listening",
            ));
        }
        let (sender, receiver) = oneshot::channel();
        let mut emit_payload: Option<Json> = None;
        {
            let mut pending = self.inner.pending_grants.lock().unwrap();
            if let Some(existing) = pending
                .iter_mut()
                .find(|entry| entry.plugin_id == plugin_id)
            {
                existing.waiters.push(sender);
            } else {
                let request_id = Uuid::new_v4().to_string();
                pending.push(PendingGrant {
                    plugin_id: plugin_id.to_owned(),
                    request_id: request_id.clone(),
                    waiters: vec![sender],
                });
                // Guard against a listener unsubscribing concurrently.
                if self.inner.buses.grant_requests.listener_count() == 0 {
                    pending.retain(|entry| entry.request_id != request_id);
                    return Err(ExtFailure::new(
                        "host-unavailable",
                        "no window is listening",
                    ));
                }
                emit_payload = Some(json!({
                    "requestId": request_id,
                    "pluginId": plugin_id,
                }));
            }
        }
        if let Some(payload) = emit_payload {
            self.inner.buses.grant_requests.emit(&payload);
        }
        receiver
            .await
            .map_err(|_| ExtFailure::new("host-unavailable", "no window is listening"))?
    }

    pub fn ack_grant_request(&self, request_id: &str, ok: bool, error: Option<&str>) {
        let entry = {
            let mut pending = self.inner.pending_grants.lock().unwrap();
            pending
                .iter()
                .position(|entry| entry.request_id == request_id)
                .map(|position| pending.remove(position))
        };
        let Some(entry) = entry else {
            return;
        };
        if ok {
            let granted = self.granted_for(&entry.plugin_id);
            for waiter in entry.waiters {
                let _ = waiter.send(Ok(granted.clone()));
            }
        } else {
            let message = error.unwrap_or("the window could not ask").to_owned();
            for waiter in entry.waiters {
                let _ = waiter.send(Err(ExtFailure::new("host-unavailable", message.clone())));
            }
        }
    }

    // ── view relays ──────────────────────────────────────────────────────────

    pub async fn request_open(
        &self,
        plugin_id: &str,
        view_id_local: &str,
        scope: Option<Json>,
    ) -> Result<(), ExtFailure> {
        let view_id = format!("{plugin_id}/{view_id_local}");
        let scope = match &scope {
            Some(scope) => crate::extension_host::validate_resolved_scope(scope, "scope")
                .map_err(|message| ExtFailure::new("invalid-input", message))?,
            None => json!({ "kind": "app" }),
        };
        let scope = match self.static_view(&view_id) {
            Some((_, view, _)) if view.scope.as_deref() == Some("app") => json!({ "kind": "app" }),
            _ => scope,
        };
        if self.inner.buses.view_open_requests.listener_count() == 0 {
            return Err(ExtFailure::new(
                "host-unavailable",
                "no window is listening",
            ));
        }
        let (sender, receiver) = oneshot::channel();
        let request_id = Uuid::new_v4().to_string();
        {
            let mut pending = self.inner.pending_opens.lock().unwrap();
            pending.push(PendingOpen {
                request_id: request_id.clone(),
                waiters: vec![sender],
            });
            if self.inner.buses.view_open_requests.listener_count() == 0 {
                pending.retain(|entry| entry.request_id != request_id);
                return Err(ExtFailure::new(
                    "host-unavailable",
                    "no window is listening",
                ));
            }
        }
        self.inner.buses.view_open_requests.emit(&json!({
            "requestId": request_id,
            "viewId": view_id,
            "scope": scope,
        }));
        receiver
            .await
            .map_err(|_| ExtFailure::new("host-unavailable", "no window is listening"))?
    }

    pub fn ack_view_open(&self, request_id: &str, ok: bool, error: Option<&str>) {
        let entry = {
            let mut pending = self.inner.pending_opens.lock().unwrap();
            pending
                .iter()
                .position(|entry| entry.request_id == request_id)
                .map(|position| pending.remove(position))
        };
        let Some(entry) = entry else {
            return;
        };
        let result = if ok {
            Ok(())
        } else {
            Err(ExtFailure::new(
                "internal",
                error.unwrap_or("the window could not open the view"),
            ))
        };
        for waiter in entry.waiters {
            let _ = waiter.send(result.clone());
        }
    }

    pub async fn request_start_draft(
        &self,
        plugin_id: &str,
        text: &str,
        workspace: Option<Json>,
    ) -> Result<(), ExtFailure> {
        let trimmed = text.trim();
        if trimmed.is_empty() || text.chars().count() > 4000 {
            return Err(ExtFailure::new(
                "invalid-input",
                "draft text must be non-empty and at most 4000 characters",
            ));
        }
        let workspace = match workspace {
            Some(workspace) => Some(
                crate::extension_host::validate_workspace_ref(&workspace, "workspace")
                    .map_err(|message| ExtFailure::new("invalid-input", message))?,
            ),
            None => None,
        };
        if self.inner.buses.draft_requests.listener_count() == 0 {
            return Err(ExtFailure::new(
                "host-unavailable",
                "no window is listening",
            ));
        }
        let (sender, receiver) = oneshot::channel();
        let request_id = Uuid::new_v4().to_string();
        {
            let mut pending = self.inner.pending_drafts.lock().unwrap();
            pending.push(PendingDraft {
                request_id: request_id.clone(),
                waiters: vec![sender],
            });
            if self.inner.buses.draft_requests.listener_count() == 0 {
                pending.retain(|entry| entry.request_id != request_id);
                return Err(ExtFailure::new(
                    "host-unavailable",
                    "no window is listening",
                ));
            }
        }
        let mut payload = Map::new();
        payload.insert("requestId".to_owned(), Json::String(request_id));
        payload.insert("pluginId".to_owned(), Json::String(plugin_id.to_owned()));
        payload.insert("text".to_owned(), Json::String(text.to_owned()));
        if let Some(workspace) = workspace {
            payload.insert("workspace".to_owned(), workspace);
        }
        self.inner.buses.draft_requests.emit(&Json::Object(payload));
        receiver
            .await
            .map_err(|_| ExtFailure::new("host-unavailable", "no window is listening"))?
    }

    pub fn ack_draft_request(&self, request_id: &str, ok: bool, error: Option<&str>) {
        let entry = {
            let mut pending = self.inner.pending_drafts.lock().unwrap();
            pending
                .iter()
                .position(|entry| entry.request_id == request_id)
                .map(|position| pending.remove(position))
        };
        let Some(entry) = entry else {
            return;
        };
        let result = if ok {
            Ok(())
        } else {
            Err(ExtFailure::new(
                "internal",
                error.unwrap_or("the window could not start a draft"),
            ))
        };
        for waiter in entry.waiters {
            let _ = waiter.send(result.clone());
        }
    }

    pub async fn request_notification(
        &self,
        plugin_id: &str,
        title: &str,
        body: &str,
        view: Option<&str>,
    ) -> Result<Json, ExtFailure> {
        if title.trim().is_empty() || title.chars().count() > 64 {
            return Err(ExtFailure::new(
                "invalid-input",
                "notification title must be 1-64 characters",
            ));
        }
        if body.trim().is_empty() || body.chars().count() > 240 {
            return Err(ExtFailure::new(
                "invalid-input",
                "notification body must be 1-240 characters",
            ));
        }
        let plugin_name = {
            let state = self.inner.state.lock().unwrap();
            state
                .static_plugins
                .get(plugin_id)
                .map(|plugin| plugin.name.clone())
                .ok_or_else(|| {
                    ExtFailure::new(
                        "not-declared",
                        format!("plugin is not declared: {plugin_id}"),
                    )
                })?
        };
        let view_id = match view {
            Some(local_id) => {
                let global = format!("{plugin_id}/{local_id}");
                let declared = self
                    .static_view(&global)
                    .map(|(owner, _, _)| owner == plugin_id)
                    .unwrap_or(false);
                if !declared {
                    return Err(ExtFailure::new(
                        "not-declared",
                        format!("view is not declared: {local_id}"),
                    ));
                }
                Some(global)
            }
            None => None,
        };
        let lock = {
            let mut locks = self.inner.notification_locks.lock().unwrap();
            locks
                .entry(plugin_id.to_owned())
                .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
                .clone()
        };
        let _guard = lock.lock().await;
        {
            let state = self.inner.state.lock().unwrap();
            let declared = declared_grants_for(&state, plugin_id);
            if !declared.iter().any(|grant| grant == "notifications") {
                return Ok(json!({ "shown": false, "reason": "disabled" }));
            }
            if !plugin_granted(&state, plugin_id, &declared) {
                return Ok(json!({ "shown": false, "reason": "disabled" }));
            }
            let notifications_off = state
                .records
                .get(plugin_id)
                .map(|record| record.notifications_off == Some(true))
                .unwrap_or(false);
            if notifications_off {
                return Ok(json!({ "shown": false, "reason": "muted" }));
            }
        }
        let now = now_ms();
        {
            let history = self.inner.notification_history.lock().unwrap();
            if let Some(timestamps) = history.get(plugin_id) {
                if let Some(last) = timestamps.last() {
                    if now - *last < 60_000 {
                        return Ok(json!({ "shown": false, "reason": "rate-limited" }));
                    }
                }
                let today = local_date_from_ms(now);
                let today_count = timestamps
                    .iter()
                    .filter(|timestamp| local_date_from_ms(**timestamp) == today)
                    .count();
                if today_count >= 20 {
                    return Ok(json!({ "shown": false, "reason": "rate-limited" }));
                }
            }
        }
        if self.inner.buses.notification_requests.listener_count() == 0 {
            return Err(ExtFailure::new(
                "host-unavailable",
                "no window is listening",
            ));
        }
        let (sender, receiver) = oneshot::channel();
        let request_id = Uuid::new_v4().to_string();
        {
            let mut pending = self.inner.pending_notifications.lock().unwrap();
            pending.push(PendingNotification {
                request_id: request_id.clone(),
                waiters: vec![sender],
            });
            if self.inner.buses.notification_requests.listener_count() == 0 {
                pending.retain(|entry| entry.request_id != request_id);
                return Err(ExtFailure::new(
                    "host-unavailable",
                    "no window is listening",
                ));
            }
        }
        let mut payload = Map::new();
        payload.insert("requestId".to_owned(), Json::String(request_id));
        payload.insert("pluginId".to_owned(), Json::String(plugin_id.to_owned()));
        payload.insert("pluginName".to_owned(), Json::String(plugin_name));
        payload.insert("title".to_owned(), Json::String(title.to_owned()));
        payload.insert("body".to_owned(), Json::String(body.to_owned()));
        if let Some(view_id) = view_id {
            payload.insert("viewId".to_owned(), Json::String(view_id));
        }
        self.inner
            .buses
            .notification_requests
            .emit(&Json::Object(payload));
        let result = receiver
            .await
            .map_err(|_| ExtFailure::new("host-unavailable", "no window is listening"))??;
        if result.get("shown").and_then(Json::as_bool) == Some(true) {
            let mut history = self.inner.notification_history.lock().unwrap();
            history
                .entry(plugin_id.to_owned())
                .or_default()
                .push(now_ms());
        }
        Ok(result)
    }

    pub fn ack_notification_request(&self, request_id: &str, result: Json) {
        let entry = {
            let mut pending = self.inner.pending_notifications.lock().unwrap();
            pending
                .iter()
                .position(|entry| entry.request_id == request_id)
                .map(|position| pending.remove(position))
        };
        let Some(entry) = entry else {
            return;
        };
        let outcome = match validate_notification_result(&result) {
            Some(valid) => Ok(valid),
            None => Err(ExtFailure::new(
                "internal",
                "the window returned an invalid notification result",
            )),
        };
        for waiter in entry.waiters {
            let _ = waiter.send(outcome.clone());
        }
    }

    // ── view instances ───────────────────────────────────────────────────────

    pub fn insert_view_instance(&self, instance_id: &str, instance: ViewInstance) {
        self.inner
            .view_instances
            .lock()
            .unwrap()
            .insert(instance_id.to_owned(), instance);
    }

    pub fn view_instance(&self, instance_id: &str) -> Option<ViewInstance> {
        self.inner
            .view_instances
            .lock()
            .unwrap()
            .get(instance_id)
            .cloned()
    }

    pub fn forget_view_instance(&self, instance_id: &str) -> Option<ViewInstance> {
        let removed = self
            .inner
            .view_instances
            .lock()
            .unwrap()
            .remove(instance_id);
        self.inner
            .view_notification_buses
            .lock()
            .unwrap()
            .remove(instance_id);
        removed
    }

    pub fn view_instances_for_plugin(&self, plugin_id: &str) -> usize {
        self.inner
            .view_instances
            .lock()
            .unwrap()
            .values()
            .filter(|instance| instance.plugin_id == plugin_id)
            .count()
    }

    pub fn current_host_gen(&self) -> u32 {
        self.inner.backend.status().gen
    }

    pub fn host_error_to_failure(error: ExtensionHostError, fallback: &str) -> ExtFailure {
        ExtFailure {
            code: error.code.unwrap_or_else(|| fallback.to_owned()),
            message: error.message,
        }
    }
}

impl ExtensionRuntime {
    pub fn set_workbench(&self, report: Json) {
        let _emit_guard = self
            .inner
            .workbench_emit_lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        {
            let mut slot = self.inner.workbench.lock().unwrap();
            *slot = Some(report.clone());
        }
        // Emit outside the state mutex so listeners can safely read `workbench()`.
        self.inner.buses.workbench.emit(&report);
    }

    pub fn workbench(&self) -> Option<Json> {
        self.inner.workbench.lock().unwrap().clone()
    }

    pub fn set_env(&self, env: Json) {
        let _emit_guard = self
            .inner
            .env_emit_lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        {
            let mut slot = self.inner.env.lock().unwrap();
            *slot = Some(env.clone());
        }
        // Emit outside the state mutex so listeners can safely read `env()`.
        self.inner.buses.env.emit(&env);
    }

    pub fn env(&self) -> Option<Json> {
        self.inner.env.lock().unwrap().clone()
    }

    pub fn sandbox_registrar(&self) -> Option<Arc<dyn ExtensionSandboxRegistrar>> {
        self.inner.sandbox.clone()
    }

    pub fn mention_tools(&self) -> Option<Arc<dyn MentionToolBackend>> {
        self.inner.mention_tools.clone()
    }
}

#[derive(Clone, Copy)]
enum RelayKind {
    Grants,
    Opens,
    Drafts,
    Notifications,
}
