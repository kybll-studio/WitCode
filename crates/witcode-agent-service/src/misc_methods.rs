//! Miscellaneous + storage / session-data methods.
//!
//! The storage methods map upstream's CLI storage lifecycle (`startup/storageState`)
//! and session-data management (measure / purge / permanent deletion) onto the
//! native session database and managed data directories.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use rusqlite::{Connection, OpenFlags};
use serde_json::{json, Map, Value as Json};
use witcode_provider::{
    ApiType, ChatRequest, ModelConfig, ModelInputMessage, ModelOptions, ModelSelection,
    ProviderClient, StreamEvent,
};
use witcode_rpc::{Error, Value};

use crate::service::WitCodeAgentService;
use crate::session_methods::session_target_params;
use crate::wire::{
    invalid_params, method_not_found, ok, opt_str, plain, req_non_empty_str, sha256_hex_text,
    void_result, WorkspaceTarget,
};

const SESSION_FILE_DIRS: [&str; 4] = ["artifacts", "exec", "agents", "sessions"];
const MODEL_IO_DIRS: [&str; 2] = ["debug", "rollout"];
const SESSION_ROW_TABLES: [&str; 6] = [
    "message",
    "part",
    "todo",
    "session_creation_commands",
    "workflow_event",
    "dwf_event",
];

// ── dispatch ────────────────────────────────────────────────────────────────

pub(crate) async fn handle_storage(
    service: Arc<WitCodeAgentService>,
    method: &str,
    params: Json,
) -> Result<Value, Error> {
    match method {
        "getStorageStartupState" => get_storage_startup_state(&service, &params),
        "prepareStorage" => prepare_storage(&service, &params).await,
        "previewSessionDeletion" => preview_session_deletion(&service, &params),
        "previewSessionDeletions" => preview_session_deletions(&service, &params),
        "executeSessionDeletion" => execute_session_deletion(&service, &params).await,
        "purgeSessionData" => purge_session_data(&service, &params).await,
        "measureSessionData" => measure_session_data(&service, &params),
        "releaseSessionsUnderDirectory" => {
            release_sessions_under_directory(&service, &params).await
        }
        other => Err(method_not_found(other)),
    }
}

pub(crate) async fn handle_misc(
    service: Arc<WitCodeAgentService>,
    method: &str,
    params: Json,
) -> Result<Value, Error> {
    match method {
        "generateWorkspaceText" => generate_workspace_text(&service, &params).await,
        "supportsWorktreeCwd"
        | "supportsExtensionInputSource"
        | "supportsConversationQuoteComment" => {
            let _target = service.workspace_target(&params)?;
            ok(json!(false))
        }
        "hasActiveCuaOperationTurn" => ok(json!(false)),
        "collectLocalRuntimeChildProcesses" => ok(json!([])),
        "syncAppRuntimePreferences" => {
            service.lock_inner().app_preferences = Some(params);
            void_result()
        }
        "syncDynamicWorkflowUserMode" => {
            let mode = opt_str(&params, "mode");
            service.lock_inner().dynamic_workflow_mode = mode;
            void_result()
        }
        other => Err(method_not_found(other)),
    }
}

// ── storage startup state ───────────────────────────────────────────────────

fn storage_state_payload(attempt_id: &str, sequence: u64, phase: &str, elapsed_ms: i64) -> Json {
    json!({
        "schemaVersion": 1,
        "attemptId": attempt_id,
        "sequence": sequence,
        "databaseId": "session-primary",
        "databaseKind": "session",
        "phase": phase,
        "elapsedMs": elapsed_ms.max(0),
    })
}

fn get_storage_startup_state(service: &WitCodeAgentService, params: &Json) -> Result<Value, Error> {
    let target = service.workspace_target(params)?;
    let snapshot = {
        let inner = service.lock_inner();
        inner
            .storage_states
            .get(&target.workspace_key)
            .map(|entry| {
                json!({
                    "generation": entry.generation,
                    "state": entry.state,
                })
            })
    };
    Ok(Value::from(snapshot.unwrap_or(Json::Null)))
}

async fn prepare_storage(
    service: &Arc<WitCodeAgentService>,
    params: &Json,
) -> Result<Value, Error> {
    let target = service.workspace_target(params)?;
    let attempt_id = format!("prepare-{}", uuid::Uuid::new_v4());
    let started = std::time::Instant::now();
    service.publish_storage_state(
        &target.workspace_key,
        storage_state_payload(&attempt_id, 1, "checking", 0),
    );
    let setup = fs::create_dir_all(service.paths.data_root_dir())
        .and_then(|()| fs::create_dir_all(service.paths.cli_storage_root()));
    let elapsed = started.elapsed().as_millis() as i64;
    if let Err(error) = setup {
        return Err(plain(format!("prepareStorage failed: {error}")));
    }
    service.publish_storage_state(
        &target.workspace_key,
        storage_state_payload(&attempt_id, 2, "ready", elapsed),
    );
    void_result()
}

// ── sqlite helpers ──────────────────────────────────────────────────────────

fn open_session_db(service: &WitCodeAgentService, writable: bool) -> Option<Connection> {
    let path = service.paths.session_db_path();
    if !path.exists() {
        return None;
    }
    let flags = if writable {
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX
    } else {
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX
    };
    let conn = Connection::open_with_flags(&path, flags).ok()?;
    let _ = conn.busy_timeout(Duration::from_secs(5));
    Some(conn)
}

fn session_tree(conn: Option<&Connection>, root: &str) -> Result<Vec<String>, rusqlite::Error> {
    let Some(conn) = conn else {
        return Ok(Vec::new());
    };
    let mut stmt = conn.prepare(
        "WITH RECURSIVE tree(id) AS ( \
            SELECT id FROM session WHERE id = ?1 \
            UNION \
            SELECT s.id FROM session s JOIN tree t ON s.parent_id = t.id \
         ) SELECT id FROM tree ORDER BY id",
    )?;
    let rows = stmt.query_map([root], |row| row.get::<_, String>(0))?;
    let mut ids = Vec::new();
    for row in rows {
        ids.push(row?);
    }
    Ok(ids)
}

fn session_directory_from_db(service: &WitCodeAgentService, session_id: &str) -> Option<String> {
    let conn = open_session_db(service, false)?;
    conn.query_row(
        "SELECT directory FROM session WHERE id = ?1",
        [session_id],
        |row| row.get::<_, Option<String>>(0),
    )
    .ok()
    .flatten()
    .map(|value| value.trim().to_string())
    .filter(|value| !value.is_empty())
}

fn table_has_column(conn: &Connection, table: &str, column: &str) -> bool {
    let sql = format!("PRAGMA table_info({table})");
    let Ok(mut stmt) = conn.prepare(&sql) else {
        return false;
    };
    let Ok(rows) = stmt.query_map([], |row| row.get::<_, String>(1)) else {
        return false;
    };
    let names: Vec<String> = rows.flatten().collect();
    names.iter().any(|name| name == column)
}

fn placeholders(count: usize) -> String {
    vec!["?"; count].join(",")
}

fn purge_session_rows(conn: &Connection, ids: &[String]) -> Result<(), rusqlite::Error> {
    if ids.is_empty() {
        return Ok(());
    }
    let marks = placeholders(ids.len());
    let tx = conn.unchecked_transaction()?;
    for table in SESSION_ROW_TABLES {
        if table_has_column(conn, table, "session_id") {
            let sql = format!("DELETE FROM {table} WHERE session_id IN ({marks})");
            tx.execute(&sql, rusqlite::params_from_iter(ids.iter()))?;
        }
    }
    let sql = format!("DELETE FROM session WHERE id IN ({marks})");
    tx.execute(&sql, rusqlite::params_from_iter(ids.iter()))?;
    tx.commit()?;
    Ok(())
}

// ── managed file helpers ────────────────────────────────────────────────────

fn safe_session_id(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 128
        && value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

fn session_file_paths(service: &WitCodeAgentService, session_id: &str) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    let attachment_base = service.paths.data_root_dir().join("agent-attachments");
    if let Ok(entries) = fs::read_dir(&attachment_base) {
        for entry in entries.flatten() {
            let candidate = entry.path().join(session_id);
            if fs::symlink_metadata(&candidate).is_ok() {
                paths.push(candidate);
            }
        }
    }
    let cli = service.paths.cli_storage_root();
    for name in SESSION_FILE_DIRS {
        let candidate = cli.join(name).join(session_id);
        if fs::symlink_metadata(&candidate).is_ok() {
            paths.push(candidate);
        }
    }
    for name in MODEL_IO_DIRS {
        let candidate = cli.join(name).join(format!("model-io-{session_id}.jsonl"));
        if fs::symlink_metadata(&candidate).is_ok() {
            paths.push(candidate);
        }
    }
    paths
}

fn measure_path(path: &Path) -> u64 {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return 0;
    };
    if meta.file_type().is_symlink() {
        return 0;
    }
    if meta.is_file() {
        return meta.len();
    }
    if meta.is_dir() {
        let mut total = 0u64;
        if let Ok(entries) = fs::read_dir(path) {
            for entry in entries.flatten() {
                total += measure_path(&entry.path());
            }
        }
        return total;
    }
    0
}

fn count_files(path: &Path) -> u64 {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return 0;
    };
    if meta.file_type().is_symlink() {
        return 0;
    }
    if meta.is_file() {
        return 1;
    }
    if meta.is_dir() {
        let mut total = 0u64;
        if let Ok(entries) = fs::read_dir(path) {
            for entry in entries.flatten() {
                total += count_files(&entry.path());
            }
        }
        return total;
    }
    0
}

fn remove_path(path: &Path) -> std::io::Result<u64> {
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(0),
        Err(error) => return Err(error),
    };
    if meta.file_type().is_symlink() {
        #[cfg(windows)]
        {
            if fs::remove_dir(path).is_err() {
                let _ = fs::remove_file(path);
            }
        }
        #[cfg(not(windows))]
        {
            fs::remove_file(path)?;
        }
        return Ok(0);
    }
    if meta.is_dir() {
        let bytes = measure_path(path);
        fs::remove_dir_all(path)?;
        return Ok(bytes);
    }
    let bytes = meta.len();
    fs::remove_file(path)?;
    Ok(bytes)
}

fn measure_session_files(service: &WitCodeAgentService, session_id: &str) -> u64 {
    session_file_paths(service, session_id)
        .iter()
        .map(|path| measure_path(path))
        .sum()
}

fn remove_session_files(service: &WitCodeAgentService, session_id: &str) -> std::io::Result<u64> {
    let mut bytes = 0u64;
    for path in session_file_paths(service, session_id) {
        bytes += remove_path(&path)?;
    }
    Ok(bytes)
}

// ── project memory folder ───────────────────────────────────────────────────

struct SessionDirectory {
    workspace_path: String,
    workspace_identity: Option<String>,
}

fn parse_session_ids(params: &Json) -> Result<Vec<String>, Error> {
    let items = params
        .get("sessionIds")
        .and_then(Json::as_array)
        .ok_or_else(|| invalid_params("sessionIds must be an array"))?;
    let mut ids = Vec::with_capacity(items.len());
    for item in items {
        let value = item
            .as_str()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .ok_or_else(|| invalid_params("sessionIds must contain non-empty strings"))?;
        if !safe_session_id(value) {
            return Err(invalid_params("session-data.invalid-session-id"));
        }
        ids.push(value.to_string());
    }
    Ok(ids)
}

fn parse_directories(params: &Json) -> Result<Vec<SessionDirectory>, Error> {
    let items = params
        .get("directories")
        .and_then(Json::as_array)
        .ok_or_else(|| invalid_params("directories must be an array"))?;
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        let object = item
            .as_object()
            .ok_or_else(|| invalid_params("directories must contain objects"))?;
        let workspace_path = object
            .get("workspacePath")
            .and_then(Json::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .ok_or_else(|| {
                invalid_params("directories.workspacePath must be a non-empty string")
            })?;
        let workspace_identity = object
            .get("workspaceIdentity")
            .and_then(Json::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string);
        out.push(SessionDirectory {
            workspace_path: workspace_path.to_string(),
            workspace_identity,
        });
    }
    Ok(out)
}

fn sanitize_project_slug(value: &str) -> String {
    let mut slug = String::new();
    let mut pending_dash = false;
    for ch in value.to_lowercase().chars() {
        if ch.is_ascii_alphanumeric() || ch == '.' || ch == '_' || ch == '-' {
            if pending_dash && !slug.is_empty() {
                slug.push('-');
            }
            pending_dash = false;
            slug.push(ch);
        } else {
            pending_dash = true;
        }
    }
    let trimmed = slug.trim_matches('-');
    let truncated: String = trimmed.chars().take(48).collect();
    let truncated = truncated.trim_matches('-').to_string();
    if truncated.is_empty() {
        "project".to_string()
    } else {
        truncated
    }
}

fn project_memory_folder(
    service: &WitCodeAgentService,
    directory: &SessionDirectory,
) -> Option<PathBuf> {
    let path = Path::new(&directory.workspace_path);
    let absolute = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    let normalized = absolute.to_string_lossy().into_owned();
    let key_source = match &directory.workspace_identity {
        Some(identity) => identity.clone(),
        None => {
            if cfg!(windows) {
                normalized.to_lowercase()
            } else {
                normalized.clone()
            }
        }
    };
    let digest = sha256_hex_text(&key_source);
    let hash = &digest[..16];
    let slug = match &directory.workspace_identity {
        Some(_) => "project".to_string(),
        None => {
            let base = absolute
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_default();
            let base = if base.is_empty() {
                "project".to_string()
            } else {
                base
            };
            sanitize_project_slug(&base)
        }
    };
    let projects_root = service
        .paths
        .cli_storage_root()
        .join("memories")
        .join("projects");
    let folder = projects_root.join(format!("{slug}-{hash}"));
    if folder.parent() == Some(projects_root.as_path()) {
        Some(folder)
    } else {
        None
    }
}

// ── in-memory cleanup ───────────────────────────────────────────────────────

fn cleanup_sessions_in_memory(service: &WitCodeAgentService, ids: &[String]) {
    {
        let mut inner = service.lock_inner();
        for id in ids {
            inner.session_lifecycles.remove(id);
            inner.session_workspaces.remove(id);
            inner.turn_numbers.remove(id);
            inner.model_request_counts.remove(id);
            inner.model_trackers.remove(id);
            inner.goals.remove(id);
        }
    }
    let runtime = service.v4_runtime();
    for id in ids {
        let topic = witcode_v4::constants::conversation_topic(id);
        let routes: Vec<String> = {
            let inner = service.lock_inner();
            inner
                .subscriptions
                .values()
                .filter(|route| route.topic == topic)
                .map(|route| route.subscription_id.clone())
                .collect()
        };
        for subscription_id in routes {
            let _ = runtime.unsubscribe(&topic, &subscription_id, None);
            service.remove_route(&subscription_id);
        }
    }
}

fn io_error_code(error: &std::io::Error) -> String {
    match error.kind() {
        std::io::ErrorKind::NotFound => "ENOENT".to_string(),
        std::io::ErrorKind::PermissionDenied => "EACCES".to_string(),
        std::io::ErrorKind::AlreadyExists => "EEXIST".to_string(),
        _ => "unknown".to_string(),
    }
}

// ── preview / execute permanent deletion ───────────────────────────────────

struct DeletionInspection {
    preview: Json,
    blocked_reason: Option<String>,
    session_ids: Vec<String>,
}

fn inspect_session_deletion(
    service: &WitCodeAgentService,
    session_id: &str,
    workspace: &WorkspaceTarget,
) -> Result<DeletionInspection, Error> {
    let db = match open_session_db(service, false) {
        Some(db) => Some(db),
        None => open_session_db(service, true),
    };
    let ids =
        session_tree(db.as_ref(), session_id).map_err(|_| plain("session-data.unavailable"))?;
    if ids.is_empty() {
        let revision_input = json!([
            [workspace.workspace_key, workspace.workspace_path],
            [],
            "not-found"
        ]);
        let revision = sha256_hex_text(&revision_input.to_string());
        let preview = json!({
            "sessionId": session_id,
            "revision": revision,
            "sessionIds": [],
            "forks": [],
            "retainedArtifacts": [],
            "deletedFiles": 0,
            "blockedReason": "not-found",
            "incomplete": false,
            "completed": false,
        });
        return Ok(DeletionInspection {
            preview,
            blocked_reason: Some("not-found".to_string()),
            session_ids: Vec::new(),
        });
    }
    let busy = {
        let inner = service.lock_inner();
        ids.iter().any(|id| inner.active_turns.contains_key(id))
    };
    let mut deleted_files = 0u64;
    let mut measurements = Vec::new();
    for id in &ids {
        let mut bytes = 0u64;
        for path in session_file_paths(service, id) {
            deleted_files += count_files(&path);
            bytes += measure_path(&path);
        }
        measurements.push(bytes);
    }
    let blocked_reason = if busy {
        Some("running".to_string())
    } else {
        None
    };
    let revision_input = json!([
        [workspace.workspace_key, workspace.workspace_path],
        ids,
        measurements,
        deleted_files,
        blocked_reason,
    ]);
    let revision = sha256_hex_text(&revision_input.to_string());
    let mut map = Map::new();
    map.insert(
        "sessionId".to_string(),
        Json::String(session_id.to_string()),
    );
    map.insert("revision".to_string(), Json::String(revision));
    map.insert("sessionIds".to_string(), json!(ids));
    map.insert("forks".to_string(), json!([]));
    map.insert("retainedArtifacts".to_string(), json!([]));
    map.insert("deletedFiles".to_string(), json!(deleted_files));
    if let Some(reason) = &blocked_reason {
        map.insert("blockedReason".to_string(), Json::String(reason.clone()));
    }
    map.insert("incomplete".to_string(), json!(false));
    map.insert("completed".to_string(), json!(false));
    Ok(DeletionInspection {
        preview: Json::Object(map),
        blocked_reason,
        session_ids: ids,
    })
}

fn require_deletion_session_id(params: &Json) -> Result<String, Error> {
    let session_id = req_non_empty_str(params, "sessionId")?.to_string();
    if !safe_session_id(&session_id) {
        return Err(invalid_params("sessionId must match ^[A-Za-z0-9_-]+$"));
    }
    Ok(session_id)
}

fn preview_session_deletion(service: &WitCodeAgentService, params: &Json) -> Result<Value, Error> {
    let session_id = require_deletion_session_id(params)?;
    let workspace = WorkspaceTarget::from_params(params)?;
    let inspection = inspect_session_deletion(service, &session_id, &workspace)?;
    ok(inspection.preview)
}

fn preview_session_deletions(service: &WitCodeAgentService, params: &Json) -> Result<Value, Error> {
    let items = params
        .get("items")
        .and_then(Json::as_array)
        .ok_or_else(|| invalid_params("items must be an array"))?;
    if items.is_empty() {
        return Err(invalid_params("items must contain at least one entry"));
    }
    if items.len() > 100 {
        return Err(invalid_params("items must contain at most 100 entries"));
    }
    let mut results = Vec::with_capacity(items.len());
    for item in items {
        let outcome = (|| -> Result<DeletionInspection, Error> {
            let session_id = require_deletion_session_id(item)?;
            let workspace = WorkspaceTarget::from_params(item)?;
            inspect_session_deletion(service, &session_id, &workspace)
        })();
        match outcome {
            Ok(inspection) => results.push(json!({"preview": inspection.preview})),
            Err(error) => results.push(json!({"error": {"code": error.message()}})),
        }
    }
    ok(json!({"results": results}))
}

async fn execute_session_deletion(
    service: &Arc<WitCodeAgentService>,
    params: &Json,
) -> Result<Value, Error> {
    let session_id = require_deletion_session_id(params)?;
    let workspace = WorkspaceTarget::from_params(params)?;
    let revision = req_non_empty_str(params, "revision")?.to_string();
    let _operation_id = req_non_empty_str(params, "operationId")?;
    let inspection = inspect_session_deletion(service, &session_id, &workspace)?;
    let ids = inspection.session_ids.clone();
    if let Some(reason) = &inspection.blocked_reason {
        return ok(json!({
            "sessionId": session_id,
            "status": "blocked",
            "sessionIds": ids,
            "retainedArtifacts": 0,
            "reason": reason,
        }));
    }
    let preview_revision = inspection
        .preview
        .get("revision")
        .and_then(Json::as_str)
        .unwrap_or_default();
    if preview_revision != revision {
        return ok(json!({
            "sessionId": session_id,
            "status": "blocked",
            "sessionIds": ids,
            "retainedArtifacts": 0,
            "reason": "changed",
        }));
    }
    // Release loaded sessions (best effort) before deleting files and rows.
    for id in &ids {
        release_loaded_session(service, id).await;
    }
    for id in &ids {
        if let Err(error) = remove_session_files(service, id) {
            return ok(json!({
                "sessionId": session_id,
                "status": "incomplete",
                "sessionIds": ids,
                "retainedArtifacts": 0,
                "reason": io_error_code(&error),
            }));
        }
    }
    if let Some(conn) = open_session_db(service, true) {
        if purge_session_rows(&conn, &ids).is_err() {
            return ok(json!({
                "sessionId": session_id,
                "status": "incomplete",
                "sessionIds": ids,
                "retainedArtifacts": 0,
                "reason": "sqlite",
            }));
        }
    }
    cleanup_sessions_in_memory(service, &ids);
    ok(json!({
        "sessionId": session_id,
        "status": "deleted",
        "sessionIds": ids,
        "retainedArtifacts": 0,
    }))
}

async fn release_loaded_session(service: &Arc<WitCodeAgentService>, session_id: &str) {
    let loaded = {
        let inner = service.lock_inner();
        inner
            .session_lifecycles
            .get(session_id)
            .map(|lifecycle| lifecycle.workspace_key.clone())
            .filter(|workspace_key| inner.workspace_targets.contains_key(workspace_key))
    };
    let Some(workspace_key) = loaded else {
        return;
    };
    let target = {
        let inner = service.lock_inner();
        inner
            .workspace_targets
            .get(&workspace_key)
            .map(|(path, identity)| WorkspaceTarget {
                workspace_path: path.clone(),
                workspace_identity: identity.clone(),
                workspace_key: workspace_key.clone(),
            })
    };
    let Some(target) = target else {
        return;
    };
    let params = session_target_params(&target, session_id);
    let before = service.native_event_ids(session_id);
    if service
        .host
        .session_service
        .close_session(&params)
        .await
        .is_ok()
    {
        service.reconcile_new_native_events(session_id, before);
    }
    service.set_session_lifecycle(session_id, &workspace_key, "stopping", None, None);
    service.set_session_lifecycle(session_id, &workspace_key, "unloaded", None, None);
}

// ── measure / purge session data ───────────────────────────────────────────

fn measure_session_data(service: &WitCodeAgentService, params: &Json) -> Result<Value, Error> {
    let session_ids = parse_session_ids(params)?;
    let directories = parse_directories(params)?;
    let db = match open_session_db(service, false) {
        Some(db) => Some(db),
        None => open_session_db(service, true),
    };
    let mut sessions = Vec::with_capacity(session_ids.len());
    for root in &session_ids {
        let ids = session_tree(db.as_ref(), root).map_err(|_| plain("session-data.unavailable"))?;
        let ids = if ids.is_empty() {
            vec![root.clone()]
        } else {
            ids
        };
        let bytes: u64 = ids
            .iter()
            .map(|id| measure_session_files(service, id))
            .sum();
        sessions.push(json!({"sessionId": root, "bytes": bytes}));
    }
    let mut memory = Vec::with_capacity(directories.len());
    for directory in &directories {
        let bytes = project_memory_folder(service, directory)
            .map(|folder| measure_path(&folder))
            .unwrap_or(0);
        memory.push(json!({"workspacePath": directory.workspace_path, "bytes": bytes}));
    }
    ok(json!({"sessions": sessions, "memory": memory}))
}

async fn purge_session_data(
    service: &Arc<WitCodeAgentService>,
    params: &Json,
) -> Result<Value, Error> {
    let session_ids = parse_session_ids(params)?;
    let directories = parse_directories(params)?;
    let _workspace = WorkspaceTarget::from_params(params).ok();
    let db = match open_session_db(service, false) {
        Some(db) => Some(db),
        None => open_session_db(service, true),
    };
    let mut trees: Vec<(String, Vec<String>)> = Vec::with_capacity(session_ids.len());
    for root in &session_ids {
        let ids = session_tree(db.as_ref(), root).map_err(|_| plain("session-data.unavailable"))?;
        let ids = if ids.is_empty() {
            vec![root.clone()]
        } else {
            ids
        };
        trees.push((root.clone(), ids));
    }
    let mut deleted = Vec::new();
    let mut kept = Vec::new();
    let mut failed = Vec::new();
    let mut memory = Vec::new();
    for (root, ids) in &trees {
        let running = {
            let inner = service.lock_inner();
            ids.iter().any(|id| inner.active_turns.contains_key(id))
        };
        if running {
            kept.push(json!({"sessionId": root, "reason": "running"}));
            continue;
        }
        for id in ids {
            release_loaded_session(service, id).await;
        }
        let mut bytes = 0u64;
        let mut file_error: Option<std::io::Error> = None;
        for id in ids {
            match remove_session_files(service, id) {
                Ok(removed) => bytes += removed,
                Err(error) => {
                    file_error = Some(error);
                    break;
                }
            }
        }
        if let Some(error) = file_error {
            failed.push(json!({"sessionId": root, "code": io_error_code(&error)}));
            continue;
        }
        if let Some(conn) = db.as_ref() {
            if purge_session_rows(conn, ids).is_err() {
                failed.push(json!({"sessionId": root, "code": "sqlite"}));
                continue;
            }
        }
        cleanup_sessions_in_memory(service, ids);
        deleted.push(json!({"sessionId": root, "bytes": bytes}));
    }
    for directory in &directories {
        let Some(folder) = project_memory_folder(service, directory) else {
            failed.push(json!({
                "workspacePath": directory.workspace_path,
                "code": "session-data.memory-outside-storage",
            }));
            continue;
        };
        match remove_path(&folder) {
            Ok(bytes) => {
                memory.push(json!({"workspacePath": directory.workspace_path, "bytes": bytes}));
            }
            Err(error) => {
                failed.push(json!({
                    "workspacePath": directory.workspace_path,
                    "code": io_error_code(&error),
                }));
            }
        }
    }
    ok(json!({
        "deleted": deleted,
        "kept": kept,
        "failed": failed,
        "memory": memory,
    }))
}

// ── release loaded sessions under directory ─────────────────────────────────

fn normalize_path_string(raw: &str) -> String {
    let path = Path::new(raw);
    let absolute = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    let mut text = absolute.to_string_lossy().replace('\\', "/");
    while text.len() > 1 && text.ends_with('/') {
        text.pop();
    }
    if cfg!(windows) {
        text = text.to_lowercase();
    }
    text
}

fn path_is_under(candidate: &str, directory: &str) -> bool {
    let candidate = normalize_path_string(candidate);
    let directory = normalize_path_string(directory);
    if candidate == directory {
        return true;
    }
    let prefix = if directory.ends_with('/') {
        directory
    } else {
        format!("{directory}/")
    };
    candidate.starts_with(&prefix)
}

async fn release_sessions_under_directory(
    service: &Arc<WitCodeAgentService>,
    params: &Json,
) -> Result<Value, Error> {
    let directory = req_non_empty_str(params, "directory")?.to_string();
    let candidates: Vec<(String, String)> = {
        let inner = service.lock_inner();
        inner
            .session_lifecycles
            .values()
            .filter(|lifecycle| lifecycle.state != "unloaded")
            .map(|lifecycle| {
                (
                    lifecycle.session_id.clone(),
                    lifecycle.workspace_key.clone(),
                )
            })
            .collect()
    };
    let mut released = Vec::new();
    let mut busy = Vec::new();
    for (session_id, workspace_key) in candidates {
        let workspace = {
            let inner = service.lock_inner();
            inner.workspace_targets.get(&workspace_key).cloned()
        };
        let (session_dir, identity) = match workspace {
            Some((path, identity)) => (path, identity),
            None => match session_directory_from_db(service, &session_id) {
                Some(path) => (path, None),
                None => continue,
            },
        };
        if !path_is_under(&session_dir, &directory) {
            continue;
        }
        let is_busy = {
            let inner = service.lock_inner();
            inner.active_turns.contains_key(&session_id)
        };
        if is_busy {
            busy.push(session_id);
            continue;
        }
        let target = WorkspaceTarget {
            workspace_path: session_dir,
            workspace_identity: identity,
            workspace_key: workspace_key.clone(),
        };
        let close_params = session_target_params(&target, &session_id);
        let before = service.native_event_ids(&session_id);
        match service
            .host
            .session_service
            .close_session(&close_params)
            .await
        {
            Ok(()) => {
                service.reconcile_new_native_events(&session_id, before);
                service.set_session_lifecycle(&session_id, &workspace_key, "stopping", None, None);
                service.set_session_lifecycle(&session_id, &workspace_key, "unloaded", None, None);
                released.push(session_id);
            }
            Err(error) => {
                tracing::debug!(
                    session_id = %session_id,
                    error = %error.message(),
                    "releaseSessionsUnderDirectory: close_session failed; leaving session loaded",
                );
            }
        }
    }
    ok(json!({"released": released, "busy": busy}))
}

// ── workspace text generation ───────────────────────────────────────────────

fn reject_unexpected_keys(
    object: &Map<String, Json>,
    allowed: &[&str],
    label: &str,
) -> Result<(), Error> {
    for key in object.keys() {
        if !allowed.contains(&key.as_str()) {
            return Err(invalid_params(format!(
                "{label} has unexpected field `{key}`"
            )));
        }
    }
    Ok(())
}

fn parse_workspace_message(value: &Json) -> Result<ModelInputMessage, Error> {
    let object = value
        .as_object()
        .ok_or_else(|| invalid_params("messages items must be objects"))?;
    let role = object
        .get("role")
        .and_then(Json::as_str)
        .ok_or_else(|| invalid_params("message.role must be a string"))?;
    let content = object
        .get("content")
        .and_then(Json::as_str)
        .ok_or_else(|| invalid_params("message.content must be a string"))?;
    match role {
        "system" => {
            reject_unexpected_keys(object, &["role", "content"], "system message")?;
            Ok(ModelInputMessage::system(content))
        }
        "user" => {
            reject_unexpected_keys(object, &["role", "content"], "user message")?;
            Ok(ModelInputMessage::user(content))
        }
        "assistant" => {
            reject_unexpected_keys(
                object,
                &["role", "content", "toolCalls"],
                "assistant message",
            )?;
            let mut message = ModelInputMessage::assistant(content);
            if let Some(tool_calls) = object.get("toolCalls") {
                let items = tool_calls
                    .as_array()
                    .ok_or_else(|| invalid_params("message.toolCalls must be an array"))?;
                let mut calls = Vec::with_capacity(items.len());
                for item in items {
                    let call = item
                        .as_object()
                        .ok_or_else(|| invalid_params("message.toolCalls items must be objects"))?;
                    reject_unexpected_keys(call, &["id", "name", "input"], "tool call")?;
                    let id = call
                        .get("id")
                        .and_then(Json::as_str)
                        .map(str::trim)
                        .filter(|text| !text.is_empty())
                        .ok_or_else(|| invalid_params("toolCall.id must be a non-empty string"))?;
                    let name = call
                        .get("name")
                        .and_then(Json::as_str)
                        .map(str::trim)
                        .filter(|text| !text.is_empty())
                        .ok_or_else(|| {
                            invalid_params("toolCall.name must be a non-empty string")
                        })?;
                    let input = call.get("input").cloned().unwrap_or(Json::Null);
                    calls.push(witcode_provider::ModelToolCall::new(id, name, input));
                }
                message.tool_calls = Some(calls);
            }
            Ok(message)
        }
        "tool" => {
            reject_unexpected_keys(
                object,
                &["role", "content", "toolCallId", "toolName", "isError"],
                "tool message",
            )?;
            let tool_call_id = object
                .get("toolCallId")
                .and_then(Json::as_str)
                .map(str::trim)
                .filter(|text| !text.is_empty())
                .ok_or_else(|| {
                    invalid_params("tool message toolCallId must be a non-empty string")
                })?;
            let tool_name = object
                .get("toolName")
                .and_then(Json::as_str)
                .map(str::trim)
                .filter(|text| !text.is_empty())
                .ok_or_else(|| {
                    invalid_params("tool message toolName must be a non-empty string")
                })?;
            let is_error = match object.get("isError") {
                None | Some(Json::Null) => None,
                Some(value) => Some(
                    value
                        .as_bool()
                        .ok_or_else(|| invalid_params("tool message isError must be a boolean"))?,
                ),
            };
            let mut message = ModelInputMessage::tool(content, tool_call_id, tool_name);
            message.is_error = is_error;
            Ok(message)
        }
        other => Err(invalid_params(format!(
            "unsupported message role `{other}`"
        ))),
    }
}

fn parse_workspace_messages(params: &Json) -> Result<Vec<ModelInputMessage>, Error> {
    if let Some(value) = params.get("messages") {
        if value.is_null() {
            // treat as absent
        } else {
            let items = value
                .as_array()
                .ok_or_else(|| invalid_params("messages must be an array"))?;
            if items.is_empty() {
                return Err(invalid_params("messages must contain at least one item"));
            }
            let mut messages = Vec::with_capacity(items.len());
            for item in items {
                messages.push(parse_workspace_message(item)?);
            }
            return Ok(messages);
        }
    }
    let prompt = params
        .get("prompt")
        .and_then(Json::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .ok_or_else(|| {
            invalid_params("prompt or messages is required for generateWorkspaceText")
        })?;
    Ok(vec![ModelInputMessage::user(prompt)])
}

fn parse_workspace_tools(params: &Json) -> Result<Vec<witcode_provider::ModelToolContract>, Error> {
    let Some(value) = params.get("tools") else {
        return Ok(Vec::new());
    };
    if value.is_null() {
        return Ok(Vec::new());
    }
    let items = value
        .as_array()
        .ok_or_else(|| invalid_params("tools must be an array"))?;
    let mut tools = Vec::with_capacity(items.len());
    for item in items {
        let object = item
            .as_object()
            .ok_or_else(|| invalid_params("tools items must be objects"))?;
        reject_unexpected_keys(object, &["name", "description", "inputSchema"], "tool")?;
        let name = object
            .get("name")
            .and_then(Json::as_str)
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .ok_or_else(|| invalid_params("tool.name must be a non-empty string"))?;
        let description = match object.get("description") {
            None | Some(Json::Null) => None,
            Some(value) => Some(
                value
                    .as_str()
                    .ok_or_else(|| invalid_params("tool.description must be a string"))?
                    .to_string(),
            ),
        };
        let input_schema = object
            .get("inputSchema")
            .filter(|value| value.is_object())
            .cloned()
            .ok_or_else(|| invalid_params("tool.inputSchema must be an object"))?;
        let mut contract = Map::new();
        contract.insert("name".to_string(), Json::String(name.to_string()));
        if let Some(description) = description {
            contract.insert("description".to_string(), Json::String(description));
        }
        contract.insert("inputSchema".to_string(), input_schema);
        let tool =
            serde_json::from_value::<witcode_provider::ModelToolContract>(Json::Object(contract))
                .map_err(|error| invalid_params(format!("invalid tool contract: {error}")))?;
        tools.push(tool);
    }
    Ok(tools)
}

fn headers_from_provider_config(
    config: &Map<String, Json>,
) -> std::collections::BTreeMap<String, String> {
    config
        .get("api")
        .and_then(Json::as_object)
        .and_then(|api| api.get("headers"))
        .and_then(Json::as_object)
        .map(|headers| {
            headers
                .iter()
                .filter_map(|(key, value)| {
                    value.as_str().map(|value| (key.clone(), value.to_string()))
                })
                .collect()
        })
        .unwrap_or_default()
}

async fn generate_workspace_text(
    service: &Arc<WitCodeAgentService>,
    params: &Json,
) -> Result<Value, Error> {
    let _target = service.workspace_target(params)?;
    let selection_value = params
        .get("selection")
        .ok_or_else(|| invalid_params("selection is required"))?;
    let selection = ModelSelection::parse_json(selection_value).map_err(invalid_params)?;
    let query_source = req_non_empty_str(params, "querySource")?.trim().to_string();
    let messages = parse_workspace_messages(params)?;
    let tools = parse_workspace_tools(params)?;
    let requested_max_output_tokens = match params.get("maxOutputTokens") {
        None | Some(Json::Null) => None,
        Some(value) => {
            let raw = value
                .as_i64()
                .filter(|number| *number > 0)
                .or_else(|| {
                    value
                        .as_u64()
                        .filter(|number| *number > 0)
                        .and_then(|n| i64::try_from(n).ok())
                })
                .ok_or_else(|| invalid_params("maxOutputTokens must be a positive integer"))?;
            let parsed = u32::try_from(raw)
                .map_err(|_| invalid_params("maxOutputTokens is out of range"))?;
            Some(parsed)
        }
    };

    let snapshot = service
        .host
        .provider_runtime
        .ensure_started()
        .await
        .map_err(|error| {
            plain(format!(
                "generateWorkspaceText failed: provider runtime unavailable: {error}"
            ))
        })?;
    let provider = snapshot
        .resolution
        .resolved_providers
        .iter()
        .find(|provider| {
            provider.provider_id == selection.provider_id
                && provider.config.get("visibility").and_then(Json::as_str) != Some("hidden")
        })
        .ok_or_else(|| {
            plain(format!(
                "generateWorkspaceText failed: Provider is not available: {}",
                selection.provider_id
            ))
        })?;
    if !provider.enabled {
        return Err(plain(format!(
            "generateWorkspaceText failed: Provider is disabled: {}",
            selection.provider_id
        )));
    }
    let model = provider
        .models
        .iter()
        .find(|model| model.model_id == selection.model_id)
        .ok_or_else(|| {
            plain(format!(
                "generateWorkspaceText failed: Model is not available: {}/{}",
                selection.provider_id, selection.model_id
            ))
        })?;
    if !model.enabled || !model.executable || !model.issues.is_empty() {
        return Err(plain(format!(
            "generateWorkspaceText failed: Model is not executable: {}/{}",
            selection.provider_id, selection.model_id
        )));
    }
    let provider_executable = snapshot
        .resolution
        .registry_providers
        .iter()
        .any(|registry| registry.provider_id == selection.provider_id);
    if !provider_executable {
        return Err(plain(format!(
            "generateWorkspaceText failed: Provider is not executable: {}",
            selection.provider_id
        )));
    }

    let api = provider.config.get("api").and_then(Json::as_object);
    let api_type_name = api
        .and_then(|api| api.get("type"))
        .and_then(Json::as_str)
        .unwrap_or_default();
    let api_type = ApiType::parse(api_type_name).ok_or_else(|| {
        plain(format!(
            "generateWorkspaceText failed: unsupported API type: {api_type_name}"
        ))
    })?;
    let base_url = api
        .and_then(|api| api.get("baseUrl"))
        .and_then(Json::as_str)
        .unwrap_or_default()
        .to_string();
    let model_config: ModelConfig = serde_json::from_value(Json::Object(model.config.clone()))
        .map_err(|error| {
            plain(format!(
                "generateWorkspaceText failed: invalid model config: {error}"
            ))
        })?;
    let option_specs = model_config.option_specs.as_ref();
    let reasoning_values = option_specs
        .and_then(|specs| specs.reasoning_level.as_ref())
        .and_then(|spec| spec.values.as_ref());
    let max_limit = option_specs
        .and_then(|specs| specs.max_output_tokens.as_ref())
        .and_then(|spec| spec.max);
    let reasoning_level = match selection.reasoning_level().map(str::to_string) {
        Some(requested) => {
            if let Some(values) = reasoning_values {
                if !values.iter().any(|value| value == &requested) {
                    return Err(invalid_params(format!(
                        "reasoningLevel `{requested}` is not supported by the model"
                    )));
                }
            }
            Some(requested)
        }
        None => reasoning_values.and_then(|values| values.first().cloned()),
    };
    let max_output_tokens = if query_source == "git_commit_message" {
        max_limit.map(|limit| limit.min(u64::from(u32::MAX)) as u32)
    } else if let Some(requested) = requested_max_output_tokens {
        if let Some(limit) = max_limit {
            if u64::from(requested) > limit {
                return Err(invalid_params(format!(
                    "maxOutputTokens must not exceed {limit}"
                )));
            }
        }
        Some(requested)
    } else {
        max_limit.map(|limit| limit.min(u64::from(u32::MAX)) as u32)
    };

    let api_key = provider
        .config
        .get("access")
        .and_then(Json::as_object)
        .and_then(|access| access.get("apiKey"))
        .and_then(Json::as_str)
        .map(str::to_string);
    let headers = headers_from_provider_config(&provider.config);
    let options = ModelOptions {
        reasoning_level,
        max_output_tokens,
    };
    let mut client =
        ProviderClient::new(api_type, selection.model_id.clone(), base_url, model_config)
            .with_provider_id(selection.provider_id.clone())
            .with_options(options.clone())
            .with_stream_idle_timeout_ms(30_000);
    if let Some(api_key) = api_key {
        client = client.with_api_key(api_key);
    }
    if !headers.is_empty() {
        client = client.with_headers(headers);
    }

    let mut request = ChatRequest::new(selection.model_id.clone(), messages);
    request.tools = tools;
    request.max_output_tokens = max_output_tokens;
    request.options = options;

    let completion = async move {
        let stream = client.stream(&request).await?;
        stream.collect_events().await
    };
    let events = match tokio::time::timeout(Duration::from_secs(60), completion).await {
        Err(_) => {
            return Err(plain("generateWorkspaceText failed: request timed out"));
        }
        Ok(Err(error)) => {
            return Err(plain(format!("generateWorkspaceText failed: {error}")));
        }
        Ok(Ok(events)) => events,
    };
    let mut text = String::new();
    let mut tool_calls = Vec::new();
    let mut finish_reason: Option<String> = None;
    let mut usage: Option<witcode_provider::ModelUsage> = None;
    for event in events {
        match event {
            StreamEvent::TextDelta { text: delta, .. } => text.push_str(&delta),
            StreamEvent::ToolCall { tool_call } => {
                tool_calls.push(json!({
                    "id": tool_call.id,
                    "name": tool_call.name,
                    "input": tool_call.input,
                }));
            }
            StreamEvent::Finish {
                finish_reason: reason,
                usage: finish_usage,
                ..
            } => {
                finish_reason = Some(reason);
                usage = Some(finish_usage);
            }
            StreamEvent::Error { error } => {
                return Err(plain(format!("generateWorkspaceText failed: {error}")));
            }
            _ => {}
        }
    }
    let mut result = Map::new();
    result.insert("text".to_string(), Json::String(text));
    result.insert(
        "selection".to_string(),
        serde_json::to_value(&selection).unwrap_or(Json::Null),
    );
    if let Some(reason) = finish_reason {
        result.insert("finishReason".to_string(), Json::String(reason));
    }
    if let Some(usage) = usage {
        if let Ok(value) = serde_json::to_value(&usage) {
            if value
                .as_object()
                .map(|object| !object.is_empty())
                .unwrap_or(false)
            {
                result.insert("usage".to_string(), value);
            }
        }
    }
    if !tool_calls.is_empty() {
        result.insert("toolCalls".to_string(), Json::Array(tool_calls));
    }
    ok(Json::Object(result))
}
