mod support;

use std::time::Duration;

use serde_json::json;
use support::*;
use witcode_task_service::{WitCodeTaskService, WitCodeTaskServiceOptions};

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn claude_import_scan_import_idempotency_and_files() {
    let temp = TempDir::new("features-import");
    let workspace = workspace_dir(&temp, "workspace");
    let projects_root = temp.path().join("claude").join("projects");
    let project_dir = projects_root.join("encoded-workspace");
    std::fs::create_dir_all(&project_dir).unwrap();
    let source_path = project_dir.join("sid-1.jsonl");
    let lines = [
        json!({
            "type": "user",
            "cwd": workspace,
            "sessionId": "sid-1",
            "timestamp": "2026-01-01T00:00:00Z",
            "message": { "role": "user", "content": "Import hello from Claude" }
        }),
        json!({
            "type": "assistant",
            "cwd": workspace,
            "sessionId": "sid-1",
            "timestamp": "2026-01-01T00:00:05Z",
            "message": {
                "role": "assistant",
                "model": "claude-sonnet",
                "content": [{ "type": "text", "text": "Imported reply from Claude" }]
            }
        }),
        json!({
            "type": "user",
            "cwd": workspace,
            "sessionId": "sid-1",
            "timestamp": "2026-01-01T00:00:10Z",
            "message": { "role": "user", "content": "Follow up question" }
        }),
        json!({
            "type": "assistant",
            "cwd": workspace,
            "sessionId": "sid-1",
            "timestamp": "2026-01-01T00:00:15Z",
            "message": { "role": "assistant", "model": "claude-sonnet", "content": "Final imported answer" }
        }),
    ];
    let content = lines
        .iter()
        .map(|line| serde_json::to_string(line).unwrap())
        .collect::<Vec<_>>()
        .join("\n");
    std::fs::write(&source_path, format!("{content}\n")).unwrap();

    let trajectory_dir = temp.path().join("model-io");
    std::fs::create_dir_all(&trajectory_dir).unwrap();
    let mut options = WitCodeTaskServiceOptions::new(paths_for(&temp));
    options.claude_projects_roots = Some(vec![projects_root.clone()]);
    options.model_io_dirs = Some(vec![trajectory_dir]);
    let service = WitCodeTaskService::with_options(options).expect("service");
    let harness = Harness::new(service.clone(), Duration::from_secs(10)).await;

    let scanned = harness
        .call_ok(
            "scanImportableClaudeSessions",
            json!({ "workspacePath": workspace }),
        )
        .await;
    let candidates = scanned.as_array().expect("scan array");
    let candidate = candidates
        .iter()
        .find(|item| item["sessionId"] == json!("sid-1"))
        .unwrap_or_else(|| panic!("missing scanned candidate: {scanned}"));
    assert_eq!(candidate["provider"], json!("claude"));
    assert_eq!(candidate["workspacePath"], json!(workspace));
    assert!(candidate["sourcePath"]
        .as_str()
        .unwrap_or("")
        .ends_with("sid-1.jsonl"));

    let workspace_events_task = harness
        .listen(
            "onDynamicWorkspaceEvent",
            json!({ "workspacePath": workspace }),
        )
        .await;
    let mut workspace_events = workspace_events_task;
    let imported = harness
        .call_ok(
            "importClaudeSessions",
            json!({
                "workspacePath": workspace,
                "sessionIds": ["sid-1", "missing-sid"],
            }),
        )
        .await;
    let imported_items = imported["imported"].as_array().expect("imported array");
    assert_eq!(imported_items.len(), 1, "imported: {imported}");
    assert_eq!(imported_items[0]["provider"], json!("claude"));
    assert_eq!(imported_items[0]["sessionId"], json!("sid-1"));
    assert_eq!(imported_items[0]["workspacePath"], json!(workspace));
    let task_id = json_string(&imported_items[0], "taskId");
    let skipped_items = imported["skipped"].as_array().expect("skipped array");
    assert!(
        skipped_items
            .iter()
            .any(|item| item["sessionId"] == json!("missing-sid")),
        "skipped: {imported}"
    );
    assert!(
        recv_until(
            &mut workspace_events,
            |event| event["type"] == "workspace_task_list_changed"
                && event["reason"] == json!("task_meta_changed"),
            Duration::from_secs(5),
        )
        .await
        .is_some(),
        "expected workspace_task_list_changed task_meta_changed"
    );

    let tasks = harness
        .call_ok("listTasks", json!({ "workspacePath": workspace }))
        .await;
    let items = tasks.as_array().expect("listTasks array");
    let meta = items
        .iter()
        .find(|item| item["taskId"] == json!(task_id))
        .unwrap_or_else(|| panic!("imported task missing from listTasks: {tasks}"));
    assert_eq!(meta["migrationSource"], json!("claudeCode"), "meta: {meta}");
    assert!(
        meta["title"]
            .as_str()
            .unwrap_or("")
            .contains("Import hello"),
        "meta: {meta}"
    );

    let snapshot = harness
        .call_ok(
            "getTaskSnapshot",
            json!({ "taskId": task_id, "workspacePath": workspace }),
        )
        .await;
    let serialized = serde_json::to_string(&snapshot["messages"]).unwrap();
    for expected in [
        "Import hello from Claude",
        "Imported reply from Claude",
        "Follow up question",
        "Final imported answer",
    ] {
        assert!(
            serialized.contains(expected),
            "missing `{expected}` in imported messages: {serialized}"
        );
    }
    assert_eq!(snapshot["meta"]["migrationSource"], json!("claudeCode"));

    // Legacy snapshot file written by import.
    let file_info = harness
        .call_ok(
            "getTaskSessionFilePath",
            json!({ "taskId": task_id, "workspacePath": workspace }),
        )
        .await;
    assert_eq!(file_info["exists"], json!(true), "file_info: {file_info}");
    let legacy_path = json_string(&file_info, "path");
    assert!(legacy_path.ends_with(".json"), "path: {legacy_path}");
    let legacy_content = std::fs::read_to_string(&legacy_path).expect("legacy snapshot file");
    let legacy_json: serde_json::Value = serde_json::from_str(&legacy_content).unwrap();
    assert_eq!(legacy_json["meta"]["taskId"], json!(task_id));
    assert_eq!(legacy_json["meta"]["migrationSource"], json!("claudeCode"));

    // Idempotent re-import.
    let reimport = harness
        .call_ok(
            "importClaudeSessions",
            json!({ "workspacePath": workspace, "sessionIds": ["sid-1"] }),
        )
        .await;
    assert_eq!(reimport["imported"], json!([]), "reimport: {reimport}");
    assert_eq!(reimport["skipped"][0]["reason"], json!("already_imported"));
    let tasks_after = harness
        .call_ok("listTasks", json!({ "workspacePath": workspace }))
        .await;
    assert_eq!(tasks_after.as_array().unwrap().len(), 1);

    // Workspace mismatch skips.
    let other_workspace = workspace_dir(&temp, "other-workspace");
    let mismatch = harness
        .call_ok(
            "importClaudeSessions",
            json!({ "workspacePath": other_workspace, "sessionIds": ["sid-1"] }),
        )
        .await;
    assert_eq!(mismatch["imported"], json!([]));
    assert!(
        mismatch["skipped"][0]["reason"]
            .as_str()
            .unwrap_or("")
            .contains("session_not_found_or_workspace_mismatch"),
        "mismatch: {mismatch}"
    );

    // Native log file path (create after first lookup and assert exists).
    let log_info = harness
        .call_ok(
            "getTaskNativeSessionLogFile",
            json!({ "taskId": task_id, "workspacePath": workspace }),
        )
        .await;
    assert_eq!(log_info["provider"], json!("glm"));
    let log_path = json_string(&log_info, "path");
    assert!(
        log_path.contains("witcode-") && log_path.ends_with(".jsonl"),
        "{log_path}"
    );
    if let Some(parent) = std::path::Path::new(&log_path).parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    std::fs::write(&log_path, "{}\n").unwrap();
    let log_info_after = harness
        .call_ok(
            "getTaskNativeSessionLogFile",
            json!({ "taskId": task_id, "workspacePath": workspace }),
        )
        .await;
    assert_eq!(log_info_after["exists"], json!(true));

    // Workspace provider config file.
    let config_info = harness
        .call_ok(
            "getWorkspaceProviderConfigFile",
            json!({ "workspacePath": workspace }),
        )
        .await;
    assert_eq!(config_info["provider"], json!("glm"));
    let config_path = json_string(&config_info, "path");
    assert!(
        config_path.ends_with("provider_config.json"),
        "{config_path}"
    );
    if let Some(parent) = std::path::Path::new(&config_path).parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    std::fs::write(&config_path, "{}\n").unwrap();
    let config_after = harness
        .call_ok(
            "getWorkspaceProviderConfigFile",
            json!({ "workspacePath": workspace, "provider": "glm" }),
        )
        .await;
    assert_eq!(config_after["exists"], json!(true));
    let bad_provider = harness
        .call_raw(
            "getWorkspaceProviderConfigFile",
            json!({ "workspacePath": workspace, "provider": "bogus" }),
        )
        .await
        .expect_err("unsupported provider must fail");
    assert!(bad_provider.message().contains("Unsupported provider"));

    // Model trajectory endpoint returns structured data.
    let trajectory = harness
        .call_ok(
            "getModelTrajectory",
            json!({ "taskId": task_id, "limit": 10 }),
        )
        .await;
    assert_eq!(trajectory["taskId"], json!(task_id));
    assert!(trajectory["records"].is_array(), "trajectory: {trajectory}");
    assert!(
        trajectory["available"].is_boolean(),
        "trajectory: {trajectory}"
    );

    drop(harness);
    drop(service);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn legacy_resume_and_snapshot_body_refs() {
    let temp = TempDir::new("features-legacy");
    let workspace = workspace_dir(&temp, "workspace");
    let paths = paths_for(&temp);
    let legacy_task_id = "legacy-task-1";
    let legacy_path = paths.legacy_task_session_snapshot_path(&workspace, legacy_task_id, None);
    if let Some(parent) = legacy_path.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    std::fs::write(
        &legacy_path,
        serde_json::to_string(&json!({
            "meta": {
                "taskId": legacy_task_id,
                "traceId": "witcode-legacy-task-1",
                "title": "Legacy task title",
                "workspacePath": workspace,
                "createdAt": 1_700_000_000_000_i64,
                "updatedAt": 1_700_000_001_000_i64,
                "mode": "build",
                "status": "completed",
                "provider": "glm",
            },
            "messages": [
                {
                    "id": "m1",
                    "role": "user",
                    "content": "legacy prompt",
                    "timestamp": 1_700_000_000_000_i64,
                },
                {
                    "id": "m2",
                    "role": "assistant",
                    "content": "legacy answer",
                    "timestamp": 1_700_000_000_500_i64,
                }
            ],
        }))
        .unwrap(),
    )
    .unwrap();

    let provider = ScriptedProvider::new(vec![MockStep::text("short reply")]);
    let service = service_with_resolver(paths, "mock", "mock-model", provider.clone());
    let harness = Harness::new(service.clone(), Duration::from_secs(10)).await;

    let resumed = harness
        .call_ok(
            "resumeTask",
            json!({ "taskId": legacy_task_id, "workspacePath": workspace }),
        )
        .await;
    assert_eq!(resumed["taskId"], json!(legacy_task_id));
    assert_eq!(resumed["title"], json!("Legacy task title"));
    let meta = harness
        .call_ok(
            "getTaskMeta",
            json!({ "workspacePath": workspace, "taskId": legacy_task_id }),
        )
        .await;
    assert_eq!(meta["title"], json!("Legacy task title"));
    let file_info = harness
        .call_ok(
            "getTaskSessionFilePath",
            json!({ "taskId": legacy_task_id, "workspacePath": workspace }),
        )
        .await;
    assert_eq!(file_info["exists"], json!(true));
    let snapshot = harness
        .call_ok(
            "getTaskSnapshot",
            json!({ "taskId": legacy_task_id, "workspacePath": workspace }),
        )
        .await;
    let serialized = serde_json::to_string(&snapshot["messages"]).unwrap();
    assert!(serialized.contains("legacy prompt"), "{serialized}");
    assert!(serialized.contains("legacy answer"), "{serialized}");
    let options = harness
        .call_ok("getTaskConfigOptions", json!({ "taskId": legacy_task_id }))
        .await;
    assert!(options.is_array(), "legacy options: {options}");

    // Snapshot body refs: long prompt content is offloaded to a body ref.
    let long_prompt = format!("long prompt {}", "x".repeat(20_000));
    let task_id = json_string(&create_mock_task(&harness, &workspace).await, "taskId");
    let mut terminal = harness
        .listen("onDynamicTaskTerminalOutcome", json!(task_id))
        .await;
    harness
        .call_ok(
            "sendPrompt",
            json!({
                "taskId": task_id,
                "traceId": "long-body-1",
                "content": long_prompt,
            }),
        )
        .await;
    recv_until(
        &mut terminal,
        |event| event["taskId"] == json!(task_id),
        Duration::from_secs(8),
    )
    .await
    .expect("terminal outcome for long prompt");

    let snapshot = harness
        .call_ok(
            "getTaskSnapshot",
            json!({ "taskId": task_id, "workspacePath": workspace }),
        )
        .await;
    let messages = snapshot["messages"].as_array().expect("messages");
    let mut body_ref_id = None;
    for message in messages {
        if let Some(refs) = message.get("bodyRefs").and_then(|refs| refs.as_array()) {
            if let Some(content_ref) = refs
                .iter()
                .find(|item| item.get("field").and_then(|v| v.as_str()) == Some("content"))
            {
                body_ref_id = Some(json_string(content_ref, "refId"));
            }
        }
    }
    let ref_id = body_ref_id.unwrap_or_else(|| panic!("missing bodyRefs in snapshot: {snapshot}"));
    let body = harness
        .call_ok(
            "getTaskSnapshotBody",
            json!({ "taskId": task_id, "workspacePath": workspace, "refId": ref_id }),
        )
        .await;
    assert_eq!(body["refId"], json!(ref_id));
    assert_eq!(body["field"], json!("content"));
    assert_eq!(body["content"], json!(long_prompt));
    assert_eq!(body["fullBytes"], json!(long_prompt.len() as i64));
    assert!(body["hash"].as_str().is_some());

    let unknown_body = harness
        .call_ok(
            "getTaskSnapshotBody",
            json!({
                "taskId": task_id,
                "workspacePath": workspace,
                "refId": format!("body-{task_id}-99-content"),
            }),
        )
        .await;
    assert_eq!(unknown_body, json!(null));
    let unknown_ref = harness
        .call_ok(
            "getTaskSnapshotRef",
            json!({
                "taskId": task_id,
                "workspacePath": workspace,
                "refId": "tool-unknown-0-0-input",
            }),
        )
        .await;
    assert_eq!(unknown_ref, json!(null));

    drop(harness);
    drop(service);
    drop(provider);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn unconfigured_provider_fails_closed_with_error_events() {
    let temp = TempDir::new("features-unconfigured");
    let workspace = workspace_dir(&temp, "workspace");
    let service = WitCodeTaskService::new(paths_for(&temp)).expect("default service");
    let harness = Harness::new(service.clone(), Duration::from_secs(10)).await;

    let missing_init = harness
        .call_raw("initialize", json!({}))
        .await
        .expect_err("initialize requires workspacePath");
    assert!(missing_init.message().contains("InvalidParams"));

    let created = create_task_with_provider(&harness, &workspace, "mock", "mock-model").await;
    let task_id = json_string(&created, "taskId");
    let mut stream = harness.listen("onDynamicStreamEvent", json!(task_id)).await;
    let mut terminal = harness
        .listen("onDynamicTaskTerminalOutcome", json!(task_id))
        .await;
    let mut ready = harness.listen("onDynamicTaskReady", json!(task_id)).await;
    let mut global_errors = harness.listen("onError", serde_json::Value::Null).await;

    harness
        .call_ok(
            "sendPrompt",
            json!({
                "taskId": task_id,
                "traceId": "fail-1",
                "content": "hello without provider",
            }),
        )
        .await;

    let stream_error = recv_until(
        &mut stream,
        |event| event["type"] == "task_error",
        Duration::from_secs(8),
    )
    .await
    .unwrap_or_else(|| panic!("missing task_error stream event"));
    assert!(!stream_error["error"].as_str().unwrap_or("").is_empty());
    assert!(!stream_error["code"].as_str().unwrap_or("").is_empty());

    let terminal_event = recv_until(
        &mut terminal,
        |event| event["taskId"] == json!(task_id),
        Duration::from_secs(8),
    )
    .await
    .unwrap_or_else(|| panic!("missing failed terminal outcome"));
    assert_eq!(terminal_event["outcome"], json!("failed"));
    assert!(!terminal_event["error"].as_str().unwrap_or("").is_empty());

    let ready_event = recv_until(
        &mut ready,
        |event| event["taskId"] == json!(task_id),
        Duration::from_secs(8),
    )
    .await
    .unwrap_or_else(|| panic!("missing ready event"));
    assert_eq!(ready_event["reason"], json!("prompt_failed"));

    let global_error = recv_until(
        &mut global_errors,
        |event| event["taskId"] == json!(task_id),
        Duration::from_secs(8),
    )
    .await
    .unwrap_or_else(|| panic!("missing global onError event"));
    assert!(!global_error["message"].as_str().unwrap_or("").is_empty());

    let meta = harness
        .call_ok(
            "getTaskMeta",
            json!({ "workspacePath": workspace, "taskId": task_id }),
        )
        .await;
    assert_eq!(meta["status"], json!("error"), "meta: {meta}");
    assert!(meta.get("lastError").is_some(), "meta: {meta}");

    drop(harness);
    drop(service);
}
