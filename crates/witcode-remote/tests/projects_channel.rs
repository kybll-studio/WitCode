mod common;

use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use common::*;
use serde_json::{json, Value as Json};
use witcode_remote::*;
use witcode_rpc::Value;
use witcode_storage::paths::WitcodePaths;

const CHANNEL: &str = "remote-projects";
const WINDOW_CHANNEL: &str = "window-remote-projects";
const HOST_SSH: &str = "remote:ssh:example.com:22:alice";
const HOST_WSL: &str = "remote:wsl:Ubuntu:dev";
const HOST_SERVER_OLD: &str = "remote:server:old-id";
const HOST_SERVER_NEW: &str = "remote:server:new-id";
const RESOLVED_SERVER: &str = "remote:server:11111111-1111-4111-8111-111111111111";

fn ssh_snapshot() -> Json {
    json!({
        "kind": "ssh",
        "host": "Example.COM",
        "port": 2222,
        "username": "alice",
        "sshConfigAlias": "dev-alias"
    })
}

fn server_snapshot(server_id: &str) -> Json {
    json!({
        "kind": "server",
        "url": "https://remote.example",
        "name": "Remote",
        "workspacePath": "/workspace",
        "serverId": server_id
    })
}

fn json_call_ok(result: Result<Value, witcode_rpc::Error>) -> Json {
    match result {
        Ok(value) => to_json(&value),
        Err(error) => panic!("call failed: {}", error),
    }
}

fn number_u64(value: &Json) -> u64 {
    value
        .as_u64()
        .or_else(|| value.as_i64().map(|value| value as u64))
        .or_else(|| value.as_f64().map(|value| value as u64))
        .unwrap_or_else(|| panic!("expected numeric value, got {value}"))
}

fn make_service(
    paths: &WitcodePaths,
    now: Arc<dyn Fn() -> i64 + Send + Sync>,
) -> Arc<RemoteProjectService> {
    let mut options = RemoteProjectServiceOptions::from_paths(paths);
    options.now = now;
    Arc::new(RemoteProjectService::with_options(options))
}

fn fixed_now() -> Arc<dyn Fn() -> i64 + Send + Sync> {
    Arc::new(|| 1_700_000_000_000)
}

async fn register_one(service: Arc<RemoteProjectService>) -> (Harness, witcode_rpc::Channel) {
    let harness = Harness::new().await;
    register_remote_projects_channel(&harness.server, service);
    let channel = harness.channel(CHANNEL);
    (harness, channel)
}

#[tokio::test]
async fn channel_registration_names_and_argument_validation() {
    let names = implemented_channel_names();
    assert_eq!(
        names,
        [
            "source-server-management",
            "source-server-workspace",
            "remote-projects",
            "window-remote-projects"
        ]
    );
    let tmp = TempDir::new("projects-errors");
    let paths = tmp.paths();
    let service = make_service(&paths, fixed_now());
    let (_harness, channel) = register_one(Arc::clone(&service)).await;

    let error = channel.call("nope", args(vec![])).await.unwrap_err();
    assert_eq!(rpc_error(&error).message, "Method not found: nope");

    let error = channel.call("connectHost", args(vec![])).await.unwrap_err();
    assert!(rpc_error(&error).message.contains("Missing argument: id"));
    let error = channel
        .call("connectHost", args(vec![json!(5)]))
        .await
        .unwrap_err();
    assert!(rpc_error(&error).message.contains("id must be a string"));

    let error = channel
        .call("saveHost", args(vec![json!("not-object")]))
        .await
        .unwrap_err();
    assert!(rpc_error(&error).message.contains("must be an object"));

    let error = channel
        .call(
            "saveHost",
            args(vec![
                json!({"id": HOST_SSH, "target": ssh_snapshot(), "extra": 1}),
            ]),
        )
        .await
        .unwrap_err();
    assert!(rpc_error(&error)
        .message
        .contains("unrecognized key 'extra'"));

    let error = channel
        .call("saveHost", args(vec![json!({"id": HOST_SSH})]))
        .await
        .unwrap_err();
    assert!(rpc_error(&error)
        .message
        .contains("Missing required field: saveHostInput.target"));

    let error = channel
        .call(
            "saveHost",
            args(vec![json!({"id": HOST_SSH, "target": {"kind": "bogus"}})]),
        )
        .await
        .unwrap_err();
    assert!(rpc_error(&error)
        .message
        .contains("unsupported target kind 'bogus'"));

    let error = channel
        .call(
            "bindHost",
            args(vec![json!({"id": HOST_SSH, "membershipId": "m", "resolvedId": RESOLVED_SERVER, "createDistinctHost": "yes"})]),
        )
        .await
        .unwrap_err();
    assert!(rpc_error(&error).message.contains("createDistinctHost"));

    let error = channel
        .call(
            "bindHost",
            args(vec![json!({"id": HOST_SSH, "membershipId": "m"})]),
        )
        .await
        .unwrap_err();
    assert!(rpc_error(&error)
        .message
        .contains("Missing required field: bindHostInput.resolvedId"));

    let error = channel
        .call(
            "refreshEntry",
            args(vec![
                json!({"entryId": "e", "project": project_cache_json("p", "P", "/p")}),
            ]),
        )
        .await
        .unwrap_err();
    assert!(rpc_error(&error)
        .message
        .contains("Missing required field: refreshEntryInput.expectedLastSyncedAt"));

    let error = channel
        .call(
            "refreshEntry",
            args(vec![json!({"entryId": "e", "expectedLastSyncedAt": -1, "project": project_cache_json("p", "P", "/p")})]),
        )
        .await
        .unwrap_err();
    assert!(rpc_error(&error).message.contains("non-negative integer"));

    let error = channel
        .call(
            "addEntry",
            args(vec![json!({"hostId": HOST_SSH, "project": {"projectId": "p", "name": "P", "roots": []}})]),
        )
        .await
        .unwrap_err();
    assert!(rpc_error(&error).message.contains("host-not-found"));

    let error = channel
        .call(
            "addEntry",
            args(vec![json!({"hostId": HOST_SSH, "project": {
                "projectId": "p",
                "name": "P",
                "roots": [
                    {"rootPath": "/a", "position": 0, "isPrimary": true},
                    {"rootPath": "/b", "position": 1, "isPrimary": true}
                ]
            }})]),
        )
        .await
        .unwrap_err();
    assert!(rpc_error(&error)
        .message
        .contains("remote-project.invalid-roots"));

    let error = channel
        .call("removeHost", args(vec![json!("local")]))
        .await
        .unwrap_err();
    assert_eq!(rpc_error(&error).message, "remote-project.local-host");

    let error = channel
        .call(
            "updateHost",
            args(vec![json!({"id": HOST_SSH, "force": true})]),
        )
        .await
        .unwrap_err();
    assert_eq!(
        rpc_error(&error).message,
        "remote-project.update-confirmation-required"
    );

    let error = channel
        .call("updateHost", args(vec![json!({"id": HOST_SSH})]))
        .await
        .unwrap_err();
    assert_eq!(rpc_error(&error).message, "remote-project.host-not-found");

    let wrapper = RemoteProjectsChannel::new(Arc::clone(&service));
    let error = witcode_rpc::ServerChannel::<String>::listen(
        &wrapper,
        Arc::new("ctx".to_owned()),
        "onDidAnything",
        Value::Undefined,
        Arc::new(|_| {}),
    )
    .err()
    .expect("unknown event should fail");
    assert_eq!(rpc_error(&error).message, "Event not found: onDidAnything");
}

#[tokio::test]
async fn save_host_read_directory_update_and_remove_host() {
    let tmp = TempDir::new("projects-save");
    let paths = tmp.paths();
    let changes = Arc::new(AtomicUsize::new(0));
    let changes_clone = Arc::clone(&changes);
    let options = RemoteProjectServiceOptions::from_paths(&paths)
        .with_now(|| 1_700_000_000_000)
        .with_after_change(move || {
            changes_clone.fetch_add(1, Ordering::SeqCst);
        });
    let service = Arc::new(RemoteProjectService::with_options(options));
    let (_harness, channel) = register_one(service).await;

    let empty = json_call_ok(channel.call("readDirectory", args(vec![])).await);
    assert_eq!(empty, json!({"hosts": [], "entries": []}));

    let first = json_call_ok(
        channel
            .call(
                "saveHost",
                args(vec![json!({"id": HOST_SSH, "target": ssh_snapshot()})]),
            )
            .await,
    );
    assert_eq!(first["id"], HOST_SSH);
    assert_eq!(first["kind"], "ssh");
    assert!(first["membershipId"]
        .as_str()
        .is_some_and(|id| !id.is_empty()));
    let first_membership = first["membershipId"].as_str().unwrap().to_owned();
    assert_eq!(first["position"], 1);
    assert_eq!(first["target"]["host"], "Example.COM");
    assert_eq!(first["target"]["port"], 2222);
    assert_eq!(first["target"]["sshConfigAlias"], "dev-alias");
    assert_eq!(changes.load(Ordering::SeqCst), 1);

    let second = json_call_ok(
        channel
            .call(
                "saveHost",
                args(vec![json!({"id": HOST_WSL, "target": {"kind": "wsl", "distro": "Ubuntu", "user": "dev"}})]),
            )
            .await,
    );
    assert_eq!(second["id"], HOST_WSL);
    assert_eq!(second["kind"], "wsl");
    assert_eq!(second["position"], 2);
    assert_eq!(second["target"]["distro"], "Ubuntu");
    assert_eq!(second["target"]["user"], "dev");

    // Saving the same host updates its target and preserves membership/position.
    let updated = json_call_ok(
        channel
            .call(
                "saveHost",
                args(vec![json!({"id": HOST_SSH, "target": {
                    "kind": "ssh",
                    "host": "changed.example",
                    "port": 2200,
                    "username": "bob"
                }})]),
            )
            .await,
    );
    assert_eq!(updated["id"], HOST_SSH);
    assert_eq!(updated["membershipId"], first_membership);
    assert_eq!(updated["position"], 1);
    assert_eq!(updated["target"]["host"], "changed.example");
    assert_eq!(updated["target"]["port"], 2200);
    assert_eq!(updated["target"]["username"], "bob");
    assert!(updated["target"].get("sshConfigAlias").is_none());
    assert_eq!(changes.load(Ordering::SeqCst), 3);

    let directory = json_call_ok(channel.call("readDirectory", args(vec![])).await);
    assert_eq!(directory["hosts"].as_array().unwrap().len(), 2);
    assert_eq!(directory["hosts"][0]["id"], HOST_SSH);
    assert_eq!(directory["hosts"][0]["target"]["host"], "changed.example");
    assert_eq!(directory["hosts"][1]["id"], HOST_WSL);
    assert!(directory["hosts"][0].get("connectionStatus").is_none());

    // Adding an entry and removing the host removes its entries too.
    let entry = json_call_ok(
        channel
            .call(
                "addEntry",
                args(vec![json!({
                    "hostId": HOST_SSH,
                    "project": project_cache_json("proj-1", "Project One", "/srv/one")
                })]),
            )
            .await,
    );
    let entry_id = entry["id"].as_str().unwrap().to_owned();
    assert_eq!(entry["hostId"], HOST_SSH);
    assert_eq!(entry["projectId"], "proj-1");
    assert_eq!(entry["name"], "Project One");
    assert_eq!(entry["roots"][0]["rootPath"], "/srv/one");
    assert_eq!(entry["roots"][0]["isPrimary"], true);

    let removed = channel
        .call("removeHost", args(vec![json!(HOST_SSH)]))
        .await
        .unwrap();
    assert!(matches!(removed, Value::Undefined));
    let directory = json_call_ok(channel.call("readDirectory", args(vec![])).await);
    assert_eq!(directory["hosts"].as_array().unwrap().len(), 1);
    assert_eq!(directory["hosts"][0]["id"], HOST_WSL);
    assert_eq!(directory["entries"], json!([]));
    assert!(directory["hosts"][0]["id"] != entry["hostId"]);
    let _ = entry_id;

    // Removing an unknown host is an idempotent no-op.
    let before = changes.load(Ordering::SeqCst);
    channel
        .call("removeHost", args(vec![json!("remote:ssh:missing")]))
        .await
        .unwrap();
    assert_eq!(changes.load(Ordering::SeqCst), before);

    // A host owning authoritative projects cannot be removed.
    {
        let database = witcode_storage::sqlite::tasks_index::TasksIndexDatabase::open(
            paths.tasks_index_db_path(),
            witcode_storage::sqlite::tasks_index::TasksIndexOptions::default(),
        )
        .unwrap();
        database
            .connection()
            .execute(
                "INSERT INTO projects(project_id, host_id, name, position, created_at, updated_at) \
                 VALUES('p-authoritative', ?, 'Authoritative', 0, 1, 1)",
                [HOST_WSL],
            )
            .expect("insert authoritative project");
    }
    let error = channel
        .call("removeHost", args(vec![json!(HOST_WSL)]))
        .await
        .unwrap_err();
    assert_eq!(
        rpc_error(&error).message,
        "remote-project.authoritative-host"
    );
}

#[tokio::test]
async fn add_refresh_and_remove_entries_with_cas() {
    let tmp = TempDir::new("projects-entries");
    let paths = tmp.paths();
    let service = make_service(&paths, fixed_now());
    let (_harness, channel) = register_one(service).await;

    let host = json_call_ok(
        channel
            .call(
                "saveHost",
                args(vec![json!({"id": HOST_SSH, "target": ssh_snapshot()})]),
            )
            .await,
    );
    let membership = host["membershipId"].as_str().unwrap();

    let first = json_call_ok(
        channel
            .call(
                "addEntry",
                args(vec![json!({
                    "hostId": HOST_SSH,
                    "expectedMembershipId": membership,
                    "project": project_cache_json("proj-1", "Project One", "/srv/one")
                })]),
            )
            .await,
    );
    let entry_id = first["id"].as_str().unwrap().to_owned();
    let version1 = number_u64(&first["lastSyncedAt"]);

    // Adding the same project reuses the entry ID and bumps its version.
    let second = json_call_ok(
        channel
            .call(
                "addEntry",
                args(vec![json!({
                    "hostId": HOST_SSH,
                    "expectedMembershipId": membership,
                    "project": project_cache_json("proj-1", "Project One Renamed", "/srv/one")
                })]),
            )
            .await,
    );
    assert_eq!(second["id"], entry_id);
    assert_eq!(second["name"], "Project One Renamed");
    let version2 = number_u64(&second["lastSyncedAt"]);
    assert!(version2 > version1);

    // Wrong expected membership is rejected.
    let error = channel
        .call(
            "addEntry",
            args(vec![json!({
                "hostId": HOST_SSH,
                "expectedMembershipId": "stale-membership",
                "project": project_cache_json("proj-2", "Project Two", "/srv/two")
            })]),
        )
        .await
        .unwrap_err();
    assert_eq!(rpc_error(&error).message, "remote-project.host-removed");

    // refreshEntry requires the exact previous version.
    let error_version = json_call_ok(
        channel
            .call(
                "refreshEntry",
                args(vec![json!({
                    "entryId": entry_id,
                    "expectedLastSyncedAt": version1,
                    "project": project_cache_json("proj-1", "Stale Update", "/srv/stale")
                })]),
            )
            .await,
    );
    assert_eq!(error_version, json!(false));

    let applied = json_call_ok(
        channel
            .call(
                "refreshEntry",
                args(vec![json!({
                    "entryId": entry_id,
                    "expectedLastSyncedAt": version2,
                    "project": project_cache_json("proj-1", "Synced Name", "/srv/synced")
                })]),
            )
            .await,
    );
    assert_eq!(applied, json!(true));
    let directory = json_call_ok(channel.call("readDirectory", args(vec![])).await);
    let entry = &directory["entries"][0];
    assert_eq!(entry["id"], entry_id);
    assert_eq!(entry["hostId"], HOST_SSH);
    assert_eq!(entry["name"], "Synced Name");
    assert_eq!(entry["roots"][0]["rootPath"], "/srv/synced");
    let version3 = number_u64(&entry["lastSyncedAt"]);
    assert!(version3 > version2);

    // refreshing a missing entry or with null expected version applies nothing.
    let missing = json_call_ok(
        channel
            .call(
                "refreshEntry",
                args(vec![json!({
                    "entryId": "missing-entry",
                    "expectedLastSyncedAt": null,
                    "project": project_cache_json("proj-9", "Ghost", "/srv/ghost")
                })]),
            )
            .await,
    );
    assert_eq!(missing, json!(false));
    let wrong_null = json_call_ok(
        channel
            .call(
                "refreshEntry",
                args(vec![json!({
                    "entryId": entry_id,
                    "expectedLastSyncedAt": null,
                    "project": project_cache_json("proj-1", "Null Update", "/srv/null")
                })]),
            )
            .await,
    );
    assert_eq!(wrong_null, json!(false));

    // refreshEntry with deleted=true marks cached deletion.
    let deleted_version = json_call_ok(
        channel
            .call(
                "refreshEntry",
                args(vec![json!({
                    "entryId": entry_id,
                    "expectedLastSyncedAt": version3,
                    "project": {
                        "projectId": "proj-1",
                        "name": "Synced Name",
                        "roots": [{"rootPath": "/srv/synced", "position": 0, "isPrimary": true}],
                        "deleted": true
                    }
                })]),
            )
            .await,
    );
    assert_eq!(deleted_version, json!(true));
    let directory = json_call_ok(channel.call("readDirectory", args(vec![])).await);
    assert_eq!(directory["entries"][0]["deleted"], true);

    // Removing an entry leaves the host intact; removing again is a no-op.
    let removed = channel
        .call("removeEntry", args(vec![json!(entry_id)]))
        .await
        .unwrap();
    assert!(matches!(removed, Value::Undefined));
    let directory = json_call_ok(channel.call("readDirectory", args(vec![])).await);
    assert_eq!(directory["hosts"].as_array().unwrap().len(), 1);
    assert_eq!(directory["entries"], json!([]));
    channel
        .call("removeEntry", args(vec![json!(entry_id)]))
        .await
        .unwrap();

    let error = channel
        .call("removeEntry", args(vec![json!("  ")]))
        .await
        .unwrap_err();
    assert_eq!(
        rpc_error(&error).message,
        "entry id must be a non-empty string"
    );
}

#[tokio::test]
async fn bind_host_merges_ssh_host_into_resolved_source_host() {
    let tmp = TempDir::new("projects-bind");
    let paths = tmp.paths();
    let service = make_service(&paths, fixed_now());
    let (_harness, channel) = register_one(service).await;

    let host = json_call_ok(
        channel
            .call(
                "saveHost",
                args(vec![json!({"id": HOST_SSH, "target": ssh_snapshot()})]),
            )
            .await,
    );
    let membership = host["membershipId"].as_str().unwrap().to_owned();

    // A stale membership returns null without error.
    let stale = json_call_ok(
        channel
            .call(
                "bindHost",
                args(vec![json!({
                    "id": HOST_SSH,
                    "membershipId": "stale",
                    "resolvedId": RESOLVED_SERVER
                })]),
            )
            .await,
    );
    assert_eq!(stale, Json::Null);

    let entry = json_call_ok(
        channel
            .call(
                "addEntry",
                args(vec![json!({
                    "hostId": HOST_SSH,
                    "project": project_cache_json("proj-1", "Project", "/srv/project")
                })]),
            )
            .await,
    );

    let bound = json_call_ok(
        channel
            .call(
                "bindHost",
                args(vec![json!({
                    "id": HOST_SSH,
                    "membershipId": membership,
                    "resolvedId": RESOLVED_SERVER
                })]),
            )
            .await,
    );
    assert_eq!(bound["id"], RESOLVED_SERVER);
    assert_eq!(bound["membershipId"], membership);
    assert_eq!(bound["kind"], "ssh");
    assert_eq!(bound["target"]["host"], "Example.COM");

    let directory = json_call_ok(channel.call("readDirectory", args(vec![])).await);
    assert_eq!(directory["hosts"].as_array().unwrap().len(), 1);
    assert_eq!(directory["hosts"][0]["id"], RESOLVED_SERVER);
    assert_eq!(directory["entries"].as_array().unwrap().len(), 1);
    assert_eq!(directory["entries"][0]["id"], entry["id"]);
    assert_eq!(directory["entries"][0]["hostId"], RESOLVED_SERVER);

    // Binding the same source again (now missing) returns null.
    let again = json_call_ok(
        channel
            .call(
                "bindHost",
                args(vec![json!({
                    "id": HOST_SSH,
                    "membershipId": membership,
                    "resolvedId": RESOLVED_SERVER
                })]),
            )
            .await,
    );
    assert_eq!(again, Json::Null);

    let error = channel
        .call(
            "bindHost",
            args(vec![json!({"id": "remote:bad", "membershipId": "m", "resolvedId": "remote:ssh:not-server"})]),
        )
        .await
        .unwrap_err();
    assert_eq!(rpc_error(&error).message, "remote-project.invalid-source");
}

#[tokio::test]
async fn bind_host_distinct_source_identity_requires_confirmation() {
    let tmp = TempDir::new("projects-bind-distinct");
    let paths = tmp.paths();
    let service = make_service(&paths, fixed_now());
    let (_harness, channel) = register_one(service).await;

    let host = json_call_ok(
        channel
            .call(
                "saveHost",
                args(vec![
                    json!({"id": HOST_SERVER_OLD, "target": server_snapshot("old-id")}),
                ]),
            )
            .await,
    );
    let membership = host["membershipId"].as_str().unwrap().to_owned();

    let error = channel
        .call(
            "bindHost",
            args(vec![json!({
                "id": HOST_SERVER_OLD,
                "membershipId": membership,
                "resolvedId": HOST_SERVER_NEW
            })]),
        )
        .await
        .unwrap_err();
    assert_eq!(
        rpc_error(&error).message,
        "remote-project.source-identity-changed"
    );

    let bound = json_call_ok(
        channel
            .call(
                "bindHost",
                args(vec![json!({
                    "id": HOST_SERVER_OLD,
                    "membershipId": membership,
                    "resolvedId": HOST_SERVER_NEW,
                    "createDistinctHost": true
                })]),
            )
            .await,
    );
    assert_eq!(bound["id"], HOST_SERVER_NEW);
    assert_ne!(bound["membershipId"], host["membershipId"]);
    assert_eq!(bound["kind"], "server");
    assert_eq!(bound["target"]["serverId"], "new-id");

    let directory = json_call_ok(channel.call("readDirectory", args(vec![])).await);
    assert_eq!(directory["hosts"].as_array().unwrap().len(), 2);
    let ids: Vec<&str> = directory["hosts"]
        .as_array()
        .unwrap()
        .iter()
        .map(|host| host["id"].as_str().unwrap())
        .collect();
    assert!(ids.contains(&HOST_SERVER_OLD));
    assert!(ids.contains(&HOST_SERVER_NEW));

    // A resolved identity that already exists is returned unchanged.
    let existing = json_call_ok(
        channel
            .call(
                "bindHost",
                args(vec![json!({
                    "id": HOST_SERVER_OLD,
                    "membershipId": membership,
                    "resolvedId": HOST_SERVER_NEW,
                    "createDistinctHost": true
                })]),
            )
            .await,
    );
    assert_eq!(existing["id"], HOST_SERVER_NEW);
    assert_eq!(existing["membershipId"], bound["membershipId"]);
}

#[tokio::test]
async fn connect_host_and_update_host_callback_paths() {
    let tmp = TempDir::new("projects-connect-update");
    let paths = tmp.paths();
    let service = make_service(&paths, fixed_now());
    let (_harness, channel) = register_one(Arc::clone(&service)).await;

    let host = json_call_ok(
        channel
            .call("saveHost", args(vec![json!({"id": HOST_WSL, "target": {"kind": "wsl", "distro": "Ubuntu", "user": "dev"}})]))
            .await,
    );

    // Missing connector and updater hooks fail explicitly.
    let error = channel
        .call("connectHost", args(vec![json!(HOST_WSL)]))
        .await
        .unwrap_err();
    assert_eq!(
        rpc_error(&error).message,
        "remote-project.connector-unavailable"
    );
    let error = channel
        .call("updateHost", args(vec![json!({"id": HOST_WSL})]))
        .await
        .unwrap_err();
    assert_eq!(
        rpc_error(&error).message,
        "remote-project.update-unavailable"
    );

    // Connector returning the same host resolves it.
    let connector_calls = Arc::new(Mutex::new(Vec::new()));
    let connector_calls_clone = Arc::clone(&connector_calls);
    let connector: ConnectHostFn = Arc::new(move |host| {
        connector_calls_clone.lock().unwrap().push(host.id.clone());
        let id = host.id.clone();
        Box::pin(async move { Ok(id) })
    });
    let options = RemoteProjectServiceOptions::from_paths(&paths)
        .with_now(|| 1_700_000_000_000)
        .with_connect_host(connector);
    let connected_service = Arc::new(RemoteProjectService::with_options(options));
    let harness2 = Harness::new().await;
    register_remote_projects_channel(&harness2.server, connected_service);
    let channel2 = harness2.channel(CHANNEL);
    let connected = json_call_ok(
        channel2
            .call("connectHost", args(vec![json!(HOST_WSL)]))
            .await,
    );
    assert_eq!(connected["id"], HOST_WSL);
    assert_eq!(connected["membershipId"], host["membershipId"]);
    assert_eq!(
        connector_calls.lock().unwrap().as_slice(),
        &[HOST_WSL.to_owned()]
    );

    // Connector rejecting propagates the error.
    let failing_connector: ConnectHostFn =
        Arc::new(|_host| Box::pin(async { Err(ServiceError::new("connector exploded")) }));
    let failing_service = Arc::new(RemoteProjectService::with_options(
        RemoteProjectServiceOptions::from_paths(&paths)
            .with_now(|| 1_700_000_000_000)
            .with_connect_host(failing_connector),
    ));
    let harness_fail = Harness::new().await;
    register_remote_projects_channel(&harness_fail.server, failing_service);
    let channel_fail = harness_fail.channel(CHANNEL);
    let error = channel_fail
        .call("connectHost", args(vec![json!(HOST_WSL)]))
        .await
        .unwrap_err();
    assert_eq!(rpc_error(&error).message, "connector exploded");

    // Updater: updated, running-tasks and error outcomes.
    let seen_inputs = Arc::new(Mutex::new(Vec::new()));
    let seen_inputs_clone = Arc::clone(&seen_inputs);
    let updater: UpdateHostFn = Arc::new(move |host, input| {
        seen_inputs_clone.lock().unwrap().push((
            host.id.clone(),
            input.force,
            input.expected_target.clone(),
        ));
        match (input.force, input.expected_target.is_some()) {
            (true, true) => Box::pin(async {
                Ok(RemoteProjectHostUpdateOutcome::RunningTasks {
                    expected_target: json!({
                        "kind": "wsl",
                        "distro": "Ubuntu",
                        "user": "dev"
                    }),
                    running_tasks: Some(vec![json!({
                        "sessionId": "s1",
                        "workspacePath": "/workspace/a"
                    })]),
                })
            }),
            (true, false) => Box::pin(async {
                Err(ServiceError::coded(
                    "remote-project.update-confirmation-required",
                ))
            }),
            _ => {
                let host_id = host.id.clone();
                Box::pin(async move {
                    if host_id == "remote:wsl:missing" {
                        return Err(ServiceError::coded("remote-project.update-unavailable"));
                    }
                    Ok(RemoteProjectHostUpdateOutcome::Updated { host_id })
                })
            }
        }
    });
    let options = RemoteProjectServiceOptions::from_paths(&paths)
        .with_now(|| 1_700_000_000_000)
        .with_update_host(updater);
    let update_service = Arc::new(RemoteProjectService::with_options(options));
    let harness3 = Harness::new().await;
    register_remote_projects_channel(&harness3.server, update_service);
    let channel3 = harness3.channel(CHANNEL);

    let updated = json_call_ok(
        channel3
            .call("updateHost", args(vec![json!({"id": HOST_WSL})]))
            .await,
    );
    assert_eq!(updated["status"], "updated");
    assert_eq!(updated["host"]["id"], HOST_WSL);
    assert_eq!(updated["host"]["membershipId"], host["membershipId"]);
    assert_eq!(seen_inputs.lock().unwrap()[0].0, HOST_WSL);
    assert!(!seen_inputs.lock().unwrap()[0].1);
    assert!(seen_inputs.lock().unwrap()[0].2.is_none());

    let expected_target = json!({
        "kind": "wsl",
        "distro": "Ubuntu",
        "user": "dev"
    });
    let running = json_call_ok(
        channel3
            .call(
                "updateHost",
                args(vec![json!({
                    "id": HOST_WSL,
                    "force": true,
                    "expectedTarget": expected_target
                })]),
            )
            .await,
    );
    assert_eq!(running["status"], "running-tasks");
    assert_eq!(running["expectedTarget"], expected_target);
    assert_eq!(running["runningTasks"][0]["sessionId"], "s1");
    {
        let inputs = seen_inputs.lock().unwrap();
        assert_eq!(inputs.len(), 2);
        assert!(inputs[1].1);
        assert_eq!(
            inputs[1].2,
            Some(SourceServerUpdateTarget::Wsl {
                distro: "Ubuntu".to_owned(),
                user: "dev".to_owned(),
            })
        );
    }

    let error = channel3
        .call(
            "updateHost",
            args(vec![json!({"id": HOST_WSL, "force": true})]),
        )
        .await
        .unwrap_err();
    assert_eq!(
        rpc_error(&error).code.as_ref().map(to_json),
        Some(json!("remote-project.update-confirmation-required"))
    );

    // A host that disappears during the update surfaces host-removed.
    let error = channel3
        .call(
            "updateHost",
            args(vec![json!({"id": "remote:wsl:missing"})]),
        )
        .await
        .unwrap_err();
    assert_eq!(rpc_error(&error).message, "remote-project.host-not-found");
}

#[tokio::test]
async fn update_host_host_removed_during_update_and_expected_target_parse() {
    let tmp = TempDir::new("projects-update-removed");
    let paths = tmp.paths();
    let updater: UpdateHostFn = Arc::new(|_host, _input| {
        Box::pin(async {
            Ok(RemoteProjectHostUpdateOutcome::Updated {
                host_id: "remote:ssh:somewhere-else".to_owned(),
            })
        })
    });
    let options = RemoteProjectServiceOptions::from_paths(&paths)
        .with_now(|| 1_700_000_000_000)
        .with_update_host(updater);
    let service = Arc::new(RemoteProjectService::with_options(options));
    let (_harness, channel) = register_one(service).await;
    json_call_ok(
        channel
            .call(
                "saveHost",
                args(vec![json!({"id": HOST_SSH, "target": ssh_snapshot()})]),
            )
            .await,
    );
    let error = channel
        .call(
            "updateHost",
            args(vec![json!({
                "id": HOST_SSH,
                "expectedTarget": {
                    "kind": "ssh",
                    "host": "example.com",
                    "port": 2222,
                    "username": "alice"
                }
            })]),
        )
        .await
        .unwrap_err();
    assert_eq!(rpc_error(&error).message, "remote-project.host-removed");

    let error = channel
        .call(
            "updateHost",
            args(vec![
                json!({"id": HOST_SSH, "expectedTarget": {"kind": "ssh"}}),
            ]),
        )
        .await
        .unwrap_err();
    assert!(rpc_error(&error).message.contains("expectedTarget.host"));
}

#[tokio::test]
async fn window_remote_projects_channel_and_controller_gate() {
    let tmp = TempDir::new("projects-window");
    let paths = tmp.paths();
    let controller = make_service(&paths, fixed_now());
    let non_controller = Arc::new(RemoteProjectService::with_options(
        RemoteProjectServiceOptions::from_paths(&paths).with_controller(false),
    ));
    let harness = Harness::new().await;
    register_remote_projects_channel(&harness.server, controller);
    register_window_remote_projects_channel(&harness.server, Arc::clone(&non_controller));
    let remote = harness.channel(CHANNEL);
    let window = harness.channel(WINDOW_CHANNEL);

    json_call_ok(
        remote
            .call(
                "saveHost",
                args(vec![json!({"id": HOST_SSH, "target": ssh_snapshot()})]),
            )
            .await,
    );
    // Non-controller window channel returns an empty directory without touching
    // the database.
    let window_directory = json_call_ok(window.call("readDirectory", args(vec![])).await);
    assert_eq!(window_directory, json!({"hosts": [], "entries": []}));
    let error = window
        .call("saveHost", args(vec![json!({"id": HOST_WSL, "target": {"kind": "wsl", "distro": "Ubuntu", "user": "dev"}})]))
        .await
        .unwrap_err();
    assert_eq!(rpc_error(&error).message, "remote-project.controller-only");
    let error = window
        .call("connectHost", args(vec![json!(HOST_SSH)]))
        .await
        .unwrap_err();
    assert_eq!(rpc_error(&error).message, "remote-project.controller-only");
    let error = window
        .call("removeEntry", args(vec![json!("any")]))
        .await
        .unwrap_err();
    assert_eq!(rpc_error(&error).message, "remote-project.controller-only");

    // The controller channel still sees the saved host.
    let remote_directory = json_call_ok(remote.call("readDirectory", args(vec![])).await);
    assert_eq!(remote_directory["hosts"].as_array().unwrap().len(), 1);
    assert_eq!(remote_directory["hosts"][0]["id"], HOST_SSH);

    // A controller-enabled service can also be registered on the window channel.
    let controller2 = make_service(&paths, fixed_now());
    let harness2 = Harness::new().await;
    register_window_remote_projects_channel(&harness2.server, controller2);
    let window2 = harness2.channel(WINDOW_CHANNEL);
    let directory = json_call_ok(window2.call("readDirectory", args(vec![])).await);
    assert_eq!(directory["hosts"][0]["id"], HOST_SSH);
    let entry = json_call_ok(
        window2
            .call(
                "addEntry",
                args(vec![json!({
                    "hostId": HOST_SSH,
                    "project": project_cache_json("proj-window", "Window Project", "/srv/window")
                })]),
            )
            .await,
    );
    assert_eq!(entry["projectId"], "proj-window");

    // register_all wires all four channels.
    let harness3 = Harness::new().await;
    let management_transport = Arc::new(MemorySourceServerTransport::new());
    let management_service = Arc::new(SourceServerManagementService::new(
        paths.clone(),
        management_transport,
    ));
    let workspace_service = Arc::new(SourceServerWorkspaceService::new(paths.clone()));
    let projects_service = make_service(&paths, fixed_now());
    let window_service = make_service(&paths, fixed_now());
    register_all(
        &harness3.server,
        management_service,
        workspace_service,
        projects_service,
        window_service,
    );
    let management = harness3.channel("source-server-management");
    let workspace = harness3.channel("source-server-workspace");
    let remote_projects = harness3.channel("remote-projects");
    let window_projects = harness3.channel("window-remote-projects");
    let snapshot = json_call_ok(management.call("getSnapshot", args(vec![])).await);
    assert!(snapshot["profiles"].is_array());
    let reports = json_call_ok(workspace.call("listMigrationReports", args(vec![])).await);
    assert!(reports["rows"].is_array());
    let remote_dir = json_call_ok(remote_projects.call("readDirectory", args(vec![])).await);
    assert_eq!(remote_dir["hosts"][0]["id"], HOST_SSH);
    let window_dir = json_call_ok(window_projects.call("readDirectory", args(vec![])).await);
    assert_eq!(window_dir["hosts"][0]["id"], HOST_SSH);
}

#[tokio::test]
async fn read_directory_overlays_connection_state_projection() {
    let tmp = TempDir::new("projects-states");
    let paths = tmp.paths();
    let base = make_service(&paths, fixed_now());
    let (_harness, channel) = register_one(base).await;
    json_call_ok(
        channel
            .call(
                "saveHost",
                args(vec![json!({"id": HOST_SSH, "target": ssh_snapshot()})]),
            )
            .await,
    );

    let states: Arc<Mutex<HashMap<String, ConnectionStateProjection>>> =
        Arc::new(Mutex::new(HashMap::new()));
    let states_clone = Arc::clone(&states);
    let hook: ReadConnectionStatesFn = Arc::new(move || {
        let snapshot = states_clone.lock().unwrap().clone();
        Box::pin(async move { Ok(snapshot) })
    });
    let service = Arc::new(RemoteProjectService::with_options(
        RemoteProjectServiceOptions::from_paths(&paths)
            .with_now(|| 1_700_000_000_000)
            .with_read_connection_states(hook),
    ));
    let harness2 = Harness::new().await;
    register_remote_projects_channel(&harness2.server, service);
    let channel2 = harness2.channel(CHANNEL);

    // No projection entry => offline defaults.
    let directory = json_call_ok(channel2.call("readDirectory", args(vec![])).await);
    let host = &directory["hosts"][0];
    assert_eq!(host["connectionStatus"], "offline");
    assert!(host.get("lastConnectionError").is_none());
    assert!(host.get("lastConnectionStatus").is_none());
    assert!(host.get("upgradeTarget").is_none());
    assert!(host.get("errorCode").is_none());
    assert!(host.get("canUpdateServer").is_none());

    // Projection values are copied onto the host.
    states.lock().unwrap().insert(
        HOST_SSH.to_owned(),
        ConnectionStateProjection {
            connection_status: Some("needs-upgrade".to_owned()),
            last_connection_error: Some("update required".to_owned()),
            last_connection_status: Some("failed".to_owned()),
            upgrade_target: Some("server".to_owned()),
            error_code: Some("source-server-upgrade-required".to_owned()),
            can_update_server: Some(true),
        },
    );
    let directory = json_call_ok(channel2.call("readDirectory", args(vec![])).await);
    let host = &directory["hosts"][0];
    assert_eq!(host["connectionStatus"], "needs-upgrade");
    assert_eq!(host["lastConnectionError"], "update required");
    assert_eq!(host["lastConnectionStatus"], "failed");
    assert_eq!(host["upgradeTarget"], "server");
    assert_eq!(host["errorCode"], "source-server-upgrade-required");
    assert_eq!(host["canUpdateServer"], true);

    // Projection error propagates.
    let failing_hook: ReadConnectionStatesFn =
        Arc::new(|| Box::pin(async { Err(ServiceError::new("state reader failed")) }));
    let failing_service = Arc::new(RemoteProjectService::with_options(
        RemoteProjectServiceOptions::from_paths(&paths)
            .with_now(|| 1_700_000_000_000)
            .with_read_connection_states(failing_hook),
    ));
    let harness3 = Harness::new().await;
    register_remote_projects_channel(&harness3.server, failing_service);
    let channel3 = harness3.channel(CHANNEL);
    let error = channel3
        .call("readDirectory", args(vec![]))
        .await
        .unwrap_err();
    assert_eq!(rpc_error(&error).message, "state reader failed");
}
