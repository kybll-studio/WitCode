mod common;

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use common::*;
use rusqlite::{params, Connection};
use serde_json::{json, Value as Json};
use witcode_remote::codes::{WORKSPACE_CONFIG_FILE_CONFLICT, WORKSPACE_TASK_IDENTITY_CONFLICT};
use witcode_remote::*;
use witcode_rpc::Value;
use witcode_storage::paths::{workspace_hash, WitcodePaths};
use witcode_storage::sqlite::tasks_index::{
    run_tasks_database_migrations, TasksIndexDatabase, TasksIndexOptions, TasksMigrationOptions,
    TasksMigrationScope,
};

const CHANNEL: &str = "source-server-workspace";
const WORKSPACE_PATH: &str = "/workspace/proj";
const KEY_A: &str = "remote:ssh:example.com:22:alice:/workspace/proj";
const KEY_B: &str = "remote:ssh:example.com:2222:alice:/workspace/proj";

fn open_workspace_db(paths: &WitcodePaths) -> TasksIndexDatabase {
    let database =
        TasksIndexDatabase::open(paths.tasks_index_db_path(), TasksIndexOptions::default())
            .expect("open tasks db");
    run_tasks_database_migrations(
        database.connection(),
        TasksMigrationScope::SourceServer,
        &TasksMigrationOptions::default(),
    )
    .expect("run source server migrations");
    database
}

fn insert_task(
    connection: &Connection,
    key: &str,
    path: &str,
    task_id: &str,
    updated_at: i64,
    meta_json: &str,
) {
    connection
        .execute(
            "INSERT INTO tasks(workspace_key, workspace_path, task_id, title, created_at, updated_at, meta_json) \
             VALUES(?, ?, ?, ?, ?, ?, ?)",
            params![key, path, task_id, format!("Task {task_id}"), updated_at, updated_at, meta_json],
        )
        .expect("insert task");
}

fn seed_task_variants(paths: &WitcodePaths) {
    let db = open_workspace_db(paths);
    let conn = db.connection();
    insert_task(conn, KEY_A, WORKSPACE_PATH, "task-a", 100, "{}");
    insert_task(conn, KEY_B, WORKSPACE_PATH, "task-b", 200, "{}");
}

fn session_config_dir(paths: &WitcodePaths, workspace_path: &str, key: &str) -> PathBuf {
    let parent = paths
        .tasks_index_db_path()
        .parent()
        .expect("tasks db parent")
        .to_path_buf();
    parent
        .join("sessions")
        .join(workspace_hash(workspace_path, Some(key)))
}

fn write_config_file(paths: &WitcodePaths, key: &str, relative: &str, content: &str) {
    let dir = session_config_dir(paths, WORKSPACE_PATH, key);
    let file = dir.join(relative);
    if let Some(parent) = file.parent() {
        std::fs::create_dir_all(parent).expect("create config parent");
    }
    std::fs::write(file, content).expect("write config file");
}

fn number_u64(value: &Value) -> u64 {
    let json = to_json(value);
    json.as_u64()
        .or_else(|| json.as_f64().map(|value| value as u64))
        .or_else(|| json.as_i64().map(|value| value as u64))
        .unwrap_or_else(|| panic!("expected numeric value, got {json}"))
}

fn json_call_ok(result: Result<Value, witcode_rpc::Error>) -> Json {
    match result {
        Ok(value) => to_json(&value),
        Err(error) => panic!("call failed: {}", error),
    }
}

fn make_options(paths: &WitcodePaths, migration_ids: Vec<&'static str>) -> WorkspaceServiceOptions {
    let counter = Arc::new(AtomicUsize::new(0));
    let directory = paths
        .data_root_dir()
        .join("server")
        .join("migration-backups");
    let options = WorkspaceServiceOptions::from_paths(paths)
        .with_task_db_path(paths.tasks_index_db_path())
        .with_session_db_path(paths.cli_db_file())
        .with_backup_root(directory)
        .with_now(|| 1_700_000_000_000)
        .with_migration_id(move || {
            let index = counter.fetch_add(1, Ordering::SeqCst);
            migration_ids
                .get(index)
                .copied()
                .map(ToOwned::to_owned)
                .unwrap_or_else(|| format!("m{}", index + 1))
        });
    options
}

#[tokio::test]
async fn channel_dispatch_validation_and_initial_counts() {
    let tmp = TempDir::new("workspace-basic");
    let paths = tmp.paths();
    let service = Arc::new(SourceServerWorkspaceService::with_options(make_options(
        &paths,
        vec!["m1", "m2"],
    )));
    let harness = Harness::new().await;
    register_source_server_workspace_channel(&harness.server, service);
    let channel = harness.channel(CHANNEL);

    let error = channel.call("nope", args(vec![])).await.unwrap_err();
    assert_eq!(rpc_error(&error).message, "Method not found: nope");

    let error = channel
        .call("resolveWorkspace", args(vec![]))
        .await
        .unwrap_err();
    assert!(rpc_error(&error)
        .message
        .contains("Missing argument: request"));

    let error = channel
        .call(
            "resolveWorkspace",
            args(vec![json!({"workspacePath": "x", "extra": 1})]),
        )
        .await
        .unwrap_err();
    assert!(rpc_error(&error)
        .message
        .contains("unrecognized key 'extra'"));

    let error = channel
        .call(
            "resolveWorkspace",
            args(vec![json!({"workspacePath": "x", "legacyRouteHint": 3})]),
        )
        .await
        .unwrap_err();
    assert!(rpc_error(&error).message.contains("legacyRouteHint"));

    let error = channel
        .call("abandonFailedWorkspace", args(vec![json!("bad")]))
        .await
        .unwrap_err();
    assert!(rpc_error(&error).message.contains("must be an object"));

    let error = channel
        .call(
            "abandonFailedWorkspace",
            args(vec![json!({"workspacePath": " "})]),
        )
        .await
        .unwrap_err();
    assert!(rpc_error(&error).message.contains("non-empty string"));

    let error = channel
        .call(
            "retryWorkspaceMigration",
            args(vec![
                json!({"workspacePath": WORKSPACE_PATH, "migrationId": 1}),
            ]),
        )
        .await
        .unwrap_err();
    assert!(rpc_error(&error)
        .message
        .contains("migrationId must be a string"));

    let failed = channel
        .call("getFailedPathCount", args(vec![]))
        .await
        .unwrap();
    assert_eq!(number_u64(&failed), 0);
    let abandoned = channel
        .call("getAbandonedPathCount", args(vec![]))
        .await
        .unwrap();
    assert_eq!(number_u64(&abandoned), 0);
    let reports = json_call_ok(channel.call("listMigrationReports", args(vec![])).await);
    assert_eq!(reports["rows"], json!([]));

    // Unknown events are rejected by the wrapper itself.
    let wrapper = SourceServerWorkspaceChannel::new(Arc::new(
        SourceServerWorkspaceService::with_options(make_options(&paths, vec!["m1"])),
    ));
    let error = witcode_rpc::ServerChannel::<String>::listen(
        &wrapper,
        Arc::new("ctx".to_owned()),
        "onAnything",
        Value::Undefined,
        Arc::new(|_| {}),
    )
    .err()
    .expect("unknown event should fail");
    assert_eq!(rpc_error(&error).message, "Event not found: onAnything");
}

#[tokio::test]
async fn resolve_new_workspace_requires_hint_then_reuses_alias() {
    let tmp = TempDir::new("workspace-new");
    let paths = tmp.paths();
    let service = Arc::new(SourceServerWorkspaceService::with_options(make_options(
        &paths,
        vec!["m1"],
    )));
    let harness = Harness::new().await;
    register_source_server_workspace_channel(&harness.server, service);
    let channel = harness.channel(CHANNEL);

    let error = channel
        .call(
            "resolveWorkspace",
            args(vec![json!({"workspacePath": WORKSPACE_PATH})]),
        )
        .await
        .unwrap_err();
    assert_eq!(
        rpc_error(&error).message,
        "A legacyRouteHint is required for a new Source Server workspace"
    );

    let hint = "remote:server:source-1:/workspace/proj";
    let result = json_call_ok(
        channel
            .call(
                "resolveWorkspace",
                args(vec![
                    json!({"workspacePath": WORKSPACE_PATH, "legacyRouteHint": hint}),
                ]),
            )
            .await,
    );
    assert_eq!(result["canonicalWorkspaceKey"], hint);
    assert_eq!(result["mergedKeys"], json!([]));
    assert!(result["migrationId"].is_null());

    // Second call without hint uses the persisted alias.
    let again = json_call_ok(
        channel
            .call(
                "resolveWorkspace",
                args(vec![json!({"workspacePath": WORKSPACE_PATH})]),
            )
            .await,
    );
    assert_eq!(again["canonicalWorkspaceKey"], hint);
    assert_eq!(again["mergedKeys"], json!([]));

    let report = json_call_ok(channel.call("listMigrationReports", args(vec![])).await);
    assert_eq!(report["rows"], json!([]));
}

#[tokio::test]
async fn resolve_single_variant_writes_alias_without_migration() {
    let tmp = TempDir::new("workspace-single");
    let paths = tmp.paths();
    {
        let db = open_workspace_db(&paths);
        insert_task(db.connection(), KEY_A, WORKSPACE_PATH, "task-a", 100, "{}");
    }
    let service = Arc::new(SourceServerWorkspaceService::with_options(make_options(
        &paths,
        vec!["m1"],
    )));
    let harness = Harness::new().await;
    register_source_server_workspace_channel(&harness.server, service);
    let channel = harness.channel(CHANNEL);

    let result = json_call_ok(
        channel
            .call(
                "resolveWorkspace",
                args(vec![json!({"workspacePath": WORKSPACE_PATH})]),
            )
            .await,
    );
    assert_eq!(result["canonicalWorkspaceKey"], KEY_A);
    assert_eq!(result["mergedKeys"], json!([]));
    assert!(result["migrationId"].is_null());
    let reports = json_call_ok(channel.call("listMigrationReports", args(vec![])).await);
    assert_eq!(reports["rows"], json!([]));
}

#[tokio::test]
async fn resolve_merges_variants_rekeys_tasks_and_reports_completed_migration() {
    let tmp = TempDir::new("workspace-merge");
    let paths = tmp.paths();
    seed_task_variants(&paths);
    write_config_file(&paths, KEY_A, "settings.json", "{\"theme\":\"dark\"}");
    write_config_file(&paths, KEY_B, "settings.json", "{\"theme\":\"dark\"}");
    let options = make_options(&paths, vec!["m1"]);
    let backup_root = options.backup_root.clone();
    let resolved_callbacks = Arc::new(std::sync::Mutex::new(Vec::new()));
    let resolved_callbacks_clone = Arc::clone(&resolved_callbacks);
    let options = options.with_on_resolved(move |path, key| {
        resolved_callbacks_clone
            .lock()
            .unwrap()
            .push((path.to_owned(), key.to_owned()));
    });
    let service = Arc::new(SourceServerWorkspaceService::with_options(options));
    let harness = Harness::new().await;
    register_source_server_workspace_channel(&harness.server, service);
    let channel = harness.channel(CHANNEL);

    let result = json_call_ok(
        channel
            .call(
                "resolveWorkspace",
                args(vec![json!({"workspacePath": WORKSPACE_PATH})]),
            )
            .await,
    );
    // key_b has newer activity (200 > 100) and becomes canonical.
    assert_eq!(result["canonicalWorkspaceKey"], KEY_B);
    assert_eq!(result["mergedKeys"], json!([KEY_A]));
    assert_eq!(result["migrationId"], "m1");
    assert_eq!(
        resolved_callbacks.lock().unwrap().as_slice(),
        &[(WORKSPACE_PATH.to_owned(), KEY_B.to_owned())]
    );

    // Task rows moved onto the canonical key.
    let db = open_workspace_db(&paths);
    let mut statement = db
        .connection()
        .prepare("SELECT workspace_key, task_id FROM tasks ORDER BY task_id")
        .unwrap();
    let rows: Vec<(String, String)> = statement
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap();
    assert_eq!(
        rows,
        vec![
            (KEY_B.to_owned(), "task-a".to_owned()),
            (KEY_B.to_owned(), "task-b".to_owned()),
        ]
    );
    let alias: String = db
        .connection()
        .query_row(
            "SELECT canonical_key FROM workspace_alias WHERE path = ?",
            params![WORKSPACE_PATH],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(alias, KEY_B);
    let (status, phase): (String, Option<String>) = db
        .connection()
        .query_row(
            "SELECT status, phase FROM workspace_migration_ledger WHERE migration_id = 'm1'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(status, "completed");
    assert_eq!(phase.as_deref(), Some("completed"));

    // Backups were created under the injected backup root.
    assert!(backup_root.join("m1").join("tasks-index.sqlite").exists());
    // Config file merged into the canonical config directory.
    assert!(session_config_dir(&paths, WORKSPACE_PATH, KEY_B)
        .join("settings.json")
        .exists());
    assert!(!session_config_dir(&paths, WORKSPACE_PATH, KEY_A).exists());

    let report = json_call_ok(channel.call("listMigrationReports", args(vec![])).await);
    let row = &report["rows"][0];
    assert_eq!(row["migrationId"], "m1");
    assert_eq!(row["workspacePath"], WORKSPACE_PATH);
    assert_eq!(row["canonicalKey"], KEY_B);
    assert_eq!(row["variantKeys"], json!([KEY_B, KEY_A]));
    assert_eq!(row["status"], "completed");
    assert_eq!(row["phase"], "completed");
    assert!(row["taskBackupPath"]
        .as_str()
        .unwrap()
        .ends_with("tasks-index.sqlite"));
    assert_eq!(row["conflicts"], json!([]));
    assert_eq!(
        number_u64(
            &channel
                .call("getFailedPathCount", args(vec![]))
                .await
                .unwrap()
        ),
        0
    );
    assert_eq!(
        number_u64(
            &channel
                .call("getAbandonedPathCount", args(vec![]))
                .await
                .unwrap()
        ),
        0
    );

    // Second resolve has nothing left to merge.
    let again = json_call_ok(
        channel
            .call(
                "resolveWorkspace",
                args(vec![json!({"workspacePath": WORKSPACE_PATH})]),
            )
            .await,
    );
    assert_eq!(again["canonicalWorkspaceKey"], KEY_B);
    assert_eq!(again["mergedKeys"], json!([]));
    assert!(again["migrationId"].is_null());
}

#[tokio::test]
async fn resolve_merges_session_database_and_creates_session_backup() {
    let tmp = TempDir::new("workspace-session");
    let paths = tmp.paths();
    seed_task_variants(&paths);
    {
        let session_path = paths.cli_db_file();
        std::fs::create_dir_all(session_path.parent().unwrap()).unwrap();
        let connection = Connection::open(&session_path).unwrap();
        connection
            .execute_batch(
                "CREATE TABLE session (\
                 id TEXT PRIMARY KEY, workspace_id TEXT, directory TEXT, path TEXT, time_updated INTEGER);\
                 INSERT INTO session VALUES('s1', 'remote:ssh:example.com:22:alice:/workspace/proj', '/workspace/proj', '/workspace/proj', 10);\
                 INSERT INTO session VALUES('s2', 'remote:ssh:example.com:2222:alice:/workspace/proj', '/workspace/proj', NULL, 20);",
            )
            .unwrap();
    }
    let options = make_options(&paths, vec!["m1"]);
    let backup_root = options.backup_root.clone();
    let service = Arc::new(SourceServerWorkspaceService::with_options(options));
    let harness = Harness::new().await;
    register_source_server_workspace_channel(&harness.server, service);
    let channel = harness.channel(CHANNEL);

    let result = json_call_ok(
        channel
            .call(
                "resolveWorkspace",
                args(vec![json!({"workspacePath": WORKSPACE_PATH})]),
            )
            .await,
    );
    assert_eq!(result["canonicalWorkspaceKey"], KEY_B);
    assert_eq!(result["mergedKeys"], json!([KEY_A]));

    let session = Connection::open(paths.cli_db_file()).unwrap();
    let mut statement = session
        .prepare("SELECT id, workspace_id FROM session ORDER BY id")
        .unwrap();
    let rows: Vec<(String, String)> = statement
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap();
    assert_eq!(
        rows,
        vec![
            ("s1".to_owned(), KEY_B.to_owned()),
            ("s2".to_owned(), KEY_B.to_owned()),
        ]
    );
    assert!(backup_root.join("m1").join("db.sqlite").exists());

    let report = json_call_ok(channel.call("listMigrationReports", args(vec![])).await);
    let row = &report["rows"][0];
    assert_eq!(row["status"], "completed");
    assert!(row["sessionBackupPath"]
        .as_str()
        .unwrap()
        .ends_with("db.sqlite"));
}

#[tokio::test]
async fn task_identity_conflict_fails_migration_and_reports_conflict() {
    let tmp = TempDir::new("workspace-task-conflict");
    let paths = tmp.paths();
    {
        let db = open_workspace_db(&paths);
        let conn = db.connection();
        insert_task(
            conn,
            KEY_A,
            WORKSPACE_PATH,
            "task-1",
            100,
            "{\"cronAutomationId\":\"cron-a\"}",
        );
        insert_task(
            conn,
            KEY_B,
            WORKSPACE_PATH,
            "task-1",
            200,
            "{\"cronAutomationId\":\"cron-b\"}",
        );
    }
    let service = Arc::new(SourceServerWorkspaceService::with_options(make_options(
        &paths,
        vec!["m1", "m2"],
    )));
    let harness = Harness::new().await;
    register_source_server_workspace_channel(&harness.server, service);
    let channel = harness.channel(CHANNEL);

    let error = channel
        .call(
            "resolveWorkspace",
            args(vec![json!({"workspacePath": WORKSPACE_PATH})]),
        )
        .await
        .unwrap_err();
    let rpc = rpc_error(&error);
    assert_eq!(
        rpc.code.as_ref().and_then(|value| value.as_str()),
        Some(WORKSPACE_TASK_IDENTITY_CONFLICT)
    );
    assert_eq!(
        number_u64(
            &channel
                .call("getFailedPathCount", args(vec![]))
                .await
                .unwrap()
        ),
        1
    );

    let report = json_call_ok(channel.call("listMigrationReports", args(vec![])).await);
    let rows = report["rows"].as_array().unwrap();
    assert_eq!(rows.len(), 1);
    let row = &rows[0];
    assert_eq!(row["migrationId"], "m1");
    assert_eq!(row["canonicalKey"], KEY_B);
    assert_eq!(row["variantKeys"], json!([KEY_B, KEY_A]));
    assert_eq!(row["status"], "failed");
    assert!(row["phase"].is_null());
    assert_eq!(row["errorCode"], WORKSPACE_TASK_IDENTITY_CONFLICT);
    let conflict = &row["conflicts"][0];
    assert_eq!(conflict["kind"], "task-identity");
    assert_eq!(conflict["key"], "task-1");
    assert_eq!(conflict["taskId"], "task-1");
    assert_eq!(conflict["sourceKey"], KEY_A);
    assert_eq!(conflict["canonicalKey"], KEY_B);
    assert_eq!(conflict["reason"], "task-identity-metadata-conflict");

    // Re-resolving with the same conflict reuses the failed ledger entry.
    let error = channel
        .call(
            "resolveWorkspace",
            args(vec![json!({"workspacePath": WORKSPACE_PATH})]),
        )
        .await
        .unwrap_err();
    assert_eq!(
        rpc_error(&error)
            .code
            .as_ref()
            .and_then(|value| value.as_str()),
        Some(WORKSPACE_TASK_IDENTITY_CONFLICT)
    );
    let report = json_call_ok(channel.call("listMigrationReports", args(vec![])).await);
    assert_eq!(report["rows"].as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn config_conflict_abandon_divergence_and_retry_flow() {
    let tmp = TempDir::new("workspace-config-conflict");
    let paths = tmp.paths();
    seed_task_variants(&paths);
    write_config_file(&paths, KEY_A, "settings.json", "{\"theme\":\"light\"}");
    write_config_file(&paths, KEY_B, "settings.json", "{\"theme\":\"dark\"}");
    let service = Arc::new(SourceServerWorkspaceService::with_options(make_options(
        &paths,
        vec!["m1", "m2"],
    )));
    let harness = Harness::new().await;
    register_source_server_workspace_channel(&harness.server, service);
    let channel = harness.channel(CHANNEL);

    let error = channel
        .call(
            "resolveWorkspace",
            args(vec![json!({"workspacePath": WORKSPACE_PATH})]),
        )
        .await
        .unwrap_err();
    assert_eq!(
        rpc_error(&error)
            .code
            .as_ref()
            .and_then(|value| value.as_str()),
        Some(WORKSPACE_CONFIG_FILE_CONFLICT)
    );
    assert_eq!(
        number_u64(
            &channel
                .call("getFailedPathCount", args(vec![]))
                .await
                .unwrap()
        ),
        1
    );
    let report = json_call_ok(channel.call("listMigrationReports", args(vec![])).await);
    let row = &report["rows"][0];
    assert_eq!(row["status"], "failed");
    assert_eq!(row["errorCode"], WORKSPACE_CONFIG_FILE_CONFLICT);
    assert_eq!(row["canonicalKey"], KEY_B);
    let conflict = &row["conflicts"][0];
    assert_eq!(conflict["kind"], "config-file");
    assert_eq!(conflict["key"], "settings.json");
    assert_eq!(conflict["relativePath"], "settings.json");
    assert_eq!(conflict["sourceKey"], KEY_A);
    assert_eq!(conflict["canonicalKey"], KEY_B);

    // Abandon marks the ledger abandoned, aliases the canonical key and stores
    // the activity baseline.
    let abandoned_report = json_call_ok(
        channel
            .call(
                "abandonFailedWorkspace",
                args(vec![
                    json!({"workspacePath": WORKSPACE_PATH, "migrationId": "m1"}),
                ]),
            )
            .await,
    );
    let row = &abandoned_report["rows"][0];
    assert_eq!(row["status"], "abandoned");
    assert_eq!(row["abandonedTrigger"], "user");
    assert!(row["abandonedAt"].as_f64().is_some());
    assert_eq!(
        number_u64(
            &channel
                .call("getFailedPathCount", args(vec![]))
                .await
                .unwrap()
        ),
        0
    );
    assert_eq!(
        number_u64(
            &channel
                .call("getAbandonedPathCount", args(vec![]))
                .await
                .unwrap()
        ),
        1
    );

    // Normal resolution after abandon returns the abandoned canonical key.
    let resolved = json_call_ok(
        channel
            .call(
                "resolveWorkspace",
                args(vec![json!({"workspacePath": WORKSPACE_PATH})]),
            )
            .await,
    );
    assert_eq!(resolved["canonicalWorkspaceKey"], KEY_B);
    assert_eq!(resolved["mergedKeys"], json!([]));
    assert!(resolved["migrationId"].is_null());

    // Mutating an abandoned variant is detected as divergence.
    {
        let db = open_workspace_db(&paths);
        insert_task(
            db.connection(),
            KEY_A,
            WORKSPACE_PATH,
            "task-new",
            300,
            "{}",
        );
    }
    let report = json_call_ok(channel.call("listMigrationReports", args(vec![])).await);
    assert_eq!(report["rows"][0]["status"], "abandoned-diverged");

    // Resolve the config conflict and retry: the migration completes as m2.
    write_config_file(&paths, KEY_A, "settings.json", "{\"theme\":\"dark\"}");
    let retried = json_call_ok(
        channel
            .call(
                "retryWorkspaceMigration",
                args(vec![
                    json!({"workspacePath": WORKSPACE_PATH, "migrationId": "m1"}),
                ]),
            )
            .await,
    );
    let rows = retried["rows"].as_array().unwrap();
    let latest = rows
        .iter()
        .find(|row| row["migrationId"] == "m2")
        .expect("retry outcome row");
    assert_eq!(latest["status"], "completed");
    assert_eq!(latest["canonicalKey"], KEY_B);
    assert_eq!(latest["mergedKeys"], Json::Null);
    assert_eq!(
        number_u64(
            &channel
                .call("getFailedPathCount", args(vec![]))
                .await
                .unwrap()
        ),
        0
    );
    assert_eq!(
        number_u64(
            &channel
                .call("getAbandonedPathCount", args(vec![]))
                .await
                .unwrap()
        ),
        0
    );
    let report = json_call_ok(channel.call("listMigrationReports", args(vec![])).await);
    let abandoned = report["rows"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["migrationId"] == "m1")
        .unwrap();
    // The abandoned ledger entry keeps reporting divergence after its variant
    // activity changed, even though the retry completed under a new migration.
    assert_eq!(abandoned["status"], "abandoned-diverged");
    let completed = report["rows"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["migrationId"] == "m2")
        .unwrap();
    assert_eq!(completed["status"], "completed");
    assert_eq!(completed["variantKeys"], json!([KEY_B, KEY_A]));
    let db = open_workspace_db(&paths);
    let count: i64 = db
        .connection()
        .query_row(
            "SELECT COUNT(*) FROM tasks WHERE workspace_key = ? AND workspace_path = ?",
            params![KEY_B, WORKSPACE_PATH],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(count, 3);
}

#[tokio::test]
async fn abandon_and_retry_fail_when_no_failed_migration_exists() {
    let tmp = TempDir::new("workspace-abandon-missing");
    let paths = tmp.paths();
    let service = Arc::new(SourceServerWorkspaceService::with_options(make_options(
        &paths,
        vec!["m1"],
    )));
    let harness = Harness::new().await;
    register_source_server_workspace_channel(&harness.server, service);
    let channel = harness.channel(CHANNEL);

    let error = channel
        .call(
            "abandonFailedWorkspace",
            args(vec![json!({"workspacePath": WORKSPACE_PATH})]),
        )
        .await
        .unwrap_err();
    assert!(rpc_error(&error)
        .message
        .contains("No failed Source Server migration for path"));

    let error = channel
        .call(
            "retryWorkspaceMigration",
            args(vec![json!({"workspacePath": WORKSPACE_PATH})]),
        )
        .await
        .unwrap_err();
    assert!(rpc_error(&error)
        .message
        .contains("No retryable Source Server migration for path"));
}

#[tokio::test]
async fn workspace_service_and_channel_share_resolution_results() {
    let tmp = TempDir::new("workspace-shared");
    let paths = tmp.paths();
    seed_task_variants(&paths);
    let options = make_options(&paths, vec!["m1"]);
    let service = Arc::new(SourceServerWorkspaceService::with_options(options.clone()));
    let direct = service
        .resolve_workspace(&ResolveWorkspaceRequest {
            workspace_path: WORKSPACE_PATH.to_owned(),
            legacy_route_hint: None,
        })
        .unwrap();
    assert_eq!(direct.canonical_workspace_key, KEY_B);
    assert_eq!(direct.merged_keys, vec![KEY_A.to_owned()]);
    assert_eq!(direct.migration_id.as_deref(), Some("m1"));
    assert_eq!(service.get_failed_path_count().unwrap(), 0);
    assert_eq!(service.get_abandoned_path_count().unwrap(), 0);
    assert_eq!(service.list_migration_reports().unwrap().rows.len(), 1);
    let _ = options;
    let _ = Path::new("");
}
