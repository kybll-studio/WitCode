//! Task execution control: sendPrompt, stop, permissions and command queue.

use serde_json::{json, Map, Value as Json};
use witcode_host::build_elicitation_answers;
use witcode_rpc::{Error, Value};
use witcode_tools::{PermissionBrokerResult, PermissionDecision, PermissionUpdate};

use crate::methods::{
    command_ack_json, json_out, params_object, resolve_target_from_params, runtime_command_json,
    void_out, Outcome,
};
use crate::service::{lock_unpoisoned, PendingInput, WitCodeTaskService};
use crate::wire::{
    invalid_params, now_ms, optional_string_value, optional_trimmed_string,
    required_trimmed_string, to_witcode_session_mode,
};

fn optional_attachments(params: &Map<String, Json>) -> Result<Vec<Json>, Error> {
    match params.get("attachments") {
        None | Some(Json::Null) => Ok(Vec::new()),
        Some(Json::Array(items)) => Ok(items.clone()),
        Some(_) => Err(invalid_params("attachments must be an array")),
    }
}

pub(crate) async fn send_prompt(
    service: &WitCodeTaskService,
    args: &[&Value],
) -> Result<Outcome, Error> {
    let params = params_object(args, "sendPrompt")?;
    let target = resolve_target_from_params(service, &params, false)?;
    let trace_id = required_trimmed_string(&params, "traceId")?;
    let content = optional_string_value(&params, "content")?.unwrap_or_default();
    let attachments = optional_attachments(&params)?;
    if content.trim().is_empty() && attachments.is_empty() {
        return Err(invalid_params("content or attachments is required"));
    }
    let mode = optional_trimmed_string(&params, "mode")?
        .map(|value| to_witcode_session_mode(&value).to_string());
    let model_selection = WitCodeTaskService::parse_model_selection_from_params(&params)?;
    // Ensure the task exists either as an active session, auxiliary row, legacy
    // snapshot or indexed task.
    {
        let task_key = target.task_key();
        let duplicated = {
            let state = lock_unpoisoned(&service.inner.state);
            if let Some(active) = state.active_turns.get(&task_key) {
                active.input_id == trace_id
            } else {
                state
                    .pending_inputs
                    .get(&task_key)
                    .map(|queue| queue.iter().any(|pending| pending.input_id == trace_id))
                    .unwrap_or(false)
            }
        };
        if duplicated {
            return json_out(command_ack_json(&trace_id, "duplicate", 0));
        }
    }
    let pending = PendingInput {
        content,
        trace_id: trace_id.clone(),
        input_id: trace_id.clone(),
        attachments,
        runtime_command_id: None,
        model_selection,
        mode,
        source_command_id: None,
        bot_group_source: None,
    };
    let inner = service.inner.clone();
    if inner.spawn_turn_if_idle(target.clone(), pending.clone()) {
        json_out(command_ack_json(&trace_id, "accepted", 0))
    } else {
        inner.queue_pending_input(&target, pending);
        inner.emit_task_snapshot_updated(&target, &trace_id, Some("task_status_changed"), None);
        json_out(command_ack_json(&trace_id, "accepted", 0))
    }
}

pub(crate) async fn stop_generation(
    service: &WitCodeTaskService,
    args: &[&Value],
) -> Result<Outcome, Error> {
    let params = params_object(args, "stopGeneration")?;
    let target = resolve_target_from_params(service, &params, false)?;
    let expected = optional_trimmed_string(&params, "expectedForegroundExecutionId")?;
    service
        .inner
        .stop_active_turn(&target, expected.as_deref())
        .await?;
    void_out()
}

fn parse_permission_updates(
    params: &Map<String, Json>,
    key: &str,
) -> Result<Vec<PermissionUpdate>, Error> {
    match params.get(key) {
        None | Some(Json::Null) => Ok(Vec::new()),
        Some(value) => serde_json::from_value::<Vec<PermissionUpdate>>(value.clone())
            .map_err(|error| invalid_params(format!("Invalid {key}: {error}"))),
    }
}

fn build_permission_result(
    option_id: Option<&str>,
    response: Option<&Json>,
) -> Result<PermissionBrokerResult, Error> {
    let mut result = if let Some(response) = response.filter(|value| !value.is_null()) {
        let object = response
            .as_object()
            .ok_or_else(|| invalid_params("response must be an object"))?;
        let decision = required_trimmed_string(object, "decision")?;
        let reason = optional_trimmed_string(object, "reason")?;
        let mut result = match decision.as_str() {
            "allow" => PermissionBrokerResult::allow(),
            "deny" => PermissionBrokerResult::deny(
                reason
                    .clone()
                    .unwrap_or_else(|| "Denied by user".to_string()),
            ),
            "escalate" => PermissionBrokerResult::deny(
                reason
                    .clone()
                    .unwrap_or_else(|| "Permission escalated".to_string()),
            ),
            "modify" => {
                let modified = object
                    .get("modifiedInput")
                    .filter(|value| !value.is_null())
                    .cloned()
                    .ok_or_else(|| {
                        invalid_params("modifiedInput is required when decision is modify")
                    })?;
                let mut result = PermissionBrokerResult::allow();
                result.decision = PermissionDecision::Modify;
                result.modified_input = Some(modified);
                result
            }
            other => {
                return Err(invalid_params(format!(
                    "Unsupported permission decision: {other}"
                )))
            }
        };
        if let Some(reason) = reason {
            if decision == "allow" || decision == "modify" {
                result.reason = Some(reason);
            }
        }
        result.permission_updates = parse_permission_updates(object, "permissionUpdates")?;
        result.session_permission_updates =
            parse_permission_updates(object, "sessionPermissionUpdates")?;
        result
    } else {
        match option_id.unwrap_or("").trim() {
            "allow" => PermissionBrokerResult::allow(),
            "deny" => PermissionBrokerResult::deny("Denied by user"),
            "" => {
                return Err(invalid_params(
                    "optionId or response is required for respondPermission",
                ))
            }
            other => {
                let lowered = other.to_lowercase();
                if lowered.starts_with("allow") {
                    PermissionBrokerResult::allow()
                } else if lowered.starts_with("deny") || lowered.starts_with("reject") {
                    PermissionBrokerResult::deny("Denied by user")
                } else {
                    return Err(invalid_params(format!(
                        "Unsupported permission optionId: {other}"
                    )));
                }
            }
        }
    };
    // A response `deny`/`escalate` already carries its reason; keep explicit
    // permission updates untouched.
    if matches!(result.decision, PermissionDecision::Deny) && result.reason.is_none() {
        result.reason = Some("Denied by user".to_string());
    }
    Ok(result)
}

pub(crate) async fn respond_permission(
    service: &WitCodeTaskService,
    args: &[&Value],
) -> Result<Outcome, Error> {
    let params = params_object(args, "respondPermission")?;
    let target = resolve_target_from_params(service, &params, false)?;
    let request_id = required_trimmed_string(&params, "requestId")?;
    let option_id = optional_trimmed_string(&params, "optionId")?;
    let response = params.get("response").filter(|value| !value.is_null());
    let result = build_permission_result(option_id.as_deref(), response)?;
    let broker = service.inner.manual_broker.clone();
    // The permission request may be emitted asynchronously right before the
    // client answers; retry briefly so the pending broker entry is visible.
    let mut found = false;
    for _ in 0..100 {
        if let Some(pending) = broker.get_pending_request(&request_id).await {
            if pending.session_id != target.task_id {
                // Fail closed: never resolve a permission belonging to another
                // session/task.
                return json_out(Json::Bool(false));
            }
            found = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    if !found {
        return json_out(Json::Bool(false));
    }
    let resolved = broker.resolve_permission(&request_id, result).await;
    json_out(Json::Bool(resolved))
}

/// Resolves an `AskUserQuestion` elicitation created by the shared host
/// `ElicitationBroker`.
///
/// The bot/task protocol surfaces `AskUserQuestion` as an `elicitation_request`
/// (not as a regular permission), so this method owns both halves of the
/// resolution for that flow: it stores the explicit answers (accept) and then
/// allows (accept) or denies (decline/cancel) the pending agent permission so
/// the tool can actually run (or stop) with them. Without a pending
/// elicitation the call fails closed and reports `false`.
pub(crate) async fn respond_elicitation(
    service: &WitCodeTaskService,
    args: &[&Value],
) -> Result<Outcome, Error> {
    let params = params_object(args, "respondElicitation")?;
    let target = resolve_target_from_params(service, &params, false)?;
    let request_id = required_trimmed_string(&params, "requestId")?;
    let action = required_trimmed_string(&params, "action")?;
    if !["accept", "decline", "cancel"].contains(&action.as_str()) {
        return Err(invalid_params(format!(
            "Unsupported elicitation action: {action}"
        )));
    }
    let content = match params.get("content") {
        None | Some(Json::Null) => json!({}),
        Some(value @ Json::Object(_)) => value.clone(),
        Some(_) => return Err(invalid_params("content must be an object")),
    };
    let broker = service.inner.elicitation.clone();
    let Some(pending) = broker.get_pending(&request_id) else {
        return json_out(Json::Bool(false));
    };
    if pending.session_id != target.task_id {
        // Fail closed: never resolve an elicitation owned by another task.
        return json_out(Json::Bool(false));
    }
    let permission_broker = service.inner.manual_broker.clone();
    if action == "accept" {
        let answers = build_elicitation_answers(Some(&pending.questions), &content)
            .unwrap_or_else(|| json!({}));
        if !broker.resolve_answers(
            &target.task_id,
            Some(&pending.request_id),
            &pending.tool_call_id,
            answers,
        ) {
            return json_out(Json::Bool(false));
        }
        // A running `AskUserQuestionPort` waiter is already awake; otherwise
        // allow the gating permission so the tool can start and collect the
        // cached answers.
        if let Some(resolved) = resolve_pending_permission(
            &permission_broker,
            &target.task_id,
            &pending.request_id,
            &pending.tool_call_id,
            PermissionBrokerResult::allow(),
        )
        .await
        {
            return json_out(Json::Bool(resolved));
        }
        json_out(Json::Bool(true))
    } else {
        let reason = if action == "cancel" {
            "Cancelled by user"
        } else {
            "Declined by user"
        };
        broker.cancel(
            &target.task_id,
            Some(&pending.request_id),
            Some(&pending.tool_call_id),
            reason,
        );
        if let Some(resolved) = resolve_pending_permission(
            &permission_broker,
            &target.task_id,
            &pending.request_id,
            &pending.tool_call_id,
            PermissionBrokerResult::deny(reason),
        )
        .await
        {
            return json_out(Json::Bool(resolved));
        }
        json_out(Json::Bool(true))
    }
}

/// Resolves the agent permission request gated behind an elicitation.
///
/// Returns `None` when no permission is pending (the tool may already be
/// running with an approved permission); the approval gate can race the
/// elicitation event, so a short retry covers the registration window.
async fn resolve_pending_permission(
    broker: &witcode_tools::ManualPermissionBroker,
    task_id: &str,
    request_id: &str,
    tool_call_id: &str,
    result: PermissionBrokerResult,
) -> Option<bool> {
    for _ in 0..100 {
        for key in [request_id, tool_call_id] {
            if key.trim().is_empty() {
                continue;
            }
            if let Some(pending) = broker.get_pending_request(key).await {
                if pending.session_id != task_id {
                    return Some(false);
                }
                return Some(broker.resolve_permission(key, result.clone()).await);
            }
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    None
}

pub(crate) async fn enqueue_task_command(
    service: &WitCodeTaskService,
    args: &[&Value],
) -> Result<Outcome, Error> {
    let params = params_object(args, "enqueueTaskCommand")?;
    let target = resolve_target_from_params(service, &params, true)?;
    let command_id = required_trimmed_string(&params, "commandId")?;
    let trace_id = required_trimmed_string(&params, "traceId")?;
    let command_type = required_trimmed_string(&params, "type")?;
    if command_type != "send_prompt" {
        return Err(invalid_params(format!(
            "Unsupported task command type: {command_type}"
        )));
    }
    let content = optional_string_value(&params, "content")?.unwrap_or_default();
    let attachments = optional_attachments(&params)?;
    if content.trim().is_empty() && attachments.is_empty() {
        return Err(invalid_params("content or attachments is required"));
    }
    let query_id = optional_trimmed_string(&params, "queryId")?;
    let client_id = optional_trimmed_string(&params, "clientId")?;
    let client_label = optional_trimmed_string(&params, "clientLabel")?;
    let automation_id = optional_trimmed_string(&params, "automationId")?;
    let _owner_run_id = optional_trimmed_string(&params, "ownerRunId")?;
    let now = now_ms();
    let workspace_key = target.workspace_key();
    let command = runtime_command_json(
        &command_id,
        &target.task_id,
        &trace_id,
        query_id.as_deref(),
        &target.workspace_path,
        target.workspace_identity.as_deref(),
        &workspace_key,
        "accepted",
        now,
        now,
        client_id.as_deref(),
        client_label.as_deref(),
        &content,
        Some(&attachments),
        automation_id.as_deref(),
    );
    {
        let mut state = lock_unpoisoned(&service.inner.state);
        let list = state.runtime_commands.entry(target.task_key()).or_default();
        if let Some(existing) = list
            .iter()
            .find(|item| item.get("commandId").and_then(Json::as_str) == Some(command_id.as_str()))
        {
            return json_out(json!({
                "accepted": true,
                "command": existing.clone(),
            }));
        }
        list.push(command.clone());
    }
    let inner = service.inner.clone();
    inner.emit_runtime_command_snapshot_updated(&target, &trace_id);
    inner.schedule_drain(target.clone());
    json_out(json!({
        "accepted": true,
        "command": command,
    }))
}

fn owner_command_failed(message: &str, code: &str) -> Error {
    Error::new(message).with_code(Value::String(code.to_string()))
}

pub(crate) async fn promote_task_command(
    service: &WitCodeTaskService,
    args: &[&Value],
) -> Result<Outcome, Error> {
    let params = params_object(args, "promoteTaskCommand")?;
    let target = resolve_target_from_params(service, &params, true)?;
    let command_id = required_trimmed_string(&params, "commandId")?;
    let _owner_run_id = optional_trimmed_string(&params, "ownerRunId")?;
    let _client_mode = optional_trimmed_string(&params, "clientMode")?;
    let key = target.task_key();
    let updated = {
        let mut state = lock_unpoisoned(&service.inner.state);
        let Some(list) = state.runtime_commands.get_mut(&key) else {
            return Err(owner_command_failed(
                "Task command not found.",
                "OWNER_COMMAND_FAILED",
            ));
        };
        let Some(position) = list.iter().position(|command| {
            command.get("commandId").and_then(Json::as_str) == Some(command_id.as_str())
        }) else {
            return Err(owner_command_failed(
                "Task command not found.",
                "OWNER_COMMAND_FAILED",
            ));
        };
        let existing = list[position].clone();
        if existing.get("status").and_then(Json::as_str) == Some("running") {
            return json_out(json!({
                "accepted": true,
                "command": existing,
            }));
        }
        let mut promoted = existing.clone();
        if let Some(object) = promoted.as_object_mut() {
            object.insert("status".to_string(), Json::String("accepted".to_string()));
            object.insert("updatedAt".to_string(), Json::from(now_ms()));
        }
        list.remove(position);
        list.insert(0, promoted.clone());
        promoted
    };
    let trace_id = updated
        .get("traceId")
        .and_then(Json::as_str)
        .unwrap_or(&command_id)
        .to_string();
    let inner = service.inner.clone();
    inner.emit_runtime_command_snapshot_updated(&target, &trace_id);
    inner.schedule_drain(target.clone());
    json_out(json!({
        "accepted": true,
        "command": updated,
    }))
}

pub(crate) async fn cancel_task_command(
    service: &WitCodeTaskService,
    args: &[&Value],
) -> Result<Outcome, Error> {
    let params = params_object(args, "cancelTaskCommand")?;
    let target = resolve_target_from_params(service, &params, false)?;
    let command_id = required_trimmed_string(&params, "commandId")?;
    let _owner_run_id = optional_trimmed_string(&params, "ownerRunId")?;
    let _client_mode = optional_trimmed_string(&params, "clientMode")?;
    let key = target.task_key();
    enum CancelOutcome {
        NotFound,
        AlreadyRunning(Json),
        Canceled {
            status: String,
            trace_id: Option<String>,
        },
    }
    let outcome = {
        let mut state = lock_unpoisoned(&service.inner.state);
        let Some(list) = state.runtime_commands.get_mut(&key) else {
            return json_out(json!({
                "canceled": true,
                "commandId": command_id,
                "reason": "not_found",
            }));
        };
        let position = list.iter().position(|command| {
            command.get("commandId").and_then(Json::as_str) == Some(command_id.as_str())
        });
        match position {
            None => CancelOutcome::NotFound,
            Some(index) => {
                let existing = list[index].clone();
                let status = existing
                    .get("status")
                    .and_then(Json::as_str)
                    .unwrap_or("accepted")
                    .to_string();
                if status == "running" {
                    CancelOutcome::AlreadyRunning(existing)
                } else {
                    let trace_id = existing
                        .get("traceId")
                        .and_then(Json::as_str)
                        .map(str::to_string);
                    list.remove(index);
                    if list.is_empty() {
                        state.runtime_commands.remove(&key);
                    }
                    CancelOutcome::Canceled { status, trace_id }
                }
            }
        }
    };
    match outcome {
        CancelOutcome::NotFound => json_out(json!({
            "canceled": true,
            "commandId": command_id,
            "reason": "not_found",
        })),
        CancelOutcome::AlreadyRunning(existing) => json_out(json!({
            "canceled": false,
            "commandId": command_id,
            "status": "running",
            "reason": "already_running",
            "command": existing,
        })),
        CancelOutcome::Canceled { status, trace_id } => {
            let trace = trace_id.unwrap_or_else(|| command_id.clone());
            service
                .inner
                .emit_runtime_command_snapshot_updated(&target, &trace);
            json_out(json!({
                "canceled": true,
                "commandId": command_id,
                "status": status,
            }))
        }
    }
}
