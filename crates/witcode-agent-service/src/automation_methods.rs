//! Automation CRUD / run methods persisted in the upstream-compatible
//! `tasks-index` SQLite database (`automations` and `automation_runs` tables).
//!
//! All record reads/writes and manual-run state transitions delegate to
//! [`crate::automation_store`], which is also the backing store of the
//! tool-facing automation port. Every RPC that targets an existing automation
//! or run requires a valid `workspacePath` (+ optional `workspaceIdentity`)
//! and only operates on records owned by that workspace.

use std::sync::Arc;

use serde_json::{json, Value as Json};
use witcode_agent::cancel::CancelToken;
use witcode_rpc::{Error, Value};

use crate::automation_scheduler::{
    await_with_claim_heartbeat, build_automation_turn_request, run_automation_turn_on_service,
    AutomationTurnOutcome, ClaimHeartbeat, AUTOMATION_CLAIM_HEARTBEAT,
};
use crate::automation_store::{
    workspace_from_params, AutomationClaimOwner, AutomationCreateRequest, AutomationDeleteRequest,
    AutomationRunListRequest, AutomationStore, AutomationStoreError, AutomationUpdateRequest,
    AutomationWorkspace, SqliteAutomationStore,
};
use crate::service::WitCodeAgentService;
use crate::v4_methods::{session_workspace_ownership, SessionWorkspaceOwnership};
use crate::wire::{
    invalid_params, now_ms, ok, opt_bool, plain, req_non_empty_str, void_result, WorkspaceTarget,
};

pub(crate) async fn handle(
    service: Arc<WitCodeAgentService>,
    method: &str,
    params: Json,
) -> Result<Value, Error> {
    match method {
        "createAutomation" => create_automation(service, params).await,
        "listAutomations" => list_automations(service, params).await,
        "listAllAutomations" => list_all_automations(service).await,
        "updateAutomation" => update_automation(service, params).await,
        "deleteAutomation" => delete_automation(service, params).await,
        "setAutomationEnabled" => set_automation_enabled(service, params).await,
        "runAutomationNow" => run_automation_now(service, params).await,
        "restartAutomation" => restart_automation(service, params).await,
        "listAutomationRuns" => list_automation_runs(service, params).await,
        "deleteAutomationRun" => delete_automation_run(service, params).await,
        other => Err(crate::wire::method_not_found(other)),
    }
}

fn store_for(service: &WitCodeAgentService) -> SqliteAutomationStore {
    SqliteAutomationStore::new(service.paths.tasks_index_db_path())
}

fn workspace_target_from(workspace: &AutomationWorkspace) -> WorkspaceTarget {
    WorkspaceTarget {
        workspace_path: workspace.workspace_path.clone(),
        workspace_identity: workspace.workspace_identity.clone(),
        workspace_key: workspace.workspace_key.clone(),
    }
}

fn workspace_mismatch_error() -> Error {
    invalid_params(
        "workspacePath and workspaceIdentity do not match a known workspace; pass the pair that belongs to the same workspace",
    )
}

/// Rejects workspace path/identity pairs that contradict a workspace already
/// registered in memory or persisted in the session database (e.g. path from
/// workspace A paired with workspace B's identity). Unregistered pairs are
/// allowed so brand-new workspaces can still create automations.
fn validate_workspace_binding_consistency(
    service: &WitCodeAgentService,
    workspace: &AutomationWorkspace,
) -> Result<(), Error> {
    use crate::v4_methods::normalize_workspace_path_for_match as normalize;
    let requested_identity = workspace
        .workspace_identity
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty());
    let requested_path_norm = normalize(&workspace.workspace_path);
    {
        let state = service.lock_inner();
        for (key, (path, identity)) in &state.workspace_targets {
            let recorded_identity = identity
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty());
            let same_path = normalize(path) == requested_path_norm;
            let same_identity =
                recorded_identity.is_some() && recorded_identity == requested_identity;
            if key == &workspace.workspace_key {
                if !same_path || recorded_identity != requested_identity {
                    return Err(workspace_mismatch_error());
                }
            } else if same_path || same_identity {
                return Err(workspace_mismatch_error());
            }
        }
    }
    let conflicts = crate::session_methods::session_db_workspace_conflicts(
        &service.paths().session_db_path(),
        &workspace.workspace_path,
        workspace.workspace_identity.as_deref(),
    )
    .map_err(|error| plain(format!("workspace validation failed: {error}")))?;
    if conflicts {
        return Err(workspace_mismatch_error());
    }
    Ok(())
}

fn workspace_from_params_checked(
    service: &WitCodeAgentService,
    params: &Json,
) -> Result<AutomationWorkspace, Error> {
    let workspace = workspace_from_params(params)?;
    validate_workspace_binding_consistency(service, &workspace)?;
    Ok(workspace)
}

/// When creating a session-bound automation, `targetTaskId` must refer to a
/// session that is known to belong to the requested workspace.
fn validate_create_target_task(
    service: &WitCodeAgentService,
    workspace: &AutomationWorkspace,
    params: &Json,
) -> Result<(), Error> {
    let target_task_id = match params.get("targetTaskId") {
        None | Some(Json::Null) => return Ok(()),
        Some(Json::String(value)) if !value.trim().is_empty() => value.trim(),
        Some(Json::String(_)) => {
            return Err(invalid_params("targetTaskId must be a non-empty string"))
        }
        Some(_) => return Err(invalid_params("targetTaskId must be a string")),
    };
    let target = workspace_target_from(workspace);
    match session_workspace_ownership(service, &target, target_task_id) {
        SessionWorkspaceOwnership::Owned => Ok(()),
        SessionWorkspaceOwnership::Conflict => Err(AutomationStoreError::permission_denied(
            "targetTaskId belongs to a different workspace",
        )
        .into_rpc_error()),
        SessionWorkspaceOwnership::Unknown => Err(AutomationStoreError::permission_denied(
            "targetTaskId is not a known session in this workspace",
        )
        .into_rpc_error()),
    }
}

// ── handlers ───────────────────────────────────────────────────────────────

async fn list_automations(service: Arc<WitCodeAgentService>, params: Json) -> Result<Value, Error> {
    let workspace = workspace_from_params_checked(&service, &params)?;
    let rows = store_for(&service)
        .list(&workspace)
        .map_err(AutomationStoreError::into_rpc_error)?;
    ok(Json::Array(rows))
}

async fn list_all_automations(service: Arc<WitCodeAgentService>) -> Result<Value, Error> {
    let rows = store_for(&service)
        .list_all()
        .map_err(AutomationStoreError::into_rpc_error)?;
    ok(Json::Array(rows))
}

async fn create_automation(
    service: Arc<WitCodeAgentService>,
    params: Json,
) -> Result<Value, Error> {
    let workspace = workspace_from_params_checked(&service, &params)?;
    validate_create_target_task(&service, &workspace, &params)?;
    let created = store_for(&service)
        .create(&AutomationCreateRequest::new(workspace, params))
        .map_err(AutomationStoreError::into_rpc_error)?;
    ok(created)
}

async fn update_automation(
    service: Arc<WitCodeAgentService>,
    params: Json,
) -> Result<Value, Error> {
    let automation_id = req_non_empty_str(&params, "automationId")?.to_string();
    let workspace = workspace_from_params_checked(&service, &params)?;
    let updated = store_for(&service)
        .update(&AutomationUpdateRequest::new(
            workspace,
            automation_id,
            params,
        ))
        .map_err(AutomationStoreError::into_rpc_error)?;
    ok(updated)
}

async fn delete_automation(
    service: Arc<WitCodeAgentService>,
    params: Json,
) -> Result<Value, Error> {
    let automation_id = req_non_empty_str(&params, "automationId")?.to_string();
    let workspace = workspace_from_params_checked(&service, &params)?;
    let removed = store_for(&service)
        .delete(&AutomationDeleteRequest::in_workspace(
            workspace,
            automation_id.clone(),
        ))
        .map_err(AutomationStoreError::into_rpc_error)?;
    if !removed {
        return Err(plain(format!("Automation not found: {automation_id}")));
    }
    let cancelled = service.cancel_automation_turns(&automation_id);
    if cancelled > 0 {
        tracing::info!(
            automation_id = %automation_id,
            cancelled,
            "cancelled in-flight automation turns after delete"
        );
    }
    void_result()
}

async fn set_automation_enabled(
    service: Arc<WitCodeAgentService>,
    params: Json,
) -> Result<Value, Error> {
    let automation_id = req_non_empty_str(&params, "automationId")?.to_string();
    let enabled =
        opt_bool(&params, "enabled").ok_or_else(|| invalid_params("enabled must be a boolean"))?;
    let workspace = workspace_from_params_checked(&service, &params)?;
    store_for(&service)
        .set_enabled(&workspace, &automation_id, enabled)
        .map_err(AutomationStoreError::into_rpc_error)?;
    if !enabled {
        let cancelled = service.cancel_automation_turns(&automation_id);
        if cancelled > 0 {
            tracing::info!(
                automation_id = %automation_id,
                cancelled,
                "cancelled in-flight automation turns after disable"
            );
        }
    }
    void_result()
}

async fn restart_automation(
    service: Arc<WitCodeAgentService>,
    params: Json,
) -> Result<Value, Error> {
    let automation_id = req_non_empty_str(&params, "automationId")?.to_string();
    let workspace = workspace_from_params_checked(&service, &params)?;
    store_for(&service)
        .restart(&workspace, &automation_id)
        .map_err(AutomationStoreError::into_rpc_error)?;
    let cancelled = service.cancel_automation_turns(&automation_id);
    if cancelled > 0 {
        tracing::info!(
            automation_id = %automation_id,
            cancelled,
            "cancelled in-flight automation turns after restart"
        );
    }
    void_result()
}

async fn list_automation_runs(
    service: Arc<WitCodeAgentService>,
    params: Json,
) -> Result<Value, Error> {
    let automation_id = req_non_empty_str(&params, "automationId")?.to_string();
    let workspace = workspace_from_params_checked(&service, &params)?;
    let rows = store_for(&service)
        .list_runs(&AutomationRunListRequest::in_workspace(
            workspace,
            automation_id,
        ))
        .map_err(AutomationStoreError::into_rpc_error)?;
    ok(Json::Array(rows))
}

async fn delete_automation_run(
    service: Arc<WitCodeAgentService>,
    params: Json,
) -> Result<Value, Error> {
    let run_id = req_non_empty_str(&params, "runId")?.to_string();
    let workspace = workspace_from_params_checked(&service, &params)?;
    let removed = store_for(&service)
        .delete_run(&workspace, &run_id)
        .map_err(AutomationStoreError::into_rpc_error)?;
    if !removed {
        return Err(plain(format!("Automation run not found: {run_id}")));
    }
    void_result()
}

async fn run_automation_now(
    service: Arc<WitCodeAgentService>,
    params: Json,
) -> Result<Value, Error> {
    let automation_id = req_non_empty_str(&params, "automationId")?.to_string();
    let workspace = workspace_from_params_checked(&service, &params)?;
    let store: Arc<dyn AutomationStore> = Arc::new(store_for(&service));
    let now = now_ms();
    let run_id = format!("{automation_id}:manual:{}", uuid::Uuid::new_v4());
    let fresh_session_id = format!("sess_{}", uuid::Uuid::new_v4().simple());

    // Single-flight claim + manual run insert + cosmetic counters (run_count,
    // last_run_at) happen in one `BEGIN IMMEDIATE` transaction. The schedule
    // plan (`next_run_at`, `lifecycle_status`, `enabled`) is intentionally not
    // mutated by manual runs (upstream `claimManualRun`/`releaseManualClaim`).
    let Some(automation) = store
        .begin_manual_run(&workspace, &automation_id, &run_id, &fresh_session_id, now)
        .map_err(AutomationStoreError::into_rpc_error)?
    else {
        return ok(json!({"status": "duplicate"}));
    };

    // The claim resumes the bound session (`targetTaskId`) when present, else
    // uses the freshly generated session id.
    let session_id = automation
        .get("targetTaskId")
        .and_then(Json::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| fresh_session_id.clone());

    let service_for_task = Arc::clone(&service);
    let store_for_task = Arc::clone(&store);
    let workspace_for_task = workspace.clone();
    let session_for_task = session_id.clone();
    let automation_for_task = automation_id.clone();
    let run_for_task = run_id.clone();
    if let Ok(handle) = tokio::runtime::Handle::try_current() {
        handle.spawn(async move {
            // Shares request building (automation_id + automation_turn=true),
            // claim ownership verification, claim heartbeat, conflict-safe
            // workspace mapping, and structured outcome mapping with the
            // scheduled dispatcher.
            let cancel = CancelToken::new();
            let request = build_automation_turn_request(
                &automation,
                &automation_for_task,
                &workspace_for_task,
                &session_for_task,
                None,
            )
            .with_cancel(cancel.clone());
            let owner = AutomationClaimOwner::Manual {
                run_id: run_for_task.clone(),
            };
            let clock: Arc<dyn Fn() -> i64 + Send + Sync> = Arc::new(now_ms);
            let outcome = await_with_claim_heartbeat(
                ClaimHeartbeat {
                    store: &store_for_task,
                    workspace: &workspace_for_task,
                    automation_id: &automation_for_task,
                    owner: &owner,
                    cancel_on_loss: Some(&cancel),
                    interval: AUTOMATION_CLAIM_HEARTBEAT,
                    clock: clock.as_ref(),
                },
                run_automation_turn_on_service(
                    &service_for_task,
                    &workspace_for_task,
                    request,
                    &run_for_task,
                    &owner,
                ),
            )
            .await;
            let (status, error) = match &outcome {
                AutomationTurnOutcome::Succeeded => ("succeeded", None),
                AutomationTurnOutcome::Cancelled(message) => ("stopped", Some(message.as_str())),
                AutomationTurnOutcome::Failed(message)
                | AutomationTurnOutcome::Unavailable(message) => ("failed", Some(message.as_str())),
            };
            if let Err(settle_error) = store_for_task.finish_manual_run(
                &workspace_for_task,
                &automation_for_task,
                &run_for_task,
                &session_for_task,
                status,
                error,
            ) {
                tracing::warn!(
                    automation_id = %automation_for_task,
                    run_id = %run_for_task,
                    error = %settle_error.message(),
                    "failed to settle manual automation run"
                );
            }
        });
    } else if let Err(error) = store.finish_manual_run(
        &workspace,
        &automation_id,
        &run_id,
        &session_id,
        "failed",
        Some("no async runtime available"),
    ) {
        tracing::warn!(
            automation_id = %automation_id,
            run_id = %run_id,
            error = %error.message(),
            "failed to record manual automation run without an async runtime"
        );
    }
    ok(json!({"status": "queued"}))
}
