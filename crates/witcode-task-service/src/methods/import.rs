//! Claude Code native session scanning and import.

use std::fs;
use std::path::Path;

use serde_json::{json, Map, Value as Json};
use witcode_rpc::{Error, Value};

use crate::claude_import::{
    build_imported_claude_task_file, build_searchable_text_from_messages,
    copy_session_file_to_workspace, default_claude_projects_roots, find_importable_session,
    normalize_path_for_comparison, parse_claude_native_session_file, scan_importable_sessions,
    write_json_file_atomic,
};
use crate::methods::{
    emit_task_list_changed, json_out, optional_params_object, params_object,
    workspace_identity_param, Outcome,
};
use crate::service::{lock_unpoisoned, TaskTarget, WitCodeTaskService};
use crate::wire::{invalid_params, optional_i64, optional_string_array, optional_trimmed_string};

fn claude_roots(service: &WitCodeTaskService) -> Vec<std::path::PathBuf> {
    service
        .inner
        .claude_projects_roots
        .clone()
        .unwrap_or_else(|| default_claude_projects_roots(&service.inner.paths))
}

pub(crate) async fn scan_importable_claude_sessions(
    service: &WitCodeTaskService,
    args: &[&Value],
) -> Result<Outcome, Error> {
    let params = optional_params_object(args, "scanImportableClaudeSessions")?;
    let workspace_path = optional_trimmed_string(&params, "workspacePath")?;
    let modified_since = optional_i64(&params, "modifiedSince")?;
    let limit = optional_i64(&params, "limit")?;
    let roots = claude_roots(service);
    let candidates =
        scan_importable_sessions(&roots, workspace_path.as_deref(), modified_since, limit);
    json_out(Json::Array(
        candidates
            .iter()
            .map(|candidate| candidate.to_json())
            .collect(),
    ))
}

fn skipped_entry(session_id: &str, reason: &str, workspace_path: Option<&str>) -> Json {
    let mut map = Map::new();
    map.insert("provider".to_string(), Json::String("claude".to_string()));
    map.insert(
        "sessionId".to_string(),
        Json::String(session_id.to_string()),
    );
    map.insert("reason".to_string(), Json::String(reason.to_string()));
    if let Some(workspace_path) = workspace_path.filter(|value| !value.is_empty()) {
        map.insert(
            "workspacePath".to_string(),
            Json::String(workspace_path.to_string()),
        );
    }
    Json::Object(map)
}

fn cleanup_created_files(paths: &[std::path::PathBuf]) {
    for path in paths {
        let _ = fs::remove_file(path);
    }
}

pub(crate) async fn import_claude_sessions(
    service: &WitCodeTaskService,
    args: &[&Value],
) -> Result<Outcome, Error> {
    let params = params_object(args, "importClaudeSessions")?;
    let requested_workspace = optional_trimmed_string(&params, "workspacePath")?;
    let requested_identity = workspace_identity_param(&params)?;
    let session_ids = optional_string_array(&params, "sessionIds")?
        .ok_or_else(|| invalid_params("sessionIds must be an array of strings"))?;
    let mut unique_ids: Vec<String> = Vec::new();
    for id in session_ids {
        let trimmed = id.trim().to_string();
        if trimmed.is_empty() {
            return Err(invalid_params(
                "sessionIds entries must be non-empty strings",
            ));
        }
        if !unique_ids.contains(&trimmed) {
            unique_ids.push(trimmed);
        }
    }
    let mut imported: Vec<Json> = Vec::new();
    let mut skipped: Vec<Json> = Vec::new();
    let mut failed: Vec<Json> = Vec::new();
    if unique_ids.is_empty() {
        return json_out(json!({
            "imported": imported,
            "skipped": skipped,
            "failed": failed,
        }));
    }
    let roots = claude_roots(service);
    for session_id in unique_ids {
        let Some(candidate) =
            find_importable_session(&roots, requested_workspace.as_deref(), &session_id)
        else {
            skipped.push(skipped_entry(
                &session_id,
                "session_not_found_or_workspace_mismatch",
                requested_workspace.as_deref(),
            ));
            continue;
        };
        let target_workspace = requested_workspace
            .clone()
            .unwrap_or_else(|| candidate.workspace_path.clone());
        if let Some(requested) = &requested_workspace {
            if normalize_path_for_comparison(&candidate.workspace_path)
                != normalize_path_for_comparison(requested)
            {
                skipped.push(skipped_entry(
                    &session_id,
                    "session_not_found_or_workspace_mismatch",
                    requested_workspace.as_deref(),
                ));
                continue;
            }
        }
        let target_identity = if requested_workspace.is_some() {
            requested_identity.clone()
        } else {
            None
        };
        if !Path::new(&candidate.workspace_path).is_dir() {
            skipped.push(skipped_entry(
                &session_id,
                "workspace_path_missing",
                Some(&candidate.workspace_path),
            ));
            continue;
        }
        let workspace_key = service
            .inner
            .resolve_workspace_key_value(&target_workspace, target_identity.as_deref());
        let already_imported = {
            let aux = lock_unpoisoned(&service.inner.aux);
            match aux.find_claude_import(&session_id, &workspace_key) {
                Ok(Some(existing_task_id)) => {
                    let exists = lock_unpoisoned(&service.inner.tasks)
                        .get_task_meta(&workspace_key, &existing_task_id)
                        .ok()
                        .flatten()
                        .is_some();
                    exists
                }
                _ => false,
            }
        };
        if already_imported {
            skipped.push(skipped_entry(
                &session_id,
                "already_imported",
                Some(&target_workspace),
            ));
            continue;
        }
        let copied = match copy_session_file_to_workspace(
            &service.inner.paths.app_config_dir(),
            &target_workspace,
            target_identity.as_deref(),
            &candidate.source_path,
        ) {
            Ok(copied) => copied,
            Err(error) => {
                failed.push(skipped_entry(&session_id, &error, Some(&target_workspace)));
                continue;
            }
        };
        let source = match parse_claude_native_session_file(
            &candidate.source_path,
            &target_workspace,
            &session_id,
        ) {
            Ok(source) => source,
            Err(error) => {
                cleanup_created_files(&copied.created_output_paths);
                failed.push(skipped_entry(&session_id, &error, Some(&target_workspace)));
                continue;
            }
        };
        let history_messages: Vec<Json> = source
            .messages
            .iter()
            .map(|message| {
                let mut map = Map::new();
                map.insert("role".to_string(), Json::String(message.role.clone()));
                map.insert("content".to_string(), Json::String(message.content.clone()));
                map.insert("timestamp".to_string(), Json::from(message.timestamp));
                Json::Object(map)
            })
            .collect();
        let mut session_params = Map::new();
        session_params.insert(
            "workspacePath".to_string(),
            Json::String(target_workspace.clone()),
        );
        if let Some(identity) = &target_identity {
            session_params.insert(
                "workspaceIdentity".to_string(),
                Json::String(identity.clone()),
            );
        }
        session_params.insert(
            "persistence".to_string(),
            Json::String("immediate".to_string()),
        );
        session_params.insert("mode".to_string(), Json::String("build".to_string()));
        session_params.insert(
            "sessionTraceId".to_string(),
            Json::String(format!("import-{}", uuid::Uuid::new_v4().simple())),
        );
        let mut imported_history = Map::new();
        imported_history.insert("source".to_string(), Json::String("claudeCode".to_string()));
        imported_history.insert("title".to_string(), Json::String(source.title.clone()));
        imported_history.insert("createdAt".to_string(), Json::from(source.created_at));
        imported_history.insert("updatedAt".to_string(), Json::from(source.updated_at));
        imported_history.insert("messages".to_string(), Json::Array(history_messages));
        session_params.insert(
            "importedHistory".to_string(),
            Json::Object(imported_history),
        );
        let snapshot = match service
            .inner
            .session_service
            .create_session(&Json::Object(session_params))
            .await
        {
            Ok(snapshot) => snapshot,
            Err(error) => {
                cleanup_created_files(&copied.created_output_paths);
                failed.push(skipped_entry(
                    &session_id,
                    &error.message().to_string(),
                    Some(&target_workspace),
                ));
                continue;
            }
        };
        let task_id = match snapshot
            .get("session")
            .and_then(|session| session.get("sessionId"))
            .and_then(Json::as_str)
            .map(str::to_string)
        {
            Some(task_id) => task_id,
            None => {
                cleanup_created_files(&copied.created_output_paths);
                failed.push(skipped_entry(
                    &session_id,
                    "imported session snapshot is missing sessionId",
                    Some(&target_workspace),
                ));
                continue;
            }
        };
        let mut target = TaskTarget::new(
            task_id.clone(),
            target_workspace.clone(),
            target_identity.clone(),
        );
        target.trace_id = snapshot
            .get("session")
            .and_then(|session| session.get("traceId"))
            .and_then(Json::as_str)
            .map(str::to_string);
        service.inner.remember_target(&target);
        let base_meta = match service.inner.sync_snapshot_to_index(&snapshot, None) {
            Ok(meta) => meta,
            Err(error) => {
                cleanup_created_files(&copied.created_output_paths);
                failed.push(skipped_entry(
                    &session_id,
                    &error.message().to_string(),
                    Some(&target_workspace),
                ));
                continue;
            }
        };
        let message_json: Vec<Json> = source
            .messages
            .iter()
            .map(|message| message.to_json())
            .collect();
        let searchable_text = build_searchable_text_from_messages(&message_json);
        let mut presentation = Map::new();
        presentation.insert(
            "migrationSource".to_string(),
            Json::String("claudeCode".to_string()),
        );
        let meta = service
            .inner
            .update_indexed_presentation(
                &target,
                &presentation,
                if searchable_text.is_empty() {
                    None
                } else {
                    Some(searchable_text.as_str())
                },
            )?
            .unwrap_or(base_meta);
        service.inner.remember_indexed_task_meta(&meta);
        let legacy_path = service.inner.legacy_snapshot_file_path(&target, false);
        let legacy_file =
            build_imported_claude_task_file(&source, &task_id, target_identity.as_deref());
        if let Err(error) = write_json_file_atomic(&legacy_path, &legacy_file) {
            cleanup_created_files(&copied.created_output_paths);
            failed.push(skipped_entry(&session_id, &error, Some(&target_workspace)));
            continue;
        }
        {
            let aux = lock_unpoisoned(&service.inner.aux);
            if let Err(error) = aux.record_claude_import(&session_id, &workspace_key, &task_id) {
                cleanup_created_files(&copied.created_output_paths);
                failed.push(skipped_entry(
                    &session_id,
                    &error.message().to_string(),
                    Some(&target_workspace),
                ));
                continue;
            }
        }
        emit_task_list_changed(&service.inner, &meta, "task_meta_changed", Some(&task_id));
        imported.push(json!({
            "provider": "claude",
            "sessionId": session_id,
            "taskId": task_id,
            "workspacePath": target_workspace,
        }));
    }
    json_out(json!({
        "imported": imported,
        "skipped": skipped,
        "failed": failed,
    }))
}
