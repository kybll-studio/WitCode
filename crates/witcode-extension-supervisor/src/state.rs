//! Shared observable state of the supervisor: status, log ring buffer,
//! contribution table mirror and broadcast channels for host adapters.

use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value as Json};
use tokio::sync::broadcast;

use crate::logs::{
    ExtensionLogEntry, ExtensionLogLevel, ExtensionLogsSnapshot, LogStore,
    EXTENSION_LOG_BUFFER_LIMIT,
};

const BROADCAST_STATUS_CAPACITY: usize = 64;
const BROADCAST_LOG_CAPACITY: usize = 1024;
const BROADCAST_CONTRIBUTIONS_CAPACITY: usize = 512;
const BROADCAST_VIEW_CAPACITY: usize = 256;

/// `EXTENSION_HOST_STATES` in `control.ts`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ExtensionHostState {
    Starting,
    Running,
    Restarting,
    Stopped,
}

impl ExtensionHostState {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Starting => "starting",
            Self::Running => "running",
            Self::Restarting => "restarting",
            Self::Stopped => "stopped",
        }
    }
}

/// `extensionHostStatusSchema` in `control.ts`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExtensionHostStatus {
    pub state: ExtensionHostState,
    pub gen: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

impl Default for ExtensionHostStatus {
    fn default() -> Self {
        Self {
            state: ExtensionHostState::Stopped,
            gen: 0,
            reason: None,
        }
    }
}

pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0)
}

#[derive(Debug, Clone)]
struct ContributionSnapshotState {
    gen: u64,
    rev: u64,
    extensions: Vec<Json>,
    values: Map<String, Json>,
}

#[derive(Debug, Default)]
struct ContributionStore {
    current: Option<ContributionSnapshotState>,
}

impl ContributionStore {
    fn to_snapshot(&self) -> Option<Json> {
        let current = self.current.as_ref()?;
        Some(json!({
            "kind": "snapshot",
            "gen": current.gen,
            "rev": current.rev,
            "extensions": current.extensions,
            "values": current.values,
        }))
    }

    /// Applies a contribution message using the vendor merge rules
    /// (`applyContributionMessage` in `contributions.ts`). Returns whether the
    /// message was accepted (newer than the current state); malformed messages
    /// return an error.
    fn apply(&mut self, message: &Json) -> Result<bool, String> {
        let object = message
            .as_object()
            .ok_or_else(|| "contribution message must be an object".to_owned())?;
        let kind = object
            .get("kind")
            .and_then(Json::as_str)
            .ok_or_else(|| "contribution message.kind must be a string".to_owned())?;
        match kind {
            "snapshot" => {
                let gen = require_u64(object, "gen")?;
                let rev = require_u64(object, "rev")?;
                let extensions = object
                    .get("extensions")
                    .and_then(Json::as_array)
                    .ok_or_else(|| "snapshot.extensions must be an array".to_owned())?;
                for entry in extensions {
                    let entry_object = entry
                        .as_object()
                        .ok_or_else(|| "snapshot.extensions entries must be objects".to_owned())?;
                    if entry_object
                        .get("pluginId")
                        .and_then(Json::as_str)
                        .map(str::is_empty)
                        .unwrap_or(true)
                    {
                        return Err("snapshot extension entry needs pluginId".to_owned());
                    }
                    if !entry_object
                        .get("state")
                        .and_then(Json::as_str)
                        .map(|state| {
                            matches!(state, "resolved" | "activating" | "active" | "failed")
                        })
                        .unwrap_or(false)
                    {
                        return Err("snapshot extension entry has invalid state".to_owned());
                    }
                }
                let values = object
                    .get("values")
                    .and_then(Json::as_object)
                    .ok_or_else(|| "snapshot.values must be an object".to_owned())?;
                for (item_id, scopes) in values {
                    if item_id.is_empty() || !scopes.is_object() {
                        return Err("snapshot.values entries must be scope objects".to_owned());
                    }
                    if let Some(scopes) = scopes.as_object() {
                        for (scope_key, value) in scopes {
                            if scope_key.is_empty() || !value.is_object() {
                                return Err(
                                    "snapshot.values scope entries must be objects".to_owned()
                                );
                            }
                        }
                    }
                }
                let next = ContributionSnapshotState {
                    gen,
                    rev,
                    extensions: extensions.clone(),
                    values: values.clone(),
                };
                let accept = match &self.current {
                    None => true,
                    Some(current) => {
                        next.gen > current.gen
                            || (next.gen == current.gen && next.rev > current.rev)
                    }
                };
                if accept {
                    self.current = Some(next);
                }
                Ok(accept)
            }
            "delta" => {
                let gen = require_u64(object, "gen")?;
                let rev = require_u64(object, "rev")?;
                let item_id = require_non_empty_string(object, "itemId")?;
                let scope_key = require_non_empty_string(object, "scopeKey")?;
                let value = object
                    .get("value")
                    .ok_or_else(|| "delta.value is required".to_owned())?;
                if !value.is_null() && !value.is_object() {
                    return Err("delta.value must be an object or null".to_owned());
                }
                let Some(current) = self.current.as_mut() else {
                    return Ok(false);
                };
                if current.gen != gen || rev <= current.rev {
                    return Ok(false);
                }
                current.rev = rev;
                if value.is_null() {
                    if let Some(Json::Object(scopes)) = current.values.get_mut(item_id) {
                        scopes.remove(scope_key);
                        if scopes.is_empty() {
                            current.values.remove(item_id);
                        }
                    }
                } else {
                    let scopes = current
                        .values
                        .entry(item_id.to_owned())
                        .or_insert_with(|| Json::Object(Map::new()));
                    if let Some(scopes) = scopes.as_object_mut() {
                        scopes.insert(scope_key.to_owned(), value.clone());
                    }
                }
                Ok(true)
            }
            other => Err(format!("unknown contribution message kind: {other}")),
        }
    }

    /// Replaces the contribution table with an empty snapshot of the same
    /// generation, returning the clearing snapshot when there was a table.
    fn clear(&mut self) -> Option<Json> {
        let current = self.current.as_mut()?;
        current.rev += 1;
        current.extensions.clear();
        current.values.clear();
        self.to_snapshot()
    }
}

fn require_u64(object: &Map<String, Json>, key: &str) -> Result<u64, String> {
    object
        .get(key)
        .and_then(Json::as_u64)
        .ok_or_else(|| format!("{key} must be a non-negative integer"))
}

fn require_non_empty_string<'a>(
    object: &'a Map<String, Json>,
    key: &str,
) -> Result<&'a str, String> {
    object
        .get(key)
        .and_then(Json::as_str)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| format!("{key} must be a non-empty string"))
}

/// Validates a `ViewNotification` (`{instanceId, method, params?}`).
pub fn validate_view_notification(payload: &Json) -> Result<(), String> {
    let object = payload
        .as_object()
        .ok_or_else(|| "view notification must be an object".to_owned())?;
    for key in object.keys() {
        if !matches!(key.as_str(), "instanceId" | "method" | "params") {
            return Err(format!("view notification unknown field: {key}"));
        }
    }
    if object
        .get("instanceId")
        .and_then(Json::as_str)
        .map(str::is_empty)
        .unwrap_or(true)
    {
        return Err("view notification.instanceId must be a non-empty string".to_owned());
    }
    if object
        .get("method")
        .and_then(Json::as_str)
        .map(str::is_empty)
        .unwrap_or(true)
    {
        return Err("view notification.method must be a non-empty string".to_owned());
    }
    if let Some(params) = object.get("params") {
        if !params.is_object() {
            return Err("view notification.params must be an object".to_owned());
        }
    }
    Ok(())
}

/// State shared between the actor task and the public handle.
pub struct Shared {
    status: Mutex<ExtensionHostStatus>,
    logs: Mutex<LogStore>,
    contributions: Mutex<ContributionStore>,
    status_tx: broadcast::Sender<ExtensionHostStatus>,
    logs_tx: broadcast::Sender<ExtensionLogEntry>,
    contributions_tx: broadcast::Sender<Json>,
    view_tx: broadcast::Sender<Json>,
}

impl Shared {
    pub fn new() -> Self {
        let (status_tx, _) = broadcast::channel(BROADCAST_STATUS_CAPACITY);
        let (logs_tx, _) = broadcast::channel(BROADCAST_LOG_CAPACITY);
        let (contributions_tx, _) = broadcast::channel(BROADCAST_CONTRIBUTIONS_CAPACITY);
        let (view_tx, _) = broadcast::channel(BROADCAST_VIEW_CAPACITY);
        Self {
            status: Mutex::new(ExtensionHostStatus::default()),
            logs: Mutex::new(LogStore::new(EXTENSION_LOG_BUFFER_LIMIT)),
            contributions: Mutex::new(ContributionStore::default()),
            status_tx,
            logs_tx,
            contributions_tx,
            view_tx,
        }
    }

    pub fn current_status(&self) -> ExtensionHostStatus {
        self.status
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    pub fn set_status(&self, status: ExtensionHostStatus) {
        *self
            .status
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = status.clone();
        let _ = self.status_tx.send(status);
    }

    pub fn push_log(
        &self,
        level: ExtensionLogLevel,
        gen: u64,
        plugin_id: Option<&str>,
        message: &str,
    ) -> ExtensionLogEntry {
        let entry = self
            .logs
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push(level, gen, plugin_id, message, now_ms());
        let _ = self.logs_tx.send(entry.clone());
        entry
    }

    pub fn logs_snapshot(&self, since_seq: Option<u64>) -> ExtensionLogsSnapshot {
        self.logs
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .snapshot(since_seq)
    }

    pub fn apply_contribution_message(&self, message: &Json) -> Result<bool, String> {
        let accepted = {
            let mut store = self
                .contributions
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            store.apply(message)?
        };
        if accepted {
            let _ = self.contributions_tx.send(message.clone());
        }
        Ok(accepted)
    }

    pub fn clear_contributions(&self) {
        let cleared = {
            let mut store = self
                .contributions
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            store.clear()
        };
        if let Some(snapshot) = cleared {
            let _ = self.contributions_tx.send(snapshot);
        }
    }

    pub fn contribution_snapshot(&self) -> Option<Json> {
        self.contributions
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .to_snapshot()
    }

    pub fn broadcast_view_notification(&self, payload: Json) {
        let _ = self.view_tx.send(payload);
    }

    pub fn subscribe_status(&self) -> broadcast::Receiver<ExtensionHostStatus> {
        self.status_tx.subscribe()
    }

    pub fn subscribe_logs(&self) -> broadcast::Receiver<ExtensionLogEntry> {
        self.logs_tx.subscribe()
    }

    pub fn subscribe_contributions(&self) -> broadcast::Receiver<Json> {
        self.contributions_tx.subscribe()
    }

    pub fn subscribe_view_notifications(&self) -> broadcast::Receiver<Json> {
        self.view_tx.subscribe()
    }
}

impl Default for Shared {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn contributions_merge_snapshot_and_delta_like_vendor() {
        let shared = Shared::new();
        assert!(shared.contribution_snapshot().is_none());

        let snapshot = json!({
            "kind": "snapshot",
            "gen": 1,
            "rev": 2,
            "extensions": [{ "pluginId": "demo", "state": "resolved" }],
            "values": {}
        });
        assert!(shared.apply_contribution_message(&snapshot).unwrap());
        // Stale snapshot is ignored.
        assert!(!shared.apply_contribution_message(&snapshot).unwrap());

        let delta = json!({
            "kind": "delta",
            "gen": 1,
            "rev": 3,
            "itemId": "demo/status",
            "scopeKey": "app",
            "value": { "text": "ready" }
        });
        assert!(shared.apply_contribution_message(&delta).unwrap());
        let current = shared.contribution_snapshot().unwrap();
        assert_eq!(current["rev"], 3);
        assert_eq!(current["values"]["demo/status"]["app"]["text"], "ready");

        // Delta without matching gen is dropped.
        let other_gen = json!({
            "kind": "delta", "gen": 2, "rev": 4,
            "itemId": "demo/status", "scopeKey": "app", "value": { "text": "x" }
        });
        assert!(!shared.apply_contribution_message(&other_gen).unwrap());

        // Removing the last scope removes the item entry.
        let clear = json!({
            "kind": "delta", "gen": 1, "rev": 4,
            "itemId": "demo/status", "scopeKey": "app", "value": null
        });
        assert!(shared.apply_contribution_message(&clear).unwrap());
        let current = shared.contribution_snapshot().unwrap();
        assert!(current["values"].as_object().unwrap().is_empty());

        // Malformed messages are rejected explicitly.
        assert!(shared
            .apply_contribution_message(&json!({ "kind": "snapshot" }))
            .is_err());
        assert!(shared
            .apply_contribution_message(
                &json!({ "kind": "delta", "gen": 1, "rev": 5, "itemId": "" })
            )
            .is_err());
    }

    #[test]
    fn clearing_contributions_keeps_revision_monotonic() {
        let shared = Shared::new();
        let snapshot = json!({
            "kind": "snapshot", "gen": 2, "rev": 1,
            "extensions": [{ "pluginId": "demo", "state": "active" }],
            "values": { "demo/status": { "app": { "text": "ok" } } }
        });
        assert!(shared.apply_contribution_message(&snapshot).unwrap());
        shared.clear_contributions();
        let cleared = shared.contribution_snapshot().unwrap();
        assert_eq!(cleared["gen"], 2);
        assert_eq!(cleared["rev"], 2);
        assert_eq!(cleared["extensions"], json!([]));
        assert!(cleared["values"].as_object().unwrap().is_empty());
        // A new generation can replace the cleared snapshot.
        let next = json!({
            "kind": "snapshot", "gen": 3, "rev": 1,
            "extensions": [{ "pluginId": "demo", "state": "active" }],
            "values": {}
        });
        assert!(shared.apply_contribution_message(&next).unwrap());
    }

    #[test]
    fn view_notification_validation() {
        assert!(validate_view_notification(&json!({
            "instanceId": "v1", "method": "notifications/resources/updated", "params": { "uri": "ui://x/y" }
        }))
        .is_ok());
        assert!(validate_view_notification(&json!({ "instanceId": "", "method": "m" })).is_err());
        assert!(validate_view_notification(&json!({ "instanceId": "v1" })).is_err());
        assert!(validate_view_notification(
            &json!({ "instanceId": "v1", "method": "m", "params": 1 })
        )
        .is_err());
    }
}
