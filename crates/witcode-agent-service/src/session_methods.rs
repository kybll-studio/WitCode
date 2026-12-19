//! Session-oriented `witcode-agent` methods (delegating to the native
//! `witcode-session` service and driving real turns through
//! `WorkspaceAgentRuntime`).

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use serde_json::{json, Map, Value as Json};
use witcode_agent::cancel::CancelToken;
use witcode_agent::turn::{TurnAttachment, TurnAttachmentType};
use witcode_agent::types::CollaborationMode;
use witcode_host::{AgentCompactRequest, AgentModelRef, AgentTurnRequest};
use witcode_rpc::{Error, Value};
use witcode_v4::constants::conversation_topic;

use crate::service::{StuckTurnSettlement, WitCodeAgentService};
use crate::v4_methods::{
    ensure_session_workspace_not_conflicting, ensure_session_workspace_owned, ensure_v4_session,
    session_workspace_ownership, snapshot_model, snapshot_workspace_matches_target,
    SessionWorkspaceOwnership,
};
use crate::wire::{
    now_ms, ok, opt_bool, opt_i64, opt_str, optional_arg, plain, req_non_empty_str, void_result,
    WorkspaceTarget,
};

pub(crate) async fn handle(
    service: Arc<WitCodeAgentService>,
    method: &str,
    params: Json,
) -> Result<Value, Error> {
    match method {
        "initialize" => initialize(service, params).await,
        "disposeAll" => dispose_all(service).await,
        "disposeWorkspace" => dispose_workspace(service, params).await,
        "createSession" => create_session(service, params).await,
        "resumeSession" => resume_session(service, params).await,
        "listSessions" => list_sessions(service, params).await,
        "readSession" => read_session(service, params).await,
        "readSessionMessages" => read_session_messages(service, params).await,
        "readSessionEvents" => read_session_events(service, params).await,
        "closeSession" => close_session(service, params).await,
        "ensureSessionReady" => ensure_session_ready(service, params).await,
        "getSessionLifecycle" => get_session_lifecycle(service, params).await,
        "sendPrompt" => send_prompt(service, params).await,
        "setModel" => set_model(service, params).await,
        "setMode" => set_mode(service, params).await,
        "setThoughtLevel" => set_thought_level(service, params).await,
        "stopSessionRuntime" => stop_session_runtime(service, params).await,
        "restartSessionRuntime" => restart_session_runtime(service, params).await,
        "compactSession" => compact_session(service, params).await,
        "respondProviderRuntimeHeaders" => respond_provider_runtime_headers(service, params).await,
        "respondSessionRuntimePreferences" => {
            respond_session_runtime_preferences(service, params).await
        }
        "getWorkspaceRuntimeIdentity" => get_workspace_runtime_identity(service, params).await,
        "readWorkspacePresentation" => read_workspace_presentation(service, params).await,
        "goalSession" => goal_session(service, params).await,
        other => Err(crate::wire::method_not_found(other)),
    }
}

pub(crate) fn session_target_params(target: &WorkspaceTarget, session_id: &str) -> Json {
    let mut map = Map::new();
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
    map.insert(
        "sessionId".to_string(),
        Json::String(session_id.to_string()),
    );
    Json::Object(map)
}

fn require_session_id(params: &Json) -> Result<String, Error> {
    Ok(req_non_empty_str(params, "sessionId")?.to_string())
}

fn snapshot_session_id(snapshot: &Json) -> Option<String> {
    snapshot
        .pointer("/session/sessionId")
        .and_then(Json::as_str)
        .map(str::to_string)
}

pub(crate) fn snapshot_revision(snapshot: &Json) -> i64 {
    snapshot
        .pointer("/runtime/stateRevision")
        .and_then(Json::as_i64)
        .unwrap_or(0)
}

async fn initialize(service: Arc<WitCodeAgentService>, params: Json) -> Result<Value, Error> {
    let target = match WorkspaceTarget::from_params(&params) {
        Ok(target) => target,
        Err(error) => {
            return ok(json!({
                "available": false,
                "reason": error.message(),
                "reasonCode": "provider_not_ready",
            }));
        }
    };
    let result = service
        .host
        .session_service
        .initialize_workspace(&params)
        .await?;
    if result.get("available").and_then(Json::as_bool) == Some(true) {
        service.v4_runtime().ensure_workspace(&target.workspace_key);
        {
            let mut state = service.lock_inner();
            state
                .initialized_workspaces
                .insert(target.workspace_key.clone());
            state.workspace_targets.insert(
                target.workspace_key.clone(),
                (
                    target.workspace_path.clone(),
                    target.workspace_identity.clone(),
                ),
            );
        }
        service.emit_runtime_lifecycle(&target, "available");
    }
    ok(result)
}

async fn dispose_all(service: Arc<WitCodeAgentService>) -> Result<Value, Error> {
    let (routes, active_cancel, lifecycles, targets) = {
        let mut state = service.lock_inner();
        let routes: Vec<_> = state
            .subscriptions
            .drain()
            .map(|(_, route)| route)
            .collect();
        let mut active: Vec<CancelToken> = state
            .active_turns
            .drain()
            .map(|(_, turn)| turn.cancel)
            .collect();
        active.extend(
            state
                .compact_operations
                .drain()
                .map(|(_, operation)| operation.cancel),
        );
        state.generation = state.generation.saturating_add(1);
        let lifecycles: Vec<(String, String)> = state
            .session_lifecycles
            .iter()
            .filter(|(_, record)| record.state != "unloaded")
            .map(|(id, record)| (id.clone(), record.workspace_key.clone()))
            .collect();
        let targets: Vec<(String, String, Option<String>)> = state
            .workspace_targets
            .iter()
            .map(|(key, (path, identity))| (key.clone(), path.clone(), identity.clone()))
            .collect();
        state.initialized_workspaces.clear();
        (routes, active, lifecycles, targets)
    };
    for token in active_cancel {
        token.cancel();
    }
    for route in routes {
        service
            .v4_runtime()
            .unsubscribe(&route.topic, &route.subscription_id, None);
    }
    for (session_id, workspace_key) in lifecycles {
        service.set_session_lifecycle(&session_id, &workspace_key, "unloaded", None, None);
    }
    for (key, path, identity) in targets {
        let target = WorkspaceTarget {
            workspace_path: path,
            workspace_identity: identity,
            workspace_key: key,
        };
        service.emit_runtime_lifecycle(&target, "unavailable");
    }
    void_result()
}

async fn dispose_workspace(
    service: Arc<WitCodeAgentService>,
    params: Json,
) -> Result<Value, Error> {
    let target = service.workspace_target(&params)?;
    let key = target.workspace_key.clone();
    let (routes, active_cancel, sessions) = {
        let mut state = service.lock_inner();
        let route_ids: Vec<String> = state
            .subscriptions
            .iter()
            .filter(|(_, route)| route.workspace_key == key)
            .map(|(id, _)| id.clone())
            .collect();
        let routes: Vec<_> = route_ids
            .into_iter()
            .filter_map(|id| state.subscriptions.remove(&id))
            .collect();
        let turn_sessions: Vec<String> = state
            .session_workspaces
            .iter()
            .filter(|(_, workspace)| **workspace == key)
            .map(|(session_id, _)| session_id.clone())
            .collect();
        let mut active_cancel: Vec<CancelToken> = turn_sessions
            .iter()
            .filter_map(|session_id| state.active_turns.remove(session_id))
            .map(|turn| turn.cancel)
            .collect();
        active_cancel.extend(
            turn_sessions
                .iter()
                .filter_map(|session_id| state.compact_operations.remove(session_id))
                .map(|operation| operation.cancel),
        );
        let sessions: Vec<String> = state
            .session_lifecycles
            .iter()
            .filter(|(_, record)| record.workspace_key == key)
            .map(|(session_id, _)| session_id.clone())
            .collect();
        state.initialized_workspaces.remove(&key);
        state.generation = state.generation.saturating_add(1);
        (routes, active_cancel, sessions)
    };
    for token in active_cancel {
        token.cancel();
    }
    for route in routes {
        service
            .v4_runtime()
            .unsubscribe(&route.topic, &route.subscription_id, None);
    }
    for session_id in sessions {
        service.set_session_lifecycle(&session_id, &key, "unloaded", None, None);
    }
    service.emit_runtime_lifecycle(&target, "unavailable");
    void_result()
}

pub(crate) async fn ensure_workspace_ready(
    service: &WitCodeAgentService,
    target: &WorkspaceTarget,
    base_params: &Json,
) -> Result<(), Error> {
    let initialized = service
        .lock_inner()
        .initialized_workspaces
        .contains(&target.workspace_key);
    if !initialized {
        let _ = service
            .host
            .session_service
            .initialize_workspace(base_params)
            .await;
        let mut state = service.lock_inner();
        state
            .initialized_workspaces
            .insert(target.workspace_key.clone());
        state.workspace_targets.insert(
            target.workspace_key.clone(),
            (
                target.workspace_path.clone(),
                target.workspace_identity.clone(),
            ),
        );
    }
    service.v4_runtime().ensure_workspace(&target.workspace_key);
    Ok(())
}

async fn create_session(service: Arc<WitCodeAgentService>, params: Json) -> Result<Value, Error> {
    let target = service.workspace_target(&params)?;
    ensure_workspace_ready(&service, &target, &params).await?;
    let requested_session_id = params
        .get("sessionId")
        .and_then(Json::as_str)
        .map(str::to_string);
    let before = requested_session_id
        .as_deref()
        .and_then(|session_id| service.native_event_ids(session_id));
    let result = service.host.session_service.create_session(&params).await?;
    if let Some(session_id) = snapshot_session_id(&result) {
        service.reconcile_new_native_events(&session_id, before);
        service.record_session_workspace(&session_id, &target.workspace_key);
        let revision = snapshot_revision(&result);
        service.set_session_lifecycle(
            &session_id,
            &target.workspace_key,
            "ready",
            None,
            Some(revision),
        );
    }
    ok(result)
}

async fn resume_session(service: Arc<WitCodeAgentService>, params: Json) -> Result<Value, Error> {
    let target = service.workspace_target(&params)?;
    ensure_workspace_ready(&service, &target, &params).await?;
    let requested_session_id = params
        .get("sessionId")
        .and_then(Json::as_str)
        .map(str::to_string);
    if let Some(requested) = requested_session_id.as_deref() {
        ensure_session_workspace_not_conflicting(&service, &target, requested)?;
    }
    let before = requested_session_id
        .as_deref()
        .and_then(|session_id| service.native_event_ids(session_id));
    let result = service.host.session_service.resume_session(&params).await?;
    if let Some(session_id) = snapshot_session_id(&result) {
        if snapshot_workspace_matches_target(&result, &target) == Some(false) {
            return Err(plain(format!("Session not found: {session_id}")));
        }
        service.reconcile_new_native_events(&session_id, before);
        service.record_session_workspace(&session_id, &target.workspace_key);
        let revision = snapshot_revision(&result);
        service.set_session_lifecycle(
            &session_id,
            &target.workspace_key,
            "ready",
            None,
            Some(revision),
        );
    }
    ok(result)
}

async fn list_sessions(service: Arc<WitCodeAgentService>, params: Json) -> Result<Value, Error> {
    let result = service.host.session_service.list_sessions(&params).await?;
    if let Ok(target) = WorkspaceTarget::from_params(&params) {
        if let Some(sessions) = result.as_array() {
            for session in sessions {
                if let Some(session_id) = session.get("sessionId").and_then(Json::as_str) {
                    // The listing only filters by directory; never cache a
                    // binding that the persisted row does not confirm.
                    if session_workspace_ownership(&service, &target, session_id)
                        == SessionWorkspaceOwnership::Owned
                    {
                        service.record_session_workspace(session_id, &target.workspace_key);
                    }
                }
            }
        }
    }
    ok(result)
}

async fn read_session(service: Arc<WitCodeAgentService>, params: Json) -> Result<Value, Error> {
    let target = service.workspace_target(&params)?;
    let session_id = require_session_id(&params)?;
    ensure_session_workspace_not_conflicting(&service, &target, &session_id)?;
    let result = service.host.session_service.read_session(&params).await?;
    if snapshot_workspace_matches_target(&result, &target) == Some(false) {
        return Err(plain(format!("Session not found: {session_id}")));
    }
    service.record_session_workspace(&session_id, &target.workspace_key);
    touch_lifecycle(&service, &session_id, &target.workspace_key, &result);
    ok(result)
}

fn touch_lifecycle(
    service: &WitCodeAgentService,
    session_id: &str,
    workspace_key: &str,
    snapshot: &Json,
) {
    let revision = snapshot_revision(snapshot);
    let mut state = service.lock_inner();
    let generation = state.generation;
    state
        .session_lifecycles
        .entry(session_id.to_string())
        .and_modify(|record| {
            record.revision = revision;
            record.workspace_key = workspace_key.to_string();
            record.generation = generation;
        })
        .or_insert_with(|| crate::state::SessionLifecycle {
            session_id: session_id.to_string(),
            workspace_key: workspace_key.to_string(),
            state: "ready".to_string(),
            generation,
            revision,
            last_error: None,
        });
}

async fn read_session_messages(
    service: Arc<WitCodeAgentService>,
    params: Json,
) -> Result<Value, Error> {
    let session_id = require_session_id(&params)?;
    let target = WorkspaceTarget::from_params(&params).ok();
    if let Some(target) = target.as_ref() {
        ensure_session_workspace_not_conflicting(&service, target, &session_id)?;
    }
    let result = service
        .host
        .session_service
        .read_session_messages(&params)
        .await?;
    if let Some(target) = target.as_ref() {
        if session_workspace_ownership(&service, target, &session_id)
            == SessionWorkspaceOwnership::Owned
        {
            service.record_session_workspace(&session_id, &target.workspace_key);
        }
    }
    let mut messages = result.as_array().cloned().unwrap_or_default();
    enhance_messages_from_sqlite(&service, &session_id, &mut messages);
    ok(Json::Array(messages))
}

/// The `witcode-session` protocol mapping drops the model-input JSON stored by
/// `SqliteContextStore` (agent turns write `ModelInputMessage` rows with no
/// `part` rows). This reads the same SQLite `message` table and synthesizes
/// protocol text parts so messages written by agent turns are readable back.
fn enhance_messages_from_sqlite(
    service: &WitCodeAgentService,
    session_id: &str,
    messages: &mut [Json],
) {
    use rusqlite::OpenFlags;
    let path = service.paths.session_db_path();
    let Ok(conn) = rusqlite::Connection::open_with_flags(
        &path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    ) else {
        return;
    };
    let Ok(mut statement) = conn.prepare(
        "SELECT data FROM message WHERE session_id = ?1 \
         ORDER BY COALESCE(sequence, 9223372036854775807) ASC, time_created ASC, id ASC",
    ) else {
        return;
    };
    let rows: Vec<String> = statement
        .query_map([session_id], |row| row.get::<_, String>(0))
        .map(|iter| iter.filter_map(Result::ok).collect())
        .unwrap_or_default();
    if rows.len() != messages.len() {
        // Only align positionally when the row set matches one-to-one.
        return;
    }
    for (index, message) in messages.iter_mut().enumerate() {
        let parts_empty = message
            .get("parts")
            .and_then(Json::as_array)
            .map(Vec::is_empty)
            .unwrap_or(true);
        if !parts_empty {
            continue;
        }
        let Ok(raw) = serde_json::from_str::<Json>(&rows[index]) else {
            continue;
        };
        let Some(raw_obj) = raw.as_object() else {
            continue;
        };
        let message_id = message
            .pointer("/info/messageId")
            .and_then(Json::as_str)
            .unwrap_or("message")
            .to_string();
        let role = raw_obj
            .get("role")
            .and_then(Json::as_str)
            .unwrap_or("user")
            .to_string();
        let text = raw_message_text(raw_obj);
        let mut parts: Vec<Json> = Vec::new();
        if !text.is_empty() || role == "user" || role == "assistant" {
            let part_id = format!("prt_{}", uuid::Uuid::new_v4());
            let text_value = if role == "tool" && text.is_empty() {
                String::new()
            } else {
                text
            };
            parts.push(json!({
                "partId": part_id,
                "sessionId": session_id,
                "messageId": message_id,
                "type": "text",
                "text": text_value,
            }));
        }
        if let Some(obj) = message.as_object_mut() {
            obj.insert("parts".to_string(), Json::Array(parts));
            if let Some(info) = obj.get_mut("info").and_then(Json::as_object_mut) {
                info.insert("role".to_string(), Json::String(role));
            }
        }
    }
}

fn raw_message_text(raw: &Map<String, Json>) -> String {
    let content = raw.get("content");
    match content {
        Some(Json::String(text)) => text.clone(),
        Some(Json::Array(blocks)) => {
            let mut out = String::new();
            for block in blocks {
                match block {
                    Json::String(text) => out.push_str(text),
                    Json::Object(obj) => {
                        if matches!(
                            obj.get("type").and_then(Json::as_str),
                            Some("text") | Some("reasoning")
                        ) {
                            if let Some(text) = obj.get("text").and_then(Json::as_str) {
                                out.push_str(text);
                            }
                        }
                    }
                    _ => {}
                }
            }
            out
        }
        Some(Json::Object(obj)) => obj
            .get("text")
            .and_then(Json::as_str)
            .unwrap_or("")
            .to_string(),
        _ => String::new(),
    }
}

async fn read_session_events(
    service: Arc<WitCodeAgentService>,
    params: Json,
) -> Result<Value, Error> {
    let session_id = require_session_id(&params)?;
    let target = WorkspaceTarget::from_params(&params).ok();
    if let Some(target) = target.as_ref() {
        ensure_session_workspace_not_conflicting(&service, target, &session_id)?;
    }
    let result = service.read_all_session_events(&params).await?;
    if let Some(target) = target.as_ref() {
        if session_workspace_ownership(&service, target, &session_id)
            == SessionWorkspaceOwnership::Owned
        {
            service.record_session_workspace(&session_id, &target.workspace_key);
        }
    }
    ok(result)
}

async fn close_session(service: Arc<WitCodeAgentService>, params: Json) -> Result<Value, Error> {
    let target = service.workspace_target(&params)?;
    let session_id = require_session_id(&params)?;
    ensure_session_workspace_not_conflicting(&service, &target, &session_id)?;
    if let Some(turn) = service.lock_inner().active_turns.remove(&session_id) {
        turn.cancel.cancel();
    }
    if let Some(operation) = service.lock_inner().compact_operations.remove(&session_id) {
        operation.cancel.cancel();
    }
    let before = service.native_event_ids(&session_id);
    let result = service.host.session_service.close_session(&params).await;
    result?;
    service.reconcile_new_native_events(&session_id, before);
    if session_workspace_ownership(&service, &target, &session_id)
        == SessionWorkspaceOwnership::Owned
    {
        service.record_session_workspace(&session_id, &target.workspace_key);
    }
    service.set_session_lifecycle(&session_id, &target.workspace_key, "stopping", None, None);
    service.set_session_lifecycle(&session_id, &target.workspace_key, "unloaded", None, None);
    // The native session service has no deferred `closed` flag; a successful
    // close maps to upstream's default `true`.
    ok(json!(true))
}

async fn ensure_session_ready(
    service: Arc<WitCodeAgentService>,
    params: Json,
) -> Result<Value, Error> {
    let target = service.workspace_target(&params)?;
    let session_id = require_session_id(&params)?;
    ensure_workspace_ready(&service, &target, &params).await?;
    ensure_session_workspace_owned(&service, &target, &session_id)?;
    let snapshot = service.v4_runtime().snapshot(&session_id).await;
    if snapshot.is_none() {
        let session_params = session_target_params(&target, &session_id);
        let before = service.native_event_ids(&session_id);
        let resumed = service
            .host
            .session_service
            .resume_session(&session_params)
            .await;
        if resumed.is_ok() {
            service.reconcile_new_native_events(&session_id, before);
        }
        if let Err(error) = resumed {
            if service.v4_runtime().snapshot(&session_id).await.is_none() {
                let message = format!("ensureSessionReady failed: {}", error.message());
                service.set_session_lifecycle(
                    &session_id,
                    &target.workspace_key,
                    "faulted",
                    Some(json!({"operation": "ensureReady", "code": "session_unavailable", "message": message})),
                    None,
                );
                return Err(plain(message));
            }
        }
    }
    service.record_session_workspace(&session_id, &target.workspace_key);
    service.set_session_lifecycle(&session_id, &target.workspace_key, "starting", None, None);
    service.set_session_lifecycle(&session_id, &target.workspace_key, "ready", None, None);
    void_result()
}

async fn get_session_lifecycle(
    service: Arc<WitCodeAgentService>,
    params: Json,
) -> Result<Value, Error> {
    let session_id = require_session_id(&params)?;
    if let Ok(target) = WorkspaceTarget::from_params(&params) {
        match session_workspace_ownership(&service, &target, &session_id) {
            SessionWorkspaceOwnership::Conflict => {
                return Err(plain(format!("Session not found: {session_id}")));
            }
            SessionWorkspaceOwnership::Unknown => return ok(Json::Null),
            SessionWorkspaceOwnership::Owned => {
                service.record_session_workspace(&session_id, &target.workspace_key);
            }
        }
    }
    match service.session_lifecycle(&session_id) {
        Some(value) => ok(value),
        None => ok(Json::Null),
    }
}

pub(crate) fn parse_mode(value: Option<&str>) -> CollaborationMode {
    match value
        .unwrap_or("build")
        .trim()
        .to_ascii_lowercase()
        .as_str()
    {
        "plan" => CollaborationMode::Plan,
        "edit" => CollaborationMode::Edit,
        "yolo" => CollaborationMode::Yolo,
        "guarded" => CollaborationMode::Guarded,
        "auto" => CollaborationMode::Auto,
        _ => CollaborationMode::Build,
    }
}

pub(crate) fn model_from_params(params: &Json) -> Option<(String, String)> {
    let candidate = params
        .get("modelSelection")
        .filter(|value| value.is_object())
        .or_else(|| params.get("model").filter(|value| value.is_object()));
    if let Some(object) = candidate {
        let provider = object
            .get("providerId")
            .or_else(|| object.get("provider"))
            .and_then(Json::as_str);
        let model = object
            .get("modelId")
            .or_else(|| object.get("model"))
            .and_then(Json::as_str);
        if let (Some(provider), Some(model)) = (provider, model) {
            if !provider.trim().is_empty() && !model.trim().is_empty() {
                return Some((provider.trim().to_string(), model.trim().to_string()));
            }
        }
    }
    let provider = opt_str(params, "providerId").or_else(|| opt_str(params, "provider"));
    let model = opt_str(params, "modelId");
    match (provider, model) {
        (Some(provider), Some(model))
            if !provider.trim().is_empty() && !model.trim().is_empty() =>
        {
            Some((provider, model))
        }
        _ => None,
    }
}

pub(crate) fn parse_turn_attachments(params: &Json) -> Vec<TurnAttachment> {
    let Some(items) = params.get("attachments").and_then(Json::as_array) else {
        return Vec::new();
    };
    items
        .iter()
        .filter_map(|item| {
            let obj = item.as_object()?;
            let raw_type = obj
                .get("type")
                .and_then(Json::as_str)
                .unwrap_or("")
                .to_ascii_lowercase();
            let mime = obj
                .get("mimeType")
                .or_else(|| obj.get("mime"))
                .and_then(Json::as_str)
                .map(str::to_string);
            let file_name = obj
                .get("filename")
                .or_else(|| obj.get("fileName"))
                .or_else(|| obj.get("name"))
                .and_then(Json::as_str)
                .map(str::to_string);
            let path = obj
                .get("path")
                .or_else(|| obj.get("localPath"))
                .or_else(|| obj.get("filePath"))
                .and_then(Json::as_str)
                .map(str::to_string);
            let content = obj
                .get("content")
                .or_else(|| obj.get("text"))
                .and_then(Json::as_str)
                .map(str::to_string);
            let attachment_type = match raw_type.as_str() {
                "file" | "document" => TurnAttachmentType::File,
                "image" => TurnAttachmentType::Image,
                "video" => TurnAttachmentType::Video,
                "pdf" => TurnAttachmentType::Pdf,
                "url" => TurnAttachmentType::Url,
                _ => match mime.as_deref().unwrap_or("") {
                    mime if mime.starts_with("image/") => TurnAttachmentType::Image,
                    mime if mime.starts_with("video/") => TurnAttachmentType::Video,
                    "application/pdf" => TurnAttachmentType::Pdf,
                    _ => {
                        if path
                            .as_deref()
                            .map(|p| p.starts_with("http"))
                            .unwrap_or(false)
                        {
                            TurnAttachmentType::Url
                        } else {
                            TurnAttachmentType::File
                        }
                    }
                },
            };
            let size_bytes = obj
                .get("sizeBytes")
                .or_else(|| obj.get("size"))
                .and_then(Json::as_u64);
            Some(TurnAttachment {
                attachment_type,
                path,
                content,
                source_kind: None,
                message_count: None,
                filename: file_name,
                mime_type: mime,
                size_bytes,
            })
        })
        .collect()
}

/// Origin metadata attached to a turn started from a V4 command / legacy RPC.
#[derive(Debug, Clone, Default)]
pub(crate) struct TurnOrigin {
    pub command_id: Option<String>,
    /// Validated `BotGroupInputSource` (camelCase JSON) forwarded to the host
    /// turn request so the runtime can project trusted input intent.
    pub bot_group_source: Option<Json>,
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn start_turn_task(
    service: Arc<WitCodeAgentService>,
    target: WorkspaceTarget,
    session_id: String,
    input: String,
    model: Option<(String, String)>,
    mode: CollaborationMode,
    attachments: Vec<TurnAttachment>,
    cancel: CancelToken,
    turn_id: String,
    origin: TurnOrigin,
) {
    let mut sync_base = Map::new();
    sync_base.insert("sessionId".to_string(), Json::String(session_id.clone()));
    sync_base.insert(
        "workspacePath".to_string(),
        Json::String(target.workspace_path.clone()),
    );
    if let Some(identity) = &target.workspace_identity {
        sync_base.insert(
            "workspaceIdentity".to_string(),
            Json::String(identity.clone()),
        );
    }
    sync_base.insert("mode".to_string(), Json::String(mode.as_str().to_string()));
    if let Some((provider_id, model_id)) = &model {
        sync_base.insert(
            "model".to_string(),
            Json::String(format!("{provider_id}/{model_id}")),
        );
    }
    let sync_base = Json::Object(sync_base);
    let mut request = AgentTurnRequest::new(
        std::path::PathBuf::from(&target.workspace_path),
        session_id.clone(),
        input.clone(),
    )
    .with_mode(mode)
    .with_cancel(cancel.clone())
    .with_attachments(attachments);
    if let Some(identity) = &target.workspace_identity {
        request = request.with_workspace_identity(identity.clone());
    }
    if let Some((provider_id, model_id)) = model {
        request = request.with_model(provider_id, model_id);
    }
    if let Some(command_id) = &origin.command_id {
        request = request.with_source_command_id(command_id.clone());
    }
    if let Some(bot_group_source) = &origin.bot_group_source {
        request = request.with_bot_group_source(bot_group_source.clone());
    }
    let command_id = origin.command_id;
    let active_turn_id = turn_id.clone();
    let cancel_state = cancel.clone();
    let Ok(handle) = tokio::runtime::Handle::try_current() else {
        tracing::warn!(
            session_id = %session_id,
            "background agent turn could not start: no tokio runtime handle"
        );
        return;
    };
    {
        let mut state = service.lock_inner();
        let turn_number = state.turn_numbers.entry(session_id.clone()).or_insert(0);
        *turn_number += 1;
        state.active_turns.insert(
            session_id.clone(),
            crate::state::ActiveTurn {
                turn_id: active_turn_id.clone(),
                cancel,
                command_id,
                input_id: None,
            },
        );
    }
    handle.spawn(async move {
        let _active_slot = ActiveTurnSlot {
            service: Arc::clone(&service),
            session_id: session_id.clone(),
            turn_id: active_turn_id.clone(),
        };
        service.set_session_lifecycle(&session_id, &target.workspace_key, "starting", None, None);
        service.set_session_lifecycle(&session_id, &target.workspace_key, "ready", None, None);
        // Run the native turn in its own task so a panic surfaces as an error
        // that can settle the projection instead of skipping the terminal
        // event and leaving the active-turn slot / Running state behind.
        let runner = Arc::clone(&service);
        let result = match tokio::spawn(async move {
            runner
                .host
                .agent
                .run_turn(request)
                .await
                .map_err(|error| error.message)
        })
        .await
        {
            Ok(result) => result,
            Err(join_error) => Err(format!(
                "background agent turn task terminated unexpectedly: {join_error}"
            )),
        };
        // Release this turn's active slot (unless `stop` already removed it
        // or a newer turn replaced it) before deciding whether the projection
        // still needs a terminal settlement.
        release_active_turn(&service, &session_id, &active_turn_id);
        let superseded = active_turn_superseded(&service, &session_id, &active_turn_id);
        match result {
            Ok(result) => {
                let revision = result
                    .snapshot
                    .as_ref()
                    .map(|snapshot| snapshot.revision)
                    .unwrap_or(0);
                service.set_session_lifecycle(
                    &session_id,
                    &target.workspace_key,
                    "ready",
                    None,
                    Some(revision),
                );
                service.emit_context_composition_changed(&session_id, revision);
                if let Some(mut params) = sync_base.as_object().cloned() {
                    params.insert(
                        "status".to_string(),
                        Json::String("completed".to_string()),
                    );
                    params.insert("updatedAt".to_string(), json!(now_ms()));
                    service.sync_task_index(Json::Object(params));
                }
                if !superseded {
                    let settlement = if cancel_state.is_cancelled() {
                        StuckTurnSettlement::Interrupted
                    } else {
                        StuckTurnSettlement::Completed {
                            result_type: result.outcome.result_type.as_str().to_string(),
                        }
                    };
                    service
                        .settle_stuck_v4_turn(&session_id, settlement)
                        .await;
                }
            }
            Err(message) => {
                tracing::warn!(session_id = %session_id, error = %message, "background agent turn failed");
                if !superseded {
                    let settlement = if cancel_state.is_cancelled() {
                        StuckTurnSettlement::Interrupted
                    } else {
                        StuckTurnSettlement::Failed {
                            message: message.clone(),
                        }
                    };
                    service
                        .settle_stuck_v4_turn(&session_id, settlement)
                        .await;
                }
                service.set_session_lifecycle(
                    &session_id,
                    &target.workspace_key,
                    "faulted",
                    Some(json!({"operation": "ensureReady", "code": "turn_failed", "message": message})),
                    None,
                );
                let payload = json!({
                    "type": "session.event",
                    "event": {
                        "eventId": format!("evt_{}", uuid::Uuid::new_v4()),
                        "sessionId": session_id,
                        "seq": 0,
                        "timestamp": now_ms(),
                        "type": "turn.failed",
                        "payload": {
                            "error": {"type": "turn_error", "message": message},
                            "turnPhase": "turn",
                        },
                    }
                });
                service.emit_session_event(payload);
                if let Some(mut params) = sync_base.as_object().cloned() {
                    params.insert("status".to_string(), Json::String("error".to_string()));
                    params.insert("updatedAt".to_string(), json!(now_ms()));
                    service.sync_task_index(Json::Object(params));
                }
            }
        }
    });
}

/// RAII cleanup for one background turn's `active_turns` slot (covers early
/// returns and panics in the spawned task).
struct ActiveTurnSlot {
    service: Arc<WitCodeAgentService>,
    session_id: String,
    turn_id: String,
}

impl Drop for ActiveTurnSlot {
    fn drop(&mut self) {
        release_active_turn(&self.service, &self.session_id, &self.turn_id);
    }
}

fn release_active_turn(service: &WitCodeAgentService, session_id: &str, turn_id: &str) {
    let mut state = service.lock_inner();
    if state
        .active_turns
        .get(session_id)
        .is_some_and(|turn| turn.turn_id == turn_id)
    {
        state.active_turns.remove(session_id);
    }
}

fn active_turn_superseded(service: &WitCodeAgentService, session_id: &str, turn_id: &str) -> bool {
    service
        .lock_inner()
        .active_turns
        .get(session_id)
        .is_some_and(|turn| turn.turn_id != turn_id)
}

async fn send_prompt(service: Arc<WitCodeAgentService>, params: Json) -> Result<Value, Error> {
    let target = service.workspace_target(&params)?;
    let session_id = require_session_id(&params)?;
    let content = params
        .get("content")
        .and_then(Json::as_str)
        .or_else(|| params.get("input").and_then(Json::as_str))
        .or_else(|| params.get("text").and_then(Json::as_str))
        .or_else(|| params.get("prompt").and_then(Json::as_str))
        .or_else(|| params.get("message").and_then(Json::as_str))
        .map(str::to_string)
        .ok_or_else(|| crate::wire::invalid_params("content must be a non-empty string"))?;
    if content.trim().is_empty() {
        return Err(crate::wire::invalid_params(
            "content must be a non-empty string",
        ));
    }
    ensure_workspace_ready(&service, &target, &params).await?;
    let pre_ownership = session_workspace_ownership(&service, &target, &session_id);
    if pre_ownership == SessionWorkspaceOwnership::Conflict {
        return Err(plain(format!("Session not found: {session_id}")));
    }
    let pre_verified_owned = pre_ownership == SessionWorkspaceOwnership::Owned;
    if let Some(existing) = service.lock_inner().active_turns.get(&session_id) {
        let _ = existing;
        return Err(plain(format!(
            "Session {session_id} already has an active turn"
        )));
    }
    let mode = if params
        .get("planEnabled")
        .and_then(Json::as_bool)
        .unwrap_or(false)
    {
        CollaborationMode::Plan
    } else {
        parse_mode(opt_str(&params, "mode").as_deref())
    };
    let model = model_from_params(&params);
    let attachments = parse_turn_attachments(&params);
    let cancel = CancelToken::new();
    let cancel_state = cancel.clone();
    let turn_id = format!("turn_{}", uuid::Uuid::new_v4());
    let input_id =
        opt_str(&params, "inputId").unwrap_or_else(|| format!("input_{}", uuid::Uuid::new_v4()));
    {
        let mut state = service.lock_inner();
        let turn_number = state.turn_numbers.entry(session_id.clone()).or_insert(0);
        *turn_number += 1;
        state.active_turns.insert(
            session_id.clone(),
            crate::state::ActiveTurn {
                turn_id: turn_id.clone(),
                cancel: cancel.clone(),
                command_id: None,
                input_id: Some(input_id.clone()),
            },
        );
    }
    let _active_slot = ActiveTurnSlot {
        service: Arc::clone(&service),
        session_id: session_id.clone(),
        turn_id: turn_id.clone(),
    };
    // Only transition lifecycle for sessions whose ownership is already
    // verified; an unknown session may still be created by the host below and
    // must not be pre-bound to this workspace if the turn fails.
    if pre_verified_owned {
        service.set_session_lifecycle(&session_id, &target.workspace_key, "starting", None, None);
    }
    let mut request = AgentTurnRequest::new(
        std::path::PathBuf::from(&target.workspace_path),
        session_id.clone(),
        content.clone(),
    )
    .with_mode(mode)
    .with_cancel(cancel)
    .with_attachments(attachments);
    if let Some(identity) = &target.workspace_identity {
        request = request.with_workspace_identity(identity.clone());
    }
    if let Some((provider_id, model_id)) = model {
        request = request.with_model(provider_id, model_id);
    }
    if pre_verified_owned {
        service.set_session_lifecycle(&session_id, &target.workspace_key, "ready", None, None);
    }
    let result = service.host.agent.run_turn(request).await;
    release_active_turn(&service, &session_id, &turn_id);
    let superseded = active_turn_superseded(&service, &session_id, &turn_id);
    if !superseded {
        let settlement = match &result {
            Ok(result) => StuckTurnSettlement::Completed {
                result_type: result.outcome.result_type.as_str().to_string(),
            },
            Err(_) if cancel_state.is_cancelled() => StuckTurnSettlement::Interrupted,
            Err(error) => StuckTurnSettlement::Failed {
                message: error.message.clone(),
            },
        };
        service.settle_stuck_v4_turn(&session_id, settlement).await;
    }
    match result {
        Ok(result) => {
            // The host verified/created the persisted session for this
            // workspace during the turn; only now cache the binding.
            service.record_session_workspace(&session_id, &target.workspace_key);
            let revision = result
                .snapshot
                .as_ref()
                .map(|snapshot| snapshot.revision)
                .unwrap_or(0);
            service.set_session_lifecycle(
                &session_id,
                &target.workspace_key,
                "ready",
                None,
                Some(revision),
            );
            service.emit_context_composition_changed(&session_id, revision);
            ok(json!({
                "sessionId": session_id,
                "accepted": true,
                "stateRevision": revision,
            }))
        }
        Err(error) => {
            let message = error.message.clone();
            // Only mark faulted when the session is confirmed to belong to
            // this workspace (the host may have persisted it before failing);
            // never bind an unrelated/unknown session to this workspace.
            if session_workspace_ownership(&service, &target, &session_id)
                == SessionWorkspaceOwnership::Owned
            {
                service.record_session_workspace(&session_id, &target.workspace_key);
                service.set_session_lifecycle(
                    &session_id,
                    &target.workspace_key,
                    "faulted",
                    Some(json!({"operation": "ensureReady", "code": "turn_failed", "message": message})),
                    None,
                );
            }
            Err(plain(format!("sendPrompt failed: {message}")))
        }
    }
}

/// Resolves the workspace target for a session-scoped method whose contract
/// params carry no `workspacePath` (`compactSession`): recorded session 鈫?/// workspace mapping first, then the persisted `session.directory` column.
fn resolve_session_target(
    service: &WitCodeAgentService,
    params: &Json,
    session_id: &str,
) -> Result<WorkspaceTarget, Error> {
    if let Ok(target) = WorkspaceTarget::from_params(params) {
        return Ok(target);
    }
    match session_workspace_binding_from_sqlite(service, session_id) {
        Ok(Some(binding)) if !binding.deleted => {
            if let Some(identity) = binding.workspace_id.clone() {
                return Ok(WorkspaceTarget {
                    workspace_path: binding
                        .directory
                        .clone()
                        .unwrap_or_else(|| identity.clone()),
                    workspace_identity: Some(identity.clone()),
                    workspace_key: identity,
                });
            }
            if let Some(directory) = binding.directory {
                return Ok(WorkspaceTarget {
                    workspace_key: directory.clone(),
                    workspace_path: directory,
                    workspace_identity: None,
                });
            }
        }
        Ok(_) => {}
        Err(error) => return Err(error),
    }
    {
        let state = service.lock_inner();
        if let Some(key) = state.workspace_for_session(session_id) {
            if let Some((path, identity)) = state.workspace_targets.get(key) {
                return Ok(WorkspaceTarget {
                    workspace_path: path.clone(),
                    workspace_identity: identity.clone(),
                    workspace_key: key.to_string(),
                });
            }
            return Ok(WorkspaceTarget {
                workspace_path: key.to_string(),
                workspace_identity: None,
                workspace_key: key.to_string(),
            });
        }
    }
    Err(plain(format!("Session not found: {session_id}")))
}

/// Persisted workspace facts from the `session` row.
#[derive(Debug, Clone)]
pub(crate) struct PersistedSessionWorkspaceBinding {
    pub directory: Option<String>,
    pub workspace_id: Option<String>,
    /// Soft-deleted rows never authorize access.
    pub deleted: bool,
}

impl PersistedSessionWorkspaceBinding {
    pub(crate) fn has_binding(&self) -> bool {
        self.workspace_id.is_some() || self.directory.is_some()
    }
}

/// Busy timeout for read-only session SQLite connections (matches the session
/// store's writer timeout; avoids spurious `SQLITE_BUSY` failures while the
/// session DB is being migrated/checkpointed).
pub(crate) const SESSION_DB_READ_BUSY_TIMEOUT: Duration = Duration::from_millis(5_000);

/// Reads the workspace binding columns from the persisted `session` row at
/// `session_db_path`.
///
/// Distinguishes "no row / no database" (`Ok(None)`) from database/query
/// failures (`Err`) so callers can fail closed on storage errors instead of
/// treating the session as unbound. Soft-deleted rows are returned with
/// `deleted = true`; callers must never authorize deleted sessions.
pub(crate) fn read_persisted_session_workspace_binding(
    session_db_path: &Path,
    session_id: &str,
) -> Result<Option<PersistedSessionWorkspaceBinding>, String> {
    use rusqlite::OpenFlags;
    if !session_db_path.exists() {
        return Ok(None);
    }
    let connection = rusqlite::Connection::open_with_flags(
        session_db_path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|error| format!("session database is unavailable: {error}"))?;
    connection
        .busy_timeout(SESSION_DB_READ_BUSY_TIMEOUT)
        .map_err(|error| format!("session database busy_timeout failed: {error}"))?;
    match connection.query_row(
        "SELECT directory, workspace_id, time_deleted FROM session WHERE id = ?1",
        [session_id],
        |row| {
            Ok((
                row.get::<_, Option<String>>(0)?,
                row.get::<_, Option<String>>(1)?,
                row.get::<_, Option<i64>>(2)?,
            ))
        },
    ) {
        Ok((directory, workspace_id, time_deleted)) => Ok(Some(PersistedSessionWorkspaceBinding {
            directory: directory
                .map(|value| value.trim().to_string())
                .filter(|value| !value.is_empty()),
            workspace_id: workspace_id
                .map(|value| value.trim().to_string())
                .filter(|value| !value.is_empty()),
            deleted: time_deleted.is_some(),
        })),
        Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
        Err(error) => Err(format!("reading session workspace binding failed: {error}")),
    }
}

/// Reads the workspace binding columns from the persisted `session` row.
///
/// Distinguishes "no row" (`Ok(None)`) from database/query failures (`Err`) so
/// callers can fail closed on storage errors instead of treating the session
/// as unbound.
pub(crate) fn session_workspace_binding_from_sqlite(
    service: &WitCodeAgentService,
    session_id: &str,
) -> Result<Option<PersistedSessionWorkspaceBinding>, Error> {
    read_persisted_session_workspace_binding(&service.paths.session_db_path(), session_id)
        .map_err(plain)
}

/// Returns `true` when a non-deleted persisted session row proves that
/// `workspace_path` / `workspace_identity` do not belong together (same path
/// with a different/absent identity, or same identity with a different path).
pub(crate) fn session_db_workspace_conflicts(
    session_db_path: &Path,
    workspace_path: &str,
    workspace_identity: Option<&str>,
) -> Result<bool, String> {
    use rusqlite::OpenFlags;
    if !session_db_path.exists() {
        return Ok(false);
    }
    let requested_identity = workspace_identity
        .map(str::trim)
        .filter(|value| !value.is_empty());
    let requested_path_norm = crate::v4_methods::normalize_workspace_path_for_match(workspace_path);
    let connection = rusqlite::Connection::open_with_flags(
        session_db_path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|error| format!("session database is unavailable: {error}"))?;
    connection
        .busy_timeout(SESSION_DB_READ_BUSY_TIMEOUT)
        .map_err(|error| format!("session database busy_timeout failed: {error}"))?;
    let mut statement = connection
        .prepare(
            "SELECT directory, workspace_id FROM session \
             WHERE time_deleted IS NULL \
               AND ((?1 IS NOT NULL AND workspace_id = ?1) OR directory = ?2)",
        )
        .map_err(|error| format!("session workspace validation query failed: {error}"))?;
    let mut rows = statement
        .query(rusqlite::params![requested_identity, workspace_path])
        .map_err(|error| format!("session workspace validation query failed: {error}"))?;
    while let Some(row) = rows
        .next()
        .map_err(|error| format!("session workspace validation query failed: {error}"))?
    {
        let directory: Option<String> = row
            .get(0)
            .map_err(|error| format!("session workspace validation row failed: {error}"))?;
        let identity: Option<String> = row
            .get(1)
            .map_err(|error| format!("session workspace validation row failed: {error}"))?;
        let directory = directory
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty());
        let identity = identity
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty());
        if directory.is_none() && identity.is_none() {
            continue;
        }
        let same_path = directory.as_deref().is_some_and(|dir| {
            let norm = crate::v4_methods::normalize_workspace_path_for_match(dir);
            !norm.is_empty() && norm == requested_path_norm
        });
        let same_identity = identity.is_some() && identity.as_deref() == requested_identity;
        if same_path || same_identity {
            let path_matches = match directory.as_deref() {
                Some(dir) => {
                    crate::v4_methods::normalize_workspace_path_for_match(dir)
                        == requested_path_norm
                }
                None => true,
            };
            let identity_matches = identity.as_deref() == requested_identity;
            if !(path_matches && identity_matches) {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

#[allow(dead_code)]
pub(crate) fn session_directory_from_sqlite(
    service: &WitCodeAgentService,
    session_id: &str,
) -> Option<String> {
    match session_workspace_binding_from_sqlite(service, session_id) {
        Ok(Some(binding)) if !binding.deleted => binding.directory,
        _ => None,
    }
}

async fn read_session_snapshot(
    service: &WitCodeAgentService,
    target: &WorkspaceTarget,
    session_id: &str,
) -> Result<Json, Error> {
    let params = session_target_params(target, session_id);
    service.host.session_service.read_session(&params).await
}

/// Starts a registered manual compaction in the background and releases the
/// operation lock when it terminates.
///
/// The runtime emits `compact_started` / `compact_boundary` /
/// `compact_completed` / `compact_failed` through the live update listener, so
/// here only lifecycle bookkeeping remains.
pub(crate) fn start_compact_task(
    service: Arc<WitCodeAgentService>,
    target: WorkspaceTarget,
    session_id: String,
    request: AgentCompactRequest,
    operation_id: String,
) {
    let Ok(handle) = tokio::runtime::Handle::try_current() else {
        tracing::warn!(
            session_id = %session_id,
            operation_id = %operation_id,
            "manual context compaction could not start: no tokio runtime handle"
        );
        service.lock_inner().compact_operations.remove(&session_id);
        return;
    };
    handle.spawn(async move {
        service.set_session_lifecycle(&session_id, &target.workspace_key, "starting", None, None);
        service.set_session_lifecycle(&session_id, &target.workspace_key, "ready", None, None);
        let result = service.host.agent.run_compact(request).await;
        service.lock_inner().compact_operations.remove(&session_id);
        match result {
            Ok(result) => {
                let revision = result
                    .snapshot
                    .as_ref()
                    .map(|snapshot| snapshot.revision)
                    .unwrap_or(0);
                service.set_session_lifecycle(
                    &session_id,
                    &target.workspace_key,
                    "ready",
                    None,
                    Some(revision),
                );
                service.emit_context_composition_changed(&session_id, revision);
            }
            Err(error) => {
                // The runtime already reported `compact_failed` for failures
                // after it started; a pre-runtime failure is logged and leaves
                // the session usable (compaction never corrupts history).
                tracing::warn!(
                    session_id = %session_id,
                    operation_id = %operation_id,
                    error = %error.message,
                    "manual context compaction failed"
                );
                let revision = service
                    .v4_runtime()
                    .snapshot(&session_id)
                    .await
                    .map(|snapshot| snapshot.revision)
                    .unwrap_or(0);
                service.set_session_lifecycle(
                    &session_id,
                    &target.workspace_key,
                    "ready",
                    None,
                    Some(revision),
                );
            }
        }
    });
}

async fn compact_session(service: Arc<WitCodeAgentService>, params: Json) -> Result<Value, Error> {
    let session_id = require_session_id(&params)?;
    let input_id = match params.get("inputId") {
        None | Some(Json::Null) => None,
        Some(Json::String(value)) if !value.trim().is_empty() => Some(value.trim().to_string()),
        Some(_) => {
            return Err(crate::wire::invalid_params(
                "inputId must be a non-empty string",
            ))
        }
    };
    let instructions = match params.get("instructions") {
        None | Some(Json::Null) => None,
        Some(Json::String(value)) if !value.trim().is_empty() => Some(value.clone()),
        Some(Json::String(_)) => None,
        Some(_) => return Err(crate::wire::invalid_params("instructions must be a string")),
    };
    let expected_revision = match params.get("expectedRevision") {
        None | Some(Json::Null) => None,
        Some(value) => Some(value.as_i64().ok_or_else(|| {
            crate::wire::invalid_params("expectedRevision must be a non-negative integer")
        })?),
    };

    let target = resolve_session_target(&service, &params, &session_id)?;
    ensure_workspace_ready(&service, &target, &params).await?;
    ensure_v4_session(&service, &target, &session_id).await?;
    let snapshot = service
        .v4_runtime()
        .snapshot(&session_id)
        .await
        .ok_or_else(|| plain(format!("Session not found: {session_id}")))?;
    let revision = snapshot.revision;
    if let Some(expected) = expected_revision {
        if expected != revision {
            return Err(plain(format!(
                "expectedRevision mismatch: expected {expected}, current {revision}"
            )));
        }
    }
    // `ensure_v4_session` above already verified ownership and cached the
    // session 鈫?workspace binding; nothing to record here.

    // A second compaction for the same session is reported as
    // `already_running` (upstream compact result schema), never queued.
    let existing_operation = service
        .lock_inner()
        .compact_operations
        .get(&session_id)
        .map(|operation| operation.operation_id.clone());
    if let Some(operation_id) = existing_operation {
        let snapshot_json = read_session_snapshot(&service, &target, &session_id).await?;
        let mut compact = Map::new();
        compact.insert(
            "state".to_string(),
            Json::String("already_running".to_string()),
        );
        if let Some(input_id) = &input_id {
            compact.insert("inputId".to_string(), Json::String(input_id.clone()));
        }
        compact.insert("operationId".to_string(), Json::String(operation_id));
        return ok(json!({
            "response": "Context compaction is already running.",
            "snapshot": snapshot_json,
            "compact": Json::Object(compact),
        }));
    }
    // The native runtime has no turn queue; a run in flight is rejected with
    // the upstream `activeTurn` reason instead of silently queueing.
    if service.lock_inner().active_turns.contains_key(&session_id) {
        return Err(plain(format!(
            "activeTurn: session {session_id} is running a turn; retry compaction after it finishes"
        )));
    }

    let model = model_from_params(&params).or_else(|| snapshot_model(&snapshot));
    let requested = model.as_ref().map(|(provider_id, model_id)| AgentModelRef {
        provider_id: provider_id.clone(),
        model_id: model_id.clone(),
    });
    let resolved = service
        .host
        .agent
        .resolve_model(
            std::path::Path::new(&target.workspace_path),
            &session_id,
            requested.as_ref(),
        )
        .await
        .map_err(|error| plain(format!("modelUnavailable: {}", error.message)))?;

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
    .with_custom_instructions(instructions)
    .with_model(resolved.provider_id.clone(), resolved.model_id.clone());
    if let Some(identity) = &target.workspace_identity {
        request = request.with_workspace_identity(identity.clone());
    }
    service.lock_inner().compact_operations.insert(
        session_id.clone(),
        crate::state::CompactOperation {
            operation_id: operation_id.clone(),
            input_id: input_id.clone(),
            cancel,
        },
    );
    start_compact_task(
        Arc::clone(&service),
        target.clone(),
        session_id.clone(),
        request,
        operation_id.clone(),
    );

    let snapshot_json = read_session_snapshot(&service, &target, &session_id).await?;
    let mut compact = Map::new();
    compact.insert("state".to_string(), Json::String("accepted".to_string()));
    if let Some(input_id) = &input_id {
        compact.insert("inputId".to_string(), Json::String(input_id.clone()));
    }
    compact.insert("operationId".to_string(), Json::String(operation_id));
    ok(json!({
        "response": "Context compaction started.",
        "snapshot": snapshot_json,
        "compact": Json::Object(compact),
    }))
}

async fn set_model(service: Arc<WitCodeAgentService>, params: Json) -> Result<Value, Error> {
    let target = service.workspace_target(&params)?;
    let session_id = require_session_id(&params)?;
    ensure_session_workspace_not_conflicting(&service, &target, &session_id)?;
    let before = service.native_event_ids(&session_id);
    let result = service.host.session_service.set_model(&params).await?;
    if let Some(returned_session_id) = snapshot_session_id(&result) {
        if returned_session_id != session_id
            || snapshot_workspace_matches_target(&result, &target) == Some(false)
        {
            return Err(plain(format!("Session not found: {session_id}")));
        }
        service.reconcile_new_native_events(&session_id, before);
        let revision = snapshot_revision(&result);
        touch_lifecycle(&service, &session_id, &target.workspace_key, &result);
        service
            .lock_inner()
            .session_lifecycles
            .entry(returned_session_id)
            .and_modify(|record| {
                record.revision = revision;
            });
        if session_workspace_ownership(&service, &target, &session_id)
            == SessionWorkspaceOwnership::Owned
        {
            service.record_session_workspace(&session_id, &target.workspace_key);
        }
    }
    ok(result)
}

async fn set_mode(service: Arc<WitCodeAgentService>, params: Json) -> Result<Value, Error> {
    let target = service.workspace_target(&params)?;
    let session_id = require_session_id(&params)?;
    ensure_session_workspace_not_conflicting(&service, &target, &session_id)?;
    let before = service.native_event_ids(&session_id);
    let result = service.host.session_service.set_mode(&params).await?;
    if let Some(returned_session_id) = snapshot_session_id(&result) {
        if returned_session_id != session_id
            || snapshot_workspace_matches_target(&result, &target) == Some(false)
        {
            return Err(plain(format!("Session not found: {session_id}")));
        }
        service.reconcile_new_native_events(&session_id, before);
        touch_lifecycle(&service, &session_id, &target.workspace_key, &result);
        if session_workspace_ownership(&service, &target, &session_id)
            == SessionWorkspaceOwnership::Owned
        {
            service.record_session_workspace(&session_id, &target.workspace_key);
        }
    }
    ok(result)
}

async fn set_thought_level(
    service: Arc<WitCodeAgentService>,
    params: Json,
) -> Result<Value, Error> {
    let target = service.workspace_target(&params)?;
    let session_id = require_session_id(&params)?;
    ensure_session_workspace_not_conflicting(&service, &target, &session_id)?;
    let before = service.native_event_ids(&session_id);
    let result = service
        .host
        .session_service
        .set_thought_level(&params)
        .await?;
    if let Some(returned_session_id) = snapshot_session_id(&result) {
        if returned_session_id != session_id
            || snapshot_workspace_matches_target(&result, &target) == Some(false)
        {
            return Err(plain(format!("Session not found: {session_id}")));
        }
        service.reconcile_new_native_events(&session_id, before);
        touch_lifecycle(&service, &session_id, &target.workspace_key, &result);
        if session_workspace_ownership(&service, &target, &session_id)
            == SessionWorkspaceOwnership::Owned
        {
            service.record_session_workspace(&session_id, &target.workspace_key);
        }
    }
    ok(result)
}

async fn stop_session_runtime(
    service: Arc<WitCodeAgentService>,
    params: Json,
) -> Result<Value, Error> {
    let target = service.workspace_target(&params)?;
    let session_id = require_session_id(&params)?;
    ensure_session_workspace_owned(&service, &target, &session_id)?;
    service.set_session_lifecycle(&session_id, &target.workspace_key, "stopping", None, None);
    if let Some(turn) = service.lock_inner().active_turns.remove(&session_id) {
        turn.cancel.cancel();
    }
    if let Some(operation) = service.lock_inner().compact_operations.remove(&session_id) {
        operation.cancel.cancel();
    }
    service.set_session_lifecycle(&session_id, &target.workspace_key, "unloaded", None, None);
    service.record_session_workspace(&session_id, &target.workspace_key);
    void_result()
}

async fn restart_session_runtime(
    service: Arc<WitCodeAgentService>,
    params: Json,
) -> Result<Value, Error> {
    let target = service.workspace_target(&params)?;
    let session_id = require_session_id(&params)?;
    ensure_session_workspace_owned(&service, &target, &session_id)?;
    service.set_session_lifecycle(&session_id, &target.workspace_key, "stopping", None, None);
    if let Some(turn) = service.lock_inner().active_turns.remove(&session_id) {
        turn.cancel.cancel();
    }
    if let Some(operation) = service.lock_inner().compact_operations.remove(&session_id) {
        operation.cancel.cancel();
    }
    // Drop conversation subscriptions for this session (runtime generation bump).
    let topic = conversation_topic(&session_id);
    let routes: Vec<_> = {
        let mut state = service.lock_inner();
        state.generation = state.generation.saturating_add(1);
        let ids: Vec<String> = state
            .subscriptions
            .iter()
            .filter(|(_, route)| route.topic == topic)
            .map(|(id, _)| id.clone())
            .collect();
        ids.into_iter()
            .filter_map(|id| state.subscriptions.remove(&id))
            .collect()
    };
    for route in routes {
        service
            .v4_runtime()
            .unsubscribe(&route.topic, &route.subscription_id, None);
    }
    if service.v4_runtime().snapshot(&session_id).await.is_none() {
        let session_params = session_target_params(&target, &session_id);
        let before = service.native_event_ids(&session_id);
        let resumed = service
            .host
            .session_service
            .resume_session(&session_params)
            .await;
        if resumed.is_ok() {
            service.reconcile_new_native_events(&session_id, before);
        }
        if let Err(error) = resumed {
            if service.v4_runtime().snapshot(&session_id).await.is_none() {
                let message = format!("restartSessionRuntime failed: {}", error.message());
                service.set_session_lifecycle(
                    &session_id,
                    &target.workspace_key,
                    "faulted",
                    Some(json!({"operation": "restart", "code": "session_unavailable", "message": message})),
                    None,
                );
                return Err(plain(message));
            }
        }
    }
    service.set_session_lifecycle(&session_id, &target.workspace_key, "ready", None, None);
    service.record_session_workspace(&session_id, &target.workspace_key);
    service.emit_runtime_restarted(&target.workspace_key);
    void_result()
}

async fn respond_provider_runtime_headers(
    service: Arc<WitCodeAgentService>,
    params: Json,
) -> Result<Value, Error> {
    let request_id = req_non_empty_str(&params, "requestId")?.to_string();
    let response = params
        .get("response")
        .and_then(Json::as_object)
        .ok_or_else(|| crate::wire::invalid_params("response must be an object"))?;
    if response
        .get("headersApplied")
        .and_then(Json::as_bool)
        .is_none()
    {
        return Err(crate::wire::invalid_params(
            "response.headersApplied must be a boolean",
        ));
    }
    let mut state = service.lock_inner();
    let removed = state.pending_session_headers.remove(&request_id).is_some()
        || state
            .pending_workspace_headers
            .remove(&request_id)
            .is_some();
    if !removed {
        return Err(plain(format!(
            "WitCode provider runtime headers request not found: {request_id}"
        )));
    }
    Ok(Value::Undefined)
}

async fn respond_session_runtime_preferences(
    service: Arc<WitCodeAgentService>,
    params: Json,
) -> Result<Value, Error> {
    let request_id = req_non_empty_str(&params, "requestId")?.to_string();
    let resolution = params
        .get("resolution")
        .and_then(Json::as_object)
        .ok_or_else(|| crate::wire::invalid_params("resolution must be an object"))?;
    let status = resolution
        .get("status")
        .and_then(Json::as_str)
        .ok_or_else(|| crate::wire::invalid_params("resolution.status must be a string"))?;
    match status {
        "resolved" => {
            if !resolution
                .get("preferences")
                .map(Json::is_object)
                .unwrap_or(false)
            {
                return Err(crate::wire::invalid_params(
                    "resolution.preferences must be an object",
                ));
            }
        }
        "failed" => {
            if resolution
                .get("message")
                .and_then(Json::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .is_none()
            {
                return Err(crate::wire::invalid_params(
                    "resolution.message must be a non-empty string",
                ));
            }
        }
        _ => {
            return Err(crate::wire::invalid_params(
                "resolution.status must be resolved or failed",
            ))
        }
    }
    let mut state = service.lock_inner();
    let pending = state.pending_preferences.remove(&request_id);
    if pending.is_none() {
        return Err(plain(format!(
            "WitCode session runtime preferences request not found: {request_id}"
        )));
    }
    if status == "resolved" {
        state.app_preferences = resolution.get("preferences").cloned();
    }
    Ok(Value::Undefined)
}

async fn get_workspace_runtime_identity(
    service: Arc<WitCodeAgentService>,
    params: Json,
) -> Result<Value, Error> {
    let target = service.workspace_target(&params)?;
    ensure_workspace_ready(&service, &target, &params).await?;
    match service
        .host
        .session_service
        .get_workspace_runtime_identity(&params)
        .await
    {
        Ok(value) => ok(value),
        Err(error) => {
            // Fall back to the local runtime generation when the session
            // service has not materialized this workspace yet.
            if error.message().contains("identity is unavailable") {
                let generation = service.lock_inner().generation.max(1);
                let pid = std::process::id();
                let identity = format!("{}:{}:{}", target.workspace_key, generation, pid);
                ok(json!({
                    "generation": generation,
                    "identity": identity,
                    "processId": pid,
                    "workspaceKey": target.workspace_key,
                }))
            } else {
                Err(error)
            }
        }
    }
}

async fn read_workspace_presentation(
    service: Arc<WitCodeAgentService>,
    params: Json,
) -> Result<Value, Error> {
    let target = service.workspace_target(&params)?;
    ensure_workspace_ready(&service, &target, &params).await?;
    let result = service
        .host
        .session_service
        .read_workspace_presentation(&params)
        .await?;
    ok(result)
}

const GOAL_DB_BUSY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

fn goal_db_at(path: &Path) -> Result<rusqlite::Connection, Error> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)
                .map_err(|error| plain(format!("goal persistence unavailable: {error}")))?;
        }
    }
    let conn = rusqlite::Connection::open(path)
        .map_err(|error| plain(format!("goal persistence unavailable: {error}")))?;
    conn.busy_timeout(GOAL_DB_BUSY_TIMEOUT)
        .map_err(|error| plain(format!("goal persistence unavailable: {error}")))?;
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS witcode_agent_goals (\
            session_id TEXT PRIMARY KEY,\
            target_id TEXT NOT NULL,\
            objective TEXT NOT NULL,\
            summary_title TEXT,\
            status TEXT NOT NULL,\
            updated_at INTEGER NOT NULL\
        );",
    )
    .map_err(|error| plain(format!("goal persistence unavailable: {error}")))?;
    Ok(conn)
}

/// Loads one persisted goal without creating the table or database.
///
/// Returns `Ok(None)` when the database/table/row does not exist and `Err`
/// when the storage itself cannot be read, so callers never confuse a storage
/// failure with "no goal".
fn load_persisted_goal_at(path: &Path, session_id: &str) -> Result<Option<Json>, Error> {
    use rusqlite::OpenFlags;
    if !path.exists() {
        return Ok(None);
    }
    let conn = rusqlite::Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|error| plain(format!("goal persistence unavailable: {error}")))?;
    let _ = conn.busy_timeout(GOAL_DB_BUSY_TIMEOUT);
    let has_table: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master \
             WHERE type = 'table' AND name = 'witcode_agent_goals'",
            [],
            |row| row.get(0),
        )
        .map_err(|error| plain(format!("loading persisted goal failed: {error}")))?;
    if has_table == 0 {
        return Ok(None);
    }
    match conn.query_row(
        "SELECT target_id, objective, summary_title, status, updated_at \
         FROM witcode_agent_goals WHERE session_id = ?1",
        rusqlite::params![session_id],
        |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, Option<String>>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, i64>(4)?,
            ))
        },
    ) {
        Ok((target_id, objective, summary_title, status, updated_at)) => {
            let mut target = Map::new();
            target.insert("targetId".to_string(), json!(target_id));
            target.insert("objective".to_string(), json!(objective));
            if let Some(summary_title) = summary_title.filter(|value| !value.trim().is_empty()) {
                target.insert("summaryTitle".to_string(), json!(summary_title));
            }
            target.insert("status".to_string(), json!(status));
            target.insert("updatedAt".to_string(), json!(updated_at));
            Ok(Some(Json::Object(target)))
        }
        Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
        Err(error) => Err(plain(format!("loading persisted goal failed: {error}"))),
    }
}

fn save_persisted_goal_at(path: &Path, session_id: &str, goal: &Json) -> Result<(), Error> {
    let conn = goal_db_at(path)?;
    let target_id = goal
        .get("targetId")
        .and_then(Json::as_str)
        .unwrap_or_default();
    let objective = goal
        .get("objective")
        .and_then(Json::as_str)
        .unwrap_or_default();
    let summary_title = goal
        .get("summaryTitle")
        .and_then(Json::as_str)
        .map(str::to_string);
    let status = goal
        .get("status")
        .and_then(Json::as_str)
        .unwrap_or("active");
    let updated_at = goal
        .get("updatedAt")
        .and_then(Json::as_i64)
        .unwrap_or_else(now_ms);
    conn.execute(
        "INSERT INTO witcode_agent_goals \
            (session_id, target_id, objective, summary_title, status, updated_at) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6) \
         ON CONFLICT(session_id) DO UPDATE SET \
            target_id = excluded.target_id,\
            objective = excluded.objective,\
            summary_title = excluded.summary_title,\
            status = excluded.status,\
            updated_at = excluded.updated_at",
        rusqlite::params![
            session_id,
            target_id,
            objective,
            summary_title,
            status,
            updated_at
        ],
    )
    .map_err(|error| plain(format!("persisting goal failed: {error}")))?;
    Ok(())
}

fn delete_persisted_goal_at(path: &Path, session_id: &str) -> Result<(), Error> {
    let conn = goal_db_at(path)?;
    conn.execute(
        "DELETE FROM witcode_agent_goals WHERE session_id = ?1",
        rusqlite::params![session_id],
    )
    .map_err(|error| plain(format!("deleting persisted goal failed: {error}")))?;
    Ok(())
}

fn restore_persisted_goal_at(
    path: &Path,
    session_id: &str,
    previous: Option<&Json>,
) -> Result<(), Error> {
    match previous {
        Some(previous) => save_persisted_goal_at(path, session_id, previous),
        None => delete_persisted_goal_at(path, session_id),
    }
}

/// Best-effort fallback timestamp for a legacy goal that has a projection but
/// no persisted row: the last persisted runtime-meta update, then the session
/// row's last update time. Never returns a synthetic `0`.
fn legacy_goal_updated_at_at(path: &Path, session_id: &str) -> Option<i64> {
    use rusqlite::OpenFlags;
    if !path.exists() {
        return None;
    }
    let conn = rusqlite::Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .ok()?;
    let _ = conn.busy_timeout(GOAL_DB_BUSY_TIMEOUT);
    let runtime_updated = conn
        .query_row(
            "SELECT updated_at FROM witcode_session_runtime WHERE session_id = ?1",
            [session_id],
            |row| row.get::<_, Option<i64>>(0),
        )
        .ok()
        .flatten()
        .filter(|value| *value > 0);
    runtime_updated.or_else(|| {
        conn.query_row(
            "SELECT time_updated FROM session WHERE id = ?1",
            [session_id],
            |row| row.get::<_, Option<i64>>(0),
        )
        .ok()
        .flatten()
        .filter(|value| *value > 0)
    })
}

pub(crate) async fn load_persisted_goal(
    service: &WitCodeAgentService,
    session_id: &str,
) -> Result<Option<Json>, Error> {
    let path = service.paths.session_db_path();
    let session_id = session_id.to_string();
    tokio::task::spawn_blocking(move || load_persisted_goal_at(&path, &session_id))
        .await
        .map_err(|error| plain(format!("loading persisted goal failed: {error}")))?
}

async fn save_persisted_goal(
    service: &WitCodeAgentService,
    session_id: &str,
    goal: &Json,
) -> Result<(), Error> {
    let path = service.paths.session_db_path();
    let session_id = session_id.to_string();
    let goal = goal.clone();
    tokio::task::spawn_blocking(move || save_persisted_goal_at(&path, &session_id, &goal))
        .await
        .map_err(|error| plain(format!("persisting goal failed: {error}")))?
}

async fn delete_persisted_goal(
    service: &WitCodeAgentService,
    session_id: &str,
) -> Result<(), Error> {
    let path = service.paths.session_db_path();
    let session_id = session_id.to_string();
    tokio::task::spawn_blocking(move || delete_persisted_goal_at(&path, &session_id))
        .await
        .map_err(|error| plain(format!("deleting persisted goal failed: {error}")))?
}

async fn legacy_goal_updated_at(service: &WitCodeAgentService, session_id: &str) -> Option<i64> {
    let path = service.paths.session_db_path();
    let session_id = session_id.to_string();
    tokio::task::spawn_blocking(move || legacy_goal_updated_at_at(&path, &session_id))
        .await
        .ok()
        .flatten()
}

/// Best-effort compensation used when the projection update fails after the
/// goal row was already persisted; the caller still returns the original
/// projection error.
async fn restore_persisted_goal(
    service: &WitCodeAgentService,
    session_id: &str,
    previous: Option<&Json>,
) {
    let path = service.paths.session_db_path();
    let session_id_owned = session_id.to_string();
    let previous = previous.cloned();
    let result = tokio::task::spawn_blocking(move || {
        restore_persisted_goal_at(&path, &session_id_owned, previous.as_ref())
    })
    .await
    .map_err(|error| plain(format!("restoring persisted goal failed: {error}")))
    .and_then(|result| result);
    if let Err(error) = result {
        tracing::warn!(
            session_id,
            error = %error.message(),
            "restoring persisted goal after failed projection update failed"
        );
    }
}

async fn ingest_goal_target(
    service: &WitCodeAgentService,
    session_id: &str,
    target: Option<&Json>,
) -> Result<(), Error> {
    if service.v4_runtime().snapshot(session_id).await.is_none() {
        return Ok(());
    }
    let event = witcode_v4::projection::SessionEvent {
        id: format!("goal-{}", uuid::Uuid::new_v4().simple()),
        session_id: session_id.to_string(),
        turn_id: None,
        event_type: "target_changed".to_string(),
        timestamp: now_ms(),
        trace_id: String::new(),
        // The runtime allocates the next sequence atomically under its session
        // lock so external injections cannot rewind or collide with turn events.
        sequence_number: 0,
        payload: json!({
            "target": target.cloned().unwrap_or(Json::Null),
        }),
    };
    service
        .v4_runtime()
        .ingest_event_auto(event)
        .await
        .map(|_| ())
        .map_err(|error| plain(format!("goal projection update failed: {error}")))
}

pub(crate) async fn restore_goal_target(
    service: &WitCodeAgentService,
    session_id: &str,
) -> Result<(), Error> {
    let Some(snapshot) = service.v4_runtime().snapshot(session_id).await else {
        return Ok(());
    };
    if snapshot.goal.is_some() {
        return Ok(());
    }
    let Some(goal) = load_persisted_goal(service, session_id).await? else {
        return Ok(());
    };
    ingest_goal_target(service, session_id, Some(&goal)).await
}

async fn goal_session(service: Arc<WitCodeAgentService>, params: Json) -> Result<Value, Error> {
    let target = service.workspace_target(&params)?;
    let session_id = require_session_id(&params)?;
    let action = opt_str(&params, "action")
        .unwrap_or_else(|| "show".to_string())
        .to_ascii_lowercase();
    if !matches!(
        action.as_str(),
        "show" | "set" | "replace" | "pause" | "resume" | "clear"
    ) {
        return Err(crate::wire::invalid_params(format!(
            "action must be one of show, set, replace, pause, resume, clear (got {action})"
        )));
    }
    let goal_text = params
        .get("objective")
        .and_then(Json::as_str)
        .or_else(|| params.get("goal").and_then(Json::as_str))
        .or_else(|| params.get("text").and_then(Json::as_str))
        .or_else(|| params.get("content").and_then(Json::as_str))
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string);
    if matches!(action.as_str(), "set" | "replace") && goal_text.is_none() {
        return Err(crate::wire::invalid_params(
            "objective must be a non-empty string for set/replace",
        ));
    }
    let expected_revision = match params.get("expectedRevision") {
        None | Some(Json::Null) => None,
        Some(value) => {
            let expected = value.as_i64().ok_or_else(|| {
                crate::wire::invalid_params("expectedRevision must be a non-negative integer")
            })?;
            if expected < 0 {
                return Err(crate::wire::invalid_params(
                    "expectedRevision must be a non-negative integer",
                ));
            }
            Some(expected)
        }
    };
    ensure_v4_session(&service, &target, &session_id).await?;
    // Serialize goal mutations across check 鈫?persist 鈫?projection so
    // `expectedRevision` behaves as an atomic compare-and-swap and concurrent
    // writers cannot interleave persistence with projection updates.
    let goal_guard = service.goal_mutation_lock.lock().await;
    let snapshot = service
        .v4_runtime()
        .snapshot(&session_id)
        .await
        .ok_or_else(|| plain(format!("Session not found: {session_id}")))?;
    if let Some(expected) = expected_revision {
        if expected != snapshot.revision {
            return Err(plain(format!(
                "expectedRevision mismatch: expected {expected}, current {}",
                snapshot.revision
            )));
        }
    }
    let persisted_goal = load_persisted_goal(&service, &session_id).await?;
    let persisted_updated_at = persisted_goal
        .as_ref()
        .and_then(|goal| goal.get("updatedAt"))
        .and_then(Json::as_i64)
        .filter(|value| *value > 0);
    let cached_updated_at = {
        let state = service.lock_inner();
        state
            .goals
            .get(&session_id)
            .and_then(|goal| goal.get("updatedAt"))
            .and_then(Json::as_i64)
            .filter(|value| *value > 0)
    };
    // Legacy/unpersisted goals must keep their original projection timestamp;
    // never fall back to `0` (which pause/resume would then write back).
    let goal_updated_at = match persisted_updated_at {
        Some(value) => value,
        None => match cached_updated_at {
            Some(value) => value,
            None => legacy_goal_updated_at(&service, &session_id)
                .await
                .unwrap_or_else(now_ms),
        },
    };
    let current_goal = snapshot.goal.as_ref().map(|goal| {
        let status = match goal.status {
            witcode_v4::snapshot::GoalStatus::Active => "active",
            witcode_v4::snapshot::GoalStatus::Paused => "paused",
            witcode_v4::snapshot::GoalStatus::Verifying => "verifying",
            witcode_v4::snapshot::GoalStatus::Verified => "verified",
            witcode_v4::snapshot::GoalStatus::NotSatisfied => "notSatisfied",
            witcode_v4::snapshot::GoalStatus::Failed => "failed",
        };
        let mut map = Map::new();
        map.insert("targetId".to_string(), json!(goal.target_id.as_str()));
        map.insert("objective".to_string(), json!(goal.objective.as_str()));
        if let Some(summary_title) = &goal.summary_title {
            map.insert("summaryTitle".to_string(), json!(summary_title));
        }
        map.insert("status".to_string(), json!(status));
        // `updatedAt` comes from the persisted row (or the preserved legacy
        // projection timestamp); read-only actions must not invent a fresh
        // timestamp on every call.
        map.insert("updatedAt".to_string(), json!(goal_updated_at));
        Json::Object(map)
    });
    let response = match action.as_str() {
        "show" => match current_goal.as_ref() {
            Some(goal) => {
                let objective = goal.get("objective").and_then(Json::as_str).unwrap_or("");
                let status = goal
                    .get("status")
                    .and_then(Json::as_str)
                    .unwrap_or("active");
                format!("Current goal ({status}): {objective}")
            }
            None => "No goal is set for this session.".to_string(),
        },
        "set" | "replace" => {
            let text = goal_text.ok_or_else(|| {
                crate::wire::invalid_params("objective must be a non-empty string for set/replace")
            })?;
            let target_id = if action == "replace" {
                current_goal
                    .as_ref()
                    .and_then(|goal| goal.get("targetId").and_then(Json::as_str))
                    .filter(|value| !value.trim().is_empty())
                    .map(str::to_string)
                    .unwrap_or_else(|| format!("goal_{}", uuid::Uuid::new_v4().simple()))
            } else {
                format!("goal_{}", uuid::Uuid::new_v4().simple())
            };
            let updated_at = now_ms();
            let target = json!({
                "targetId": target_id.as_str(),
                "objective": text.as_str(),
                "status": "active",
            });
            let stored = json!({
                "targetId": target_id.as_str(),
                "objective": text.as_str(),
                "status": "active",
                "updatedAt": updated_at,
            });
            save_persisted_goal(&service, &session_id, &stored).await?;
            if let Err(error) = ingest_goal_target(&service, &session_id, Some(&target)).await {
                restore_persisted_goal(&service, &session_id, persisted_goal.as_ref()).await;
                return Err(error);
            }
            {
                let mut state = service.lock_inner();
                state.goals.insert(
                    session_id.clone(),
                    json!({"text": text, "status": "active", "updatedAt": updated_at}),
                );
            }
            format!("Goal set: {text}")
        }
        "pause" | "resume" => {
            let Some(mut goal) = current_goal else {
                return Err(plain(format!("No goal is set for session {session_id}")));
            };
            let status = if action == "pause" {
                "paused"
            } else {
                "active"
            };
            // Keep the persisted/original timestamp: pause/resume must not
            // reset it or write back `0`.
            let updated_at = goal_updated_at;
            if let Some(object) = goal.as_object_mut() {
                object.insert("status".to_string(), json!(status));
                object.insert("updatedAt".to_string(), json!(updated_at));
            }
            save_persisted_goal(&service, &session_id, &goal).await?;
            if let Err(error) = ingest_goal_target(&service, &session_id, Some(&goal)).await {
                restore_persisted_goal(&service, &session_id, persisted_goal.as_ref()).await;
                return Err(error);
            }
            {
                let mut state = service.lock_inner();
                let text = goal
                    .get("objective")
                    .and_then(Json::as_str)
                    .unwrap_or_default()
                    .to_string();
                state.goals.insert(
                    session_id.clone(),
                    json!({"text": text, "status": status, "updatedAt": updated_at}),
                );
            }
            format!("Goal {status}")
        }
        "clear" => {
            delete_persisted_goal(&service, &session_id).await?;
            if current_goal.is_some() {
                if let Err(error) = ingest_goal_target(&service, &session_id, None).await {
                    restore_persisted_goal(&service, &session_id, persisted_goal.as_ref()).await;
                    return Err(error);
                }
            }
            {
                let mut state = service.lock_inner();
                state.goals.remove(&session_id);
            }
            "Goal cleared.".to_string()
        }
        other => {
            return Err(crate::wire::invalid_params(format!(
                "action must be one of show, set, replace, pause, resume, clear (got {other})"
            )))
        }
    };
    drop(goal_guard);
    let session_params = session_target_params(&target, &session_id);
    let snapshot = service
        .host
        .session_service
        .read_session(&session_params)
        .await?;
    let mut map = Map::new();
    map.insert("response".to_string(), Json::String(response));
    map.insert("snapshot".to_string(), snapshot);
    map.insert("startedTurn".to_string(), Json::Bool(false));
    ok(Json::Object(map))
}

#[allow(dead_code)]
pub(crate) fn maybe_opt_bool(params: &Json, key: &str) -> Option<bool> {
    opt_bool(params, key)
}

#[allow(dead_code)]
pub(crate) fn maybe_opt_i64(params: &Json, key: &str) -> Option<i64> {
    opt_i64(params, key)
}

#[allow(dead_code)]
pub(crate) fn maybe_optional_arg<'a>(args: &[&'a Value], index: usize) -> Option<&'a Value> {
    optional_arg(args, index)
}

#[allow(dead_code)]
fn _unused(_: Option<AgentModelRef>) {}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_goal_dir(tag: &str) -> std::path::PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!(
            "witcode-session-methods-{tag}-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    fn goal_json(target_id: &str, objective: &str, updated_at: i64) -> Json {
        json!({
            "targetId": target_id,
            "objective": objective,
            "status": "active",
            "updatedAt": updated_at,
        })
    }

    #[test]
    fn persisted_goal_helpers_distinguish_missing_from_errors_and_rollback() {
        let dir = temp_goal_dir("goal-helpers");
        let db = dir.join("session.db");

        // Missing database/row -> Ok(None), never an error.
        assert!(load_persisted_goal_at(&db, "s1")
            .expect("missing db")
            .is_none());

        let g1 = goal_json("goal_1", "first", 1_700_000_000_000);
        save_persisted_goal_at(&db, "s1", &g1).expect("save g1");
        assert!(load_persisted_goal_at(&db, "other")
            .expect("missing row")
            .is_none());
        assert_eq!(
            load_persisted_goal_at(&db, "s1")
                .expect("load g1")
                .as_ref()
                .and_then(|goal| goal.get("updatedAt"))
                .and_then(Json::as_i64),
            Some(1_700_000_000_000)
        );

        // Rollback success: save g2, then restore the previous g1.
        let g2 = goal_json("goal_1", "second", 1_700_000_000_111);
        save_persisted_goal_at(&db, "s1", &g2).expect("save g2");
        restore_persisted_goal_at(&db, "s1", Some(&g1)).expect("restore g1");
        let restored = load_persisted_goal_at(&db, "s1")
            .expect("load restored")
            .expect("goal");
        assert_eq!(restored["objective"], json!("first"));
        assert_eq!(restored["updatedAt"], json!(1_700_000_000_000i64));

        // Rollback failure (update path): trigger aborts UPDATE; error is
        // returned and the row remains unchanged.
        {
            let conn = rusqlite::Connection::open(&db).expect("open test db");
            conn.execute_batch(
                "CREATE TRIGGER fail_goal_update BEFORE UPDATE ON witcode_agent_goals \
                 BEGIN SELECT RAISE(ABORT, 'simulated goal update failure'); END;",
            )
            .expect("create update trigger");
        }
        let restore_error =
            restore_persisted_goal_at(&db, "s1", Some(&g2)).expect_err("rollback must fail");
        assert!(
            restore_error.message().contains("persisting goal failed"),
            "unexpected: {}",
            restore_error.message()
        );
        let still = load_persisted_goal_at(&db, "s1")
            .expect("load still")
            .expect("goal");
        assert_eq!(still["objective"], json!("first"));
        assert_eq!(still["updatedAt"], json!(1_700_000_000_000i64));

        // Rollback failure (delete path): trigger aborts DELETE.
        {
            let conn = rusqlite::Connection::open(&db).expect("open test db");
            conn.execute_batch(
                "DROP TRIGGER fail_goal_update; \
                 CREATE TRIGGER fail_goal_delete BEFORE DELETE ON witcode_agent_goals \
                 BEGIN SELECT RAISE(ABORT, 'simulated goal delete failure'); END;",
            )
            .expect("create delete trigger");
        }
        let delete_error =
            restore_persisted_goal_at(&db, "s1", None).expect_err("delete rollback must fail");
        assert!(
            delete_error
                .message()
                .contains("deleting persisted goal failed"),
            "unexpected: {}",
            delete_error.message()
        );
        assert!(load_persisted_goal_at(&db, "s1")
            .expect("load after delete failure")
            .is_some());

        // A corrupt database must surface as an error, not "no row".
        let corrupt = dir.join("corrupt.db");
        std::fs::write(&corrupt, b"this is not a sqlite database file at all")
            .expect("write corrupt db");
        let load_error = load_persisted_goal_at(&corrupt, "s1").expect_err("corrupt db must error");
        assert!(
            load_error
                .message()
                .contains("loading persisted goal failed"),
            "unexpected: {}",
            load_error.message()
        );

        // A valid but empty database without the goals table is "no record".
        let empty = dir.join("empty.db");
        {
            let _conn = rusqlite::Connection::open(&empty).expect("create empty db");
        }
        assert!(load_persisted_goal_at(&empty, "s1")
            .expect("empty db")
            .is_none());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn legacy_goal_updated_at_uses_runtime_meta_then_session_row() {
        let dir = temp_goal_dir("goal-legacy");
        let db = dir.join("session.db");
        assert_eq!(legacy_goal_updated_at_at(&db, "s1"), None);
        {
            let conn = rusqlite::Connection::open(&db).expect("open");
            conn.execute_batch(
                "CREATE TABLE session (id TEXT PRIMARY KEY, time_updated INTEGER); \
                 CREATE TABLE witcode_session_runtime (session_id TEXT PRIMARY KEY, updated_at INTEGER); \
                 INSERT INTO session (id, time_updated) VALUES ('s1', 111);",
            )
            .expect("init");
        }
        assert_eq!(legacy_goal_updated_at_at(&db, "s1"), Some(111));
        {
            let conn = rusqlite::Connection::open(&db).expect("open");
            conn.execute(
                "INSERT INTO witcode_session_runtime (session_id, updated_at) VALUES ('s1', 222)",
                [],
            )
            .expect("insert runtime");
        }
        assert_eq!(legacy_goal_updated_at_at(&db, "s1"), Some(222));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
