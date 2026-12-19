mod support;

use serde_json::{json, Value as Json};
use support::*;
use witcode_project::project_repo::group_task_key;
use witcode_rpc::Value;

fn ref_json(ws: &str, task_id: &str) -> Json {
    json!({ "hostId": "local", "workspacePath": ws, "taskId": task_id })
}

fn task_node(ws: &str, task_id: &str) -> Json {
    json!({ "type": "task", "task": ref_json(ws, task_id) })
}

fn group_node(id: &str) -> Json {
    json!({ "type": "group", "groupId": id })
}

fn call_ok(harness: &Harness, channel: &str, method: &str, call_args: Vec<Json>) -> Json {
    let ch = harness.client.get_channel(channel.to_owned());
    let value = tokio::task::block_in_place(|| {
        tokio::runtime::Handle::current()
            .block_on(async move { ch.call(method, args(call_args)).await })
    })
    .unwrap_or_else(|error| panic!("{method} failed: {}", error.message()));
    to_json(&value)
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
async fn task_groups_read_save_ungroup_move_and_admit() {
    let (temp, host, harness) = setup("task-groups").await;
    let ws_path = temp.join("ws");
    std::fs::create_dir_all(&ws_path).unwrap();
    let ws = ws_path.to_string_lossy().into_owned();

    for (id, title, created) in [
        ("t1", "Task 1", 100_i64),
        ("t2", "Task 2", 200),
        ("t3", "Task 3", 300),
    ] {
        insert_task(
            &host.shared_db,
            &TestTask::new(&ws, id, title)
                .created_at(created)
                .updated_at(created),
        );
    }

    // Empty read.
    let empty = call_ok(&harness, "task-groups", "read", vec![]);
    assert!(arr_field(&empty, "groups").is_empty());
    assert!(arr_field(&empty, "members").is_empty());
    assert!(arr_field(&empty, "order").is_empty());

    // save create two groups; newest group is ordered first.
    let g1 = call_ok(
        &harness,
        "task-groups",
        "save",
        vec![json!({ "title": "Work", "color": "blue" })],
    );
    let g1_id = str_field(&g1, "id").to_owned();
    assert_eq!(str_field(&g1, "title"), "Work");
    assert_eq!(str_field(&g1, "color"), "blue");
    assert!(g1.get("createdAt").and_then(json_i64).unwrap() > 0);
    assert!(g1.get("updatedAt").and_then(json_i64).unwrap() > 0);
    let g2 = call_ok(
        &harness,
        "task-groups",
        "save",
        vec![json!({ "title": "Second" })],
    );
    let g2_id = str_field(&g2, "id").to_owned();
    assert_eq!(str_field(&g2, "color"), "gray");
    assert_ne!(g1_id, g2_id);

    let structure = call_ok(&harness, "task-groups", "read", vec![]);
    assert_eq!(arr_field(&structure, "groups").len(), 2);
    let order = arr_field(&structure, "order");
    assert_eq!(order.len(), 2);
    assert_eq!(order[0].get("type"), Some(&json!("group")));
    assert_eq!(str_field(&order[0], "key"), g2_id);
    assert_eq!(order[0].get("sortOrder"), Some(&json!(0)));
    assert_eq!(str_field(&order[1], "key"), g1_id);
    assert_eq!(order[1].get("sortOrder"), Some(&json!(1)));

    // save update preserves creation time/color when omitted.
    let updated = call_ok(
        &harness,
        "task-groups",
        "save",
        vec![json!({ "id": g1_id, "title": "  Renamed  " })],
    );
    assert_eq!(str_field(&updated, "id"), g1_id);
    assert_eq!(str_field(&updated, "title"), "Renamed");
    assert_eq!(str_field(&updated, "color"), "blue");
    assert_eq!(updated.get("createdAt"), g1.get("createdAt"));
    assert!(
        updated.get("updatedAt").and_then(json_i64).unwrap()
            >= g1.get("updatedAt").and_then(json_i64).unwrap()
    );

    // Validation.
    assert_eq!(
        call_result(
            &harness,
            "task-groups",
            "save",
            vec![json!({ "id": "missing-group", "title": "X" })]
        )
        .unwrap_err(),
        "task-group.not-found"
    );
    assert_eq!(
        call_result(
            &harness,
            "task-groups",
            "save",
            vec![json!({ "title": "   " })]
        )
        .unwrap_err(),
        "task-group.title-required"
    );
    assert!(call_result(
        &harness,
        "task-groups",
        "save",
        vec![json!({ "title": "Bad", "color": "magenta" })]
    )
    .is_err());
    // ungroup of unknown id is a no-op.
    call_ok(
        &harness,
        "task-groups",
        "ungroup",
        vec![json!("missing-group")],
    );

    // admit adds tasks ordered newest-on-top by creation time.
    call_ok(
        &harness,
        "task-groups",
        "admit",
        vec![json!({
            "tasks": [ref_json(&ws, "t1"), ref_json(&ws, "t2"), ref_json(&ws, "t3")]
        })],
    );
    let structure = call_ok(&harness, "task-groups", "read", vec![]);
    assert!(arr_field(&structure, "members").is_empty());
    let order = arr_field(&structure, "order");
    let order_position = |node_type: &str, key: &str| {
        order
            .iter()
            .find(|entry| str_field(entry, "type") == node_type && str_field(entry, "key") == key)
            .unwrap_or_else(|| panic!("missing order entry {node_type} {key} in {order:?}"))
            .get("sortOrder")
            .and_then(json_i64)
            .unwrap()
    };
    let key_t1 = group_task_key(&ws, "t1");
    let key_t2 = group_task_key(&ws, "t2");
    let key_t3 = group_task_key(&ws, "t3");
    assert_eq!(order_position("task", &key_t1), -1);
    assert_eq!(order_position("task", &key_t2), -2);
    assert_eq!(order_position("task", &key_t3), -3);
    // Sorted ascending means newest first.
    let task_order: Vec<&str> = order
        .iter()
        .filter(|entry| str_field(entry, "type") == "task")
        .map(|entry| str_field(entry, "key"))
        .collect();
    assert_eq!(
        task_order,
        vec![key_t3.as_str(), key_t2.as_str(), key_t1.as_str()]
    );

    // Idempotent admit does not create duplicate nodes.
    call_ok(
        &harness,
        "task-groups",
        "admit",
        vec![json!({ "tasks": [ref_json(&ws, "t1"), ref_json(&ws, "t2"), ref_json(&ws, "t3")] })],
    );
    let structure = call_ok(&harness, "task-groups", "read", vec![]);
    assert_eq!(
        arr_field(&structure, "order")
            .iter()
            .filter(|entry| str_field(entry, "type") == "task")
            .count(),
        3
    );

    // System groups: cron and off-peak.
    insert_task(
        &host.shared_db,
        &TestTask::new(&ws, "t-cron", "Cron")
            .created_at(400)
            .updated_at(400)
            .cron("auto-cron"),
    );
    insert_task(
        &host.shared_db,
        &TestTask::new(&ws, "t-off", "Off peak")
            .created_at(500)
            .updated_at(500)
            .off_peak("auto-off"),
    );
    call_ok(
        &harness,
        "task-groups",
        "admit",
        vec![json!({ "tasks": [ref_json(&ws, "t-cron"), ref_json(&ws, "t-off")] })],
    );
    let structure = call_ok(&harness, "task-groups", "read", vec![]);
    let groups = arr_field(&structure, "groups");
    let cron_group = groups
        .iter()
        .find(|group| str_field(group, "id") == "witcode-default-group-cron")
        .expect("cron group");
    assert_eq!(str_field(cron_group, "title"), "cron");
    assert_eq!(str_field(cron_group, "color"), "blue");
    let off_group = groups
        .iter()
        .find(|group| str_field(group, "id") == "witcode-default-group-off-peak")
        .expect("off-peak group");
    assert_eq!(str_field(off_group, "title"), "off-peak");
    assert_eq!(str_field(off_group, "color"), "purple");
    let members = arr_field(&structure, "members");
    let has_member = |group: &str, task: &str| {
        members.iter().any(|member| {
            str_field(member, "groupId") == group && str_field(member, "taskId") == task
        })
    };
    assert!(has_member("witcode-default-group-cron", "t-cron"));
    assert!(has_member("witcode-default-group-off-peak", "t-off"));

    // Deleted task admission writes a tombstone and no order entry.
    insert_task(
        &host.shared_db,
        &TestTask::new(&ws, "t-deleted", "Deleted")
            .created_at(600)
            .updated_at(600)
            .deleted(true),
    );
    call_ok(
        &harness,
        "task-groups",
        "admit",
        vec![json!({ "tasks": [ref_json(&ws, "t-deleted")] })],
    );
    let tombstone: Option<i64> = host
        .shared_db
        .with(|conn| {
            conn.query_row(
                "SELECT user_organized FROM task_group_admissions WHERE workspace_key=? AND task_id='t-deleted'",
                rusqlite::params![ws],
                |row| row.get(0),
            )
            .map_err(|error| witcode_project::plain(error.to_string()))
        })
        .ok();
    assert_eq!(tombstone, Some(1));
    let structure = call_ok(&harness, "task-groups", "read", vec![]);
    assert!(!arr_field(&structure, "order")
        .iter()
        .any(|entry| str_field(entry, "key") == group_task_key(&ws, "t-deleted")));

    // Move t2 and then t3 after t2 inside g1.
    call_ok(
        &harness,
        "task-groups",
        "move",
        vec![json!({
            "node": task_node(&ws, "t2"),
            "sourceGroupId": null,
            "groupId": g1_id
        })],
    );
    call_ok(
        &harness,
        "task-groups",
        "move",
        vec![json!({
            "node": task_node(&ws, "t3"),
            "sourceGroupId": null,
            "groupId": g1_id,
            "anchor": { "node": task_node(&ws, "t2"), "side": "after" }
        })],
    );
    call_ok(
        &harness,
        "task-groups",
        "move",
        vec![json!({
            "node": task_node(&ws, "t1"),
            "sourceGroupId": null,
            "groupId": g1_id,
            "anchor": { "node": task_node(&ws, "t2"), "side": "before" }
        })],
    );
    let structure = call_ok(&harness, "task-groups", "read", vec![]);
    let g1_members: Vec<(&str, i64)> = arr_field(&structure, "members")
        .iter()
        .filter(|member| str_field(member, "groupId") == g1_id)
        .map(|member| {
            (
                str_field(member, "taskId"),
                member.get("sortOrder").and_then(json_i64).unwrap(),
            )
        })
        .collect();
    assert_eq!(g1_members, vec![("t1", 0), ("t2", 1), ("t3", 2)]);

    // Stale source / stale anchor / invalid group / unavailable task errors.
    assert_eq!(
        call_result(
            &harness,
            "task-groups",
            "move",
            vec![json!({
                "node": task_node(&ws, "t2"),
                "sourceGroupId": null,
                "groupId": g1_id
            })]
        )
        .unwrap_err(),
        "task-group.stale-source"
    );
    assert_eq!(
        call_result(
            &harness,
            "task-groups",
            "move",
            vec![json!({
                "node": task_node(&ws, "t1"),
                "sourceGroupId": g1_id,
                "groupId": g1_id,
                "anchor": { "node": group_node(&g2_id), "side": "before" }
            })]
        )
        .unwrap_err(),
        "task-group.stale-anchor"
    );
    assert_eq!(
        call_result(
            &harness,
            "task-groups",
            "move",
            vec![json!({
                "node": group_node(&g2_id),
                "sourceGroupId": null,
                "groupId": g1_id
            })]
        )
        .unwrap_err(),
        "task-group.invalid-group"
    );
    assert_eq!(
        call_result(
            &harness,
            "task-groups",
            "move",
            vec![json!({
                "node": task_node(&ws, "t1"),
                "sourceGroupId": g1_id,
                "groupId": "missing-group"
            })]
        )
        .unwrap_err(),
        "task-group.not-found"
    );
    insert_task(
        &host.shared_db,
        &TestTask::new(&ws, "t-archived", "Archived").archived(true),
    );
    assert_eq!(
        call_result(
            &harness,
            "task-groups",
            "move",
            vec![json!({
                "node": task_node(&ws, "t-archived"),
                "sourceGroupId": null,
                "groupId": g1_id
            })]
        )
        .unwrap_err(),
        "task-group.task-unavailable"
    );
    assert_eq!(
        call_result(
            &harness,
            "task-groups",
            "move",
            vec![json!({
                "node": task_node(&ws, "missing-task"),
                "sourceGroupId": null,
                "groupId": g1_id
            })]
        )
        .unwrap_err(),
        "task-group.task-unavailable"
    );
    assert!(call_result(
        &harness,
        "task-groups",
        "move",
        vec![json!({
            "node": ref_json(&ws, "t1"),
            "sourceGroupId": null,
            "groupId": g1_id
        })]
    )
    .is_err());

    // Reorder groups: move g2 after g1.
    call_ok(
        &harness,
        "task-groups",
        "move",
        vec![json!({
            "node": group_node(&g2_id),
            "sourceGroupId": null,
            "groupId": null,
            "anchor": { "node": group_node(&g1_id), "side": "after" }
        })],
    );
    let structure = call_ok(&harness, "task-groups", "read", vec![]);
    let order = arr_field(&structure, "order");
    let sort_of = |key: &str| {
        order
            .iter()
            .find(|entry| str_field(entry, "type") == "group" && str_field(entry, "key") == key)
            .and_then(|entry| entry.get("sortOrder"))
            .and_then(json_i64)
            .unwrap()
    };
    assert!(sort_of(&g2_id) > sort_of(&g1_id));

    // Placement on admit moves a new task into the target group once.
    insert_task(
        &host.shared_db,
        &TestTask::new(&ws, "t-placed", "Placed")
            .created_at(700)
            .updated_at(700),
    );
    call_ok(
        &harness,
        "task-groups",
        "admit",
        vec![json!({
            "tasks": [ref_json(&ws, "t-placed")],
            "placement": {
                "task": ref_json(&ws, "t-placed"),
                "groupId": g2_id,
                "creationId": "creation-1"
            }
        })],
    );
    let structure = call_ok(&harness, "task-groups", "read", vec![]);
    assert!(arr_field(&structure, "members")
        .iter()
        .any(|member| str_field(member, "groupId") == g2_id
            && str_field(member, "taskId") == "t-placed"));
    call_ok(
        &harness,
        "task-groups",
        "admit",
        vec![json!({
            "tasks": [ref_json(&ws, "t-placed")],
            "placement": {
                "task": ref_json(&ws, "t-placed"),
                "groupId": null,
                "creationId": "creation-2"
            }
        })],
    );
    let structure = call_ok(&harness, "task-groups", "read", vec![]);
    assert!(arr_field(&structure, "members")
        .iter()
        .any(|member| str_field(member, "groupId") == g2_id
            && str_field(member, "taskId") == "t-placed"));
    assert_eq!(
        call_result(
            &harness,
            "task-groups",
            "admit",
            vec![json!({
                "tasks": [ref_json(&ws, "t-placed")],
                "placement": {
                    "task": ref_json(&ws, "not-in-tasks"),
                    "groupId": g2_id,
                    "creationId": "creation-3"
                }
            })]
        )
        .unwrap_err(),
        "task-group.created-task-unavailable"
    );

    // ungroup restores members to the root position where the group was.
    call_ok(&harness, "task-groups", "ungroup", vec![json!(g1_id)]);
    let structure = call_ok(&harness, "task-groups", "read", vec![]);
    assert!(!arr_field(&structure, "groups")
        .iter()
        .any(|group| str_field(group, "id") == g1_id));
    assert!(!arr_field(&structure, "members")
        .iter()
        .any(|member| str_field(member, "groupId") == g1_id));
    let order = arr_field(&structure, "order");
    let order_keys: Vec<&str> = order
        .iter()
        .filter(|entry| str_field(entry, "type") == "task")
        .map(|entry| str_field(entry, "key"))
        .collect();
    for task in ["t1", "t2", "t3"] {
        assert!(order_keys.contains(&group_task_key(&ws, task).as_str()));
    }

    // Unknown method/event errors.
    assert_eq!(
        call_result(&harness, "task-groups", "bogus", vec![]).unwrap_err(),
        "Method not found: bogus"
    );
    let task_groups_channel = witcode_project::TaskGroupsChannel::new(host.task_groups.clone());
    let listen_error = direct_listen(
        &task_groups_channel,
        std::sync::Arc::new("ctx".to_owned()),
        "onTaskGroupsChanged",
    )
    .err()
    .unwrap();
    assert_eq!(
        listen_error.message(),
        "Event not found: onTaskGroupsChanged"
    );
}
