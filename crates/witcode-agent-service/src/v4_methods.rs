//! V4 conversation / sessions-index / workspace-config methods and V4 query
//! helpers, driven by `witcode-v4`'s `InMemoryRuntime` and the native host
//! agent runtime.

use std::collections::BTreeMap;
use std::io::Read;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use serde_json::{json, Map, Value as Json};
use witcode_agent::cancel::CancelToken;
use witcode_agent::types::CollaborationMode;
use witcode_host::{AgentCompactRequest, AgentModelRef};
use witcode_provider_services::connectivity::{run_connectivity_test, ConnectivityTestInput};
use witcode_rpc::{Error, Value};
use witcode_v4::command::{
    CommandAck, CommandAckStatus, CommandKey, CommandResult, CommandsQueryParams, InputDelivery,
    ResolvedBy, SessionCreatedInputAck,
};
use witcode_v4::constants::{
    parse_conversation_topic, sessions_index_topic, workspace_config_topic, ClientMode,
};
use witcode_v4::model::{BotGroupInputSource, ConversationRowTarget};
use witcode_v4::rows::{ConversationRow, ConversationRowOrUnreadable, ToolCallRow, ToolCallStatus};
use witcode_v4::snapshot::{
    InteractionKind, InteractionPayload, PendingInteraction, PermissionOptionKind,
};
use witcode_v4::topic::{ConfigResyncRequest, ConversationResyncRequest, IndexResyncRequest};
use witcode_v4::transport::{PlansResult, RowsRangeResult, SubscribeBase, SubscribeVisibility};

use crate::service::{
    clamp_token_count_f64, clamped_token_add, StuckTurnSettlement, WitCodeAgentService,
    MAX_TOKEN_COUNT,
};
use crate::session_methods::{
    ensure_workspace_ready, model_from_params, parse_mode, parse_turn_attachments,
    session_target_params, snapshot_revision, start_compact_task, start_turn_task, TurnOrigin,
};
use crate::state::TopicKind;
use crate::wire::{
    invalid_params, now_ms, ok, opt_bool, opt_i64, opt_str, plain, req_i64, req_non_empty_str,
    void_result, WorkspaceTarget,
};

/// Grace period given to a cancelled active turn to emit its own terminal
/// projection event before `stop` synthesizes an interrupted terminal.
const STOP_SETTLE_GRACE_MS: u64 = 1000;

/// Handles the V4 `stopSubagent` command by cancelling the exact host
/// reservation. Only a running `(taskId, executionId)` pair can be stopped;
/// unknown, mismatched and already-settled pairs fail closed with a rejected
/// ACK and never inject a synthetic `subagent_stopped` projection event.
async fn stop_subagent_command(
    service: Arc<WitCodeAgentService>,
    command_id: String,
    session_id: Option<String>,
    payload: &Json,
) -> Result<Value, Error> {
    let payload: witcode_v4::command::StopSubagentPayload = serde_json::from_value(payload.clone())
        .map_err(|error| invalid_params(format!("invalid stopSubagent payload: {error}")))?;
    payload.validate().map_err(invalid_params)?;
    let session_id = session_id
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| invalid_params("envelope.sessionId is required"))?;
    let revision = service
        .v4_runtime()
        .snapshot(session_id)
        .await
        .map(|snapshot| snapshot.revision)
        .unwrap_or(0);
    if !service
        .host
        .agent
        .stop_subagent(&payload.task_id, &payload.execution_id)
        .await
    {
        return ack_to_value(CommandAck::rejected(
            command_id,
            "proto.subagentNotFound",
            revision,
        ));
    }
    ack_to_value(CommandAck::accepted(command_id, revision))
}

/// Cancels all running host subagents related to `session_id` before a session
/// stop or deletion. The host registry cancels the precise parent/child graph;
/// each child's settlement task owns the single `subagent_stopped` projection /
/// persistence, so this helper never synthesizes a terminal itself.
fn cancel_session_subagents(service: &WitCodeAgentService, session_id: &str) {
    let session_id = session_id.trim();
    if session_id.is_empty() {
        return;
    }
    let cancelled = service.host.agent.cancel_subagents_for_session(session_id);
    if cancelled > 0 {
        tracing::info!(
            session_id,
            cancelled,
            "cancelled running subagents for V4 session stop/delete"
        );
    }
}

pub(crate) async fn handle(
    service: Arc<WitCodeAgentService>,
    method: &str,
    params: Json,
) -> Result<Value, Error> {
    match method {
        "initializeConversationV4" => initialize_conversation_v4(service, params).await,
        "helloConversationV4" => hello_conversation_v4(service).await,
        "setConnectionFlowStateV4" => set_connection_flow_state_v4(service, params).await,
        "subscribeConversationV4" => subscribe_conversation_v4(service, params).await,
        "unsubscribeConversationV4" => unsubscribe_conversation_v4(service, params).await,
        "resyncConversationV4" => resync_conversation_v4(service, params).await,
        "sendConversationCommandV4" => send_conversation_command_v4(service, params).await,
        "queryConversationCommandsV4" => query_conversation_commands_v4(service, params).await,
        "queryCommandResult" => query_command_result(service, params).await,
        "conversationRowsRangeV4" => conversation_rows_range_v4(service, params).await,
        "conversationPlansV4" => conversation_plans_v4(service, params).await,
        "conversationInputPredictionV4" => conversation_input_prediction_v4(service, params).await,
        "conversationFileChangesV4" => conversation_file_changes_v4(service, params).await,
        "conversationFileRewindPreviewV4" => {
            conversation_file_rewind_preview_v4(service, params).await
        }
        "backgroundBashOutputV4" => background_bash_output_v4(service, params).await,
        "controlOffPeakExecutionV4" => control_off_peak_execution_v4(service, params).await,
        "reconcileSessionsIndexV4" => reconcile_sessions_index_v4(service, params).await,
        "subscribeSessionsIndexV4" => subscribe_sessions_index_v4(service, params).await,
        "unsubscribeSessionsIndexV4" => {
            unsubscribe_workspace_topic_v4(service, params, TopicKind::SessionsIndex).await
        }
        "resyncSessionsIndexV4" => {
            resync_workspace_topic_v4(service, params, TopicKind::SessionsIndex).await
        }
        "subscribeWorkspaceConfigV4" => subscribe_workspace_config_v4(service, params).await,
        "unsubscribeWorkspaceConfigV4" => {
            unsubscribe_workspace_topic_v4(service, params, TopicKind::WorkspaceConfig).await
        }
        "resyncWorkspaceConfigV4" => {
            resync_workspace_topic_v4(service, params, TopicKind::WorkspaceConfig).await
        }
        "conversationWorkflowRunsV4" => conversation_workflow_runs_v4(service, params).await,
        "conversationWorkflowRunEventsV4" => {
            conversation_workflow_run_events_v4(service, params).await
        }
        "conversationWorkflowRunArtifactsV4"
        | "conversationWorkflowRunArtifactDataV4"
        | "conversationWorkflowRunArtifactReadV4"
        | "conversationWorkflowRunWorkspaceV4"
        | "conversationWorkflowRunNodeResultV4" => Err(plain(format!(
            "{method} is unavailable: the native host runtime has no workflow run artifact store"
        ))),
        "getContextComposition" => get_context_composition(service, params).await,
        "getTaskTokenUsage" => get_task_token_usage(service, params).await,
        "readSessionDebug" => read_session_debug(service, params).await,
        "listSessionSubagents" => list_session_subagents(service, params).await,
        "getAppUsageStats" => get_app_usage_stats(service, params).await,
        "testModelConnectivity" => test_model_connectivity(service, params).await,
        other => Err(crate::wire::method_not_found(other)),
    }
}

async fn control_off_peak_execution_v4(
    service: Arc<WitCodeAgentService>,
    params: Json,
) -> Result<Value, Error> {
    let target = WorkspaceTarget::from_params(&params)?;
    let control = match params.get("control") {
        Some(value) => value.clone(),
        None if params.get("action").is_some() => {
            let mut object = params.as_object().cloned().unwrap_or_default();
            for key in [
                "workspacePath",
                "workspaceIdentity",
                "workspace",
                "remoteSessionId",
            ] {
                object.remove(key);
            }
            Json::Object(object)
        }
        None => return Err(invalid_params("control must be an object")),
    };
    let accepted = service
        .control_off_peak_execution(&target, &control)
        .await
        .map_err(|error| match error {
            crate::off_peak_controller::OffPeakControlError::Invalid(message) => {
                invalid_params(message)
            }
            crate::off_peak_controller::OffPeakControlError::Internal(message) => plain(message),
        })?;
    ok(json!({ "accepted": accepted }))
}

// ── handshake / connection ─────────────────────────────────────────────────

async fn initialize_conversation_v4(
    service: Arc<WitCodeAgentService>,
    params: Json,
) -> Result<Value, Error> {
    let hello = params
        .get("clientHello")
        .filter(|value| value.is_object())
        .cloned()
        .unwrap_or(params);
    let Some(obj) = hello.as_object() else {
        return Err(invalid_params("clientHello must be an object"));
    };
    if obj.get("kind").and_then(Json::as_str) != Some("clientHello") {
        return Err(invalid_params("clientHello.kind must be clientHello"));
    }
    if obj.get("protocolVersion").and_then(Json::as_u64) != Some(3) {
        return Err(invalid_params("clientHello.protocolVersion must be 3"));
    }
    let client_id = obj
        .get("clientId")
        .and_then(Json::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| invalid_params("clientHello.clientId must be a non-empty string"))?;
    let _ = client_id;
    let app_version = obj
        .get("appVersion")
        .and_then(Json::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| invalid_params("clientHello.appVersion must be a non-empty string"))?;
    let _ = app_version;
    if let Some(kind) = obj.get("clientKind").and_then(Json::as_str) {
        if !matches!(kind, "desktop" | "web" | "mobileRemote" | "mobileApp") {
            return Err(invalid_params(
                "clientHello.clientKind must be desktop, web, mobileRemote or mobileApp",
            ));
        }
    }
    if let Some(caps) = obj.get("capabilities") {
        if !caps.is_object() {
            return Err(invalid_params("clientHello.capabilities must be an object"));
        }
    }
    service.lock_inner().client_hello = Some(hello);
    void_result()
}

async fn hello_conversation_v4(service: Arc<WitCodeAgentService>) -> Result<Value, Error> {
    ok(json!({
        "kind": "hello",
        "protocolVersion": 3,
        "connectionId": service.connection_id,
        "clientMode": "desktop-continuous",
        "deliveryProfile": "continuous",
        "serverTime": now_ms(),
        "capabilities": {
            "nativeDialogs": true,
            "localTerminal": true,
            "binaryFrames": false,
            "compression": "none",
            "workspaceHookReview": true,
            "independentPlanState": true,
            "genUiContext": true,
            "workflowRunDeltas": true,
            "historyFirst": true,
            "inputPrediction": false,
            "residentRowsRange": true,
        },
        "auth": {},
    }))
}

async fn set_connection_flow_state_v4(
    service: Arc<WitCodeAgentService>,
    params: Json,
) -> Result<Value, Error> {
    let state = req_non_empty_str(&params, "state")?;
    if !matches!(state, "saturated" | "drained" | "closed") {
        return Err(invalid_params("state must be saturated, drained or closed"));
    }
    let connection_id =
        opt_str(&params, "connectionId").unwrap_or_else(|| service.connection_id.clone());
    service
        .lock_inner()
        .connection_flows
        .insert(connection_id, state.to_string());
    void_result()
}

// ── subscribe helpers ──────────────────────────────────────────────────────

fn parse_client_mode(params: &Json) -> ClientMode {
    match params.get("clientMode").and_then(Json::as_str) {
        Some("web-remote-replayable") => ClientMode::WebRemoteReplayable,
        _ => ClientMode::DesktopContinuous,
    }
}

fn parse_subscribe_base(params: &Json) -> Result<Option<SubscribeBase>, Error> {
    match params.get("base") {
        None | Some(Json::Null) => Ok(None),
        Some(Json::Object(obj)) => {
            let log_epoch = obj
                .get("logEpoch")
                .and_then(Json::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .ok_or_else(|| invalid_params("base.logEpoch must be a non-empty string"))?
                .to_string();
            let seq = obj
                .get("seq")
                .and_then(Json::as_i64)
                .ok_or_else(|| invalid_params("base.seq must be an integer"))?;
            if seq < 0 {
                return Err(invalid_params("base.seq must be non-negative"));
            }
            Ok(Some(SubscribeBase { log_epoch, seq }))
        }
        Some(_) => Err(invalid_params("base must be an object")),
    }
}

fn parse_visibility(params: &Json) -> Result<Option<SubscribeVisibility>, Error> {
    match params.get("visibility") {
        None | Some(Json::Null) => Ok(None),
        Some(Json::String(value)) if value == "foreground" => {
            Ok(Some(SubscribeVisibility::Foreground))
        }
        Some(Json::String(value)) if value == "background" => {
            Ok(Some(SubscribeVisibility::Background))
        }
        Some(_) => Err(invalid_params(
            "visibility must be foreground or background",
        )),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SessionWorkspaceOwnership {
    /// The session is known to belong to the requested workspace.
    Owned,
    /// The session is known to belong to a different workspace.
    Conflict,
    /// No workspace binding is known for this session id yet.
    Unknown,
}

fn non_empty_trimmed(value: Option<&str>) -> Option<&str> {
    value.map(str::trim).filter(|value| !value.is_empty())
}

/// Normalizes a workspace path for comparison: absolute, `/` separators,
/// `.`/`..` resolved lexically, trailing slash removed and lowercase on
/// Windows so equivalent spellings match without accepting a different path.
pub(crate) fn normalize_workspace_path_for_match(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let path = Path::new(trimmed);
    let absolute = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    let mut prefix = String::new();
    let mut rooted = false;
    let mut segments: Vec<String> = Vec::new();
    for component in absolute.components() {
        match component {
            std::path::Component::Prefix(prefix_part) => {
                prefix = prefix_part.as_os_str().to_string_lossy().replace('\\', "/");
            }
            std::path::Component::RootDir => rooted = true,
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                segments.pop();
            }
            std::path::Component::Normal(segment) => {
                segments.push(segment.to_string_lossy().into_owned());
            }
        }
    }
    let mut normalized = String::new();
    if !prefix.is_empty() {
        normalized.push_str(&prefix);
    }
    if rooted {
        normalized.push('/');
    }
    normalized.push_str(&segments.join("/"));
    if cfg!(windows) {
        normalized = normalized.to_lowercase();
    }
    normalized
}

fn persisted_binding_matches(
    binding: &crate::session_methods::PersistedSessionWorkspaceBinding,
    target: &WorkspaceTarget,
) -> bool {
    if let Some(identity) = non_empty_trimmed(binding.workspace_id.as_deref()) {
        return non_empty_trimmed(target.workspace_identity.as_deref()) == Some(identity);
    }
    let Some(directory) = non_empty_trimmed(binding.directory.as_deref()) else {
        return false;
    };
    let directory_norm = normalize_workspace_path_for_match(directory);
    let target_norm = normalize_workspace_path_for_match(&target.workspace_path);
    !directory_norm.is_empty() && directory_norm == target_norm
}

/// Compares a recorded workspace key (identity or legacy path) with a target.
/// Known workspace descriptors registered by the service are resolved so an
/// identity match is authoritative; otherwise the key must match the target key
/// or the normalized target path.
fn workspace_key_matches_target(
    service: &WitCodeAgentService,
    key: &str,
    target: &WorkspaceTarget,
) -> bool {
    let key = key.trim();
    if key.is_empty() {
        return false;
    }
    if key == target.workspace_key.trim() {
        return true;
    }
    let known = service.lock_inner().workspace_targets.get(key).cloned();
    if let Some((path, identity)) = known {
        if let Some(identity) = non_empty_trimmed(identity.as_deref()) {
            return non_empty_trimmed(target.workspace_identity.as_deref()) == Some(identity);
        }
        let known_norm = normalize_workspace_path_for_match(&path);
        let target_norm = normalize_workspace_path_for_match(&target.workspace_path);
        return !known_norm.is_empty() && known_norm == target_norm;
    }
    // Legacy / bare workspace keys use the path as key: normalize spellings.
    let key_norm = normalize_workspace_path_for_match(key);
    let target_norm = normalize_workspace_path_for_match(&target.workspace_path);
    !key_norm.is_empty() && key_norm == target_norm
}

/// Resolves whether `session_id` belongs to `target`.
///
/// Sources are consulted in trust order: the persisted `session` row
/// (`directory` + `workspace_id`, including soft-delete state), then the V4
/// runtime's session workspace binding, then this service's lifecycle record,
/// and finally the in-memory session → workspace map cache. Database failures
/// and deleted rows fail closed as `Unknown`.
pub(crate) fn session_workspace_ownership(
    service: &WitCodeAgentService,
    target: &WorkspaceTarget,
    session_id: &str,
) -> SessionWorkspaceOwnership {
    match crate::session_methods::session_workspace_binding_from_sqlite(service, session_id) {
        Ok(Some(binding)) => {
            if binding.deleted {
                return SessionWorkspaceOwnership::Unknown;
            }
            if binding.has_binding() {
                return if persisted_binding_matches(&binding, target) {
                    SessionWorkspaceOwnership::Owned
                } else {
                    SessionWorkspaceOwnership::Conflict
                };
            }
        }
        Ok(None) => {}
        Err(error) => {
            tracing::warn!(
                session_id,
                error = %error.message(),
                "failed to read persisted session workspace binding"
            );
            return SessionWorkspaceOwnership::Unknown;
        }
    }
    if let Some(workspace_id) = service.v4_runtime().session_workspace_id(session_id) {
        return if workspace_key_matches_target(service, &workspace_id, target) {
            SessionWorkspaceOwnership::Owned
        } else {
            SessionWorkspaceOwnership::Conflict
        };
    }
    let (lifecycle_key, map_key) = {
        let state = service.lock_inner();
        (
            state
                .session_lifecycles
                .get(session_id)
                .map(|record| record.workspace_key.clone())
                .filter(|key| !key.trim().is_empty()),
            state.workspace_for_session(session_id).map(str::to_string),
        )
    };
    if let Some(key) = lifecycle_key {
        return if workspace_key_matches_target(service, &key, target) {
            SessionWorkspaceOwnership::Owned
        } else {
            SessionWorkspaceOwnership::Conflict
        };
    }
    if let Some(key) = map_key {
        return if workspace_key_matches_target(service, &key, target) {
            SessionWorkspaceOwnership::Owned
        } else {
            SessionWorkspaceOwnership::Conflict
        };
    }
    SessionWorkspaceOwnership::Unknown
}

/// Requires the session to be owned by `target` (fail-closed on both
/// `Conflict` and `Unknown`).
pub(crate) fn ensure_session_workspace_owned(
    service: &WitCodeAgentService,
    target: &WorkspaceTarget,
    session_id: &str,
) -> Result<(), Error> {
    if session_workspace_ownership(service, target, session_id) == SessionWorkspaceOwnership::Owned
    {
        Ok(())
    } else {
        Err(plain(format!("Session not found: {session_id}")))
    }
}

/// Rejects sessions known to belong to a different workspace while allowing
/// callers that still need to validate an as-yet-unknown session downstream.
pub(crate) fn ensure_session_workspace_not_conflicting(
    service: &WitCodeAgentService,
    target: &WorkspaceTarget,
    session_id: &str,
) -> Result<(), Error> {
    if session_workspace_ownership(service, target, session_id)
        == SessionWorkspaceOwnership::Conflict
    {
        Err(plain(format!("Session not found: {session_id}")))
    } else {
        Ok(())
    }
}

/// Checks a returned session snapshot's `session.workspace` object against the
/// requested target using the same normalized path/identity rules.
pub(crate) fn snapshot_workspace_matches_target(
    snapshot: &Json,
    target: &WorkspaceTarget,
) -> Option<bool> {
    let workspace = snapshot.pointer("/session/workspace")?.as_object()?;
    let identity = non_empty_trimmed(workspace.get("workspaceIdentity").and_then(Json::as_str));
    if let Some(identity) = identity {
        return Some(non_empty_trimmed(target.workspace_identity.as_deref()) == Some(identity));
    }
    let path = non_empty_trimmed(workspace.get("workspacePath").and_then(Json::as_str))?;
    let path_norm = normalize_workspace_path_for_match(path);
    let target_norm = normalize_workspace_path_for_match(&target.workspace_path);
    Some(!path_norm.is_empty() && path_norm == target_norm)
}

/// Ensures the V4 runtime has a snapshot for `session_id` (cold-resuming the
/// persisted session through `witcode-session` when necessary).
pub(crate) async fn ensure_v4_session(
    service: &WitCodeAgentService,
    target: &WorkspaceTarget,
    session_id: &str,
) -> Result<(), Error> {
    ensure_workspace_ready(
        service,
        target,
        &json!({
            "workspacePath": target.workspace_path,
            "workspaceIdentity": target.workspace_identity,
        }),
    )
    .await?;
    if service.v4_runtime().snapshot(session_id).await.is_none() {
        // Never cold-resume / re-home a session that is known to belong to a
        // different workspace.
        if session_workspace_ownership(service, target, session_id)
            == SessionWorkspaceOwnership::Conflict
        {
            return Err(plain(format!("Session not found: {session_id}")));
        }
        let session_params = session_target_params(target, session_id);
        let before = service.native_event_ids(session_id);
        if service
            .host
            .session_service
            .resume_session(&session_params)
            .await
            .is_ok()
        {
            service.reconcile_new_native_events(session_id, before);
        }
    }
    if service.v4_runtime().snapshot(session_id).await.is_none() {
        return Err(plain(format!("Session not found: {session_id}")));
    }
    if let Some(workspace_id) = service.v4_runtime().session_workspace_id(session_id) {
        if !workspace_key_matches_target(service, &workspace_id, target) {
            return Err(plain(format!("Session not found: {session_id}")));
        }
    }
    if let Some(report) = service.restore_v4_projection_if_empty(session_id).await? {
        tracing::info!(
            session_id = %session_id,
            applied_events = report.applied_events,
            skipped_events = report.skipped_events,
            seq = report.seq,
            revision = report.revision,
            rows = report.rows,
            "restored V4 conversation projection from persisted events"
        );
    }
    crate::session_methods::restore_goal_target(service, session_id).await?;
    service.record_session_workspace(session_id, &target.workspace_key);
    Ok(())
}

fn client_hello_supports_workflow_deltas(service: &WitCodeAgentService) -> bool {
    let state = service.lock_inner();
    state
        .client_hello
        .as_ref()
        .and_then(|hello| hello.pointer("/capabilities/workflowRunDeltas"))
        .and_then(Json::as_bool)
        .unwrap_or(false)
}

async fn subscribe_conversation_v4(
    service: Arc<WitCodeAgentService>,
    params: Json,
) -> Result<Value, Error> {
    let target = service.workspace_target(&params)?;
    let session_id = req_non_empty_str(&params, "sessionId")?.to_string();
    ensure_v4_session(&service, &target, &session_id).await?;
    let connection_id =
        opt_str(&params, "connectionId").unwrap_or_else(|| format!("v4-conv-{session_id}"));
    let client_mode = parse_client_mode(&params);
    let base = parse_subscribe_base(&params)?;
    let workflow_run_deltas = opt_bool(&params, "workflowRunDeltas").unwrap_or(false)
        || client_hello_supports_workflow_deltas(&service);
    let result = service
        .subscribe_conversation_route(
            &session_id,
            &target.workspace_key,
            &connection_id,
            client_mode,
            base,
            workflow_run_deltas,
        )
        .await?;
    ok(serde_json::to_value(&result.ack)
        .map(|ack| json!({"ack": ack}))
        .unwrap_or(Json::Null))
}

async fn unsubscribe_conversation_v4(
    service: Arc<WitCodeAgentService>,
    params: Json,
) -> Result<Value, Error> {
    let subscription_id = req_non_empty_str(&params, "subscriptionId")?.to_string();
    remove_route_by_kind(&service, &subscription_id, TopicKind::Conversation);
    void_result()
}

fn remove_route_by_kind(service: &WitCodeAgentService, subscription_id: &str, kind: TopicKind) {
    let route = {
        let mut state = service.lock_inner();
        match state.subscriptions.get(subscription_id) {
            Some(route) if route.kind == kind => state.subscriptions.remove(subscription_id),
            _ => None,
        }
    };
    if let Some(route) = route {
        service
            .v4_runtime()
            .unsubscribe(&route.topic, &route.subscription_id, None);
    }
}

async fn resync_conversation_v4(
    service: Arc<WitCodeAgentService>,
    params: Json,
) -> Result<Value, Error> {
    let subscription_id = req_non_empty_str(&params, "subscriptionId")?.to_string();
    let route = service
        .route(&subscription_id)
        .filter(|route| route.kind == TopicKind::Conversation)
        .ok_or_else(|| plain("fault.subscription.notOwned"))?;
    let session_id = parse_conversation_topic(&route.topic)
        .map(str::to_string)
        .ok_or_else(|| plain("fault.subscription.notOwned"))?;
    let base = parse_subscribe_base(&params)?;
    let force_snapshot = opt_bool(&params, "forceSnapshot").unwrap_or(base.is_none());
    let request = ConversationResyncRequest {
        base,
        force_snapshot,
    };
    let result = service
        .v4_runtime()
        .resync_conversation(&session_id, &subscription_id, request)
        .map_err(|error| plain(format!("resyncConversationV4 failed: {error}")))?
        .ok_or_else(|| plain("fault.subscription.notOwned"))?;
    if let Some(reservation) = &result.reservation {
        let frame = serde_json::to_value(&reservation.frame).unwrap_or(Json::Null);
        service.emit_wire_frame(
            TopicKind::Conversation,
            &reservation.frame.topic,
            &reservation.subscription_id,
            reservation.logical_frame_ordinal,
            &reservation.logical_frame_id,
            reservation.delivery_kind,
            frame,
        );
        bump_next_ordinal(
            &service,
            &subscription_id,
            reservation.logical_frame_ordinal + 1,
        );
    }
    ok(serde_json::to_value(&result.ack)
        .map(|ack| json!({"ack": ack}))
        .unwrap_or(Json::Null))
}

fn bump_next_ordinal(service: &WitCodeAgentService, subscription_id: &str, next: i64) {
    let mut state = service.lock_inner();
    if let Some(route) = state.subscriptions.get_mut(subscription_id) {
        if route.next_ordinal < next {
            route.next_ordinal = next;
        }
    }
}

async fn subscribe_sessions_index_v4(
    service: Arc<WitCodeAgentService>,
    params: Json,
) -> Result<Value, Error> {
    let target = service.workspace_target(&params)?;
    let connection_id = opt_str(&params, "connectionId")
        .unwrap_or_else(|| format!("v4-index-{}", target.workspace_key));
    service
        .subscribe_workspace_topic_route(
            TopicKind::SessionsIndex,
            sessions_index_topic(&target.workspace_key),
            &target.workspace_key,
            &connection_id,
            parse_client_mode(&params),
            parse_subscribe_base(&params)?,
            parse_visibility(&params)?,
        )
        .await
}

async fn subscribe_workspace_config_v4(
    service: Arc<WitCodeAgentService>,
    params: Json,
) -> Result<Value, Error> {
    let target = service.workspace_target(&params)?;
    let connection_id = opt_str(&params, "connectionId")
        .unwrap_or_else(|| format!("v4-config-{}", target.workspace_key));
    service
        .subscribe_workspace_topic_route(
            TopicKind::WorkspaceConfig,
            workspace_config_topic(&target.workspace_key),
            &target.workspace_key,
            &connection_id,
            parse_client_mode(&params),
            parse_subscribe_base(&params)?,
            parse_visibility(&params)?,
        )
        .await
}

async fn unsubscribe_workspace_topic_v4(
    service: Arc<WitCodeAgentService>,
    params: Json,
    kind: TopicKind,
) -> Result<Value, Error> {
    let subscription_id = req_non_empty_str(&params, "subscriptionId")?.to_string();
    remove_route_by_kind(&service, &subscription_id, kind);
    void_result()
}

async fn resync_workspace_topic_v4(
    service: Arc<WitCodeAgentService>,
    params: Json,
    kind: TopicKind,
) -> Result<Value, Error> {
    let subscription_id = req_non_empty_str(&params, "subscriptionId")?.to_string();
    let route = service
        .route(&subscription_id)
        .filter(|route| route.kind == kind)
        .ok_or_else(|| plain("fault.subscription.notOwned"))?;
    let base = parse_subscribe_base(&params)?;
    let force_snapshot = opt_bool(&params, "forceSnapshot").unwrap_or(base.is_none());
    match kind {
        TopicKind::SessionsIndex => {
            let result = service
                .v4_runtime()
                .resync_sessions_index(
                    &route.workspace_key,
                    &subscription_id,
                    IndexResyncRequest {
                        base,
                        force_snapshot,
                    },
                )
                .map_err(|error| plain(format!("resyncSessionsIndexV4 failed: {error}")))?
                .ok_or_else(|| plain("fault.subscription.notOwned"))?;
            if let Some(reservation) = &result.reservation {
                let frame = serde_json::to_value(&reservation.frame).unwrap_or(Json::Null);
                service.emit_wire_frame(
                    TopicKind::SessionsIndex,
                    &reservation.frame.topic,
                    &reservation.subscription_id,
                    reservation.logical_frame_ordinal,
                    &reservation.logical_frame_id,
                    reservation.delivery_kind,
                    frame,
                );
                bump_next_ordinal(
                    &service,
                    &subscription_id,
                    reservation.logical_frame_ordinal + 1,
                );
            }
            ok(serde_json::to_value(&result.ack)
                .map(|ack| json!({"ack": ack}))
                .unwrap_or(Json::Null))
        }
        TopicKind::WorkspaceConfig => {
            let result = service
                .v4_runtime()
                .resync_workspace_config(
                    &route.workspace_key,
                    &subscription_id,
                    ConfigResyncRequest {
                        base,
                        force_snapshot,
                    },
                )
                .map_err(|error| plain(format!("resyncWorkspaceConfigV4 failed: {error}")))?
                .ok_or_else(|| plain("fault.subscription.notOwned"))?;
            if let Some(reservation) = &result.reservation {
                let frame = serde_json::to_value(&reservation.frame).unwrap_or(Json::Null);
                service.emit_wire_frame(
                    TopicKind::WorkspaceConfig,
                    &reservation.frame.topic,
                    &reservation.subscription_id,
                    reservation.logical_frame_ordinal,
                    &reservation.logical_frame_id,
                    reservation.delivery_kind,
                    frame,
                );
                bump_next_ordinal(
                    &service,
                    &subscription_id,
                    reservation.logical_frame_ordinal + 1,
                );
            }
            ok(serde_json::to_value(&result.ack)
                .map(|ack| json!({"ack": ack}))
                .unwrap_or(Json::Null))
        }
        TopicKind::Conversation => Err(plain("fault.subscription.notOwned")),
    }
}

// ── conversation commands ──────────────────────────────────────────────────

fn ack_to_value(ack: CommandAck) -> Result<Value, Error> {
    serde_json::to_value(&ack)
        .map(Value::from)
        .map_err(|error| plain(format!("failed to encode CommandAck: {error}")))
}

fn command_workspace_target(
    service: &WitCodeAgentService,
    params: &Json,
    envelope: &Json,
    session_id: Option<&str>,
) -> Option<WorkspaceTarget> {
    if let Ok(target) = WorkspaceTarget::from_params(params) {
        return Some(target);
    }
    if let Some(workspace) = envelope.get("workspace") {
        if let Ok(target) = WorkspaceTarget::from_params(&json!({"workspace": workspace})) {
            return Some(target);
        }
        if let Ok(target) = WorkspaceTarget::from_params(workspace) {
            return Some(target);
        }
    }
    let session_id = session_id?;
    let state = service.lock_inner();
    let key = state.workspace_for_session(session_id)?;
    if let Some((path, identity)) = state.workspace_targets.get(key) {
        return Some(WorkspaceTarget {
            workspace_path: path.clone(),
            workspace_identity: identity.clone(),
            workspace_key: key.to_string(),
        });
    }
    Some(WorkspaceTarget {
        workspace_path: key.to_string(),
        workspace_identity: None,
        workspace_key: key.to_string(),
    })
}

/// Persists a `switchModelConfig` selection that the V4 runtime already
/// accepted into the native session store. `WitCodeSessionService::set_model`
/// skips the CAS when the runtime config already matches, so this only records
/// the new selection/event and keeps cold resume consistent with the UI.
async fn persist_switch_model_config(
    service: &WitCodeAgentService,
    params: &Json,
    envelope: &Json,
    session_id: Option<&str>,
    payload: &Json,
    ack: &CommandAck,
) {
    if !matches!(
        ack.status,
        CommandAckStatus::Accepted | CommandAckStatus::Noop | CommandAckStatus::Duplicate
    ) {
        return;
    }
    let Some(session_id) = session_id else {
        return;
    };
    let Some(selection) = switch_model_config_selection(payload) else {
        return;
    };
    let Some(target) = command_workspace_target(service, params, envelope, Some(session_id)) else {
        return;
    };
    let before = service.native_event_ids(session_id);
    let mut model_params = session_target_params(&target, session_id);
    let Some(object) = model_params.as_object_mut() else {
        return;
    };
    object.insert("model".to_string(), selection);
    match service.host.session_service.set_model(&model_params).await {
        Ok(_) => service.reconcile_new_native_events(session_id, before),
        Err(error) => {
            tracing::warn!(
                session_id,
                %error,
                "failed to persist switchModelConfig selection into session history"
            );
        }
    }
}

fn switch_model_config_selection(payload: &Json) -> Option<Json> {
    let object = payload.as_object()?;
    let provider = object.get("provider").and_then(Json::as_str)?.trim();
    let model = object.get("model").and_then(Json::as_str)?.trim();
    if provider.is_empty() || model.is_empty() {
        return None;
    }
    let mut selection = Map::new();
    selection.insert("providerId".to_string(), Json::String(provider.to_string()));
    selection.insert("modelId".to_string(), Json::String(model.to_string()));
    if let Some(thought) = object
        .get("thought")
        .and_then(Json::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        selection.insert("options".to_string(), json!({ "reasoningLevel": thought }));
    }
    Some(Json::Object(selection))
}

fn selection_model(selection: Option<&Json>) -> Option<(String, String)> {
    let object = selection?.as_object()?;
    let provider = object
        .get("providerId")
        .or_else(|| object.get("provider"))
        .and_then(Json::as_str)?;
    let model = object
        .get("modelId")
        .or_else(|| object.get("model"))
        .and_then(Json::as_str)?;
    if provider.trim().is_empty() || model.trim().is_empty() {
        return None;
    }
    Some((provider.trim().to_string(), model.trim().to_string()))
}

pub(crate) fn snapshot_model(
    snapshot: &witcode_v4::snapshot::ConversationSnapshot,
) -> Option<(String, String)> {
    if let Some(selection) = &snapshot.config.model_selection {
        if !selection.provider_id.trim().is_empty() && !selection.model_id.trim().is_empty() {
            return Some((selection.provider_id.clone(), selection.model_id.clone()));
        }
    }
    if !snapshot.config.provider.trim().is_empty() && !snapshot.config.model.trim().is_empty() {
        return Some((
            snapshot.config.provider.clone(),
            snapshot.config.model.clone(),
        ));
    }
    None
}

#[allow(clippy::too_many_arguments)]
fn task_sync_params(
    target: &WorkspaceTarget,
    session_id: &str,
    text: Option<&str>,
    mode: &str,
    model: Option<&(String, String)>,
    thought_level: Option<&str>,
    status: &str,
) -> Json {
    let mut map = Map::new();
    map.insert(
        "sessionId".to_string(),
        Json::String(session_id.to_string()),
    );
    map.insert(
        "workspacePath".to_string(),
        Json::String(target.workspace_path.clone()),
    );
    if let Some(identity) = &target.workspace_identity {
        map.insert(
            "workspaceIdentity".to_string(),
            Json::String(identity.clone()),
        );
    }
    if let Some(text) = text.filter(|text| !text.trim().is_empty()) {
        map.insert("text".to_string(), Json::String(text.to_string()));
    }
    map.insert("mode".to_string(), Json::String(mode.to_string()));
    if let Some((provider, model)) = model {
        map.insert(
            "model".to_string(),
            Json::String(format!("{provider}/{model}")),
        );
    }
    if let Some(thought_level) = thought_level.filter(|value| !value.trim().is_empty()) {
        map.insert(
            "thoughtLevel".to_string(),
            Json::String(thought_level.to_string()),
        );
    }
    map.insert("status".to_string(), Json::String(status.to_string()));
    map.insert("updatedAt".to_string(), Json::from(now_ms()));
    Json::Object(map)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PermissionChoice {
    Allow,
    Deny,
}

/// Maps a renderer `resolveInteraction` answer to the broker decision.
///
/// Only options explicitly advertised by the pending permission interaction
/// with an allow kind map to `Allow`; everything else (deny options, declines,
/// cancels, unknown option ids) fails closed to `Deny`.
fn resolve_permission_choice(
    interaction: &PendingInteraction,
    option_id: Option<&str>,
    action: Option<&str>,
) -> PermissionChoice {
    if matches!(action, Some("decline") | Some("cancel")) {
        return PermissionChoice::Deny;
    }
    if let Some(option_id) = option_id {
        if let InteractionPayload::Permission(payload) = &interaction.payload {
            let option = payload
                .options
                .iter()
                .chain(payload.full_access_option.iter())
                .find(|option| option.option_id == option_id);
            return match option.map(|option| option.kind) {
                Some(PermissionOptionKind::AllowOnce | PermissionOptionKind::AllowAlways) => {
                    PermissionChoice::Allow
                }
                _ => PermissionChoice::Deny,
            };
        }
        return PermissionChoice::Deny;
    }
    if action == Some("accept") {
        PermissionChoice::Allow
    } else {
        PermissionChoice::Deny
    }
}

async fn resolve_interaction_v4(
    service: Arc<WitCodeAgentService>,
    envelope: Json,
    payload: &Json,
    command_id: String,
    session_id: Option<String>,
) -> Result<Value, Error> {
    let Some(session_id) = session_id else {
        return Err(invalid_params("envelope.sessionId is required"));
    };
    let interaction_id = payload
        .get("interactionId")
        .and_then(Json::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| invalid_params("envelope.payload.interactionId must be a non-empty string"))?
        .to_string();
    let answer = payload
        .get("answer")
        .filter(|value| value.is_object())
        .cloned()
        .unwrap_or_else(|| json!({}));
    let snapshot = service.v4_runtime().snapshot(&session_id).await;
    let revision = snapshot.as_ref().map(|s| s.revision).unwrap_or(0);
    let interaction = snapshot.as_ref().and_then(|snapshot| {
        snapshot
            .pending_interactions
            .iter()
            .find(|item| item.interaction_id == interaction_id)
            .cloned()
    });
    let Some(interaction) = interaction else {
        // Preserve the runtime's `proto.interactionNotFound` rejection shape.
        let ack = service.host.v4_runtime.dispatch_command(envelope).await;
        return ack_to_value(ack);
    };
    if matches!(interaction.kind, InteractionKind::UserInput)
        && matches!(
            &interaction.payload,
            InteractionPayload::UserInput(payload)
                if payload
                    .tool_name
                    .as_deref()
                    .is_some_and(witcode_host::is_ask_user_question_tool)
        )
    {
        return resolve_ask_user_question_interaction(
            &service,
            envelope,
            &interaction,
            &answer,
            command_id,
            &session_id,
            &interaction_id,
            revision,
        )
        .await;
    }
    if matches!(interaction.kind, InteractionKind::Permission) {
        let Some(broker) = service.host.interactive_permission_broker.clone() else {
            // Fail closed: never synthesize an allow projection when no real
            // interactive broker can resolve the pending agent request.
            let ack =
                CommandAck::rejected(command_id, "proto.permissionBrokerUnavailable", revision);
            return ack_to_value(ack);
        };
        let option_id = answer
            .get("optionId")
            .and_then(Json::as_str)
            .map(str::to_string);
        let action = answer.get("action").and_then(Json::as_str);
        let free_text = answer
            .get("freeText")
            .and_then(Json::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty());
        let choice = resolve_permission_choice(&interaction, option_id.as_deref(), action);
        let broker_result = match choice {
            PermissionChoice::Allow => witcode_tools::PermissionBrokerResult::allow(),
            PermissionChoice::Deny => witcode_tools::PermissionBrokerResult::deny(
                free_text
                    .map(str::to_string)
                    .unwrap_or_else(|| "Denied by user".to_string()),
            ),
        };
        let mut resolved = broker
            .resolve_permission(&interaction_id, broker_result.clone())
            .await;
        if !resolved {
            // `PermissionRequestedPayload.requestId` is normally the broker key;
            // fall back to the toolCallId binding when an older event omitted it.
            if let InteractionPayload::Permission(permission) = &interaction.payload {
                resolved = broker
                    .resolve_permission(&permission.tool_call_id, broker_result)
                    .await;
            }
        }
        if !resolved {
            let ack = CommandAck::rejected(command_id, "proto.interactionNotFound", revision);
            return ack_to_value(ack);
        }
        let client_id = envelope
            .get("clientId")
            .and_then(Json::as_str)
            .unwrap_or_default()
            .to_string();
        let mut ack = CommandAck::accepted(command_id, revision);
        ack.result = Some(CommandResult::ResolveInteraction {
            resolved_by: ResolvedBy {
                client_id,
                option_id,
            },
        });
        return ack_to_value(ack);
    }
    let ack = service.host.v4_runtime.dispatch_command(envelope).await;
    ack_to_value(ack)
}

/// Resolves an `AskUserQuestion` user-input interaction.
///
/// The permission gate for this interaction is a regular ask request on the
/// interactive `ManualPermissionBroker`, while the answers themselves go to
/// the host `ElicitationBroker` keyed by the same request/tool-call ids.
/// Answers are committed before the permission is allowed so an
/// already-running `AskUserQuestionPort` waiter observes them; if the
/// permission can no longer be resolved, the answers are discarded and the
/// command fails closed (`proto.interactionNotFound`).
#[allow(clippy::too_many_arguments)]
async fn resolve_ask_user_question_interaction(
    service: &Arc<WitCodeAgentService>,
    envelope: Json,
    interaction: &PendingInteraction,
    answer: &Json,
    command_id: String,
    session_id: &str,
    interaction_id: &str,
    revision: i64,
) -> Result<Value, Error> {
    let Some(permission_broker) = service.host.interactive_permission_broker.clone() else {
        // Fail closed: without an interactive broker the tool can never run;
        // never synthesize a successful elicitation.
        let ack = CommandAck::rejected(command_id, "proto.permissionBrokerUnavailable", revision);
        return ack_to_value(ack);
    };
    let InteractionPayload::UserInput(user_input) = &interaction.payload else {
        let ack = CommandAck::rejected(command_id, "proto.interactionNotFound", revision);
        return ack_to_value(ack);
    };
    let Some(tool_call_id) = user_input
        .tool_call_id
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
    else {
        let ack = CommandAck::rejected(command_id, "proto.interactionNotFound", revision);
        return ack_to_value(ack);
    };
    let questions = user_input
        .questions
        .as_ref()
        .and_then(|questions| serde_json::to_value(questions).ok());
    let action = answer.get("action").and_then(Json::as_str);
    let option_id = answer
        .get("optionId")
        .and_then(Json::as_str)
        .map(str::to_string);
    let free_text = answer
        .get("freeText")
        .and_then(Json::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string);
    let declined = matches!(action, Some("decline") | Some("cancel"));

    if declined {
        let reason = free_text.unwrap_or_else(|| "Declined by user".to_string());
        service.host.elicitation_broker.cancel(
            session_id,
            Some(interaction_id),
            Some(&tool_call_id),
            reason.clone(),
        );
        let broker_result = witcode_tools::PermissionBrokerResult::deny(reason);
        let mut resolved = permission_broker
            .resolve_permission(interaction_id, broker_result.clone())
            .await;
        if !resolved {
            resolved = permission_broker
                .resolve_permission(&tool_call_id, broker_result)
                .await;
        }
        if !resolved {
            let ack = CommandAck::rejected(command_id, "proto.interactionNotFound", revision);
            return ack_to_value(ack);
        }
        return resolved_interaction_ack(&envelope, command_id, revision, option_id);
    }

    // `ElicitationDialog` sends `{ action, content: { answers, answer_i,
    // answer } }`; accept-based clients may also put those keys directly on
    // the answer object.
    let content = answer
        .get("content")
        .filter(|value| value.is_object())
        .cloned()
        .unwrap_or_else(|| answer.clone());
    let answers = witcode_host::build_elicitation_answers(questions.as_ref(), &content)
        .unwrap_or_else(|| json!({}));
    if !service.host.elicitation_broker.resolve_answers(
        session_id,
        Some(interaction_id),
        &tool_call_id,
        answers,
    ) {
        // Fail closed: answers for another session/tool call are never used.
        let ack = CommandAck::rejected(command_id, "proto.interactionNotFound", revision);
        return ack_to_value(ack);
    }
    let broker_result = witcode_tools::PermissionBrokerResult::allow();
    let mut resolved = permission_broker
        .resolve_permission(interaction_id, broker_result.clone())
        .await;
    if !resolved {
        resolved = permission_broker
            .resolve_permission(&tool_call_id, broker_result)
            .await;
    }
    if !resolved {
        // The permission gate is gone; the cached answers must not leak into
        // a future tool call with the same id.
        service.host.elicitation_broker.discard(&tool_call_id);
        let ack = CommandAck::rejected(command_id, "proto.interactionNotFound", revision);
        return ack_to_value(ack);
    }
    resolved_interaction_ack(&envelope, command_id, revision, option_id)
}

fn resolved_interaction_ack(
    envelope: &Json,
    command_id: String,
    revision: i64,
    option_id: Option<String>,
) -> Result<Value, Error> {
    let client_id = envelope
        .get("clientId")
        .and_then(Json::as_str)
        .unwrap_or_default()
        .to_string();
    let mut ack = CommandAck::accepted(command_id, revision);
    ack.result = Some(CommandResult::ResolveInteraction {
        resolved_by: ResolvedBy {
            client_id,
            option_id,
        },
    });
    ack_to_value(ack)
}

/// `witcode-rpc` transports integers outside the 32-bit range as JSON floats,
/// so renderer envelopes (`issuedAt = Date.now()`) arrive as `f64` and V4's
/// strict `i64` envelope parser rejects them. Coerce integral floats back to
/// JSON integers before parsing/dispatching.
fn normalize_integral_numbers(value: &mut Json) {
    match value {
        Json::Number(number) => {
            if number.is_f64() {
                if let Some(float) = number.as_f64() {
                    if float.is_finite()
                        && float.fract() == 0.0
                        && float >= i64::MIN as f64
                        && float <= i64::MAX as f64
                    {
                        *number = serde_json::Number::from(float as i64);
                    }
                }
            }
        }
        Json::Array(items) => {
            for item in items {
                normalize_integral_numbers(item);
            }
        }
        Json::Object(map) => {
            for item in map.values_mut() {
                normalize_integral_numbers(item);
            }
        }
        _ => {}
    }
}

/// Upper bound for each opaque JSON field (`topicContext` / `contentParts`)
/// inside `botGroupSource` and for the whole serialized source. Keeps
/// untrusted local RPC/plugin payloads from amplifying memory through repeated
/// clone/serialize passes.
const MAX_BOT_GROUP_SOURCE_OPAQUE_BYTES: usize = 256 * 1024;
const MAX_BOT_GROUP_SOURCE_BYTES: usize = 512 * 1024;

fn validate_bot_group_source_strings(source: &BotGroupInputSource) -> Result<(), String> {
    let non_blank = |value: &str| !value.trim().is_empty();
    for (name, value) in [
        ("botId", source.bot_id.as_str()),
        ("chatId", source.chat_id.as_str()),
        ("senderId", source.sender_id.as_str()),
        ("senderName", source.sender_name.as_str()),
        ("messageId", source.message_id.as_str()),
    ] {
        if !non_blank(value) {
            return Err(format!("{name} must be a non-empty, non-whitespace string"));
        }
    }
    // The host's authorization mapping (`map_bot_group_source`) requires
    // non-blank `threadId` and `authorizationId`; reject missing/blank values
    // here instead of accepting a command the host would later Stop.
    for (name, value) in [
        ("threadId", source.thread_id.as_deref()),
        ("authorizationId", source.authorization_id.as_deref()),
    ] {
        match value {
            None => return Err(format!("{name} is required")),
            Some(value) if !non_blank(value) => {
                return Err(format!("{name} must be a non-empty, non-whitespace string"))
            }
            Some(_) => {}
        }
    }
    for (name, value) in [
        ("appId", source.app_id.as_deref()),
        ("rootMessageId", source.root_message_id.as_deref()),
    ] {
        if let Some(value) = value {
            if !non_blank(value) {
                return Err(format!("{name} must be a non-empty, non-whitespace string"));
            }
        }
    }
    if let Some(identity) = &source.bot_identity {
        if !non_blank(&identity.name) {
            return Err("botIdentity.name must be a non-empty, non-whitespace string".to_string());
        }
        if let Some(open_id) = &identity.open_id {
            if !non_blank(open_id) {
                return Err(
                    "botIdentity.openId must be a non-empty, non-whitespace string".to_string(),
                );
            }
        }
    }
    Ok(())
}

/// Rejects `botGroupSource` placed on commands or fields that do not carry it
/// in the V4 contract (including `createSession.firstInput`), rather than
/// silently ignoring the metadata.
fn validate_bot_group_source_placement(command_type: &str, payload: &Json) -> Result<(), Error> {
    if payload.get("botGroupSource").is_some() && command_type != "sendText" {
        return Err(invalid_params(
            "envelope.payload.botGroupSource is only supported for sendText commands",
        ));
    }
    if command_type == "createSession" {
        if let Some(first_input) = payload.get("firstInput").and_then(Json::as_object) {
            if first_input.contains_key("botGroupSource") {
                return Err(invalid_params(
                    "envelope.payload.firstInput.botGroupSource is not supported; specify botGroupSource on a sendText command",
                ));
            }
        }
    }
    Ok(())
}

/// Parses and strictly validates `payload.botGroupSource` for V4 commands.
///
/// Only `sendText` carries the field in the V4 contract. Absence yields `None`;
/// any present value (including `null` or malformed JSON) must deserialize into
/// a complete `BotGroupInputSource`, pass semantic validation and the stricter
/// non-blank/required-field/size checks, otherwise the command is rejected
/// with `invalidParams` (fail-closed, never silently dropped). Returns the
/// canonical serialized JSON forwarded to the host.
fn parse_bot_group_source(command_type: &str, payload: &Json) -> Result<Option<Json>, Error> {
    let Some(value) = payload.get("botGroupSource") else {
        return Ok(None);
    };
    if command_type != "sendText" {
        return Err(invalid_params(
            "envelope.payload.botGroupSource is only supported for sendText commands",
        ));
    }
    let encoded = serde_json::to_vec(value).map_err(|error| {
        invalid_params(format!(
            "envelope.payload.botGroupSource is invalid: {error}"
        ))
    })?;
    if encoded.len() > MAX_BOT_GROUP_SOURCE_BYTES {
        return Err(invalid_params(format!(
            "envelope.payload.botGroupSource is too large ({} bytes); maximum is {MAX_BOT_GROUP_SOURCE_BYTES} bytes",
            encoded.len()
        )));
    }
    let source = serde_json::from_value::<BotGroupInputSource>(value.clone()).map_err(|error| {
        invalid_params(format!(
            "envelope.payload.botGroupSource is invalid: {error}"
        ))
    })?;
    source.validate().map_err(|error| {
        invalid_params(format!(
            "envelope.payload.botGroupSource is invalid: {error}"
        ))
    })?;
    validate_bot_group_source_strings(&source).map_err(|error| {
        invalid_params(format!(
            "envelope.payload.botGroupSource is invalid: {error}"
        ))
    })?;
    for (field, opaque) in [
        ("topicContext", source.topic_context.as_ref()),
        ("contentParts", source.content_parts.as_ref()),
    ] {
        if let Some(opaque) = opaque {
            let bytes = serde_json::to_vec(opaque)
                .map_err(|error| {
                    invalid_params(format!(
                        "envelope.payload.botGroupSource.{field} is invalid: {error}"
                    ))
                })?
                .len();
            if bytes > MAX_BOT_GROUP_SOURCE_OPAQUE_BYTES {
                return Err(invalid_params(format!(
                    "envelope.payload.botGroupSource.{field} is too large ({bytes} bytes); maximum is {MAX_BOT_GROUP_SOURCE_OPAQUE_BYTES} bytes"
                )));
            }
        }
    }
    serde_json::to_value(&source).map(Some).map_err(|error| {
        invalid_params(format!(
            "envelope.payload.botGroupSource could not be normalized: {error}"
        ))
    })
}

async fn send_conversation_command_v4(
    service: Arc<WitCodeAgentService>,
    mut params: Json,
) -> Result<Value, Error> {
    normalize_integral_numbers(&mut params);
    let envelope = params
        .get("envelope")
        .filter(|value| value.is_object())
        .cloned()
        .unwrap_or_else(|| params.clone());
    let Some(envelope_obj) = envelope.as_object() else {
        return Err(invalid_params("command envelope must be an object"));
    };
    let command_id = envelope_obj
        .get("commandId")
        .and_then(Json::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| invalid_params("envelope.commandId must be a non-empty string"))?
        .to_string();
    let command_type = envelope_obj
        .get("type")
        .and_then(Json::as_str)
        .ok_or_else(|| invalid_params("envelope.type must be a string"))?
        .to_string();
    let session_id = envelope_obj
        .get("sessionId")
        .and_then(Json::as_str)
        .map(str::to_string);
    let payload = envelope_obj
        .get("payload")
        .filter(|value| value.is_object())
        .cloned()
        .unwrap_or_else(|| json!({}));
    validate_bot_group_source_placement(&command_type, &payload)?;

    match command_type.as_str() {
        "createSession" => {
            let target =
                command_workspace_target(&service, &params, &envelope, session_id.as_deref())
                    .ok_or_else(|| invalid_params("workspacePath is required"))?;
            let config = payload.get("config").and_then(Json::as_object);
            let mode = config
                .and_then(|cfg| cfg.get("mode"))
                .and_then(Json::as_str)
                .map(|value| value.to_string())
                .unwrap_or_else(|| {
                    if config
                        .and_then(|cfg| cfg.get("planEnabled"))
                        .and_then(Json::as_bool)
                        == Some(true)
                    {
                        "plan".to_string()
                    } else {
                        "build".to_string()
                    }
                });
            let first_input = payload
                .get("firstInput")
                .filter(|value| value.is_object())
                .filter(|first| {
                    first
                        .get("text")
                        .and_then(Json::as_str)
                        .is_some_and(|text| !text.trim().is_empty())
                });
            // Draft prewarm createSession (no firstInput) stays an in-memory
            // deferred draft in witcode-session; only a session with first input
            // is persisted immediately.
            let deferred_draft = first_input.is_none();
            let selection = config
                .and_then(|cfg| cfg.get("modelSelection"))
                .filter(|value| value.is_object())
                .cloned()
                .or_else(|| {
                    let provider = config
                        .and_then(|cfg| cfg.get("provider"))
                        .and_then(Json::as_str)?;
                    let model = config
                        .and_then(|cfg| cfg.get("model"))
                        .and_then(Json::as_str)?;
                    Some(json!({"providerId": provider, "modelId": model}))
                });
            let thought = config
                .and_then(|cfg| cfg.get("thought"))
                .and_then(Json::as_str)
                .map(str::to_string);
            let requested_session_id = payload
                .get("sessionId")
                .and_then(Json::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_string);
            let create_session_id = requested_session_id
                .clone()
                .unwrap_or_else(|| format!("sess_{}", uuid::Uuid::new_v4()));

            let mut create = Map::new();
            create.insert(
                "workspacePath".to_string(),
                Json::String(target.workspace_path.clone()),
            );
            if let Some(identity) = &target.workspace_identity {
                create.insert(
                    "workspaceIdentity".to_string(),
                    Json::String(identity.clone()),
                );
            }
            create.insert(
                "sessionId".to_string(),
                Json::String(create_session_id.clone()),
            );
            create.insert(
                "persistence".to_string(),
                Json::String(
                    if deferred_draft {
                        "deferred"
                    } else {
                        "immediate"
                    }
                    .to_string(),
                ),
            );
            create.insert("mode".to_string(), Json::String(mode.clone()));
            if let Some(selection) = &selection {
                create.insert("model".to_string(), selection.clone());
            }
            if let Some(thought) = &thought {
                create.insert("thoughtLevel".to_string(), Json::String(thought.clone()));
            }
            let create_params = Json::Object(create);
            ensure_workspace_ready(&service, &target, &create_params).await?;
            let snapshot = service
                .host
                .session_service
                .create_session(&create_params)
                .await?;
            let created_session_id = snapshot
                .pointer("/session/sessionId")
                .and_then(Json::as_str)
                .map(str::to_string)
                .unwrap_or_else(|| create_session_id.clone());
            if created_session_id.is_empty() {
                return Err(plain("createSession command did not return a sessionId"));
            }

            if deferred_draft {
                // witcode-session keeps deferred drafts out of SQLite, but the UI
                // subscribes to the prewarm session right away. Create the
                // matching in-memory V4 session (projection snapshot only) so the
                // draft conversation topic exists before promotion.
                let mut v4_payload = payload.as_object().cloned().unwrap_or_default();
                v4_payload.insert(
                    "workspaceId".to_string(),
                    Json::String(target.workspace_key.clone()),
                );
                v4_payload.insert(
                    "cwd".to_string(),
                    Json::String(target.workspace_path.clone()),
                );
                v4_payload.insert(
                    "sessionId".to_string(),
                    Json::String(created_session_id.clone()),
                );
                v4_payload.remove("firstInput");
                let mut v4_config = config.cloned().unwrap_or_default();
                v4_config.insert("mode".to_string(), Json::String(mode.clone()));
                if mode == "plan" {
                    v4_config.insert("planEnabled".to_string(), Json::Bool(true));
                }
                if let Some(selection) = &selection {
                    if !v4_config.contains_key("modelSelection") {
                        v4_config.insert("modelSelection".to_string(), selection.clone());
                    }
                }
                if let Some(thought) = &thought {
                    if !v4_config.contains_key("thought") {
                        v4_config.insert("thought".to_string(), Json::String(thought.clone()));
                    }
                }
                v4_payload.insert("config".to_string(), Json::Object(v4_config));
                let mut v4_envelope = envelope.clone();
                if let Some(object) = v4_envelope.as_object_mut() {
                    object.insert("payload".to_string(), Json::Object(v4_payload));
                    object.insert("sessionId".to_string(), Json::Null);
                }
                let ack = service.host.v4_runtime.dispatch_command(v4_envelope).await;
                if !matches!(
                    ack.status,
                    CommandAckStatus::Accepted
                        | CommandAckStatus::Duplicate
                        | CommandAckStatus::Noop
                ) {
                    let _ = service
                        .host
                        .session_service
                        .close_deferred_draft_session(&session_target_params(
                            &target,
                            &created_session_id,
                        ))
                        .await;
                    return ack_to_value(ack);
                }
                let revision = ack.revision_at_decision.max(snapshot_revision(&snapshot));
                // Only cache the session → workspace binding after the V4
                // runtime accepted the draft; a rejected dispatch must not
                // leave a mapping behind.
                service.record_session_workspace(&created_session_id, &target.workspace_key);
                service.set_session_lifecycle(
                    &created_session_id,
                    &target.workspace_key,
                    "ready",
                    None,
                    Some(revision),
                );
                return ack_to_value(ack);
            }

            service.record_session_workspace(&created_session_id, &target.workspace_key);
            let revision = snapshot_revision(&snapshot);
            service.set_session_lifecycle(
                &created_session_id,
                &target.workspace_key,
                "ready",
                None,
                Some(revision),
            );
            let mut input_ack = None;
            if let Some(first) = first_input {
                if let Some(text) = first
                    .get("text")
                    .and_then(Json::as_str)
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                {
                    let input_id = format!("input_{}", uuid::Uuid::new_v4());
                    let message_id = format!("message_{}", uuid::Uuid::new_v4());
                    let model = selection_model(first.get("modelSelection"))
                        .or_else(|| selection_model(selection.as_ref()));
                    let plan_enabled = first
                        .get("planEnabled")
                        .and_then(Json::as_bool)
                        .unwrap_or(false);
                    let turn_mode = if plan_enabled {
                        CollaborationMode::Plan
                    } else {
                        parse_mode(first.get("mode").and_then(Json::as_str))
                    };
                    let attachments = parse_turn_attachments(
                        &json!({"attachments": first.get("attachments").cloned().unwrap_or(Json::Null)}),
                    );
                    let sync_thought = first
                        .get("thought")
                        .and_then(Json::as_str)
                        .or(thought.as_deref());
                    service.sync_task_index(task_sync_params(
                        &target,
                        &created_session_id,
                        Some(text),
                        turn_mode.as_str(),
                        model.as_ref(),
                        sync_thought,
                        "running",
                    ));
                    let cancel = CancelToken::new();
                    start_turn_task(
                        service.clone(),
                        target.clone(),
                        created_session_id.clone(),
                        text.to_string(),
                        model,
                        turn_mode,
                        attachments,
                        cancel,
                        format!("turn_{}", uuid::Uuid::new_v4()),
                        TurnOrigin {
                            command_id: Some(command_id.clone()),
                            bot_group_source: None,
                        },
                    );
                    input_ack = Some(SessionCreatedInputAck {
                        delivery: InputDelivery::StartNow,
                        input_id,
                        message_id: Some(message_id),
                    });
                }
            }
            let mut ack = CommandAck::accepted(command_id, revision);
            ack.result = Some(CommandResult::CreateSession {
                session_id: created_session_id,
                input: input_ack,
            });
            ack_to_value(ack)
        }
        "sendText" | "sendGoalCommand" => {
            let target =
                command_workspace_target(&service, &params, &envelope, session_id.as_deref())
                    .ok_or_else(|| invalid_params("workspacePath is required"))?;
            let session_id = session_id
                .clone()
                .ok_or_else(|| invalid_params("envelope.sessionId is required"))?;
            let text = payload
                .get("text")
                .and_then(Json::as_str)
                .unwrap_or("")
                .to_string();
            if text.trim().is_empty() {
                return Err(invalid_params(
                    "envelope.payload.text must be a non-empty string",
                ));
            }
            // Validate origin metadata before any side effect (session resume,
            // draft promotion, task-index sync or turn spawn).
            let bot_group_source = parse_bot_group_source(&command_type, &payload)?;
            // Cold-start path: resume the persisted session and rebuild its
            // conversation projection before accepting the next turn.
            if let Err(error) = ensure_v4_session(&service, &target, &session_id).await {
                if error.to_string().contains("Session not found") {
                    let ack = CommandAck::rejected(command_id, "proto.sessionNotFound", 0);
                    return ack_to_value(ack);
                }
                return Err(error);
            }
            let Some(snapshot) = service.v4_runtime().snapshot(&session_id).await else {
                let ack = CommandAck::rejected(command_id, "proto.sessionNotFound", 0);
                return ack_to_value(ack);
            };
            let revision = snapshot.revision;
            let plan_enabled = match payload.get("planEnabled").and_then(Json::as_bool) {
                Some(true) => true,
                Some(false) => false,
                None => snapshot.config.plan_enabled.unwrap_or(false),
            };
            let mode = if plan_enabled {
                CollaborationMode::Plan
            } else if let Some(mode) = payload.get("mode").and_then(Json::as_str) {
                parse_mode(Some(mode))
            } else {
                parse_mode(Some(snapshot.config.mode.as_str()))
            };
            let model = selection_model(payload.get("modelSelection"))
                .or_else(|| snapshot_model(&snapshot))
                .or_else(|| {
                    let provider = payload.get("providerId").and_then(Json::as_str)?;
                    let model = payload.get("modelId").and_then(Json::as_str)?;
                    Some((provider.to_string(), model.to_string()))
                });
            let attachments = parse_turn_attachments(
                &json!({"attachments": payload.get("attachments").cloned().unwrap_or(Json::Null)}),
            );
            // Promote an in-memory draft before running the first turn so the
            // session row is durable and can be mirrored into the task index.
            service
                .host
                .session_service
                .promote_deferred_draft_session(&session_target_params(&target, &session_id))
                .await?;
            let sync_thought = payload
                .get("thought")
                .and_then(Json::as_str)
                .unwrap_or(snapshot.config.thought.as_str());
            service.sync_task_index(task_sync_params(
                &target,
                &session_id,
                Some(&text),
                mode.as_str(),
                model.as_ref(),
                Some(sync_thought),
                "running",
            ));
            let cancel = CancelToken::new();
            let input_id = format!("input_{}", uuid::Uuid::new_v4());
            let message_id = format!("message_{}", uuid::Uuid::new_v4());
            start_turn_task(
                service.clone(),
                target,
                session_id,
                text,
                model,
                mode,
                attachments,
                cancel,
                format!("turn_{}", uuid::Uuid::new_v4()),
                TurnOrigin {
                    command_id: Some(command_id.clone()),
                    bot_group_source,
                },
            );
            let mut ack = CommandAck::accepted(command_id, revision);
            ack.result = Some(CommandResult::InputAccepted {
                delivery: InputDelivery::StartNow,
                input_id,
                message_id: Some(message_id),
            });
            ack_to_value(ack)
        }
        "compact" => {
            let target =
                command_workspace_target(&service, &params, &envelope, session_id.as_deref())
                    .ok_or_else(|| invalid_params("workspacePath is required"))?;
            let session_id = session_id
                .clone()
                .ok_or_else(|| invalid_params("envelope.sessionId is required"))?;
            if let Err(error) = ensure_v4_session(&service, &target, &session_id).await {
                if error.to_string().contains("Session not found") {
                    let ack = CommandAck::rejected(command_id, "proto.sessionNotFound", 0);
                    return ack_to_value(ack);
                }
                return Err(error);
            }
            let Some(snapshot) = service.v4_runtime().snapshot(&session_id).await else {
                let ack = CommandAck::rejected(command_id, "proto.sessionNotFound", 0);
                return ack_to_value(ack);
            };
            let revision = snapshot.revision;
            // One compaction at a time. The native runtime has no operation
            // queue, so a duplicate is rejected with the upstream
            // `compactOperationLock` reason and a running turn with
            // `activeTurn` (never silently dropped).
            let busy = {
                let state = service.lock_inner();
                if state.compact_operations.contains_key(&session_id) {
                    Some((
                        "compactOperationLock",
                        "Compact is already running or queued",
                    ))
                } else if state.active_turns.contains_key(&session_id) {
                    Some(("activeTurn", "Cannot compact while a turn is running"))
                } else {
                    None
                }
            };
            if let Some((reason_code, message)) = busy {
                let mut ack = CommandAck::rejected(command_id, reason_code, revision);
                ack.message = Some(message.to_string());
                return ack_to_value(ack);
            }
            // The model selection submitted with the command is frozen for the
            // summary request (falling back to the session's current model).
            let model = selection_model(payload.get("modelSelection"))
                .or_else(|| snapshot_model(&snapshot));
            let Some((provider_id, model_id)) = model else {
                let mut ack = CommandAck::rejected(command_id, "modelUnavailable", revision);
                ack.message = Some("No model selection is available for compaction".to_string());
                return ack_to_value(ack);
            };
            let resolved = match service
                .host
                .agent
                .resolve_model(
                    std::path::Path::new(&target.workspace_path),
                    &session_id,
                    Some(&AgentModelRef {
                        provider_id: provider_id.clone(),
                        model_id: model_id.clone(),
                    }),
                )
                .await
            {
                Ok(resolved) => resolved,
                Err(error) => {
                    let mut ack = CommandAck::rejected(command_id, "modelUnavailable", revision);
                    ack.message = Some(error.message);
                    return ack_to_value(ack);
                }
            };
            let mode = if snapshot.config.plan_enabled == Some(true) {
                CollaborationMode::Plan
            } else {
                parse_mode(Some(snapshot.config.mode.as_str()))
            };
            let operation_id = format!("compact_{}", uuid::Uuid::new_v4());
            let cancel = CancelToken::new();
            let mut request = AgentCompactRequest::new(
                std::path::PathBuf::from(&target.workspace_path),
                session_id.clone(),
            )
            .with_mode(mode)
            .with_cancel(cancel.clone())
            .with_model(resolved.provider_id.clone(), resolved.model_id.clone());
            if let Some(identity) = &target.workspace_identity {
                request = request.with_workspace_identity(identity.clone());
            }
            service.lock_inner().compact_operations.insert(
                session_id.clone(),
                crate::state::CompactOperation {
                    operation_id: operation_id.clone(),
                    input_id: None,
                    cancel,
                },
            );
            start_compact_task(service.clone(), target, session_id, request, operation_id);
            ack_to_value(CommandAck::accepted(command_id, revision))
        }
        "stop" => {
            let session_id = session_id
                .clone()
                .ok_or_else(|| invalid_params("envelope.sessionId is required"))?;
            // Cancel descendants before the parent turn so a foreground
            // subagent cannot outlive the session stop.
            cancel_session_subagents(&service, &session_id);
            let revision = service
                .v4_runtime()
                .snapshot(&session_id)
                .await
                .map(|snapshot| snapshot.revision)
                .unwrap_or(0);
            let active_turn = service.lock_inner().active_turns.remove(&session_id);
            let cancelled_turn_id = active_turn.as_ref().map(|turn| turn.turn_id.clone());
            if let Some(turn) = &active_turn {
                turn.cancel.cancel();
            }
            if let Some(operation) = service.lock_inner().compact_operations.remove(&session_id) {
                operation.cancel.cancel();
            }
            if let Some(cancelled_turn_id) = cancelled_turn_id {
                // A cancelled turn normally emits its own `turn_complete`; if a
                // blocking tool/provider ignores cancellation, synthesize the
                // interrupted terminal after a short grace period so the UI is
                // never left in Running. If a newer turn took over the session,
                // leave the projection to that turn.
                let fallback_service = Arc::clone(&service);
                let fallback_session_id = session_id.clone();
                if let Ok(handle) = tokio::runtime::Handle::try_current() {
                    handle.spawn(async move {
                        tokio::time::sleep(Duration::from_millis(STOP_SETTLE_GRACE_MS)).await;
                        let superseded = {
                            let state = fallback_service.lock_inner();
                            state
                                .active_turns
                                .get(&fallback_session_id)
                                .is_some_and(|turn| turn.turn_id != cancelled_turn_id)
                        };
                        if superseded {
                            return;
                        }
                        if fallback_service
                            .settle_stuck_v4_turn(
                                &fallback_session_id,
                                StuckTurnSettlement::Interrupted,
                            )
                            .await
                        {
                            tracing::info!(
                                session_id = %fallback_session_id,
                                "settled stuck V4 turn projection after stop grace period"
                            );
                        }
                    });
                }
            } else if service
                .settle_stuck_v4_turn(&session_id, StuckTurnSettlement::Interrupted)
                .await
            {
                // Orphan Running projection: no live turn owns this session
                // (e.g. restored after a lost task/process), but the projection
                // still shows Running/Stop. Settle it immediately and let the
                // V4 publisher + frame pump notify subscribers.
                tracing::info!(
                    session_id = %session_id,
                    "settled orphan Running V4 projection on stop"
                );
            }
            let ack = CommandAck::accepted(command_id, revision);
            ack_to_value(ack)
        }
        "stopSubagent" => stop_subagent_command(service, command_id, session_id, &payload).await,
        "resolveInteraction" => {
            resolve_interaction_v4(service, envelope.clone(), &payload, command_id, session_id)
                .await
        }
        "deleteSession" => {
            let session_id = session_id
                .clone()
                .ok_or_else(|| invalid_params("envelope.sessionId is required"))?;
            // Deleting a session must not leave running child turns behind.
            cancel_session_subagents(&service, &session_id);
            if let Some(target) =
                command_workspace_target(&service, &params, &envelope, Some(&session_id))
            {
                let _ = service
                    .host
                    .session_service
                    .close_deferred_draft_session(&session_target_params(&target, &session_id))
                    .await;
            }
            let ack = service
                .host
                .v4_runtime
                .dispatch_command(envelope.clone())
                .await;
            ack_to_value(ack)
        }
        "switchModelConfig" => {
            // The V4 runtime remains the CAS authority. On success, mirror the
            // applied selection into the native session store so a cold resume
            // recreates the session with the model the user actually selected.
            let ack = service
                .host
                .v4_runtime
                .dispatch_command(envelope.clone())
                .await;
            persist_switch_model_config(
                &service,
                &params,
                &envelope,
                session_id.as_deref(),
                &payload,
                &ack,
            )
            .await;
            ack_to_value(ack)
        }
        _ => {
            let ack = service
                .host
                .v4_runtime
                .dispatch_command(envelope.clone())
                .await;
            ack_to_value(ack)
        }
    }
}

async fn query_conversation_commands_v4(
    service: Arc<WitCodeAgentService>,
    params: Json,
) -> Result<Value, Error> {
    let query: CommandsQueryParams = serde_json::from_value(params.clone())
        .map_err(|error| invalid_params(format!("invalid commands query: {error}")))?;
    let result = service
        .host
        .v4_runtime
        .query_commands(&query)
        .await
        .map_err(|error| plain(format!("queryConversationCommandsV4 failed: {error}")))?;
    ok(serde_json::to_value(&result).unwrap_or(Json::Null))
}

async fn query_command_result(
    service: Arc<WitCodeAgentService>,
    params: Json,
) -> Result<Value, Error> {
    let _target = service.workspace_target(&params)?;
    let key = if let Some(value) = params.get("key") {
        let object = value
            .as_object()
            .ok_or_else(|| invalid_params("key must be an object"))?;
        for field in object.keys() {
            if !matches!(field.as_str(), "sessionId" | "commandId") {
                return Err(invalid_params(format!(
                    "key has unexpected field `{field}`"
                )));
            }
        }
        let command_id = object
            .get("commandId")
            .and_then(Json::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .ok_or_else(|| invalid_params("key.commandId must be a non-empty string"))?
            .to_string();
        let session_id = match object.get("sessionId") {
            None | Some(Json::Null) => None,
            Some(Json::String(text)) if !text.trim().is_empty() => Some(text.trim().to_string()),
            Some(_) => {
                return Err(invalid_params(
                    "key.sessionId must be a non-empty string or null",
                ))
            }
        };
        CommandKey {
            session_id,
            command_id,
        }
    } else {
        let command_id = req_non_empty_str(&params, "commandId")?.to_string();
        let session_id = opt_str(&params, "sessionId")
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty());
        CommandKey {
            session_id,
            command_id,
        }
    };
    let query = CommandsQueryParams {
        commands: vec![key],
        clock: None,
    };
    let result = service
        .host
        .v4_runtime
        .query_commands(&query)
        .await
        .map_err(|error| plain(format!("queryCommandResult failed: {error}")))?;
    let value = result
        .results
        .first()
        .map(|item| serde_json::to_value(&item.result).unwrap_or_else(|_| json!("unknown")))
        .unwrap_or_else(|| json!("unknown"));
    ok(value)
}

// ── conversation queries ───────────────────────────────────────────────────

async fn conversation_rows_range_v4(
    service: Arc<WitCodeAgentService>,
    params: Json,
) -> Result<Value, Error> {
    let target = service.workspace_target(&params)?;
    let session_id = req_non_empty_str(&params, "sessionId")?.to_string();
    let limit = req_i64(&params, "limit")?;
    if !(1..=200).contains(&limit) {
        return Err(invalid_params("limit must be between 1 and 200"));
    }
    let before_row_id = opt_i64(&params, "beforeRowId");
    if let Some(before) = before_row_id {
        if before < 0 {
            return Err(invalid_params("beforeRowId must be non-negative"));
        }
    }
    let resident_only = match params.get("residency") {
        None | Some(Json::Null) => false,
        Some(Json::String(value)) if value == "resident-only" => true,
        Some(_) => {
            return Err(invalid_params(
                "residency must be resident-only when provided",
            ))
        }
    };
    if resident_only {
        match session_workspace_ownership(&service, &target, &session_id) {
            SessionWorkspaceOwnership::Conflict => {
                return Err(plain(format!("Session not found: {session_id}")));
            }
            SessionWorkspaceOwnership::Unknown => {
                return Err(plain(format!(
                    "session is not resident: {session_id} (proto.sessionNotResident)"
                )));
            }
            SessionWorkspaceOwnership::Owned => {
                if service.v4_runtime().snapshot(&session_id).await.is_none() {
                    return Err(plain(format!(
                        "session is not resident: {session_id} (proto.sessionNotResident)"
                    )));
                }
            }
        }
    } else {
        ensure_v4_session(&service, &target, &session_id).await?;
    }
    let Some(snapshot) = service.v4_runtime().snapshot(&session_id).await else {
        return Err(plain(format!("Session not found: {session_id}")));
    };
    if resident_only {
        service.record_session_workspace(&session_id, &target.workspace_key);
    }
    let mut rows: Vec<&ConversationRow> = snapshot
        .rows
        .window
        .iter()
        .filter(|row| {
            before_row_id
                .map(|before| row.row_id() < before)
                .unwrap_or(true)
        })
        .collect();
    rows.sort_by_key(|row| row.row_id());
    let has_more = rows.len() > limit as usize;
    if has_more {
        let start = rows.len() - limit as usize;
        rows = rows[start..].to_vec();
    }
    let wire_rows: Vec<ConversationRowOrUnreadable> = rows
        .into_iter()
        .cloned()
        .map(ConversationRowOrUnreadable::Wire)
        .collect();
    let result = RowsRangeResult {
        rows: wire_rows,
        at_seq: snapshot.seq,
        at_revision: snapshot.revision,
        at_log_epoch: snapshot.log_epoch.clone(),
        has_more,
    };
    ok(serde_json::to_value(&result).unwrap_or(Json::Null))
}

fn has_plan_markdown(row: &ToolCallRow) -> bool {
    if let Some(input) = &row.input {
        if input
            .get("plan")
            .and_then(Json::as_str)
            .map(|plan| !plan.trim().is_empty())
            .unwrap_or(false)
        {
            return true;
        }
    }
    if !row.input_text.trim().is_empty() {
        if let Ok(Json::Object(parsed)) = serde_json::from_str::<Json>(&row.input_text) {
            if parsed
                .get("plan")
                .and_then(Json::as_str)
                .map(|plan| !plan.trim().is_empty())
                .unwrap_or(false)
            {
                return true;
            }
        }
    }
    false
}

async fn conversation_plans_v4(
    service: Arc<WitCodeAgentService>,
    params: Json,
) -> Result<Value, Error> {
    let target = service.workspace_target(&params)?;
    let session_id = req_non_empty_str(&params, "sessionId")?.to_string();
    ensure_v4_session(&service, &target, &session_id).await?;
    let Some(snapshot) = service.v4_runtime().snapshot(&session_id).await else {
        return Err(plain(format!("Session not found: {session_id}")));
    };
    let mut plans: Vec<ToolCallRow> = snapshot
        .rows
        .window
        .iter()
        .filter_map(|row| match row {
            ConversationRow::ToolCall(tool)
                if tool.tool_name == "ExitPlanMode"
                    && matches!(
                        tool.status,
                        ToolCallStatus::Success | ToolCallStatus::Error | ToolCallStatus::Cancelled
                    )
                    && has_plan_markdown(tool) =>
            {
                Some(tool.clone())
            }
            _ => None,
        })
        .collect();
    plans.sort_by_key(|plan| std::cmp::Reverse(plan.base.row_id));
    let result = PlansResult {
        plans,
        at_seq: snapshot.seq,
        at_log_epoch: snapshot.log_epoch.clone(),
    };
    ok(serde_json::to_value(&result).unwrap_or(Json::Null))
}

async fn conversation_input_prediction_v4(
    _service: Arc<WitCodeAgentService>,
    params: Json,
) -> Result<Value, Error> {
    let mut result = Map::new();
    result.insert("decision".to_string(), json!("unavailable"));
    result.insert("candidates".to_string(), json!([]));
    result.insert("topConfidence".to_string(), json!(0));
    if let Some(request_id) = opt_str(&params, "requestId") {
        result.insert("requestId".to_string(), Json::String(request_id));
    }
    ok(Json::Object(result))
}

const BACKGROUND_BASH_OUTPUT_MAX_BYTES: usize = 8192;

fn truncate_output_bytes(bytes: &[u8], limit: usize) -> (String, bool) {
    if bytes.len() <= limit {
        return (String::from_utf8_lossy(bytes).into_owned(), false);
    }
    let mut end = limit;
    while end > 0 && (bytes[end] & 0b1100_0000) == 0b1000_0000 {
        end -= 1;
    }
    (String::from_utf8_lossy(&bytes[..end]).into_owned(), true)
}

async fn background_bash_output_v4(
    service: Arc<WitCodeAgentService>,
    params: Json,
) -> Result<Value, Error> {
    let target = service.workspace_target(&params)?;
    let session_id = req_non_empty_str(&params, "sessionId")?.to_string();
    let work_id = req_non_empty_str(&params, "workId")?.to_string();
    let Some(snapshot) = service.host.agent.background_tasks().snapshot(&work_id) else {
        return ok(json!({
            "kind": "unavailable",
            "workId": work_id,
            "code": "task_not_found",
        }));
    };
    // Fail closed: a background task without a recorded owning session must
    // never be readable by passing an arbitrary sessionId.
    let Some(task_session_id) = snapshot
        .session_id
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    else {
        return ok(json!({
            "kind": "unavailable",
            "workId": work_id,
            "code": "session_mismatch",
        }));
    };
    if task_session_id != session_id {
        return ok(json!({
            "kind": "unavailable",
            "workId": work_id,
            "code": "session_mismatch",
        }));
    }
    // The task's recorded session must itself be owned by the requested
    // workspace; unknown/unverified sessions fail closed like a mismatch.
    if session_workspace_ownership(&service, &target, &session_id)
        != SessionWorkspaceOwnership::Owned
    {
        return ok(json!({
            "kind": "unavailable",
            "workId": work_id,
            "code": "session_mismatch",
        }));
    }
    let status = match snapshot.status.as_str() {
        "running" => "running",
        "completed" | "done" | "success" => "completed",
        "failed" | "error" => "failed",
        "timed_out" | "timeout" => "timed_out",
        "stopped" | "cancelled" | "canceled" => "cancelled",
        "spawn_error" => "spawn_error",
        _ => {
            if snapshot.finished {
                if snapshot.exit_code == Some(0) {
                    "completed"
                } else {
                    "failed"
                }
            } else {
                "running"
            }
        }
    };
    if snapshot.output_path.trim().is_empty() {
        return ok(json!({
            "kind": "unavailable",
            "workId": work_id,
            "code": "output_path_missing",
        }));
    }
    // Bound the read itself: never load more than `limit + 1` bytes even if the
    // log file was externally replaced with something huge.
    let read_limit = (BACKGROUND_BASH_OUTPUT_MAX_BYTES as u64).saturating_add(1);
    let read_result = (|| -> std::io::Result<Vec<u8>> {
        let file = std::fs::File::open(&snapshot.output_path)?;
        let metadata = file.metadata()?;
        if !metadata.is_file() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "output path is not a regular file",
            ));
        }
        let mut buffer = Vec::with_capacity(read_limit.min(metadata.len()) as usize);
        file.take(read_limit).read_to_end(&mut buffer)?;
        Ok(buffer)
    })();
    let bytes = match read_result {
        Ok(bytes) => bytes,
        Err(error) => {
            let code = if error.kind() == std::io::ErrorKind::NotFound {
                "output_missing"
            } else {
                "output_read_error"
            };
            return ok(json!({
                "kind": "read_failed",
                "workId": work_id,
                "code": code,
            }));
        }
    };
    let (output, truncated) = truncate_output_bytes(&bytes, BACKGROUND_BASH_OUTPUT_MAX_BYTES);
    // Never expose the host-local absolute log path; only its basename.
    let output_name = Path::new(&snapshot.output_path)
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .filter(|name| !name.trim().is_empty())
        .unwrap_or_else(|| "output.log".to_string());
    service.record_session_workspace(&session_id, &target.workspace_key);
    ok(json!({
        "kind": "output",
        "workId": work_id,
        "status": status,
        "output": output,
        "truncated": truncated,
        "outputPath": output_name,
    }))
}

struct DerivedFileChange {
    path: String,
    additions: u64,
    deletions: u64,
    write_count: u64,
    tool_names: Vec<String>,
    operation_count: u64,
}

fn lines_in(value: Option<&Json>) -> u64 {
    value
        .and_then(Json::as_str)
        .map(|text| text.lines().count() as u64)
        .unwrap_or(0)
}

fn derive_file_changes(
    snapshot: &witcode_v4::snapshot::ConversationSnapshot,
    turn_id: Option<&str>,
) -> Vec<DerivedFileChange> {
    let mut by_path: BTreeMap<String, DerivedFileChange> = BTreeMap::new();
    for row in &snapshot.rows.window {
        if let Some(turn_id) = turn_id {
            if row.turn_id() != turn_id {
                continue;
            }
        }
        let ConversationRow::ToolCall(tool) = row else {
            continue;
        };
        if tool.status != ToolCallStatus::Success {
            continue;
        }
        let lower = tool.tool_name.to_ascii_lowercase();
        let is_write = matches!(
            lower.as_str(),
            "write" | "write_file" | "writefile" | "create_file" | "createfile"
        );
        let is_edit = matches!(
            lower.as_str(),
            "edit"
                | "edit_file"
                | "editfile"
                | "multiedit"
                | "multi_edit"
                | "str_replace"
                | "str_replace_editor"
                | "replace_in_file"
        );
        if !is_write && !is_edit {
            continue;
        }
        let input = tool.input.clone().or_else(|| {
            serde_json::from_str::<Json>(&tool.input_text)
                .ok()
                .filter(Json::is_object)
        });
        let Some(input) = input.and_then(|value| value.as_object().cloned()) else {
            continue;
        };
        let path = [
            "file_path",
            "filePath",
            "path",
            "target_file",
            "filename",
            "file",
        ]
        .iter()
        .find_map(|key| input.get(*key).and_then(Json::as_str))
        .map(str::to_string);
        let Some(path) = path else {
            continue;
        };
        let (additions, deletions) = if is_write {
            (
                lines_in(input.get("content").or_else(|| input.get("file_text"))),
                0,
            )
        } else {
            let add = lines_in(
                input
                    .get("new_string")
                    .or_else(|| input.get("newString"))
                    .or_else(|| input.get("replacement"))
                    .or_else(|| input.get("content")),
            );
            let del = lines_in(
                input
                    .get("old_string")
                    .or_else(|| input.get("oldString"))
                    .or_else(|| input.get("old_str")),
            );
            (add, del)
        };
        let entry = by_path
            .entry(path.clone())
            .or_insert_with(|| DerivedFileChange {
                path,
                additions: 0,
                deletions: 0,
                write_count: 0,
                tool_names: Vec::new(),
                operation_count: 0,
            });
        entry.additions += additions;
        entry.deletions += deletions;
        entry.write_count += 1;
        entry.operation_count += 1;
        if !entry.tool_names.contains(&tool.tool_name) {
            entry.tool_names.push(tool.tool_name.clone());
        }
    }
    by_path.into_values().collect()
}

fn parse_file_query_target(
    params: &Json,
) -> Result<(String, ConversationRowTarget, i64, String), Error> {
    let session_id = req_non_empty_str(params, "sessionId")?.to_string();
    let target_value = params
        .get("target")
        .ok_or_else(|| invalid_params("target is required"))?;
    let target_object = target_value
        .as_object()
        .ok_or_else(|| invalid_params("target must be an object"))?;
    for field in target_object.keys() {
        if !matches!(field.as_str(), "rowId" | "entityId") {
            return Err(invalid_params(format!(
                "target has unexpected field `{field}`"
            )));
        }
    }
    let row_id = target_object
        .get("rowId")
        .and_then(Json::as_i64)
        .ok_or_else(|| invalid_params("target.rowId must be an integer"))?;
    if row_id < 0 {
        return Err(invalid_params("target.rowId must be non-negative"));
    }
    let entity_id = target_object
        .get("entityId")
        .and_then(Json::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| invalid_params("target.entityId must be a non-empty string"))?
        .to_string();
    let target = ConversationRowTarget { row_id, entity_id };
    target.validate().map_err(invalid_params)?;
    let base_revision = req_i64(params, "baseRevision")?;
    if base_revision < 0 {
        return Err(invalid_params(
            "baseRevision must be a non-negative integer",
        ));
    }
    let base_log_epoch = req_non_empty_str(params, "baseLogEpoch")?.to_string();
    Ok((session_id, target, base_revision, base_log_epoch))
}

fn row_entity_id(row: &ConversationRow) -> Option<&str> {
    let base = match row {
        ConversationRow::TurnHeader(row) => &row.base,
        ConversationRow::UserInput(row) => &row.base,
        ConversationRow::AssistantText(row) => &row.base,
        ConversationRow::Reasoning(row) => &row.base,
        ConversationRow::ToolCall(row) => &row.base,
        ConversationRow::Artifact(row) => &row.base,
        ConversationRow::Subagent(row) => &row.base,
        ConversationRow::HookInvocation(row) => &row.base,
        ConversationRow::TimelineMarker(row) => &row.base,
    };
    base.entity_id.as_deref()
}

fn resolve_query_row_target<'a>(
    snapshot: &'a witcode_v4::snapshot::ConversationSnapshot,
    target: &ConversationRowTarget,
    base_revision: i64,
    base_log_epoch: &str,
    action: &str,
) -> Result<&'a ConversationRow, Error> {
    if snapshot.log_epoch != base_log_epoch {
        return Err(plain("proto.staleLogEpoch"));
    }
    if snapshot.revision != base_revision {
        return Err(plain("proto.staleRevision"));
    }
    let row = snapshot
        .rows
        .window
        .iter()
        .find(|row| row.row_id() == target.row_id)
        .ok_or_else(|| plain("proto.staleTarget"))?;
    if row_entity_id(row) != Some(target.entity_id.as_str()) {
        return Err(plain("proto.staleTarget"));
    }
    let ConversationRow::TurnHeader(turn_header) = row else {
        return Err(plain("guard.actionUnavailable"));
    };
    if action == "fileRewindPreview" {
        let can_rewind_files = turn_header
            .base
            .actions
            .as_ref()
            .and_then(|actions| actions.can_rewind_files)
            == Some(true);
        let rewind_allowed = snapshot
            .availability
            .rewind_files
            .as_ref()
            .map(|availability| availability.allowed)
            .unwrap_or(false);
        if turn_header.file_changes.is_none() || !can_rewind_files || !rewind_allowed {
            return Err(plain("guard.actionUnavailable"));
        }
    }
    Ok(row)
}

async fn conversation_file_changes_v4(
    service: Arc<WitCodeAgentService>,
    params: Json,
) -> Result<Value, Error> {
    let target = service.workspace_target(&params)?;
    let (session_id, row_target, base_revision, base_log_epoch) = parse_file_query_target(&params)?;
    ensure_v4_session(&service, &target, &session_id).await?;
    let Some(snapshot) = service.v4_runtime().snapshot(&session_id).await else {
        return Err(plain(format!("Session not found: {session_id}")));
    };
    let target_row = resolve_query_row_target(
        &snapshot,
        &row_target,
        base_revision,
        &base_log_epoch,
        "fileChanges",
    )?;
    let derived = derive_file_changes(&snapshot, Some(target_row.turn_id()));
    let files = derived.len() as u64;
    let additions: u64 = derived.iter().map(|item| item.additions).sum();
    let deletions: u64 = derived.iter().map(|item| item.deletions).sum();
    let items: Vec<Json> = derived
        .iter()
        .map(|item| {
            json!({
                "path": item.path,
                "additions": item.additions,
                "deletions": item.deletions,
                "writeCount": item.write_count,
                "toolNames": item.tool_names,
                "patches": [],
            })
        })
        .collect();
    ok(json!({
        "files": files,
        "additions": additions,
        "deletions": deletions,
        "state": "active",
        "items": items,
    }))
}

async fn conversation_file_rewind_preview_v4(
    service: Arc<WitCodeAgentService>,
    params: Json,
) -> Result<Value, Error> {
    let target = service.workspace_target(&params)?;
    let (session_id, row_target, base_revision, base_log_epoch) = parse_file_query_target(&params)?;
    ensure_v4_session(&service, &target, &session_id).await?;
    let Some(snapshot) = service.v4_runtime().snapshot(&session_id).await else {
        return Err(plain(format!("Session not found: {session_id}")));
    };
    let target_row = resolve_query_row_target(
        &snapshot,
        &row_target,
        base_revision,
        &base_log_epoch,
        "fileRewindPreview",
    )?;
    let derived = derive_file_changes(&snapshot, Some(target_row.turn_id()));
    let unsafe_files: Vec<Json> = derived
        .iter()
        .map(|item| {
            json!({
                "operationCount": item.operation_count,
                "path": item.path,
                "reason": "checkpoint_missing",
                "toolNames": item.tool_names,
            })
        })
        .collect();
    let can_apply = unsafe_files.is_empty();
    ok(json!({
        "canApply": can_apply,
        "ignoredFiles": [],
        "safeFiles": [],
        "unsafeFiles": unsafe_files,
    }))
}

// ── sessions-index reconcile ───────────────────────────────────────────────

async fn reconcile_sessions_index_v4(
    service: Arc<WitCodeAgentService>,
    params: Json,
) -> Result<Value, Error> {
    let _target = service.workspace_target(&params)?;
    let session_ids = params
        .get("sessionIds")
        .and_then(Json::as_array)
        .ok_or_else(|| invalid_params("sessionIds must be an array"))?;
    if session_ids.len() > 256 {
        return Err(invalid_params("sessionIds must contain at most 256 items"));
    }
    let path = service.paths.session_db_path();
    let conn = rusqlite::Connection::open_with_flags(
        &path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|error| plain(format!("session index database is unavailable: {error}")))?;
    let mut sessions = Vec::with_capacity(session_ids.len());
    for value in session_ids {
        let Some(session_id) = value.as_str().filter(|id| !id.trim().is_empty()) else {
            return Err(invalid_params("sessionIds must contain non-empty strings"));
        };
        let row = conn
            .query_row(
                "SELECT parent_id, title, title_source, time_created, time_updated, time_deleted \
                 FROM session WHERE id = ?1",
                rusqlite::params![session_id],
                |row| {
                    Ok((
                        row.get::<_, Option<String>>(0)?,
                        row.get::<_, Option<String>>(1)?,
                        row.get::<_, Option<String>>(2)?,
                        row.get::<_, Option<i64>>(3)?,
                        row.get::<_, Option<i64>>(4)?,
                        row.get::<_, Option<i64>>(5)?,
                    ))
                },
            )
            .ok();
        match row {
            None => {
                sessions.push(json!({
                    "sessionId": session_id,
                    "exists": false,
                    "deleted": false,
                }));
            }
            Some((parent_id, title, title_source, created, updated, deleted)) => {
                let title_source = match title_source.as_deref() {
                    Some("custom") => "custom",
                    Some("generated") | Some("first_input") => "generated",
                    _ => "default",
                };
                let mut entry = Map::new();
                entry.insert(
                    "sessionId".to_string(),
                    Json::String(session_id.to_string()),
                );
                entry.insert("exists".to_string(), Json::Bool(true));
                if let Some(parent_id) = parent_id.filter(|value| !value.is_empty()) {
                    entry.insert("parentSessionId".to_string(), Json::String(parent_id));
                }
                entry.insert("deleted".to_string(), Json::Bool(deleted.is_some()));
                entry.insert(
                    "title".to_string(),
                    Json::String(title.unwrap_or_else(|| "New session".to_string())),
                );
                entry.insert(
                    "titleSource".to_string(),
                    Json::String(title_source.to_string()),
                );
                entry.insert("createdAt".to_string(), json!(created.unwrap_or(0).max(0)));
                entry.insert(
                    "updatedAt".to_string(),
                    json!(updated.unwrap_or(created.unwrap_or(0)).max(0)),
                );
                sessions.push(Json::Object(entry));
            }
        }
    }
    ok(json!({"sessions": sessions}))
}

// ── workflow journal reads (dwf_run / dwf_event) ──────────────────────────

const WORKFLOW_RUN_EVENTS_MAX_EVENTS: usize = 500;
/// Mirrors upstream `PROTOCOL_V4_LIMITS.logicalFrameAssemblyMaxBytes / 4`.
const WORKFLOW_RUN_EVENTS_MAX_BYTES: usize = 4 * 1024 * 1024;
/// Page budget for `conversationWorkflowRunsV4` (same 4 MiB contract as the
/// workflow events reader).
const WORKFLOW_RUNS_MAX_BYTES: usize = 4 * 1024 * 1024;
/// Per-run field caps applied inside SQLite before any value reaches Rust.
const WORKFLOW_RUN_SCRIPT_TEXT_MAX_BYTES: i64 = 64 * 1024;
const WORKFLOW_RUN_JSON_FIELD_MAX_BYTES: i64 = 256 * 1024;

fn open_workflow_journal(
    service: &WitCodeAgentService,
) -> Result<Option<rusqlite::Connection>, Error> {
    let path = service.paths.session_db_path();
    if !path.exists() {
        return Ok(None);
    }
    let conn = rusqlite::Connection::open_with_flags(
        &path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|error| plain(format!("workflow journal database is unavailable: {error}")))?;
    let _ = conn.busy_timeout(std::time::Duration::from_secs(5));
    Ok(Some(conn))
}

fn parse_json_object(raw: Option<&str>) -> Option<Map<String, Json>> {
    raw.and_then(|raw| serde_json::from_str::<Json>(raw).ok())
        .and_then(|value| value.as_object().cloned())
}

fn json_object_str<'a>(object: Option<&'a Map<String, Json>>, keys: &[&str]) -> Option<&'a str> {
    let object = object?;
    keys.iter().find_map(|key| {
        object
            .get(*key)
            .and_then(Json::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
    })
}

fn truncate_chars(value: &str, limit: usize) -> String {
    value.chars().take(limit).collect()
}

async fn conversation_workflow_runs_v4(
    service: Arc<WitCodeAgentService>,
    params: Json,
) -> Result<Value, Error> {
    let target = service.workspace_target(&params)?;
    let session_id = req_non_empty_str(&params, "sessionId")?.to_string();
    let limit = match params.get("limit") {
        None | Some(Json::Null) => 20usize,
        Some(value) => value
            .as_i64()
            .filter(|limit| *limit > 0 && *limit <= 64)
            .ok_or_else(|| invalid_params("limit must be an integer between 1 and 64"))?
            as usize,
    };
    if session_workspace_ownership(&service, &target, &session_id)
        != SessionWorkspaceOwnership::Owned
    {
        return Err(plain(format!("Session not found: {session_id}")));
    }
    let Some(conn) = open_workflow_journal(&service)? else {
        return ok(json!({"runs": []}));
    };
    // Oversized payloads are bounded in SQLite (length + CASE / bounded
    // substring) so multi-megabyte fields are never materialized into Rust or
    // parsed with `serde_json::from_str`.
    let Ok(mut statement) = conn.prepare(
        "SELECT id, tool_call_id, name, \
                CASE WHEN script_text IS NOT NULL \
                          AND length(CAST(script_text AS BLOB)) > ?3 \
                     THEN substr(script_text, 1, 8192) \
                     ELSE script_text END, \
                resumed_from, status, \
                CASE WHEN result_json IS NOT NULL \
                          AND length(CAST(result_json AS BLOB)) <= ?4 \
                     THEN result_json ELSE NULL END, \
                CASE WHEN failure_json IS NOT NULL \
                          AND length(CAST(failure_json AS BLOB)) <= ?4 \
                     THEN failure_json ELSE NULL END, \
                time_updated, \
                CASE WHEN (script_text IS NOT NULL \
                           AND length(CAST(script_text AS BLOB)) > ?3) \
                       OR (result_json IS NOT NULL \
                           AND length(CAST(result_json AS BLOB)) > ?4) \
                       OR (failure_json IS NOT NULL \
                           AND length(CAST(failure_json AS BLOB)) > ?4) \
                     THEN 1 ELSE 0 END \
         FROM dwf_run \
         WHERE parent_session_id = ?1 \
         ORDER BY time_updated DESC, id DESC \
         LIMIT ?2",
    ) else {
        return ok(json!({"runs": []}));
    };
    let rows = statement
        .query_map(
            rusqlite::params![
                session_id,
                limit as i64,
                WORKFLOW_RUN_SCRIPT_TEXT_MAX_BYTES,
                WORKFLOW_RUN_JSON_FIELD_MAX_BYTES
            ],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, Option<String>>(1)?,
                    row.get::<_, Option<String>>(2)?,
                    row.get::<_, Option<String>>(3)?,
                    row.get::<_, Option<String>>(4)?,
                    row.get::<_, String>(5)?,
                    row.get::<_, Option<String>>(6)?,
                    row.get::<_, Option<String>>(7)?,
                    row.get::<_, Option<i64>>(8)?,
                    row.get::<_, i64>(9)?,
                ))
            },
        )
        .map_err(|error| plain(format!("reading workflow runs failed: {error}")))?;
    let mut runs = Vec::new();
    let mut total_bytes = 0usize;
    let mut page_truncated = false;
    for row in rows {
        let (
            run_id,
            tool_call_id,
            name,
            script_text,
            resumed_from,
            status_raw,
            result_json,
            failure_json,
            time_updated,
            truncated_fields,
        ) = row.map_err(|error| plain(format!("reading workflow runs failed: {error}")))?;
        if run_id.trim().is_empty() {
            continue;
        }
        let status = match status_raw.as_str() {
            "completed" => "completed",
            "failed" => "errored",
            "pending" => "pending",
            "running" => "running",
            "cancelled" => "stopped",
            _ => continue,
        };
        let result = parse_json_object(result_json.as_deref());
        let failure = parse_json_object(failure_json.as_deref());
        let mut item = Map::new();
        item.insert("runId".to_string(), json!(run_id));
        if let Some(tool_call_id) = tool_call_id
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            item.insert("toolCallId".to_string(), json!(tool_call_id));
        }
        let label = name
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string)
            .or_else(|| {
                script_text.as_deref().and_then(|script| {
                    script
                        .lines()
                        .map(str::trim)
                        .find(|line| !line.is_empty())
                        .map(str::to_string)
                })
            })
            .unwrap_or_else(|| run_id.clone());
        item.insert("label".to_string(), json!(truncate_chars(&label, 160)));
        if let Some(updated_at) = time_updated.filter(|value| *value >= 0) {
            item.insert("updatedAt".to_string(), json!(updated_at));
        }
        item.insert("status".to_string(), json!(status));
        if status == "stopped" {
            let stop_reason = json_object_str(failure.as_ref(), &["stopReason", "reason"])
                .or_else(|| json_object_str(result.as_ref(), &["stopReason", "reason"]))
                .filter(|reason| {
                    matches!(
                        *reason,
                        "user" | "model" | "provider" | "interrupted" | "superseded"
                    )
                });
            if let Some(stop_reason) = stop_reason {
                item.insert("stopReason".to_string(), json!(stop_reason));
            }
        }
        if let Some(resumed_from) = resumed_from
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            item.insert("resumedFrom".to_string(), json!(resumed_from));
        }
        if let Some(superseded_by) = json_object_str(failure.as_ref(), &["supersededBy"])
            .or_else(|| json_object_str(result.as_ref(), &["supersededBy"]))
        {
            item.insert("supersededBy".to_string(), json!(superseded_by));
        }
        if let Some(failure_code) = json_object_str(failure.as_ref(), &["code", "failureCode"]) {
            item.insert(
                "failureCode".to_string(),
                json!(truncate_chars(failure_code, 64)),
            );
        }
        if let Some(failure_message) =
            json_object_str(failure.as_ref(), &["message", "failureMessage"])
        {
            item.insert(
                "failureMessage".to_string(),
                json!(truncate_chars(failure_message, 2048)),
            );
        }
        // The native host has no workflow execution/resume backend; never claim resumability.
        item.insert("resumable".to_string(), Json::Bool(false));
        if truncated_fields != 0 {
            page_truncated = true;
            item.insert("truncated".to_string(), Json::Bool(true));
        }
        let item_json = Json::Object(item);
        let item_size = serde_json::to_vec(&item_json)
            .map(|bytes| bytes.len())
            .unwrap_or(0);
        if total_bytes.saturating_add(item_size) > WORKFLOW_RUNS_MAX_BYTES {
            page_truncated = true;
            if runs.is_empty() {
                // Per-field caps keep every normal item far below the page
                // budget; this guard only covers pathological serialization.
                let placeholder = json!({
                    "runId": item_json.get("runId").cloned().unwrap_or(Json::Null),
                    "status": item_json.get("status").cloned().unwrap_or(Json::Null),
                    "truncated": true,
                    "resumable": false,
                });
                runs.push(placeholder);
            }
            break;
        }
        total_bytes = total_bytes.saturating_add(item_size);
        runs.push(item_json);
    }
    let mut response = Map::new();
    response.insert("runs".to_string(), Json::Array(runs));
    if page_truncated {
        response.insert("truncated".to_string(), Json::Bool(true));
    }
    ok(Json::Object(response))
}

async fn conversation_workflow_run_events_v4(
    service: Arc<WitCodeAgentService>,
    params: Json,
) -> Result<Value, Error> {
    let target = service.workspace_target(&params)?;
    let session_id = req_non_empty_str(&params, "sessionId")?.to_string();
    let run_id = req_non_empty_str(&params, "runId")?.to_string();
    let after_sequence = match params.get("afterSequence") {
        None | Some(Json::Null) => -1i64,
        Some(value) => value
            .as_i64()
            .filter(|sequence| *sequence >= 0)
            .ok_or_else(|| invalid_params("afterSequence must be a non-negative integer"))?,
    };
    let limit = match params.get("limit") {
        None | Some(Json::Null) => 200usize,
        Some(value) => value
            .as_i64()
            .filter(|limit| *limit > 0 && *limit as usize <= WORKFLOW_RUN_EVENTS_MAX_EVENTS)
            .ok_or_else(|| invalid_params("limit must be an integer between 1 and 500"))?
            as usize,
    };
    // Hide runs (and their existence) when the session belongs to a different
    // workspace than the requested target.
    if session_workspace_ownership(&service, &target, &session_id)
        != SessionWorkspaceOwnership::Owned
    {
        return Err(plain(format!("Workflow run not found: {run_id}")));
    }
    let Some(conn) = open_workflow_journal(&service)? else {
        return ok(json!({"events": [], "hasMore": false}));
    };
    let parent = match conn.query_row(
        "SELECT parent_session_id FROM dwf_run WHERE id = ?1",
        rusqlite::params![run_id],
        |row| row.get::<_, Option<String>>(0),
    ) {
        Ok(parent) => Some(parent),
        Err(rusqlite::Error::QueryReturnedNoRows) => None,
        Err(error) => return Err(plain(format!("reading workflow run failed: {error}"))),
    };
    let Some(parent) = parent else {
        return ok(json!({"events": [], "hasMore": false}));
    };
    // Runs without an owning parent session can never be authorized against a
    // caller-supplied sessionId; reject them instead of skipping the check.
    let Some(owner) = parent
        .as_deref()
        .map(str::trim)
        .filter(|owner| !owner.is_empty())
    else {
        return Err(plain(format!("Workflow run not found: {run_id}")));
    };
    if owner != session_id {
        return Err(plain(format!("Workflow run not found: {run_id}")));
    }
    // Stream rows one at a time and let SQLite decide whether a row's payload
    // fits the per-event budget (`CASE ... ELSE NULL`) so oversized payloads
    // are never materialized into Rust memory or parsed with `from_str`.
    let per_event_payload_limit = WORKFLOW_RUN_EVENTS_MAX_BYTES as i64;
    let mut statement = conn
        .prepare(
            "SELECT sequence, type, length(CAST(payload_json AS BLOB)), \
                    CASE WHEN length(CAST(payload_json AS BLOB)) <= ?4 THEN payload_json ELSE NULL END \
             FROM dwf_event \
             WHERE run_id = ?1 AND sequence > ?2 \
             ORDER BY sequence ASC \
             LIMIT ?3",
        )
        .map_err(|error| plain(format!("reading workflow events failed: {error}")))?;
    let fetch_limit = (limit + 1) as i64;
    let mut rows = statement
        .query(rusqlite::params![
            run_id,
            after_sequence,
            fetch_limit,
            per_event_payload_limit
        ])
        .map_err(|error| plain(format!("reading workflow events failed: {error}")))?;
    let mut events = Vec::new();
    let mut total_bytes = 0usize;
    let mut has_more = false;
    let mut fetched = 0usize;
    while let Some(row) = rows
        .next()
        .map_err(|error| plain(format!("reading workflow events failed: {error}")))?
    {
        fetched += 1;
        if events.len() >= limit {
            has_more = true;
            break;
        }
        let sequence: i64 = row
            .get(0)
            .map_err(|error| plain(format!("reading workflow events failed: {error}")))?;
        let event_type: String = row
            .get(1)
            .map_err(|error| plain(format!("reading workflow events failed: {error}")))?;
        let payload_bytes: Option<i64> = row
            .get(2)
            .map_err(|error| plain(format!("reading workflow events failed: {error}")))?;
        if sequence < 0 || event_type.is_empty() || event_type.chars().count() > 64 {
            continue;
        }
        let Some(payload_bytes) = payload_bytes.filter(|bytes| *bytes >= 0) else {
            continue;
        };
        let raw_len = payload_bytes as usize;
        let oversized = raw_len.saturating_add(event_type.len()).saturating_add(64)
            > WORKFLOW_RUN_EVENTS_MAX_BYTES;
        let (payload, truncated, event_size) = if oversized {
            (
                json!({ "truncated": true, "originalBytes": raw_len }),
                true,
                128usize.saturating_add(event_type.len()),
            )
        } else {
            let payload_json: Option<String> = row
                .get(3)
                .map_err(|error| plain(format!("reading workflow events failed: {error}")))?;
            let Some(payload_json) = payload_json else {
                continue;
            };
            let Some(payload) = serde_json::from_str::<Json>(&payload_json)
                .ok()
                .filter(Json::is_object)
            else {
                continue;
            };
            (
                payload,
                false,
                payload_json
                    .len()
                    .saturating_add(event_type.len())
                    .saturating_add(64),
            )
        };
        if total_bytes.saturating_add(event_size) > WORKFLOW_RUN_EVENTS_MAX_BYTES {
            if events.is_empty() {
                // A single non-oversized event can only exceed the remaining
                // budget when it is the first event; truncate it to keep the
                // page bounded while still advancing pagination.
                total_bytes = total_bytes.saturating_add(128 + event_type.len());
                events.push(json!({
                    "sequence": sequence,
                    "type": event_type,
                    "payload": { "truncated": true, "originalBytes": raw_len },
                    "truncated": true,
                }));
            } else {
                has_more = true;
                break;
            }
        } else {
            total_bytes = total_bytes.saturating_add(event_size);
            if truncated {
                events.push(json!({
                    "sequence": sequence,
                    "type": event_type,
                    "payload": payload,
                    "truncated": true,
                }));
            } else {
                events.push(json!({
                    "sequence": sequence,
                    "type": event_type,
                    "payload": payload,
                }));
            }
        }
    }
    if fetched > limit {
        has_more = true;
    }
    ok(json!({"events": events, "hasMore": has_more}))
}

// ── context composition / usage / debug / subagents ────────────────────────

const CONTEXT_CATEGORY_IDS: [&str; 11] = [
    "system_prompt",
    "meta_user_context",
    "skills",
    "tool_prompt",
    "system_tool_schemas",
    "mcp_tool_schemas",
    "app_tool_schemas",
    "deferred_tool_schemas",
    "reminders",
    "compact_summary",
    "messages",
];

fn clamp_composition_categories(categories: Vec<Json>) -> Vec<Json> {
    categories
        .into_iter()
        .map(|category| match category {
            Json::Object(mut object) => {
                for field in ["tokens", "chars"] {
                    if let Some(value) = object.get(field).and_then(Json::as_u64) {
                        let clamped = value.min(MAX_TOKEN_COUNT);
                        if clamped != value {
                            object.insert(field.to_string(), json!(clamped));
                        }
                    }
                }
                if let Some(items) = object.get_mut("items").and_then(Json::as_array_mut) {
                    for item in items {
                        if let Some(item_object) = item.as_object_mut() {
                            if let Some(tokens) = item_object.get("tokens").and_then(Json::as_u64) {
                                let clamped = tokens.min(MAX_TOKEN_COUNT);
                                if clamped != tokens {
                                    item_object.insert("tokens".to_string(), json!(clamped));
                                }
                            }
                        }
                    }
                }
                Json::Object(object)
            }
            other => other,
        })
        .collect()
}

async fn get_context_composition(
    service: Arc<WitCodeAgentService>,
    params: Json,
) -> Result<Value, Error> {
    let target = service.workspace_target(&params)?;
    let session_id = req_non_empty_str(&params, "sessionId")?.to_string();
    if session_workspace_ownership(&service, &target, &session_id)
        != SessionWorkspaceOwnership::Owned
    {
        return Err(plain(format!("Session not found: {session_id}")));
    }
    let Some(snapshot) = service.v4_runtime().snapshot(&session_id).await else {
        return ok(json!({"composition": null}));
    };
    let tracker = service
        .lock_inner()
        .model_trackers
        .get(&session_id)
        .cloned();
    let snapshot_provider_id = snapshot
        .config
        .model_selection
        .as_ref()
        .map(|selection| selection.provider_id.clone())
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| {
            if snapshot.config.provider.trim().is_empty() {
                "unknown".to_string()
            } else {
                snapshot.config.provider.clone()
            }
        });
    let snapshot_model_id = snapshot
        .config
        .model_selection
        .as_ref()
        .map(|selection| selection.model_id.clone())
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| {
            if snapshot.config.model.trim().is_empty() {
                "unknown".to_string()
            } else {
                snapshot.config.model.clone()
            }
        });
    let context_window = snapshot
        .usage
        .context_window
        .as_ref()
        .and_then(|window| {
            (window.max_tokens.is_finite() && window.max_tokens > 0.0)
                .then(|| clamp_token_count_f64(window.max_tokens))
        })
        .or_else(|| {
            tracker
                .as_ref()
                .and_then(|tracker| tracker.context_window)
                .map(|window| window.min(MAX_TOKEN_COUNT))
        })
        .filter(|window| *window > 0);

    let composition = if let Some(tracker) = tracker
        .as_ref()
        .filter(|tracker| tracker.composition.is_some())
    {
        let raw = tracker.composition.clone().unwrap_or(Json::Null);
        let categories: Vec<Json> = clamp_composition_categories(
            raw.get("categories")
                .and_then(Json::as_array)
                .cloned()
                .unwrap_or_default(),
        );
        let estimated_tokens = raw
            .get("estimatedTokens")
            .and_then(Json::as_u64)
            .map(|value| value.min(MAX_TOKEN_COUNT))
            .unwrap_or_else(|| {
                categories
                    .iter()
                    .filter_map(|category| category.get("tokens").and_then(Json::as_u64))
                    .fold(0u64, |acc, value| {
                        clamped_token_add(acc, value.min(MAX_TOKEN_COUNT))
                    })
            });
        let provider_id = tracker
            .last_provider_id
            .clone()
            .filter(|value| !value.trim().is_empty())
            .unwrap_or_else(|| snapshot_provider_id.clone());
        let model_id = tracker
            .last_model_id
            .clone()
            .filter(|value| !value.trim().is_empty())
            .unwrap_or_else(|| snapshot_model_id.clone());
        let free_tokens = context_window
            .map(|window| window.saturating_sub(estimated_tokens))
            .map(|value| json!(value))
            .unwrap_or(Json::Null);
        let mut result = Map::new();
        result.insert("sessionId".to_string(), Json::String(session_id.clone()));
        result.insert(
            "revision".to_string(),
            json!(tracker.composition_revision.max(0)),
        );
        result.insert("phase".to_string(), json!("request"));
        result.insert(
            "measuredAt".to_string(),
            json!(tracker
                .composition_measured_at
                .unwrap_or_else(now_ms)
                .max(0)),
        );
        result.insert(
            "model".to_string(),
            json!({
                "providerId": provider_id,
                "modelId": model_id,
                "contextWindow": context_window.map(|value| json!(value)).unwrap_or(Json::Null),
            }),
        );
        result.insert("tokenMethod".to_string(), json!("estimated"));
        result.insert("estimatedTokens".to_string(), json!(estimated_tokens));
        if let Some(value) = tracker.provider_input_tokens {
            result.insert(
                "providerInputTokens".to_string(),
                json!(value.min(MAX_TOKEN_COUNT)),
            );
        }
        if let Some(value) = tracker.provider_context_tokens {
            result.insert(
                "providerContextTokens".to_string(),
                json!(value.min(MAX_TOKEN_COUNT)),
            );
        }
        result.insert("freeTokens".to_string(), free_tokens);
        result.insert("categories".to_string(), Json::Array(categories));
        Json::Object(result)
    } else {
        let mut message_chars: u64 = 0;
        for row in &snapshot.rows.window {
            let chars = match row {
                ConversationRow::UserInput(row) => row.text.chars().count() as u64,
                ConversationRow::AssistantText(row) => row.text.chars().count() as u64,
                ConversationRow::Reasoning(row) => row.text.chars().count() as u64,
                ConversationRow::ToolCall(row) => {
                    let input_chars = row.input_text.chars().count() as u64;
                    let output_chars = row
                        .output
                        .as_ref()
                        .map(|output| output.text.chars().count() as u64)
                        .unwrap_or(0);
                    input_chars.saturating_add(output_chars)
                }
                _ => 0,
            };
            message_chars = clamped_token_add(message_chars, chars);
        }
        let message_tokens = message_chars
            .div_ceil(4)
            .max(if message_chars > 0 { 1 } else { 0 })
            .min(MAX_TOKEN_COUNT);
        let categories: Vec<Json> = CONTEXT_CATEGORY_IDS
            .iter()
            .map(|id| {
                if *id == "messages" {
                    json!({"id": id, "tokens": message_tokens, "chars": message_chars})
                } else {
                    json!({"id": id, "tokens": 0, "chars": 0})
                }
            })
            .collect();
        let free_tokens = context_window
            .map(|window| window.saturating_sub(message_tokens))
            .map(|value| json!(value))
            .unwrap_or(Json::Null);
        json!({
            "sessionId": session_id,
            "revision": snapshot.revision.max(0),
            "phase": "request",
            "measuredAt": now_ms(),
            "model": {
                "providerId": snapshot_provider_id,
                "modelId": snapshot_model_id,
                "contextWindow": context_window.map(|value| json!(value)).unwrap_or(Json::Null),
            },
            "tokenMethod": "estimated",
            "estimatedTokens": message_tokens,
            "freeTokens": free_tokens,
            "categories": categories,
        })
    };
    ok(json!({"composition": composition}))
}

async fn get_task_token_usage(
    service: Arc<WitCodeAgentService>,
    params: Json,
) -> Result<Value, Error> {
    let target = service.workspace_target(&params)?;
    let session_id = req_non_empty_str(&params, "sessionId")?.to_string();
    if session_workspace_ownership(&service, &target, &session_id)
        != SessionWorkspaceOwnership::Owned
    {
        return Err(plain(format!("Session not found: {session_id}")));
    }
    let snapshot = service.v4_runtime().snapshot(&session_id).await;
    let tracker = service
        .lock_inner()
        .model_trackers
        .get(&session_id)
        .cloned();
    let use_tracker = tracker.as_ref().is_some_and(|tracker| {
        !tracker.rounds.is_empty()
            || tracker.total_tokens > 0
            || tracker.input_tokens > 0
            || tracker.output_tokens > 0
    });
    let (
        total,
        input_tokens,
        output_tokens,
        reasoning_tokens,
        cache_creation,
        cache_read,
        baseline,
    ) = if use_tracker {
        let tracker = tracker.unwrap_or_default();
        let baseline: Map<String, Json> = tracker
            .input_baseline_by_source
            .iter()
            .map(|(source, tokens)| (source.clone(), json!((*tokens).min(MAX_TOKEN_COUNT))))
            .collect();
        (
            tracker.total_tokens.min(MAX_TOKEN_COUNT),
            tracker.input_tokens.min(MAX_TOKEN_COUNT),
            tracker.output_tokens.min(MAX_TOKEN_COUNT),
            tracker.reasoning_tokens.min(MAX_TOKEN_COUNT),
            tracker.cache_creation_tokens.min(MAX_TOKEN_COUNT),
            tracker.cache_read_tokens.min(MAX_TOKEN_COUNT),
            baseline,
        )
    } else {
        let (input_tokens, output_tokens, cache_creation, cache_read) = match snapshot {
            Some(snapshot) => {
                let cumulative = &snapshot.usage.cumulative;
                (
                    clamp_token_count_f64(cumulative.input_tokens),
                    clamp_token_count_f64(cumulative.output_tokens),
                    clamp_token_count_f64(cumulative.cache_write_tokens),
                    clamp_token_count_f64(cumulative.cache_read_tokens),
                )
            }
            None => (0, 0, 0, 0),
        };
        let total = input_tokens
            .saturating_add(output_tokens)
            .saturating_add(cache_creation)
            .saturating_add(cache_read)
            .min(MAX_TOKEN_COUNT);
        (
            total,
            input_tokens,
            output_tokens,
            0,
            cache_creation,
            cache_read,
            Map::new(),
        )
    };
    let (requests, errors) = service
        .lock_inner()
        .model_request_counts
        .get(&session_id)
        .copied()
        .unwrap_or((0, 0));
    let requests = requests.min(MAX_TOKEN_COUNT);
    let errors = errors.min(MAX_TOKEN_COUNT);
    let details = agent_usage_details(&service, &session_id);
    let context_window = match &details {
        Some(details) => agent_context_window(&service, details).await,
        None => None,
    };
    let mut result = json!({
        "sessionId": session_id,
        "totalTokens": total,
        "inputTokens": input_tokens,
        "outputTokens": output_tokens,
        "reasoningTokens": reasoning_tokens,
        "cacheCreationTokens": cache_creation,
        "cacheReadTokens": cache_read,
        "modelRequestCount": requests,
        "modelErrorCount": errors,
        "inputBaselineBySource": Json::Object(baseline),
    });
    if let Some(object) = result.as_object_mut() {
        if let Some(details) = details {
            if let Ok(value) = serde_json::to_value(&details) {
                object.insert("details".to_string(), value);
            }
        }
        object.insert(
            "contextWindow".to_string(),
            context_window.map(Json::from).unwrap_or(Json::Null),
        );
    }
    ok(result)
}

/// Reads the status-bar detail block straight from the session usage tables.
/// Returns `None` when the database is unavailable or not yet migrated.
fn agent_usage_details(
    service: &WitCodeAgentService,
    session_id: &str,
) -> Option<witcode_storage::sqlite::usage_store::UsageDetails> {
    let path = service.paths.session_db_path();
    if !path.is_file() {
        return None;
    }
    let connection = rusqlite::Connection::open_with_flags(
        &path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .ok()?;
    witcode_storage::sqlite::usage_store::load_session_usage_details(&connection, session_id).ok()
}

/// Resolves the current model's context window from the host provider
/// catalog's resolved model config (`properties.contextWindow`).
async fn agent_context_window(
    service: &WitCodeAgentService,
    details: &witcode_storage::sqlite::usage_store::UsageDetails,
) -> Option<u64> {
    let latest = details.latest_model.as_ref()?;
    let model_id = latest.model_id.trim();
    if model_id.is_empty() || model_id == "unknown" {
        return None;
    }
    let provider_id = latest.provider_id.trim();
    let snapshot = match service.host.provider_runtime.current_snapshot() {
        Some(snapshot) => Some(snapshot),
        None => service.host.provider_runtime.ensure_started().await.ok(),
    }?;
    let mut fallback: Option<u64> = None;
    for provider in &snapshot.resolution.resolved_providers {
        for model in &provider.models {
            if model.model_id != model_id {
                continue;
            }
            let Some(window) = model
                .config
                .get("properties")
                .and_then(Json::as_object)
                .and_then(|properties| properties.get("contextWindow"))
                .and_then(|value| {
                    value.as_u64().or_else(|| {
                        value
                            .as_i64()
                            .filter(|number| *number > 0)
                            .map(|number| number as u64)
                    })
                })
                .filter(|value| *value > 0)
            else {
                continue;
            };
            let provider_matches = provider_id.is_empty()
                || provider_id == "unknown"
                || provider.provider_id == provider_id;
            if provider_matches {
                return Some(window);
            }
            if fallback.is_none() {
                fallback = Some(window);
            }
        }
    }
    fallback
}

async fn read_session_debug(
    service: Arc<WitCodeAgentService>,
    params: Json,
) -> Result<Value, Error> {
    let target = service.workspace_target(&params)?;
    let session_id = req_non_empty_str(&params, "sessionId")?.to_string();
    if session_workspace_ownership(&service, &target, &session_id)
        != SessionWorkspaceOwnership::Owned
    {
        return Err(plain(format!("Session not found: {session_id}")));
    }
    let tracker = service
        .lock_inner()
        .model_trackers
        .get(&session_id)
        .cloned();
    let (rounds, network_entries, cache) = match tracker {
        Some(tracker) => {
            let cache = if tracker.cache_hit_rate_request_count == 0
                && tracker.cache_total_input_tokens == 0
            {
                Json::Null
            } else {
                let total_input_tokens = tracker.cache_total_input_tokens.min(MAX_TOKEN_COUNT);
                let total_cache_read_tokens =
                    tracker.cache_total_cache_read_tokens.min(MAX_TOKEN_COUNT);
                let hit_rate = if total_input_tokens > 0 {
                    Some(total_cache_read_tokens as f64 / total_input_tokens as f64)
                } else {
                    None
                };
                json!({
                    "hitRateRequestCount": tracker.cache_hit_rate_request_count.min(MAX_TOKEN_COUNT),
                    "totalInputTokens": total_input_tokens,
                    "totalCacheReadTokens": total_cache_read_tokens,
                    "hitRate": hit_rate,
                })
            };
            (tracker.rounds, tracker.network_entries, cache)
        }
        None => (Vec::new(), Vec::new(), Json::Null),
    };
    ok(json!({
        "sessionId": session_id,
        "rounds": rounds,
        "networkEntries": network_entries,
        "cache": cache,
    }))
}

async fn list_session_subagents(
    service: Arc<WitCodeAgentService>,
    params: Json,
) -> Result<Value, Error> {
    let target = service.workspace_target(&params)?;
    let session_id = req_non_empty_str(&params, "sessionId")?.to_string();
    if session_workspace_ownership(&service, &target, &session_id)
        != SessionWorkspaceOwnership::Owned
    {
        return Err(plain(format!("Session not found: {session_id}")));
    }
    let ended_limit = match params.get("endedLimit") {
        None | Some(Json::Null) => 20usize,
        Some(value) => {
            let limit = value
                .as_i64()
                .filter(|limit| *limit > 0 && *limit <= 100)
                .ok_or_else(|| invalid_params("endedLimit must be an integer between 1 and 100"))?;
            limit as usize
        }
    };
    let ended_cursor = match params.get("endedCursor") {
        None | Some(Json::Null) => None,
        Some(value) => {
            let cursor = value
                .as_str()
                .map(str::trim)
                .filter(|cursor| !cursor.is_empty())
                .ok_or_else(|| invalid_params("endedCursor must be a non-empty string"))?;
            let offset = cursor
                .parse::<usize>()
                .map_err(|_| invalid_params("endedCursor is invalid"))?;
            Some(offset)
        }
    };
    let snapshot = service.v4_runtime().snapshot(&session_id).await;
    let (snapshot_revision, projection) = match snapshot {
        Some(snapshot) => (
            snapshot.revision.max(0),
            snapshot
                .subagents
                .unwrap_or_else(witcode_v4::snapshot::SubagentProjectionState::empty),
        ),
        None => (0, witcode_v4::snapshot::SubagentProjectionState::empty()),
    };
    let revision = snapshot_revision.max(projection.revision).max(0);
    let running: Vec<Json> = projection
        .running
        .iter()
        .map(|entry| {
            let subagent_type = if entry.subagent_type.trim().is_empty() {
                "subagent".to_string()
            } else {
                entry.subagent_type.clone()
            };
            let title = if entry.title.trim().is_empty() {
                entry
                    .summary
                    .clone()
                    .filter(|summary| !summary.trim().is_empty())
                    .unwrap_or_else(|| subagent_type.clone())
            } else {
                entry.title.clone()
            };
            let status = match entry.status {
                witcode_v4::snapshot::RunningSubagentStatus::Running => "running",
                witcode_v4::snapshot::RunningSubagentStatus::Waiting => "waiting",
                witcode_v4::snapshot::RunningSubagentStatus::Blocked => "blocked",
            };
            let mut item = Map::new();
            item.insert(
                "childSessionId".to_string(),
                json!(entry.child_session_id.as_str()),
            );
            if let Some(agent_id) = entry.agent_id.as_ref().filter(|id| !id.is_empty()) {
                item.insert("agentId".to_string(), json!(agent_id));
            }
            if let Some(tool_call_id) = entry.tool_call_id.as_ref().filter(|id| !id.is_empty()) {
                item.insert("toolCallId".to_string(), json!(tool_call_id));
            }
            item.insert("subagentType".to_string(), json!(subagent_type));
            item.insert("title".to_string(), json!(title));
            if let Some(summary) = &entry.summary {
                item.insert("summary".to_string(), json!(summary));
            }
            if let Some(started_at) = entry.started_at.filter(|value| *value >= 0) {
                item.insert("startedAt".to_string(), json!(started_at));
            }
            item.insert("status".to_string(), json!(status));
            Json::Object(item)
        })
        .collect();
    let ended_reversed: Vec<&witcode_v4::snapshot::EndedSubagentSummary> = projection
        .ended
        .as_ref()
        .map(|ended| ended.iter().rev().collect())
        .unwrap_or_default();
    let total = (projection.ended_total.max(ended_reversed.len() as i64)).max(0) as u64;
    let start = ended_cursor.unwrap_or(0);
    let (ended_items, next_cursor) = if start >= ended_reversed.len() {
        (Vec::new(), None)
    } else {
        let end = (start + ended_limit).min(ended_reversed.len());
        let items: Vec<Json> = ended_reversed[start..end]
            .iter()
            .map(|entry| {
                let subagent_type = if entry.subagent_type.trim().is_empty() {
                    "subagent".to_string()
                } else {
                    entry.subagent_type.clone()
                };
                let title = if entry.title.trim().is_empty() {
                    entry
                        .summary
                        .clone()
                        .filter(|summary| !summary.trim().is_empty())
                        .unwrap_or_else(|| subagent_type.clone())
                } else {
                    entry.title.clone()
                };
                let status = match entry.status {
                    witcode_v4::snapshot::EndedSubagentStatus::Success => "success",
                    witcode_v4::snapshot::EndedSubagentStatus::Failed => "failed",
                    witcode_v4::snapshot::EndedSubagentStatus::Cancelled => "cancelled",
                };
                let mut item = Map::new();
                item.insert(
                    "childSessionId".to_string(),
                    json!(entry.child_session_id.as_str()),
                );
                if let Some(agent_id) = entry.agent_id.as_ref().filter(|id| !id.is_empty()) {
                    item.insert("agentId".to_string(), json!(agent_id));
                }
                if let Some(tool_call_id) = entry.tool_call_id.as_ref().filter(|id| !id.is_empty())
                {
                    item.insert("toolCallId".to_string(), json!(tool_call_id));
                }
                item.insert("subagentType".to_string(), json!(subagent_type));
                item.insert("title".to_string(), json!(title));
                if let Some(summary) = &entry.summary {
                    item.insert("summary".to_string(), json!(summary));
                }
                if let Some(started_at) = entry.started_at.filter(|value| *value >= 0) {
                    item.insert("startedAt".to_string(), json!(started_at));
                }
                if let Some(ended_at) = entry.ended_at.filter(|value| *value >= 0) {
                    item.insert("endedAt".to_string(), json!(ended_at));
                }
                item.insert("status".to_string(), json!(status));
                Json::Object(item)
            })
            .collect();
        let next = (end < ended_reversed.len()).then(|| end.to_string());
        (items, next)
    };
    let mut ended = Map::new();
    ended.insert("total".to_string(), json!(total));
    ended.insert("items".to_string(), Json::Array(ended_items));
    if let Some(next_cursor) = next_cursor {
        ended.insert("nextCursor".to_string(), json!(next_cursor));
    }
    ok(json!({
        "revision": revision,
        "childSessionIds": projection.child_session_ids,
        "running": running,
        "ended": Json::Object(ended),
    }))
}

async fn get_app_usage_stats(
    service: Arc<WitCodeAgentService>,
    params: Json,
) -> Result<Value, Error> {
    let mut request = witcode_client_services::usage_stats::UsageRequest::default();
    if let Some(range) = params.get("range").and_then(Json::as_str) {
        request.range = range.to_string();
    }
    if let Some(time_zone) = params.get("timeZone").and_then(Json::as_str) {
        request.time_zone = Some(time_zone.to_string());
    }
    if let Some(value) = params
        .get("customStartDate")
        .filter(|value| !value.is_null())
    {
        request.custom_start_date = Some(value.clone());
    }
    if let Some(value) = params.get("customEndDate").filter(|value| !value.is_null()) {
        request.custom_end_date = Some(value.clone());
    }
    if let Some(value) = params.get("idempotencyKey").and_then(Json::as_str) {
        request.idempotency_key = Some(value.to_string());
    }
    if let Some(value) = params.get("preferredProviderId").and_then(Json::as_str) {
        request.preferred_provider_id = Some(value.to_string());
    }
    if let Some(value) = params.get("invalidateBalanceCache").and_then(Json::as_bool) {
        request.invalidate_balance_cache = value;
    }
    match service
        .host
        .usage_stats_service
        .get_app_usage_snapshot(&request)
        .await
    {
        Ok(value) => ok(value),
        Err(error) => Err(plain(format!("getAppUsageStats failed: {error}"))),
    }
}

async fn test_model_connectivity(
    service: Arc<WitCodeAgentService>,
    params: Json,
) -> Result<Value, Error> {
    let selection = selection_model(params.get("selection"))
        .or_else(|| selection_model(params.get("modelSelection")))
        .or_else(|| model_from_params(&params))
        .or_else(|| {
            let provider = params.get("providerId").and_then(Json::as_str)?;
            let model = params.get("modelId").and_then(Json::as_str)?;
            Some((provider.to_string(), model.to_string()))
        });
    let Some((provider_id, model_id)) = selection else {
        return Err(invalid_params(
            "selection.providerId and selection.modelId are required",
        ));
    };
    let workspace = params.get("workspace");
    let workspace_path = params
        .get("workspacePath")
        .and_then(Json::as_str)
        .or_else(|| {
            workspace
                .and_then(|ws| ws.get("workspacePath"))
                .and_then(Json::as_str)
        })
        .map(str::to_string);
    let workspace_identity = params
        .get("workspaceIdentity")
        .and_then(Json::as_str)
        .or_else(|| {
            workspace
                .and_then(|ws| ws.get("workspaceIdentity"))
                .and_then(Json::as_str)
        })
        .map(str::to_string);
    let input = ConnectivityTestInput {
        workspace_path,
        workspace_identity,
        provider_id,
        model_id,
    };
    match run_connectivity_test(&service.host.provider_runtime, &input).await {
        Ok(value) => {
            if value.get("success").and_then(Json::as_bool) == Some(true) {
                ok(json!({"success": true}))
            } else {
                let message = value
                    .pointer("/error/message")
                    .and_then(Json::as_str)
                    .unwrap_or("Model connectivity test failed");
                Err(plain(message.to_string()))
            }
        }
        Err(message) => Err(plain(message)),
    }
}
