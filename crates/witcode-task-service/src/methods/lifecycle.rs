//! Task lifecycle, session configuration, goal/compact and binding methods.

use std::path::PathBuf;

use serde_json::{json, Map, Value as Json};
use witcode_agent::provider::{ModelRequest, ProviderCallContext};
use witcode_agent::runtime::ContextStore;
use witcode_agent::types::ModelInputMessage;
use witcode_rpc::{Error, Value};
use witcode_storage::paths::DATA_ROOT_DIR_NAME;

use crate::methods::{
    emit_task_list_changed, json_out, optional_params_object, params_object,
    resolve_target_from_params, task_id_param, void_out, workspace_identity_param, workspace_scope,
    Outcome,
};
use crate::service::{lock_unpoisoned, Inner, TaskTarget, WitCodeTaskService};
use crate::trajectory::read_model_trajectory;
use crate::wire::{
    builtin_slash_commands, default_workspace_config_options, invalid_params, optional_bool,
    optional_i64, optional_string_array, optional_string_value, optional_trimmed_string,
    parse_model_picker_value, required_i64, required_trimmed_string, selection_model_id,
    selection_provider_id, selection_reasoning_level, settings_to_config_options,
    to_witcode_session_mode,
};

pub(crate) async fn initialize(
    _service: &WitCodeTaskService,
    args: &[&Value],
) -> Result<Outcome, Error> {
    let params = params_object(args, "initialize")?;
    let _ = required_trimmed_string(&params, "workspacePath")?;
    json_out(json!({
        "available": true,
        "version": "WitCode Protocol/1",
    }))
}

pub(crate) async fn check_codex_connectivity(
    _service: &WitCodeTaskService,
    args: &[&Value],
) -> Result<Outcome, Error> {
    let _ = optional_params_object(args, "checkCodexConnectivity")?;
    json_out(json!({
        "target": "witcode-agent",
        "reachable": true,
    }))
}

pub(crate) async fn release_workspace_preparation(
    service: &WitCodeTaskService,
    args: &[&Value],
) -> Result<Outcome, Error> {
    let params = params_object(args, "releaseWorkspacePreparation")?;
    let (_path, key, _identity) = workspace_scope(&params)?;
    let _ = lock_unpoisoned(&service.inner.state)
        .prepared_workspaces
        .remove(&key);
    void_out()
}

pub(crate) async fn get_workspace_provider_config_file(
    service: &WitCodeTaskService,
    args: &[&Value],
) -> Result<Outcome, Error> {
    let params = params_object(args, "getWorkspaceProviderConfigFile")?;
    let _ = required_trimmed_string(&params, "workspacePath")?;
    let provider =
        optional_trimmed_string(&params, "provider")?.unwrap_or_else(|| "glm".to_string());
    if provider != "glm" {
        return Err(invalid_params(format!("Unsupported provider: {provider}")));
    }
    let path = service.inner.paths.provider_config_file();
    let exists = path.exists();
    json_out(json!({
        "provider": provider,
        "path": path.to_string_lossy(),
        "exists": exists,
    }))
}

pub(crate) async fn get_task_native_session_log_file(
    service: &WitCodeTaskService,
    args: &[&Value],
) -> Result<Outcome, Error> {
    let params = params_object(args, "getTaskNativeSessionLogFile")?;
    let _ = resolve_target_from_params(service, &params, true)?;
    let log_dir = std::env::var("WITCODE_LOG_DIR")
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            service
                .inner
                .paths
                .os_home_dir()
                .join(DATA_ROOT_DIR_NAME)
                .join("cli")
                .join("log")
        });
    let date = chrono::Local::now().format("%Y-%m-%d").to_string();
    let path = log_dir.join(format!("witcode-{date}.jsonl"));
    let exists = path.exists();
    json_out(json!({
        "provider": "glm",
        "path": path.to_string_lossy(),
        "exists": exists,
    }))
}

pub(crate) async fn get_task_session_file_path(
    service: &WitCodeTaskService,
    args: &[&Value],
) -> Result<Outcome, Error> {
    let params = params_object(args, "getTaskSessionFilePath")?;
    let target = resolve_target_from_params(service, &params, true)?;
    let workspace_key = target.workspace_key();
    let deleted = lock_unpoisoned(&service.inner.tasks)
        .task_is_deleted(&workspace_key, &target.task_id)
        .unwrap_or(false);
    let normal_path = service.inner.legacy_snapshot_file_path(&target, false);
    let deleted_path = service.inner.legacy_snapshot_file_path(&target, true);
    let use_deleted = deleted || (!normal_path.exists() && deleted_path.exists());
    let path = if use_deleted {
        deleted_path
    } else {
        normal_path
    };
    let exists = path.exists();
    json_out(json!({
        "path": path.to_string_lossy(),
        "exists": exists,
    }))
}

pub(crate) async fn get_model_trajectory(
    service: &WitCodeTaskService,
    args: &[&Value],
) -> Result<Outcome, Error> {
    let params = params_object(args, "getModelTrajectory")?;
    let task_id = task_id_param(&params)?;
    let limit = optional_i64(&params, "limit")?;
    let dirs = service
        .inner
        .model_io_dirs
        .clone()
        .unwrap_or_else(|| crate::trajectory::resolve_model_io_dirs(&service.inner.paths));
    let trajectory = read_model_trajectory(&dirs, &task_id, limit.map(|value| value as f64));
    json_out(trajectory)
}

pub(crate) async fn get_task_token_usage(
    service: &WitCodeTaskService,
    args: &[&Value],
) -> Result<Outcome, Error> {
    let params = params_object(args, "getTaskTokenUsage")?;
    let target = resolve_target_from_params(service, &params, true)?;
    let (mut usage, details) = {
        let aux = lock_unpoisoned(&service.inner.aux);
        let usage = aux.aggregate_model_usage(&target.task_id)?;
        let details = aux.session_usage_details(&target.task_id)?;
        (usage, details)
    };
    let context_window = resolve_context_window(service, &details).await;
    if let Some(object) = usage.as_object_mut() {
        if let Ok(details_value) = serde_json::to_value(&details) {
            object.insert("details".to_string(), details_value);
        }
        object.insert(
            "contextWindow".to_string(),
            context_window.map(Json::from).unwrap_or(Json::Null),
        );
    }
    json_out(usage)
}

fn model_context_window_from_config(config: &Map<String, Json>) -> Option<u64> {
    config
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
}

/// Resolves the current model's context window from the host provider
/// catalog (the `contextWindow` property of the resolved model config).
/// Returns `None` when the host runtime is absent or the model is unknown;
/// the UI then falls back to its own configured/default window.
async fn resolve_context_window(
    service: &WitCodeTaskService,
    details: &witcode_storage::sqlite::usage_store::UsageDetails,
) -> Option<u64> {
    let host = service.inner._host_services.as_ref()?;
    let latest_model = details.latest_model.as_ref()?;
    let model_id = latest_model.model_id.trim();
    if model_id.is_empty() || model_id == "unknown" {
        return None;
    }
    let provider_id = latest_model.provider_id.trim();
    let snapshot = match host.provider_runtime.current_snapshot() {
        Some(snapshot) => Some(snapshot),
        None => host.provider_runtime.ensure_started().await.ok(),
    }?;
    let mut fallback: Option<u64> = None;
    for provider in &snapshot.resolution.resolved_providers {
        for model in &provider.models {
            if model.model_id != model_id {
                continue;
            }
            let Some(window) = model_context_window_from_config(&model.config) else {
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

pub(crate) async fn get_task_config_options(
    service: &WitCodeTaskService,
    args: &[&Value],
) -> Result<Outcome, Error> {
    let params = params_object(args, "getTaskConfigOptions")?;
    let task_id = task_id_param(&params)?;
    let target = service.inner.resolve_target(&task_id, None, None)?;
    match service.inner.resume_snapshot_for(&target, None, None).await {
        Ok(snapshot) => {
            let settings = snapshot
                .get("settings")
                .cloned()
                .unwrap_or_else(|| json!({}));
            json_out(settings_to_config_options(&settings))
        }
        Err(error) if Inner::is_session_missing_error(&error) => {
            if let Some(legacy) = service.inner.read_legacy_snapshot(&target) {
                let snapshot = service.inner.build_legacy_task_snapshot(&target, legacy)?;
                if let Some(options) = snapshot
                    .get("configOptions")
                    .filter(|value| value.is_array())
                {
                    return json_out(options.clone());
                }
                return json_out(default_workspace_config_options());
            }
            Err(error)
        }
        Err(error) => Err(error),
    }
}

pub(crate) async fn get_task_model_selection(
    service: &WitCodeTaskService,
    args: &[&Value],
) -> Result<Outcome, Error> {
    let params = params_object(args, "getTaskModelSelection")?;
    let task_id = task_id_param(&params)?;
    let target = service.inner.resolve_target(&task_id, None, None)?;
    match service.inner.resume_snapshot_for(&target, None, None).await {
        Ok(snapshot) => {
            let current = snapshot
                .get("settings")
                .and_then(|settings| settings.get("model"))
                .and_then(|model| model.get("current"))
                .filter(|value| !value.is_null())
                .cloned()
                .unwrap_or(Json::Null);
            json_out(current)
        }
        Err(error) if Inner::is_session_missing_error(&error) => {
            if let Some(legacy) = service.inner.read_legacy_snapshot(&target) {
                let model = legacy
                    .get("meta")
                    .and_then(|meta| meta.get("model"))
                    .and_then(Json::as_str)
                    .map(str::trim)
                    .filter(|value| !value.is_empty());
                if let Some(model) = model {
                    if let Ok(selection) = parse_model_picker_value(model) {
                        return json_out(selection);
                    }
                }
                return json_out(Json::Null);
            }
            Err(error)
        }
        Err(error) => Err(error),
    }
}

// ---------------------------------------------------------------------------
// Session config mutations
// ---------------------------------------------------------------------------

async fn set_session_model_and_resume(
    service: &WitCodeTaskService,
    target: &TaskTarget,
    selection: &Json,
) -> Result<Json, Error> {
    let mut params = target.session_target_json();
    params.insert("model".to_string(), selection.clone());
    let params_json = Json::Object(params.clone());
    if let Err(error) = service.inner.session_service.set_model(&params_json).await {
        if Inner::is_session_missing_error(&error) {
            let _ = service.inner.resume_snapshot_for(target, None, None).await;
            service
                .inner
                .session_service
                .set_model(&params_json)
                .await?;
        } else {
            return Err(error);
        }
    }
    service
        .inner
        .resume_snapshot_for(target, Some(selection), None)
        .await
}

async fn set_session_thought_and_resume(
    service: &WitCodeTaskService,
    target: &TaskTarget,
    thought_level: &str,
) -> Result<Json, Error> {
    let mut params = target.session_target_json();
    params.insert(
        "thoughtLevel".to_string(),
        Json::String(thought_level.to_string()),
    );
    let params_json = Json::Object(params.clone());
    if let Err(error) = service
        .inner
        .session_service
        .set_thought_level(&params_json)
        .await
    {
        if Inner::is_session_missing_error(&error) {
            let _ = service.inner.resume_snapshot_for(target, None, None).await;
            service
                .inner
                .session_service
                .set_thought_level(&params_json)
                .await?;
        } else {
            return Err(error);
        }
    }
    service.inner.resume_snapshot_for(target, None, None).await
}

async fn set_session_mode_and_resume(
    service: &WitCodeTaskService,
    target: &TaskTarget,
    mode: &str,
) -> Result<Json, Error> {
    let session_mode = to_witcode_session_mode(mode);
    let mut params = target.session_target_json();
    params.insert("mode".to_string(), Json::String(session_mode.to_string()));
    let params_json = Json::Object(params.clone());
    if let Err(error) = service.inner.session_service.set_mode(&params_json).await {
        if Inner::is_session_missing_error(&error) {
            let _ = service.inner.resume_snapshot_for(target, None, None).await;
            service.inner.session_service.set_mode(&params_json).await?;
        } else {
            return Err(error);
        }
    }
    service.inner.resume_snapshot_for(target, None, None).await
}

fn snapshot_settings(snapshot: &Json) -> Json {
    snapshot
        .get("settings")
        .cloned()
        .unwrap_or_else(|| json!({}))
}

pub(crate) async fn set_mode(
    service: &WitCodeTaskService,
    args: &[&Value],
) -> Result<Outcome, Error> {
    let params = params_object(args, "setMode")?;
    let target = resolve_target_from_params(service, &params, false)?;
    let mode = required_trimmed_string(&params, "mode")?;
    let snapshot = set_session_mode_and_resume(service, &target, &mode).await?;
    let indexed_meta = service.inner.sync_snapshot_to_index(&snapshot, None)?;
    service
        .inner
        .emit_workspace_config(&target, &snapshot_settings(&snapshot));
    emit_task_list_changed(&service.inner, &indexed_meta, "task_meta_changed", None);
    void_out()
}

async fn set_model_inner(
    service: &WitCodeTaskService,
    target: &TaskTarget,
    selection: &Json,
) -> Result<Json, Error> {
    let snapshot = set_session_model_and_resume(service, target, selection).await?;
    let indexed_meta = service.inner.sync_snapshot_to_index(&snapshot, None)?;
    let config_options = settings_to_config_options(&snapshot_settings(&snapshot));
    service
        .inner
        .emit_workspace_config(target, &snapshot_settings(&snapshot));
    emit_task_list_changed(&service.inner, &indexed_meta, "task_model_changed", None);
    Ok(config_options)
}

pub(crate) async fn set_model(
    service: &WitCodeTaskService,
    args: &[&Value],
) -> Result<Outcome, Error> {
    let params = params_object(args, "setModel")?;
    let target = resolve_target_from_params(service, &params, false)?;
    let selection = WitCodeTaskService::parse_model_selection_from_params(&params)?
        .ok_or_else(|| invalid_params("modelSelection is required"))?;
    let config_options = set_model_inner(service, &target, &selection).await?;
    json_out(config_options)
}

pub(crate) async fn set_config_option(
    service: &WitCodeTaskService,
    args: &[&Value],
) -> Result<Outcome, Error> {
    let params = params_object(args, "setConfigOption")?;
    let target = resolve_target_from_params(service, &params, false)?;
    let config_id = required_trimmed_string(&params, "configId")?;
    let value = required_trimmed_string(&params, "value")?;
    match config_id.as_str() {
        "model" => {
            let selection = parse_model_picker_value(&value)?;
            let config_options = set_model_inner(service, &target, &selection).await?;
            json_out(config_options)
        }
        "mode" => {
            let snapshot = set_session_mode_and_resume(service, &target, &value).await?;
            let indexed_meta = service.inner.sync_snapshot_to_index(&snapshot, None)?;
            service
                .inner
                .emit_workspace_config(&target, &snapshot_settings(&snapshot));
            emit_task_list_changed(&service.inner, &indexed_meta, "task_meta_changed", None);
            json_out(settings_to_config_options(&snapshot_settings(&snapshot)))
        }
        "thought_level" => {
            let current = service
                .inner
                .resume_snapshot_for(&target, None, None)
                .await?;
            let model = current
                .get("settings")
                .and_then(|settings| settings.get("model"))
                .and_then(|model| model.get("current"))
                .filter(|value| !value.is_null());
            if model.is_none() {
                return Err(Error::new("请先选择模型，再设置思考档位"));
            }
            let snapshot = set_session_thought_and_resume(service, &target, &value).await?;
            let indexed_meta = service.inner.sync_snapshot_to_index(&snapshot, None)?;
            service
                .inner
                .emit_workspace_config(&target, &snapshot_settings(&snapshot));
            emit_task_list_changed(&service.inner, &indexed_meta, "task_model_changed", None);
            json_out(settings_to_config_options(&snapshot_settings(&snapshot)))
        }
        other => Err(invalid_params(format!("Unsupported configId: {other}"))),
    }
}

pub(crate) async fn set_automation_session_config(
    service: &WitCodeTaskService,
    args: &[&Value],
) -> Result<Outcome, Error> {
    let params = params_object(args, "setAutomationSessionConfig")?;
    let target = resolve_target_from_params(service, &params, false)?;
    let selection = WitCodeTaskService::parse_model_selection_from_params(&params)?
        .ok_or_else(|| invalid_params("modelSelection is required"))?;
    let thought_level = optional_trimmed_string(&params, "thoughtLevel")?;
    let mode = optional_trimmed_string(&params, "mode")?;
    let mut snapshot = set_session_model_and_resume(service, &target, &selection).await?;
    if let Some(level) = thought_level {
        snapshot = set_session_thought_and_resume(service, &target, &level).await?;
    }
    if let Some(mode) = mode {
        snapshot = set_session_mode_and_resume(service, &target, &mode).await?;
    }
    let indexed_meta = service.inner.sync_snapshot_to_index(&snapshot, None)?;
    service
        .inner
        .emit_workspace_config(&target, &snapshot_settings(&snapshot));
    emit_task_list_changed(&service.inner, &indexed_meta, "task_model_changed", None);
    json_out(settings_to_config_options(&snapshot_settings(&snapshot)))
}

// ---------------------------------------------------------------------------
// Task creation / resume / branch
// ---------------------------------------------------------------------------

fn snapshot_target(snapshot: &Json, fallback_identity: Option<&str>) -> Result<TaskTarget, Error> {
    let session = snapshot
        .get("session")
        .and_then(Json::as_object)
        .ok_or_else(|| Error::new("session snapshot is missing session info"))?;
    let task_id = session
        .get("sessionId")
        .and_then(Json::as_str)
        .ok_or_else(|| Error::new("session snapshot is missing sessionId"))?
        .to_string();
    let workspace = session
        .get("workspace")
        .and_then(Json::as_object)
        .ok_or_else(|| Error::new("session snapshot is missing workspace info"))?;
    let workspace_path = workspace
        .get("workspacePath")
        .and_then(Json::as_str)
        .ok_or_else(|| Error::new("session snapshot is missing workspacePath"))?
        .to_string();
    let workspace_identity = workspace
        .get("workspaceIdentity")
        .and_then(Json::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
        .or_else(|| fallback_identity.map(str::to_string));
    let mut target = TaskTarget::new(task_id, workspace_path, workspace_identity);
    target.trace_id = session
        .get("traceId")
        .and_then(Json::as_str)
        .map(str::to_string);
    Ok(target)
}

fn snapshot_result_with_commands(meta: &Json, snapshot: &Json) -> Json {
    let mut map = meta.as_object().cloned().unwrap_or_default();
    let commands = snapshot
        .get("slashCommands")
        .and_then(Json::as_array)
        .cloned()
        .unwrap_or_else(builtin_slash_commands);
    map.insert("initialSlashCommands".to_string(), Json::Array(commands));
    Json::Object(map)
}

fn presentation_from_params(params: &Map<String, Json>) -> Result<Map<String, Json>, Error> {
    let mut presentation = Map::new();
    if let Some(value) = optional_trimmed_string(params, "automationId")? {
        presentation.insert("cronAutomationId".to_string(), Json::String(value));
    }
    if let Some(value) = optional_trimmed_string(params, "offPeakTaskId")? {
        presentation.insert("offPeakTaskId".to_string(), Json::String(value));
    }
    if let Some(value) = optional_trimmed_string(params, "forkedFromTaskId")? {
        presentation.insert("forkedFromTaskId".to_string(), Json::String(value));
    }
    Ok(presentation)
}

pub(crate) async fn create_task(
    service: &WitCodeTaskService,
    args: &[&Value],
) -> Result<Outcome, Error> {
    let params = params_object(args, "createTask")?;
    let workspace_path = required_trimmed_string(&params, "workspacePath")?;
    let workspace_identity = workspace_identity_param(&params)?;
    if let Some(provider) = optional_trimmed_string(&params, "provider")? {
        if provider != "glm" {
            return Err(invalid_params(format!("Unsupported provider: {provider}")));
        }
    }
    let selection = WitCodeTaskService::parse_model_selection_from_params(&params)?;
    let mode = optional_trimmed_string(&params, "mode")?;
    let session_mode = to_witcode_session_mode(mode.as_deref().unwrap_or("build"));
    let additional_directories = optional_string_array(&params, "additionalDirectories")?;
    let mcp_servers = match params.get("mcpServers") {
        None | Some(Json::Null) => None,
        Some(Json::Array(items)) => Some(items.clone()),
        Some(_) => return Err(invalid_params("mcpServers must be an array")),
    };
    let defer = optional_bool(&params, "deferPersistenceUntilFirstPrompt")?.unwrap_or(false);
    let automation_id_present = params
        .get("automationId")
        .and_then(Json::as_str)
        .map(|value| !value.trim().is_empty())
        .unwrap_or(false);
    let mut session_params = Map::new();
    session_params.insert(
        "workspacePath".to_string(),
        Json::String(workspace_path.clone()),
    );
    if let Some(identity) = &workspace_identity {
        session_params.insert(
            "workspaceIdentity".to_string(),
            Json::String(identity.clone()),
        );
    }
    session_params.insert(
        "persistence".to_string(),
        Json::String(
            if defer || automation_id_present {
                "deferred"
            } else {
                "immediate"
            }
            .to_string(),
        ),
    );
    session_params.insert("mode".to_string(), Json::String(session_mode.to_string()));
    session_params.insert(
        "sessionTraceId".to_string(),
        Json::String(format!("trace-{}", uuid::Uuid::new_v4().simple())),
    );
    if let Some(selection) = &selection {
        session_params.insert("model".to_string(), selection.clone());
        if let Some(level) = selection_reasoning_level(selection) {
            session_params.insert("thoughtLevel".to_string(), Json::String(level));
        }
    }
    if let Some(dirs) = &additional_directories {
        if !dirs.is_empty() {
            session_params.insert(
                "additionalDirectories".to_string(),
                Json::Array(dirs.iter().cloned().map(Json::String).collect()),
            );
        }
    }
    if let Some(servers) = &mcp_servers {
        if !servers.is_empty() {
            session_params.insert("mcpServers".to_string(), Json::Array(servers.clone()));
        }
    }
    let snapshot = service
        .inner
        .session_service
        .create_session(&Json::Object(session_params))
        .await?;
    let mut target = snapshot_target(&snapshot, workspace_identity.as_deref())?;
    target.workspace_identity = workspace_identity.clone();
    service.inner.remember_target(&target);
    let base_meta = service.inner.sync_snapshot_to_index(&snapshot, None)?;
    let presentation = presentation_from_params(&params)?;
    let meta = if presentation.is_empty() {
        base_meta
    } else {
        service
            .inner
            .update_indexed_presentation(&target, &presentation, None)?
            .unwrap_or(base_meta)
    };
    service
        .inner
        .emit_workspace_config(&target, &snapshot_settings(&snapshot));
    emit_task_list_changed(&service.inner, &meta, "task_created", None);
    json_out(snapshot_result_with_commands(&meta, &snapshot))
}

async fn apply_resume_presentation(
    service: &WitCodeTaskService,
    target: &TaskTarget,
    meta: Json,
    params: &Map<String, Json>,
) -> Result<Json, Error> {
    let mut presentation = Map::new();
    if let Some(value) = optional_trimmed_string(params, "automationId")? {
        presentation.insert("cronAutomationId".to_string(), Json::String(value));
    }
    if let Some(value) = optional_trimmed_string(params, "offPeakTaskId")? {
        presentation.insert("offPeakTaskId".to_string(), Json::String(value));
    }
    if presentation.is_empty() {
        return Ok(meta);
    }
    Ok(service
        .inner
        .update_indexed_presentation(target, &presentation, None)?
        .unwrap_or(meta))
}

pub(crate) async fn resume_task(
    service: &WitCodeTaskService,
    args: &[&Value],
) -> Result<Outcome, Error> {
    let params = params_object(args, "resumeTask")?;
    let target = resolve_target_from_params(service, &params, true)?;
    let explicit_model = optional_trimmed_string(&params, "model")?;
    let explicit_thought = optional_trimmed_string(&params, "thoughtLevel")?;
    let existing_meta = {
        let workspace_key = target.workspace_key();
        lock_unpoisoned(&service.inner.tasks)
            .get_task_meta(&workspace_key, &target.task_id)
            .ok()
            .flatten()
    };
    let mut model_selection = match explicit_model.as_deref() {
        Some(model) => Some(parse_model_picker_value(model)?),
        None => None,
    };
    let mut thought_level = explicit_thought;
    if let Some(meta) = &existing_meta {
        if model_selection.is_none() {
            if let Some(model) = meta
                .get("model")
                .and_then(Json::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
            {
                if let Ok(selection) = parse_model_picker_value(model) {
                    model_selection = Some(selection);
                }
            }
        }
        if thought_level.is_none() {
            thought_level = meta
                .get("thoughtLevel")
                .and_then(Json::as_str)
                .map(str::to_string);
        }
    }
    let explicit_mode = optional_trimmed_string(&params, "mode")?;
    match service
        .inner
        .resume_snapshot_for(&target, model_selection.as_ref(), thought_level.as_deref())
        .await
    {
        Ok(mut snapshot) => {
            if let Some(mode) = &explicit_mode {
                snapshot = set_session_mode_and_resume(service, &target, mode).await?;
            }
            service
                .inner
                .emit_workspace_config(&target, &snapshot_settings(&snapshot));
            let base_meta = service.inner.sync_snapshot_to_index(&snapshot, None)?;
            let meta = apply_resume_presentation(service, &target, base_meta, &params).await?;
            emit_task_list_changed(&service.inner, &meta, "task_status_changed", None);
            json_out(meta)
        }
        Err(error) if Inner::is_session_missing_error(&error) => {
            let Some(legacy) = service.inner.read_legacy_snapshot(&target) else {
                return Err(error);
            };
            let mut meta = service
                .inner
                .build_legacy_task_snapshot(&target, legacy)?
                .get("meta")
                .cloned()
                .unwrap_or_else(|| json!({}));
            if let Some(object) = meta.as_object_mut() {
                if let Some(value) = optional_trimmed_string(&params, "automationId")? {
                    object.insert("cronAutomationId".to_string(), Json::String(value));
                }
                if let Some(value) = optional_trimmed_string(&params, "offPeakTaskId")? {
                    object.insert("offPeakTaskId".to_string(), Json::String(value));
                }
            }
            let workspace_key = target.workspace_key();
            let indexed = {
                let mut tasks = lock_unpoisoned(&service.inner.tasks);
                let title_source = if meta
                    .get("titleOverridden")
                    .and_then(Json::as_bool)
                    .unwrap_or(false)
                {
                    "custom"
                } else {
                    "first_input"
                };
                tasks.upsert_task_meta(&meta, title_source, None)?
            };
            service.inner.remember_indexed_task_meta(&indexed);
            emit_task_list_changed(&service.inner, &indexed, "task_status_changed", None);
            let _ = workspace_key;
            json_out(indexed)
        }
        Err(error) => Err(error),
    }
}

pub(crate) async fn branch_task_from_prompt(
    service: &WitCodeTaskService,
    args: &[&Value],
) -> Result<Outcome, Error> {
    let params = params_object(args, "branchTaskFromPrompt")?;
    let workspace_path = required_trimmed_string(&params, "workspacePath")?;
    let workspace_identity = workspace_identity_param(&params)?;
    let source_task_id = required_trimmed_string(&params, "sourceTaskId")?;
    let source_target = service.inner.resolve_target(
        &source_task_id,
        Some(&workspace_path),
        workspace_identity.as_deref(),
    )?;
    let mut selection: Option<Json> = None;
    let mut mode = "build".to_string();
    match service
        .inner
        .resume_snapshot_for(&source_target, None, None)
        .await
    {
        Ok(snapshot) => {
            if let Some(current) = snapshot
                .get("settings")
                .and_then(|settings| settings.get("model"))
                .and_then(|model| model.get("current"))
                .filter(|value| !value.is_null())
            {
                selection = Some(current.clone());
            }
            if let Some(session_mode) = snapshot
                .get("session")
                .and_then(|session| session.get("mode"))
                .and_then(Json::as_str)
            {
                mode = session_mode.to_string();
            }
        }
        Err(error) if Inner::is_session_missing_error(&error) => {
            if let Some(legacy) = service.inner.read_legacy_snapshot(&source_target) {
                if let Some(model) = legacy
                    .get("meta")
                    .and_then(|meta| meta.get("model"))
                    .and_then(Json::as_str)
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                {
                    if let Ok(parsed) = parse_model_picker_value(model) {
                        selection = Some(parsed);
                    }
                }
                if let Some(legacy_mode) = legacy
                    .get("meta")
                    .and_then(|meta| meta.get("mode"))
                    .and_then(Json::as_str)
                    .filter(|value| !value.trim().is_empty())
                {
                    mode = legacy_mode.to_string();
                }
            } else {
                return Err(error);
            }
        }
        Err(error) => return Err(error),
    }
    let mut session_params = Map::new();
    session_params.insert(
        "workspacePath".to_string(),
        Json::String(workspace_path.clone()),
    );
    if let Some(identity) = &workspace_identity {
        session_params.insert(
            "workspaceIdentity".to_string(),
            Json::String(identity.clone()),
        );
    }
    session_params.insert(
        "persistence".to_string(),
        Json::String("immediate".to_string()),
    );
    session_params.insert(
        "mode".to_string(),
        Json::String(to_witcode_session_mode(&mode).to_string()),
    );
    session_params.insert(
        "sessionTraceId".to_string(),
        Json::String(format!("trace-{}", uuid::Uuid::new_v4().simple())),
    );
    if let Some(selection) = &selection {
        session_params.insert("model".to_string(), selection.clone());
        if let Some(level) = selection_reasoning_level(selection) {
            session_params.insert("thoughtLevel".to_string(), Json::String(level));
        }
    }
    let snapshot = service
        .inner
        .session_service
        .create_session(&Json::Object(session_params))
        .await?;
    let mut target = snapshot_target(&snapshot, workspace_identity.as_deref())?;
    target.workspace_identity = workspace_identity;
    service.inner.remember_target(&target);
    let base_meta = service.inner.sync_snapshot_to_index(&snapshot, None)?;
    let mut presentation = Map::new();
    presentation.insert("forkedFromTaskId".to_string(), Json::String(source_task_id));
    let meta = service
        .inner
        .update_indexed_presentation(&target, &presentation, None)?
        .unwrap_or(base_meta);
    service
        .inner
        .emit_workspace_config(&target, &snapshot_settings(&snapshot));
    emit_task_list_changed(&service.inner, &meta, "task_created", None);
    json_out(snapshot_result_with_commands(&meta, &snapshot))
}

pub(crate) async fn restart_workspace_process(
    service: &WitCodeTaskService,
    args: &[&Value],
) -> Result<Outcome, Error> {
    let params = params_object(args, "restartWorkspaceProcess")?;
    let workspace_path = required_trimmed_string(&params, "workspacePath")?;
    let workspace_identity = workspace_identity_param(&params)?;
    let workspace_key = workspace_scope(&params)?.1;
    let resume_task_id = optional_trimmed_string(&params, "resumeTaskId")?;
    let bump_epoch = optional_bool(&params, "bumpRuntimeEpoch")?.unwrap_or(false);
    let active_targets: Vec<TaskTarget> = {
        let state = lock_unpoisoned(&service.inner.state);
        state
            .active_turns
            .values()
            .filter(|turn| turn.workspace_key == workspace_key)
            .map(|turn| {
                state
                    .targets
                    .get(&turn.task_id)
                    .cloned()
                    .unwrap_or_else(|| {
                        TaskTarget::new(
                            turn.task_id.clone(),
                            workspace_path.clone(),
                            workspace_identity.clone(),
                        )
                    })
            })
            .collect()
    };
    for target in active_targets {
        let _ = service.inner.stop_active_turn(&target, None).await;
    }
    let new_epoch = {
        let mut state = lock_unpoisoned(&service.inner.state);
        state.prepared_workspaces.remove(&workspace_key);
        let key_prefix = format!("{workspace_key}\u{0}");
        let pending_keys: Vec<String> = state
            .pending_inputs
            .keys()
            .filter(|key| key.starts_with(&key_prefix))
            .cloned()
            .collect();
        for key in pending_keys {
            state.pending_inputs.remove(&key);
        }
        if bump_epoch {
            let entry = state
                .runtime_epochs
                .entry(workspace_key.clone())
                .or_insert(0);
            *entry += 1;
            Some(*entry)
        } else {
            state.runtime_epochs.get(&workspace_key).copied()
        }
    };
    if let Some(resume_task_id) = resume_task_id {
        let target = service.inner.resolve_target(
            &resume_task_id,
            Some(&workspace_path),
            workspace_identity.as_deref(),
        )?;
        let snapshot = match service.inner.resume_snapshot_for(&target, None, None).await {
            Ok(snapshot) => snapshot,
            Err(error) if Inner::is_session_missing_error(&error) => {
                if let Some(legacy) = service.inner.read_legacy_snapshot(&target) {
                    let snapshot = service.inner.build_legacy_task_snapshot(&target, legacy)?;
                    let mut meta = snapshot.get("meta").cloned().unwrap_or_else(|| json!({}));
                    if let (Some(epoch), Some(object)) = (new_epoch, meta.as_object_mut()) {
                        object.insert("runtimeEpoch".to_string(), Json::from(epoch));
                    }
                    let indexed = {
                        let mut tasks = lock_unpoisoned(&service.inner.tasks);
                        let title_source = if meta
                            .get("titleOverridden")
                            .and_then(Json::as_bool)
                            .unwrap_or(false)
                        {
                            "custom"
                        } else {
                            "first_input"
                        };
                        tasks.upsert_task_meta(&meta, title_source, None)?
                    };
                    service.inner.remember_indexed_task_meta(&indexed);
                    emit_task_list_changed(&service.inner, &indexed, "task_status_changed", None);
                    return void_out();
                }
                return Err(error);
            }
            Err(error) => return Err(error),
        };
        let base_meta = service.inner.sync_snapshot_to_index(&snapshot, None)?;
        if let Some(epoch) = new_epoch {
            let mut presentation = Map::new();
            presentation.insert("runtimeEpoch".to_string(), Json::from(epoch));
            let meta = service
                .inner
                .update_indexed_presentation(&target, &presentation, None)?
                .unwrap_or(base_meta);
            emit_task_list_changed(&service.inner, &meta, "task_status_changed", None);
        } else {
            emit_task_list_changed(&service.inner, &base_meta, "task_status_changed", None);
        }
    }
    void_out()
}

// ---------------------------------------------------------------------------
// Compact / goal / feedback / bindings
// ---------------------------------------------------------------------------

pub(crate) async fn compact_session(
    service: &WitCodeTaskService,
    args: &[&Value],
) -> Result<Outcome, Error> {
    let params = params_object(args, "compactSession")?;
    let target = resolve_target_from_params(service, &params, false)?;
    let input_id = optional_trimmed_string(&params, "inputId")?;
    let instructions = optional_string_value(&params, "instructions")?;
    let expected_revision = optional_i64(&params, "expectedRevision")?;
    let task_key = target.task_key();
    let busy = lock_unpoisoned(&service.inner.state)
        .active_turns
        .contains_key(&task_key);
    if busy {
        let snapshot = service
            .inner
            .resume_snapshot_for(&target, None, None)
            .await?;
        let mut compact = Map::new();
        compact.insert(
            "state".to_string(),
            Json::String("already_running".to_string()),
        );
        if let Some(input_id) = &input_id {
            compact.insert("inputId".to_string(), Json::String(input_id.clone()));
        }
        return json_out(json!({
            "response": "Compaction already running",
            "snapshot": snapshot,
            "compact": Json::Object(compact),
        }));
    }
    let snapshot = service
        .inner
        .resume_snapshot_for(&target, None, None)
        .await?;
    if let Some(expected) = expected_revision {
        let current = snapshot
            .get("runtime")
            .and_then(|runtime| runtime.get("stateRevision"))
            .and_then(crate::wire::as_i64_lossy)
            .unwrap_or(0);
        if expected != current {
            return Err(Error::new(format!(
                "session revision mismatch: expected {expected}, got {current}"
            )));
        }
    }
    let persisted = {
        let aux = lock_unpoisoned(&service.inner.aux);
        aux.read_persisted_messages(&target.task_id)?
    };
    let mut transcript_lines: Vec<String> = Vec::new();
    for message in &persisted {
        let role = message.get("role").and_then(Json::as_str).unwrap_or("");
        if role != "user" && role != "assistant" {
            continue;
        }
        let content = message
            .get("content")
            .and_then(Json::as_str)
            .map(str::trim)
            .unwrap_or("");
        if content.is_empty() {
            continue;
        }
        transcript_lines.push(format!("{role}: {content}"));
    }
    if transcript_lines.is_empty() {
        return Err(Error::new("No conversation history to compact"));
    }
    let transcript = transcript_lines.join("\n\n");
    let prompt_text = format!(
        "{transcript}\n\n{}",
        witcode_agent::compact::build_compact_prompt(instructions.as_deref())
    );
    let selection = snapshot
        .get("settings")
        .and_then(|settings| settings.get("model"))
        .and_then(|model| model.get("current"))
        .filter(|value| !value.is_null())
        .cloned();
    let provider_request = witcode_host::AgentProviderRequest {
        session_id: target.task_id.clone(),
        workspace_path: PathBuf::from(&target.workspace_path),
        provider_id: selection
            .as_ref()
            .map(selection_provider_id)
            .filter(|value| !value.is_empty()),
        model_id: selection
            .as_ref()
            .map(selection_model_id)
            .filter(|value| !value.is_empty()),
    };
    let resolved = service
        .inner
        .provider_resolver
        .resolve(&provider_request)
        .await
        .map_err(|error| {
            Error::new(format!(
                "compact provider resolution failed: {}",
                error.message
            ))
        })?;
    let cancel = witcode_agent::cancel::CancelToken::new();
    let trace_id = input_id
        .clone()
        .unwrap_or_else(|| format!("compact-{}", target.task_id));
    let on_event = |_event: witcode_agent::provider::ModelStreamEvent| {};
    let ctx = ProviderCallContext {
        session_id: &target.task_id,
        turn_id: "compact",
        trace_id: &trace_id,
        cancel: &cancel,
        on_event: &on_event,
    };
    let request = ModelRequest::new(
        resolved.provider_id.clone(),
        resolved.model_id.clone(),
        vec![ModelInputMessage::user(prompt_text)],
    );
    let result = resolved
        .provider
        .stream_text(request, ctx)
        .await
        .map_err(|error| Error::new(format!("compact model call failed: {}", error.message)))?;
    let summary = witcode_agent::compact::select_compact_summary_text(
        &result.text,
        result.text_blocks.as_deref(),
    );
    let formatted = witcode_agent::compact::format_compact_summary(Some(&summary));
    if formatted.trim().is_empty() {
        return Err(Error::new("compact model returned an empty summary"));
    }
    let summary_message = witcode_agent::compact::build_compact_summary_message(
        &formatted,
        witcode_agent::compact::BuildCompactSummaryMessageOptions::default(),
    );
    let store = service.inner.agent.store();
    store
        .as_ref()
        .replace_messages(
            &target.task_id,
            vec![ModelInputMessage::user(summary_message)],
        )
        .await
        .map_err(|error| {
            Error::new(format!(
                "persist compacted history failed: {}",
                error.message
            ))
        })?;
    let indexed_meta = service.inner.sync_snapshot_to_index(&snapshot, None)?;
    emit_task_list_changed(&service.inner, &indexed_meta, "task_status_changed", None);
    service
        .inner
        .emit_task_snapshot_updated(&target, &trace_id, Some("task_status_changed"), None);
    let operation_id = format!("compact-{}", uuid::Uuid::new_v4().simple());
    let mut compact = Map::new();
    compact.insert("state".to_string(), Json::String("accepted".to_string()));
    if let Some(input_id) = &input_id {
        compact.insert("inputId".to_string(), Json::String(input_id.clone()));
    }
    compact.insert("operationId".to_string(), Json::String(operation_id));
    json_out(json!({
        "response": formatted,
        "snapshot": snapshot,
        "compact": Json::Object(compact),
    }))
}

pub(crate) async fn goal_session(
    service: &WitCodeTaskService,
    args: &[&Value],
) -> Result<Outcome, Error> {
    let params = params_object(args, "goalSession")?;
    let target = resolve_target_from_params(service, &params, false)?;
    let action = required_trimmed_string(&params, "action")?;
    let objective = optional_trimmed_string(&params, "objective")?;
    let expected_revision = optional_i64(&params, "expectedRevision")?;
    let mut snapshot = service
        .inner
        .resume_snapshot_for(&target, None, None)
        .await?;
    if let Some(expected) = expected_revision {
        let current = snapshot
            .get("runtime")
            .and_then(|runtime| runtime.get("stateRevision"))
            .and_then(crate::wire::as_i64_lossy)
            .unwrap_or(0);
        if expected != current {
            return Err(Error::new(format!(
                "session revision mismatch: expected {expected}, got {current}"
            )));
        }
    }
    let existing_goal = {
        let aux = lock_unpoisoned(&service.inner.aux);
        aux.get_goal(&target.task_id)?
    };
    let (response_text, final_goal) = match action.as_str() {
        "show" => {
            let response = match &existing_goal {
                Some(goal) => format!(
                    "Current goal ({}): {}",
                    goal.status,
                    goal.objective.clone().unwrap_or_default()
                ),
                None => "No active goal.".to_string(),
            };
            (response, existing_goal)
        }
        "set" | "replace" => {
            let objective = objective
                .filter(|value| !value.trim().is_empty())
                .ok_or_else(|| invalid_params(format!("objective is required for {action}")))?;
            let goal = {
                let aux = lock_unpoisoned(&service.inner.aux);
                aux.set_goal(&target.task_id, "active", Some(&objective))?
            };
            (
                format!(
                    "Goal {}: {objective}",
                    if action == "set" { "set" } else { "replaced" }
                ),
                Some(goal),
            )
        }
        "pause" => {
            let goal = existing_goal
                .clone()
                .ok_or_else(|| Error::new("No active goal to pause"))?;
            let goal = {
                let aux = lock_unpoisoned(&service.inner.aux);
                aux.set_goal(&target.task_id, "paused", goal.objective.as_deref())?
            };
            ("Goal paused.".to_string(), Some(goal))
        }
        "resume" => {
            let goal = existing_goal
                .clone()
                .ok_or_else(|| Error::new("No active goal to resume"))?;
            let goal = {
                let aux = lock_unpoisoned(&service.inner.aux);
                aux.set_goal(&target.task_id, "active", goal.objective.as_deref())?
            };
            ("Goal resumed.".to_string(), Some(goal))
        }
        "clear" => {
            {
                let aux = lock_unpoisoned(&service.inner.aux);
                aux.clear_goal(&target.task_id)?;
            }
            ("Goal cleared.".to_string(), None)
        }
        other => return Err(invalid_params(format!("Unsupported goal action: {other}"))),
    };
    if let Some(object) = snapshot.as_object_mut() {
        let projection = object
            .entry("projection".to_string())
            .or_insert_with(|| json!({}));
        if let Some(projection_object) = projection.as_object_mut() {
            let target_value = match &final_goal {
                Some(goal) => Inner::goal_target_json(&target.task_id, goal),
                None => Json::Null,
            };
            projection_object.insert("target".to_string(), target_value);
        }
    }
    let indexed_meta = service.inner.sync_snapshot_to_index(&snapshot, None)?;
    emit_task_list_changed(&service.inner, &indexed_meta, "task_status_changed", None);
    service.inner.emit_task_snapshot_updated(
        &target,
        &target.trace_id_or_default(),
        Some("task_status_changed"),
        None,
    );
    json_out(json!({
        "response": response_text,
        "snapshot": snapshot,
    }))
}

pub(crate) async fn set_assistant_message_feedback(
    service: &WitCodeTaskService,
    args: &[&Value],
) -> Result<Outcome, Error> {
    let params = params_object(args, "setAssistantMessageFeedback")?;
    let target = resolve_target_from_params(service, &params, true)?;
    let turn_index = required_i64(&params, "turnIndex")?;
    if turn_index < 0 {
        return Err(invalid_params("turnIndex must be a non-negative integer"));
    }
    let feedback = match params.get("feedback") {
        None | Some(Json::Null) => None,
        Some(Json::String(value)) if value == "like" || value == "dislike" => Some(value.clone()),
        Some(_) => {
            return Err(invalid_params(
                "feedback must be \"like\", \"dislike\", or null",
            ))
        }
    };
    {
        let aux = lock_unpoisoned(&service.inner.aux);
        aux.set_feedback(&target.task_id, turn_index, None, feedback.as_deref())?;
    }
    let snapshot = service
        .inner
        .get_task_snapshot_internal(&target, None, None, None, None)
        .await?;
    json_out(snapshot)
}

const SUPPORTED_BINDING_PROVIDERS: [&str; 4] = ["glm", "claude", "codex", "gemini"];

fn validate_binding_provider(provider: &str) -> Result<(), Error> {
    if SUPPORTED_BINDING_PROVIDERS.contains(&provider) {
        Ok(())
    } else {
        Err(Error::new(format!("Unsupported provider: {provider}")))
    }
}

pub(crate) async fn sync_task_session_binding(
    service: &WitCodeTaskService,
    args: &[&Value],
) -> Result<Outcome, Error> {
    let params = params_object(args, "syncTaskSessionBinding")?;
    let workspace_path = required_trimmed_string(&params, "workspacePath")?;
    let workspace_identity = workspace_identity_param(&params)?;
    let task_id = task_id_param(&params)?;
    let provider = required_trimmed_string(&params, "provider")?;
    validate_binding_provider(&provider)?;
    let validate = optional_bool(&params, "validate")?.unwrap_or(true);
    let workspace_key = service
        .inner
        .resolve_workspace_key_value(&workspace_path, workspace_identity.as_deref());
    let target = TaskTarget::new(task_id.clone(), workspace_path, workspace_identity);
    if validate {
        let meta_exists = lock_unpoisoned(&service.inner.tasks)
            .get_task_meta(&workspace_key, &task_id)
            .ok()
            .flatten()
            .is_some();
        let session_exists = if meta_exists {
            true
        } else {
            lock_unpoisoned(&service.inner.aux)
                .session_exists(&task_id)
                .unwrap_or(false)
        };
        if !session_exists && service.inner.read_legacy_snapshot(&target).is_none() {
            return Err(Error::new("task.not-found"));
        }
    }
    let existing = {
        let aux = lock_unpoisoned(&service.inner.aux);
        aux.get_binding(&task_id)?
    };
    let assistant_count = {
        let aux = lock_unpoisoned(&service.inner.aux);
        aux.assistant_message_count(&task_id).unwrap_or(0).max(0)
    };
    let updated = existing
        .as_ref()
        .map(|binding| {
            binding.provider != provider || binding.last_synced_turn_index != assistant_count
        })
        .unwrap_or(true);
    {
        let aux = lock_unpoisoned(&service.inner.aux);
        aux.upsert_binding(&task_id, &provider, assistant_count, updated, None)?;
    }
    json_out(json!({
        "provider": provider,
        "sessionId": task_id,
        "lastSyncedTurnIndex": assistant_count,
        "updated": updated,
    }))
}

pub(crate) async fn switch_agent(
    service: &WitCodeTaskService,
    args: &[&Value],
) -> Result<Outcome, Error> {
    let params = params_object(args, "switchAgent")?;
    let workspace_path = required_trimmed_string(&params, "workspacePath")?;
    let workspace_identity = workspace_identity_param(&params)?;
    let task_id = task_id_param(&params)?;
    let provider = required_trimmed_string(&params, "provider")?;
    validate_binding_provider(&provider)?;
    let target = service.inner.resolve_target(
        &task_id,
        Some(&workspace_path),
        workspace_identity.as_deref(),
    )?;
    let workspace_key = target.workspace_key();
    let existing_meta =
        lock_unpoisoned(&service.inner.tasks).get_task_meta(&workspace_key, &task_id)?;
    let Some(existing_meta) = existing_meta else {
        return Err(Error::new("task.not-found"));
    };
    let existing_binding = {
        let aux = lock_unpoisoned(&service.inner.aux);
        aux.get_binding(&task_id)?
    };
    let reused = existing_binding
        .as_ref()
        .map(|binding| binding.provider == provider)
        .unwrap_or(false);
    let last_synced = if reused {
        existing_binding
            .as_ref()
            .map(|binding| binding.last_synced_turn_index)
            .unwrap_or(0)
    } else {
        0
    };
    {
        let aux = lock_unpoisoned(&service.inner.aux);
        aux.upsert_binding(&task_id, &provider, last_synced, !reused, None)?;
    }
    let mut updated_meta = existing_meta.clone();
    if let Some(object) = updated_meta.as_object_mut() {
        object.insert("provider".to_string(), Json::String(provider.clone()));
    }
    let title_source = if existing_meta
        .get("titleOverridden")
        .and_then(Json::as_bool)
        .unwrap_or(false)
    {
        "custom"
    } else {
        "first_input"
    };
    let meta = {
        let mut tasks = lock_unpoisoned(&service.inner.tasks);
        tasks.upsert_task_meta(&updated_meta, title_source, None)?
    };
    service.inner.remember_indexed_task_meta(&meta);
    emit_task_list_changed(&service.inner, &meta, "task_meta_changed", None);
    json_out(json!({
        "meta": meta,
        "provider": provider,
        "sessionId": task_id,
        "reusedBinding": reused,
    }))
}
