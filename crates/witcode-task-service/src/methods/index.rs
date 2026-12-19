//! Task index, list queries, snapshots, deletion preview and permanent delete.

use serde_json::{json, Map, Value as Json};
use witcode_project::project_data::LocalProjectDataPort;
use witcode_rpc::{Error, Value};

use crate::methods::{
    emit_task_list_changed, json_out, params_object, resolve_target_from_params, task_id_param,
    void_out, workspace_identity_param, workspace_scope, Outcome,
};
use crate::service::{lock_unpoisoned, sha256_hex, Inner, TaskTarget, WitCodeTaskService};
use crate::task_index::{TaskListQuery, TaskListScope};
use crate::wire::{
    invalid_params, now_ms, optional_i64, optional_string_array, optional_trimmed_string,
    required_bool, required_i64, required_trimmed_string,
};

// ---------------------------------------------------------------------------
// Lists and task index operations
// ---------------------------------------------------------------------------

fn list_by_filters(
    service: &WitCodeTaskService,
    args: &[&Value],
    method: &str,
    pinned: Option<bool>,
    archived: Option<bool>,
) -> Result<Outcome, Error> {
    let params = params_object(args, method)?;
    let (_path, workspace_key, _identity) = workspace_scope(&params)?;
    let metas = {
        let tasks = lock_unpoisoned(&service.inner.tasks);
        tasks.list_task_metas(Some(&workspace_key), Some("glm"), pinned, archived, false)?
    };
    for meta in &metas {
        service.inner.remember_indexed_task_meta(meta);
    }
    json_out(Json::Array(metas))
}

pub(crate) async fn list_tasks(
    service: &WitCodeTaskService,
    args: &[&Value],
) -> Result<Outcome, Error> {
    list_by_filters(service, args, "listTasks", None, Some(false))
}

pub(crate) async fn list_pinned_tasks(
    service: &WitCodeTaskService,
    args: &[&Value],
) -> Result<Outcome, Error> {
    list_by_filters(service, args, "listPinnedTasks", Some(true), Some(false))
}

pub(crate) async fn list_archived_tasks(
    service: &WitCodeTaskService,
    args: &[&Value],
) -> Result<Outcome, Error> {
    list_by_filters(service, args, "listArchivedTasks", None, Some(true))
}

pub(crate) async fn list_pinned_task_ids(
    service: &WitCodeTaskService,
    args: &[&Value],
) -> Result<Outcome, Error> {
    let _ = crate::methods::optional_params_object(args, "listPinnedTaskIds")?;
    let metas = {
        let tasks = lock_unpoisoned(&service.inner.tasks);
        tasks.list_task_metas(None, Some("glm"), Some(true), Some(false), false)?
    };
    let ids: Vec<Json> = metas
        .iter()
        .filter_map(|meta| meta.get("taskId").and_then(Json::as_str))
        .map(|id| Json::String(id.to_string()))
        .collect();
    json_out(Json::Array(ids))
}

pub(crate) async fn list_deleted_task_ids(
    service: &WitCodeTaskService,
    args: &[&Value],
) -> Result<Outcome, Error> {
    let params = params_object(args, "listDeletedTaskIds")?;
    let (_path, workspace_key, _identity) = workspace_scope(&params)?;
    let ids = {
        let tasks = lock_unpoisoned(&service.inner.tasks);
        tasks.list_deleted_task_ids(&workspace_key, Some("glm"))?
    };
    json_out(Json::Array(ids.into_iter().map(Json::String).collect()))
}

pub(crate) async fn list_permanently_deleted_task_ids(
    service: &WitCodeTaskService,
    args: &[&Value],
) -> Result<Outcome, Error> {
    let params = params_object(args, "listPermanentlyDeletedTaskIds")?;
    let (_path, workspace_key, _identity) = workspace_scope(&params)?;
    let ids = {
        let tasks = lock_unpoisoned(&service.inner.tasks);
        tasks.list_permanently_deleted_task_ids(&workspace_key)?
    };
    json_out(Json::Array(ids.into_iter().map(Json::String).collect()))
}

pub(crate) async fn list_active_task_ids(
    service: &WitCodeTaskService,
    args: &[&Value],
) -> Result<Outcome, Error> {
    let params = params_object(args, "listActiveTaskIds")?;
    let (_path, workspace_key, _identity) = workspace_scope(&params)?;
    let state = lock_unpoisoned(&service.inner.state);
    let mut ids: Vec<String> = Vec::new();
    for key in state.active_turns.keys() {
        if let Some((key_workspace, _task_id)) = key.split_once('\u{0}') {
            if key_workspace == workspace_key {
                if let Some(turn) = state.active_turns.get(key) {
                    if !ids.contains(&turn.task_id) {
                        ids.push(turn.task_id.clone());
                    }
                }
            }
        }
    }
    json_out(Json::Array(ids.into_iter().map(Json::String).collect()))
}

pub(crate) async fn list_task_list(
    service: &WitCodeTaskService,
    args: &[&Value],
) -> Result<Outcome, Error> {
    let params = params_object(args, "listTaskList")?;
    let kind = required_trimmed_string(&params, "kind")?;
    if !["pinned", "archived", "timeline", "active", "all"].contains(&kind.as_str()) {
        return Err(invalid_params(format!(
            "Unsupported task list kind: {kind}"
        )));
    }
    let sort_by =
        optional_trimmed_string(&params, "sortBy")?.unwrap_or_else(|| "updated".to_string());
    if sort_by != "created" && sort_by != "updated" {
        return Err(invalid_params(format!("Unsupported sortBy: {sort_by}")));
    }
    let mut host_scopes = false;
    let mut scopes: Vec<TaskListScope> = Vec::new();
    match params.get("workspaceScopes") {
        Some(Json::String(text)) if text == "host" => {
            host_scopes = true;
        }
        Some(Json::Array(items)) => {
            for item in items {
                let object = item
                    .as_object()
                    .ok_or_else(|| invalid_params("workspaceScopes entries must be objects"))?;
                let workspace_path = required_trimmed_string(object, "workspacePath")?;
                let identity = workspace_identity_param(object)?;
                let workspace_key = service
                    .inner
                    .resolve_workspace_key_value(&workspace_path, identity.as_deref());
                let purpose = optional_trimmed_string(object, "workspacePurpose")?;
                scopes.push(TaskListScope {
                    workspace_key,
                    workspace_purpose: purpose,
                });
            }
        }
        Some(_) => {
            return Err(invalid_params(
                "workspaceScopes must be \"host\" or an array of scopes",
            ))
        }
        None => {
            return Err(invalid_params(
                "workspaceScopes must be \"host\" or an array of scopes",
            ))
        }
    }
    let search = optional_trimmed_string(&params, "search")?;
    let limit = optional_i64(&params, "limit")?;
    if let Some(limit) = limit {
        if limit <= 0 {
            return Err(invalid_params("limit must be a positive integer"));
        }
    }
    let task_ids = optional_string_array(&params, "taskIds")?;
    let query = TaskListQuery {
        kind,
        host_scopes,
        scopes,
        sort_by,
        search,
        limit,
        task_ids,
        provider: Some("glm".to_string()),
        host_id: "local".to_string(),
    };
    let result = {
        let tasks = lock_unpoisoned(&service.inner.tasks);
        tasks.query_task_list(&query)?
    };
    for item in &result.items {
        service.inner.remember_indexed_task_meta(item);
    }
    json_out(json!({
        "items": result.items,
        "total": result.total,
        "hasMore": result.has_more,
    }))
}

pub(crate) async fn get_task_meta(
    service: &WitCodeTaskService,
    args: &[&Value],
) -> Result<Outcome, Error> {
    let params = params_object(args, "getTaskMeta")?;
    let (_path, workspace_key, _identity) = workspace_scope(&params)?;
    let task_id = task_id_param(&params)?;
    let meta = {
        let tasks = lock_unpoisoned(&service.inner.tasks);
        tasks.get_task_meta(&workspace_key, &task_id)?
    };
    match meta {
        Some(meta) => {
            service.inner.remember_indexed_task_meta(&meta);
            json_out(meta)
        }
        None => json_out(Json::Null),
    }
}

pub(crate) async fn rename_task(
    service: &WitCodeTaskService,
    args: &[&Value],
) -> Result<Outcome, Error> {
    let params = params_object(args, "renameTask")?;
    let (_path, workspace_key, _identity) = workspace_scope(&params)?;
    let task_id = task_id_param(&params)?;
    let title = required_trimmed_string(&params, "title")?;
    let meta = {
        let mut tasks = lock_unpoisoned(&service.inner.tasks);
        tasks.rename_task(&workspace_key, &task_id, &title)?
    };
    {
        let aux = lock_unpoisoned(&service.inner.aux);
        let _ = aux.update_session_title(&task_id, &title, "custom");
    }
    service.inner.remember_indexed_task_meta(&meta);
    emit_task_list_changed(&service.inner, &meta, "task_title_changed", Some(&task_id));
    json_out(meta)
}

pub(crate) async fn set_task_pinned(
    service: &WitCodeTaskService,
    args: &[&Value],
) -> Result<Outcome, Error> {
    let params = params_object(args, "setTaskPinned")?;
    let target = resolve_target_from_params(service, &params, false)?;
    let pinned = required_bool(&params, "pinned")?;
    let meta = {
        let mut tasks = lock_unpoisoned(&service.inner.tasks);
        tasks.update_task_state(
            &target.workspace_key(),
            &target.task_id,
            Some(pinned),
            None,
            None,
        )?
    };
    service.inner.remember_indexed_task_meta(&meta);
    emit_task_list_changed(
        &service.inner,
        &meta,
        if pinned {
            "task_pinned"
        } else {
            "task_unpinned"
        },
        Some(&target.task_id),
    );
    json_out(meta)
}

pub(crate) async fn set_task_unread(
    service: &WitCodeTaskService,
    args: &[&Value],
) -> Result<Outcome, Error> {
    let params = params_object(args, "setTaskUnread")?;
    let target = resolve_target_from_params(service, &params, false)?;
    let unread = required_bool(&params, "unread")?;
    let expected_unread_at = optional_i64(&params, "expectedUnreadAt")?;
    let workspace_key = target.workspace_key();
    let (meta, emit) = if !unread {
        if let Some(expected) = expected_unread_at {
            let (meta, _cleared) = {
                let mut tasks = lock_unpoisoned(&service.inner.tasks);
                tasks.clear_task_unread_if_matches(&workspace_key, &target.task_id, expected)?
            };
            (meta, true)
        } else {
            let meta = {
                let mut tasks = lock_unpoisoned(&service.inner.tasks);
                tasks.update_task_state(&workspace_key, &target.task_id, None, None, Some(None))?
            };
            (meta, true)
        }
    } else {
        let meta = {
            let mut tasks = lock_unpoisoned(&service.inner.tasks);
            tasks.update_task_state(
                &workspace_key,
                &target.task_id,
                None,
                None,
                Some(Some(now_ms())),
            )?
        };
        (meta, true)
    };
    service.inner.remember_indexed_task_meta(&meta);
    if emit {
        emit_task_list_changed(
            &service.inner,
            &meta,
            "task_meta_changed",
            Some(&target.task_id),
        );
    }
    json_out(meta)
}

async fn set_archived(
    service: &WitCodeTaskService,
    args: &[&Value],
    method: &str,
    archived: bool,
) -> Result<Outcome, Error> {
    let params = params_object(args, method)?;
    let target = resolve_target_from_params(service, &params, false)?;
    let meta = {
        let mut tasks = lock_unpoisoned(&service.inner.tasks);
        tasks.update_task_state(
            &target.workspace_key(),
            &target.task_id,
            None,
            Some(archived),
            None,
        )?
    };
    service.inner.remember_indexed_task_meta(&meta);
    emit_task_list_changed(
        &service.inner,
        &meta,
        if archived {
            "task_archived"
        } else {
            "task_unarchived"
        },
        Some(&target.task_id),
    );
    json_out(meta)
}

pub(crate) async fn archive_task(
    service: &WitCodeTaskService,
    args: &[&Value],
) -> Result<Outcome, Error> {
    set_archived(service, args, "archiveTask", true).await
}

pub(crate) async fn unarchive_task(
    service: &WitCodeTaskService,
    args: &[&Value],
) -> Result<Outcome, Error> {
    set_archived(service, args, "unarchiveTask", false).await
}

pub(crate) async fn delete_task(
    service: &WitCodeTaskService,
    args: &[&Value],
) -> Result<Outcome, Error> {
    let params = params_object(args, "deleteTask")?;
    let target = resolve_target_from_params(service, &params, false)?;
    let meta = {
        let mut tasks = lock_unpoisoned(&service.inner.tasks);
        tasks.soft_delete_task(&target.workspace_key(), &target.task_id)?
    };
    let Some(meta) = meta else {
        return Err(Error::new("task.not-found"));
    };
    let _ = service.inner.stop_active_turn(&target, None).await;
    emit_task_list_changed(&service.inner, &meta, "task_deleted", Some(&target.task_id));
    void_out()
}

pub(crate) async fn delete_archived_task(
    service: &WitCodeTaskService,
    args: &[&Value],
) -> Result<Outcome, Error> {
    let params = params_object(args, "deleteArchivedTask")?;
    let target = resolve_target_from_params(service, &params, false)?;
    let workspace_key = target.workspace_key();
    let meta = {
        let mut tasks = lock_unpoisoned(&service.inner.tasks);
        tasks.delete_archived_task(&workspace_key, &target.task_id)?
    };
    let deleted = meta.is_some();
    if let Some(meta) = meta {
        emit_task_list_changed(&service.inner, &meta, "task_deleted", Some(&target.task_id));
    }
    json_out(Json::Bool(deleted))
}

pub(crate) async fn delete_archived_tasks(
    service: &WitCodeTaskService,
    args: &[&Value],
) -> Result<Outcome, Error> {
    let params = params_object(args, "deleteArchivedTasks")?;
    let (_path, workspace_key, workspace_identity) = workspace_scope(&params)?;
    let workspace_path = required_trimmed_string(&params, "workspacePath")?;
    let task_ids = optional_string_array(&params, "taskIds")?
        .ok_or_else(|| invalid_params("taskIds must be an array of strings"))?;
    let mut unique_ids: Vec<String> = Vec::new();
    for id in task_ids {
        let trimmed = id.trim().to_string();
        if trimmed.is_empty() {
            return Err(invalid_params("taskIds entries must be non-empty strings"));
        }
        if !unique_ids.contains(&trimmed) {
            unique_ids.push(trimmed);
        }
    }
    let mut deleted_ids: Vec<Json> = Vec::new();
    let mut skipped_ids: Vec<Json> = Vec::new();
    let mut failed_ids: Vec<Json> = Vec::new();
    for task_id in unique_ids {
        let outcome = {
            let mut tasks = lock_unpoisoned(&service.inner.tasks);
            tasks.delete_archived_task(&workspace_key, &task_id)
        };
        match outcome {
            Ok(Some(_meta)) => deleted_ids.push(Json::String(task_id)),
            Ok(None) => skipped_ids.push(Json::String(task_id)),
            Err(_error) => failed_ids.push(Json::String(task_id)),
        }
    }
    if !deleted_ids.is_empty() {
        service.inner.emit_workspace_task_list_changed(
            &workspace_path,
            workspace_identity.as_deref(),
            None,
            "task_deleted",
            None,
            None,
        );
    }
    json_out(json!({
        "deletedTaskIds": deleted_ids,
        "skippedTaskIds": skipped_ids,
        "failedTaskIds": failed_ids,
    }))
}

// ---------------------------------------------------------------------------
// Deletion preview / permanent deletion
// ---------------------------------------------------------------------------

fn preview_with_archive_state(
    service: &WitCodeTaskService,
    target: &TaskTarget,
    preview: witcode_project::project_data::SessionDeletionPreview,
) -> Result<Json, Error> {
    let workspace_key = target.workspace_key();
    let archived = {
        let tasks = lock_unpoisoned(&service.inner.tasks);
        tasks
            .is_task_archived(&workspace_key, &target.task_id)
            .unwrap_or(false)
    };
    let mut value = serde_json::to_value(&preview)
        .map_err(|error| Error::new(format!("serialize deletion preview failed: {error}")))?;
    if !archived {
        if let Some(object) = value.as_object_mut() {
            let already_blocked = object
                .get("blockedReason")
                .and_then(Json::as_str)
                .map(|reason| !reason.is_empty())
                .unwrap_or(false);
            if !already_blocked {
                let completed = object
                    .get("completed")
                    .and_then(Json::as_bool)
                    .unwrap_or(false);
                let incomplete = object
                    .get("incomplete")
                    .and_then(Json::as_bool)
                    .unwrap_or(false);
                if !completed && !incomplete {
                    object.insert(
                        "blockedReason".to_string(),
                        Json::String("not-archived".to_string()),
                    );
                }
            }
        }
    }
    Ok(value)
}

pub(crate) async fn preview_archived_task_deletion(
    service: &WitCodeTaskService,
    args: &[&Value],
) -> Result<Outcome, Error> {
    let params = params_object(args, "previewArchivedTaskDeletion")?;
    let target = resolve_target_from_params(service, &params, true)?;
    let port: LocalProjectDataPort = service.project_data_port();
    let preview = port
        .preview_session_deletion(
            &target.task_id,
            &target.workspace_path,
            target.workspace_identity.as_deref(),
        )
        .map_err(|error| Error::new(error.message().to_string()))?;
    let value = preview_with_archive_state(service, &target, preview)?;
    json_out(value)
}

pub(crate) async fn preview_archived_task_deletions(
    service: &WitCodeTaskService,
    args: &[&Value],
) -> Result<Outcome, Error> {
    let params = params_object(args, "previewArchivedTaskDeletions")?;
    let items = match params.get("tasks") {
        Some(Json::Array(items)) => items.clone(),
        _ => return Err(invalid_params("tasks must be an array")),
    };
    if items.len() > 100 {
        return Err(invalid_params("tasks must contain at most 100 items"));
    }
    let port: LocalProjectDataPort = service.project_data_port();
    let mut results: Vec<Json> = Vec::new();
    for item in items {
        let parsed = item
            .as_object()
            .ok_or_else(|| Error::new("invalid request"));
        let parsed = match parsed {
            Ok(object) => object,
            Err(_) => {
                results.push(json!({ "error": { "code": "invalid-request" } }));
                continue;
            }
        };
        let task_id = match task_id_param(parsed) {
            Ok(value) => value,
            Err(error) => {
                results.push(json!({ "error": { "code": error.message() } }));
                continue;
            }
        };
        let workspace_path = match required_trimmed_string(parsed, "workspacePath") {
            Ok(value) => value,
            Err(error) => {
                results.push(json!({ "error": { "code": error.message() } }));
                continue;
            }
        };
        let identity = match workspace_identity_param(parsed) {
            Ok(value) => value,
            Err(error) => {
                results.push(json!({ "error": { "code": error.message() } }));
                continue;
            }
        };
        let target = TaskTarget::new(task_id, workspace_path, identity);
        match port.preview_session_deletion(
            &target.task_id,
            &target.workspace_path,
            target.workspace_identity.as_deref(),
        ) {
            Ok(preview) => match preview_with_archive_state(service, &target, preview) {
                Ok(value) => results.push(json!({ "preview": value })),
                Err(error) => results.push(json!({ "error": { "code": error.message() } })),
            },
            Err(error) => {
                results.push(json!({ "error": { "code": error.message() } }));
            }
        }
    }
    json_out(json!({ "results": results }))
}

pub(crate) async fn permanently_delete_archived_task(
    service: &WitCodeTaskService,
    args: &[&Value],
) -> Result<Outcome, Error> {
    let params = params_object(args, "permanentlyDeleteArchivedTask")?;
    let target = resolve_target_from_params(service, &params, true)?;
    let revision = required_trimmed_string(&params, "revision")?;
    let operation_id = required_trimmed_string(&params, "operationId")?;
    let workspace_key = target.workspace_key();
    let reserved = {
        let mut tasks = lock_unpoisoned(&service.inner.tasks);
        tasks.reserve_permanent_deletion(&workspace_key, &target.task_id)?
    };
    if !reserved {
        return json_out(json!({
            "sessionId": target.task_id,
            "status": "blocked",
            "sessionIds": [],
            "retainedArtifacts": 0,
            "reason": "not-archived",
        }));
    }
    let port = service.project_data_port();
    let result = match port.execute_session_deletion(
        &target.task_id,
        &target.workspace_path,
        target.workspace_identity.as_deref(),
        &revision,
        &operation_id,
    ) {
        Ok(result) => result,
        Err(error) => return Err(Error::new(error.message().to_string())),
    };
    let status = result.status.clone();
    let session_ids = result.session_ids.clone();
    let value = serde_json::to_value(&result)
        .map_err(|error| Error::new(format!("serialize deletion result failed: {error}")))?;
    match status.as_str() {
        "deleted" => {
            {
                let mut tasks = lock_unpoisoned(&service.inner.tasks);
                tasks.complete_permanent_deletion(&workspace_key, &session_ids)?;
            }
            service.inner.emit_workspace_task_list_changed(
                &target.workspace_path,
                target.workspace_identity.as_deref(),
                None,
                "task_deleted",
                None,
                None,
            );
        }
        "blocked" => {
            let mut tasks = lock_unpoisoned(&service.inner.tasks);
            tasks.release_permanent_deletion(&workspace_key, &target.task_id)?;
        }
        _ => {}
    }
    json_out(value)
}

// ---------------------------------------------------------------------------
// Snapshots, etag, refs, tool slices
// ---------------------------------------------------------------------------

async fn full_snapshot_with_options(
    service: &WitCodeTaskService,
    target: &TaskTarget,
    message_limit: Option<i64>,
    byte_budget: Option<i64>,
    tool_limit: Option<i64>,
    model: Option<&Json>,
    thought_level: Option<&str>,
) -> Result<Json, Error> {
    if model.is_none() && thought_level.is_none() {
        return service
            .inner
            .get_task_snapshot_internal(target, message_limit, byte_budget, tool_limit, None)
            .await;
    }
    match service
        .inner
        .resume_snapshot_for(target, model, thought_level)
        .await
    {
        Ok(session_snapshot) => {
            let indexed_meta = service
                .inner
                .sync_snapshot_to_index(&session_snapshot, None)?;
            let mut snapshot = service.inner.build_session_task_snapshot(
                target,
                &session_snapshot,
                &indexed_meta,
            )?;
            service.inner.apply_snapshot_limits(
                target,
                &mut snapshot,
                message_limit,
                byte_budget,
                tool_limit,
            )?;
            Ok(snapshot)
        }
        Err(error) if Inner::is_session_missing_error(&error) => {
            if let Some(legacy) = service.inner.read_legacy_snapshot(target) {
                let mut snapshot = service.inner.build_legacy_task_snapshot(target, legacy)?;
                service.inner.apply_snapshot_limits(
                    target,
                    &mut snapshot,
                    message_limit,
                    byte_budget,
                    tool_limit,
                )?;
                return Ok(snapshot);
            }
            Err(error)
        }
        Err(error) => Err(error),
    }
}

struct SnapshotQuery {
    target: TaskTarget,
    message_limit: Option<i64>,
    byte_budget: Option<i64>,
    tool_limit: Option<i64>,
    model: Option<Json>,
    thought_level: Option<String>,
}

fn parse_snapshot_query(
    service: &WitCodeTaskService,
    params: &Map<String, Json>,
) -> Result<SnapshotQuery, Error> {
    let target = resolve_target_from_params(service, params, true)?;
    let message_limit = optional_i64(params, "messageLimit")?;
    let byte_budget = optional_i64(params, "byteBudget")?;
    let tool_limit = optional_i64(params, "toolLimit")?;
    let model = WitCodeTaskService::parse_model_selection_from_params(params)?;
    let thought_level = optional_trimmed_string(params, "thoughtLevel")?;
    Ok(SnapshotQuery {
        target,
        message_limit,
        byte_budget,
        tool_limit,
        model,
        thought_level,
    })
}

pub(crate) async fn get_task_snapshot(
    service: &WitCodeTaskService,
    args: &[&Value],
) -> Result<Outcome, Error> {
    let params = params_object(args, "getTaskSnapshot")?;
    let query = parse_snapshot_query(service, &params)?;
    let snapshot = full_snapshot_with_options(
        service,
        &query.target,
        query.message_limit,
        query.byte_budget,
        query.tool_limit,
        query.model.as_ref(),
        query.thought_level.as_deref(),
    )
    .await?;
    json_out(snapshot)
}

pub(crate) async fn get_task_snapshot_with_etag(
    service: &WitCodeTaskService,
    args: &[&Value],
) -> Result<Outcome, Error> {
    let params = params_object(args, "getTaskSnapshotWithEtag")?;
    let if_none_match = optional_trimmed_string(&params, "ifNoneMatch")?;
    let query = parse_snapshot_query(service, &params)?;
    let snapshot = full_snapshot_with_options(
        service,
        &query.target,
        query.message_limit,
        query.byte_budget,
        query.tool_limit,
        query.model.as_ref(),
        query.thought_level.as_deref(),
    )
    .await?;
    let serialized = serde_json::to_string(&snapshot)
        .map_err(|error| Error::new(format!("serialize snapshot failed: {error}")))?;
    let etag = sha256_hex(serialized.as_bytes());
    if if_none_match.as_deref() == Some(etag.as_str()) {
        return json_out(json!({
            "snapshot": Json::Null,
            "etag": etag,
            "notModified": true,
        }));
    }
    json_out(json!({
        "snapshot": snapshot,
        "etag": etag,
    }))
}

fn parse_body_ref_id(task_id: &str, ref_id: &str) -> Option<(usize, String)> {
    let prefix = format!("body-{task_id}-");
    let rest = ref_id.strip_prefix(&prefix)?;
    let (index_text, field) = rest.rsplit_once('-')?;
    if field != "content" && field != "thought" {
        return None;
    }
    let index = index_text.parse::<usize>().ok()?;
    Some((index, field.to_string()))
}

fn parse_tool_ref_id(task_id: &str, ref_id: &str) -> Option<(usize, usize, String)> {
    let prefix = format!("tool-{task_id}-");
    let rest = ref_id.strip_prefix(&prefix)?;
    let mut parts = rest.rsplitn(3, '-');
    let field = parts.next()?.to_string();
    if !["input", "output", "error", "raw"].contains(&field.as_str()) {
        return None;
    }
    let tool_index = parts.next()?.parse::<usize>().ok()?;
    let message_index = parts.next()?.parse::<usize>().ok()?;
    Some((message_index, tool_index, field))
}

pub(crate) async fn get_task_snapshot_body(
    service: &WitCodeTaskService,
    args: &[&Value],
) -> Result<Outcome, Error> {
    let params = params_object(args, "getTaskSnapshotBody")?;
    let target = resolve_target_from_params(service, &params, false)?;
    let ref_id = required_trimmed_string(&params, "refId")?;
    let task_id = target.task_id.clone();
    let stored = {
        let state = lock_unpoisoned(&service.inner.state);
        state.refs.get(&ref_id).cloned()
    };
    if let Some(stored) = stored {
        let matches_task = stored
            .get("taskId")
            .and_then(Json::as_str)
            .map(|value| value == task_id.as_str())
            .unwrap_or(true);
        let is_body = stored.get("kind").is_none();
        if matches_task && is_body {
            if let (Some(field), Some(content), Some(hash), Some(full_bytes)) = (
                stored.get("field").cloned(),
                stored.get("content").cloned(),
                stored.get("hash").cloned(),
                stored.get("fullBytes").cloned(),
            ) {
                return json_out(json!({
                    "refId": ref_id,
                    "field": field,
                    "content": content,
                    "hash": hash,
                    "fullBytes": full_bytes,
                }));
            }
        }
    }
    let Some((message_index, field)) = parse_body_ref_id(&task_id, &ref_id) else {
        return json_out(Json::Null);
    };
    let messages = {
        let aux = lock_unpoisoned(&service.inner.aux);
        aux.read_persisted_messages(&task_id)?
    };
    let Some(content) = messages
        .get(message_index)
        .and_then(|message| message.get(&field))
        .and_then(Json::as_str)
        .map(str::to_string)
    else {
        return json_out(Json::Null);
    };
    let hash = sha256_hex(content.as_bytes());
    let full_bytes = content.len();
    json_out(json!({
        "refId": ref_id,
        "field": field,
        "content": content,
        "hash": hash,
        "fullBytes": full_bytes,
    }))
}

pub(crate) async fn get_task_snapshot_ref(
    service: &WitCodeTaskService,
    args: &[&Value],
) -> Result<Outcome, Error> {
    let params = params_object(args, "getTaskSnapshotRef")?;
    let target = resolve_target_from_params(service, &params, false)?;
    let ref_id = required_trimmed_string(&params, "refId")?;
    let task_id = target.task_id.clone();
    let stored = {
        let state = lock_unpoisoned(&service.inner.state);
        state.refs.get(&ref_id).cloned()
    };
    if let Some(stored) = stored {
        let matches_task = stored
            .get("taskId")
            .and_then(Json::as_str)
            .map(|value| value == task_id.as_str())
            .unwrap_or(true);
        let kind = stored
            .get("kind")
            .and_then(Json::as_str)
            .unwrap_or("tool_field");
        if matches_task && (kind == "tool_field" || kind == "file_change_field") {
            if let (Some(field), Some(content), Some(hash), Some(full_bytes)) = (
                stored.get("field").cloned(),
                stored.get("content").cloned(),
                stored.get("hash").cloned(),
                stored.get("fullBytes").cloned(),
            ) {
                return json_out(json!({
                    "kind": kind,
                    "refId": ref_id,
                    "field": field,
                    "content": content,
                    "hash": hash,
                    "fullBytes": full_bytes,
                }));
            }
        }
    }
    let Some((message_index, tool_index, field)) = parse_tool_ref_id(&task_id, &ref_id) else {
        return json_out(Json::Null);
    };
    let messages = {
        let aux = lock_unpoisoned(&service.inner.aux);
        aux.read_persisted_messages(&task_id)?
    };
    let Some(content) = messages
        .get(message_index)
        .and_then(|message| message.get("tools"))
        .and_then(Json::as_array)
        .and_then(|tools| tools.get(tool_index))
        .and_then(|tool| tool.get(&field))
        .cloned()
    else {
        return json_out(Json::Null);
    };
    let serialized = serde_json::to_string(&content).unwrap_or_default();
    let hash = sha256_hex(serialized.as_bytes());
    let full_bytes = serialized.len();
    json_out(json!({
        "kind": "tool_field",
        "refId": ref_id,
        "field": field,
        "content": content,
        "hash": hash,
        "fullBytes": full_bytes,
    }))
}

pub(crate) async fn get_task_snapshot_tool_calls_slice(
    service: &WitCodeTaskService,
    args: &[&Value],
) -> Result<Outcome, Error> {
    let params = params_object(args, "getTaskSnapshotToolCallsSlice")?;
    let target = resolve_target_from_params(service, &params, false)?;
    let message_index = required_i64(&params, "messageIndex")?;
    let start_tool_index = required_i64(&params, "startToolIndex")?;
    let limit = required_i64(&params, "limit")?;
    if message_index < 0 || start_tool_index < 0 || limit <= 0 {
        return Err(invalid_params(
            "messageIndex and startToolIndex must be >= 0 and limit must be > 0",
        ));
    }
    let messages = {
        let aux = lock_unpoisoned(&service.inner.aux);
        aux.read_persisted_messages(&target.task_id)?
    };
    let Some(message) = messages.get(message_index as usize) else {
        return json_out(Json::Null);
    };
    let Some(tools) = message.get("tools").and_then(Json::as_array) else {
        return json_out(Json::Null);
    };
    let total_tools = tools.len();
    let start = start_tool_index as usize;
    if start >= total_tools {
        return json_out(Json::Null);
    }
    let end = start.saturating_add(limit as usize).min(total_tools);
    let sliced: Vec<Json> = tools[start..end].to_vec();
    json_out(json!({
        "taskId": target.task_id,
        "messageIndex": message_index,
        "totalTools": total_tools,
        "startToolIndex": start_tool_index,
        "endToolIndexExclusive": end,
        "tools": sliced,
    }))
}
