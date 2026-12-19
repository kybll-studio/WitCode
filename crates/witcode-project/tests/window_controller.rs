mod support;

use std::fs;
use std::sync::Arc;
use std::time::Duration;

use rusqlite::params;
use serde_json::{json, Value as Json};
use support::*;
use witcode_project::{
    InMemoryWindowBackend, ProjectDisplayOrderKey, ProjectHost, TaskAddress, WindowBackend,
};
use witcode_rpc::EventSubscription;
use witcode_storage::sqlite::session_db::{SessionDatabase, SessionDatabaseOptions};

async fn call_ok(harness: &Harness, method: &str, call_args: Vec<Json>) -> Json {
    let ch = harness.client.get_channel("window-controller");
    let value = ch
        .call(method, args(call_args))
        .await
        .unwrap_or_else(|error| panic!("{method} failed: {}", error.message()));
    to_json(&value)
}

async fn call_err(harness: &Harness, method: &str, call_args: Vec<Json>) -> String {
    let ch = harness.client.get_channel("window-controller");
    ch.call(method, args(call_args))
        .await
        .err()
        .unwrap_or_else(|| panic!("{method} unexpectedly succeeded"))
        .message()
}

async fn next_event(sub: &mut EventSubscription) -> Json {
    let value = tokio::time::timeout(Duration::from_secs(3), sub.recv())
        .await
        .expect("event timeout")
        .expect("event stream closed");
    to_json(&value)
}

async fn expect_no_event(sub: &mut EventSubscription, ms: u64) {
    if let Ok(Some(value)) = tokio::time::timeout(Duration::from_millis(ms), sub.recv()).await {
        panic!("unexpected event: {value:?}");
    }
}

fn addr(ws: &str, task_id: &str) -> Json {
    json!({ "workspacePath": ws, "taskId": task_id })
}

fn single_task_unread(host: &Arc<ProjectHost>, ws: &str, task_id: &str) -> (Option<i64>, i64) {
    host.shared_db
        .with(|conn| {
            conn.query_row(
                "SELECT unread_at, coalesce(last_unread_at,0) FROM tasks WHERE workspace_key=? AND task_id=?",
                params![ws, task_id],
                |row| Ok((row.get::<_, Option<i64>>(0)?, row.get::<_, i64>(1)?)),
            )
            .map_err(|error| witcode_project::plain(error.to_string()))
        })
        .expect("query unread columns")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn window_controller_list_meta_events_and_subscriptions() {
    let (temp, host, harness) = setup("controller-list").await;
    let ws_path = temp.join("ws");
    fs::create_dir_all(&ws_path).unwrap();
    let ws = ws_path.to_string_lossy().into_owned();

    insert_task(
        &host.shared_db,
        &TestTask::new(&ws, "t1", "Task 1")
            .created_at(100)
            .updated_at(200)
            .status("completed")
            .searchable("alpha needle one"),
    );
    insert_task(
        &host.shared_db,
        &TestTask::new(&ws, "t2", "Pinned task")
            .created_at(500)
            .updated_at(300)
            .pinned(true),
    );
    insert_task(
        &host.shared_db,
        &TestTask::new(&ws, "t3", "Archived task")
            .created_at(50)
            .updated_at(400)
            .archived(true)
            .status("error"),
    );
    insert_task(
        &host.shared_db,
        &TestTask::new(&ws, "t4", "Needle report")
            .created_at(400)
            .updated_at(150)
            .searchable("body"),
    );
    insert_task(
        &host.shared_db,
        &TestTask::new(&ws, "t5", "Deleted task")
            .updated_at(999)
            .deleted(true),
    );

    let scopes = json!([{ "workspacePath": ws }]);

    // timeline
    let timeline = call_ok(
        &harness,
        "listTaskList",
        vec![json!({ "kind": "timeline", "workspaceScopes": scopes, "sortBy": "updated" })],
    )
    .await;
    let items = arr_field(&timeline, "items");
    let ids: Vec<&str> = items.iter().map(|item| str_field(item, "taskId")).collect();
    assert_eq!(ids, vec!["t1", "t4"]);
    assert_eq!(timeline.get("total"), Some(&json!(2)));
    assert_eq!(timeline.get("hasMore"), Some(&json!(false)));
    assert_eq!(str_field(&items[0], "sourceAvailability"), "online");
    assert_eq!(str_field(&items[0], "liveStatus"), "completed");
    assert_eq!(str_field(&items[0], "workspacePath"), ws);
    assert_eq!(str_field(&items[1], "liveStatus"), "idle");

    // pinned
    let pinned = call_ok(
        &harness,
        "listTaskList",
        vec![json!({ "kind": "pinned", "workspaceScopes": scopes, "sortBy": "updated" })],
    )
    .await;
    assert_eq!(
        arr_field(&pinned, "items")
            .iter()
            .map(|item| str_field(item, "taskId"))
            .collect::<Vec<_>>(),
        vec!["t2"]
    );

    // archived
    let archived = call_ok(
        &harness,
        "listTaskList",
        vec![json!({ "kind": "archived", "workspaceScopes": scopes, "sortBy": "updated" })],
    )
    .await;
    let archived_items = arr_field(&archived, "items");
    assert_eq!(archived_items.len(), 1);
    assert_eq!(str_field(&archived_items[0], "taskId"), "t3");
    assert_eq!(str_field(&archived_items[0], "liveStatus"), "error");

    // active
    let active = call_ok(
        &harness,
        "listTaskList",
        vec![json!({ "kind": "active", "workspaceScopes": scopes, "sortBy": "updated" })],
    )
    .await;
    assert_eq!(
        arr_field(&active, "items")
            .iter()
            .map(|item| str_field(item, "taskId"))
            .collect::<Vec<_>>(),
        vec!["t2", "t1", "t4"]
    );

    // all sorted by updated
    let all = call_ok(
        &harness,
        "listTaskList",
        vec![json!({ "kind": "all", "workspaceScopes": scopes, "sortBy": "updated" })],
    )
    .await;
    assert_eq!(
        arr_field(&all, "items")
            .iter()
            .map(|item| str_field(item, "taskId"))
            .collect::<Vec<_>>(),
        vec!["t3", "t2", "t1", "t4"]
    );

    // sorted by created
    let created = call_ok(
        &harness,
        "listTaskList",
        vec![json!({ "kind": "all", "workspaceScopes": scopes, "sortBy": "created" })],
    )
    .await;
    assert_eq!(
        arr_field(&created, "items")
            .iter()
            .map(|item| str_field(item, "taskId"))
            .collect::<Vec<_>>(),
        vec!["t2", "t4", "t1", "t3"]
    );

    // taskIds filter
    let filtered = call_ok(
        &harness,
        "listTaskList",
        vec![json!({
            "kind": "all",
            "workspaceScopes": scopes,
            "sortBy": "updated",
            "taskIds": ["t1", "missing"]
        })],
    )
    .await;
    assert_eq!(arr_field(&filtered, "items").len(), 1);
    assert_eq!(str_field(&arr_field(&filtered, "items")[0], "taskId"), "t1");
    assert_eq!(filtered.get("total"), Some(&json!(1)));
    let empty_ids = call_ok(
        &harness,
        "listTaskList",
        vec![json!({
            "kind": "all",
            "workspaceScopes": scopes,
            "sortBy": "updated",
            "taskIds": []
        })],
    )
    .await;
    assert_eq!(arr_field(&empty_ids, "items").len(), 0);
    assert_eq!(empty_ids.get("total"), Some(&json!(0)));

    // host scope
    let host_list = call_ok(
        &harness,
        "listTaskList",
        vec![json!({ "kind": "timeline", "workspaceScopes": "host", "sortBy": "updated" })],
    )
    .await;
    let host_items = arr_field(&host_list, "items");
    assert_eq!(
        host_items
            .iter()
            .map(|item| str_field(item, "taskId"))
            .collect::<Vec<_>>(),
        vec!["t1", "t4"]
    );
    assert_eq!(host_list.get("total"), Some(&json!(2)));
    assert_eq!(str_field(&host_items[0], "sourceAvailability"), "online");
    assert_eq!(str_field(&host_items[0], "liveStatus"), "completed");

    // search + limit
    let search = call_ok(
        &harness,
        "listTaskList",
        vec![json!({
            "kind": "all",
            "workspaceScopes": [{ "workspacePath": ws, "workspacePurpose": "conversation" }],
            "sortBy": "updated",
            "search": "needle",
            "limit": 1
        })],
    )
    .await;
    let search_items = arr_field(&search, "items");
    assert_eq!(search_items.len(), 1);
    assert_eq!(search.get("total"), Some(&json!(2)));
    assert_eq!(search.get("hasMore"), Some(&json!(true)));
    assert_eq!(str_field(&search_items[0], "taskId"), "t1");
    assert!(!arr_field(&search_items[0], "searchSnippets").is_empty());
    assert!(search_items[0].get("searchSnippet").is_some());

    // Invalid query validation.
    assert!(!call_err(
        &harness,
        "listTaskList",
        vec![json!({ "kind": "bogus", "workspaceScopes": scopes, "sortBy": "updated" })]
    )
    .await
    .is_empty());

    // getTaskMeta
    let meta = call_ok(
        &harness,
        "getTaskMeta",
        vec![json!({ "address": addr(&ws, "t1") })],
    )
    .await;
    assert_eq!(str_field(&meta, "taskId"), "t1");
    assert_eq!(str_field(&meta, "title"), "Task 1");
    assert_eq!(str_field(&meta, "status"), "completed");
    assert_eq!(str_field(&meta, "workspacePath"), ws);
    let deleted_meta = call_ok(
        &harness,
        "getTaskMeta",
        vec![json!({ "address": addr(&ws, "t5") })],
    )
    .await;
    assert_eq!(deleted_meta, Json::Null);
    let missing_meta = call_ok(
        &harness,
        "getTaskMeta",
        vec![json!({ "address": addr(&ws, "missing") })],
    )
    .await;
    assert_eq!(missing_meta, Json::Null);
    assert!(!call_err(
        &harness,
        "getTaskMeta",
        vec![
            json!({ "address": { "workspacePath": ws, "taskId": "t1", "remoteSessionId": "r1" } })
        ]
    )
    .await
    .is_empty());

    // ── Events + controller V4 subscriptions ────────────────────────────────
    let controller_ch = harness.client.get_channel("window-controller");
    let mut frame_sub = controller_ch
        .listen("onDynamicControllerFrame", args(vec![]))
        .await
        .expect("listen frames");
    let mut unread_sub = controller_ch
        .listen("onDynamicTaskUnreadSignal", args(vec![]))
        .await
        .expect("listen unread");
    let mut removed_sub = controller_ch
        .listen("onDynamicTasksRemovedSignal", args(vec![]))
        .await
        .expect("listen removed");

    // Subscribe tasks topic -> ack + snapshot frame.
    let tasks_ack = call_ok(
        &harness,
        "subscribeControllerV4",
        vec![json!({ "topic": "controller/tasks-index" })],
    )
    .await;
    let ack = tasks_ack.get("ack").expect("ack");
    let tasks_sub_id = str_field(ack, "subscriptionId").to_owned();
    assert_eq!(str_field(ack, "mode"), "snapshot");
    assert!(!str_field(ack, "logEpoch").is_empty());

    let frame = next_event(&mut frame_sub).await;
    assert_eq!(str_field(&frame, "topic"), "controller/tasks-index");
    assert_eq!(str_field(&frame, "subscriptionId"), tasks_sub_id);
    assert_eq!(frame["payload"]["kind"], "snapshot");
    let snapshot_tasks = frame["payload"]["snapshot"]["tasks"].as_array().unwrap();
    assert_eq!(snapshot_tasks.len(), 4);
    let t2_row = snapshot_tasks
        .iter()
        .find(|row| row["address"]["taskId"] == "t2")
        .expect("t2 row");
    assert_eq!(
        t2_row["membership"],
        json!({ "pinned": true, "archived": false, "active": true })
    );
    assert_eq!(t2_row["sourceAvailability"], "online");
    assert_eq!(t2_row["liveStatus"], "idle");
    let t3_row = snapshot_tasks
        .iter()
        .find(|row| row["address"]["taskId"] == "t3")
        .expect("t3 row");
    assert_eq!(
        t3_row["membership"],
        json!({ "pinned": false, "archived": true, "active": false })
    );
    assert_eq!(t3_row["liveStatus"], "error");
    let t1_row = snapshot_tasks
        .iter()
        .find(|row| row["address"]["taskId"] == "t1")
        .expect("t1 row");
    assert_eq!(str_field(&t1_row["meta"], "title"), "Task 1");

    // Subscribe workspaces topic -> ack + snapshot frame.
    let ws_ack = call_ok(
        &harness,
        "subscribeControllerV4",
        vec![json!({ "topic": "controller/workspaces", "visibility": "foreground" })],
    )
    .await;
    let ws_sub_id = str_field(ws_ack.get("ack").unwrap(), "subscriptionId").to_owned();
    let ws_frame = next_event(&mut frame_sub).await;
    assert_eq!(str_field(&ws_frame, "topic"), "controller/workspaces");
    assert_eq!(str_field(&ws_frame, "subscriptionId"), ws_sub_id);
    let workspaces = ws_frame["payload"]["snapshot"]["workspaces"]
        .as_array()
        .unwrap();
    assert_eq!(workspaces.len(), 1);
    assert_eq!(str_field(&workspaces[0], "workspacePath"), ws);
    assert_eq!(str_field(&workspaces[0], "sourceAvailability"), "online");
    assert_eq!(str_field(&workspaces[0], "connectionState"), "online");

    // Mutating emits task delta frames to the tasks subscription only.
    let renamed = call_ok(
        &harness,
        "mutateTask",
        vec![json!({
            "address": addr(&ws, "t1"),
            "mutation": { "kind": "rename", "title": "Task 1 Renamed" }
        })],
    )
    .await;
    assert_eq!(str_field(&renamed, "title"), "Task 1 Renamed");
    assert_eq!(renamed.get("titleOverridden"), Some(&Json::Bool(true)));

    let delta_frame = next_event(&mut frame_sub).await;
    assert_eq!(str_field(&delta_frame, "topic"), "controller/tasks-index");
    assert_eq!(str_field(&delta_frame, "subscriptionId"), tasks_sub_id);
    assert_eq!(delta_frame["payload"]["kind"], "deltas");
    let deltas = delta_frame["payload"]["deltas"].as_array().unwrap();
    assert_eq!(deltas.len(), 1);
    assert_eq!(deltas[0]["op"], "task.upserted");
    assert_eq!(deltas[0]["task"]["address"]["taskId"], "t1");
    assert_eq!(deltas[0]["task"]["meta"]["title"], "Task 1 Renamed");
    expect_no_event(&mut frame_sub, 150).await;

    // resync emits a fresh snapshot and ack.
    let resync = call_ok(
        &harness,
        "resyncControllerV4",
        vec![json!({ "subscriptionId": tasks_sub_id, "forceSnapshot": true })],
    )
    .await;
    assert_eq!(
        str_field(resync.get("ack").unwrap(), "subscriptionId"),
        tasks_sub_id
    );
    assert_eq!(str_field(resync.get("ack").unwrap(), "mode"), "snapshot");
    let resync_frame = next_event(&mut frame_sub).await;
    assert_eq!(resync_frame["payload"]["kind"], "snapshot");
    let resync_t1 = resync_frame["payload"]["snapshot"]["tasks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["address"]["taskId"] == "t1")
        .expect("t1 in resync");
    assert_eq!(str_field(&resync_t1["meta"], "title"), "Task 1 Renamed");

    // unsubscribe removes the subscription; resync then fails with the message.
    call_ok(
        &harness,
        "unsubscribeControllerV4",
        vec![json!({ "subscriptionId": tasks_sub_id })],
    )
    .await;
    let resync_err = call_err(
        &harness,
        "resyncControllerV4",
        vec![json!({ "subscriptionId": tasks_sub_id })],
    )
    .await;
    assert_eq!(
        resync_err,
        format!("未找到 Controller subscription，subscriptionId={tasks_sub_id}")
    );
    assert!(!call_err(
        &harness,
        "subscribeControllerV4",
        vec![json!({ "topic": "controller/bogus" })]
    )
    .await
    .is_empty());
    assert!(!call_err(
        &harness,
        "subscribeControllerV4",
        vec![json!({ "topic": "controller/tasks-index", "base": { "logEpoch": "e", "seq": -1 } })]
    )
    .await
    .is_empty());

    // Unread signal event via public notify hook.
    let address = TaskAddress {
        source_server_id: None,
        remote_session_id: None,
        workspace_path: ws.clone(),
        workspace_identity: None,
        task_id: "t1".to_owned(),
    };
    host.window_controller
        .notify_task_unread(&address, 4242, "completed");
    let unread_event = next_event(&mut unread_sub).await;
    assert_eq!(unread_event["updatedAt"], 4242);
    assert_eq!(unread_event["status"], "completed");
    assert_eq!(unread_event["address"]["taskId"], "t1");

    // Unknown method/event error text.
    assert_eq!(
        call_err(&harness, "notAMethod", vec![]).await,
        "Method not found: notAMethod"
    );
    let channel_impl =
        witcode_project::WindowControllerChannel::new(host.window_controller.clone());
    let listen_err = direct_listen(&channel_impl, Arc::new("ctx".to_owned()), "onUnknownSignal")
        .err()
        .expect("unknown event must fail");
    assert_eq!(listen_err.message(), "Event not found: onUnknownSignal");

    // No unexpected removed events during this test.
    expect_no_event(&mut removed_sub, 50).await;
    frame_sub.dispose();
    unread_sub.dispose();
    removed_sub.dispose();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn window_controller_mutations_lifecycle_and_batch_delete() {
    let (temp, host, harness) = setup("controller-mutations").await;
    let ws_path = temp.join("ws");
    fs::create_dir_all(&ws_path).unwrap();
    let ws = ws_path.to_string_lossy().into_owned();

    insert_task(
        &host.shared_db,
        &TestTask::new(&ws, "t1", "Task 1").updated_at(100),
    );
    insert_task(
        &host.shared_db,
        &TestTask::new(&ws, "t2", "Archived 2")
            .archived(true)
            .updated_at(200),
    );
    insert_task(
        &host.shared_db,
        &TestTask::new(&ws, "t3", "Archived 3")
            .archived(true)
            .updated_at(250),
    );
    insert_task(
        &host.shared_db,
        &TestTask::new(&ws, "t4", "Task 4").updated_at(300),
    );
    insert_task(
        &host.shared_db,
        &TestTask::new(&ws, "t5", "Pinned 5")
            .pinned(true)
            .updated_at(150),
    );

    host.shared_db
        .with(|conn| {
            conn.execute(
                "INSERT INTO automations(automation_id,cron_expr,prompt,workspace_key,workspace_path,target_task_id,enabled,lifecycle_status,created_at,updated_at) VALUES('auto-1','* * * * *','prompt',?,?,'t1',1,'active',1,1)",
                params![ws, ws],
            )
            .map_err(|error| witcode_project::plain(error.to_string()))?;
            Ok(())
        })
        .unwrap();

    let controller_ch = harness.client.get_channel("window-controller");
    let mut removed_sub = controller_ch
        .listen("onDynamicTasksRemovedSignal", args(vec![]))
        .await
        .expect("listen removed");

    // rename
    let renamed = call_ok(
        &harness,
        "mutateTask",
        vec![json!({
            "address": addr(&ws, "t1"),
            "mutation": { "kind": "rename", "title": "Renamed" }
        })],
    )
    .await;
    assert_eq!(str_field(&renamed, "title"), "Renamed");
    assert_eq!(renamed.get("titleOverridden"), Some(&Json::Bool(true)));
    let row = read_task_row(&host.shared_db, &ws, "t1").unwrap();
    assert_eq!(row.4, 1, "title_overridden should be persisted");
    let missing_rename = call_err(
        &harness,
        "mutateTask",
        vec![json!({
            "address": addr(&ws, "missing"),
            "mutation": { "kind": "rename", "title": "X" }
        })],
    )
    .await;
    assert_eq!(missing_rename, "没有与任务地址匹配的 source");

    // pin / unpin
    call_ok(
        &harness,
        "mutateTask",
        vec![json!({
            "address": addr(&ws, "t1"),
            "mutation": { "kind": "pin", "pinned": true }
        })],
    )
    .await;
    assert_eq!(read_task_row(&host.shared_db, &ws, "t1").unwrap().0, 1);
    call_ok(
        &harness,
        "mutateTask",
        vec![json!({
            "address": addr(&ws, "t5"),
            "mutation": { "kind": "pin", "pinned": false }
        })],
    )
    .await;
    assert_eq!(read_task_row(&host.shared_db, &ws, "t5").unwrap().0, 0);

    // mark-unread / mark-read with CAS.
    let unread1 = call_ok(
        &harness,
        "mutateTask",
        vec![json!({
            "address": addr(&ws, "t1"),
            "mutation": { "kind": "mark-unread" }
        })],
    )
    .await;
    let marker1 = unread1
        .get("unreadAt")
        .and_then(json_i64)
        .expect("unreadAt marker");
    assert!(marker1 > 0);
    let meta_after_unread = call_ok(
        &harness,
        "getTaskMeta",
        vec![json!({ "address": addr(&ws, "t1") })],
    )
    .await;
    assert_eq!(
        meta_after_unread.get("unreadAt").and_then(json_i64),
        Some(marker1)
    );

    let unread2 = call_ok(
        &harness,
        "mutateTask",
        vec![json!({
            "address": addr(&ws, "t1"),
            "mutation": { "kind": "mark-unread" }
        })],
    )
    .await;
    let marker2 = unread2
        .get("unreadAt")
        .and_then(json_i64)
        .expect("second unread marker");
    assert!(marker2 > marker1);

    // Stale CAS keeps the unread marker.
    let stale = call_ok(
        &harness,
        "mutateTask",
        vec![json!({
            "address": addr(&ws, "t1"),
            "mutation": { "kind": "mark-read", "expectedUnreadAt": marker1 }
        })],
    )
    .await;
    assert_eq!(stale.get("unreadAt").and_then(json_i64), Some(marker2));

    // Matching CAS clears it and advances last_unread_at.
    let cleared = call_ok(
        &harness,
        "mutateTask",
        vec![json!({
            "address": addr(&ws, "t1"),
            "mutation": { "kind": "mark-read", "expectedUnreadAt": marker2 }
        })],
    )
    .await;
    assert!(cleared.get("unreadAt").is_none());
    let (unread_at, last_unread_at) = single_task_unread(&host, &ws, "t1");
    assert_eq!(unread_at, None);
    assert!(last_unread_at >= marker2);

    // mark-read without expected also clears and errors for missing task index rows.
    call_ok(
        &harness,
        "mutateTask",
        vec![json!({
            "address": addr(&ws, "t1"),
            "mutation": { "kind": "mark-unread" }
        })],
    )
    .await;
    let cleared_any = call_ok(
        &harness,
        "mutateTask",
        vec![json!({
            "address": addr(&ws, "t1"),
            "mutation": { "kind": "mark-read" }
        })],
    )
    .await;
    assert!(cleared_any.get("unreadAt").is_none());

    // open / resume return projected meta.
    for kind in ["open", "resume"] {
        let result = call_ok(
            &harness,
            "mutateTask",
            vec![json!({
                "address": addr(&ws, "t1"),
                "mutation": { "kind": kind }
            })],
        )
        .await;
        assert_eq!(str_field(&result, "taskId"), "t1");
    }

    // archive pauses active automations and emits a non-permanent removal signal.
    let archived = call_ok(
        &harness,
        "mutateTask",
        vec![json!({
            "address": addr(&ws, "t1"),
            "mutation": { "kind": "archive", "archived": true }
        })],
    )
    .await;
    assert_eq!(str_field(&archived, "taskId"), "t1");
    assert_eq!(read_task_row(&host.shared_db, &ws, "t1").unwrap().1, 1);
    let automation: (i64, String) = host
        .shared_db
        .with(|conn| {
            conn.query_row(
                "SELECT enabled,lifecycle_status FROM automations WHERE automation_id='auto-1'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .map_err(|error| witcode_project::plain(error.to_string()))
        })
        .unwrap();
    assert_eq!(automation, (0, "paused".to_owned()));
    let signal = next_event(&mut removed_sub).await;
    assert_eq!(
        signal,
        json!({
            "workspacePath": ws,
            "taskIds": ["t1"],
            "permanentlyDeleted": false
        })
    );

    // unarchive sets unarchived_at and emits no removal signal.
    call_ok(
        &harness,
        "mutateTask",
        vec![json!({
            "address": addr(&ws, "t1"),
            "mutation": { "kind": "archive", "archived": false }
        })],
    )
    .await;
    let row = read_task_row(&host.shared_db, &ws, "t1").unwrap();
    assert_eq!(row.1, 0);
    let unarchived_at: Option<i64> = host
        .shared_db
        .with(|conn| {
            conn.query_row(
                "SELECT unarchived_at FROM tasks WHERE workspace_key=? AND task_id='t1'",
                params![ws],
                |row| row.get(0),
            )
            .map_err(|error| witcode_project::plain(error.to_string()))
        })
        .unwrap();
    assert!(unarchived_at.is_some());
    expect_no_event(&mut removed_sub, 100).await;

    // delete active task emits removal and returns null projected meta.
    let deleted = call_ok(
        &harness,
        "mutateTask",
        vec![json!({
            "address": addr(&ws, "t4"),
            "mutation": { "kind": "delete" }
        })],
    )
    .await;
    assert_eq!(deleted, Json::Null);
    let row = read_task_row(&host.shared_db, &ws, "t4").unwrap();
    assert_eq!((row.2, row.3), (1, 1));
    let signal = next_event(&mut removed_sub).await;
    assert_eq!(
        signal,
        json!({
            "workspacePath": ws,
            "taskIds": ["t4"],
            "permanentlyDeleted": false
        })
    );
    let deleted_meta = call_ok(
        &harness,
        "getTaskMeta",
        vec![json!({ "address": addr(&ws, "t4") })],
    )
    .await;
    assert_eq!(deleted_meta, Json::Null);

    // mutateTask delete-archived sets handoff flag (bit 1) and returns projected null.
    let deleted_arch = call_ok(
        &harness,
        "mutateTask",
        vec![json!({
            "address": addr(&ws, "t3"),
            "mutation": { "kind": "delete-archived" }
        })],
    )
    .await;
    assert_eq!(deleted_arch, Json::Null);
    let row = read_task_row(&host.shared_db, &ws, "t3").unwrap();
    assert_eq!((row.2, row.3), (1, 1));
    let handoff: i64 = host
        .shared_db
        .with(|conn| {
            conn.query_row(
                "SELECT handoff_pending FROM tasks WHERE workspace_key=? AND task_id='t3'",
                params![ws],
                |row| row.get(0),
            )
            .map_err(|error| witcode_project::plain(error.to_string()))
        })
        .unwrap();
    assert_eq!(handoff & 1, 1);
    let signal = next_event(&mut removed_sub).await;
    assert_eq!(signal["taskIds"], json!(["t3"]));
    assert_eq!(signal["permanentlyDeleted"], false);

    // deleteArchivedTask returns bool and is idempotent false afterwards.
    let removed = call_ok(
        &harness,
        "deleteArchivedTask",
        vec![json!({ "address": addr(&ws, "t2") })],
    )
    .await;
    assert_eq!(removed, Json::Bool(true));
    let row = read_task_row(&host.shared_db, &ws, "t2").unwrap();
    assert_eq!((row.2, row.3), (1, 1));
    let signal = next_event(&mut removed_sub).await;
    assert_eq!(signal["taskIds"], json!(["t2"]));
    let removed_again = call_ok(
        &harness,
        "deleteArchivedTask",
        vec![json!({ "address": addr(&ws, "t2") })],
    )
    .await;
    assert_eq!(removed_again, Json::Bool(false));
    expect_no_event(&mut removed_sub, 100).await;

    // deleteArchivedTasks dedupes, skips non-archived/missing and emits one signal.
    insert_task(
        &host.shared_db,
        &TestTask::new(&ws, "a1", "Archived A1")
            .archived(true)
            .updated_at(400),
    );
    insert_task(
        &host.shared_db,
        &TestTask::new(&ws, "a2", "Archived A2")
            .archived(true)
            .updated_at(500),
    );
    let batch = call_ok(
        &harness,
        "deleteArchivedTasks",
        vec![json!({ "address": addr(&ws, "t1"), "taskIds": ["a1", "a2", "a1", "missing", "t1"] })],
    )
    .await;
    assert_eq!(batch.get("deletedTaskIds"), Some(&json!(["a1", "a2"])));
    assert_eq!(batch.get("skippedTaskIds"), Some(&json!(["missing", "t1"])));
    assert_eq!(batch.get("failedTaskIds"), Some(&json!([])));
    let signal = next_event(&mut removed_sub).await;
    assert_eq!(signal["taskIds"], json!(["a1", "a2"]));
    assert_eq!(read_task_row(&host.shared_db, &ws, "a1").unwrap().2, 1);
    assert_eq!(read_task_row(&host.shared_db, &ws, "a2").unwrap().2, 1);

    // Empty batch is a no-op.
    let empty_batch = call_ok(
        &harness,
        "deleteArchivedTasks",
        vec![json!({ "address": addr(&ws, "t1"), "taskIds": [] })],
    )
    .await;
    assert_eq!(
        empty_batch,
        json!({ "deletedTaskIds": [], "skippedTaskIds": [], "failedTaskIds": [] })
    );
    // Only non-archived tasks -> all skipped, no event.
    let skipped_batch = call_ok(
        &harness,
        "deleteArchivedTasks",
        vec![json!({ "address": addr(&ws, "t1"), "taskIds": ["t1"] })],
    )
    .await;
    assert_eq!(skipped_batch.get("deletedTaskIds"), Some(&json!([])));
    assert_eq!(skipped_batch.get("skippedTaskIds"), Some(&json!(["t1"])));
    expect_no_event(&mut removed_sub, 100).await;

    removed_sub.dispose();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn window_controller_set_project_display_order_and_normalization() {
    let temp = TempDir::new("display-order");
    let backend = Arc::new(InMemoryWindowBackend::new());
    let host = Arc::new(
        ProjectHost::with_backend(
            temp.paths(),
            Some(Arc::clone(&backend) as Arc<dyn WindowBackend>),
        )
        .expect("host with backend"),
    );
    let harness = Harness::new().await;
    host.register(&harness.server);

    let changes_ch = harness.client.get_channel("window-project-changes");
    let mut changes = changes_ch
        .listen("onDidChange", args(vec![]))
        .await
        .expect("listen changes");

    let messy = json!([
        { "hostId": "local", "projectId": "p1" },
        { "hostId": "local", "projectId": "p1" },
        { "hostId": "", "projectId": "empty-host" },
        { "hostId": "h", "projectId": "p2" },
        "not-an-object",
        { "projectId": "missing-host" },
        { "hostId": "local", "projectId": "" }
    ]);
    let result = call_ok(
        &harness,
        "setProjectDisplayOrder",
        vec![json!({ "order": messy })],
    )
    .await;
    assert_eq!(result, Json::Null);
    let expected = vec![
        ProjectDisplayOrderKey {
            host_id: "local".to_owned(),
            project_id: "p1".to_owned(),
        },
        ProjectDisplayOrderKey {
            host_id: "h".to_owned(),
            project_id: "p2".to_owned(),
        },
    ];
    assert_eq!(backend.project_display_order(), expected);
    assert_eq!(host.display_order.get(), Some(expected.clone()));
    let _ = next_event(&mut changes).await;

    // Same normalized order -> no change event and no backend call (list count stays).
    call_ok(
        &harness,
        "setProjectDisplayOrder",
        vec![json!({ "order": messy })],
    )
    .await;
    expect_no_event(&mut changes, 200).await;

    // Reordered list replaces the order and notifies.
    call_ok(
        &harness,
        "setProjectDisplayOrder",
        vec![json!({ "order": [{ "hostId": "h", "projectId": "p2" }, { "hostId": "local", "projectId": "p1" }] })],
    )
    .await;
    let reordered = backend.project_display_order();
    assert_eq!(reordered[0].host_id, "h");
    assert_eq!(reordered[0].project_id, "p2");
    let _ = next_event(&mut changes).await;

    // Non-array input normalizes to empty order.
    call_ok(
        &harness,
        "setProjectDisplayOrder",
        vec![json!({ "order": "garbage" })],
    )
    .await;
    assert!(backend.project_display_order().is_empty());
    let _ = next_event(&mut changes).await;

    // WindowProject readTree exposes the normalized order as top-level projectOrder.
    let project = call_ok(
        &harness,
        "setProjectDisplayOrder",
        vec![json!({ "order": [{ "hostId": "local", "projectId": "p9" }] })],
    )
    .await;
    assert_eq!(project, Json::Null);
    let _ = next_event(&mut changes).await;
    let wp_ch = harness.client.get_channel("window-project");
    let tree = wp_ch
        .call("readTree", args(vec![json!({})]))
        .await
        .expect("window-project readTree");
    let tree = to_json(&tree);
    assert_eq!(
        tree.get("projectOrder"),
        Some(&json!([{ "hostId": "local", "projectId": "p9" }]))
    );

    changes.dispose();
}

fn insert_session_row(conn: &rusqlite::Connection, id: &str, directory: &str, title: &str) {
    conn.execute(
        "INSERT INTO session(id,project_id,slug,directory,title,version,time_created,time_updated) VALUES(?,?,?,?,?,?,?,?)",
        params![id, "project-1", id, directory, title, "1", 100_i64, 200_i64],
    )
    .expect("insert session row");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn window_controller_preview_and_permanent_delete_archived_tasks() {
    let (temp, host, harness) = setup("controller-delete").await;
    let ws_path = temp.join("ws");
    fs::create_dir_all(&ws_path).unwrap();
    let ws = ws_path.to_string_lossy().into_owned();
    let paths = temp.paths();

    let project_ch = harness.client.get_channel("project");
    let project = project_ch
        .call(
            "saveProject",
            args(vec![json!({ "roots": [ws.clone()], "name": "Deletion" })]),
        )
        .await
        .expect("saveProject");
    let project_id = str_field(&to_json(&project), "id").to_owned();

    insert_task(
        &host.shared_db,
        &TestTask::new(&ws, "t-arch", "Archived to delete")
            .archived(true)
            .project(&project_id)
            .updated_at(200),
    );
    insert_task(
        &host.shared_db,
        &TestTask::new(&ws, "t-active", "Active keep")
            .project(&project_id)
            .updated_at(300),
    );
    insert_task(
        &host.shared_db,
        &TestTask::new(&ws, "t-foreign", "Foreign runtime")
            .archived(true)
            .updated_at(150),
    );
    insert_task(
        &host.shared_db,
        &TestTask::new(&ws, "t-no-session", "Archived no session")
            .archived(true)
            .updated_at(120),
    );

    // Create and migrate the CLI session database, then seed sessions.
    if let Some(parent) = paths.cli_db_file().parent() {
        fs::create_dir_all(parent).unwrap();
    }
    {
        let opened = SessionDatabase::open(&paths.cli_db_file(), &SessionDatabaseOptions::new())
            .expect("open session db");
        let conn = opened.database.connection();
        insert_session_row(conn, "t-arch", &ws, "Archived session");
        insert_session_row(conn, "t-active", &ws, "Active session");
        insert_session_row(conn, "t-foreign", &ws, "Foreign session");
        conn.execute(
            "INSERT INTO session_runtime_presence(session_id,owner_id,process_id) VALUES('t-foreign','other-owner',1234)",
            [],
        )
        .expect("insert runtime presence");
        opened.database.close().expect("close session db");
    }

    // Session data files under the managed CLI storage root.
    let cli_root = paths.cli_storage_root();
    let artifact_file = cli_root.join("artifacts").join("t-arch").join("report.txt");
    fs::create_dir_all(artifact_file.parent().unwrap()).unwrap();
    fs::write(&artifact_file, b"0123456789").unwrap();
    let session_file = cli_root.join("sessions").join("t-arch").join("log.txt");
    fs::create_dir_all(session_file.parent().unwrap()).unwrap();
    fs::write(&session_file, b"12345").unwrap();
    let debug_file = cli_root.join("debug").join("model-io-t-arch.jsonl");
    fs::create_dir_all(debug_file.parent().unwrap()).unwrap();
    fs::write(&debug_file, b"1234567").unwrap();
    let keep_file = cli_root.join("artifacts").join("t-active").join("keep.txt");
    fs::create_dir_all(keep_file.parent().unwrap()).unwrap();
    fs::write(&keep_file, b"keep").unwrap();

    // Preview archived task.
    let preview = call_ok(
        &harness,
        "previewArchivedTaskDeletion",
        vec![json!({ "address": addr(&ws, "t-arch") })],
    )
    .await;
    assert_eq!(str_field(&preview, "sessionId"), "t-arch");
    let revision = str_field(&preview, "revision").to_owned();
    assert!(!revision.is_empty());
    assert_eq!(preview.get("sessionIds"), Some(&json!(["t-arch"])));
    assert_eq!(preview.get("forks"), Some(&json!([])));
    assert_eq!(preview.get("retainedArtifacts"), Some(&json!([])));
    assert_eq!(preview.get("deletedFiles"), Some(&json!(3)));
    assert!(preview.get("blockedReason").is_none());
    assert_eq!(preview.get("incomplete"), Some(&json!(false)));
    assert_eq!(preview.get("completed"), Some(&json!(false)));

    // Preview active (non-archived) task is blocked with not-archived.
    let active_preview = call_ok(
        &harness,
        "previewArchivedTaskDeletion",
        vec![json!({ "address": addr(&ws, "t-active") })],
    )
    .await;
    assert_eq!(str_field(&active_preview, "blockedReason"), "not-archived");
    assert_eq!(active_preview.get("sessionIds"), Some(&json!(["t-active"])));

    // Archived task without a session row reports not-found.
    let no_session_preview = call_ok(
        &harness,
        "previewArchivedTaskDeletion",
        vec![json!({ "address": addr(&ws, "t-no-session") })],
    )
    .await;
    assert_eq!(no_session_preview.get("sessionIds"), Some(&json!([])));
    assert_eq!(str_field(&no_session_preview, "blockedReason"), "not-found");

    // Foreign runtime presence blocks with in-use.
    let foreign_preview = call_ok(
        &harness,
        "previewArchivedTaskDeletion",
        vec![json!({ "address": addr(&ws, "t-foreign") })],
    )
    .await;
    assert_eq!(str_field(&foreign_preview, "blockedReason"), "in-use");
    assert_eq!(
        foreign_preview.get("sessionIds"),
        Some(&json!(["t-foreign"]))
    );

    // Remote-ish address is rejected with identity-mismatch.
    let remote_error = call_err(
        &harness,
        "previewArchivedTaskDeletion",
        vec![json!({ "address": {
            "workspacePath": ws,
            "workspaceIdentity": "remote:server-a",
            "remoteSessionId": "r-1",
            "taskId": "t-arch"
        } })],
    )
    .await;
    assert_eq!(remote_error, "session-data.identity-mismatch");

    // Batch preview wraps previews and errors per address.
    let batch_preview = call_ok(
        &harness,
        "previewArchivedTaskDeletions",
        vec![json!({ "addresses": [
            addr(&ws, "t-arch"),
            addr(&ws, "t-active"),
            { "workspacePath": ws, "workspaceIdentity": "remote:server-a", "remoteSessionId": "r-1", "taskId": "t-arch" }
        ] })],
    )
    .await;
    let results = arr_field(&batch_preview, "results");
    assert_eq!(results.len(), 3);
    assert_eq!(
        str_field(results[0].get("preview").unwrap(), "revision"),
        revision
    );
    assert_eq!(
        str_field(results[1].get("preview").unwrap(), "blockedReason"),
        "not-archived"
    );
    assert_eq!(
        str_field(&results[2]["error"], "code"),
        "session-data.identity-mismatch"
    );

    // Permanent delete with stale revision is blocked and releases the pending receipt.
    let wrong_revision = call_ok(
        &harness,
        "permanentlyDeleteArchivedTask",
        vec![json!({
            "address": addr(&ws, "t-arch"),
            "revision": "stale-revision",
            "operationId": "op-stale"
        })],
    )
    .await;
    assert_eq!(str_field(&wrong_revision, "status"), "blocked");
    assert_eq!(str_field(&wrong_revision, "reason"), "changed");
    assert_eq!(wrong_revision.get("retainedArtifacts"), Some(&json!(0)));
    let pending_count: i64 = host
        .shared_db
        .with(|conn| {
            conn.query_row(
                "SELECT count(*) FROM task_purge WHERE workspace_key=? AND task_id='t-arch'",
                params![ws],
                |row| row.get(0),
            )
            .map_err(|error| witcode_project::plain(error.to_string()))
        })
        .unwrap();
    assert_eq!(pending_count, 0);
    assert!(artifact_file.exists());

    // Non-archived task cannot be permanently deleted.
    let non_archived = call_ok(
        &harness,
        "permanentlyDeleteArchivedTask",
        vec![json!({
            "address": addr(&ws, "t-active"),
            "revision": "whatever",
            "operationId": "op-active"
        })],
    )
    .await;
    assert_eq!(str_field(&non_archived, "status"), "blocked");
    assert_eq!(str_field(&non_archived, "reason"), "not-archived");
    let active_receipts: i64 = host
        .shared_db
        .with(|conn| {
            conn.query_row(
                "SELECT count(*) FROM task_purge WHERE workspace_key=? AND task_id='t-active'",
                params![ws],
                |row| row.get(0),
            )
            .map_err(|error| witcode_project::plain(error.to_string()))
        })
        .unwrap();
    assert_eq!(active_receipts, 0);

    // Foreign runtime blocks permanentlyDeleteArchivedTask with in-use.
    let foreign_revision = str_field(&foreign_preview, "revision");
    let foreign_delete = call_ok(
        &harness,
        "permanentlyDeleteArchivedTask",
        vec![json!({
            "address": addr(&ws, "t-foreign"),
            "revision": foreign_revision,
            "operationId": "op-foreign"
        })],
    )
    .await;
    assert_eq!(str_field(&foreign_delete, "status"), "blocked");
    assert_eq!(str_field(&foreign_delete, "reason"), "in-use");
    let foreign_pending: i64 = host
        .shared_db
        .with(|conn| {
            conn.query_row(
                "SELECT count(*) FROM task_purge WHERE workspace_key=? AND task_id='t-foreign'",
                params![ws],
                |row| row.get(0),
            )
            .map_err(|error| witcode_project::plain(error.to_string()))
        })
        .unwrap();
    assert_eq!(foreign_pending, 0);

    // Listen for removed signals before the real deletion.
    let controller_ch = harness.client.get_channel("window-controller");
    let mut removed_sub = controller_ch
        .listen("onDynamicTasksRemovedSignal", args(vec![]))
        .await
        .expect("listen removed");

    // Permanent delete with the preview revision succeeds.
    let deleted = call_ok(
        &harness,
        "permanentlyDeleteArchivedTask",
        vec![json!({
            "address": addr(&ws, "t-arch"),
            "revision": revision,
            "operationId": "op-delete"
        })],
    )
    .await;
    assert_eq!(str_field(&deleted, "status"), "deleted");
    assert!(deleted.get("reason").is_none());
    assert_eq!(deleted.get("sessionIds"), Some(&json!(["t-arch"])));
    assert_eq!(deleted.get("retainedArtifacts"), Some(&json!(0)));

    // Signal emitted with permanentlyDeleted true.
    let signal = next_event(&mut removed_sub).await;
    assert_eq!(
        signal,
        json!({
            "workspacePath": ws,
            "taskIds": ["t-arch"],
            "permanentlyDeleted": true
        })
    );

    // Task row purged from tasks index, receipt stored as deleted.
    let task_rows: i64 = host
        .shared_db
        .with(|conn| {
            conn.query_row(
                "SELECT count(*) FROM tasks WHERE workspace_key=? AND task_id='t-arch'",
                params![ws],
                |row| row.get(0),
            )
            .map_err(|error| witcode_project::plain(error.to_string()))
        })
        .unwrap();
    assert_eq!(task_rows, 0);
    let purge_state: String = host
        .shared_db
        .with(|conn| {
            conn.query_row(
                "SELECT state FROM task_purge WHERE workspace_key=? AND task_id='t-arch'",
                params![ws],
                |row| row.get(0),
            )
            .map_err(|error| witcode_project::plain(error.to_string()))
        })
        .unwrap();
    assert_eq!(purge_state, "deleted");

    // CLI session row/files removed; the active task's file stays.
    let session_db = SessionDatabase::open(&paths.cli_db_file(), &SessionDatabaseOptions::new())
        .expect("reopen session db");
    let arch_sessions: i64 = session_db
        .database
        .connection()
        .query_row(
            "SELECT count(*) FROM session WHERE id='t-arch'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(arch_sessions, 0);
    let active_sessions: i64 = session_db
        .database
        .connection()
        .query_row(
            "SELECT count(*) FROM session WHERE id='t-active'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(active_sessions, 1);
    let session_purge_state: String = session_db
        .database
        .connection()
        .query_row(
            "SELECT state FROM session_purge WHERE root_id='t-arch'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(session_purge_state, "deleted");
    drop(session_db);
    assert!(!artifact_file.exists());
    assert!(!session_file.exists());
    assert!(!debug_file.exists());
    assert!(keep_file.exists());

    // getTaskMeta returns null after permanent deletion.
    let meta_after = call_ok(
        &harness,
        "getTaskMeta",
        vec![json!({ "address": addr(&ws, "t-arch") })],
    )
    .await;
    assert_eq!(meta_after, Json::Null);

    // A newly created removed-signal subscription replays the permanent receipt.
    let mut replay_sub = controller_ch
        .listen("onDynamicTasksRemovedSignal", args(vec![]))
        .await
        .expect("listen replay");
    let replay = next_event(&mut replay_sub).await;
    assert_eq!(replay, signal);

    removed_sub.dispose();
    replay_sub.dispose();
}
