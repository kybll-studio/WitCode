//! Bot / session mailbox methods.

use serde_json::{Map, Value as Json};
use witcode_rpc::{Error, Value};
use witcode_v4::model::BotGroupInputSource;

use crate::methods::{
    command_ack_json, json_out, params_object, resolve_bot_target, void_out, Outcome,
};
use crate::service::{lock_unpoisoned, PendingInput, TopicAdmission, WitCodeTaskService};
use crate::session_aux::SessionAuxStore;
use crate::wire::{
    invalid_params, optional_string_value, optional_trimmed_string, required_trimmed_string,
};

/// Mirrors the V4 sendText `botGroupSource` bounds so any source accepted here
/// is also accepted by the agent service / host authorization mapping.
const MAX_BOT_GROUP_SOURCE_OPAQUE_BYTES: usize = 256 * 1024;
const MAX_BOT_GROUP_SOURCE_BYTES: usize = 512 * 1024;

fn validate_bot_group_source_strict(source: &BotGroupInputSource) -> Result<(), String> {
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

/// Strictly parses `submitBotGroupInput.source` as a `BotGroupInputSource`
/// (provider enum `feishu|lark`, required fields, topic consistency, non-blank
/// authorization fields and size limits); invalid sources fail with
/// `invalidParams` before any uploader/turn side effect instead of reaching the
/// host as a malformed `Some(source)` that would silently Stop scanning.
fn parse_bot_group_source(value: &Json) -> Result<Json, Error> {
    if !value.is_object() {
        return Err(invalid_params("source must be an object"));
    }
    let encoded = serde_json::to_vec(value)
        .map_err(|error| invalid_params(format!("source is invalid: {error}")))?;
    if encoded.len() > MAX_BOT_GROUP_SOURCE_BYTES {
        return Err(invalid_params(format!(
            "source is too large ({} bytes); maximum is {MAX_BOT_GROUP_SOURCE_BYTES} bytes",
            encoded.len()
        )));
    }
    let source = serde_json::from_value::<BotGroupInputSource>(value.clone())
        .map_err(|error| invalid_params(format!("source is invalid: {error}")))?;
    source
        .validate()
        .map_err(|error| invalid_params(format!("source is invalid: {error}")))?;
    validate_bot_group_source_strict(&source)
        .map_err(|error| invalid_params(format!("source is invalid: {error}")))?;
    for (field, opaque) in [
        ("topicContext", source.topic_context.as_ref()),
        ("contentParts", source.content_parts.as_ref()),
    ] {
        if let Some(opaque) = opaque {
            let bytes = serde_json::to_vec(opaque)
                .map_err(|error| invalid_params(format!("source.{field} is invalid: {error}")))?
                .len();
            if bytes > MAX_BOT_GROUP_SOURCE_OPAQUE_BYTES {
                return Err(invalid_params(format!(
                    "source.{field} is too large ({bytes} bytes); maximum is {MAX_BOT_GROUP_SOURCE_OPAQUE_BYTES} bytes"
                )));
            }
        }
    }
    serde_json::to_value(&source)
        .map_err(|error| invalid_params(format!("source could not be normalized: {error}")))
}

fn topic_admission_key(
    service_workspace_target: &crate::service::TaskTarget,
    remote: Option<&str>,
) -> String {
    format!(
        "{}|{}",
        service_workspace_target.task_key(),
        remote.unwrap_or("")
    )
}

// ---------------------------------------------------------------------------
// Session mailbox delivery
// ---------------------------------------------------------------------------

fn delivery_result_json(
    message_id: &str,
    request_id: &str,
    session_id: &str,
    status: &str,
    error: Option<&str>,
) -> Json {
    let mut result = Map::new();
    result.insert(
        "messageId".to_string(),
        Json::String(message_id.to_string()),
    );
    result.insert(
        "requestId".to_string(),
        Json::String(request_id.to_string()),
    );
    result.insert(
        "sessionId".to_string(),
        Json::String(session_id.to_string()),
    );
    result.insert("status".to_string(), Json::String(status.to_string()));
    if let Some(error) = error.filter(|value| !value.is_empty()) {
        result.insert("error".to_string(), Json::String(error.to_string()));
    }
    Json::Object(result)
}

pub(crate) async fn deliver_session_message(
    service: &WitCodeTaskService,
    args: &[&Value],
) -> Result<Outcome, Error> {
    let params = params_object(args, "deliverSessionMessage")?;
    let request_id = required_trimmed_string(&params, "requestId")?;
    let to_session_id = required_trimmed_string(&params, "toSessionId")?;
    let message_id = optional_trimmed_string(&params, "messageId")?
        .unwrap_or_else(|| format!("msg-{}", uuid::Uuid::new_v4().simple()));
    let from_session_id = optional_trimmed_string(&params, "fromSessionId")?;
    let content = optional_string_value(&params, "content")?.unwrap_or_default();
    let Some(transport) = service.inner.bot_message_transport.clone() else {
        return Err(Error::new("Session message transport is not configured"));
    };
    if let Some(existing) = {
        let aux = lock_unpoisoned(&service.inner.aux);
        aux.get_bot_delivery(&request_id)?
    } {
        if existing.status == "success" {
            let cached_message_id = existing
                .message_id
                .clone()
                .unwrap_or_else(|| message_id.clone());
            let cached_session_id = existing
                .to_session_id
                .clone()
                .unwrap_or_else(|| to_session_id.clone());
            return json_out(delivery_result_json(
                &cached_message_id,
                &request_id,
                &cached_session_id,
                "success",
                None,
            ));
        }
    }
    let request_json = Json::Object(params.clone());
    let (status, resolved_message_id, resolved_session_id, error) =
        match transport.deliver(&request_json).await {
            Ok(value) => {
                let status = value
                    .get("status")
                    .and_then(Json::as_str)
                    .filter(|status| *status == "success" || *status == "failed")
                    .unwrap_or("success")
                    .to_string();
                let resolved_message_id = value
                    .get("messageId")
                    .and_then(Json::as_str)
                    .filter(|text| !text.trim().is_empty())
                    .map(str::to_string)
                    .unwrap_or_else(|| message_id.clone());
                let resolved_session_id = value
                    .get("sessionId")
                    .and_then(Json::as_str)
                    .filter(|text| !text.trim().is_empty())
                    .map(str::to_string)
                    .unwrap_or_else(|| to_session_id.clone());
                let error = value
                    .get("error")
                    .and_then(Json::as_str)
                    .map(str::to_string);
                (status, resolved_message_id, resolved_session_id, error)
            }
            Err(error) => (
                "failed".to_string(),
                message_id.clone(),
                to_session_id.clone(),
                Some(error),
            ),
        };
    {
        let aux = lock_unpoisoned(&service.inner.aux);
        aux.record_bot_delivery(
            &request_id,
            Some(&resolved_message_id),
            from_session_id.as_deref(),
            Some(&resolved_session_id),
            if content.is_empty() {
                None
            } else {
                Some(content.as_str())
            },
            &status,
            error.as_deref(),
        )?;
    }
    json_out(delivery_result_json(
        &resolved_message_id,
        &request_id,
        &resolved_session_id,
        &status,
        error.as_deref(),
    ))
}

pub(crate) async fn send_session_message_delivery_result(
    service: &WitCodeTaskService,
    args: &[&Value],
) -> Result<Outcome, Error> {
    let params = params_object(args, "sendSessionMessageDeliveryResult")?;
    let request_id = required_trimmed_string(&params, "requestId")?;
    let status = required_trimmed_string(&params, "status")?;
    if status != "success" && status != "failed" {
        return Err(invalid_params("status must be \"success\" or \"failed\""));
    }
    let message_id = optional_trimmed_string(&params, "messageId")?;
    let session_id = optional_trimmed_string(&params, "sessionId")?;
    let error = optional_trimmed_string(&params, "error")?;
    {
        let aux = lock_unpoisoned(&service.inner.aux);
        aux.record_bot_delivery(
            &request_id,
            message_id.as_deref(),
            None,
            session_id.as_deref(),
            None,
            &status,
            error.as_deref(),
        )?;
    }
    void_out()
}

// ---------------------------------------------------------------------------
// Bot topic / group input
// ---------------------------------------------------------------------------

pub(crate) async fn read_bot_topic_summaries(
    service: &WitCodeTaskService,
    args: &[&Value],
) -> Result<Outcome, Error> {
    let params = params_object(args, "readBotTopicSummaries")?;
    let target = resolve_bot_target(service, &params, "Topic task workspace mismatch")?;
    let summaries = {
        let aux: std::sync::MutexGuard<'_, SessionAuxStore> = lock_unpoisoned(&service.inner.aux);
        read_bot_topic_summaries_from_aux(&aux, &target.task_id)?
    };
    json_out(Json::Array(summaries))
}

fn read_bot_topic_summaries_from_aux(
    aux: &SessionAuxStore,
    session_id: &str,
) -> Result<Vec<Json>, Error> {
    aux.read_bot_topic_summaries(session_id, 20)
}

pub(crate) async fn invalidate_bot_topic_inputs(
    service: &WitCodeTaskService,
    args: &[&Value],
) -> Result<Outcome, Error> {
    let params = params_object(args, "invalidateBotTopicInputs")?;
    let target = resolve_bot_target(service, &params, "Group task workspace mismatch")?;
    let remote = optional_trimmed_string(&params, "remoteSessionId")?
        .or_else(|| target.remote_session_id.clone());
    let key = topic_admission_key(&target, remote.as_deref());
    {
        let mut state = lock_unpoisoned(&service.inner.state);
        let entry = state.topic_admissions.entry(key).or_insert(TopicAdmission {
            version: 0,
            in_flight: 0,
        });
        entry.version = entry.version.saturating_add(1);
        entry.in_flight = 0;
    }
    void_out()
}

pub(crate) async fn read_bot_topic_execution(
    service: &WitCodeTaskService,
    args: &[&Value],
) -> Result<Outcome, Error> {
    let params = params_object(args, "readBotTopicExecution")?;
    let target = resolve_bot_target(service, &params, "Group task workspace mismatch")?;
    let task_key = target.task_key();
    let state = lock_unpoisoned(&service.inner.state);
    let Some(active) = state.active_turns.get(&task_key) else {
        return Ok(Outcome::Undefined);
    };
    let mut result = Map::new();
    result.insert(
        "executionId".to_string(),
        Json::String(active.input_id.clone()),
    );
    if let Some(source_command_id) = &active.source_command_id {
        result.insert(
            "sourceCommandId".to_string(),
            Json::String(source_command_id.clone()),
        );
    }
    drop(state);
    json_out(Json::Object(result))
}

pub(crate) async fn stop_bot_topic_execution(
    service: &WitCodeTaskService,
    args: &[&Value],
) -> Result<Outcome, Error> {
    let params = params_object(args, "stopBotTopicExecution")?;
    let target = resolve_bot_target(service, &params, "Group task workspace mismatch")?;
    let execution_id = required_trimmed_string(&params, "executionId")?;
    service
        .inner
        .stop_active_turn(&target, Some(&execution_id))
        .await?;
    void_out()
}

pub(crate) async fn get_bot_group_task_block_reason(
    service: &WitCodeTaskService,
    args: &[&Value],
) -> Result<Outcome, Error> {
    let params = params_object(args, "getBotGroupTaskBlockReason")?;
    let target = resolve_bot_target(service, &params, "Group task workspace mismatch")?;
    let task_key = target.task_key();
    let state = lock_unpoisoned(&service.inner.state);
    let reason = if state
        .pending_permissions
        .get(&task_key)
        .map(|list| !list.is_empty())
        .unwrap_or(false)
    {
        Some("interaction")
    } else if state.active_turns.contains_key(&task_key) {
        Some("running")
    } else if state
        .pending_inputs
        .get(&task_key)
        .map(|queue| !queue.is_empty())
        .unwrap_or(false)
        || state
            .runtime_commands
            .get(&task_key)
            .map(|commands| {
                commands
                    .iter()
                    .any(|command| command.get("status").and_then(Json::as_str) == Some("accepted"))
            })
            .unwrap_or(false)
    {
        Some("queued")
    } else {
        None
    };
    drop(state);
    match reason {
        Some(reason) => json_out(Json::String(reason.to_string())),
        None => json_out(Json::Null),
    }
}

pub(crate) async fn cancel_bot_group_input(
    service: &WitCodeTaskService,
    args: &[&Value],
) -> Result<Outcome, Error> {
    let params = params_object(args, "cancelBotGroupInput")?;
    let target = resolve_bot_target(service, &params, "Group task workspace mismatch")?;
    let command_id = required_trimmed_string(&params, "commandId")?;
    let source_command_id = required_trimmed_string(&params, "sourceCommandId")?;
    let actor_id = required_trimmed_string(&params, "actorId")?;
    let owner_id = required_trimmed_string(&params, "ownerId")?;
    let bot_id = required_trimmed_string(&params, "botId")?;
    let chat_id = required_trimmed_string(&params, "chatId")?;
    let task_key = target.task_key();
    let mut state = lock_unpoisoned(&service.inner.state);
    let Some(queue) = state.pending_inputs.get_mut(&task_key) else {
        return Err(Error::new("Input is no longer queued"));
    };
    let Some(position) = queue
        .iter()
        .position(|entry| entry.source_command_id.as_deref() == Some(source_command_id.as_str()))
    else {
        return Err(Error::new("Input is no longer queued"));
    };
    let entry = &queue[position];
    let source = entry.bot_group_source.as_ref();
    let authorized = source
        .map(|source| {
            let source_bot = source.get("botId").and_then(Json::as_str);
            let source_chat = source.get("chatId").and_then(Json::as_str);
            let source_sender = source.get("senderId").and_then(Json::as_str);
            source_bot == Some(bot_id.as_str())
                && source_chat == Some(chat_id.as_str())
                && (actor_id == owner_id || source_sender == Some(actor_id.as_str()))
        })
        .unwrap_or(false);
    if !authorized {
        return Err(Error::new("Queue cancellation is not authorized"));
    }
    queue.remove(position);
    if queue.is_empty() {
        state.pending_inputs.remove(&task_key);
    }
    drop(state);
    service.inner.emit_task_snapshot_updated(
        &target,
        &command_id,
        Some("task_status_changed"),
        None,
    );
    json_out(command_ack_json(&command_id, "accepted", 0))
}

pub(crate) async fn submit_bot_group_input(
    service: &WitCodeTaskService,
    args: &[&Value],
) -> Result<Outcome, Error> {
    let params = params_object(args, "submitBotGroupInput")?;
    let target = resolve_bot_target(service, &params, "Group task workspace mismatch")?;
    let command_id = required_trimmed_string(&params, "commandId")?;
    let content = optional_string_value(&params, "content")?.unwrap_or_default();
    let attachments = match params.get("attachments") {
        None | Some(Json::Null) => Vec::new(),
        Some(Json::Array(items)) => items.clone(),
        Some(_) => return Err(invalid_params("attachments must be an array")),
    };
    if content.trim().is_empty() && attachments.is_empty() {
        return Err(invalid_params("content or attachments is required"));
    }
    let source_value = params
        .get("source")
        .ok_or_else(|| invalid_params("source must be an object"))?;
    let source_json = parse_bot_group_source(source_value)?;
    let thread_id = source_json
        .get("threadId")
        .and_then(Json::as_str)
        .map(str::to_string);
    let remote = optional_trimmed_string(&params, "remoteSessionId")?
        .or_else(|| target.remote_session_id.clone());
    let admission_key = topic_admission_key(&target, remote.as_deref());
    let captured_version = {
        let state = lock_unpoisoned(&service.inner.state);
        state
            .topic_admissions
            .get(&admission_key)
            .map(|entry| entry.version)
            .unwrap_or(0)
    };
    let uploaded = if attachments.is_empty() {
        Vec::new()
    } else {
        let Some(uploader) = service.inner.bot_attachment_uploader.clone() else {
            return Err(Error::new("Bot attachment uploader is not configured"));
        };
        let mut uploaded = Vec::with_capacity(attachments.len());
        for attachment in &attachments {
            match uploader.upload(attachment, &source_json).await {
                Ok(value) if !value.is_null() => uploaded.push(value),
                Ok(_) => uploaded.push(attachment.clone()),
                Err(error) => {
                    return Err(Error::new(format!("Bot attachment upload failed: {error}")))
                }
            }
        }
        uploaded
    };
    if thread_id.is_some() {
        let current_version = lock_unpoisoned(&service.inner.state)
            .topic_admissions
            .get(&admission_key)
            .map(|entry| entry.version)
            .unwrap_or(0);
        if current_version != captured_version {
            return Err(Error::new("Topic input was cancelled during preparation"));
        }
    }
    let task_key = target.task_key();
    let duplicated = {
        let state = lock_unpoisoned(&service.inner.state);
        if let Some(active) = state.active_turns.get(&task_key) {
            active.input_id == command_id
        } else {
            state
                .pending_inputs
                .get(&task_key)
                .map(|queue| {
                    queue.iter().any(|entry| {
                        entry.input_id == command_id
                            || entry.source_command_id.as_deref() == Some(command_id.as_str())
                    })
                })
                .unwrap_or(false)
        }
    };
    if duplicated {
        return json_out(command_ack_json(&command_id, "duplicate", 0));
    }
    let pending = PendingInput {
        content,
        trace_id: command_id.clone(),
        input_id: command_id.clone(),
        attachments: uploaded,
        runtime_command_id: Some(command_id.clone()),
        model_selection: None,
        mode: None,
        source_command_id: Some(command_id.clone()),
        bot_group_source: Some(source_json),
    };
    let inner = service.inner.clone();
    if inner.spawn_turn_if_idle(target.clone(), pending.clone()) {
        json_out(command_ack_json(&command_id, "accepted", 0))
    } else {
        inner.queue_pending_input(&target, pending);
        inner.emit_task_snapshot_updated(&target, &command_id, Some("task_status_changed"), None);
        json_out(command_ack_json(&command_id, "accepted", 0))
    }
}
