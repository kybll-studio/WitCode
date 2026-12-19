mod support;

use std::time::Duration;

use serde_json::json;
use support::*;

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn create_task_send_prompt_streams_and_persists() {
    let temp = TempDir::new("e2e-basic");
    let workspace = workspace_dir(&temp, "workspace");
    let provider = ScriptedProvider::new(vec![MockStep::streamed(
        "hello world",
        Some("thinking "),
        vec!["hello ", "world"],
    )]);
    let service = service_with_resolver(paths_for(&temp), "mock", "mock-model", provider.clone());
    let harness = Harness::new(service.clone(), Duration::from_secs(10)).await;

    let created = harness
        .call_ok(
            "createTask",
            json!({
                "workspacePath": workspace,
                "mode": "build",
                "modelSelection": { "providerId": "mock", "modelId": "mock-model" },
            }),
        )
        .await;
    let task_id = json_string(&created, "taskId");
    assert!(!task_id.is_empty());
    assert_eq!(json_string(&created, "workspacePath"), workspace);
    assert!(
        created["initialSlashCommands"]
            .as_array()
            .is_some_and(|items| !items.is_empty()),
        "created: {created}"
    );

    let mut stream = harness.listen("onDynamicStreamEvent", json!(task_id)).await;
    let mut task_events = harness
        .listen(
            "onDynamicTaskEvent",
            json!({ "workspacePath": workspace, "taskId": task_id }),
        )
        .await;
    let mut terminal = harness
        .listen("onDynamicTaskTerminalOutcome", json!(task_id))
        .await;
    let mut ready = harness.listen("onDynamicTaskReady", json!(task_id)).await;
    let mut workspace_events = harness
        .listen(
            "onDynamicWorkspaceEvent",
            json!({ "workspacePath": workspace }),
        )
        .await;

    let ack = harness
        .call_ok(
            "sendPrompt",
            json!({
                "taskId": task_id,
                "traceId": "input-1",
                "content": "Hello task",
            }),
        )
        .await;
    assert_eq!(json_string(&ack, "status"), "accepted");
    assert_eq!(json_string(&ack, "commandId"), "input-1");

    let started = recv_until(
        &mut stream,
        |event| event["type"] == "task_run_started" && event["inputId"] == "input-1",
        Duration::from_secs(5),
    )
    .await
    .unwrap_or_else(|| panic!("missing task_run_started event"));
    assert_eq!(json_string(&started, "taskId"), task_id);

    let thought = recv_until(
        &mut stream,
        |event| event["type"] == "agent_thought_chunk",
        Duration::from_secs(5),
    )
    .await;
    assert!(thought.is_some(), "expected agent_thought_chunk");

    let chunk = recv_until(
        &mut stream,
        |event| event["type"] == "agent_message_chunk" && event["inputId"] == "input-1",
        Duration::from_secs(5),
    )
    .await
    .unwrap_or_else(|| panic!("missing agent_message_chunk event"));
    assert!(
        chunk["content"].as_str().unwrap_or("").contains("hello"),
        "chunk: {chunk}"
    );

    let complete = recv_until(
        &mut stream,
        |event| event["type"] == "task_complete",
        Duration::from_secs(5),
    )
    .await
    .unwrap_or_else(|| panic!("missing task_complete event"));
    assert_eq!(json_string(&complete, "stopReason"), "success");

    let terminal_event = recv_until(
        &mut terminal,
        |event| event["taskId"] == json!(task_id),
        Duration::from_secs(5),
    )
    .await
    .unwrap_or_else(|| panic!("missing terminal outcome event"));
    assert_eq!(json_string(&terminal_event, "outcome"), "succeeded");
    assert_eq!(json_string(&terminal_event, "inputId"), "input-1");

    let ready_event = recv_until(
        &mut ready,
        |event| event["taskId"] == json!(task_id),
        Duration::from_secs(5),
    )
    .await
    .unwrap_or_else(|| panic!("missing ready event"));
    assert_eq!(json_string(&ready_event, "reason"), "prompt_completed");

    let snapshot_event = recv_until(
        &mut task_events,
        |event| event["type"] == "task_snapshot_updated",
        Duration::from_secs(5),
    )
    .await;
    assert!(snapshot_event.is_some());

    let workspace_event = recv_until(
        &mut workspace_events,
        |event| event["type"] == "workspace_task_list_changed",
        Duration::from_secs(5),
    )
    .await;
    assert!(workspace_event.is_some());

    let snapshot = harness
        .call_ok(
            "getTaskSnapshot",
            json!({ "taskId": task_id, "workspacePath": workspace }),
        )
        .await;
    assert_eq!(json_string(&snapshot["meta"], "taskId"), task_id);
    let messages = snapshot["messages"].as_array().expect("messages array");
    let serialized = serde_json::to_string(messages).unwrap();
    assert!(serialized.contains("Hello task"), "messages: {serialized}");
    assert!(serialized.contains("hello world"), "messages: {serialized}");
    assert!(
        snapshot["configOptions"].as_array().is_some(),
        "snapshot: {snapshot}"
    );

    let list = harness
        .call_ok("listTasks", json!({ "workspacePath": workspace }))
        .await;
    let items = list.as_array().expect("listTasks returns array");
    assert!(
        items.iter().any(|item| item["taskId"] == json!(task_id)),
        "listTasks: {list}"
    );
    let meta = items
        .iter()
        .find(|item| item["taskId"] == json!(task_id))
        .unwrap();
    assert!(
        !meta["title"].as_str().unwrap_or("").is_empty(),
        "meta: {meta}"
    );

    let active = harness
        .call_ok("listActiveTaskIds", json!({ "workspacePath": workspace }))
        .await;
    assert_eq!(active, json!([]), "active task ids: {active}");

    let usage = harness
        .call_ok(
            "getTaskTokenUsage",
            json!({ "taskId": task_id, "workspacePath": workspace }),
        )
        .await;
    assert_eq!(usage["modelRequestCount"], json!(1), "usage: {usage}");
    assert_eq!(usage["inputTokens"], json!(10), "usage: {usage}");
    assert_eq!(usage["outputTokens"], json!(2), "usage: {usage}");
    assert_eq!(usage["totalTokens"], json!(12), "usage: {usage}");

    let model = harness
        .call_ok(
            "getTaskModelSelection",
            json!({ "taskId": task_id, "workspacePath": workspace }),
        )
        .await;
    assert_eq!(model["providerId"], json!("mock"), "model: {model}");
    assert_eq!(model["modelId"], json!("mock-model"), "model: {model}");

    drop(harness);
    drop(service);
    drop(provider);
}

fn config_current(options: &serde_json::Value, id: &str) -> String {
    options
        .as_array()
        .and_then(|items| {
            items
                .iter()
                .find(|item| item.get("id").and_then(|v| v.as_str()) == Some(id))
        })
        .and_then(|item| item.get("currentValue").and_then(|v| v.as_str()))
        .unwrap_or("")
        .to_string()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn session_config_mode_model_automation_and_branching() {
    let temp = TempDir::new("e2e-config");
    let workspace = workspace_dir(&temp, "workspace");
    let provider = ScriptedProvider::new(vec![]);
    let service = service_with_resolver(paths_for(&temp), "mock", "mock-model", provider.clone());
    let harness = Harness::new(service.clone(), Duration::from_secs(10)).await;

    let created = create_mock_task(&harness, &workspace).await;
    let task_id = json_string(&created, "taskId");

    let init = harness
        .call_ok("initialize", json!({ "workspacePath": workspace }))
        .await;
    assert_eq!(init["available"], json!(true), "init: {init}");
    assert_eq!(init["version"], json!("WitCode Protocol/1"), "init: {init}");

    let connectivity = harness.call_ok("checkCodexConnectivity", json!({})).await;
    assert_eq!(connectivity["target"], json!("witcode-agent"));
    assert_eq!(connectivity["reachable"], json!(true));

    let released = harness
        .call_ok(
            "releaseWorkspacePreparation",
            json!({ "workspacePath": workspace }),
        )
        .await;
    assert_eq!(released, json!(null));

    let set_mode = harness
        .call_ok(
            "setMode",
            json!({ "taskId": task_id, "workspacePath": workspace, "mode": "plan" }),
        )
        .await;
    assert_eq!(set_mode, json!(null));
    let options = harness
        .call_ok("getTaskConfigOptions", json!({ "taskId": task_id }))
        .await;
    assert_eq!(
        config_current(&options, "mode"),
        "plan",
        "options: {options}"
    );

    let snapshot = harness
        .call_ok(
            "getTaskSnapshot",
            json!({ "taskId": task_id, "workspacePath": workspace }),
        )
        .await;
    assert_eq!(config_current(&snapshot["configOptions"], "mode"), "plan");

    let set_model = harness
        .call_ok(
            "setModel",
            json!({
                "taskId": task_id,
                "traceId": "trace-set-model",
                "workspacePath": workspace,
                "modelSelection": { "providerId": "mock", "modelId": "mock-model-2" },
            }),
        )
        .await;
    assert!(
        config_current(&set_model, "model").contains("mock-model-2"),
        "setModel result: {set_model}"
    );
    let selection = harness
        .call_ok(
            "getTaskModelSelection",
            json!({ "taskId": task_id, "workspacePath": workspace }),
        )
        .await;
    assert_eq!(selection["providerId"], json!("mock"));
    assert_eq!(selection["modelId"], json!("mock-model-2"));

    let options = harness
        .call_ok(
            "setConfigOption",
            json!({
                "taskId": task_id,
                "workspacePath": workspace,
                "configId": "model",
                "value": "mock/mock-model-3",
            }),
        )
        .await;
    assert!(
        config_current(&options, "model").contains("mock-model-3"),
        "setConfigOption model: {options}"
    );

    let options = harness
        .call_ok(
            "setConfigOption",
            json!({
                "taskId": task_id,
                "workspacePath": workspace,
                "configId": "mode",
                "value": "edit",
            }),
        )
        .await;
    assert_eq!(
        config_current(&options, "mode"),
        "edit",
        "options: {options}"
    );

    let options = harness
        .call_ok(
            "setConfigOption",
            json!({
                "taskId": task_id,
                "workspacePath": workspace,
                "configId": "thought_level",
                "value": "high",
            }),
        )
        .await;
    assert!(options.is_array(), "thought_level options: {options}");

    let options = harness
        .call_ok(
            "setAutomationSessionConfig",
            json!({
                "taskId": task_id,
                "workspacePath": workspace,
                "modelSelection": { "providerId": "mock", "modelId": "mock-model-4" },
                "thoughtLevel": "low",
                "mode": "guarded",
            }),
        )
        .await;
    assert_eq!(
        config_current(&options, "mode"),
        "guarded",
        "options: {options}"
    );
    let selection = harness
        .call_ok(
            "getTaskModelSelection",
            json!({ "taskId": task_id, "workspacePath": workspace }),
        )
        .await;
    assert_eq!(selection["modelId"], json!("mock-model-4"));

    let branched = harness
        .call_ok(
            "branchTaskFromPrompt",
            json!({ "workspacePath": workspace, "sourceTaskId": task_id }),
        )
        .await;
    let branch_id = json_string(&branched, "taskId");
    assert_ne!(branch_id, task_id);
    assert_eq!(
        branched["forkedFromTaskId"],
        json!(task_id),
        "branched: {branched}"
    );
    let branch_selection = harness
        .call_ok(
            "getTaskModelSelection",
            json!({ "taskId": branch_id, "workspacePath": workspace }),
        )
        .await;
    assert_eq!(branch_selection["modelId"], json!("mock-model-4"));
    let branch_options = harness
        .call_ok("getTaskConfigOptions", json!({ "taskId": branch_id }))
        .await;
    assert_eq!(config_current(&branch_options, "mode"), "guarded");

    let restarted = harness
        .call_ok(
            "restartWorkspaceProcess",
            json!({
                "workspacePath": workspace,
                "bumpRuntimeEpoch": true,
                "resumeTaskId": task_id,
            }),
        )
        .await;
    assert_eq!(restarted, json!(null));
    let meta = harness
        .call_ok(
            "getTaskMeta",
            json!({ "workspacePath": workspace, "taskId": task_id }),
        )
        .await;
    assert!(
        meta["runtimeEpoch"].as_i64().unwrap_or(0) >= 1,
        "meta after restart: {meta}"
    );

    drop(harness);
    drop(service);
    drop(provider);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn task_index_crud_filters_search_and_delete() {
    let temp = TempDir::new("e2e-index");
    let workspace = workspace_dir(&temp, "workspace");
    let provider = ScriptedProvider::new(vec![]);
    let service = service_with_resolver(paths_for(&temp), "mock", "mock-model", provider.clone());
    let harness = Harness::new(service.clone(), Duration::from_secs(10)).await;

    let t1 = json_string(&create_mock_task(&harness, &workspace).await, "taskId");
    let t2 = json_string(&create_mock_task(&harness, &workspace).await, "taskId");

    let renamed = harness
        .call_ok(
            "renameTask",
            json!({ "workspacePath": workspace, "taskId": t1, "title": "Renamed task" }),
        )
        .await;
    assert_eq!(renamed["title"], json!("Renamed task"));

    let pinned = harness
        .call_ok(
            "setTaskPinned",
            json!({ "workspacePath": workspace, "taskId": t1, "pinned": true }),
        )
        .await;
    assert_eq!(pinned["taskId"], json!(t1));
    let pinned_tasks = harness
        .call_ok("listPinnedTasks", json!({ "workspacePath": workspace }))
        .await;
    assert_eq!(
        pinned_tasks.as_array().unwrap().len(),
        1,
        "pinned: {pinned_tasks}"
    );
    assert_eq!(pinned_tasks[0]["taskId"], json!(t1));
    let pinned_ids = harness.call_ok("listPinnedTaskIds", json!({})).await;
    assert!(pinned_ids.as_array().unwrap().contains(&json!(t1)));

    let unread = harness
        .call_ok(
            "setTaskUnread",
            json!({ "workspacePath": workspace, "taskId": t1, "unread": true }),
        )
        .await;
    let unread_at = unread["unreadAt"].as_i64().expect("unreadAt set");
    let cleared = harness
        .call_ok(
            "setTaskUnread",
            json!({
                "workspacePath": workspace,
                "taskId": t1,
                "unread": false,
                "expectedUnreadAt": unread_at,
            }),
        )
        .await;
    assert!(cleared["unreadAt"].is_null(), "cleared: {cleared}");

    let archived = harness
        .call_ok(
            "archiveTask",
            json!({ "workspacePath": workspace, "taskId": t2 }),
        )
        .await;
    assert_eq!(archived["taskId"], json!(t2));
    let active_tasks = harness
        .call_ok("listTasks", json!({ "workspacePath": workspace }))
        .await;
    assert!(
        !active_tasks
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["taskId"] == json!(t2)),
        "archived task leaked into listTasks: {active_tasks}"
    );
    let archived_tasks = harness
        .call_ok("listArchivedTasks", json!({ "workspacePath": workspace }))
        .await;
    assert!(
        archived_tasks
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["taskId"] == json!(t2)),
        "archived tasks: {archived_tasks}"
    );

    let searched = harness
        .call_ok(
            "listTaskList",
            json!({
                "kind": "all",
                "workspaceScopes": [{ "workspacePath": workspace }],
                "sortBy": "updated",
                "search": "Renamed",
            }),
        )
        .await;
    let items = searched["items"].as_array().expect("items array");
    assert!(
        items.iter().any(|item| item["taskId"] == json!(t1)),
        "search result: {searched}"
    );
    assert!(searched["total"].as_i64().unwrap_or(0) >= 1);

    let unarchived = harness
        .call_ok(
            "unarchiveTask",
            json!({ "workspacePath": workspace, "taskId": t2 }),
        )
        .await;
    assert_eq!(unarchived["taskId"], json!(t2));
    let active_again = harness
        .call_ok("listTasks", json!({ "workspacePath": workspace }))
        .await;
    assert!(
        active_again
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["taskId"] == json!(t2)),
        "unarchived task missing from listTasks: {active_again}"
    );

    let deleted = harness
        .call_ok(
            "deleteTask",
            json!({ "workspacePath": workspace, "taskId": t2 }),
        )
        .await;
    assert_eq!(deleted, json!(null));
    let deleted_ids = harness
        .call_ok("listDeletedTaskIds", json!({ "workspacePath": workspace }))
        .await;
    assert!(deleted_ids.as_array().unwrap().contains(&json!(t2)));
    let missing_meta = harness
        .call_ok(
            "getTaskMeta",
            json!({ "workspacePath": workspace, "taskId": t2 }),
        )
        .await;
    assert_eq!(missing_meta, json!(null));

    let t3 = json_string(&create_mock_task(&harness, &workspace).await, "taskId");
    let t4 = json_string(&create_mock_task(&harness, &workspace).await, "taskId");
    harness
        .call_ok(
            "archiveTask",
            json!({ "workspacePath": workspace, "taskId": t3 }),
        )
        .await;
    harness
        .call_ok(
            "archiveTask",
            json!({ "workspacePath": workspace, "taskId": t4 }),
        )
        .await;
    let deleted_one = harness
        .call_ok(
            "deleteArchivedTask",
            json!({ "workspacePath": workspace, "taskId": t3 }),
        )
        .await;
    assert_eq!(deleted_one, json!(true));
    let deleted_again = harness
        .call_ok(
            "deleteArchivedTask",
            json!({ "workspacePath": workspace, "taskId": t3 }),
        )
        .await;
    assert_eq!(deleted_again, json!(false));

    let batch = harness
        .call_ok(
            "deleteArchivedTasks",
            json!({
                "workspacePath": workspace,
                "taskIds": [t4, t1, t3, t4],
            }),
        )
        .await;
    assert_eq!(batch["deletedTaskIds"], json!([t4]), "batch: {batch}");
    assert!(
        batch["skippedTaskIds"]
            .as_array()
            .unwrap()
            .contains(&json!(t1)),
        "batch: {batch}"
    );
    assert_eq!(batch["failedTaskIds"], json!([]), "batch: {batch}");

    let forever = harness
        .call_ok(
            "listPermanentlyDeletedTaskIds",
            json!({ "workspacePath": workspace }),
        )
        .await;
    assert!(forever.as_array().unwrap().is_empty(), "forever: {forever}");

    drop(harness);
    drop(service);
    drop(provider);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn deletion_preview_and_permanent_delete_flow() {
    let temp = TempDir::new("e2e-delete");
    let workspace = workspace_dir(&temp, "workspace");
    let provider = ScriptedProvider::new(vec![]);
    let service = service_with_resolver(paths_for(&temp), "mock", "mock-model", provider.clone());
    let harness = Harness::new(service.clone(), Duration::from_secs(10)).await;

    let t1 = json_string(&create_mock_task(&harness, &workspace).await, "taskId");
    let t2 = json_string(&create_mock_task(&harness, &workspace).await, "taskId");

    let preview_unarchived = harness
        .call_ok(
            "previewArchivedTaskDeletion",
            json!({ "workspacePath": workspace, "taskId": t1 }),
        )
        .await;
    assert_eq!(
        preview_unarchived["blockedReason"],
        json!("not-archived"),
        "preview: {preview_unarchived}"
    );

    harness
        .call_ok(
            "archiveTask",
            json!({ "workspacePath": workspace, "taskId": t2 }),
        )
        .await;
    let preview_archived = harness
        .call_ok(
            "previewArchivedTaskDeletion",
            json!({ "workspacePath": workspace, "taskId": t2 }),
        )
        .await;
    assert_ne!(
        preview_archived["blockedReason"],
        json!("not-archived"),
        "preview: {preview_archived}"
    );
    let revision = json_string(&preview_archived, "revision");

    let blocked_delete = harness
        .call_ok(
            "permanentlyDeleteArchivedTask",
            json!({
                "workspacePath": workspace,
                "taskId": t1,
                "revision": revision,
                "operationId": "op-blocked",
            }),
        )
        .await;
    assert_eq!(
        blocked_delete["status"],
        json!("blocked"),
        "blocked: {blocked_delete}"
    );
    assert_eq!(blocked_delete["reason"], json!("not-archived"));

    let batch_preview = harness
        .call_ok(
            "previewArchivedTaskDeletions",
            json!({
                "tasks": [
                    { "workspacePath": workspace, "taskId": t2 },
                    { "workspacePath": workspace },
                    { "workspacePath": workspace, "taskId": t1 },
                ],
            }),
        )
        .await;
    let results = batch_preview["results"].as_array().expect("batch results");
    assert_eq!(results.len(), 3, "batch preview: {batch_preview}");
    assert!(
        results[0].get("preview").is_some(),
        "result[0]: {}",
        results[0]
    );
    assert!(
        results[1]
            .get("error")
            .and_then(|error| error.get("code"))
            .and_then(|code| code.as_str())
            .is_some(),
        "result[1]: {}",
        results[1]
    );
    assert_eq!(
        results[2]["preview"]["blockedReason"],
        json!("not-archived"),
        "result[2]: {}",
        results[2]
    );

    let deleted = harness
        .call_ok(
            "permanentlyDeleteArchivedTask",
            json!({
                "workspacePath": workspace,
                "taskId": t2,
                "revision": revision,
                "operationId": "op-delete-1",
            }),
        )
        .await;
    assert_eq!(deleted["status"], json!("deleted"), "deleted: {deleted}");
    let forever = harness
        .call_ok(
            "listPermanentlyDeletedTaskIds",
            json!({ "workspacePath": workspace }),
        )
        .await;
    assert!(
        forever.as_array().unwrap().contains(&json!(t2)),
        "permanently deleted ids: {forever}"
    );

    drop(harness);
    drop(service);
    drop(provider);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn goal_feedback_bindings_switch_agent_and_compaction() {
    let temp = TempDir::new("e2e-goal");
    let workspace = workspace_dir(&temp, "workspace");
    let provider = ScriptedProvider::new(vec![
        MockStep::delayed_text("first answer", 350),
        MockStep::text("Summary of the conversation: hello"),
    ]);
    let service = service_with_resolver(paths_for(&temp), "mock", "mock-model", provider.clone());
    let harness = Harness::new(service.clone(), Duration::from_secs(10)).await;

    let created = create_mock_task(&harness, &workspace).await;
    let task_id = json_string(&created, "taskId");

    let mut stream = harness.listen("onDynamicStreamEvent", json!(task_id)).await;
    let mut terminal = harness
        .listen("onDynamicTaskTerminalOutcome", json!(task_id))
        .await;

    let ack = harness
        .call_ok(
            "sendPrompt",
            json!({
                "taskId": task_id,
                "traceId": "goal-input-1",
                "content": "Hello goal task",
            }),
        )
        .await;
    assert_eq!(json_string(&ack, "status"), "accepted");
    recv_until(
        &mut stream,
        |event| event["type"] == "task_run_started",
        Duration::from_secs(5),
    )
    .await
    .expect("task_run_started");

    // Compaction while a turn is active -> already_running.
    let compact_running = harness
        .call_ok(
            "compactSession",
            json!({ "taskId": task_id, "workspacePath": workspace }),
        )
        .await;
    assert_eq!(
        compact_running["compact"]["state"],
        json!("already_running"),
        "compact running: {compact_running}"
    );

    let terminal_event = recv_until(
        &mut terminal,
        |event| event["outcome"] == json!("succeeded"),
        Duration::from_secs(5),
    )
    .await
    .expect("terminal succeeded");
    assert_eq!(terminal_event["inputId"], json!("goal-input-1"));

    // Goal lifecycle.
    let show = harness
        .call_ok(
            "goalSession",
            json!({ "taskId": task_id, "workspacePath": workspace, "action": "show" }),
        )
        .await;
    assert_eq!(show["response"], json!("No active goal."));
    let set = harness
        .call_ok(
            "goalSession",
            json!({
                "taskId": task_id,
                "workspacePath": workspace,
                "action": "set",
                "objective": "Ship the feature",
            }),
        )
        .await;
    assert!(
        set["response"]
            .as_str()
            .unwrap_or("")
            .contains("Ship the feature"),
        "goal set: {set}"
    );
    let meta = harness
        .call_ok(
            "getTaskMeta",
            json!({ "workspacePath": workspace, "taskId": task_id }),
        )
        .await;
    assert_eq!(
        meta["target"]["objective"],
        json!("Ship the feature"),
        "meta: {meta}"
    );
    let pause = harness
        .call_ok(
            "goalSession",
            json!({ "taskId": task_id, "workspacePath": workspace, "action": "pause" }),
        )
        .await;
    assert!(pause["response"].as_str().unwrap_or("").contains("paused"));
    let resume = harness
        .call_ok(
            "goalSession",
            json!({ "taskId": task_id, "workspacePath": workspace, "action": "resume" }),
        )
        .await;
    assert!(resume["response"]
        .as_str()
        .unwrap_or("")
        .contains("resumed"));
    let mismatch = harness
        .call_raw(
            "goalSession",
            json!({
                "taskId": task_id,
                "workspacePath": workspace,
                "action": "show",
                "expectedRevision": 9_999_999,
            }),
        )
        .await
        .expect_err("revision mismatch must error");
    assert!(mismatch.message().contains("session revision mismatch"));
    let clear = harness
        .call_ok(
            "goalSession",
            json!({ "taskId": task_id, "workspacePath": workspace, "action": "clear" }),
        )
        .await;
    assert!(clear["response"].as_str().unwrap_or("").contains("cleared"));

    // Assistant message feedback.
    let rated = harness
        .call_ok(
            "setAssistantMessageFeedback",
            json!({
                "taskId": task_id,
                "workspacePath": workspace,
                "turnIndex": 1,
                "feedback": "like",
            }),
        )
        .await;
    let messages = rated["messages"].as_array().expect("messages");
    let assistant = messages
        .iter()
        .find(|message| message["role"] == json!("assistant"))
        .expect("assistant message");
    assert_eq!(
        assistant["feedback"],
        json!("like"),
        "assistant: {assistant}"
    );
    let invalid_feedback = harness
        .call_raw(
            "setAssistantMessageFeedback",
            json!({
                "taskId": task_id,
                "workspacePath": workspace,
                "turnIndex": 1,
                "feedback": "love",
            }),
        )
        .await
        .expect_err("invalid feedback must error");
    assert!(invalid_feedback.message().contains("InvalidParams"));
    let cleared_feedback = harness
        .call_ok(
            "setAssistantMessageFeedback",
            json!({
                "taskId": task_id,
                "workspacePath": workspace,
                "turnIndex": 1,
                "feedback": null,
            }),
        )
        .await;
    let assistant = cleared_feedback["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|message| message["role"] == json!("assistant"))
        .unwrap();
    assert!(
        assistant.get("feedback").is_none(),
        "assistant: {assistant}"
    );

    // Session bindings + switchAgent.
    let synced = harness
        .call_ok(
            "syncTaskSessionBinding",
            json!({ "workspacePath": workspace, "taskId": task_id, "provider": "glm" }),
        )
        .await;
    assert_eq!(synced["updated"], json!(true), "synced: {synced}");
    assert_eq!(synced["lastSyncedTurnIndex"], json!(1), "synced: {synced}");
    let synced_again = harness
        .call_ok(
            "syncTaskSessionBinding",
            json!({ "workspacePath": workspace, "taskId": task_id, "provider": "glm" }),
        )
        .await;
    assert_eq!(
        synced_again["updated"],
        json!(false),
        "synced again: {synced_again}"
    );
    let bad_provider = harness
        .call_raw(
            "syncTaskSessionBinding",
            json!({ "workspacePath": workspace, "taskId": task_id, "provider": "unknown" }),
        )
        .await
        .expect_err("bad provider must error");
    assert!(bad_provider.message().contains("Unsupported provider"));

    let switched = harness
        .call_ok(
            "switchAgent",
            json!({ "workspacePath": workspace, "taskId": task_id, "provider": "claude" }),
        )
        .await;
    assert_eq!(
        switched["reusedBinding"],
        json!(false),
        "switched: {switched}"
    );
    assert_eq!(switched["meta"]["provider"], json!("claude"));
    let switched_again = harness
        .call_ok(
            "switchAgent",
            json!({ "workspacePath": workspace, "taskId": task_id, "provider": "claude" }),
        )
        .await;
    assert_eq!(switched_again["reusedBinding"], json!(true));

    // Compaction accepted.
    let compact = harness
        .call_ok(
            "compactSession",
            json!({
                "taskId": task_id,
                "workspacePath": workspace,
                "inputId": "compact-1",
            }),
        )
        .await;
    assert_eq!(
        compact["compact"]["state"],
        json!("accepted"),
        "compact: {compact}"
    );
    assert!(
        compact["response"]
            .as_str()
            .unwrap_or("")
            .contains("Summary of the conversation"),
        "compact: {compact}"
    );
    assert!(compact["compact"]["operationId"].as_str().is_some());
    let snapshot = harness
        .call_ok(
            "getTaskSnapshot",
            json!({ "taskId": task_id, "workspacePath": workspace }),
        )
        .await;
    let serialized = serde_json::to_string(&snapshot["messages"]).unwrap();
    assert!(
        serialized.contains("Summary of the conversation")
            || serialized.contains("continued from a previous conversation"),
        "compacted messages: {serialized}"
    );

    drop(harness);
    drop(service);
    drop(provider);
}
