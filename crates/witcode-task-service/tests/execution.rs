mod support;

use std::time::Duration;

use serde_json::json;
use support::*;

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn permission_allow_deny_fail_closed_and_tool_snapshot_refs() {
    let temp = TempDir::new("exec-permission");
    let workspace = workspace_dir(&temp, "workspace");
    let allowed_path = temp.join("workspace").join("allowed.txt");
    let denied_path = temp.join("workspace").join("denied.txt");
    let big_content = "A".repeat(5000);
    let provider = ScriptedProvider::new(vec![
        MockStep::tool_call(
            "call-allow",
            "Write",
            json!({
                "file_path": allowed_path.to_string_lossy(),
                "content": big_content,
            }),
        ),
        MockStep::text("allowed and done"),
        MockStep::tool_call(
            "call-deny",
            "Write",
            json!({
                "file_path": denied_path.to_string_lossy(),
                "content": "must not be written",
            }),
        ),
        MockStep::text("denied and done"),
    ]);
    let service = service_with_resolver(paths_for(&temp), "mock", "mock-model", provider.clone());
    let harness = Harness::new(service.clone(), Duration::from_secs(20)).await;

    // ---- allow path ----------------------------------------------------
    let task_id = json_string(&create_mock_task(&harness, &workspace).await, "taskId");
    let mut stream = harness.listen("onDynamicStreamEvent", json!(task_id)).await;
    let mut terminal = harness
        .listen("onDynamicTaskTerminalOutcome", json!(task_id))
        .await;
    harness
        .call_ok(
            "sendPrompt",
            json!({
                "taskId": task_id,
                "traceId": "perm-allow",
                "content": "Write the file",
            }),
        )
        .await;

    let permission = recv_until(
        &mut stream,
        |event| event["type"] == "permission_request",
        Duration::from_secs(8),
    )
    .await
    .unwrap_or_else(|| panic!("missing permission_request event"));
    let request_id = json_string(&permission, "requestId");
    assert!(!request_id.is_empty());
    assert!(
        permission["options"]
            .as_array()
            .is_some_and(|options| !options.is_empty()),
        "permission: {permission}"
    );

    let unknown = harness
        .call_ok(
            "respondPermission",
            json!({
                "taskId": task_id,
                "workspacePath": workspace,
                "requestId": "unknown-request-id",
                "optionId": "allow",
                "response": { "decision": "allow" },
            }),
        )
        .await;
    assert_eq!(unknown, json!(false));

    let resolved = harness
        .call_ok(
            "respondPermission",
            json!({
                "taskId": task_id,
                "workspacePath": workspace,
                "requestId": request_id,
                "optionId": "allow",
                "response": { "decision": "allow" },
            }),
        )
        .await;
    assert_eq!(resolved, json!(true));

    let terminal_event = recv_until(
        &mut terminal,
        |event| event["taskId"] == json!(task_id),
        Duration::from_secs(8),
    )
    .await
    .unwrap_or_else(|| panic!("missing terminal outcome after permission allow"));
    assert_eq!(terminal_event["outcome"], json!("succeeded"));
    assert_eq!(
        std::fs::read_to_string(&allowed_path).expect("allowed file written"),
        big_content
    );

    // Snapshot task refs, etag and slice endpoints.
    let snapshot = harness
        .call_ok(
            "getTaskSnapshot",
            json!({ "taskId": task_id, "workspacePath": workspace }),
        )
        .await;
    let messages = snapshot["messages"].as_array().expect("messages array");
    let mut found_tool_ref = None;
    for (message_index, message) in messages.iter().enumerate() {
        let Some(tools) = message.get("tools").and_then(|tools| tools.as_array()) else {
            continue;
        };
        for (tool_index, tool) in tools.iter().enumerate() {
            if let Some(refs) = tool.get("snapshotRefs").and_then(|refs| refs.as_array()) {
                if let Some(input_ref) = refs
                    .iter()
                    .find(|item| item.get("field").and_then(|v| v.as_str()) == Some("input"))
                {
                    found_tool_ref =
                        Some((message_index, tool_index, json_string(input_ref, "refId")));
                }
            }
        }
    }
    let (message_index, _tool_index, ref_id) = found_tool_ref
        .unwrap_or_else(|| panic!("expected tool snapshotRefs in snapshot: {snapshot}"));
    let resolved_ref = harness
        .call_ok(
            "getTaskSnapshotRef",
            json!({ "taskId": task_id, "workspacePath": workspace, "refId": ref_id }),
        )
        .await;
    assert_eq!(resolved_ref["kind"], json!("tool_field"));
    assert_eq!(resolved_ref["field"], json!("input"));
    assert_eq!(
        resolved_ref["content"]["file_path"],
        json!(allowed_path.to_string_lossy())
    );
    assert!(resolved_ref["hash"].as_str().is_some());
    assert!(resolved_ref["fullBytes"].as_i64().unwrap_or(0) > 4096);

    let slice = harness
        .call_ok(
            "getTaskSnapshotToolCallsSlice",
            json!({
                "taskId": task_id,
                "workspacePath": workspace,
                "messageIndex": message_index,
                "startToolIndex": 0,
                "limit": 1,
            }),
        )
        .await;
    assert_eq!(slice["taskId"], json!(task_id));
    assert_eq!(slice["messageIndex"], json!(message_index));
    assert!(slice["totalTools"].as_i64().unwrap_or(0) >= 1);
    assert_eq!(slice["startToolIndex"], json!(0));
    assert_eq!(slice["endToolIndexExclusive"], json!(1));
    assert_eq!(slice["tools"].as_array().unwrap().len(), 1);

    let with_etag = harness
        .call_ok(
            "getTaskSnapshotWithEtag",
            json!({ "taskId": task_id, "workspacePath": workspace }),
        )
        .await;
    let etag = json_string(&with_etag, "etag");
    assert!(with_etag["snapshot"].is_object());
    let not_modified = harness
        .call_ok(
            "getTaskSnapshotWithEtag",
            json!({
                "taskId": task_id,
                "workspacePath": workspace,
                "ifNoneMatch": etag,
            }),
        )
        .await;
    assert_eq!(not_modified["notModified"], json!(true));
    assert!(not_modified["snapshot"].is_null());
    assert_eq!(not_modified["etag"], json!(etag));
    let modified = harness
        .call_ok(
            "getTaskSnapshotWithEtag",
            json!({
                "taskId": task_id,
                "workspacePath": workspace,
                "ifNoneMatch": "different-etag",
            }),
        )
        .await;
    assert!(modified["snapshot"].is_object());

    let limited = harness
        .call_ok(
            "getTaskSnapshot",
            json!({
                "taskId": task_id,
                "workspacePath": workspace,
                "messageLimit": 1,
            }),
        )
        .await;
    assert_eq!(limited["messages"].as_array().unwrap().len(), 1);
    assert_eq!(limited["history"]["truncatedBefore"], json!(true));
    assert!(limited["history"]["totalMessages"].as_i64().unwrap_or(0) >= 2);

    // ---- deny path -----------------------------------------------------
    let task2 = json_string(&create_mock_task(&harness, &workspace).await, "taskId");
    let mut stream2 = harness.listen("onDynamicStreamEvent", json!(task2)).await;
    let mut terminal2 = harness
        .listen("onDynamicTaskTerminalOutcome", json!(task2))
        .await;
    harness
        .call_ok(
            "sendPrompt",
            json!({
                "taskId": task2,
                "traceId": "perm-deny",
                "content": "Write denied file",
            }),
        )
        .await;
    let permission2 = recv_until(
        &mut stream2,
        |event| event["type"] == "permission_request",
        Duration::from_secs(8),
    )
    .await
    .unwrap_or_else(|| panic!("missing permission_request event for deny"));
    let request_id2 = json_string(&permission2, "requestId");
    let denied = harness
        .call_ok(
            "respondPermission",
            json!({
                "taskId": task2,
                "workspacePath": workspace,
                "requestId": request_id2,
                "optionId": "deny",
                "response": { "decision": "deny", "reason": "not allowed" },
            }),
        )
        .await;
    assert_eq!(denied, json!(true));
    let denied_event = recv_until(
        &mut stream2,
        |event| event["type"] == "tool_call_update" && event["status"] == json!("denied"),
        Duration::from_secs(8),
    )
    .await;
    assert!(denied_event.is_some(), "expected denied tool_call_update");
    let terminal2_event = recv_until(
        &mut terminal2,
        |event| event["taskId"] == json!(task2),
        Duration::from_secs(8),
    )
    .await
    .unwrap_or_else(|| panic!("missing terminal outcome after permission deny"));
    assert_eq!(terminal2_event["outcome"], json!("succeeded"));
    assert!(!denied_path.exists(), "denied file must not be written");

    drop(harness);
    drop(service);
    drop(provider);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn stop_generation_and_runtime_command_queue() {
    let temp = TempDir::new("exec-stop-queue");
    let workspace = workspace_dir(&temp, "workspace");
    let provider = ScriptedProvider::new(vec![
        MockStep::delayed_text("slow first", 600),
        MockStep::delayed_text("slow queued", 350),
        MockStep::text("c3 done"),
    ]);
    let service = service_with_resolver(paths_for(&temp), "mock", "mock-model", provider.clone());
    let harness = Harness::new(service.clone(), Duration::from_secs(20)).await;

    // ---- stopGeneration ------------------------------------------------
    let task_id = json_string(&create_mock_task(&harness, &workspace).await, "taskId");
    let mut stream = harness.listen("onDynamicStreamEvent", json!(task_id)).await;
    let mut terminal = harness
        .listen("onDynamicTaskTerminalOutcome", json!(task_id))
        .await;
    harness
        .call_ok(
            "sendPrompt",
            json!({
                "taskId": task_id,
                "traceId": "stop-1",
                "content": "please stop",
            }),
        )
        .await;
    recv_until(
        &mut stream,
        |event| event["type"] == "task_run_started" && event["inputId"] == "stop-1",
        Duration::from_secs(5),
    )
    .await
    .expect("task_run_started before stop");
    let active_before = harness
        .call_ok("listActiveTaskIds", json!({ "workspacePath": workspace }))
        .await;
    assert!(
        active_before.as_array().unwrap().contains(&json!(task_id)),
        "active before stop: {active_before}"
    );
    let wrong_stop = harness
        .call_raw(
            "stopGeneration",
            json!({
                "taskId": task_id,
                "workspacePath": workspace,
                "expectedForegroundExecutionId": "mismatch",
            }),
        )
        .await
        .expect_err("mismatched expected execution must fail");
    assert!(
        wrong_stop.message().contains("Stop rejected"),
        "wrong stop: {}",
        wrong_stop.message()
    );
    let stopped = harness
        .call_ok(
            "stopGeneration",
            json!({
                "taskId": task_id,
                "workspacePath": workspace,
                "expectedForegroundExecutionId": "stop-1",
            }),
        )
        .await;
    assert_eq!(stopped, json!(null));
    let terminal_event = recv_until(
        &mut terminal,
        |event| event["inputId"] == json!("stop-1"),
        Duration::from_secs(8),
    )
    .await
    .unwrap_or_else(|| panic!("missing stopped terminal outcome"));
    assert_eq!(terminal_event["outcome"], json!("stopped"));
    let active_after_stop = harness
        .call_ok("listActiveTaskIds", json!({ "workspacePath": workspace }))
        .await;
    assert_eq!(active_after_stop, json!([]));

    // ---- enqueue / promote / cancel -----------------------------------
    let task2 = json_string(&create_mock_task(&harness, &workspace).await, "taskId");
    let mut terminal2 = harness
        .listen("onDynamicTaskTerminalOutcome", json!(task2))
        .await;
    let enqueued = harness
        .call_ok(
            "enqueueTaskCommand",
            json!({
                "workspacePath": workspace,
                "taskId": task2,
                "commandId": "cmd-1",
                "traceId": "trace-1",
                "type": "send_prompt",
                "content": "queued first",
                "clientLabel": "test",
                "ownerRunId": "run-1",
            }),
        )
        .await;
    assert_eq!(enqueued["accepted"], json!(true), "enqueued: {enqueued}");
    assert_eq!(enqueued["command"]["commandId"], json!("cmd-1"));
    assert_eq!(enqueued["command"]["status"], json!("accepted"));
    assert_eq!(enqueued["command"]["workspaceKey"], json!(workspace));

    let mut running = false;
    for _ in 0..100 {
        let active = harness
            .call_ok("listActiveTaskIds", json!({ "workspacePath": workspace }))
            .await;
        if active.as_array().unwrap().contains(&json!(task2)) {
            running = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(running, "command queue should start the first command");

    let cancel_running = harness
        .call_ok(
            "cancelTaskCommand",
            json!({
                "workspacePath": workspace,
                "taskId": task2,
                "commandId": "cmd-1",
                "clientMode": "desktop-continuous",
            }),
        )
        .await;
    assert_eq!(cancel_running["canceled"], json!(false));
    assert_eq!(cancel_running["reason"], json!("already_running"));
    assert_eq!(cancel_running["status"], json!("running"));

    let missing_cancel = harness
        .call_ok(
            "cancelTaskCommand",
            json!({
                "workspacePath": workspace,
                "taskId": task2,
                "commandId": "cmd-missing",
                "clientMode": "desktop-continuous",
            }),
        )
        .await;
    assert_eq!(missing_cancel["canceled"], json!(true));
    assert_eq!(missing_cancel["reason"], json!("not_found"));

    let missing_promote = harness
        .call_raw(
            "promoteTaskCommand",
            json!({
                "workspacePath": workspace,
                "taskId": task2,
                "commandId": "cmd-missing",
                "ownerRunId": "run-1",
                "clientMode": "desktop-continuous",
            }),
        )
        .await
        .expect_err("promoting missing command must fail");
    assert_eq!(missing_promote.message(), "Task command not found.");
    assert_eq!(
        missing_promote
            .as_rpc()
            .and_then(|rpc| rpc.code.as_ref())
            .and_then(|code| match code {
                witcode_rpc::Value::String(text) => Some(text.as_str()),
                _ => None,
            }),
        Some("OWNER_COMMAND_FAILED")
    );

    let enqueue2 = harness
        .call_ok(
            "enqueueTaskCommand",
            json!({
                "workspacePath": workspace,
                "taskId": task2,
                "commandId": "cmd-2",
                "traceId": "trace-2",
                "type": "send_prompt",
                "content": "queued second",
            }),
        )
        .await;
    assert_eq!(enqueue2["accepted"], json!(true));
    let enqueue3 = harness
        .call_ok(
            "enqueueTaskCommand",
            json!({
                "workspacePath": workspace,
                "taskId": task2,
                "commandId": "cmd-3",
                "traceId": "trace-3",
                "type": "send_prompt",
                "content": "queued third",
            }),
        )
        .await;
    assert_eq!(enqueue3["accepted"], json!(true));

    let promoted = harness
        .call_ok(
            "promoteTaskCommand",
            json!({
                "workspacePath": workspace,
                "taskId": task2,
                "commandId": "cmd-3",
                "ownerRunId": "run-1",
                "clientMode": "desktop-continuous",
            }),
        )
        .await;
    assert_eq!(promoted["accepted"], json!(true), "promoted: {promoted}");
    assert_eq!(promoted["command"]["commandId"], json!("cmd-3"));
    assert_eq!(promoted["command"]["status"], json!("accepted"));

    let cancel2 = harness
        .call_ok(
            "cancelTaskCommand",
            json!({
                "workspacePath": workspace,
                "taskId": task2,
                "commandId": "cmd-2",
                "clientMode": "desktop-continuous",
            }),
        )
        .await;
    assert_eq!(cancel2["canceled"], json!(true), "cancel2: {cancel2}");
    assert_eq!(cancel2["status"], json!("accepted"));

    let first_terminal = recv_until(
        &mut terminal2,
        |event| event["taskId"] == json!(task2),
        Duration::from_secs(8),
    )
    .await
    .unwrap_or_else(|| panic!("missing first queued terminal outcome"));
    assert_eq!(first_terminal["inputId"], json!("trace-1"));
    assert_eq!(first_terminal["outcome"], json!("succeeded"));
    let second_terminal = recv_until(
        &mut terminal2,
        |event| event["taskId"] == json!(task2),
        Duration::from_secs(8),
    )
    .await
    .unwrap_or_else(|| panic!("missing promoted terminal outcome"));
    assert_eq!(second_terminal["inputId"], json!("trace-3"));
    assert_eq!(second_terminal["outcome"], json!("succeeded"));
    let extra_terminal = recv_until(&mut terminal2, |_| true, Duration::from_millis(300)).await;
    assert!(extra_terminal.is_none(), "cancelled cmd-2 must not run");

    // Malformed command parameters yield structured errors.
    let bad_type = harness
        .call_raw(
            "enqueueTaskCommand",
            json!({
                "workspacePath": workspace,
                "taskId": task2,
                "commandId": "cmd-x",
                "traceId": "trace-x",
                "type": "unsupported",
                "content": "x",
            }),
        )
        .await
        .expect_err("unsupported command type must fail");
    assert!(bad_type.message().contains("InvalidParams"));

    // Elicitation responses are fail-closed and validated.
    let elicitation = harness
        .call_ok(
            "respondElicitation",
            json!({
                "taskId": task2,
                "workspacePath": workspace,
                "requestId": "elicit-1",
                "action": "accept",
            }),
        )
        .await;
    assert_eq!(elicitation, json!(false));
    let bad_elicitation = harness
        .call_raw(
            "respondElicitation",
            json!({
                "taskId": task2,
                "workspacePath": workspace,
                "requestId": "elicit-1",
                "action": "bogus",
            }),
        )
        .await
        .expect_err("invalid elicitation action must fail");
    assert!(bad_elicitation.message().contains("InvalidParams"));

    drop(harness);
    drop(service);
    drop(provider);
}
