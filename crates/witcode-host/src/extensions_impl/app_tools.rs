//! Host `plugin-ui-app-tools` backend (G3).
//!
//! Connects [`PluginUiAppToolsService`] to the host runtime:
//!
//! - `apply_tools` stores the exposed App-Provided tool definitions per session
//!   (whole replacement, invalid/conflicting names filtered, closed sessions
//!   return `None` so the service clears the session and cancels pending calls);
//! - `publish_call` forwards pending/cancelled calls to the renderer through
//!   live-only V4 `plugin_ui_app_tool_call_requested` events, which the V4
//!   projection turns into `pluginUi.appToolCall` deltas.
//!
//! Everything is fail-closed: invalid definitions are dropped, closed sessions
//! receive `None`, and publishing never fabricates an event for a session that
//! does not exist in the V4 runtime.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};

use serde_json::json;
use tokio::sync::mpsc;
use witcode_plugin_ui::util::build_mcp_apps_app_tool_model_name;
use witcode_plugin_ui::{
    McpAppProvidedToolDefinition, McpAppsAppToolCallRequest, PluginUiAppToolCallTarget,
    PluginUiAppToolsBackend,
};
use witcode_v4::projection::SessionEvent as V4SessionEvent;
use witcode_v4::runtime::InMemoryRuntime;

/// Forwards a pending/cancelled app-tool call to the session's live stream.
pub trait AppToolCallPublisher: Send + Sync {
    fn publish(
        &self,
        session_id: &str,
        target: &PluginUiAppToolCallTarget,
        call: &McpAppsAppToolCallRequest,
    );

    /// Number of publish attempts that could not be delivered (diagnostics /
    /// tests). Default: 0 (fake publishers).
    fn warnings(&self) -> u64 {
        0
    }
}

struct PublishJob {
    session_id: String,
    target: PluginUiAppToolCallTarget,
    call: McpAppsAppToolCallRequest,
}

/// Production publisher: ingests live-only
/// `plugin_ui_app_tool_call_requested` V4 events into the shared runtime.
///
/// Publishes are enqueued onto a single FIFO worker created on first use from
/// the current Tokio runtime, so events are ingested strictly in call order
/// (a cancelled event can never overtake its initial request event). Delivery
/// failures and shutdown-time enqueue failures are counted and logged.
pub struct V4AppToolCallPublisher {
    v4: Arc<InMemoryRuntime>,
    jobs: Mutex<Option<mpsc::UnboundedSender<PublishJob>>>,
    enqueued: Arc<AtomicU64>,
    processed: Arc<AtomicU64>,
    warnings: Arc<AtomicU64>,
}

impl std::fmt::Debug for V4AppToolCallPublisher {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("V4AppToolCallPublisher")
            .field("enqueued", &self.enqueued.load(Ordering::Relaxed))
            .field("processed", &self.processed.load(Ordering::Relaxed))
            .field("pending", &self.pending_count())
            .field("warnings", &self.warnings.load(Ordering::Relaxed))
            .finish()
    }
}

impl V4AppToolCallPublisher {
    pub fn new(v4: Arc<InMemoryRuntime>) -> Self {
        Self {
            v4,
            jobs: Mutex::new(None),
            enqueued: Arc::new(AtomicU64::new(0)),
            processed: Arc::new(AtomicU64::new(0)),
            warnings: Arc::new(AtomicU64::new(0)),
        }
    }

    pub fn warning_count(&self) -> u64 {
        self.warnings.load(Ordering::Relaxed)
    }

    pub fn enqueued_count(&self) -> u64 {
        self.enqueued.load(Ordering::Relaxed)
    }

    pub fn processed_count(&self) -> u64 {
        self.processed.load(Ordering::Relaxed)
    }

    pub fn pending_count(&self) -> u64 {
        self.enqueued
            .load(Ordering::Relaxed)
            .saturating_sub(self.processed.load(Ordering::Relaxed))
    }

    fn record_warning(&self, session_id: &str, reason: &str) {
        self.warnings.fetch_add(1, Ordering::Relaxed);
        tracing::warn!(
            session_id,
            reason,
            "plugin-ui app tool call event was not published"
        );
    }

    fn worker_sender(&self) -> Option<mpsc::UnboundedSender<PublishJob>> {
        let mut guard = self.jobs.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(sender) = guard.as_ref() {
            return Some(sender.clone());
        }
        let handle = tokio::runtime::Handle::try_current().ok()?;
        let (sender, mut receiver) = mpsc::unbounded_channel::<PublishJob>();
        let v4 = Arc::clone(&self.v4);
        let warnings = Arc::clone(&self.warnings);
        let processed = Arc::clone(&self.processed);
        handle.spawn(async move {
            while let Some(job) = receiver.recv().await {
                publish_job(&v4, &warnings, job).await;
                processed.fetch_add(1, Ordering::Relaxed);
            }
        });
        *guard = Some(sender.clone());
        Some(sender)
    }
}

async fn publish_job(v4: &InMemoryRuntime, warnings: &AtomicU64, job: PublishJob) {
    let PublishJob {
        session_id,
        target,
        call,
    } = job;
    let Some(snapshot) = v4.snapshot(&session_id).await else {
        warnings.fetch_add(1, Ordering::Relaxed);
        tracing::warn!(
            session_id = %session_id,
            "plugin-ui app tool call event was not published: session snapshot unavailable"
        );
        return;
    };
    let event_json = json!({
        "id": format!("evt-plugin-ui-{}", uuid::Uuid::new_v4().simple()),
        "sessionId": session_id,
        "type": "plugin_ui_app_tool_call_requested",
        "timestamp": chrono::Utc::now().timestamp_millis(),
        "traceId": "",
        "sequenceNumber": snapshot.seq + 1,
        "payload": build_app_tool_call_payload(&target, &call),
    });
    let event = match serde_json::from_value::<V4SessionEvent>(event_json) {
        Ok(event) => event,
        Err(error) => {
            warnings.fetch_add(1, Ordering::Relaxed);
            tracing::warn!(
                session_id = %session_id,
                %error,
                "plugin-ui app tool call event encoding failed"
            );
            return;
        }
    };
    if let Err(error) = v4.ingest_event(event).await {
        warnings.fetch_add(1, Ordering::Relaxed);
        tracing::warn!(
            session_id = %session_id,
            %error,
            "plugin-ui app tool call event ingestion failed"
        );
    }
}

impl AppToolCallPublisher for V4AppToolCallPublisher {
    fn publish(
        &self,
        session_id: &str,
        target: &PluginUiAppToolCallTarget,
        call: &McpAppsAppToolCallRequest,
    ) {
        let Some(sender) = self.worker_sender() else {
            self.record_warning(session_id, "no tokio runtime");
            return;
        };
        let job = PublishJob {
            session_id: session_id.to_string(),
            target: target.clone(),
            call: call.clone(),
        };
        if sender.send(job).is_err() {
            // Worker already exited (e.g. runtime shutdown); clear the stale
            // sender so a later publish can attempt a fresh worker.
            let mut guard = self.jobs.lock().unwrap_or_else(|e| e.into_inner());
            *guard = None;
            drop(guard);
            self.record_warning(session_id, "publish queue closed");
            return;
        }
        self.enqueued.fetch_add(1, Ordering::Relaxed);
    }

    fn warnings(&self) -> u64 {
        self.warning_count()
    }
}

/// Builds the `plugin_ui_app_tool_call_requested` payload matching
/// `witcode-v4::projection::on_plugin_ui_event` (`PluginUiAppToolCall` delta).
pub fn build_app_tool_call_payload(
    target: &PluginUiAppToolCallTarget,
    call: &McpAppsAppToolCallRequest,
) -> serde_json::Value {
    json!({
        "pluginId": target.plugin_id,
        "serverName": target.server_name,
        "subscribers": [{
            "scopeId": target.instance.scope_id,
            "generation": target.instance.generation,
            "instance": {
                "runtimeId": target.credential.runtime_id,
                "generation": target.credential.generation,
                "appIdentity": target.credential.app_identity,
                "token": target.credential.token,
            }
        }],
        "callId": call.call_id,
        "toolName": call.tool_name,
        "arguments": call.arguments,
        "activity": call.activity,
        "cancelled": call.cancelled,
    })
}

/// Session-scoped reserved-name lookup used by `apply_tools` (backed by
/// built-ins + the workspace's live MCP tool names).
pub type SessionReservedToolNamesFn = Arc<dyn Fn(&str) -> HashSet<String> + Send + Sync>;

/// Host `PluginUiAppToolsBackend` implementation: per-session exposed app tool
/// definitions + delivery to the live stream.
pub struct HostPluginUiAppToolsBackend {
    definitions: RwLock<HashMap<String, Vec<McpAppProvidedToolDefinition>>>,
    sessions_alive: Arc<dyn Fn(&str) -> bool + Send + Sync>,
    publisher: Arc<dyn AppToolCallPublisher>,
    reserved_tool_names: SessionReservedToolNamesFn,
}

impl std::fmt::Debug for HostPluginUiAppToolsBackend {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let sessions = self
            .definitions
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .len();
        formatter
            .debug_struct("HostPluginUiAppToolsBackend")
            .field("sessions", &sessions)
            .field("warnings", &self.publisher.warnings())
            .finish()
    }
}

impl HostPluginUiAppToolsBackend {
    pub fn new(
        sessions_alive: Arc<dyn Fn(&str) -> bool + Send + Sync>,
        publisher: Arc<dyn AppToolCallPublisher>,
        reserved_tool_names: Arc<dyn Fn() -> HashSet<String> + Send + Sync>,
    ) -> Arc<Self> {
        let session_reserved = Arc::new(move |_session_id: &str| reserved_tool_names());
        Self::new_with_session_reserved(sessions_alive, publisher, session_reserved)
    }

    /// Like [`Self::new`] but the reserved-name set may depend on the session
    /// (for example the live MCP tool names shadowing app tools in that
    /// session's workspace). `apply_tools` filters against these names so the
    /// returned `applied` list always equals the definitions actually exposed.
    pub fn new_with_session_reserved(
        sessions_alive: Arc<dyn Fn(&str) -> bool + Send + Sync>,
        publisher: Arc<dyn AppToolCallPublisher>,
        reserved_tool_names: SessionReservedToolNamesFn,
    ) -> Arc<Self> {
        Arc::new(Self {
            definitions: RwLock::new(HashMap::new()),
            sessions_alive,
            publisher,
            reserved_tool_names,
        })
    }

    /// Whether `session_id` is considered alive by the shared liveness check.
    pub fn is_session_alive(&self, session_id: &str) -> bool {
        (self.sessions_alive)(session_id)
    }

    /// Snapshot of the definitions currently exposed to the model for a
    /// session. A closed session exposes nothing even if its definitions were
    /// not cleared yet.
    pub fn definitions_for(&self, session_id: &str) -> Vec<McpAppProvidedToolDefinition> {
        if !self.is_session_alive(session_id) {
            return Vec::new();
        }
        self.definitions
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(session_id)
            .cloned()
            .unwrap_or_default()
    }

    pub fn definition_for(
        &self,
        session_id: &str,
        model_name: &str,
    ) -> Option<McpAppProvidedToolDefinition> {
        if !self.is_session_alive(session_id) {
            return None;
        }
        self.definitions
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(session_id)?
            .iter()
            .find(|definition| definition.model_name == model_name)
            .cloned()
    }

    /// Removes all definitions for a closed/released session.
    pub fn clear_session(&self, session_id: &str) {
        self.definitions
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(session_id);
    }

    pub fn publisher(&self) -> &Arc<dyn AppToolCallPublisher> {
        &self.publisher
    }

    /// Whether this backend still exposes definitions for `session_id`.
    pub fn has_session(&self, session_id: &str) -> bool {
        self.definitions
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .contains_key(session_id)
    }
}

impl PluginUiAppToolsBackend for HostPluginUiAppToolsBackend {
    fn apply_tools(
        &self,
        session_id: &str,
        definitions: &[McpAppProvidedToolDefinition],
    ) -> Option<Vec<String>> {
        if !(self.sessions_alive)(session_id) {
            self.clear_session(session_id);
            return None;
        }
        let reserved = (self.reserved_tool_names)(session_id);
        let mut applied = Vec::new();
        let mut stored = Vec::new();
        let mut seen = HashSet::new();
        for definition in definitions {
            if !is_valid_app_tool_definition(definition) {
                continue;
            }
            if reserved.contains(&definition.model_name) {
                continue;
            }
            // Keep the first definition for a model name (same name cannot be
            // exposed twice).
            if !seen.insert(definition.model_name.clone()) {
                continue;
            }
            applied.push(definition.model_name.clone());
            stored.push(definition.clone());
        }
        self.definitions
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(session_id.to_string(), stored);
        Some(applied)
    }

    fn publish_call(
        &self,
        session_id: &str,
        target: &PluginUiAppToolCallTarget,
        call: &McpAppsAppToolCallRequest,
    ) {
        self.publisher.publish(session_id, target, call);
    }
}

/// Validates a definition delivered by the service: the model name must be the
/// canonical `app__<sanitized-server>__<sanitized-tool>` form of its own
/// server/tool fields, and identity fields must be non-empty/sane.
pub fn is_valid_app_tool_definition(definition: &McpAppProvidedToolDefinition) -> bool {
    if !is_valid_identifier(&definition.plugin_id)
        || !is_valid_identifier(&definition.scope_id)
        || !is_valid_identifier(&definition.server_name)
        || !is_valid_identifier(&definition.tool_name)
        || !is_valid_identifier(&definition.model_name)
    {
        return false;
    }
    if definition.generation < 0 || definition.model_name.chars().count() > 128 {
        return false;
    }
    if !definition.model_name.starts_with("app__") {
        return false;
    }
    build_mcp_apps_app_tool_model_name(&definition.server_name, &definition.tool_name)
        == definition.model_name
}

fn is_valid_identifier(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 512
        && !value
            .chars()
            .any(|character| character.is_control() || character == '\0')
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Map;
    use std::sync::Mutex;
    use witcode_plugin_ui::McpAppInstance;

    #[derive(Default)]
    struct RecordingPublisher {
        calls: Mutex<Vec<(String, PluginUiAppToolCallTarget, McpAppsAppToolCallRequest)>>,
    }

    impl AppToolCallPublisher for RecordingPublisher {
        fn publish(
            &self,
            session_id: &str,
            target: &PluginUiAppToolCallTarget,
            call: &McpAppsAppToolCallRequest,
        ) {
            self.calls
                .lock()
                .unwrap()
                .push((session_id.to_string(), target.clone(), call.clone()));
        }
    }

    fn definition(model_name: &str, server: &str, tool: &str) -> McpAppProvidedToolDefinition {
        McpAppProvidedToolDefinition {
            model_name: model_name.to_string(),
            server_name: server.to_string(),
            plugin_id: "plugin-1".to_string(),
            scope_id: "scope-1".to_string(),
            generation: 1,
            tool_name: tool.to_string(),
            title: Some("Tool".to_string()),
            description: Some("Does things".to_string()),
            input_schema: Map::new(),
            output_schema: None,
            read_only_hint: None,
            destructive_hint: None,
            idempotent_hint: None,
        }
    }

    #[test]
    fn apply_replaces_filters_and_returns_none_for_dead_session() {
        let alive = Arc::new(Mutex::new(true));
        let alive_flag = Arc::clone(&alive);
        let publisher = Arc::new(RecordingPublisher::default());
        let reserved: Arc<dyn Fn() -> HashSet<String> + Send + Sync> =
            Arc::new(|| HashSet::from(["app__reserved__tool".to_string()]));
        let backend = HostPluginUiAppToolsBackend::new(
            Arc::new(move |_| *alive_flag.lock().unwrap()),
            publisher.clone(),
            reserved,
        );
        let first = definition("app__srv__a", "srv", "a");
        let invalid_name = definition("not_app__srv__b", "srv", "b");
        let mismatched = definition("app__srv__c", "srv", "other");
        let reserved_conflict = definition("app__reserved__tool", "reserved", "tool");
        let second = definition("app__srv__b", "srv", "b");
        let applied = backend
            .apply_tools(
                "s-1",
                &[first.clone(), invalid_name, mismatched, reserved_conflict],
            )
            .expect("alive session");
        assert_eq!(applied, vec!["app__srv__a".to_string()]);
        assert_eq!(backend.definitions_for("s-1"), vec![first]);
        // Whole replacement.
        let applied = backend
            .apply_tools("s-1", std::slice::from_ref(&second))
            .expect("alive session");
        assert_eq!(applied, vec!["app__srv__b".to_string()]);
        assert_eq!(backend.definitions_for("s-1"), vec![second]);
        // Non-existent / closed session -> None and definitions cleared.
        *alive.lock().unwrap() = false;
        assert!(backend.apply_tools("s-1", &[]).is_none());
        assert!(backend.definitions_for("s-1").is_empty());
        assert!(backend.apply_tools("new-session", &[]).is_none());

        // publish_call forwards to the publisher.
        let target = PluginUiAppToolCallTarget {
            plugin_id: "plugin-1".into(),
            server_name: "srv".into(),
            instance: witcode_plugin_ui::PluginUiAppToolInstance {
                scope_id: "scope-1".into(),
                generation: 1,
            },
            credential: McpAppInstance {
                runtime_id: "rt-1".into(),
                generation: 1,
                app_identity: "a".repeat(64),
                token: "token".into(),
            },
        };
        let call = McpAppsAppToolCallRequest {
            activity: None,
            cancelled: Some(true),
            call_id: "call-1".into(),
            tool_name: "tool".into(),
            arguments: Map::new(),
        };
        backend.publish_call("s-1", &target, &call);
        let calls = publisher.calls.lock().unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].0, "s-1");
        assert_eq!(calls[0].1, target);
        assert_eq!(calls[0].2, call);
    }

    #[test]
    fn poisoned_definitions_lock_recovers_instead_of_silently_skipping() {
        let backend = HostPluginUiAppToolsBackend::new(
            Arc::new(|_| true),
            Arc::new(RecordingPublisher::default()),
            Arc::new(HashSet::new),
        );
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = backend.definitions.write().unwrap();
            panic!("poison definitions lock");
        }));
        assert!(result.is_err());
        assert!(backend.definitions_for("s-1").is_empty());
        let def = definition("app__srv__ok", "srv", "ok");
        let applied = backend
            .apply_tools("s-1", std::slice::from_ref(&def))
            .expect("alive session");
        assert_eq!(applied, vec!["app__srv__ok".to_string()]);
        assert_eq!(backend.definitions_for("s-1"), vec![def.clone()]);
        assert_eq!(
            backend.definition_for("s-1", "app__srv__ok"),
            Some(def.clone())
        );
        assert!(backend.has_session("s-1"));
        backend.clear_session("s-1");
        assert!(!backend.has_session("s-1"));
        assert!(backend.definitions_for("s-1").is_empty());
    }

    #[test]
    fn applied_list_matches_exposed_definitions_when_reserved_names_conflict() {
        let reserved: SessionReservedToolNamesFn = Arc::new(|session| {
            if session == "s-1" {
                HashSet::from(["app__srv__blocked".to_string()])
            } else {
                HashSet::new()
            }
        });
        let backend = HostPluginUiAppToolsBackend::new_with_session_reserved(
            Arc::new(|_| true),
            Arc::new(RecordingPublisher::default()),
            reserved,
        );
        let ok = definition("app__srv__ok", "srv", "ok");
        let blocked = definition("app__srv__blocked", "srv", "blocked");
        // A canonical app name cannot collide with MCP's `mcp__` prefix today,
        // but the backend must still keep `applied` equal to what is stored /
        // exposed when any reserved source reports a conflicting name.
        let applied = backend
            .apply_tools("s-1", &[ok.clone(), blocked.clone()])
            .expect("alive");
        assert_eq!(applied, vec!["app__srv__ok".to_string()]);
        let exposed: Vec<String> = backend
            .definitions_for("s-1")
            .into_iter()
            .map(|definition| definition.model_name)
            .collect();
        assert_eq!(applied, exposed);

        // The session-scoped filter does not leak to other sessions.
        let other_applied = backend.apply_tools("s-2", &[ok, blocked]).expect("alive");
        assert!(!backend.definitions_for("s-2").is_empty());
        assert_eq!(
            other_applied,
            backend
                .definitions_for("s-2")
                .into_iter()
                .map(|definition| definition.model_name)
                .collect::<Vec<_>>()
        );
    }
}
