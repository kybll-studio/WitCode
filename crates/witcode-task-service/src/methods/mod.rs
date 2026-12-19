//! Method dispatch and shared parameter helpers for the `witcode-task` channel.

mod bot;
mod execution;
mod import;
mod index;
mod lifecycle;

use serde_json::{Map, Value as Json};
use witcode_rpc::{Error, Value};
use witcode_storage::sqlite::project_identity::resolve_workspace_key;

use crate::service::{lock_unpoisoned, Inner, TaskTarget, WitCodeTaskService};
use crate::wire::{
    invalid_params, json_to_value, method_not_found, optional_trimmed_string,
    required_trimmed_string, to_witcode_session_mode, value_to_json,
};

/// Result of a method call before converting to the RPC wire value.
pub(crate) enum Outcome {
    Json(Json),
    Undefined,
}

impl Outcome {
    fn into_value(self) -> Value {
        match self {
            Outcome::Json(value) => json_to_value(value),
            Outcome::Undefined => Value::Undefined,
        }
    }
}

pub(crate) fn json_out(value: Json) -> Result<Outcome, Error> {
    Ok(Outcome::Json(value))
}

pub(crate) fn void_out() -> Result<Outcome, Error> {
    Ok(Outcome::Undefined)
}

impl WitCodeTaskService {
    /// Dispatches one `witcode-task` channel method.
    pub(crate) async fn dispatch(&self, command: &str, args: &[&Value]) -> Result<Value, Error> {
        let outcome = match command {
            // ---- lifecycle / task management ----
            "initialize" => lifecycle::initialize(self, args).await,
            "releaseWorkspacePreparation" => {
                lifecycle::release_workspace_preparation(self, args).await
            }
            "checkCodexConnectivity" => lifecycle::check_codex_connectivity(self, args).await,
            "createTask" => lifecycle::create_task(self, args).await,
            "resumeTask" => lifecycle::resume_task(self, args).await,
            "branchTaskFromPrompt" => lifecycle::branch_task_from_prompt(self, args).await,
            "restartWorkspaceProcess" => lifecycle::restart_workspace_process(self, args).await,
            "getWorkspaceProviderConfigFile" => {
                lifecycle::get_workspace_provider_config_file(self, args).await
            }
            "getTaskNativeSessionLogFile" => {
                lifecycle::get_task_native_session_log_file(self, args).await
            }
            "getTaskSessionFilePath" => lifecycle::get_task_session_file_path(self, args).await,
            "getModelTrajectory" => lifecycle::get_model_trajectory(self, args).await,
            "getTaskTokenUsage" => lifecycle::get_task_token_usage(self, args).await,
            "getTaskConfigOptions" => lifecycle::get_task_config_options(self, args).await,
            "getTaskModelSelection" => lifecycle::get_task_model_selection(self, args).await,
            "setMode" => lifecycle::set_mode(self, args).await,
            "setConfigOption" => lifecycle::set_config_option(self, args).await,
            "setModel" => lifecycle::set_model(self, args).await,
            "setAutomationSessionConfig" => {
                lifecycle::set_automation_session_config(self, args).await
            }
            "compactSession" => lifecycle::compact_session(self, args).await,
            "goalSession" => lifecycle::goal_session(self, args).await,
            "setAssistantMessageFeedback" => {
                lifecycle::set_assistant_message_feedback(self, args).await
            }
            "syncTaskSessionBinding" => lifecycle::sync_task_session_binding(self, args).await,
            "switchAgent" => lifecycle::switch_agent(self, args).await,

            // ---- task index / snapshots / deletion ----
            "listTasks" => index::list_tasks(self, args).await,
            "listPinnedTasks" => index::list_pinned_tasks(self, args).await,
            "listPinnedTaskIds" => index::list_pinned_task_ids(self, args).await,
            "listArchivedTasks" => index::list_archived_tasks(self, args).await,
            "listDeletedTaskIds" => index::list_deleted_task_ids(self, args).await,
            "listPermanentlyDeletedTaskIds" => {
                index::list_permanently_deleted_task_ids(self, args).await
            }
            "listActiveTaskIds" => index::list_active_task_ids(self, args).await,
            "listTaskList" => index::list_task_list(self, args).await,
            "getTaskMeta" => index::get_task_meta(self, args).await,
            "renameTask" => index::rename_task(self, args).await,
            "setTaskPinned" => index::set_task_pinned(self, args).await,
            "setTaskUnread" => index::set_task_unread(self, args).await,
            "archiveTask" => index::archive_task(self, args).await,
            "unarchiveTask" => index::unarchive_task(self, args).await,
            "deleteTask" => index::delete_task(self, args).await,
            "deleteArchivedTask" => index::delete_archived_task(self, args).await,
            "deleteArchivedTasks" => index::delete_archived_tasks(self, args).await,
            "previewArchivedTaskDeletion" => {
                index::preview_archived_task_deletion(self, args).await
            }
            "previewArchivedTaskDeletions" => {
                index::preview_archived_task_deletions(self, args).await
            }
            "permanentlyDeleteArchivedTask" => {
                index::permanently_delete_archived_task(self, args).await
            }
            "getTaskSnapshot" => index::get_task_snapshot(self, args).await,
            "getTaskSnapshotWithEtag" => index::get_task_snapshot_with_etag(self, args).await,
            "getTaskSnapshotBody" => index::get_task_snapshot_body(self, args).await,
            "getTaskSnapshotRef" => index::get_task_snapshot_ref(self, args).await,
            "getTaskSnapshotToolCallsSlice" => {
                index::get_task_snapshot_tool_calls_slice(self, args).await
            }

            // ---- execution control ----
            "sendPrompt" => execution::send_prompt(self, args).await,
            "stopGeneration" => execution::stop_generation(self, args).await,
            "respondPermission" => execution::respond_permission(self, args).await,
            "respondElicitation" => execution::respond_elicitation(self, args).await,
            "enqueueTaskCommand" => execution::enqueue_task_command(self, args).await,
            "promoteTaskCommand" => execution::promote_task_command(self, args).await,
            "cancelTaskCommand" => execution::cancel_task_command(self, args).await,

            // ---- Claude import ----
            "scanImportableClaudeSessions" => {
                import::scan_importable_claude_sessions(self, args).await
            }
            "importClaudeSessions" => import::import_claude_sessions(self, args).await,

            // ---- bot / session mailbox ----
            "deliverSessionMessage" => bot::deliver_session_message(self, args).await,
            "sendSessionMessageDeliveryResult" => {
                bot::send_session_message_delivery_result(self, args).await
            }
            "readBotTopicSummaries" => bot::read_bot_topic_summaries(self, args).await,
            "invalidateBotTopicInputs" => bot::invalidate_bot_topic_inputs(self, args).await,
            "readBotTopicExecution" => bot::read_bot_topic_execution(self, args).await,
            "stopBotTopicExecution" => bot::stop_bot_topic_execution(self, args).await,
            "getBotGroupTaskBlockReason" => bot::get_bot_group_task_block_reason(self, args).await,
            "cancelBotGroupInput" => bot::cancel_bot_group_input(self, args).await,
            "submitBotGroupInput" => bot::submit_bot_group_input(self, args).await,

            other => Err(method_not_found(other)),
        }?;
        Ok(outcome.into_value())
    }
}

fn params_arg_json(args: &[&Value]) -> Option<Json> {
    match args.first() {
        None => None,
        Some(Value::Undefined) => None,
        Some(value) => Some(value_to_json(value)),
    }
}

/// Requires a positional params object.
pub(crate) fn params_object(args: &[&Value], method: &str) -> Result<Map<String, Json>, Error> {
    match params_arg_json(args) {
        Some(Json::Object(map)) => Ok(map),
        _ => Err(invalid_params(format!("{method} params must be an object"))),
    }
}

/// Parses an optional positional params object (missing/undefined/null -> empty object).
pub(crate) fn optional_params_object(
    args: &[&Value],
    method: &str,
) -> Result<Map<String, Json>, Error> {
    match params_arg_json(args) {
        None | Some(Json::Null) => Ok(Map::new()),
        Some(Json::Object(map)) => Ok(map),
        Some(_) => Err(invalid_params(format!("{method} params must be an object"))),
    }
}

pub(crate) fn task_id_param(params: &Map<String, Json>) -> Result<String, Error> {
    if let Some(value) = params.get("taskId") {
        return match value {
            Json::String(text) if !text.trim().is_empty() => Ok(text.trim().to_string()),
            _ => Err(invalid_params("taskId must be a non-empty string")),
        };
    }
    if let Some(value) = params.get("sessionId") {
        return match value {
            Json::String(text) if !text.trim().is_empty() => Ok(text.trim().to_string()),
            _ => Err(invalid_params("taskId must be a non-empty string")),
        };
    }
    Err(invalid_params("taskId must be a non-empty string"))
}

pub(crate) fn workspace_path_param(params: &Map<String, Json>) -> Result<String, Error> {
    required_trimmed_string(params, "workspacePath")
}

pub(crate) fn workspace_identity_param(
    params: &Map<String, Json>,
) -> Result<Option<String>, Error> {
    optional_trimmed_string(params, "workspaceIdentity")
}

/// Resolves `(workspace_path, workspace_key, workspace_identity)` for workspace
/// scoped list/index operations.
pub(crate) fn workspace_scope(
    params: &Map<String, Json>,
) -> Result<(String, String, Option<String>), Error> {
    let workspace_path = workspace_path_param(params)?;
    let workspace_identity = workspace_identity_param(params)?;
    let workspace_key = resolve_workspace_key(&workspace_path, workspace_identity.as_deref());
    Ok((workspace_path, workspace_key, workspace_identity))
}

/// Resolves the task target from explicit workspace params and/or the remembered
/// target registry / tasks-index.
pub(crate) fn resolve_target_from_params(
    service: &WitCodeTaskService,
    params: &Map<String, Json>,
    require_workspace: bool,
) -> Result<TaskTarget, Error> {
    let task_id = task_id_param(params)?;
    let workspace_path = optional_trimmed_string(params, "workspacePath")?;
    let workspace_identity = optional_trimmed_string(params, "workspaceIdentity")?;
    if require_workspace && workspace_path.is_none() {
        return Err(invalid_params("workspacePath must be a non-empty string"));
    }
    service.inner.resolve_target(
        &task_id,
        workspace_path.as_deref(),
        workspace_identity.as_deref(),
    )
}

/// Resolves the task target for bot methods, enforcing upstream workspace
/// mismatch checks against the remembered target when a workspace is supplied.
pub(crate) fn resolve_bot_target(
    service: &WitCodeTaskService,
    params: &Map<String, Json>,
    mismatch_message: &str,
) -> Result<TaskTarget, Error> {
    let task_id = task_id_param(params)?;
    let workspace_path = optional_trimmed_string(params, "workspacePath")?;
    let workspace_identity = optional_trimmed_string(params, "workspaceIdentity")?;
    let stored = lock_unpoisoned(&service.inner.state)
        .targets
        .get(&task_id)
        .cloned();
    if let Some(stored) = stored {
        if let Some(workspace_path) = &workspace_path {
            let candidate_identity = workspace_identity.clone().or_else(|| {
                if stored.workspace_path == *workspace_path {
                    stored.workspace_identity.clone()
                } else {
                    None
                }
            });
            let candidate_key =
                resolve_workspace_key(workspace_path, candidate_identity.as_deref());
            if candidate_key != stored.workspace_key() {
                return Err(Error::new(mismatch_message));
            }
            let mut target = stored;
            target.workspace_identity = candidate_identity;
            return Ok(target);
        }
        return Ok(stored);
    }
    service.inner.resolve_target(
        &task_id,
        workspace_path.as_deref(),
        workspace_identity.as_deref(),
    )
}

pub(crate) fn emit_task_list_changed(
    inner: &Inner,
    meta: &Json,
    reason: &str,
    fallback_task_id: Option<&str>,
) {
    let workspace_path = meta
        .get("workspacePath")
        .and_then(Json::as_str)
        .unwrap_or("")
        .to_string();
    if workspace_path.is_empty() {
        return;
    }
    let workspace_identity = meta
        .get("workspaceIdentity")
        .and_then(Json::as_str)
        .map(str::to_string);
    let task_id = meta
        .get("taskId")
        .and_then(Json::as_str)
        .or(fallback_task_id);
    inner.emit_workspace_task_list_changed(
        &workspace_path,
        workspace_identity.as_deref(),
        task_id,
        reason,
        Some(meta),
        None,
    );
}

/// Converts a `witcode_agent::types::CollaborationMode` string into the enum.
pub(crate) fn collaboration_mode_from_str(
    mode: Option<&str>,
) -> witcode_agent::types::CollaborationMode {
    use witcode_agent::types::CollaborationMode;
    match to_witcode_session_mode(mode.unwrap_or("")) {
        "plan" => CollaborationMode::Plan,
        "edit" => CollaborationMode::Edit,
        "yolo" => CollaborationMode::Yolo,
        "guarded" => CollaborationMode::Guarded,
        "auto" => CollaborationMode::Auto,
        _ => CollaborationMode::Build,
    }
}

/// Builds `WitCodeTaskRuntimeCommand` JSON for the runtime command queue.
#[allow(clippy::too_many_arguments)]
pub(crate) fn runtime_command_json(
    command_id: &str,
    task_id: &str,
    trace_id: &str,
    query_id: Option<&str>,
    workspace_path: &str,
    workspace_identity: Option<&str>,
    workspace_key: &str,
    status: &str,
    created_at: i64,
    updated_at: i64,
    client_id: Option<&str>,
    client_label: Option<&str>,
    content: &str,
    attachments: Option<&Vec<Json>>,
    automation_id: Option<&str>,
) -> Json {
    let mut command = Map::new();
    command.insert(
        "commandId".to_string(),
        Json::String(command_id.to_string()),
    );
    command.insert("taskId".to_string(), Json::String(task_id.to_string()));
    command.insert("traceId".to_string(), Json::String(trace_id.to_string()));
    if let Some(query_id) = query_id.filter(|value| !value.is_empty()) {
        command.insert("queryId".to_string(), Json::String(query_id.to_string()));
    }
    command.insert(
        "workspacePath".to_string(),
        Json::String(workspace_path.to_string()),
    );
    if let Some(identity) = workspace_identity.filter(|value| !value.is_empty()) {
        command.insert(
            "workspaceIdentity".to_string(),
            Json::String(identity.to_string()),
        );
    }
    command.insert(
        "workspaceKey".to_string(),
        Json::String(workspace_key.to_string()),
    );
    command.insert("status".to_string(), Json::String(status.to_string()));
    command.insert("createdAt".to_string(), Json::from(created_at));
    command.insert("updatedAt".to_string(), Json::from(updated_at));
    if let Some(client_id) = client_id.filter(|value| !value.is_empty()) {
        command.insert("clientId".to_string(), Json::String(client_id.to_string()));
    }
    if let Some(client_label) = client_label.filter(|value| !value.is_empty()) {
        command.insert(
            "clientLabel".to_string(),
            Json::String(client_label.to_string()),
        );
    }
    command.insert("type".to_string(), Json::String("send_prompt".to_string()));
    command.insert("content".to_string(), Json::String(content.to_string()));
    if let Some(attachments) = attachments {
        if !attachments.is_empty() {
            command.insert("attachments".to_string(), Json::Array(attachments.clone()));
        }
    }
    if let Some(automation_id) = automation_id.filter(|value| !value.is_empty()) {
        command.insert(
            "automationId".to_string(),
            Json::String(automation_id.to_string()),
        );
    }
    Json::Object(command)
}

/// Builds a camelCase `CommandAck` JSON payload.
pub(crate) fn command_ack_json(command_id: &str, status: &str, revision: i64) -> Json {
    serde_json::json!({
        "commandId": command_id,
        "status": status,
        "revisionAtDecision": revision,
    })
}

#[cfg(test)]
mod collaboration_mode_alias_tests {
    use super::collaboration_mode_from_str;
    use witcode_agent::types::CollaborationMode;

    #[test]
    fn full_access_aliases_resolve_to_yolo_collaboration_mode() {
        for alias in [
            "full-access",
            "full_access",
            "fullAccess",
            "agent-full-access",
            "agent_full_access",
            "bypassPermissions",
            "dontAsk",
            "yolo",
        ] {
            assert_eq!(
                collaboration_mode_from_str(Some(alias)),
                CollaborationMode::Yolo,
                "alias {alias}"
            );
        }
        assert_eq!(
            collaboration_mode_from_str(Some("guarded")),
            CollaborationMode::Guarded,
            "guarded backend support stays intact"
        );
        assert_eq!(
            collaboration_mode_from_str(Some("acceptEdits")),
            CollaborationMode::Build
        );
        assert_eq!(
            collaboration_mode_from_str(Some("edit")),
            CollaborationMode::Edit
        );
        assert_eq!(
            collaboration_mode_from_str(Some("plan")),
            CollaborationMode::Plan
        );
    }
}
