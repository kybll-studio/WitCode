//! `plugin-ui-app-tools` service.
//!
//! Ports the agent-side App-Provided Tools state machine
//! (`packages/bootstrap/src/mcp-ui/appTools.ts`)
//! together with the host passthrough service
//! (`packages/services/src/plugin-ui-bridge/pluginUiAppToolsService.ts`).
//!
//! The registry is the single owner of:
//! - per-instance registered tools (`registerAppTools` / `unregisterAppTools`),
//! - the exposed model tool set (latest instance per server, `app__<server>__<tool>`),
//! - pending calls and their claim / resolve / timeout lifecycle.
//!
//! Optional [`PluginUiAppToolsBackend`] hooks synchronize exposed definitions
//! into the session runtime and publish mailbox call requests to the renderer.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value as Json};
use tokio::sync::oneshot;
use tokio::task::JoinHandle;
use uuid::Uuid;
use witcode_rpc::{CancellationToken, Error};

use crate::error::plain;
use crate::model::*;
use crate::util::{build_mcp_apps_app_tool_model_name, json_compact_bytes};

/// Observable tool definition applied to a session runtime (upstream
/// `McpAppProvidedToolDefinition`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McpAppProvidedToolDefinition {
    pub model_name: String,
    pub server_name: String,
    pub plugin_id: String,
    pub scope_id: String,
    pub generation: i64,
    pub tool_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    pub input_schema: Map<String, Json>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_schema: Option<Map<String, Json>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub read_only_hint: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub destructive_hint: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idempotent_hint: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PluginUiAppToolInstance {
    pub scope_id: String,
    pub generation: i64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PluginUiAppToolCallTarget {
    pub plugin_id: String,
    pub server_name: String,
    pub instance: PluginUiAppToolInstance,
    pub credential: McpAppInstance,
}

/// Injectable session-runtime / renderer hooks.
pub trait PluginUiAppToolsBackend: Send + Sync {
    /// Applies the exposed tool set for a session (whole replacement).
    /// Returning `None` means the session runtime is gone / closed, in which
    /// case the registry clears the session (upstream `applyTools === null`).
    fn apply_tools(
        &self,
        _session_id: &str,
        definitions: &[McpAppProvidedToolDefinition],
    ) -> Option<Vec<String>> {
        Some(
            definitions
                .iter()
                .map(|definition| definition.model_name.clone())
                .collect(),
        )
    }

    /// Publishes a pending call / cancellation to the instance mailbox.
    fn publish_call(
        &self,
        _session_id: &str,
        _target: &PluginUiAppToolCallTarget,
        _call: &McpAppsAppToolCallRequest,
    ) {
    }
}

/// Options for [`PluginUiAppToolsService`].
#[derive(Clone)]
pub struct PluginUiAppToolsOptions {
    pub backend: Option<Arc<dyn PluginUiAppToolsBackend>>,
    pub claim_timeout: Duration,
    pub call_timeout: Duration,
}

impl Default for PluginUiAppToolsOptions {
    fn default() -> Self {
        Self {
            backend: None,
            claim_timeout: Duration::from_millis(MCP_APPS_APP_TOOL_CLAIM_TIMEOUT_MS),
            call_timeout: Duration::from_millis(MCP_APPS_APP_TOOL_CALL_TIMEOUT_MS),
        }
    }
}

impl std::fmt::Debug for PluginUiAppToolsOptions {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("PluginUiAppToolsOptions")
            .field("backend", &self.backend.as_ref().map(|_| "<backend>"))
            .field("claim_timeout", &self.claim_timeout)
            .field("call_timeout", &self.call_timeout)
            .finish()
    }
}

/// Host-side request to execute an exposed App-Provided Tool (what the model
/// runtime calls when the model invokes `app__<server>__<tool>`).
#[derive(Debug, Clone)]
pub struct AppToolInvocation {
    pub session_id: String,
    pub server_name: String,
    pub scope_id: String,
    pub generation: i64,
    pub tool_name: String,
    pub arguments: Map<String, Json>,
}

/// A pending call created by [`PluginUiAppToolsService::enqueue_tool_call`].
pub struct EnqueuedAppToolCall {
    pub call_id: String,
    pub completion: oneshot::Receiver<Result<McpAppsAppToolCallResult, Error>>,
}

struct InstanceRecord {
    credential: McpAppInstance,
    instance: PluginUiAppToolInstance,
    plugin_id: String,
    server_name: String,
    seq: u64,
    tools: Vec<McpAppsAppToolDescriptor>,
}

struct PendingCall {
    instance_key: String,
    tool_name: String,
    claimed: bool,
    target: PluginUiAppToolCallTarget,
    completion: Option<oneshot::Sender<Result<McpAppsAppToolCallResult, Error>>>,
    claim_timer: Option<JoinHandle<()>>,
    call_timer: Option<JoinHandle<()>>,
}

impl PendingCall {
    fn abort_timers(&mut self) {
        if let Some(timer) = self.claim_timer.take() {
            timer.abort();
        }
        if let Some(timer) = self.call_timer.take() {
            timer.abort();
        }
    }
}

#[derive(Default)]
struct SessionState {
    instances: HashMap<String, InstanceRecord>,
    next_seq: u64,
    pending: HashMap<String, PendingCall>,
}

#[derive(Default)]
struct RegistryState {
    sessions: HashMap<String, SessionState>,
}

enum SettleOutcome {
    Result(McpAppsAppToolCallResult),
    Error(Error),
}

struct SettledPending {
    session_id: String,
    call_id: String,
    target: PluginUiAppToolCallTarget,
    tool_name: String,
    publish_cancelled: bool,
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn instance_key(scope_id: &str, generation: i64) -> String {
    format!("{scope_id}|{generation}")
}

fn locale_compare(left: &str, right: &str) -> std::cmp::Ordering {
    left.to_lowercase()
        .cmp(&right.to_lowercase())
        .then_with(|| left.cmp(right))
}

fn check_binding(
    scope: &PluginUiPluginScope,
    scope_id: &str,
    generation: i64,
    registration: bool,
) -> Result<(), Error> {
    if scope_id != scope.instance.token || generation != scope.instance.generation {
        return Err(plain(if registration {
            "Invalid MCP App registration binding"
        } else {
            "Invalid MCP App binding"
        }));
    }
    Ok(())
}

fn settle_pending_locked(
    session: &mut SessionState,
    call_id: &str,
    outcome: SettleOutcome,
    expected_instance_key: Option<&str>,
    session_id: &str,
) -> Option<SettledPending> {
    let matches = session
        .pending
        .get(call_id)
        .is_some_and(|pending| match expected_instance_key {
            Some(expected) => pending.instance_key == expected,
            None => true,
        });
    if !matches {
        return None;
    }
    let mut pending = session.pending.remove(call_id)?;
    pending.abort_timers();
    let publish_cancelled = match outcome {
        SettleOutcome::Result(result) => {
            if let Some(sender) = pending.completion.take() {
                let _ = sender.send(Ok(result));
            }
            false
        }
        SettleOutcome::Error(error) => {
            if let Some(sender) = pending.completion.take() {
                let _ = sender.send(Err(error));
            }
            true
        }
    };
    Some(SettledPending {
        session_id: session_id.to_owned(),
        call_id: call_id.to_owned(),
        target: pending.target,
        tool_name: pending.tool_name,
        publish_cancelled,
    })
}

fn settle_call(
    state: &Mutex<RegistryState>,
    session_id: &str,
    call_id: &str,
    outcome: SettleOutcome,
    expected_instance_key: Option<&str>,
) -> Option<SettledPending> {
    let mut guard = lock(state);
    let session = guard.sessions.get_mut(session_id)?;
    settle_pending_locked(session, call_id, outcome, expected_instance_key, session_id)
}

fn publish_cancelled(backend: &Option<Arc<dyn PluginUiAppToolsBackend>>, settled: &SettledPending) {
    if !settled.publish_cancelled {
        return;
    }
    let Some(backend) = backend else {
        return;
    };
    backend.publish_call(
        &settled.session_id,
        &settled.target,
        &McpAppsAppToolCallRequest {
            activity: None,
            cancelled: Some(true),
            call_id: settled.call_id.clone(),
            tool_name: settled.tool_name.clone(),
            arguments: Map::new(),
        },
    );
}

fn settle_instance_pending(
    session: &mut SessionState,
    session_id: &str,
    instance_key: &str,
    reason: &str,
) -> Vec<SettledPending> {
    let call_ids: Vec<String> = session
        .pending
        .iter()
        .filter(|(_, pending)| pending.instance_key == instance_key)
        .map(|(call_id, _)| call_id.clone())
        .collect();
    let mut settled = Vec::with_capacity(call_ids.len());
    for call_id in call_ids {
        if let Some(entry) = settle_pending_locked(
            session,
            &call_id,
            SettleOutcome::Error(plain(reason)),
            Some(instance_key),
            session_id,
        ) {
            settled.push(entry);
        }
    }
    settled
}

struct AppToolsCore {
    backend: Option<Arc<dyn PluginUiAppToolsBackend>>,
    claim_timeout: Duration,
    call_timeout: Duration,
    state: Mutex<RegistryState>,
}

impl AppToolsCore {
    fn collect_definitions(&self, session_id: &str) -> Vec<McpAppProvidedToolDefinition> {
        let guard = lock(&self.state);
        let Some(session) = guard.sessions.get(session_id) else {
            return Vec::new();
        };
        let mut latest_by_server: HashMap<&str, &InstanceRecord> = HashMap::new();
        for record in session.instances.values() {
            match latest_by_server.get(record.server_name.as_str()) {
                Some(existing) if existing.seq >= record.seq => {}
                _ => {
                    latest_by_server.insert(record.server_name.as_str(), record);
                }
            }
        }
        let mut servers: Vec<&InstanceRecord> = latest_by_server.into_values().collect();
        servers.sort_by(|left, right| locale_compare(&left.server_name, &right.server_name));
        let mut definitions = Vec::new();
        let mut seen = HashSet::new();
        for record in servers {
            for tool in &record.tools {
                let model_name =
                    build_mcp_apps_app_tool_model_name(&record.server_name, &tool.name);
                if !seen.insert(model_name.clone()) {
                    continue;
                }
                let annotations = tool.annotations.as_ref();
                definitions.push(McpAppProvidedToolDefinition {
                    model_name,
                    server_name: record.server_name.clone(),
                    plugin_id: record.plugin_id.clone(),
                    scope_id: record.instance.scope_id.clone(),
                    generation: record.instance.generation,
                    tool_name: tool.name.clone(),
                    title: tool.title.clone(),
                    description: tool.description.clone(),
                    input_schema: tool.input_schema.clone(),
                    output_schema: tool.output_schema.clone(),
                    read_only_hint: annotations.and_then(|value| value.read_only_hint),
                    destructive_hint: annotations.and_then(|value| value.destructive_hint),
                    idempotent_hint: annotations.and_then(|value| value.idempotent_hint),
                });
            }
        }
        definitions
    }

    fn clear_session(&self, session_id: &str) -> Vec<SettledPending> {
        let removed = {
            let mut guard = lock(&self.state);
            guard.sessions.remove(session_id)
        };
        let Some(mut session) = removed else {
            return Vec::new();
        };
        let call_ids: Vec<String> = session.pending.keys().cloned().collect();
        let mut settled = Vec::new();
        for call_id in call_ids {
            if let Some(entry) = settle_pending_locked(
                &mut session,
                &call_id,
                SettleOutcome::Error(plain("Session was closed")),
                None,
                session_id,
            ) {
                settled.push(entry);
            }
        }
        settled
    }

    /// Applies the exposed tool set for a session and returns the applied
    /// definitions. Mirrors upstream `sync` (including `applyTools === null`).
    fn sync_session(&self, session_id: &str) -> Vec<McpAppProvidedToolDefinition> {
        let definitions = self.collect_definitions(session_id);
        let Some(backend) = &self.backend else {
            return definitions;
        };
        match backend.apply_tools(session_id, &definitions) {
            None => {
                let settled = self.clear_session(session_id);
                for entry in &settled {
                    publish_cancelled(&self.backend, entry);
                }
                Vec::new()
            }
            Some(applied) => {
                let applied: HashSet<String> = applied.into_iter().collect();
                definitions
                    .into_iter()
                    .filter(|definition| applied.contains(&definition.model_name))
                    .collect()
            }
        }
    }

    fn drop_instance(
        &self,
        session_id: &str,
        instance_key: &str,
        reason: &str,
    ) -> Option<(InstanceRecord, Vec<SettledPending>)> {
        let mut guard = lock(&self.state);
        let session = guard.sessions.get_mut(session_id)?;
        let record = session.instances.remove(instance_key)?;
        let settled = settle_instance_pending(session, session_id, instance_key, reason);
        Some((record, settled))
    }

    fn on_claim_timeout(
        &self,
        session_id: String,
        call_id: String,
        instance_key: String,
        server_name: String,
    ) {
        let message = format!("The {server_name} app page is not running");
        if let Some(settled) = settle_call(
            &self.state,
            &session_id,
            &call_id,
            SettleOutcome::Error(plain(message.clone())),
            Some(&instance_key),
        ) {
            publish_cancelled(&self.backend, &settled);
        }
        if let Some((_record, settled)) =
            self.drop_instance(&session_id, &instance_key, "App page is not running")
        {
            for entry in &settled {
                publish_cancelled(&self.backend, entry);
            }
            self.sync_session(&session_id);
        }
    }

    fn on_call_timeout(
        &self,
        session_id: String,
        call_id: String,
        tool_name: String,
        timeout_ms: u128,
    ) {
        if let Some(settled) = settle_call(
            &self.state,
            &session_id,
            &call_id,
            SettleOutcome::Error(plain(format!(
                "App tool {tool_name} timed out after {timeout_ms} ms"
            ))),
            None,
        ) {
            publish_cancelled(&self.backend, &settled);
        }
    }

    fn spawn_claim_timer(
        self: &Arc<Self>,
        session_id: String,
        call_id: String,
        instance_key: String,
        server_name: String,
    ) -> Option<JoinHandle<()>> {
        let handle = tokio::runtime::Handle::try_current().ok()?;
        let core = Arc::clone(self);
        let delay = self.claim_timeout;
        Some(handle.spawn(async move {
            tokio::time::sleep(delay).await;
            core.on_claim_timeout(session_id, call_id, instance_key, server_name);
        }))
    }

    fn spawn_call_timer(
        self: &Arc<Self>,
        session_id: String,
        call_id: String,
        tool_name: String,
    ) -> Option<JoinHandle<()>> {
        let handle = tokio::runtime::Handle::try_current().ok()?;
        let core = Arc::clone(self);
        let delay = self.call_timeout;
        let timeout_ms = delay.as_millis();
        Some(handle.spawn(async move {
            tokio::time::sleep(delay).await;
            core.on_call_timeout(session_id, call_id, tool_name, timeout_ms);
        }))
    }

    fn register(
        &self,
        params: PluginUiRegisterAppToolsParams,
    ) -> Result<PluginUiRegisterAppToolsResult, Error> {
        let key = instance_key(&params.scope_id, params.generation);
        let dropped = {
            let mut guard = lock(&self.state);
            let session = guard
                .sessions
                .entry(params.scope.session_id.clone())
                .or_default();
            let reloaded_keys: Vec<String> = session
                .instances
                .iter()
                .filter(|(existing_key, record)| {
                    *existing_key != &key && record.instance.scope_id == params.scope_id
                })
                .map(|(existing_key, _)| existing_key.clone())
                .collect();
            let mut settled_entries = Vec::new();
            for reloaded in reloaded_keys {
                session.instances.remove(&reloaded);
                settled_entries.extend(settle_instance_pending(
                    session,
                    &params.scope.session_id,
                    &reloaded,
                    "App page was reloaded",
                ));
            }
            let existing_seq = session.instances.get(&key).map(|record| record.seq);
            let seq = match existing_seq {
                Some(seq) => seq,
                None => {
                    let seq = session.next_seq;
                    session.next_seq += 1;
                    seq
                }
            };
            session.instances.insert(
                key.clone(),
                InstanceRecord {
                    credential: params.scope.instance.clone(),
                    instance: PluginUiAppToolInstance {
                        scope_id: params.scope_id.clone(),
                        generation: params.generation,
                    },
                    plugin_id: params.scope.plugin_id.clone(),
                    server_name: params.scope.server_name.clone(),
                    seq,
                    tools: params.tools.clone(),
                },
            );
            settled_entries
        };
        for entry in &dropped {
            publish_cancelled(&self.backend, entry);
        }
        let exposed = self.sync_session(&params.scope.session_id);
        let tools = exposed
            .into_iter()
            .filter(|definition| {
                definition.scope_id == params.scope_id && definition.generation == params.generation
            })
            .map(|definition| RegisteredAppTool {
                name: definition.tool_name,
                model_name: definition.model_name,
            })
            .collect();
        Ok(PluginUiRegisterAppToolsResult { tools })
    }

    fn unregister(
        &self,
        params: PluginUiAppToolInstanceParams,
    ) -> Result<PluginUiUnregisterAppToolsResult, Error> {
        let key = instance_key(&params.scope_id, params.generation);
        let removed = {
            let mut guard = lock(&self.state);
            let Some(session) = guard.sessions.get_mut(&params.scope.session_id) else {
                return Ok(PluginUiUnregisterAppToolsResult { removed: 0 });
            };
            let Some(record) = session.instances.remove(&key) else {
                return Ok(PluginUiUnregisterAppToolsResult { removed: 0 });
            };
            let count = record.tools.len();
            let settled = settle_instance_pending(
                session,
                &params.scope.session_id,
                &key,
                "App page was closed",
            );
            (count, settled)
        };
        for entry in &removed.1 {
            publish_cancelled(&self.backend, entry);
        }
        self.sync_session(&params.scope.session_id);
        Ok(PluginUiUnregisterAppToolsResult { removed: removed.0 })
    }

    fn claim(
        self: &Arc<Self>,
        params: PluginUiAppToolCallParams,
    ) -> Result<PluginUiAppToolAcceptedResult, Error> {
        let key = instance_key(&params.scope_id, params.generation);
        let mut guard = lock(&self.state);
        let Some(session) = guard.sessions.get_mut(&params.scope.session_id) else {
            return Ok(PluginUiAppToolAcceptedResult { accepted: false });
        };
        let Some(pending) = session.pending.get_mut(&params.call_id) else {
            return Ok(PluginUiAppToolAcceptedResult { accepted: false });
        };
        if pending.instance_key != key {
            return Ok(PluginUiAppToolAcceptedResult { accepted: false });
        }
        if pending.claimed {
            return Ok(PluginUiAppToolAcceptedResult { accepted: true });
        }
        pending.claimed = true;
        if let Some(timer) = pending.claim_timer.take() {
            timer.abort();
        }
        let tool_name = pending.tool_name.clone();
        let session_id = params.scope.session_id.clone();
        let call_id = params.call_id.clone();
        drop(guard);
        // Start the post-claim execution timeout (30 s upstream default).
        let timer = self.spawn_call_timer(session_id, call_id.clone(), tool_name);
        let mut guard = lock(&self.state);
        if let Some(session) = guard.sessions.get_mut(&params.scope.session_id) {
            if let Some(pending) = session.pending.get_mut(&params.call_id) {
                pending.call_timer = timer;
            } else if let Some(timer) = timer {
                timer.abort();
            }
        }
        Ok(PluginUiAppToolAcceptedResult { accepted: true })
    }

    fn resolve(
        &self,
        params: PluginUiResolveAppToolCallParams,
    ) -> Result<PluginUiAppToolAcceptedResult, Error> {
        let key = instance_key(&params.scope_id, params.generation);
        let outcome = match (&params.result, &params.error) {
            (Some(result), None) => {
                let bytes = json_compact_bytes(result).map_err(|error| plain(error.to_string()))?;
                if bytes > MCP_APPS_APP_TOOL_RESULT_MAX_BYTES {
                    SettleOutcome::Error(plain(format!(
                        "App tool result exceeds {MCP_APPS_APP_TOOL_RESULT_MAX_BYTES} bytes"
                    )))
                } else {
                    SettleOutcome::Result(result.clone())
                }
            }
            (None, Some(error)) => SettleOutcome::Error(plain(if error.message.is_empty() {
                "App tool failed".to_owned()
            } else {
                error.message.clone()
            })),
            _ => return Err(plain("exactly one of result or error is required")),
        };

        let settled = {
            let mut guard = lock(&self.state);
            let Some(session) = guard.sessions.get_mut(&params.scope.session_id) else {
                return Ok(PluginUiAppToolAcceptedResult { accepted: false });
            };
            let eligible = session
                .pending
                .get(&params.call_id)
                .is_some_and(|pending| pending.claimed && pending.instance_key == key);
            if !eligible {
                return Ok(PluginUiAppToolAcceptedResult { accepted: false });
            }
            settle_pending_locked(
                session,
                &params.call_id,
                outcome,
                Some(&key),
                &params.scope.session_id,
            )
        };
        if let Some(settled) = settled {
            publish_cancelled(&self.backend, &settled);
            Ok(PluginUiAppToolAcceptedResult { accepted: true })
        } else {
            Ok(PluginUiAppToolAcceptedResult { accepted: false })
        }
    }

    fn enqueue(
        self: &Arc<Self>,
        invocation: &AppToolInvocation,
        explicit_call_id: Option<String>,
    ) -> Result<EnqueuedAppToolCall, Error> {
        let key = instance_key(&invocation.scope_id, invocation.generation);
        let arguments_value = Json::Object(invocation.arguments.clone());
        let argument_bytes =
            json_compact_bytes(&arguments_value).map_err(|error| plain(error.to_string()))?;
        if argument_bytes > MCP_APPS_APP_TOOL_ARGUMENTS_MAX_BYTES {
            return Err(plain("App tool arguments are too large"));
        }
        let call_id = explicit_call_id.unwrap_or_else(|| Uuid::new_v4().to_string());
        let (sender, completion) = oneshot::channel();
        let target = {
            let mut guard = lock(&self.state);
            let session = guard
                .sessions
                .get_mut(&invocation.session_id)
                .ok_or_else(|| {
                    plain(format!(
                        "The {} app page is not running",
                        invocation.server_name
                    ))
                })?;
            let Some(record) = session.instances.get(&key) else {
                return Err(plain(format!(
                    "The {} app page is not running",
                    invocation.server_name
                )));
            };
            if session.pending.contains_key(&call_id) {
                return Err(plain("Duplicate app tool callId"));
            }
            let target = PluginUiAppToolCallTarget {
                plugin_id: record.plugin_id.clone(),
                server_name: record.server_name.clone(),
                instance: record.instance.clone(),
                credential: record.credential.clone(),
            };
            session.pending.insert(
                call_id.clone(),
                PendingCall {
                    instance_key: key.clone(),
                    tool_name: invocation.tool_name.clone(),
                    claimed: false,
                    target: target.clone(),
                    completion: Some(sender),
                    claim_timer: None,
                    call_timer: None,
                },
            );
            target
        };

        let claim_timer = self.spawn_claim_timer(
            invocation.session_id.clone(),
            call_id.clone(),
            key,
            target.server_name.clone(),
        );
        if let Some(timer) = claim_timer {
            let mut guard = lock(&self.state);
            if let Some(session) = guard.sessions.get_mut(&invocation.session_id) {
                if let Some(pending) = session.pending.get_mut(&call_id) {
                    pending.claim_timer = Some(timer);
                }
            }
        }

        if let Some(backend) = &self.backend {
            backend.publish_call(
                &invocation.session_id,
                &target,
                &McpAppsAppToolCallRequest {
                    activity: None,
                    cancelled: None,
                    call_id: call_id.clone(),
                    tool_name: invocation.tool_name.clone(),
                    arguments: invocation.arguments.clone(),
                },
            );
        }
        Ok(EnqueuedAppToolCall {
            call_id,
            completion,
        })
    }

    async fn invoke(
        self: &Arc<Self>,
        invocation: AppToolInvocation,
        cancellation: CancellationToken,
    ) -> Result<McpAppsAppToolCallResult, Error> {
        if cancellation.is_cancellation_requested() {
            return Err(plain("App tool call was cancelled"));
        }
        let enqueued = self.enqueue(&invocation, None)?;
        let call_id = enqueued.call_id.clone();
        let session_id = invocation.session_id.clone();
        let mut completion = enqueued.completion;
        let core = Arc::clone(self);
        tokio::select! {
            outcome = &mut completion => match outcome {
                Ok(result) => result,
                Err(_) => Err(plain("App tool call was dropped")),
            },
            _ = cancellation.cancelled() => {
                if let Some(settled) = settle_call(
                    &self.state,
                    &session_id,
                    &call_id,
                    SettleOutcome::Error(plain("App tool call was cancelled")),
                    None,
                ) {
                    publish_cancelled(&core.backend, &settled);
                }
                Err(plain("App tool call was cancelled"))
            }
        }
    }
}

/// `plugin-ui-app-tools` Host service.
pub struct PluginUiAppToolsService {
    core: Arc<AppToolsCore>,
}

impl std::fmt::Debug for PluginUiAppToolsService {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("PluginUiAppToolsService")
            .field("has_backend", &self.core.backend.is_some())
            .field("claim_timeout", &self.core.claim_timeout)
            .field("call_timeout", &self.core.call_timeout)
            .finish()
    }
}

impl Default for PluginUiAppToolsService {
    fn default() -> Self {
        Self::new()
    }
}

impl PluginUiAppToolsService {
    pub fn new() -> Self {
        Self::with_options(PluginUiAppToolsOptions::default())
    }

    pub fn with_backend(backend: Arc<dyn PluginUiAppToolsBackend>) -> Self {
        Self::with_options(PluginUiAppToolsOptions {
            backend: Some(backend),
            ..PluginUiAppToolsOptions::default()
        })
    }

    pub fn with_options(options: PluginUiAppToolsOptions) -> Self {
        Self {
            core: Arc::new(AppToolsCore {
                backend: options.backend,
                claim_timeout: options.claim_timeout,
                call_timeout: options.call_timeout,
                state: Mutex::new(RegistryState::default()),
            }),
        }
    }

    pub fn register_app_tools(
        &self,
        params: PluginUiRegisterAppToolsParams,
    ) -> Result<PluginUiRegisterAppToolsResult, Error> {
        validate_app_tools_method(&params.validate(), "registerAppTools")?;
        check_binding(&params.scope, &params.scope_id, params.generation, true)?;
        self.core.register(params)
    }

    pub fn unregister_app_tools(
        &self,
        params: PluginUiAppToolInstanceParams,
    ) -> Result<PluginUiUnregisterAppToolsResult, Error> {
        validate_app_tools_method(&params.validate(), "unregisterAppTools")?;
        check_binding(&params.scope, &params.scope_id, params.generation, false)?;
        self.core.unregister(params)
    }

    pub fn claim_app_tool_call(
        &self,
        params: PluginUiAppToolCallParams,
    ) -> Result<PluginUiAppToolAcceptedResult, Error> {
        validate_app_tools_method(&params.validate(), "claimAppToolCall")?;
        check_binding(&params.scope, &params.scope_id, params.generation, false)?;
        self.core.claim(params)
    }

    pub fn resolve_app_tool_call(
        &self,
        params: PluginUiResolveAppToolCallParams,
    ) -> Result<PluginUiAppToolAcceptedResult, Error> {
        validate_app_tools_method(&params.validate(), "resolveAppToolCall")?;
        check_binding(&params.scope, &params.scope_id, params.generation, false)?;
        self.core.resolve(params)
    }

    /// Host-side entry: enqueues a pending call, publishes it to the instance
    /// mailbox and starts the 5 s claim timer. Returns the generated call id and
    /// a completion receiver.
    pub fn enqueue_tool_call(
        &self,
        invocation: &AppToolInvocation,
        call_id: Option<String>,
    ) -> Result<EnqueuedAppToolCall, Error> {
        self.core.enqueue(invocation, call_id)
    }

    /// Host-side entry: runs a model-invoked App-Provided Tool to completion,
    /// racing the call's cancellation token against the claim/execution timers.
    pub async fn invoke_tool_call(
        &self,
        invocation: AppToolInvocation,
        cancellation: CancellationToken,
    ) -> Result<McpAppsAppToolCallResult, Error> {
        self.core.invoke(invocation, cancellation).await
    }
}

fn validate_app_tools_method(result: &Result<(), Error>, method: &str) -> Result<(), Error> {
    match result {
        Ok(()) => Ok(()),
        Err(error) => Err(crate::error::invalid_params(method, error.message())),
    }
}
