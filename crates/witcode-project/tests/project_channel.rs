mod support;

use std::fs;
use std::sync::Arc;

use serde_json::{json, Value as Json};
use support::*;
use witcode_project::paths::{checkpoint_folder, project_memory_folder};
use witcode_project::{validate_managed_child, ProjectDataPort};
use witcode_rpc::Value;
use witcode_storage::sqlite::session_db::{SessionDatabase, SessionDatabaseOptions};

fn call_ok(harness: &Harness, channel: &str, method: &str, call_args: Vec<Json>) -> Json {
    let ch = harness.client.get_channel(channel.to_owned());
    let value = futures_block(ch.call(method, args(call_args))).expect("call ok");
    to_json(&value)
}

/// Minimal blocking executor for synchronous test bodies (tokio current-thread test).
fn futures_block<F: std::future::Future>(future: F) -> F::Output {
    tokio::task::block_in_place(|| tokio::runtime::Handle::current().block_on(future))
}

fn call_result(
    harness: &Harness,
    channel: &str,
    method: &str,
    call_args: Vec<Json>,
) -> Result<Value, String> {
    let ch = harness.client.get_channel(channel.to_owned());
    tokio::task::block_in_place(|| {
        tokio::runtime::Handle::current().block_on(async move {
            ch.call(method, args(call_args))
                .await
                .map_err(|error| error.message())
        })
    })
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn project_channel_crud_soft_delete_restore_reorder_and_read_directory() {
    let (temp, host, harness) = setup("project-crud").await;
    let ws_a = temp.join("ws_a");
    let ws_b = temp.join("ws_b");
    let ws_c = temp.join("ws_c");
    fs::create_dir_all(&ws_a).unwrap();
    fs::create_dir_all(&ws_b).unwrap();
    fs::create_dir_all(&ws_c).unwrap();
    fs::write(ws_a.join("file.txt"), "hello").unwrap();
    fs::write(temp.path().join(".hidden.txt"), "secret").unwrap();
    fs::write(temp.path().join("root-file.txt"), "root").unwrap();

    // readDirectory
    let dir = call_ok(
        &harness,
        "project",
        "readDirectory",
        vec![json!({ "path": temp.path().to_string_lossy() })],
    );
    assert_eq!(str_field(&dir, "path"), temp.path().to_string_lossy());
    let entries = arr_field(&dir, "entries");
    let names: Vec<&str> = entries
        .iter()
        .map(|entry| str_field(entry, "name"))
        .collect();
    assert!(names.contains(&"ws_a"));
    assert!(names.contains(&"ws_b"));
    assert!(names.contains(&"root-file.txt"));
    assert!(!names.contains(&".hidden.txt"));
    // Directories sort before files.
    let first_non_dir = entries
        .iter()
        .position(|entry| str_field(entry, "type") == "file")
        .unwrap();
    assert!(entries
        .iter()
        .take(first_non_dir)
        .all(|entry| str_field(entry, "type") == "directory"));
    let file_entry = entries
        .iter()
        .find(|entry| str_field(entry, "name") == "root-file.txt")
        .unwrap();
    assert_eq!(str_field(file_entry, "type"), "file");
    assert_eq!(file_entry.get("isSymbolicLink"), Some(&Json::Bool(false)));

    let hidden = call_ok(
        &harness,
        "project",
        "readDirectory",
        vec![json!({
            "path": temp.path().to_string_lossy(),
            "includeHidden": true
        })],
    );
    assert!(arr_field(&hidden, "entries")
        .iter()
        .any(|entry| str_field(entry, "name") == ".hidden.txt"));
    let rel = call_result(
        &harness,
        "project",
        "readDirectory",
        vec![json!({ "path": "relative/path" })],
    )
    .unwrap_err();
    assert_eq!(rel, "project.absolute-path-required");

    // readProjects empty
    let projects = call_ok(&harness, "project", "readProjects", vec![]);
    assert_eq!(projects, json!([]));

    // saveProject create
    let alpha = call_ok(
        &harness,
        "project",
        "saveProject",
        vec![json!({ "roots": [ws_a.to_string_lossy()], "name": "Alpha", "pinned": true })],
    );
    let alpha_id = str_field(&alpha, "id").to_owned();
    assert_eq!(str_field(&alpha, "name"), "Alpha");
    assert_eq!(str_field(&alpha, "hostId"), "local");
    assert_eq!(alpha.get("nameOverridden"), Some(&Json::Bool(true)));
    assert_eq!(alpha.get("pinned"), Some(&Json::Bool(true)));
    assert_eq!(alpha.get("deleted"), Some(&Json::Bool(false)));
    let roots = arr_field(&alpha, "roots");
    assert_eq!(roots.len(), 1);
    assert_eq!(str_field(&roots[0], "rootPath"), ws_a.to_string_lossy());
    assert_eq!(roots[0].get("isPrimary"), Some(&Json::Bool(true)));
    assert!(alpha.get("primaryRootStatus").is_none());

    let second = call_ok(
        &harness,
        "project",
        "saveProject",
        vec![json!({ "roots": [ws_b.to_string_lossy()] })],
    );
    let second_id = str_field(&second, "id").to_owned();
    assert_eq!(str_field(&second, "name"), "ws_b");
    assert_eq!(second.get("position"), Some(&json!(-1)));

    // Duplicate active name gets a suffix.
    let dup = call_ok(
        &harness,
        "project",
        "saveProject",
        vec![json!({ "roots": [ws_c.to_string_lossy()], "name": "Alpha" })],
    );
    let dup_id = str_field(&dup, "id").to_owned();
    assert_eq!(str_field(&dup, "name"), "Alpha (2)");

    // readProjects orders by position and reports primaryRootStatus.
    let projects = call_ok(&harness, "project", "readProjects", vec![]);
    let project_list = projects.as_array().expect("readProjects returns array");
    let names: Vec<&str> = project_list
        .iter()
        .map(|project| str_field(project, "name"))
        .collect();
    assert_eq!(names, vec!["Alpha (2)", "ws_b", "Alpha"]);
    for project in project_list {
        assert_eq!(str_field(project, "primaryRootStatus"), "available");
        assert!(project.get("deleted").is_some());
    }

    // saveProject update rename keeps roots/position/pinned.
    let renamed = call_ok(
        &harness,
        "project",
        "saveProject",
        vec![json!({ "id": alpha_id, "name": "Alpha Renamed" })],
    );
    assert_eq!(str_field(&renamed, "name"), "Alpha Renamed");
    assert_eq!(str_field(&renamed, "id"), alpha_id);
    assert_eq!(renamed.get("pinned"), Some(&Json::Bool(true)));
    assert_eq!(renamed.get("position"), Some(&json!(0)));

    // Validation errors.
    assert_eq!(
        call_result(
            &harness,
            "project",
            "saveProject",
            vec![json!({ "roots": ["relative/path"] })]
        )
        .unwrap_err(),
        "project.absolute-path-required"
    );
    assert_eq!(
        call_result(
            &harness,
            "project",
            "saveProject",
            vec![json!({ "roots": [temp.path().join("root-file.txt").to_string_lossy()] })]
        )
        .unwrap_err(),
        "project.directory-required"
    );
    assert!(call_result(
        &harness,
        "project",
        "saveProject",
        vec![json!({ "roots": [temp.join("missing-root").to_string_lossy()] })]
    )
    .unwrap_err()
    .starts_with("ENOENT"));
    assert_eq!(
        call_result(
            &harness,
            "project",
            "saveProject",
            vec![json!({ "id": "x", "restoreProjectId": "y" })]
        )
        .unwrap_err(),
        "project.ambiguous-save"
    );
    assert_eq!(
        call_result(
            &harness,
            "project",
            "saveProject",
            vec![json!({ "restoreProjectId": "y" })]
        )
        .unwrap_err(),
        "project.restore-roots-required"
    );
    assert_eq!(
        call_result(
            &harness,
            "project",
            "saveProject",
            vec![json!({ "reuseExistingRoot": true, "roots": [ws_a.to_string_lossy()], "name": "Nope" })]
        )
        .unwrap_err(),
        "project.invalid-directory-open"
    );

    // reuseExistingRoot returns existing active project unchanged.
    let reused = call_ok(
        &harness,
        "project",
        "saveProject",
        vec![json!({ "reuseExistingRoot": true, "roots": [ws_a.to_string_lossy()] })],
    );
    assert_eq!(str_field(&reused, "id"), alpha_id);
    assert_eq!(str_field(&reused, "name"), "Alpha Renamed");

    // readTree
    let tree = call_ok(&harness, "project", "readTree", vec![]);
    assert_eq!(arr_field(&tree, "projects").len(), 3);
    assert_eq!(arr_field(&tree, "tasks").len(), 0);
    assert!(tree.get("deletedTasks").is_none());

    // deleteProject -> soft delete, omitted by default, visible with includeDeleted and no status.
    let deleted = call_ok(&harness, "project", "deleteProject", vec![json!(second_id)]);
    assert_eq!(deleted, Json::Null);
    let active = call_ok(&harness, "project", "readProjects", vec![]);
    assert_eq!(active.as_array().unwrap().len(), 2);
    let all = call_ok(
        &harness,
        "project",
        "readProjects",
        vec![json!({ "includeDeleted": true })],
    );
    let deleted_project = all
        .as_array()
        .unwrap()
        .iter()
        .find(|project| str_field(project, "id") == second_id)
        .unwrap();
    assert_eq!(deleted_project.get("deleted"), Some(&Json::Bool(true)));
    assert!(deleted_project.get("primaryRootStatus").is_none());

    // restoreProject restores roots/pinned/position.
    let restored = call_ok(
        &harness,
        "project",
        "restoreProject",
        vec![json!(second_id)],
    );
    assert_eq!(str_field(&restored, "id"), second_id);
    assert_eq!(restored.get("deleted"), Some(&Json::Bool(false)));
    assert_eq!(restored.get("position"), Some(&json!(-1)));
    let restored_again = call_ok(
        &harness,
        "project",
        "restoreProject",
        vec![json!(second_id)],
    );
    assert_eq!(restored_again.get("deleted"), Some(&Json::Bool(false)));
    assert_eq!(
        call_result(
            &harness,
            "project",
            "restoreProject",
            vec![json!("missing-project")]
        )
        .unwrap_err(),
        "project.not-found"
    );

    // Restoring after a name conflict adds a suffix.
    call_ok(&harness, "project", "deleteProject", vec![json!(dup_id)]);
    let conflict = call_ok(
        &harness,
        "project",
        "saveProject",
        vec![json!({ "roots": [ws_c.to_string_lossy()], "name": "Alpha (2)" })],
    );
    let _conflict_id = str_field(&conflict, "id").to_owned();
    let dup_restored = call_ok(&harness, "project", "restoreProject", vec![json!(dup_id)]);
    assert_eq!(str_field(&dup_restored, "id"), dup_id);
    assert_eq!(str_field(&dup_restored, "name"), "Alpha (2) (2)");

    // reorderProjects
    let reordered = call_ok(
        &harness,
        "project",
        "reorderProjects",
        vec![json!([alpha_id, second_id])],
    );
    assert_eq!(reordered, Json::Null);
    let after_order = call_ok(&harness, "project", "readProjects", vec![]);
    let ordered = after_order.as_array().unwrap();
    let alpha_pos = ordered
        .iter()
        .find(|project| str_field(project, "id") == alpha_id)
        .and_then(|project| project.get("position"))
        .and_then(json_i64)
        .unwrap();
    let second_pos = ordered
        .iter()
        .find(|project| str_field(project, "id") == second_id)
        .and_then(|project| project.get("position"))
        .and_then(json_i64)
        .unwrap();
    assert_eq!((alpha_pos, second_pos), (0, 1));
    let alpha_index = ordered
        .iter()
        .position(|project| str_field(project, "id") == alpha_id)
        .unwrap();
    let second_index = ordered
        .iter()
        .position(|project| str_field(project, "id") == second_id)
        .unwrap();
    assert!(alpha_index < second_index);
    assert_eq!(
        call_result(
            &harness,
            "project",
            "reorderProjects",
            vec![json!([alpha_id, alpha_id])]
        )
        .unwrap_err(),
        "project.duplicate-order"
    );

    // includeDeletedTasks
    insert_task(
        &host.shared_db,
        &TestTask::new(ws_a.to_string_lossy().as_ref(), "deleted-task", "Deleted")
            .deleted(true)
            .project(&alpha_id),
    );
    let tree_del = call_ok(
        &harness,
        "project",
        "readTree",
        vec![json!({ "includeDeletedTasks": true })],
    );
    let deleted_tasks = arr_field(&tree_del, "deletedTasks");
    assert_eq!(deleted_tasks.len(), 1);
    assert_eq!(str_field(&deleted_tasks[0], "taskId"), "deleted-task");
    assert_eq!(str_field(&deleted_tasks[0], "hostId"), "local");

    // Unknown method/event error text.
    assert_eq!(
        call_result(&harness, "project", "doesNotExist", vec![]).unwrap_err(),
        "Method not found: doesNotExist"
    );
    let project_channel = witcode_project::ProjectChannel::new(host.project.clone());
    let listen_error = direct_listen(&project_channel, Arc::new("ctx".to_owned()), "onNothing")
        .err()
        .expect("unknown event must fail");
    assert_eq!(listen_error.message(), "Event not found: onNothing");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn project_move_task_prepare_session_and_resolve_directories() {
    let (temp, host, harness) = setup("project-session").await;
    let ws = temp.join("workspace");
    let ws2 = temp.join("workspace-extra");
    fs::create_dir_all(&ws).unwrap();
    fs::create_dir_all(&ws2).unwrap();

    let project = call_ok(
        &harness,
        "project",
        "saveProject",
        vec![json!({ "roots": [ws.to_string_lossy()], "name": "P" })],
    );
    let project_id = str_field(&project, "id").to_owned();

    insert_task(
        &host.shared_db,
        &TestTask::new(ws.to_string_lossy().as_ref(), "task-1", "One").project(&project_id),
    );

    // resolveSessionDirectories
    let dirs = call_ok(
        &harness,
        "project",
        "resolveSessionDirectories",
        vec![json!({
            "workspacePath": ws.to_string_lossy(),
            "taskId": "task-1"
        })],
    );
    assert_eq!(str_field(&dirs, "workspacePath"), ws.to_string_lossy());
    assert_eq!(str_field(&dirs, "projectId"), project_id);
    assert_eq!(arr_field(&dirs, "additionalDirectories").len(), 0);
    assert!(dirs.get("cwd").is_none());
    let missing_task_dirs = call_ok(
        &harness,
        "project",
        "resolveSessionDirectories",
        vec![json!({ "workspacePath": ws.to_string_lossy(), "taskId": "missing-task" })],
    );
    assert_eq!(
        str_field(&missing_task_dirs, "workspacePath"),
        ws.to_string_lossy()
    );
    assert_eq!(missing_task_dirs.get("projectId"), Some(&Json::Null));

    // Add second root.
    let updated = call_ok(
        &harness,
        "project",
        "saveProject",
        vec![json!({
            "id": project_id,
            "roots": [ws.to_string_lossy(), ws2.to_string_lossy()],
            "primaryRoot": ws.to_string_lossy()
        })],
    );
    assert_eq!(arr_field(&updated, "roots").len(), 2);
    let dirs = call_ok(
        &harness,
        "project",
        "resolveSessionDirectories",
        vec![json!({
            "workspacePath": ws.to_string_lossy(),
            "taskId": "task-1"
        })],
    );
    assert_eq!(
        arr_field(&dirs, "additionalDirectories"),
        &vec![json!(ws2.to_string_lossy())]
    );

    // prepareSession for project.
    let prepared = call_ok(
        &harness,
        "project",
        "prepareSession",
        vec![json!({ "projectId": project_id })],
    );
    assert_eq!(str_field(&prepared, "workspacePath"), ws.to_string_lossy());
    assert_eq!(str_field(&prepared, "projectId"), project_id);
    assert_eq!(
        arr_field(&prepared, "additionalDirectories"),
        &vec![json!(ws2.to_string_lossy())]
    );

    // prepareSession draft / none.
    let draft_id = "6f1f9a0e-5b2c-4ed3-9a51-3b1f6c0e9d11";
    let draft1 = call_ok(
        &harness,
        "project",
        "prepareSession",
        vec![json!({ "draftId": draft_id })],
    );
    let draft_path = str_field(&draft1, "workspacePath").to_owned();
    assert!(draft_path.ends_with(&format!("draft-{draft_id}")));
    assert!(std::path::Path::new(&draft_path).is_dir());
    assert_eq!(draft1.get("projectId"), Some(&Json::Null));
    assert_eq!(draft1.get("workspaceIdentity"), None);
    let draft2 = call_ok(
        &harness,
        "project",
        "prepareSession",
        vec![json!({ "draftId": draft_id, "reuseDraft": true })],
    );
    assert_eq!(str_field(&draft2, "workspacePath"), draft_path);
    assert_eq!(
        call_result(
            &harness,
            "project",
            "prepareSession",
            vec![json!({ "draftId": draft_id, "projectId": project_id })]
        )
        .unwrap_err(),
        "project.invalid-draft-target"
    );
    assert_eq!(
        call_result(
            &harness,
            "project",
            "prepareSession",
            vec![json!({ "reuseDraft": true })]
        )
        .unwrap_err(),
        "project.invalid-draft-target"
    );
    let missing_draft_id = "6f1f9a0e-5b2c-4ed3-9a51-3b1f6c0e9d12";
    assert_eq!(
        call_result(
            &harness,
            "project",
            "prepareSession",
            vec![json!({ "draftId": missing_draft_id, "reuseDraft": true })]
        )
        .unwrap_err(),
        "project.directory-required"
    );
    let no_draft = call_ok(&harness, "project", "prepareSession", vec![]);
    let no_draft_path = str_field(&no_draft, "workspacePath").to_owned();
    assert!(std::path::Path::new(&no_draft_path).is_dir());
    assert!(no_draft_path.starts_with(
        &temp
            .join(".witcode")
            .join("workspace")
            .to_string_lossy()
            .to_string()
    ));

    // Empty project gets its root initialized by prepareSession.
    let empty = call_ok(
        &harness,
        "project",
        "saveProject",
        vec![json!({ "name": "Empty", "defaultName": "Empty" })],
    );
    let empty_id = str_field(&empty, "id").to_owned();
    assert_eq!(arr_field(&empty, "roots").len(), 0);
    let empty_prepared = call_ok(
        &harness,
        "project",
        "prepareSession",
        vec![json!({ "projectId": empty_id })],
    );
    let empty_ws = str_field(&empty_prepared, "workspacePath").to_owned();
    assert!(empty_ws.ends_with(&empty_id));
    assert!(std::path::Path::new(&empty_ws).is_dir());

    // moveTask
    let ws3 = temp.join("workspace-three");
    fs::create_dir_all(&ws3).unwrap();
    insert_task(
        &host.shared_db,
        &TestTask::new(ws3.to_string_lossy().as_ref(), "task-3", "Three"),
    );
    assert_eq!(
        call_result(
            &harness,
            "project",
            "moveTask",
            vec![json!({
                "task": { "workspacePath": ws3.to_string_lossy(), "taskId": "task-3" },
                "projectId": project_id
            })]
        )
        .unwrap_err(),
        "project.root-confirmation-required"
    );
    let moved = call_ok(
        &harness,
        "project",
        "moveTask",
        vec![json!({
            "task": { "workspacePath": ws3.to_string_lossy(), "taskId": "task-3" },
            "projectId": project_id,
            "addMissingRoot": true
        })],
    );
    assert_eq!(moved, Json::Null);
    let after_move = call_ok(
        &harness,
        "project",
        "resolveSessionDirectories",
        vec![json!({ "workspacePath": ws3.to_string_lossy(), "taskId": "task-3" })],
    );
    assert_eq!(str_field(&after_move, "projectId"), project_id);
    assert_eq!(
        call_result(
            &harness,
            "project",
            "moveTask",
            vec![json!({
                "task": { "workspacePath": ws3.to_string_lossy(), "taskId": "missing" },
                "projectId": project_id
            })]
        )
        .unwrap_err(),
        "project.task-not-found"
    );
    let not_dir = temp.join("a-file");
    fs::write(&not_dir, "x").unwrap();
    assert_eq!(
        call_result(
            &harness,
            "project",
            "moveTask",
            vec![json!({
                "task": { "workspacePath": not_dir.to_string_lossy(), "taskId": "task-3" },
                "projectId": project_id,
                "addMissingRoot": true
            })]
        )
        .unwrap_err(),
        "project.directory-required"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn project_data_measure_and_delete_removes_only_managed_data() {
    let (temp, host, harness) = setup("project-data").await;
    let ws = temp.join("source-workspace");
    fs::create_dir_all(ws.join("src")).unwrap();
    fs::write(ws.join("src").join("main.rs"), "fn main() {}").unwrap();
    let marker = ws.join("keep-me.txt");
    fs::write(&marker, "important source").unwrap();

    let project = call_ok(
        &harness,
        "project",
        "saveProject",
        vec![json!({ "roots": [ws.to_string_lossy()], "name": "DataProject" })],
    );
    let project_id = str_field(&project, "id").to_owned();
    insert_task(
        &host.shared_db,
        &TestTask::new(ws.to_string_lossy().as_ref(), "sess-1", "Session 1")
            .project(&project_id)
            .searchable("hello world"),
    );

    let paths = temp.paths();
    // Session files under CLI storage root.
    let artifacts = paths.cli_storage_root().join("artifacts").join("sess-1");
    fs::create_dir_all(&artifacts).unwrap();
    fs::write(artifacts.join("result.txt"), vec![b'x'; 120]).unwrap();
    let debug = paths.cli_storage_root().join("debug");
    fs::create_dir_all(&debug).unwrap();
    fs::write(debug.join("model-io-sess-1.jsonl"), vec![b'y'; 30]).unwrap();
    // Project memory folder (sha256 key source -> slug-hash).
    let memory_folder = project_memory_folder(&ws.to_string_lossy(), None);
    let memory_root = paths
        .cli_storage_root()
        .join("memories")
        .join("projects")
        .join(&memory_folder)
        .join("memory");
    fs::create_dir_all(&memory_root).unwrap();
    fs::write(memory_root.join("notes.md"), vec![b'm'; 50]).unwrap();
    // Checkpoint directory (sha256(path)[..12]).
    let checkpoint = paths
        .app_config_dir()
        .join("checkpoints")
        .join(checkpoint_folder(&ws.to_string_lossy()));
    fs::create_dir_all(&checkpoint).unwrap();
    fs::write(checkpoint.join("pack.bin"), vec![b'c'; 70]).unwrap();
    // A symlink-like other-file target outside managed roots must never be touched.
    let outside = temp.join("outside.txt");
    fs::write(&outside, "outside").unwrap();

    let measured = call_ok(
        &harness,
        "project",
        "measureProjectData",
        vec![json!([project_id])],
    );
    let measure = &arr_field(&measured, "projects")[0];
    assert_eq!(str_field(measure, "id"), project_id);
    assert_eq!(measure.get("sessions"), Some(&json!(1)));
    assert_eq!(measure.get("sessionBytes"), Some(&json!(150)));
    assert_eq!(measure.get("memoryBytes"), Some(&json!(50)));
    assert_eq!(measure.get("checkpointBytes"), Some(&json!(70)));

    // Must be soft-deleted before data deletion.
    assert_eq!(
        call_result(
            &harness,
            "project",
            "deleteProjectData",
            vec![json!(project_id)]
        )
        .unwrap_err(),
        "project.data-requires-removed"
    );
    call_ok(
        &harness,
        "project",
        "deleteProject",
        vec![json!(project_id)],
    );
    let result = call_ok(
        &harness,
        "project",
        "deleteProjectData",
        vec![json!(project_id)],
    );
    assert_eq!(result.get("deletedSessions"), Some(&json!(1)));
    assert_eq!(result.get("runningSessions"), Some(&json!(0)));
    assert_eq!(result.get("referencedSessions"), Some(&json!(0)));
    assert_eq!(result.get("failed"), Some(&json!(0)));
    assert_eq!(result.get("freedBytes"), Some(&json!(150 + 50 + 70)));
    // Managed data removed.
    assert!(!artifacts.exists());
    assert!(!debug.join("model-io-sess-1.jsonl").exists());
    assert!(!paths
        .cli_storage_root()
        .join("memories")
        .join("projects")
        .join(&memory_folder)
        .exists());
    assert!(!checkpoint.exists());
    // Workspace source untouched.
    assert!(marker.exists());
    assert!(ws.join("src").join("main.rs").exists());
    assert!(outside.exists());
    // Project and task rows physically removed.
    let task_rows = host
        .shared_db
        .with(|conn| {
            let count: i64 = conn
                .query_row(
                    "SELECT count(*) FROM tasks WHERE task_id='sess-1'",
                    [],
                    |row| row.get(0),
                )
                .map_err(|error| witcode_project::plain(error.to_string()))?;
            Ok(count)
        })
        .unwrap();
    assert_eq!(task_rows, 0);
    let tree = call_ok(
        &harness,
        "project",
        "readTree",
        vec![json!({ "includeDeleted": true })],
    );
    assert!(!arr_field(&tree, "projects")
        .iter()
        .any(|entry| str_field(entry, "id") == project_id));

    // Measure validation/local-only.
    assert!(call_result(&harness, "project", "measureProjectData", vec![json!([])]).is_err());
    assert_eq!(
        call_result(
            &harness,
            "project",
            "measureProjectData",
            vec![json!([project_id]), json!("remote-host")]
        )
        .unwrap_err(),
        "project.data-local-only"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn managed_path_escape_is_rejected() {
    let temp = TempDir::new("escape");
    let root = temp.join("managed-root");
    let child = root.join("child");
    fs::create_dir_all(&child).unwrap();
    let outside = temp.join("victim.txt");
    fs::write(&outside, "victim").unwrap();

    assert!(validate_managed_child(&root, &child).is_ok());
    let err = validate_managed_child(&root, &root.join("..").join("victim.txt")).unwrap_err();
    assert_eq!(err.message(), "session-data.memory-outside-storage");
    let err = validate_managed_child(&root, temp.path()).unwrap_err();
    assert_eq!(err.message(), "session-data.memory-outside-storage");
    let err = validate_managed_child(&root, &root.join("nested").join("deep")).unwrap_err();
    assert_eq!(err.message(), "session-data.memory-outside-storage");
    // A relative path cannot escape either (normalized against cwd, not root).
    let escaped = temp.join("managed-root2");
    let relative = std::path::Path::new("..").join("victim.txt");
    assert!(validate_managed_child(&escaped, &escaped.join(&relative)).is_err());

    // Purging via the local port never touches the outside file.
    let port = witcode_project::LocalProjectDataPort::new(temp.paths());
    let result = port
        .purge_directories(&[outside.to_string_lossy().into_owned()])
        .expect("purge directories returns output");
    assert!(result.failed.is_empty());
    assert!(outside.exists());
    // Relative directory paths are rejected from memory/checkpoint deletion.
    let result = port
        .purge_directories(&["relative/workspace".to_owned()])
        .expect("purge directories returns output");
    assert_eq!(result.failed, vec!["relative/workspace".to_owned()]);
    assert_eq!(result.bytes, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn window_project_channel_dispatches_all_twelve_methods() {
    let (temp, host, harness) = setup("window-project").await;
    let ws = temp.join("wp-ws");
    fs::create_dir_all(&ws).unwrap();
    let data_root = temp.path().join(".witcode");

    // 1 readDirectory
    let dir = call_ok(
        &harness,
        "window-project",
        "readDirectory",
        vec![json!({ "path": temp.path().to_string_lossy() })],
    );
    assert_eq!(str_field(&dir, "path"), temp.path().to_string_lossy());

    // 2 saveProject
    let project = call_ok(
        &harness,
        "window-project",
        "saveProject",
        vec![json!({ "roots": [ws.to_string_lossy()], "name": "WP" })],
    );
    let project_id = str_field(&project, "id").to_owned();

    // 3 readProjects
    let projects = call_ok(
        &harness,
        "window-project",
        "readProjects",
        vec![json!({ "includeDeleted": false })],
    );
    assert_eq!(projects.as_array().unwrap().len(), 1);

    // 4 readTree
    let tree = call_ok(&harness, "window-project", "readTree", vec![]);
    assert_eq!(arr_field(&tree, "projects").len(), 1);
    assert!(arr_field(&tree, "tasks").is_empty());

    // 5 moveTask + 6 resolveSessionDirectories
    insert_task(
        &host.shared_db,
        &TestTask::new(ws.to_string_lossy().as_ref(), "wp-task", "WP Task"),
    );
    call_ok(
        &harness,
        "window-project",
        "moveTask",
        vec![json!({
            "task": { "workspacePath": ws.to_string_lossy(), "taskId": "wp-task" },
            "projectId": project_id
        })],
    );
    let dirs = call_ok(
        &harness,
        "window-project",
        "resolveSessionDirectories",
        vec![json!({ "workspacePath": ws.to_string_lossy(), "taskId": "wp-task" })],
    );
    assert_eq!(str_field(&dirs, "projectId"), project_id);

    // 7 prepareSession
    let prepared = call_ok(
        &harness,
        "window-project",
        "prepareSession",
        vec![json!({ "projectId": project_id })],
    );
    assert_eq!(str_field(&prepared, "workspacePath"), ws.to_string_lossy());

    // 8 reorderProjects
    call_ok(
        &harness,
        "window-project",
        "reorderProjects",
        vec![json!([project_id])],
    );

    // 9 measureProjectData
    let measured = call_ok(
        &harness,
        "window-project",
        "measureProjectData",
        vec![json!([project_id])],
    );
    assert_eq!(arr_field(&measured, "projects").len(), 1);

    // 10 deleteProject + 11 restoreProject
    call_ok(
        &harness,
        "window-project",
        "deleteProject",
        vec![json!(project_id)],
    );
    let restored = call_ok(
        &harness,
        "window-project",
        "restoreProject",
        vec![json!(project_id)],
    );
    assert_eq!(str_field(&restored, "id"), project_id);

    // 12 deleteProjectData (requires deleted project first)
    call_ok(
        &harness,
        "window-project",
        "deleteProject",
        vec![json!(project_id)],
    );
    let delete_result = call_ok(
        &harness,
        "window-project",
        "deleteProjectData",
        vec![json!(project_id)],
    );
    assert_eq!(delete_result.get("failed"), Some(&json!(0)));
    assert!(ws.exists());

    // Also verify project-primary projectOrder extension after window-controller order report.
    let ws2 = temp.join("wp-ws2");
    fs::create_dir_all(&ws2).unwrap();
    let p2 = call_ok(
        &harness,
        "window-project",
        "saveProject",
        vec![json!({ "roots": [ws2.to_string_lossy()], "name": "WP2" })],
    );
    let p2_id = str_field(&p2, "id").to_owned();
    call_ok(
        &harness,
        "window-controller",
        "setProjectDisplayOrder",
        vec![json!({ "order": [{ "hostId": "local", "projectId": p2_id }] })],
    );
    let tree_with_order = call_ok(&harness, "window-project", "readTree", vec![]);
    assert_eq!(
        tree_with_order.get("projectOrder"),
        Some(&json!([{ "hostId": "local", "projectId": p2_id }]))
    );

    let _ = data_root;

    assert_eq!(
        call_result(&harness, "window-project", "nope", vec![]).unwrap_err(),
        "Method not found: nope"
    );
    let window_project_channel =
        witcode_project::WindowProjectChannel::new(host.window_project.clone());
    let err = direct_listen(
        &window_project_channel,
        Arc::new("ctx".to_owned()),
        "onNope",
    )
    .err()
    .unwrap();
    assert_eq!(err.message(), "Event not found: onNope");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn project_session_database_is_usable_for_storage_layer() {
    // Sanity check that witcode-storage session migrations run in this crate's test setup.
    let temp = TempDir::new("session-db");
    let paths = temp.paths();
    let result = SessionDatabase::open(&paths.cli_db_file(), &SessionDatabaseOptions::new())
        .expect("open session db");
    let count: i64 = result
        .database
        .connection()
        .query_row("SELECT count(*) FROM session", [], |row| row.get(0))
        .unwrap();
    assert_eq!(count, 0);
    let _ = Arc::new(());
}
