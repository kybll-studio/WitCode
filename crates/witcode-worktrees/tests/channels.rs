mod common;

use std::sync::Arc;
use std::time::{Duration, Instant};

use common::*;
use serde_json::{json, Value as Json};
use witcode_rpc::{EventListener, Value};
use witcode_worktrees::wire::value_to_json;
use witcode_worktrees::{
    register_all, register_managed_worktree_inventory_channel, register_managed_worktrees_channel,
    ManagedWorktreeInventoryChannel, ManagedWorktreeInventoryService, ManagedWorktreeOptions,
    ManagedWorktreeServices, ManagedWorktreesChannel, ManagedWorktreesService,
    ScriptedWorktreeAgentPort,
};

fn wire_json(value: &Value) -> Json {
    value_to_json(value)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn channel_rpc_lifecycle_events_and_errors() {
    let temp = TempDir::new("channels");
    let paths = data_paths(temp.path());
    let repo = temp.path().join("repo");
    let head = init_repo(&repo);
    let repo_str = path_string(&repo);
    let project_id = create_project(&paths, &[&repo], "Repo");

    let agent = Arc::new(ScriptedWorktreeAgentPort::supported());
    let services = ManagedWorktreeServices::with_options(
        ManagedWorktreeOptions::new(paths.clone()).with_agent(agent.clone()),
    );
    let harness = Harness::new().await;
    register_all(&harness.server, &services);

    let wt_channel = harness.client.get_channel("managed-worktrees");
    let inv_channel = harness.client.get_channel("managed-worktree-inventory");

    // Subscription initial snapshots: creations replays listCreations; inventory sends one void notification.
    let mut creations_sub = wt_channel
        .listen("onDidChangeCreations", Value::Undefined)
        .await
        .expect("listen creations");
    let initial = tokio::time::timeout(Duration::from_secs(5), creations_sub.recv())
        .await
        .expect("initial creations snapshot")
        .expect("subscription open");
    assert_eq!(wire_json(&initial), json!([]));

    let mut settle_sub = wt_channel
        .listen("onDidSettleCreation", Value::Undefined)
        .await
        .expect("listen settle");
    assert!(
        tokio::time::timeout(Duration::from_millis(120), settle_sub.recv())
            .await
            .is_err(),
        "onDidSettleCreation must not send an initial event"
    );

    let mut inventory_sub = inv_channel
        .listen("onDidChangeWorktrees", Value::Undefined)
        .await
        .expect("listen inventory");
    let initial_inventory = tokio::time::timeout(Duration::from_secs(5), inventory_sub.recv())
        .await
        .expect("initial inventory event")
        .expect("subscription open");
    assert!(matches!(initial_inventory, Value::Undefined));

    // startNewTask through the channel.
    let start_params = json!({
        "workspacePath": repo_str,
        "projectId": project_id,
        "ref": null,
        "envelope": envelope_new_task("cmd-rpc-1", "rpc prompt")
    });
    let start_result = wt_channel
        .call("startNewTask", args(vec![start_params]))
        .await
        .expect("startNewTask call");
    let start_json = wire_json(&start_result);
    assert_eq!(start_json["ok"], true);
    let creation_id = start_json["creationId"].as_str().unwrap().to_owned();

    // Settlement event and creation snapshots.
    let settle_value = tokio::time::timeout(Duration::from_secs(30), settle_sub.recv())
        .await
        .expect("settlement event")
        .expect("settle subscription open");
    let settlement = wire_json(&settle_value);
    assert_eq!(settlement["outcome"], "session-started");
    assert_eq!(settlement["creationId"], creation_id.as_str());
    assert_eq!(settlement["workspacePath"], repo_str);
    let session_id = settlement["sessionId"].as_str().unwrap().to_owned();
    assert!(session_id.starts_with("sess_"));

    let deadline = Instant::now() + Duration::from_secs(20);
    let mut worktree_path: Option<String> = None;
    while worktree_path.is_none() {
        let remaining = deadline.saturating_duration_since(Instant::now());
        assert!(
            !remaining.is_zero(),
            "timed out waiting for creating/starting-session snapshot"
        );
        let value = tokio::time::timeout(remaining, creations_sub.recv())
            .await
            .expect("creation event")
            .expect("creations subscription open");
        let snapshot = wire_json(&value);
        if let Some(items) = snapshot.as_array() {
            for item in items {
                if item["id"] == creation_id.as_str() && item["phase"] == "starting-session" {
                    worktree_path = item["worktreePath"].as_str().map(str::to_owned);
                }
            }
        }
    }
    let worktree_path = worktree_path.unwrap();
    assert!(std::path::Path::new(&worktree_path).exists());

    // listCreations is empty after settlement.
    let creations = wt_channel
        .call("listCreations", args(Vec::new()))
        .await
        .expect("listCreations call");
    assert_eq!(wire_json(&creations), json!([]));

    // Inventory list + measure.
    let list = inv_channel
        .call("listWorktrees", args(Vec::new()))
        .await
        .expect("listWorktrees call");
    let list_json = wire_json(&list);
    let entries = list_json.as_array().expect("entries array");
    assert_eq!(entries.len(), 1);
    let entry = &entries[0];
    assert_eq!(entry["path"], worktree_path.as_str());
    assert_eq!(entry["state"], "ok");
    assert_eq!(entry["head"], head.as_str());
    assert_eq!(entry["commitSubject"], "initial commit");
    assert_eq!(entry["dirty"], false);
    assert_eq!(entry["supportsConfirmedTaskRemoval"], true);
    assert_eq!(entry["project"]["id"], project_id.as_str());
    assert_eq!(entry["tasks"][0]["taskId"], session_id.as_str());

    let measure = inv_channel
        .call(
            "measureWorktree",
            args(vec![json!({ "path": worktree_path })]),
        )
        .await
        .expect("measureWorktree call");
    let measure_json = wire_json(&measure);
    assert!(measure_json["bytes"].as_u64().unwrap() > 0);
    assert!(measure_json["lastModifiedAt"]
        .as_f64()
        .is_some_and(|value| value > 0.0));

    // Worktree service RPCs.
    let available = wt_channel
        .call(
            "isWorktreeAvailable",
            args(vec![json!({ "worktreeRoot": worktree_path })]),
        )
        .await
        .expect("isWorktreeAvailable call");
    assert!(matches!(available, Value::Bool(true)));
    let refs = wt_channel
        .call(
            "listStartRefs",
            args(vec![json!({ "projectId": project_id })]),
        )
        .await
        .expect("listStartRefs call");
    let refs_json = wire_json(&refs);
    assert_eq!(refs_json["head"]["sha"], head.as_str());
    assert_eq!(refs_json["head"]["branchName"], "main");
    assert_eq!(refs_json["localBranches"], json!(["main"]));
    let supported = wt_channel
        .call(
            "supportsWorktreeCwd",
            args(vec![json!({ "workspacePath": repo_str })]),
        )
        .await
        .expect("supportsWorktreeCwd call");
    assert!(matches!(supported, Value::Bool(true)));

    // Error wording for unknown creations, unknown methods and unknown events.
    let err = wt_channel
        .call(
            "retryCreation",
            args(vec![json!({ "creationId": "missing-creation" })]),
        )
        .await
        .unwrap_err();
    assert_eq!(rpc_error_message(&err), "worktree.creation-not-found");

    let err = wt_channel
        .call("noSuchMethod", args(Vec::new()))
        .await
        .unwrap_err();
    assert_eq!(rpc_error_message(&err), "Method not found: noSuchMethod");
    let err = inv_channel
        .call("noSuchMethod", args(Vec::new()))
        .await
        .unwrap_err();
    assert_eq!(rpc_error_message(&err), "Method not found: noSuchMethod");

    let noop: EventListener = Arc::new(|_| {});
    let wt_channel_struct = ManagedWorktreesChannel::new(Arc::clone(&services.worktrees));
    let err = wt_channel_struct
        .listen_event("noSuchEvent", Arc::clone(&noop))
        .err()
        .expect("unknown event must error");
    assert_eq!(rpc_error_message(&err), "Event not found: noSuchEvent");
    let inv_channel_struct = ManagedWorktreeInventoryChannel::new(Arc::clone(&services.inventory));
    let err = inv_channel_struct
        .listen_event("noSuchEvent", noop)
        .err()
        .expect("unknown event must error");
    assert_eq!(rpc_error_message(&err), "Event not found: noSuchEvent");

    // removeWorktree starts the background removal; pruneWorktrees returns void.
    let remove = inv_channel
        .call(
            "removeWorktree",
            args(vec![json!({ "path": worktree_path, "force": false })]),
        )
        .await
        .expect("removeWorktree call");
    assert_eq!(wire_json(&remove), json!({ "ok": true }));

    let prune = inv_channel
        .call(
            "pruneWorktrees",
            args(vec![json!({ "sourceRoot": repo_str })]),
        )
        .await
        .expect("pruneWorktrees call");
    assert!(matches!(prune, Value::Undefined));

    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let list = inv_channel
            .call("listWorktrees", args(Vec::new()))
            .await
            .expect("listWorktrees poll");
        if wire_json(&list).as_array().is_some_and(Vec::is_empty) {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for background removal"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let measure = inv_channel
        .call(
            "measureWorktree",
            args(vec![json!({ "path": worktree_path })]),
        )
        .await
        .expect("measureWorktree after removal");
    assert!(matches!(measure, Value::Null));

    // Buffered inventory change events (initial + allocation + settle + removing + removed).
    let mut inventory_event_count = 1usize;
    while let Ok(Some(value)) =
        tokio::time::timeout(Duration::from_millis(150), inventory_sub.recv()).await
    {
        assert!(matches!(value, Value::Undefined));
        inventory_event_count += 1;
    }
    assert!(
        inventory_event_count >= 3,
        "expected inventory change events, got {inventory_event_count}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn individual_registration_functions_register_channels() {
    let temp = TempDir::new("channels-register");
    let paths = data_paths(temp.path());
    let services = ManagedWorktreeServices::with_options(
        ManagedWorktreeOptions::new(paths.clone()).with_repository(Arc::new(
            witcode_worktrees::InMemoryWorktreeProjectRepository::new(),
        )),
    );
    let harness = Harness::new().await;
    // By-value service conversion for one channel and Arc for the other.
    register_managed_worktrees_channel(
        &harness.server,
        ManagedWorktreesService::new(paths.clone()),
    );
    register_managed_worktree_inventory_channel(&harness.server, Arc::clone(&services.inventory));
    let wt_channel = harness.client.get_channel("managed-worktrees");
    let inv_channel = harness.client.get_channel("managed-worktree-inventory");
    let creations = wt_channel
        .call("listCreations", args(Vec::new()))
        .await
        .unwrap();
    assert_eq!(wire_json(&creations), json!([]));
    let list = inv_channel
        .call("listWorktrees", args(Vec::new()))
        .await
        .unwrap();
    assert_eq!(wire_json(&list), json!([]));
    let _ = ManagedWorktreeInventoryService::new(paths);
}
