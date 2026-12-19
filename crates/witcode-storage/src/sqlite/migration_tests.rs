use std::fs;
use std::path::Path;

use rusqlite::{params, Connection};
use tempfile::TempDir;

use super::integrity::{
    check_tasks_index_integrity, prove_recovery_group, reconcile_recovery_group,
    verify_migration_target_database, verify_task_database, verify_tasks_index_storage_integrity,
};
use super::migrations::{migration_checksum, run_migrations, MigrationJournal, MigrationOptions};
use super::project_migrations::project_storage_migrations;
use super::session_db::{session_migrations, SessionDatabase, SessionDatabaseOptions};
use super::sql_consts::expected_checksums;
use super::tasks_index::{
    has_tasks_index_wal_frames, tasks_migrations, TasksIndexDatabase, TasksIndexOptions,
    TasksMigrationScope,
};
use crate::error::StorageError;

fn assert_checksums(label: &str, actual: &[(String, String)], expected: &[(&str, &str)]) {
    assert_eq!(
        actual.len(),
        expected.len(),
        "{label}: migration count mismatch"
    );
    for ((id, checksum), (expected_id, expected_checksum)) in actual.iter().zip(expected) {
        assert_eq!(id, expected_id, "{label}: migration id/order mismatch");
        assert_eq!(
            checksum, expected_checksum,
            "{label}: checksum mismatch for {id}"
        );
    }
}

fn actual_checksums(migrations: &[super::migrations::SqliteMigration]) -> Vec<(String, String)> {
    migrations
        .iter()
        .map(|m| (m.id.to_string(), migration_checksum(&m.sql)))
        .collect()
}

#[test]
fn migration_checksums_match_upstream_42() {
    assert_checksums(
        "tasks base",
        &actual_checksums(&tasks_migrations(TasksMigrationScope::Base)),
        expected_checksums::TASKS_BASE,
    );
    assert_checksums(
        "tasks controller-remote",
        &actual_checksums(&tasks_migrations(TasksMigrationScope::ControllerRemote)),
        expected_checksums::TASKS_CONTROLLER_REMOTE,
    );
    assert_checksums(
        "tasks source-server",
        &actual_checksums(&tasks_migrations(TasksMigrationScope::SourceServer)),
        expected_checksums::TASKS_SOURCE_SERVER,
    );
    assert_checksums(
        "project storage",
        &actual_checksums(&project_storage_migrations()),
        expected_checksums::PROJECT_STORAGE,
    );
    assert_checksums(
        "cli session",
        &actual_checksums(&session_migrations()),
        expected_checksums::CLI_SESSION,
    );
    assert_eq!(project_storage_migrations().len(), 8);
    assert_eq!(session_migrations().len(), 27);
}

fn list_user_tables(conn: &Connection) -> Vec<String> {
    let mut statement = conn
        .prepare(
            "SELECT name FROM sqlite_master WHERE type='table' \
             AND name NOT LIKE 'sqlite_%' ORDER BY name",
        )
        .unwrap();
    statement
        .query_map([], |row| row.get::<_, String>(0))
        .unwrap()
        .map(|r| r.unwrap())
        .collect()
}

#[test]
fn tasks_database_fresh_open_migrations_and_roundtrip() {
    let dir = TempDir::new().unwrap();
    let db_path = dir.path().join("v2").join("tasks-index.sqlite");
    let backup_dir = dir.path().join("backup");
    let mut options = TasksIndexOptions {
        backup_directories: vec![backup_dir.clone()],
        busy_timeout_ms: 1000,
        now_ms: Some(1_700_000_000_000),
        ..TasksIndexOptions::default()
    };
    let db = TasksIndexDatabase::open(&db_path, options.clone()).unwrap();
    assert_eq!(db.tasks_migration().applied.len(), 6);
    assert_eq!(db.project_migration().applied.len(), 8);
    let conn = db.connection();
    let tasks_ledger = db.applied_tasks_migrations().unwrap();
    assert_eq!(tasks_ledger.len(), 6);
    assert_eq!(tasks_ledger[0].1, expected_checksums::TASKS_BASE[0].1);
    let project_ledger = db.applied_schema_migrations().unwrap();
    assert_eq!(project_ledger.len(), 8);
    assert_eq!(project_ledger[0].0, "0005_projects");
    assert_eq!(
        project_ledger[0].1,
        expected_checksums::PROJECT_STORAGE[0].1
    );
    assert_eq!(project_ledger[0].2.as_deref(), Some("3.12.0"));

    let tables = list_user_tables(conn);
    for expected in [
        "tasks_schema_migration",
        "schema_migration",
        "tasks",
        "task_groups",
        "task_group_members",
        "task_group_view_node_orders",
        "task_group_workspace_bootstraps",
        "automations",
        "automation_runs",
        "off_peak_tasks",
        "task_group_admissions",
        "task_purge",
        "hosts",
        "projects",
        "project_roots",
        "remote_project_entries",
        "session_creation_commands",
    ] {
        assert!(tables.contains(&expected.to_string()), "missing {expected}");
    }
    // Local desktop startup (base + project-storage) yields 17 application tables.
    assert_eq!(tables.len(), 17, "unexpected table set: {tables:?}");
    let total_tables: i64 = conn
        .query_row(
            "SELECT count(*) FROM sqlite_master WHERE type='table'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(total_tables, 17);

    // Core task row round-trip.
    conn.execute(
        "INSERT INTO tasks (workspace_key, workspace_path, task_id, title, task_status, created_at, updated_at, pinned) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 1)",
        params!["ws-key", "/workspace", "task-1", "My task", "idle", 100i64, 200i64],
    )
    .unwrap();
    let row: (String, Option<String>, Option<String>, i64) = conn
        .query_row(
            "SELECT title, host_id, root_path, pinned FROM tasks WHERE workspace_key='ws-key' AND task_id='task-1'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .unwrap();
    assert_eq!(row.0, "My task");
    assert_eq!(row.3, 1);
    conn.execute(
        "UPDATE tasks SET archived=1, updated_at=300 WHERE workspace_key='ws-key' AND task_id='task-1'",
        [],
    )
    .unwrap();
    let updated: i64 = conn
        .query_row(
            "SELECT updated_at FROM tasks WHERE task_id='task-1'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(updated, 300);

    // Project default host is seeded by reconcile/migration.
    let local_hosts: i64 = conn
        .query_row(
            "SELECT count(*) FROM hosts WHERE host_id='local'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert!(
        local_hosts >= 1 || {
            let hosts: Vec<String> = conn
                .prepare("SELECT host_id FROM hosts")
                .unwrap()
                .query_map([], |r| r.get(0))
                .unwrap()
                .map(|r| r.unwrap())
                .collect();
            !hosts.is_empty()
        }
    );
    db.close().unwrap();

    // Re-open is idempotent: no pending migrations and no new backup.
    options.now_ms = Some(1_700_000_001_000);
    let db2 = TasksIndexDatabase::open(&db_path, options).unwrap();
    assert!(db2.tasks_migration().applied.is_empty());
    assert!(db2.project_migration().applied.is_empty());
    assert!(db2.tasks_migration().backup_path.is_none());
    assert!(db2.project_migration().backup_path.is_none());
    assert_eq!(db2.applied_tasks_migrations().unwrap().len(), 6);
    assert_eq!(db2.applied_schema_migrations().unwrap().len(), 8);
    let count: i64 = db2
        .connection()
        .query_row(
            "SELECT count(*) FROM tasks WHERE task_id='task-1'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(count, 1);
    db2.close().unwrap();
}

#[test]
fn tasks_database_upgrades_legacy_rows_and_writes_backup() {
    let dir = TempDir::new().unwrap();
    let db_path = dir.path().join("tasks-index.sqlite");
    {
        let conn = Connection::open(&db_path).unwrap();
        conn.busy_timeout(std::time::Duration::from_millis(1000))
            .unwrap();
        conn.execute_batch(
            "PRAGMA foreign_keys=ON; PRAGMA journal_mode=WAL; PRAGMA synchronous=NORMAL;",
        )
        .unwrap();
        let all = tasks_migrations(TasksMigrationScope::Base);
        let subset = vec![all[0].clone()];
        let options = MigrationOptions {
            database: "tasks_schema".to_string(),
            journal: MigrationJournal::TasksSchema,
            transaction_open: false,
            backup_directories: Vec::new(),
            now_ms: Some(1_700_000_000_000),
        };
        let result = run_migrations(
            &conn,
            &subset,
            &options,
            &super::context::MigrationContext::default(),
        )
        .unwrap();
        assert_eq!(result.applied.len(), 1);
        conn.execute(
            "INSERT INTO automations \
             (automation_id, title, cron_expr, prompt, model, provider, thought_level, workspace_key, workspace_path, created_at, updated_at) \
             VALUES ('auto-1', 'A', '0 * * * *', 'do it', 'builtin:bigmodel/glm-4.6$high', NULL, NULL, 'ws-1', '/ws', 1, 1)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO automations \
             (automation_id, title, cron_expr, prompt, model, provider, thought_level, workspace_key, workspace_path, created_at, updated_at) \
             VALUES ('auto-2', 'B', '0 * * * *', 'do it', 'custom:acme%2Fteam%3Aops:model-x', NULL, 'low', 'ws-1', '/ws', 1, 1)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO tasks (workspace_key, workspace_path, task_id, title, task_status, created_at, updated_at) \
             VALUES ('ws-1', '/ws', 'legacy-task', 'Legacy', 'completed', 10, 20)",
            [],
        )
        .unwrap();
    }
    let backup_dir = dir.path().join("backup");
    let options = TasksIndexOptions {
        backup_directories: vec![backup_dir.clone()],
        now_ms: Some(1_700_000_000_500),
        ..TasksIndexOptions::default()
    };
    let db = TasksIndexDatabase::open(&db_path, options).unwrap();
    assert!(db
        .tasks_migration()
        .applied
        .iter()
        .any(|id| id == "0002_provider_selection"));
    let conn = db.connection();
    let selection1: Option<String> = conn
        .query_row(
            "SELECT model_selection FROM automations WHERE automation_id='auto-1'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(
        selection1.as_deref(),
        Some(
            r#"{"providerId":"bigmodel-api","modelId":"glm-4.6","options":{"reasoningLevel":"high"}}"#
        )
    );
    let selection2: Option<String> = conn
        .query_row(
            "SELECT model_selection FROM automations WHERE automation_id='auto-2'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(
        selection2.as_deref(),
        Some(
            r#"{"providerId":"acme/team:ops","modelId":"model-x","options":{"reasoningLevel":"low"}}"#
        )
    );
    let task: (Option<String>, Option<String>, Option<String>, i64) = conn
        .query_row(
            "SELECT host_id, root_path, cli_title_source, handoff_pending FROM tasks WHERE task_id='legacy-task'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .unwrap();
    assert!(task.0.is_some(), "legacy task host should be assigned");
    assert_eq!(task.1.as_deref(), Some("/ws"));
    assert_eq!(task.2.as_deref(), Some("default"));
    assert!(
        task.3 & 8 != 0,
        "ownership-decided handoff bit should be set, got {}",
        task.3
    );

    // Backup directories (base + project storage) contain valid v2 manifests and a database copy.
    let mut found_manifests = 0;
    for entry in fs::read_dir(&backup_dir).unwrap() {
        let path = entry.unwrap().path();
        let manifest_path = path.join("backup.json");
        if manifest_path.is_file() {
            let manifest: serde_json::Value =
                serde_json::from_str(&fs::read_to_string(&manifest_path).unwrap()).unwrap();
            assert_eq!(manifest["version"], 2);
            assert!(path.join("tables.sqlite").is_file());
            found_manifests += 1;
        }
    }
    assert!(
        found_manifests >= 1,
        "expected at least one migration backup"
    );
    db.close().unwrap();
}

#[test]
fn tasks_database_checksum_mismatch_is_detected() {
    let dir = TempDir::new().unwrap();
    let db_path = dir.path().join("tasks-index.sqlite");
    {
        let db = TasksIndexDatabase::open(&db_path, TasksIndexOptions::default()).unwrap();
        db.connection()
            .execute(
                "UPDATE tasks_schema_migration SET checksum='tampered' WHERE id='0001_adopt_task_schema'",
                [],
            )
            .unwrap();
        db.close().unwrap();
    }
    let error = match TasksIndexDatabase::open(&db_path, TasksIndexOptions::default()) {
        Ok(db) => {
            db.close().unwrap();
            panic!("expected checksum mismatch");
        }
        Err(error) => error,
    };
    assert!(matches!(
        error,
        StorageError::MigrationChecksumMismatch { .. }
    ));
    assert_eq!(error.code(), Some("checksum_mismatch"));
}

#[test]
fn integrity_checks_and_recovery_group_work_on_real_files() {
    let dir = TempDir::new().unwrap();
    let db_path = dir.path().join("tasks-index.sqlite");
    let db = TasksIndexDatabase::open(&db_path, TasksIndexOptions::default()).unwrap();
    let conn = db.connection();
    let repaired = check_tasks_index_integrity(conn).unwrap();
    assert!(repaired.is_empty());
    let tables = list_user_tables(conn);
    assert!(tables.contains(&"tasks".to_string()));
    db.close().unwrap();

    let identity = verify_task_database(&db_path, true).unwrap();
    assert!(identity.is_some());
    assert!(!dir.path().join("tasks-index.sqlite-wal").exists());
    assert!(!dir.path().join("tasks-index.sqlite-shm").exists());
    assert!(!dir.path().join("tasks-index.sqlite-journal").exists());
    assert_eq!(
        verify_migration_target_database(dir.path()).unwrap(),
        identity
    );
    let repaired = verify_tasks_index_storage_integrity(&db_path, Some(1000)).unwrap();
    assert!(repaired.is_empty());
    assert!(
        verify_task_database(&dir.path().join("missing.sqlite"), true)
            .unwrap()
            .is_none()
    );

    // Missing main file with a sidecar is corrupt.
    let sidecar_dir = TempDir::new().unwrap();
    fs::write(sidecar_dir.path().join("tasks-index.sqlite-wal"), b"wal").unwrap();
    let err =
        verify_task_database(&sidecar_dir.path().join("tasks-index.sqlite"), true).unwrap_err();
    assert!(matches!(err, StorageError::CorruptStorage(_)));
    // Preserve-target check rejects WAL without SHM.
    fs::write(dir.path().join("tasks-index.sqlite-wal"), b"fake-wal").unwrap();
    let err = verify_task_database(&db_path, true).unwrap_err();
    assert!(matches!(err, StorageError::CorruptStorage(_)));
    fs::remove_file(dir.path().join("tasks-index.sqlite-wal")).unwrap();

    // Garbage database file fails verification.
    let corrupt_dir = TempDir::new().unwrap();
    let corrupt_path = corrupt_dir.path().join("bad.sqlite");
    fs::write(&corrupt_path, vec![0x41u8; 4096]).unwrap();
    let err = verify_task_database(&corrupt_path, false).unwrap_err();
    assert!(matches!(err, StorageError::CorruptStorage(_)));

    // Recovery group hard-link archive then verify archived copy.
    let live_dir = TempDir::new().unwrap();
    let group_root = live_dir.path().join("live");
    let recovery_dir = live_dir.path().join("recovery");
    fs::create_dir_all(&group_root).unwrap();
    fs::write(group_root.join("tasks-index.sqlite"), b"database-bytes").unwrap();
    fs::write(group_root.join("tasks-index.sqlite-wal"), b"wal-bytes").unwrap();
    let group = prove_recovery_group(&group_root).unwrap();
    assert!(group[0].is_some());
    assert!(group[1].is_some());
    assert!(group[2].is_none());
    reconcile_recovery_group(&group_root, &recovery_dir, &group, false).unwrap();
    assert!(!group_root.join("tasks-index.sqlite").exists());
    assert!(recovery_dir.join("tasks-index.sqlite").is_file());
    assert_eq!(
        fs::read(recovery_dir.join("tasks-index.sqlite-wal")).unwrap(),
        b"wal-bytes"
    );
    reconcile_recovery_group(&group_root, &recovery_dir, &group, true).unwrap();
}

#[test]
fn wal_frame_detection_handles_header_and_empty_cases() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("tasks-index.sqlite");
    assert!(!has_tasks_index_wal_frames(&path).unwrap());
    fs::write(&path, b"main").unwrap();
    // Header only (32 bytes) means no frames.
    let mut header = vec![0u8; 32];
    header[8..12].copy_from_slice(&4096u32.to_be_bytes());
    fs::write(dir.path().join("tasks-index.sqlite-wal"), &header).unwrap();
    assert!(!has_tasks_index_wal_frames(&path).unwrap());
    // Page size 4096 + one frame header => true.
    let mut full = header.clone();
    full.extend(std::iter::repeat_n(0u8, 24 + 4096));
    fs::write(dir.path().join("tasks-index.sqlite-wal"), &full).unwrap();
    assert!(has_tasks_index_wal_frames(&path).unwrap());
    // Invalid page size with trailing bytes reports true (defer to SQLite recovery).
    let mut bad = vec![0u8; 100];
    bad[8..12].copy_from_slice(&17u32.to_be_bytes());
    fs::write(dir.path().join("tasks-index.sqlite-wal"), &bad).unwrap();
    assert!(has_tasks_index_wal_frames(&path).unwrap());
}

fn create_partial_session_db(path: &Path, applied_count: usize) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    let conn = Connection::open(path).unwrap();
    conn.busy_timeout(std::time::Duration::from_millis(1000))
        .unwrap();
    conn.execute_batch(
        "PRAGMA foreign_keys=ON; PRAGMA journal_mode=WAL; PRAGMA synchronous=NORMAL;",
    )
    .unwrap();
    let all = session_migrations();
    let subset = all[..applied_count].to_vec();
    let options = MigrationOptions {
        database: "cli".to_string(),
        journal: MigrationJournal::Schema {
            applied_at_column: "time_applied",
        },
        transaction_open: false,
        backup_directories: Vec::new(),
        now_ms: Some(1_700_000_000_000),
    };
    let result = run_migrations(
        &conn,
        &subset,
        &options,
        &super::context::MigrationContext::default(),
    )
    .unwrap();
    assert_eq!(result.applied.len(), applied_count);
}

#[test]
fn session_database_fresh_open_and_crud_roundtrip() {
    let dir = TempDir::new().unwrap();
    let db_path = dir.path().join("cli").join("db").join("db.sqlite");
    let result = SessionDatabase::open_default(&db_path).unwrap();
    assert_eq!(result.migration.applied.len(), 27);
    // Fresh database has no existing tables, so no backup is written.
    assert!(result.migration.backup_path.is_none());
    let db = result.database;
    let ids = db.applied_migration_ids().unwrap();
    assert_eq!(ids.len(), 27);
    assert_eq!(ids[0], "0001_base_session_store");
    assert_eq!(ids[26], "0027_session_owner_project_path");

    // WAL + foreign_keys are enabled.
    let journal_mode: String = db
        .connection()
        .query_row("PRAGMA journal_mode", [], |row| row.get(0))
        .unwrap();
    assert_eq!(journal_mode.to_ascii_lowercase(), "wal");
    let foreign_keys: i64 = db
        .connection()
        .query_row("PRAGMA foreign_keys", [], |row| row.get(0))
        .unwrap();
    assert_eq!(foreign_keys, 1);

    // 0023 soft-delete outcome columns and 0025 permanent-deletion schema/triggers exist.
    let session_columns = {
        let mut stmt = db
            .connection()
            .prepare("PRAGMA table_info(session)")
            .unwrap();
        stmt.query_map([], |row| row.get::<_, String>(1))
            .unwrap()
            .map(|r| r.unwrap())
            .collect::<Vec<_>>()
    };
    for column in ["time_deleted", "last_outcome", "owner_project_path"] {
        assert!(
            session_columns.contains(&column.to_string()),
            "missing session.{column}"
        );
    }
    let table_count: i64 = db
        .connection()
        .query_row(
            "SELECT count(*) FROM sqlite_master WHERE type='table' AND name IN ('session_purge','session_runtime_presence')",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(table_count, 2);
    let trigger_count: i64 = db
        .connection()
        .query_row(
            "SELECT count(*) FROM sqlite_master WHERE type='trigger'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert!(
        trigger_count > 50,
        "expected permanent deletion triggers, got {trigger_count}"
    );

    // Session/message/part/todo/entry CRUD round-trip.
    let conn = db.connection();
    conn.execute(
        "INSERT INTO session (id, project_id, slug, directory, title, version, time_created, time_updated) \
         VALUES ('s1', 'p1', 'slug', '/workspace', 'Title', '4.2.0', 1, 1)",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO message (id, session_id, time_created, time_updated, data) VALUES ('m1', 's1', 1, 1, '{\"role\":\"user\"}')",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO part (id, message_id, session_id, time_created, time_updated, data) VALUES ('pt1', 'm1', 's1', 1, 1, '{\"type\":\"text\"}')",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO todo (session_id, content, status, priority, position, time_created, time_updated) VALUES ('s1','do','pending','high',0,1,1)",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO session_entry (id, session_id, type, time_created, time_updated, data) VALUES ('e1','s1','summary',1,1,'{}')",
        [],
    )
    .unwrap();
    let title: String = conn
        .query_row("SELECT title FROM session WHERE id='s1'", [], |r| r.get(0))
        .unwrap();
    assert_eq!(title, "Title");
    let message_data: String = conn
        .query_row("SELECT data FROM message WHERE id='m1'", [], |r| r.get(0))
        .unwrap();
    assert_eq!(message_data, "{\"role\":\"user\"}");

    // Foreign keys are enforced.
    let fk_error = conn
        .execute(
            "INSERT INTO message (id, session_id, time_created, time_updated, data) VALUES ('bad','missing',1,1,'{}')",
            [],
        )
        .unwrap_err();
    assert!(fk_error.to_string().to_lowercase().contains("foreign key"));

    // ON DELETE CASCADE removes messages/parts/todos/entries.
    conn.execute("DELETE FROM session WHERE id='s1'", [])
        .unwrap();
    let messages: i64 = conn
        .query_row("SELECT count(*) FROM message", [], |r| r.get(0))
        .unwrap();
    let parts: i64 = conn
        .query_row("SELECT count(*) FROM part", [], |r| r.get(0))
        .unwrap();
    let todos: i64 = conn
        .query_row("SELECT count(*) FROM todo", [], |r| r.get(0))
        .unwrap();
    assert_eq!((messages, parts, todos), (0, 0, 0));
    db.close().unwrap();

    // Reopen is idempotent and creates no backup.
    let reopened = SessionDatabase::open_default(&db_path).unwrap();
    assert!(reopened.migration.applied.is_empty());
    assert!(reopened.migration.backup_path.is_none());
    reopened.database.close().unwrap();
}

#[test]
fn session_database_upgrades_old_version_with_backup_and_idempotent_0025() {
    let dir = TempDir::new().unwrap();
    let db_path = dir.path().join("cli").join("db").join("db.sqlite");
    create_partial_session_db(&db_path, 22);
    // Seed a row that must survive the remaining migrations.
    {
        let conn = Connection::open(&db_path).unwrap();
        conn.execute(
            "INSERT INTO session (id, project_id, slug, directory, title, version, time_created, time_updated) \
             VALUES ('keep', 'p1', 's', '/w', 'Keep', '0.16.5', 1, 1)",
            [],
        )
        .unwrap();
    }
    let result = SessionDatabase::open(&db_path, &SessionDatabaseOptions::new()).unwrap();
    assert_eq!(result.migration.applied.len(), 5);
    assert_eq!(
        result.migration.applied,
        vec![
            "0023_session_soft_delete_outcome",
            "0024_session_database_identity",
            "0025_session_permanent_deletion",
            "0026_dwf_run_parent_session_index",
            "0027_session_owner_project_path",
        ]
    );
    let backup_path = result
        .migration
        .backup_path
        .clone()
        .expect("backup should be created");
    assert!(backup_path.join("tables.sqlite").is_file());
    let manifest: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(backup_path.join("backup.json")).unwrap())
            .unwrap();
    assert_eq!(manifest["version"], 2);
    assert_eq!(manifest["database"], "cli");
    assert_eq!(manifest["journalTable"], "schema_migration");
    assert_eq!(manifest["migrations"].as_array().unwrap().len(), 5);
    let backup_conn = Connection::open(backup_path.join("tables.sqlite")).unwrap();
    let backed_up_title: String = backup_conn
        .query_row("SELECT title FROM session WHERE id='keep'", [], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(backed_up_title, "Keep");
    drop(backup_conn);

    let database = result.database;
    let title: String = database
        .connection()
        .query_row("SELECT title FROM session WHERE id='keep'", [], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(title, "Keep");
    let new_columns: i64 = database
        .connection()
        .query_row(
            "SELECT count(*) FROM pragma_table_info('session') \
             WHERE name IN ('time_deleted','last_outcome','owner_project_path')",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(new_columns, 3);
    database.close().unwrap();
}

#[test]
fn session_database_checksum_tamper_fails() {
    let dir = TempDir::new().unwrap();
    let db_path = dir.path().join("db.sqlite");
    let opened = SessionDatabase::open(&db_path, &SessionDatabaseOptions::new()).unwrap();
    opened
        .database
        .connection()
        .execute(
            "UPDATE schema_migration SET checksum='tampered' WHERE id='0001_base_session_store'",
            [],
        )
        .unwrap();
    opened.database.close().unwrap();
    let error = SessionDatabase::open(&db_path, &SessionDatabaseOptions::new()).unwrap_err();
    assert!(matches!(
        error,
        StorageError::MigrationChecksumMismatch { .. }
    ));
    assert_eq!(error.code(), Some("checksum_mismatch"));
}

#[test]
fn tasks_all_scopes_apply_controller_remote_and_source_server_migrations() {
    let dir = TempDir::new().unwrap();
    let backup_dir = dir.path().join("backup");
    let conn = Connection::open_in_memory().unwrap();
    let context = super::context::MigrationContext::default();
    let options = super::tasks_index::TasksMigrationOptions {
        backup_directories: vec![backup_dir.clone()],
        transaction_open: false,
        now_ms: Some(1_700_000_000_000),
        context: context.clone(),
    };
    // Base scope creates 8 task tables + task_group_admissions (0006) + task_purge (0007).
    let base = super::tasks_index::run_tasks_database_migrations(
        &conn,
        TasksMigrationScope::Base,
        &options,
    )
    .unwrap();
    assert_eq!(base.applied.len(), 6);
    // Controller-remote scope adds controller_remote_identity_migrations.
    let controller = super::tasks_index::run_tasks_database_migrations(
        &conn,
        TasksMigrationScope::ControllerRemote,
        &options,
    )
    .unwrap();
    assert_eq!(controller.applied, vec!["0004_controller_remote_identity"]);
    // Source-server scope adds workspace_alias/version/ledger/conflicts tables.
    let source = super::tasks_index::run_tasks_database_migrations(
        &conn,
        TasksMigrationScope::SourceServer,
        &options,
    )
    .unwrap();
    assert_eq!(source.applied, vec!["0005_source_server_workspace_schema"]);
    assert!(super::tasks_index::are_tasks_database_migrations_applied(
        &conn,
        TasksMigrationScope::Base
    )
    .unwrap());
    assert!(super::tasks_index::are_tasks_database_migrations_applied(
        &conn,
        TasksMigrationScope::ControllerRemote
    )
    .unwrap());
    assert!(super::tasks_index::are_tasks_database_migrations_applied(
        &conn,
        TasksMigrationScope::SourceServer
    )
    .unwrap());
    let tables = list_user_tables(&conn);
    // 10 base tables (incl task journal) + 1 controller-remote + 4 source-server + 2 project journals?
    // In-memory DB has base (10 incl tasks_schema_migration) + controller (1) + source-server (4) = 15 tables here.
    for table in [
        "controller_remote_identity_migrations",
        "workspace_alias",
        "workspace_migration_schema_version",
        "workspace_migration_ledger",
        "workspace_migration_conflicts",
    ] {
        assert!(
            tables.contains(&table.to_string()),
            "missing {table} in {tables:?}"
        );
    }
    // Ledger entries store the expected upstream checksums.
    let ledger: Vec<(String, String)> = conn
        .prepare("SELECT id, checksum FROM tasks_schema_migration ORDER BY rowid")
        .unwrap()
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .unwrap()
        .map(|r| r.unwrap())
        .collect();
    let mut all_expected: Vec<(String, String)> = Vec::new();
    for (id, checksum) in expected_checksums::TASKS_BASE
        .iter()
        .chain(expected_checksums::TASKS_CONTROLLER_REMOTE.iter())
        .chain(expected_checksums::TASKS_SOURCE_SERVER.iter())
    {
        all_expected.push((id.to_string(), checksum.to_string()));
    }
    assert_eq!(ledger, all_expected);
    // Re-running every scope is idempotent.
    for scope in [
        TasksMigrationScope::Base,
        TasksMigrationScope::ControllerRemote,
        TasksMigrationScope::SourceServer,
    ] {
        let rerun =
            super::tasks_index::run_tasks_database_migrations(&conn, scope, &options).unwrap();
        assert!(rerun.applied.is_empty());
    }
}

#[test]
fn tasks_in_memory_open_default_options_works() {
    let db = TasksIndexDatabase::open_in_memory(TasksIndexOptions::default()).unwrap();
    assert_eq!(db.tasks_migration().applied.len(), 6);
    assert_eq!(db.project_migration().applied.len(), 8);
    let local_tables: i64 = db
        .connection()
        .query_row(
            "SELECT count(*) FROM sqlite_master WHERE type='table' AND name NOT LIKE 'sqlite_%'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(local_tables, 17);
    db.close().unwrap();
}

#[test]
fn session_database_inspect_kind_reports_none_after_open() {
    let tmp = TempDir::new().unwrap();
    let path = tmp.path().join("db.sqlite");
    let opened = SessionDatabase::open(&path, &SessionDatabaseOptions::new()).unwrap();
    let kind =
        super::session_db::inspect_session_migration_kind(opened.database.connection()).unwrap();
    assert_eq!(kind, super::migrations::MigrationKind::None);
    opened.database.close().unwrap();
}
