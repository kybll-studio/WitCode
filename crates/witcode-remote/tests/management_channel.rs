mod common;

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use common::*;
use serde_json::{json, Value as Json};
use witcode_remote::codes::{
    REMOTE_AUTHENTICATION_FAILED, REMOTE_CONNECTION_CANCELED,
    SOURCE_SERVER_IDENTITY_CHANGE_PENDING, SOURCE_SERVER_INSTALL_REQUIRED,
    SOURCE_SERVER_REMOVE_CALLBACK_FAILED, SOURCE_SERVER_REMOVE_CALLBACK_MISSING,
    SOURCE_SERVER_UPDATE_RUNNING_TASKS, SOURCE_SERVER_UPGRADE_REQUIRED,
};
use witcode_remote::*;
use witcode_rpc::{EventSubscription, Value};
use witcode_storage::paths::WitcodePaths;

const PROFILE_ID: &str = "22222222-2222-4222-8222-222222222222";
const PROFILE_ID_2: &str = "33333333-3333-4333-8333-333333333333";
const SERVER_ID: &str = "11111111-1111-4111-8111-111111111111";
const OTHER_SERVER_ID: &str = "99999999-9999-4999-8999-999999999999";
const CHANNEL: &str = "source-server-management";

fn credentials() -> Arc<MemoryCredentialAccess> {
    Arc::new(MemoryCredentialAccess::new())
}

fn value_bool(value: &Value) -> Option<bool> {
    match value {
        Value::Bool(inner) => Some(*inner),
        _ => None,
    }
}

async fn recv_json(sub: &mut EventSubscription) -> Json {
    let value = tokio::time::timeout(Duration::from_secs(2), sub.recv())
        .await
        .expect("event should arrive")
        .expect("subscription should not close");
    to_json(&value)
}

async fn drain_json(sub: &mut EventSubscription, wait: Duration) -> Vec<Json> {
    let mut events = Vec::new();
    while let Ok(Some(value)) = tokio::time::timeout(wait, sub.recv()).await {
        events.push(to_json(&value));
    }
    events
}

fn error_message(error: &witcode_rpc::Error) -> String {
    rpc_error(error).message.clone()
}

fn seeded_paths(tmp: &TempDir, settings: Json) -> WitcodePaths {
    let paths = tmp.paths();
    write_settings_file(&paths, settings);
    paths
}

fn connect_ok_snapshot(done: Result<Value, witcode_rpc::Error>) -> Json {
    match done {
        Ok(value) => to_json(&value),
        Err(error) => panic!("call failed: {}", error),
    }
}

#[tokio::test]
async fn unknown_methods_events_and_argument_validation() {
    let tmp = TempDir::new("mgmt-errors");
    let paths = seeded_paths(&tmp, base_settings(vec![], vec![]));
    let transport = Arc::new(MemorySourceServerTransport::new());
    let service = Arc::new(SourceServerManagementService::new(paths, transport));
    let wrapper = witcode_remote::SourceServerManagementChannel::new(Arc::clone(&service));
    let harness = Harness::new().await;
    register_source_server_management_channel(&harness.server, service);
    let channel = harness.channel(CHANNEL);

    let error = channel
        .call("notARealMethod", args(vec![]))
        .await
        .unwrap_err();
    assert_eq!(error_message(&error), "Method not found: notARealMethod");

    let error = witcode_rpc::ServerChannel::<String>::listen(
        &wrapper,
        Arc::new("ctx".to_owned()),
        "onDidSomethingElse",
        Value::Undefined,
        Arc::new(|_| {}),
    )
    .err()
    .expect("unknown event should fail");
    assert_eq!(error_message(&error), "Event not found: onDidSomethingElse");

    let error = channel
        .call("renameProfile", args(vec![]))
        .await
        .unwrap_err();
    assert!(error_message(&error).contains("Missing argument: profileId"));

    let error = channel
        .call("renameProfile", args(vec![json!(123), json!("New")]))
        .await
        .unwrap_err();
    assert!(error_message(&error).contains("profileId must be a string"));

    let error = channel
        .call("getSnapshot", args(vec![json!({"unknown": true})]))
        .await
        .unwrap_err();
    assert!(error_message(&error).contains("unrecognized key 'unknown'"));

    let error = channel
        .call(
            "getSnapshot",
            args(vec![json!({"refreshMigrationCounts": "yes"})]),
        )
        .await
        .unwrap_err();
    assert!(error_message(&error).contains("refreshMigrationCounts"));

    let error = channel
        .call("updateProfile", args(vec![json!("not-object")]))
        .await
        .unwrap_err();
    assert!(error_message(&error).contains("must be an object"));

    let error = channel
        .call("updateSource", args(vec![json!({})]))
        .await
        .unwrap_err();
    assert!(error_message(&error).contains("profileId"));

    let error = channel
        .call(
            "connectProfile",
            args(vec![json!(PROFILE_ID), json!("bad-options")]),
        )
        .await
        .unwrap_err();
    assert!(error_message(&error).contains("must be an object"));
}

#[tokio::test]
async fn connect_profile_handshake_persists_directory_emits_events_and_logs() {
    let tmp = TempDir::new("mgmt-connect");
    let paths = seeded_paths(
        &tmp,
        base_settings(
            vec![profile_json(
                PROFILE_ID,
                None,
                "ssh",
                ssh_target(Some("dev-alias")),
            )],
            vec![],
        ),
    );
    let transport = MemorySourceServerTransport::new();
    let transfer = transport.clone();
    let service = Arc::new(SourceServerManagementService::new(
        paths.clone(),
        Arc::new(transport),
    ));
    let harness = Harness::new().await;
    register_source_server_management_channel(&harness.server, service);
    let channel = harness.channel(CHANNEL);

    let mut state_events = channel
        .listen("onDidChangeState", Value::Undefined)
        .await
        .unwrap();
    let mut directory_events = channel
        .listen("onDidChangeDirectory", Value::Undefined)
        .await
        .unwrap();
    let mut log_events = channel
        .listen("onDidAppendOperationLog", Value::Undefined)
        .await
        .unwrap();

    let snapshot = connect_ok_snapshot(
        channel
            .call("connectProfile", args(vec![json!(PROFILE_ID)]))
            .await,
    );
    assert_eq!(snapshot["profiles"].as_array().unwrap().len(), 1);
    let profile = &snapshot["profiles"][0];
    assert_eq!(profile["profileId"], PROFILE_ID);
    assert_eq!(profile["sourceServerId"], SERVER_ID);
    assert!(profile.get("lastConnectedAt").is_some());
    assert!(profile.get("lastConnectError").is_none());

    let servers = snapshot["servers"].as_array().unwrap();
    assert_eq!(servers.len(), 1);
    let server = &servers[0];
    assert_eq!(server["sourceServerId"], SERVER_ID);
    assert_eq!(server["displayName"], "dev-alias");
    assert_eq!(server["osUser"], "tester");
    assert_eq!(server["hostname"], "devbox");
    assert_eq!(server["installState"], "installed");
    assert_eq!(server["preferredProfileId"], PROFILE_ID);
    assert_eq!(server["lastSeenVersion"], env!("CARGO_PKG_VERSION"));
    assert_eq!(
        server["declaredWorkspaces"][0]["workspacePath"],
        "/workspace/project"
    );
    assert_eq!(
        server["declaredWorkspaces"][0]["workspaceIdentity"],
        format!("remote:server:{SERVER_ID}:/workspace/project")
    );

    let states = snapshot["states"].as_array().unwrap();
    assert_eq!(states.len(), 1);
    let state = &states[0];
    assert_eq!(state["profileId"], PROFILE_ID);
    assert_eq!(state["state"], "online");
    assert_eq!(state["updateAvailability"], "none");
    assert_eq!(state["currentVersion"], env!("CARGO_PKG_VERSION"));
    assert_eq!(state["availableVersion"], env!("CARGO_PKG_VERSION"));
    assert_eq!(state["minimumVersion"], env!("CARGO_PKG_VERSION"));
    assert!(state.get("upgradeTarget").is_none());
    assert!(state.get("updateCancelable").is_none());
    assert!(state.get("error").is_none());

    let counts = snapshot["migrationCounts"].as_array().unwrap();
    assert_eq!(counts.len(), 1);
    assert_eq!(counts[0]["status"], "available");
    assert_eq!(counts[0]["failedPathCount"], 0);
    assert_eq!(counts[0]["abandonedPathCount"], 0);

    // Persisted directory round-trips through a fresh snapshot call.
    let second = connect_ok_snapshot(channel.call("getSnapshot", args(vec![])).await);
    assert_eq!(second["servers"], snapshot["servers"]);
    assert_eq!(second["profiles"], snapshot["profiles"]);
    let persisted: Json =
        serde_json::from_str(&std::fs::read_to_string(paths.setting_file()).unwrap()).unwrap();
    assert_eq!(persisted["sourceServers"][0]["sourceServerId"], SERVER_ID);
    assert_eq!(
        persisted["connectionProfiles"][0]["sourceServerId"],
        SERVER_ID
    );

    let state_events = drain_json(&mut state_events, Duration::from_millis(100)).await;
    assert!(state_events.len() >= 2);
    for event in &state_events {
        assert!(event["generation"].as_u64().is_some());
        assert_eq!(event["state"]["profileId"], PROFILE_ID);
    }
    let state_names: Vec<&str> = state_events
        .iter()
        .map(|event| event["state"]["state"].as_str().unwrap())
        .collect();
    assert!(state_names.contains(&"bootstrapping"));
    assert_eq!(state_names.last().copied(), Some("online"));
    let generations: Vec<u64> = state_events
        .iter()
        .map(|event| event["generation"].as_u64().unwrap())
        .collect();
    assert!(generations.windows(2).all(|pair| pair[0] < pair[1]));

    let directory_events = drain_json(&mut directory_events, Duration::from_millis(100)).await;
    assert!(!directory_events.is_empty());
    assert!(directory_events
        .iter()
        .all(|event| event.as_object().unwrap().len() == 1 && event["generation"].is_u64()));

    let log_events = drain_json(&mut log_events, Duration::from_millis(100)).await;
    assert!(log_events.len() >= 2);
    let first_log = &log_events[0];
    assert_eq!(first_log["operation"], "connect");
    assert_eq!(first_log["phase"], "probe");
    assert_eq!(first_log["message"], "Checking the remote device");
    assert_eq!(first_log["profileId"], PROFILE_ID);
    let ready_log = log_events
        .iter()
        .find(|entry| entry["phase"] == "ready")
        .expect("ready log entry");
    assert_eq!(ready_log["message"], "Remote connection ready");
    assert_eq!(ready_log["progress"].as_f64(), Some(1.0));
    assert_eq!(ready_log["profileId"], PROFILE_ID);

    let logs = connect_ok_snapshot(
        channel
            .call("getRecentOperationLogs", args(vec![json!(PROFILE_ID)]))
            .await,
    );
    let logs = logs.as_array().unwrap();
    assert_eq!(logs.last().unwrap()["phase"], "ready");

    let calls = transfer.calls();
    assert!(matches!(calls[0], TransportCall::Probe { .. }));
    assert!(calls
        .iter()
        .any(|call| matches!(call, TransportCall::EnsureDaemon { .. })));
    assert!(calls
        .iter()
        .any(|call| matches!(call, TransportCall::Handshake { .. })));
}

#[tokio::test]
async fn disconnect_source_marks_profile_offline_and_emits_state_change() {
    let tmp = TempDir::new("mgmt-disconnect");
    let paths = seeded_paths(
        &tmp,
        base_settings(
            vec![profile_json(
                PROFILE_ID,
                None,
                "ssh",
                ssh_target(Some("dev-alias")),
            )],
            vec![],
        ),
    );
    let transport = Arc::new(MemorySourceServerTransport::new());
    let service = Arc::new(SourceServerManagementService::new(paths, transport));
    let harness = Harness::new().await;
    register_source_server_management_channel(&harness.server, service);
    let channel = harness.channel(CHANNEL);

    let connected = connect_ok_snapshot(
        channel
            .call("connectProfile", args(vec![json!(PROFILE_ID)]))
            .await,
    );
    assert_eq!(connected["states"][0]["state"], "online");

    let mut state_events = channel
        .listen("onDidChangeState", Value::Undefined)
        .await
        .unwrap();
    let snapshot = connect_ok_snapshot(
        channel
            .call("disconnectSource", args(vec![json!(SERVER_ID)]))
            .await,
    );
    assert_eq!(snapshot["profiles"][0]["profileId"], PROFILE_ID);
    assert_eq!(snapshot["profiles"][0]["sourceServerId"], SERVER_ID);
    assert_eq!(snapshot["states"][0]["profileId"], PROFILE_ID);
    assert_eq!(snapshot["states"][0]["state"], "offline");

    let events = drain_json(&mut state_events, Duration::from_millis(100)).await;
    let last = events.last().expect("disconnect should emit a state event");
    assert_eq!(last["state"]["profileId"], PROFILE_ID);
    assert_eq!(last["state"]["state"], "offline");

    // Disconnecting again is an idempotent no-op and stays offline.
    let again = connect_ok_snapshot(
        channel
            .call("disconnectSource", args(vec![json!(SERVER_ID)]))
            .await,
    );
    assert_eq!(again["states"][0]["state"], "offline");
}

#[tokio::test]
async fn connect_reuses_existing_online_source_for_sibling_profile() {
    let tmp = TempDir::new("mgmt-reuse");
    let source_id = SERVER_ID;
    let paths = seeded_paths(
        &tmp,
        base_settings(
            vec![
                profile_json(PROFILE_ID, Some(source_id), "ssh", ssh_target(None)),
                profile_json(
                    PROFILE_ID_2,
                    Some(source_id),
                    "wsl",
                    json!({"kind":"wsl","distro":"Ubuntu","user":"dev"}),
                ),
            ],
            vec![server_json(source_id, "Box")],
        ),
    );
    let transport = MemorySourceServerTransport::new();
    let transfer = transport.clone();
    let service = Arc::new(SourceServerManagementService::new(
        paths,
        Arc::new(transport),
    ));
    let harness = Harness::new().await;
    register_source_server_management_channel(&harness.server, service);
    let channel = harness.channel(CHANNEL);

    connect_ok_snapshot(
        channel
            .call("connectProfile", args(vec![json!(PROFILE_ID)]))
            .await,
    );
    transfer.clear_calls();
    let snapshot = connect_ok_snapshot(
        channel
            .call("connectProfile", args(vec![json!(PROFILE_ID_2)]))
            .await,
    );
    assert!(
        transfer.calls().is_empty(),
        "sibling profile must reuse existing online source"
    );
    let states = snapshot["states"].as_array().unwrap();
    let state2 = states
        .iter()
        .find(|state| state["profileId"] == PROFILE_ID_2)
        .unwrap();
    assert_eq!(state2["state"], "online");
    let state1 = states
        .iter()
        .find(|state| state["profileId"] == PROFILE_ID)
        .unwrap();
    assert_eq!(state1["state"], "online");
}

#[tokio::test]
async fn connect_needs_install_reports_preview_and_marks_source_uninstalled() {
    let tmp = TempDir::new("mgmt-needs-install");
    let paths = seeded_paths(
        &tmp,
        base_settings(
            vec![profile_json(
                PROFILE_ID,
                Some(OTHER_SERVER_ID),
                "ssh",
                ssh_target(None),
            )],
            vec![server_json(OTHER_SERVER_ID, "OldBox")],
        ),
    );
    let transport = MemorySourceServerTransport::new();
    let probe = ProbeResult {
        platform: "linux".to_owned(),
        arch: "x64".to_owned(),
        installed: false,
        install_path: Some("~/.witcode/server".to_owned()),
        installed_version: None,
        installed_archive_sha256: None,
        downgraded_from: None,
        daemon_status: None,
    };
    let transport = transport.with_probe(probe);
    let resolver_calls = Arc::new(Mutex::new(Vec::new()));
    let resolver_calls_clone = Arc::clone(&resolver_calls);
    let resolver: ReleaseResolver = Arc::new(move |_probe, _target, options| {
        resolver_calls_clone
            .lock()
            .unwrap()
            .push(options.metadata_only);
        Box::pin(async move {
            Ok(Some(ReleaseAsset {
                local_archive_path: None,
                target: "linux-x64".to_owned(),
                version: "4.2.0".to_owned(),
                sha256: "a".repeat(64),
                size_bytes: 4096,
                urls: vec!["https://example.invalid/witcode.tar.gz".to_owned()],
            }))
        })
    });
    let options = ManagementOptions::new(&paths, Arc::new(transport))
        .with_credentials(credentials())
        .with_release_resolver(resolver);
    let service = Arc::new(SourceServerManagementService::with_options(options));
    let harness = Harness::new().await;
    register_source_server_management_channel(&harness.server, service);
    let channel = harness.channel(CHANNEL);

    let error = channel
        .call("connectProfile", args(vec![json!(PROFILE_ID)]))
        .await
        .unwrap_err();
    let rpc = rpc_error(&error);
    assert_eq!(
        rpc.code.as_ref().and_then(|value| value.as_str()),
        Some(SOURCE_SERVER_INSTALL_REQUIRED)
    );
    assert_eq!(rpc.retryable.as_ref().and_then(value_bool), Some(false));
    assert!(!rpc.message.is_empty());
    assert_eq!(resolver_calls.lock().unwrap().as_slice(), &[true]);

    let snapshot = connect_ok_snapshot(channel.call("getSnapshot", args(vec![])).await);
    let state = snapshot["states"]
        .as_array()
        .unwrap()
        .iter()
        .find(|state| state["profileId"] == PROFILE_ID)
        .unwrap()
        .clone();
    assert_eq!(state["state"], "needs-install");
    assert_eq!(state["errorCode"], SOURCE_SERVER_INSTALL_REQUIRED);
    assert_eq!(state["retryable"], false);
    assert_eq!(state["installPreview"]["version"], "4.2.0");
    assert_eq!(state["installPreview"]["installPath"], "~/.witcode/server");
    assert_eq!(state["installPreview"]["sizeBytes"], 4096);
    let server = snapshot["servers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|server| server["sourceServerId"] == OTHER_SERVER_ID)
        .unwrap();
    assert_eq!(server["installState"], "uninstalled");
}

#[tokio::test]
async fn connect_needs_upgrade_for_old_probe_and_incompatible_handshake() {
    // Old probe version.
    let tmp = TempDir::new("mgmt-needs-upgrade");
    let paths = seeded_paths(
        &tmp,
        base_settings(
            vec![profile_json(
                PROFILE_ID,
                None,
                "docker",
                json!({"kind":"docker","container":"witcode-dev"}),
            )],
            vec![],
        ),
    );
    let probe = ProbeResult {
        platform: "linux".to_owned(),
        arch: "x64".to_owned(),
        installed: true,
        install_path: Some("~/.witcode/server".to_owned()),
        installed_version: Some("0.9.0".to_owned()),
        installed_archive_sha256: None,
        downgraded_from: Some("4.3.0".to_owned()),
        daemon_status: None,
    };
    let service = Arc::new(SourceServerManagementService::new(
        paths,
        Arc::new(MemorySourceServerTransport::new().with_probe(probe)),
    ));
    let harness = Harness::new().await;
    register_source_server_management_channel(&harness.server, service);
    let channel = harness.channel(CHANNEL);

    let error = channel
        .call("connectProfile", args(vec![json!(PROFILE_ID)]))
        .await
        .unwrap_err();
    let rpc = rpc_error(&error);
    assert_eq!(
        rpc.code.as_ref().and_then(|value| value.as_str()),
        Some(SOURCE_SERVER_UPGRADE_REQUIRED)
    );
    assert_eq!(rpc.retryable.as_ref().and_then(value_bool), Some(false));
    let snapshot = connect_ok_snapshot(channel.call("getSnapshot", args(vec![])).await);
    let state = snapshot["states"]
        .as_array()
        .unwrap()
        .iter()
        .find(|state| state["profileId"] == PROFILE_ID)
        .unwrap()
        .clone();
    assert_eq!(state["state"], "needs-upgrade");
    assert_eq!(state["updateAvailability"], "required");
    assert_eq!(state["currentVersion"], "0.9.0");
    assert_eq!(state["availableVersion"], env!("CARGO_PKG_VERSION"));
    assert_eq!(state["minimumVersion"], env!("CARGO_PKG_VERSION"));
    assert_eq!(state["upgradeTarget"], "server");
    assert_eq!(state["downgradedFrom"], "4.3.0");
    assert_eq!(state["errorCode"], SOURCE_SERVER_UPGRADE_REQUIRED);

    // Compatible probe but handshake advertises an incompatible newer server.
    let tmp2 = TempDir::new("mgmt-needs-upgrade-handshake");
    let paths2 = seeded_paths(
        &tmp2,
        base_settings(
            vec![profile_json(PROFILE_ID, None, "ssh", ssh_target(None))],
            vec![],
        ),
    );
    let mut info = transport_memory::default_server_info(SERVER_ID);
    info.version = "5.0.0".to_owned();
    info.compatibility = Some(CompatibilityManifest::new("5.0.0", "5.0.0"));
    let service2 = Arc::new(SourceServerManagementService::new(
        paths2,
        Arc::new(MemorySourceServerTransport::new().with_handshake(info)),
    ));
    let harness2 = Harness::new().await;
    register_source_server_management_channel(&harness2.server, service2);
    let channel2 = harness2.channel(CHANNEL);
    let error = channel2
        .call("connectProfile", args(vec![json!(PROFILE_ID)]))
        .await
        .unwrap_err();
    let rpc = rpc_error(&error);
    assert_eq!(
        rpc.code.as_ref().and_then(|value| value.as_str()),
        Some(SOURCE_SERVER_UPGRADE_REQUIRED)
    );
    let snapshot2 = connect_ok_snapshot(channel2.call("getSnapshot", args(vec![])).await);
    let state2 = snapshot2["states"]
        .as_array()
        .unwrap()
        .iter()
        .find(|state| state["profileId"] == PROFILE_ID)
        .unwrap()
        .clone();
    assert_eq!(state2["state"], "needs-upgrade");
    assert_eq!(state2["upgradeTarget"], "controller");
    assert_eq!(state2["currentVersion"], env!("CARGO_PKG_VERSION"));
    assert_eq!(state2["availableVersion"], "5.0.0");
    assert_eq!(state2["minimumVersion"], "5.0.0");
}

#[tokio::test]
async fn connect_identity_change_requires_confirmation_and_copies_credentials() {
    let tmp = TempDir::new("mgmt-identity");
    let mut old_target = ssh_target(Some("old-alias"));
    old_target["passwordCredentialKey"] = json!("connection-profile:old:password");
    old_target["privateKeyPassphraseCredentialKey"] = json!("connection-profile:old:passphrase");
    let paths = seeded_paths(
        &tmp,
        base_settings(
            vec![profile_json(PROFILE_ID, Some(SERVER_ID), "ssh", old_target)],
            vec![server_json(SERVER_ID, "Old Box")],
        ),
    );
    let creds = Arc::new(MemoryCredentialAccess::with_values([
        ("connection-profile:old:password", "old-password"),
        ("connection-profile:old:passphrase", "old-passphrase"),
    ]));
    let creds_dyn: Arc<dyn CredentialAccess> = creds.clone();
    let mut info = transport_memory::default_server_info(OTHER_SERVER_ID);
    info.identity = Some(ServerIdentity {
        os_user: "bob".to_owned(),
        hostname: "newbox".to_owned(),
    });
    let transport = MemorySourceServerTransport::new().with_handshake(info);
    let options = ManagementOptions::new(&paths, Arc::new(transport.clone()))
        .with_credentials(creds_dyn)
        .with_now(Arc::new(|| 1_700_000_000_000));
    let service = Arc::new(SourceServerManagementService::with_options(options));
    let harness = Harness::new().await;
    register_source_server_management_channel(&harness.server, service);
    let channel = harness.channel(CHANNEL);

    // First connect reports pending identity change without mutating settings.
    let snapshot = connect_ok_snapshot(
        channel
            .call("connectProfile", args(vec![json!(PROFILE_ID)]))
            .await,
    );
    let state = snapshot["states"]
        .as_array()
        .unwrap()
        .iter()
        .find(|state| state["profileId"] == PROFILE_ID)
        .unwrap()
        .clone();
    assert_eq!(state["state"], "identity-change-pending");
    assert_eq!(state["pendingSourceServerId"], OTHER_SERVER_ID);
    assert_eq!(state["errorCode"], SOURCE_SERVER_IDENTITY_CHANGE_PENDING);
    assert_eq!(state["retryable"], false);
    assert_eq!(snapshot["profiles"].as_array().unwrap().len(), 1);
    assert_eq!(snapshot["profiles"][0]["sourceServerId"], SERVER_ID);
    assert_eq!(snapshot["profiles"][0]["lifecycleState"], "active");
    assert_eq!(snapshot["servers"].as_array().unwrap().len(), 1);
    assert_eq!(
        creds.snapshot().len(),
        2,
        "pending confirmation must not copy credentials"
    );

    // Confirming retires the old profile and installs a fresh active profile.
    let snapshot = connect_ok_snapshot(
        channel
            .call("confirmIdentityChange", args(vec![json!(PROFILE_ID)]))
            .await,
    );
    let profiles = snapshot["profiles"].as_array().unwrap();
    assert_eq!(profiles.len(), 2);
    let retired = profiles
        .iter()
        .find(|profile| profile["profileId"] == PROFILE_ID)
        .unwrap();
    assert_eq!(retired["lifecycleState"], "retired");
    assert_eq!(retired["retiredReason"], "source-reinstalled");
    assert_eq!(retired["retiredAt"].as_f64(), Some(1_700_000_000_000.0));
    let active = profiles
        .iter()
        .find(|profile| profile["profileId"] != PROFILE_ID)
        .unwrap();
    let new_profile_id = active["profileId"].as_str().unwrap();
    assert_ne!(new_profile_id, PROFILE_ID);
    assert_eq!(active["sourceServerId"], OTHER_SERVER_ID);
    assert_eq!(active["lifecycleState"], "active");
    assert_eq!(
        active["displayName"],
        "Profile 22222222-2222-4222-8222-222222222222"
    );
    let new_password_key = active["target"]["passwordCredentialKey"].as_str().unwrap();
    let new_passphrase_key = active["target"]["privateKeyPassphraseCredentialKey"]
        .as_str()
        .unwrap();
    assert_eq!(
        new_password_key,
        format!("connection-profile:{new_profile_id}:password")
    );
    assert_eq!(
        new_passphrase_key,
        format!("connection-profile:{new_profile_id}:private-key-passphrase")
    );
    let stored = creds.snapshot();
    assert_eq!(
        stored.get(new_password_key).map(String::as_str),
        Some("old-password")
    );
    assert_eq!(
        stored.get(new_passphrase_key).map(String::as_str),
        Some("old-passphrase")
    );

    let servers = snapshot["servers"].as_array().unwrap();
    assert_eq!(servers.len(), 2);
    let old_server = servers
        .iter()
        .find(|server| server["sourceServerId"] == SERVER_ID)
        .unwrap();
    assert_eq!(old_server["installState"], "uninstalled");
    let new_server = servers
        .iter()
        .find(|server| server["sourceServerId"] == OTHER_SERVER_ID)
        .unwrap();
    assert_eq!(new_server["installState"], "installed");
    assert_eq!(new_server["displayName"], "Old Box");
    assert_eq!(new_server["osUser"], "bob");
    assert_eq!(new_server["hostname"], "newbox");
    assert_eq!(new_server["preferredProfileId"], new_profile_id);
    assert_eq!(new_server["lastSeenVersion"], env!("CARGO_PKG_VERSION"));

    let states = snapshot["states"].as_array().unwrap();
    let retired_state = states
        .iter()
        .find(|state| state["profileId"] == PROFILE_ID)
        .unwrap();
    assert_eq!(retired_state["state"], "offline");
    let new_state = states
        .iter()
        .find(|state| state["profileId"] == new_profile_id)
        .unwrap();
    assert_eq!(new_state["state"], "online");
}

#[tokio::test]
async fn connect_failure_is_normalized_and_operation_logs_redact_secrets() {
    let tmp = TempDir::new("mgmt-connect-fail");
    let mut target = ssh_target(None);
    target["passwordCredentialKey"] = json!("connection-profile:p:password");
    let paths = seeded_paths(
        &tmp,
        base_settings(vec![profile_json(PROFILE_ID, None, "ssh", target)], vec![]),
    );
    let creds = Arc::new(MemoryCredentialAccess::with_values([(
        "connection-profile:p:password",
        "supersecret-password",
    )]));
    let transport = MemorySourceServerTransport::new().with_probe_error(ServiceError::new(
        "authentication failed for supersecret-password at https://user:pass@example.com/x?token=abc Bearer tok123",
    ));
    let options =
        ManagementOptions::new(&paths, Arc::new(transport)).with_credentials(creds.clone());
    let service = Arc::new(SourceServerManagementService::with_options(options));
    let harness = Harness::new().await;
    register_source_server_management_channel(&harness.server, service);
    let channel = harness.channel(CHANNEL);
    let mut log_events = channel
        .listen("onDidAppendOperationLog", Value::Undefined)
        .await
        .unwrap();

    let error = channel
        .call("connectProfile", args(vec![json!(PROFILE_ID)]))
        .await
        .unwrap_err();
    let rpc = rpc_error(&error);
    assert!(rpc.message.contains("[redacted]"));
    assert!(!rpc.message.contains("supersecret-password"));
    assert!(!rpc.message.contains("tok123"));
    let code = rpc.code.as_ref().and_then(|value| value.as_str()).unwrap();
    assert_eq!(code, REMOTE_AUTHENTICATION_FAILED);

    let snapshot = connect_ok_snapshot(channel.call("getSnapshot", args(vec![])).await);
    let state = snapshot["states"]
        .as_array()
        .unwrap()
        .iter()
        .find(|state| state["profileId"] == PROFILE_ID)
        .unwrap()
        .clone();
    assert_eq!(state["state"], "failed");
    assert_eq!(state["error"].as_str(), Some(rpc.message.as_str()));
    assert!(!state["error"]
        .as_str()
        .unwrap()
        .contains("supersecret-password"));
    assert_eq!(state["errorCode"], REMOTE_AUTHENTICATION_FAILED);
    assert!(state.get("retryable").is_none_or(Json::is_boolean));

    let logs = connect_ok_snapshot(
        channel
            .call("getRecentOperationLogs", args(vec![json!(PROFILE_ID)]))
            .await,
    );
    let entries = logs.as_array().unwrap();
    assert!(entries.len() >= 2);
    let serialized = serde_json::to_string(entries).unwrap();
    assert!(!serialized.contains("supersecret-password"));
    assert!(!serialized.contains("token=abc"));
    assert!(!serialized.contains("tok123"));
    assert!(!serialized.contains("example.com"));
    let failure = entries.last().unwrap();
    assert_eq!(failure["level"], "error");
    assert_eq!(failure["message"], rpc.message.as_str());
    assert!(!failure["message"]
        .as_str()
        .unwrap()
        .contains("supersecret-password"));

    let events = drain_json(&mut log_events, Duration::from_millis(100)).await;
    let serialized_events = serde_json::to_string(&events).unwrap();
    assert!(!serialized_events.contains("supersecret-password"));
    assert!(!serialized_events.contains("tok123"));
}

#[tokio::test]
async fn snapshot_migration_counts_require_connection_and_workspace_service() {
    let tmp = TempDir::new("mgmt-counts");
    let paths = seeded_paths(
        &tmp,
        base_settings(
            vec![profile_json(
                PROFILE_ID,
                Some(SERVER_ID),
                "ssh",
                ssh_target(None),
            )],
            vec![server_json(SERVER_ID, "Box")],
        ),
    );
    let transport = Arc::new(MemorySourceServerTransport::new());
    let service = Arc::new(SourceServerManagementService::new(
        paths.clone(),
        transport.clone(),
    ));
    let harness = Harness::new().await;
    register_source_server_management_channel(&harness.server, service);
    let channel = harness.channel(CHANNEL);

    let snapshot = connect_ok_snapshot(
        channel
            .call(
                "getSnapshot",
                args(vec![json!({"refreshMigrationCounts": true})]),
            )
            .await,
    );
    assert_eq!(
        snapshot["migrationCounts"][0]["status"],
        "requires-connection"
    );
    assert_eq!(snapshot["failedPathCount"], 0);

    let connected = connect_ok_snapshot(
        channel
            .call("connectProfile", args(vec![json!(PROFILE_ID)]))
            .await,
    );
    assert_eq!(connected["migrationCounts"][0]["status"], "available");
    assert_eq!(connected["failedPathCount"], 0);
    assert_eq!(connected["abandonedPathCount"], 0);

    // Without a workspace service connected sources report unavailable.
    let tmp2 = TempDir::new("mgmt-counts-unavailable");
    let paths2 = seeded_paths(
        &tmp2,
        base_settings(
            vec![profile_json(
                PROFILE_ID,
                Some(SERVER_ID),
                "ssh",
                ssh_target(None),
            )],
            vec![server_json(SERVER_ID, "Box")],
        ),
    );
    let options = ManagementOptions::new(&paths2, Arc::new(MemorySourceServerTransport::new()))
        .without_workspace_service();
    let service2 = Arc::new(SourceServerManagementService::with_options(options));
    let harness2 = Harness::new().await;
    register_source_server_management_channel(&harness2.server, service2);
    let channel2 = harness2.channel(CHANNEL);
    connect_ok_snapshot(
        channel2
            .call("connectProfile", args(vec![json!(PROFILE_ID)]))
            .await,
    );
    let snapshot2 = connect_ok_snapshot(channel2.call("getSnapshot", args(vec![])).await);
    assert_eq!(snapshot2["migrationCounts"][0]["status"], "unavailable");
}

#[tokio::test]
async fn ensure_conversation_workspace_requires_connection_and_persists_path() {
    let tmp = TempDir::new("mgmt-conv");
    let paths = seeded_paths(
        &tmp,
        base_settings(
            vec![profile_json(
                PROFILE_ID,
                Some(SERVER_ID),
                "ssh",
                ssh_target(None),
            )],
            vec![server_json(SERVER_ID, "Box")],
        ),
    );
    let transport = MemorySourceServerTransport::new()
        .with_conversation_workspace_path("/home/tester/.witcode/workspace/default");
    let transfer = transport.clone();
    let service = Arc::new(SourceServerManagementService::new(
        paths.clone(),
        Arc::new(transport),
    ));
    let harness = Harness::new().await;
    register_source_server_management_channel(&harness.server, service);
    let channel = harness.channel(CHANNEL);

    let error = channel
        .call("ensureConversationWorkspace", args(vec![json!(SERVER_ID)]))
        .await
        .unwrap_err();
    assert_eq!(
        error_message(&error),
        format!("Source Server must be connected: {SERVER_ID}")
    );

    connect_ok_snapshot(
        channel
            .call("connectProfile", args(vec![json!(PROFILE_ID)]))
            .await,
    );
    transfer.clear_calls();
    let result = connect_ok_snapshot(
        channel
            .call("ensureConversationWorkspace", args(vec![json!(SERVER_ID)]))
            .await,
    );
    assert_eq!(result["path"], "/home/tester/.witcode/workspace/default");
    assert_eq!(result["created"], true);
    assert_eq!(result["workspacePurpose"], "conversation");
    assert!(matches!(
        transfer.calls().first(),
        Some(TransportCall::PrepareConversationWorkspace { .. })
    ));

    let settings: Json =
        serde_json::from_str(&std::fs::read_to_string(paths.setting_file()).unwrap()).unwrap();
    let entry = &settings["remoteConversationWorkspaceBySourceServerId"][SERVER_ID];
    assert_eq!(
        entry["workspacePath"],
        "/home/tester/.witcode/workspace/default"
    );
    assert!(entry["lastResolvedAt"].is_i64());
}

#[tokio::test]
async fn workspace_migration_methods_require_connected_source() {
    let tmp = TempDir::new("mgmt-migration");
    let paths = seeded_paths(
        &tmp,
        base_settings(
            vec![profile_json(
                PROFILE_ID,
                Some(SERVER_ID),
                "ssh",
                ssh_target(None),
            )],
            vec![server_json(SERVER_ID, "Box")],
        ),
    );
    let service = Arc::new(SourceServerManagementService::new(
        paths,
        Arc::new(MemorySourceServerTransport::new()),
    ));
    let harness = Harness::new().await;
    register_source_server_management_channel(&harness.server, service);
    let channel = harness.channel(CHANNEL);

    let error = channel
        .call("getMigrationReport", args(vec![json!(SERVER_ID)]))
        .await
        .unwrap_err();
    assert_eq!(
        error_message(&error),
        format!("Source Server must be connected: {SERVER_ID}")
    );
    let error = channel
        .call("exportMigrationReport", args(vec![json!(SERVER_ID)]))
        .await
        .unwrap_err();
    assert_eq!(
        error_message(&error),
        format!("Source Server must be connected: {SERVER_ID}")
    );
    let error = channel
        .call(
            "abandonWorkspaceMigration",
            args(vec![json!(SERVER_ID), json!("/w"), json!("m1")]),
        )
        .await
        .unwrap_err();
    assert_eq!(
        error_message(&error),
        format!("Source Server must be connected: {SERVER_ID}")
    );
    let error = channel
        .call(
            "retryWorkspaceMigration",
            args(vec![json!(SERVER_ID), json!(""), json!("m1")]),
        )
        .await
        .unwrap_err();
    assert!(error_message(&error).contains("workspacePath"));

    connect_ok_snapshot(
        channel
            .call("connectProfile", args(vec![json!(PROFILE_ID)]))
            .await,
    );
    let report = connect_ok_snapshot(
        channel
            .call("getMigrationReport", args(vec![json!(SERVER_ID)]))
            .await,
    );
    assert!(report["rows"].is_array());
    let exported = channel
        .call("exportMigrationReport", args(vec![json!(SERVER_ID)]))
        .await
        .unwrap();
    let Value::String(text) = exported else {
        panic!("expected exported report string, got {exported:?}");
    };
    assert!(text.ends_with('\n'));
    let parsed: Json = serde_json::from_str(&text).unwrap();
    assert!(parsed["rows"].is_array());
    let error = channel
        .call(
            "abandonWorkspaceMigration",
            args(vec![json!(SERVER_ID), json!("/w"), json!("")]),
        )
        .await
        .unwrap_err();
    assert!(error_message(&error).contains("migrationId"));
}

#[tokio::test]
async fn rename_and_preferred_profile_update_settings_and_emit_directory_delta() {
    let tmp = TempDir::new("mgmt-rename");
    let paths = seeded_paths(
        &tmp,
        base_settings(
            vec![
                profile_json(PROFILE_ID, Some(SERVER_ID), "ssh", ssh_target(None)),
                profile_json(
                    PROFILE_ID_2,
                    Some(SERVER_ID),
                    "docker",
                    json!({"kind":"docker","container":"c1"}),
                ),
            ],
            vec![server_json(SERVER_ID, "Old Box")],
        ),
    );
    let service = Arc::new(SourceServerManagementService::new(
        paths.clone(),
        Arc::new(MemorySourceServerTransport::new()),
    ));
    let harness = Harness::new().await;
    register_source_server_management_channel(&harness.server, service);
    let channel = harness.channel(CHANNEL);
    let mut directory_events = channel
        .listen("onDidChangeDirectory", Value::Undefined)
        .await
        .unwrap();

    let error = channel
        .call("renameSource", args(vec![json!(SERVER_ID), json!("   ")]))
        .await
        .unwrap_err();
    assert_eq!(
        error_message(&error),
        "Source Server display name is required"
    );
    let error = channel
        .call("renameSource", args(vec![json!("missing"), json!("Name")]))
        .await
        .unwrap_err();
    assert_eq!(error_message(&error), "Unknown Source Server: missing");

    let snapshot = connect_ok_snapshot(
        channel
            .call(
                "renameSource",
                args(vec![json!(SERVER_ID), json!("  Renamed Box  ")]),
            )
            .await,
    );
    assert_eq!(snapshot["servers"][0]["displayName"], "Renamed Box");
    let event = recv_json(&mut directory_events).await;
    assert!(event["generation"].as_u64().unwrap() >= 1);
    assert_eq!(event.as_object().unwrap().len(), 1);

    let error = channel
        .call("renameProfile", args(vec![json!(PROFILE_ID), json!("")]))
        .await
        .unwrap_err();
    assert_eq!(
        error_message(&error),
        "Connection Profile display name is required"
    );
    let error = channel
        .call("renameProfile", args(vec![json!("missing"), json!("Name")]))
        .await
        .unwrap_err();
    assert_eq!(error_message(&error), "Unknown Connection Profile: missing");
    let snapshot = connect_ok_snapshot(
        channel
            .call(
                "renameProfile",
                args(vec![json!(PROFILE_ID), json!("  Laptop  ")]),
            )
            .await,
    );
    let profile = snapshot["profiles"]
        .as_array()
        .unwrap()
        .iter()
        .find(|profile| profile["profileId"] == PROFILE_ID)
        .unwrap();
    assert_eq!(profile["displayName"], "Laptop");

    let error = channel
        .call(
            "setPreferredProfile",
            args(vec![json!("missing"), json!(PROFILE_ID)]),
        )
        .await
        .unwrap_err();
    assert_eq!(error_message(&error), "Unknown Source Server: missing");
    let error = channel
        .call(
            "setPreferredProfile",
            args(vec![json!(SERVER_ID), json!("missing")]),
        )
        .await
        .unwrap_err();
    assert_eq!(
        error_message(&error),
        format!("Connection Profile missing does not belong to {SERVER_ID}")
    );
    let snapshot = connect_ok_snapshot(
        channel
            .call(
                "setPreferredProfile",
                args(vec![json!(SERVER_ID), json!(PROFILE_ID_2)]),
            )
            .await,
    );
    assert_eq!(snapshot["servers"][0]["preferredProfileId"], PROFILE_ID_2);

    let persisted: Json =
        serde_json::from_str(&std::fs::read_to_string(paths.setting_file()).unwrap()).unwrap();
    assert_eq!(persisted["sourceServers"][0]["displayName"], "Renamed Box");
    assert_eq!(
        persisted["sourceServers"][0]["preferredProfileId"],
        PROFILE_ID_2
    );
    assert_eq!(persisted["connectionProfiles"][0]["displayName"], "Laptop");
    assert!(
        drain_json(&mut directory_events, Duration::from_millis(50))
            .await
            .len()
            >= 2
    );
}

#[tokio::test]
async fn update_profile_password_and_private_key_modes_manage_credentials() {
    let tmp = TempDir::new("mgmt-update-profile");
    let mut target = ssh_target(None);
    target["passwordCredentialKey"] = json!("old-password-key");
    target["privateKeyPassphraseCredentialKey"] = json!("old-passphrase-key");
    target["resourcePackages"] = json!({"selectedPackageIds": ["ripgrep"]});
    let paths = seeded_paths(
        &tmp,
        base_settings(
            vec![profile_json(PROFILE_ID, Some(SERVER_ID), "ssh", target)],
            vec![server_json(SERVER_ID, "Old Box")],
        ),
    );
    let creds = Arc::new(MemoryCredentialAccess::with_values([
        ("old-password-key", "old-password"),
        ("old-passphrase-key", "old-passphrase"),
    ]));
    let creds_dyn: Arc<dyn CredentialAccess> = creds.clone();
    let options = ManagementOptions::new(&paths, Arc::new(MemorySourceServerTransport::new()))
        .with_credentials(creds_dyn);
    let service = Arc::new(SourceServerManagementService::with_options(options));
    let harness = Harness::new().await;
    register_source_server_management_channel(&harness.server, service);
    let channel = harness.channel(CHANNEL);

    // Password mode: trims/normalizes target, saves new transient password under
    // the existing key, and deletes the unused passphrase credential.
    let snapshot = connect_ok_snapshot(
        channel
            .call(
                "updateProfile",
                args(vec![json!({
                    "profileId": PROFILE_ID,
                    "profileDisplayName": "  Renamed Profile  ",
                    "sourceDisplayName": "  Renamed Source  ",
                    "sshAuthMethod": "password",
                    "target": {
                        "kind": "ssh",
                        "host": " NewHost.Example ",
                        "port": 2200,
                        "username": " bob ",
                        "sshConfigAlias": "keep-alias",
                        "resourcePackages": {"selectedPackageIds": ["ripgrep"]},
                        "password": "  new-password  "
                    }
                })]),
            )
            .await,
    );
    let profile = &snapshot["profiles"][0];
    assert_eq!(profile["displayName"], "Renamed Profile");
    assert_eq!(profile["target"]["host"], "newhost.example");
    assert_eq!(profile["target"]["port"], 2200);
    assert_eq!(profile["target"]["username"], "bob");
    assert_eq!(profile["target"]["sshConfigAlias"], "keep-alias");
    assert_eq!(
        profile["target"]["passwordCredentialKey"],
        "old-password-key"
    );
    assert!(profile["target"]
        .get("privateKeyPassphraseCredentialKey")
        .is_none());
    assert!(profile["target"].get("resourcePackages").is_none());
    assert_eq!(snapshot["servers"][0]["displayName"], "Renamed Source");
    let stored = creds.snapshot();
    assert_eq!(
        stored.get("old-password-key").map(String::as_str),
        Some("new-password")
    );
    assert!(!stored.contains_key("old-passphrase-key"));

    // Password mode without a transient or saved password fails.
    let error = channel
        .call(
            "updateProfile",
            args(vec![json!({
                "profileId": PROFILE_ID,
                "profileDisplayName": "Renamed",
                "sshAuthMethod": "privateKey",
                "target": {
                    "kind": "ssh",
                    "host": "newhost.example",
                    "port": 2200,
                    "username": "bob"
                }
            })]),
        )
        .await
        .unwrap_err();
    assert_eq!(error_message(&error), "SSH private key path is required");

    // Private key mode saves passphrase under a new key and removes password.
    let snapshot = connect_ok_snapshot(
        channel
            .call(
                "updateProfile",
                args(vec![json!({
                    "profileId": PROFILE_ID,
                    "profileDisplayName": "Key Profile",
                    "sshAuthMethod": "privateKey",
                    "target": {
                        "kind": "ssh",
                        "host": "newhost.example",
                        "port": 2200,
                        "username": "bob",
                        "privateKeyPath": " /keys/id_ed25519 ",
                        "privateKeyPassphrase": " key-passphrase "
                    }
                })]),
            )
            .await,
    );
    let profile = &snapshot["profiles"][0];
    assert_eq!(profile["target"]["privateKeyPath"], "/keys/id_ed25519");
    assert!(profile["target"].get("passwordCredentialKey").is_none());
    let passphrase_key = profile["target"]["privateKeyPassphraseCredentialKey"]
        .as_str()
        .unwrap();
    assert_eq!(
        passphrase_key,
        format!("connection-profile:{PROFILE_ID}:private-key-passphrase")
    );
    let stored = creds.snapshot();
    assert!(!stored.contains_key("old-password-key"));
    assert_eq!(
        stored.get(passphrase_key).map(String::as_str),
        Some("key-passphrase")
    );

    // Re-saving the same private key without a transient passphrase keeps the key.
    let snapshot = connect_ok_snapshot(
        channel
            .call(
                "updateProfile",
                args(vec![json!({
                    "profileId": PROFILE_ID,
                    "profileDisplayName": "Key Profile 2",
                    "sshAuthMethod": "privateKey",
                    "target": {
                        "kind": "ssh",
                        "host": "newhost.example",
                        "port": 2200,
                        "username": "bob",
                        "privateKeyPath": "/keys/id_ed25519"
                    }
                })]),
            )
            .await,
    );
    assert_eq!(
        snapshot["profiles"][0]["target"]["privateKeyPassphraseCredentialKey"],
        passphrase_key
    );
    assert!(creds.snapshot().contains_key(passphrase_key));

    // Missing auth method is rejected.
    let error = channel
        .call(
            "updateProfile",
            args(vec![json!({
                "profileId": PROFILE_ID,
                "profileDisplayName": "X",
                "target": {
                    "kind": "ssh",
                    "host": "newhost.example",
                    "port": 2200,
                    "username": "bob"
                }
            })]),
        )
        .await
        .unwrap_err();
    assert_eq!(
        error_message(&error),
        "SSH authentication method is required"
    );
}

#[tokio::test]
async fn update_profile_failure_rolls_back_credentials_and_validates_names() {
    let tmp = TempDir::new("mgmt-update-profile-rollback");
    let paths = seeded_paths(
        &tmp,
        base_settings(
            vec![profile_json(PROFILE_ID, None, "ssh", ssh_target(None))],
            vec![],
        ),
    );
    let creds = credentials();
    let creds_dyn: Arc<dyn CredentialAccess> = creds.clone();
    let options = ManagementOptions::new(&paths, Arc::new(MemorySourceServerTransport::new()))
        .with_credentials(creds_dyn);
    let service = Arc::new(SourceServerManagementService::with_options(options));
    let harness = Harness::new().await;
    register_source_server_management_channel(&harness.server, service);
    let channel = harness.channel(CHANNEL);

    let error = channel
        .call(
            "updateProfile",
            args(vec![json!({
                "profileId": PROFILE_ID,
                "profileDisplayName": " ",
                "sshAuthMethod": "password",
                "target": {"kind":"ssh","host":"h","username":"u","password":"p"}
            })]),
        )
        .await
        .unwrap_err();
    assert_eq!(
        error_message(&error),
        "Connection Profile display name is required"
    );

    let error = channel
        .call(
            "updateProfile",
            args(vec![json!({
                "profileId": PROFILE_ID,
                "profileDisplayName": "Name",
                "sourceDisplayName": "  ",
                "sshAuthMethod": "password",
                "target": {"kind":"ssh","host":"h","username":"u","password":"p"}
            })]),
        )
        .await
        .unwrap_err();
    assert_eq!(
        error_message(&error),
        "Source Server display name is required"
    );

    // Saving a transient credential succeeds inside the transaction, then the
    // source rename check fails because the profile is unidentified. The
    // credential must be rolled back.
    let error = channel
        .call(
            "updateProfile",
            args(vec![json!({
                "profileId": PROFILE_ID,
                "profileDisplayName": "Name",
                "sourceDisplayName": "Source",
                "sshAuthMethod": "password",
                "target": {"kind":"ssh","host":"h","username":"u","password":"p"}
            })]),
        )
        .await
        .unwrap_err();
    assert_eq!(
        error_message(&error),
        "Unidentified Connection Profile cannot rename a Source Server"
    );
    assert!(creds.snapshot().is_empty());
    let snapshot = connect_ok_snapshot(channel.call("getSnapshot", args(vec![])).await);
    assert_eq!(
        snapshot["profiles"][0]["displayName"],
        format!("Profile {PROFILE_ID}")
    );
    assert_eq!(snapshot["profiles"][0]["target"]["host"], "example.com");

    let error = channel
        .call(
            "updateProfile",
            args(vec![json!({
                "profileId": "missing",
                "profileDisplayName": "Name",
                "sshAuthMethod": "password",
                "target": {"kind":"ssh","host":"h","username":"u","password":"p"}
            })]),
        )
        .await
        .unwrap_err();
    assert_eq!(error_message(&error), "Unknown Connection Profile: missing");

    let error = channel
        .call(
            "updateProfile",
            args(vec![json!({
                "profileId": PROFILE_ID,
                "profileDisplayName": "Name",
                "target": {"kind":"docker","container":"c1"}
            })]),
        )
        .await
        .unwrap_err();
    assert_eq!(
        error_message(&error),
        "Connection Profile transport cannot be changed"
    );
}

#[tokio::test]
async fn remove_profile_deletes_credentials_updates_preferred_and_clears_state() {
    let tmp = TempDir::new("mgmt-remove-profile");
    let mut target = ssh_target(None);
    target["passwordCredentialKey"] = json!("p-key");
    let mut settings = base_settings(
        vec![
            profile_json(PROFILE_ID, Some(SERVER_ID), "ssh", target),
            profile_json(
                PROFILE_ID_2,
                Some(SERVER_ID),
                "docker",
                json!({"kind":"docker","container":"c1"}),
            ),
        ],
        vec![server_json(SERVER_ID, "Box")],
    );
    settings["sourceServers"][0]["preferredProfileId"] = json!(PROFILE_ID);
    settings["sourceServerWorkspaceHistory"] = json!([
        {
            "workspacePath": "/workspace/a",
            "profileId": PROFILE_ID,
            "sourceServerId": SERVER_ID,
            "lastOpenedAt": 100
        },
        {
            "workspacePath": "/workspace/b",
            "profileId": PROFILE_ID_2,
            "sourceServerId": SERVER_ID,
            "lastOpenedAt": 200
        }
    ]);
    let paths = seeded_paths(&tmp, settings);
    let creds = Arc::new(MemoryCredentialAccess::with_values([("p-key", "secret")]));
    let creds_dyn: Arc<dyn CredentialAccess> = creds.clone();
    let hook_calls = Arc::new(Mutex::new(Vec::new()));
    let hook_calls_clone = Arc::clone(&hook_calls);
    let hook: ReleaseUnboundProfileHostHook = Arc::new(move |removed, remaining| {
        hook_calls_clone
            .lock()
            .unwrap()
            .push((removed.profile_id.clone(), remaining.len()));
        Box::pin(async { Ok(()) })
    });
    let options = ManagementOptions::new(&paths, Arc::new(MemorySourceServerTransport::new()))
        .with_credentials(creds_dyn)
        .with_release_unbound_profile_host(hook);
    let service = Arc::new(SourceServerManagementService::with_options(options));
    let harness = Harness::new().await;
    register_source_server_management_channel(&harness.server, service);
    let channel = harness.channel(CHANNEL);

    connect_ok_snapshot(
        channel
            .call("connectProfile", args(vec![json!(PROFILE_ID)]))
            .await,
    );
    assert_eq!(hook_calls.lock().unwrap().len(), 0);

    let snapshot = connect_ok_snapshot(
        channel
            .call("removeProfile", args(vec![json!(PROFILE_ID)]))
            .await,
    );
    assert_eq!(snapshot["profiles"].as_array().unwrap().len(), 1);
    assert_eq!(snapshot["profiles"][0]["profileId"], PROFILE_ID_2);
    assert_eq!(snapshot["servers"][0]["preferredProfileId"], PROFILE_ID_2);
    assert_eq!(snapshot["workspaceHistory"].as_array().unwrap().len(), 1);
    assert_eq!(snapshot["workspaceHistory"][0]["profileId"], PROFILE_ID_2);
    let states = snapshot["states"].as_array().unwrap();
    assert!(states.iter().all(|state| state["profileId"] != PROFILE_ID));
    assert!(
        creds.snapshot().is_empty(),
        "profile credentials must be deleted"
    );
    assert_eq!(
        hook_calls.lock().unwrap().as_slice(),
        &[(PROFILE_ID.to_owned(), 1)]
    );
    let persisted: Json =
        serde_json::from_str(&std::fs::read_to_string(paths.setting_file()).unwrap()).unwrap();
    assert_eq!(persisted["connectionProfiles"].as_array().unwrap().len(), 1);
    assert_eq!(
        persisted["sourceServers"][0]["preferredProfileId"],
        PROFILE_ID_2
    );

    // Removing a missing profile is a persisted no-op.
    let snapshot = connect_ok_snapshot(
        channel
            .call("removeProfile", args(vec![json!("missing")]))
            .await,
    );
    assert_eq!(snapshot["profiles"].as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn remove_profile_hook_failure_aborts_removal() {
    let tmp = TempDir::new("mgmt-remove-profile-hook");
    let paths = seeded_paths(
        &tmp,
        base_settings(
            vec![profile_json(
                PROFILE_ID,
                Some(SERVER_ID),
                "docker",
                json!({"kind":"docker","container":"c1"}),
            )],
            vec![server_json(SERVER_ID, "Box")],
        ),
    );
    let hook: ReleaseUnboundProfileHostHook = Arc::new(move |_removed, _remaining| {
        Box::pin(async { Err(ServiceError::new("host cleanup failed")) })
    });
    let options = ManagementOptions::new(&paths, Arc::new(MemorySourceServerTransport::new()))
        .with_credentials(credentials())
        .with_release_unbound_profile_host(hook);
    let service = Arc::new(SourceServerManagementService::with_options(options));
    let harness = Harness::new().await;
    register_source_server_management_channel(&harness.server, service);
    let channel = harness.channel(CHANNEL);

    let error = channel
        .call("removeProfile", args(vec![json!(PROFILE_ID)]))
        .await
        .unwrap_err();
    assert_eq!(error_message(&error), "host cleanup failed");
    let snapshot = connect_ok_snapshot(channel.call("getSnapshot", args(vec![])).await);
    assert_eq!(snapshot["profiles"].as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn remove_source_server_requires_callback_and_is_idempotent() {
    let tmp = TempDir::new("mgmt-remove-source");
    let mut target = ssh_target(None);
    target["passwordCredentialKey"] = json!("p-key");
    let mut settings = base_settings(
        vec![profile_json(PROFILE_ID, Some(SERVER_ID), "ssh", target)],
        vec![server_json(SERVER_ID, "Box")],
    );
    settings["sourceServerWorkspaceHistory"] = json!([{
        "workspacePath": "/workspace/a",
        "profileId": PROFILE_ID,
        "sourceServerId": SERVER_ID,
        "lastOpenedAt": 100
    }]);
    settings["remoteConversationWorkspaceBySourceServerId"][SERVER_ID] =
        json!({"workspacePath": "/home/t/.witcode/workspace/default", "lastResolvedAt": 10});
    settings["providerFamilyDomain"] = json!("keep-me");
    let paths = seeded_paths(&tmp, settings);
    let creds = Arc::new(MemoryCredentialAccess::with_values([("p-key", "secret")]));

    // Missing callback error.
    let service = Arc::new(SourceServerManagementService::with_options(
        ManagementOptions::new(&paths, Arc::new(MemorySourceServerTransport::new()))
            .with_credentials(creds.clone()),
    ));
    let harness = Harness::new().await;
    register_source_server_management_channel(&harness.server, service);
    let channel = harness.channel(CHANNEL);
    let error = channel
        .call("removeSourceServer", args(vec![json!(SERVER_ID)]))
        .await
        .unwrap_err();
    let rpc = rpc_error(&error);
    assert_eq!(rpc.name, "SourceServerRemovalError");
    assert_eq!(
        rpc.message,
        "Source Server removal requires the Host attachment cleanup callback"
    );
    assert_eq!(
        rpc.code.as_ref().and_then(|value| value.as_str()),
        Some(SOURCE_SERVER_REMOVE_CALLBACK_MISSING)
    );
    assert_eq!(rpc.retryable.as_ref().and_then(value_bool), Some(true));

    // Callback failure error.
    let failing_hook: BeforeSourceServerRemovedHook =
        Arc::new(|_id| Box::pin(async { Err(ServiceError::new("unlink failed")) }));
    let service_fail = Arc::new(SourceServerManagementService::with_options(
        ManagementOptions::new(&paths, Arc::new(MemorySourceServerTransport::new()))
            .with_credentials(creds.clone())
            .with_on_before_source_server_removed(failing_hook),
    ));
    let harness_fail = Harness::new().await;
    register_source_server_management_channel(&harness_fail.server, service_fail);
    let channel_fail = harness_fail.channel(CHANNEL);
    let error = channel_fail
        .call("removeSourceServer", args(vec![json!(SERVER_ID)]))
        .await
        .unwrap_err();
    let rpc = rpc_error(&error);
    assert_eq!(rpc.name, "SourceServerRemovalError");
    assert_eq!(rpc.message, "unlink failed");
    assert_eq!(
        rpc.code.as_ref().and_then(|value| value.as_str()),
        Some(SOURCE_SERVER_REMOVE_CALLBACK_FAILED)
    );
    let snapshot = connect_ok_snapshot(channel_fail.call("getSnapshot", args(vec![])).await);
    assert_eq!(snapshot["servers"].as_array().unwrap().len(), 1);
    assert_eq!(snapshot["profiles"].as_array().unwrap().len(), 1);

    // Successful removal cleans directory, history, conversation map and credentials.
    let called = Arc::new(AtomicUsize::new(0));
    let called_clone = Arc::clone(&called);
    let hook: BeforeSourceServerRemovedHook = Arc::new(move |id| {
        called_clone.fetch_add(1, Ordering::SeqCst);
        Box::pin(async move {
            assert_eq!(id, SERVER_ID);
            Ok(())
        })
    });
    let service_ok = Arc::new(SourceServerManagementService::with_options(
        ManagementOptions::new(&paths, Arc::new(MemorySourceServerTransport::new()))
            .with_credentials(creds.clone())
            .with_on_before_source_server_removed(hook),
    ));
    let harness_ok = Harness::new().await;
    register_source_server_management_channel(&harness_ok.server, service_ok);
    let channel_ok = harness_ok.channel(CHANNEL);
    let snapshot = connect_ok_snapshot(
        channel_ok
            .call("removeSourceServer", args(vec![json!(SERVER_ID)]))
            .await,
    );
    assert_eq!(called.load(Ordering::SeqCst), 1);
    assert!(snapshot["servers"].as_array().unwrap().is_empty());
    assert!(snapshot["profiles"].as_array().unwrap().is_empty());
    assert!(snapshot["workspaceHistory"].as_array().unwrap().is_empty());
    assert!(creds.snapshot().is_empty());

    let persisted: Json =
        serde_json::from_str(&std::fs::read_to_string(paths.setting_file()).unwrap()).unwrap();
    assert_eq!(persisted["providerFamilyDomain"], "keep-me");
    assert!(persisted["remoteConversationWorkspaceBySourceServerId"]
        .as_object()
        .unwrap()
        .get(SERVER_ID)
        .is_none());

    // Second call is a no-op and does not invoke the hook again.
    let snapshot = connect_ok_snapshot(
        channel_ok
            .call("removeSourceServer", args(vec![json!(SERVER_ID)]))
            .await,
    );
    assert_eq!(called.load(Ordering::SeqCst), 1);
    assert!(snapshot["servers"].as_array().unwrap().is_empty());
}

#[tokio::test]
async fn update_source_requires_resolver_and_cancels_in_local_stage() {
    // Missing resolver.
    let tmp = TempDir::new("mgmt-update-no-resolver");
    let mut target = ssh_target(None);
    target["passwordCredentialKey"] = json!("p-key");
    let paths = seeded_paths(
        &tmp,
        base_settings(
            vec![profile_json(PROFILE_ID, Some(SERVER_ID), "ssh", target)],
            vec![server_json(SERVER_ID, "Box")],
        ),
    );
    let creds = Arc::new(MemoryCredentialAccess::with_values([("p-key", "secret")]));
    let service = Arc::new(SourceServerManagementService::with_options(
        ManagementOptions::new(&paths, Arc::new(MemorySourceServerTransport::new()))
            .with_credentials(creds.clone()),
    ));
    let harness = Harness::new().await;
    register_source_server_management_channel(&harness.server, service);
    let channel = harness.channel(CHANNEL);
    let error = channel
        .call("updateSource", args(vec![json!({"profileId": PROFILE_ID})]))
        .await
        .unwrap_err();
    assert_eq!(
        error_message(&error),
        "Source Server update release is unavailable"
    );
    let snapshot = connect_ok_snapshot(channel.call("getSnapshot", args(vec![])).await);
    let state = &snapshot["states"][0];
    assert_eq!(state["state"], "offline");
    assert_eq!(
        state["error"],
        "Source Server update release is unavailable"
    );
    assert_eq!(state["sourceServerId"], SERVER_ID);

    // Expected target mismatch is rejected before touching transport.
    let error = channel
        .call(
            "updateSource",
            args(vec![json!({
                "profileId": PROFILE_ID,
                "expectedTarget": {
                    "kind": "ssh",
                    "host": "different.example",
                    "port": 22,
                    "username": "alice"
                }
            })]),
        )
        .await
        .unwrap_err();
    let rpc = rpc_error(&error);
    assert_eq!(
        rpc.message,
        "Connection target changed; retry the connection"
    );
    assert_eq!(
        rpc.code.as_ref().and_then(|value| value.as_str()),
        Some("remote-target-changed")
    );

    // Local-stage cancellation.
    let tmp2 = TempDir::new("mgmt-update-cancel");
    let paths2 = seeded_paths(
        &tmp2,
        base_settings(
            vec![profile_json(PROFILE_ID, None, "ssh", ssh_target(None))],
            vec![],
        ),
    );
    let transport = MemorySourceServerTransport::new().with_probe_delay_ms(200);
    let resolver_called = Arc::new(AtomicUsize::new(0));
    let resolver_called_clone = Arc::clone(&resolver_called);
    let resolver: ReleaseResolver = Arc::new(move |_probe, _target, _options| {
        resolver_called_clone.fetch_add(1, Ordering::SeqCst);
        Box::pin(async { Ok(None) })
    });
    let options = ManagementOptions::new(&paths2, Arc::new(transport))
        .with_credentials(credentials())
        .with_release_resolver(resolver);
    let service2 = Arc::new(SourceServerManagementService::with_options(options));
    let harness2 = Harness::new().await;
    register_source_server_management_channel(&harness2.server, service2.clone());
    let channel2 = harness2.channel(CHANNEL);

    let update_channel = channel2.clone();
    let update_task = tokio::spawn(async move {
        update_channel
            .call("updateSource", args(vec![json!({"profileId": PROFILE_ID})]))
            .await
    });
    // Wait until the update flight is registered (state updating with cancelable).
    let mut saw_cancelable = false;
    for _ in 0..50 {
        tokio::time::sleep(Duration::from_millis(10)).await;
        let snapshot = service2.get_snapshot(None).unwrap().to_json();
        if snapshot["states"]
            .as_array()
            .map(|states| {
                states
                    .iter()
                    .any(|state| state["state"] == "updating" && state["updateCancelable"] == true)
            })
            .unwrap_or(false)
        {
            saw_cancelable = true;
            break;
        }
    }
    assert!(
        saw_cancelable,
        "update should expose updateCancelable in local stage"
    );
    let canceled = connect_ok_snapshot(
        channel2
            .call("cancelSourceUpdate", args(vec![json!(PROFILE_ID)]))
            .await,
    );
    assert_eq!(canceled["canceled"], true);
    let result = update_task.await.unwrap();
    let error = result.unwrap_err();
    let rpc = rpc_error(&error);
    assert_eq!(rpc.message, "Source Server update canceled");
    assert_eq!(
        rpc.code.as_ref().and_then(|value| value.as_str()),
        Some(REMOTE_CONNECTION_CANCELED)
    );
    assert_eq!(resolver_called.load(Ordering::SeqCst), 0);
    let snapshot = connect_ok_snapshot(channel2.call("getSnapshot", args(vec![])).await);
    let state = &snapshot["states"][0];
    assert_eq!(state["state"], "offline");
    assert!(state.get("error").is_none());
    assert!(state.get("errorCode").is_none());
    assert!(state.get("updateCancelable").is_none());
    let second = connect_ok_snapshot(
        channel2
            .call("cancelSourceUpdate", args(vec![json!(PROFILE_ID)]))
            .await,
    );
    assert_eq!(second["canceled"], false);
    let error = channel2
        .call("cancelSourceUpdate", args(vec![json!("not-a-uuid")]))
        .await
        .unwrap_err();
    assert!(error_message(&error).contains("profileId must be a valid UUID"));
}

#[tokio::test]
async fn update_source_success_runs_install_and_reconnects() {
    let tmp = TempDir::new("mgmt-update-ok");
    let paths = seeded_paths(
        &tmp,
        base_settings(
            vec![
                profile_json(PROFILE_ID, Some(SERVER_ID), "ssh", ssh_target(None)),
                profile_json(PROFILE_ID_2, Some(SERVER_ID), "ssh", ssh_target(None)),
            ],
            vec![server_json(SERVER_ID, "Box")],
        ),
    );
    let transport = MemorySourceServerTransport::new();
    let transfer = transport.clone();
    let resolver_calls = Arc::new(Mutex::new(Vec::new()));
    let resolver_calls_clone = Arc::clone(&resolver_calls);
    let resolver: ReleaseResolver = Arc::new(move |_probe, _target, options| {
        resolver_calls_clone
            .lock()
            .unwrap()
            .push(options.metadata_only);
        Box::pin(async move {
            Ok(Some(ReleaseAsset {
                local_archive_path: None,
                target: "linux-x64".to_owned(),
                version: "4.2.0".to_owned(),
                sha256: "b".repeat(64),
                size_bytes: 1024,
                urls: vec![],
            }))
        })
    });
    let options = ManagementOptions::new(&paths, Arc::new(transport))
        .with_credentials(credentials())
        .with_release_resolver(resolver);
    let service = Arc::new(SourceServerManagementService::with_options(options));
    let harness = Harness::new().await;
    register_source_server_management_channel(&harness.server, service);
    let channel = harness.channel(CHANNEL);
    let mut log_events = channel
        .listen("onDidAppendOperationLog", Value::Undefined)
        .await
        .unwrap();

    connect_ok_snapshot(
        channel
            .call("connectProfile", args(vec![json!(PROFILE_ID)]))
            .await,
    );
    transfer.clear_calls();
    let snapshot = connect_ok_snapshot(
        channel
            .call(
                "updateSource",
                args(vec![
                    json!({"profileId": PROFILE_ID, "force": true, "allowDowngrade": true}),
                ]),
            )
            .await,
    );
    assert_eq!(resolver_calls.lock().unwrap().as_slice(), &[false]);
    let install_call = transfer
        .calls()
        .into_iter()
        .find(|call| matches!(call, TransportCall::InstallOrUpdate { .. }))
        .expect("install_or_update call");
    match install_call {
        TransportCall::InstallOrUpdate {
            kind,
            version,
            force,
            allow_downgrade,
        } => {
            assert_eq!(kind, "ssh");
            assert_eq!(version, "4.2.0");
            assert!(force);
            assert!(allow_downgrade);
        }
        other => panic!("unexpected call {other:?}"),
    }
    let states = snapshot["states"].as_array().unwrap();
    let state = states
        .iter()
        .find(|state| state["profileId"] == PROFILE_ID)
        .unwrap();
    assert_eq!(state["state"], "online");
    assert!(state.get("updateCancelable").is_none());

    let logs = connect_ok_snapshot(
        channel
            .call("getRecentOperationLogs", args(vec![json!(PROFILE_ID)]))
            .await,
    );
    let entries = logs.as_array().unwrap();
    assert!(entries.iter().any(|entry| entry["operation"] == "update"));
    assert!(entries.iter().any(|entry| entry["phase"] == "ready"));
    assert!(entries
        .iter()
        .any(|entry| entry["phase"] == "install"
            && entry["message"] == "Source Server 4.2.0 installed"));
    let events = drain_json(&mut log_events, Duration::from_millis(100)).await;
    assert!(!events.is_empty());
}

#[tokio::test]
async fn update_source_running_tasks_error_populates_running_tasks() {
    let tmp = TempDir::new("mgmt-update-tasks");
    let paths = seeded_paths(
        &tmp,
        base_settings(
            vec![profile_json(
                PROFILE_ID,
                Some(SERVER_ID),
                "ssh",
                ssh_target(None),
            )],
            vec![server_json(SERVER_ID, "Box")],
        ),
    );
    let transport = MemorySourceServerTransport::new()
        .with_install_error(
            ServiceError::new("running tasks block update")
                .with_code(SOURCE_SERVER_UPDATE_RUNNING_TASKS)
                .with_retryable(false),
        )
        .with_default_exec_result(ExecResult {
            exit_code: 0,
            stdout: json!([
                {
                    "sessionId": "session-1",
                    "workspacePath": "/workspace/a",
                    "workspaceIdentity": "remote:server:x:/workspace/a"
                }
            ])
            .to_string(),
            stderr: String::new(),
        });
    let resolver: ReleaseResolver = Arc::new(|_probe, _target, _options| {
        Box::pin(async {
            Ok(Some(ReleaseAsset {
                local_archive_path: None,
                target: "linux-x64".to_owned(),
                version: "4.2.0".to_owned(),
                sha256: "c".repeat(64),
                size_bytes: 1024,
                urls: vec![],
            }))
        })
    });
    let options = ManagementOptions::new(&paths, Arc::new(transport))
        .with_credentials(credentials())
        .with_release_resolver(resolver);
    let service = Arc::new(SourceServerManagementService::with_options(options));
    let harness = Harness::new().await;
    register_source_server_management_channel(&harness.server, service);
    let channel = harness.channel(CHANNEL);

    let error = channel
        .call("updateSource", args(vec![json!({"profileId": PROFILE_ID})]))
        .await
        .unwrap_err();
    let rpc = rpc_error(&error);
    assert_eq!(rpc.message, "running tasks block update");
    assert_eq!(
        rpc.code.as_ref().and_then(|value| value.as_str()),
        Some(SOURCE_SERVER_UPDATE_RUNNING_TASKS)
    );
    assert_eq!(rpc.retryable.as_ref().and_then(value_bool), Some(false));
    let snapshot = connect_ok_snapshot(channel.call("getSnapshot", args(vec![])).await);
    let state = &snapshot["states"][0];
    assert_eq!(state["state"], "offline");
    assert_eq!(state["error"], "running tasks block update");
    assert_eq!(state["errorCode"], SOURCE_SERVER_UPDATE_RUNNING_TASKS);
    assert_eq!(state["runningTasks"][0]["sessionId"], "session-1");
}

#[tokio::test]
async fn stop_restart_and_running_tasks_follow_lifecycle_routes() {
    let tmp = TempDir::new("mgmt-stop-restart");
    let mut target = ssh_target(None);
    target["passwordCredentialKey"] = json!("p-key");
    let paths = seeded_paths(
        &tmp,
        base_settings(
            vec![profile_json(PROFILE_ID, Some(SERVER_ID), "ssh", target)],
            vec![server_json(SERVER_ID, "Box")],
        ),
    );
    let creds = Arc::new(MemoryCredentialAccess::with_values([("p-key", "secret")]));
    let transport = MemorySourceServerTransport::new().with_default_exec_result(ExecResult {
        exit_code: 0,
        stdout: "{\"ok\":true}\n".to_owned(),
        stderr: String::new(),
    });
    let transfer = transport.clone();
    let options =
        ManagementOptions::new(&paths, Arc::new(transport.clone())).with_credentials(creds.clone());
    let service = Arc::new(SourceServerManagementService::with_options(options));
    let harness = Harness::new().await;
    register_source_server_management_channel(&harness.server, service);
    let channel = harness.channel(CHANNEL);

    // Invalid UUID arguments are rejected by channel validation.
    let error = channel
        .call("stopSource", args(vec![json!("bad")]))
        .await
        .unwrap_err();
    assert!(error_message(&error).contains("sourceServerId must be a valid UUID"));
    let error = channel
        .call("restartSource", args(vec![json!("bad")]))
        .await
        .unwrap_err();
    assert!(error_message(&error).contains("sourceServerId must be a valid UUID"));
    let error = channel
        .call("getSourceRunningTasks", args(vec![json!("bad")]))
        .await
        .unwrap_err();
    assert!(error_message(&error).contains("sourceServerId must be a valid UUID"));

    // Unknown source id when offline and not connected.
    let error = channel
        .call("stopSource", args(vec![json!(OTHER_SERVER_ID)]))
        .await
        .unwrap_err();
    assert_eq!(
        error_message(&error),
        format!("Unknown Source Server: {OTHER_SERVER_ID}")
    );

    // Offline running tasks uses credential-based route and returns available false
    // for an unstructured `{"ok":true}` payload.
    transport.with_default_exec_result(ExecResult {
        exit_code: 0,
        stdout: "{\"ok\":true}\n".to_owned(),
        stderr: String::new(),
    });
    let result = connect_ok_snapshot(
        channel
            .call("getSourceRunningTasks", args(vec![json!(SERVER_ID)]))
            .await,
    );
    assert_eq!(result, json!({"available": false}));

    // Structured running-tasks list.
    transport.with_default_exec_result(ExecResult {
        exit_code: 0,
        stdout: json!([
            {"kind": "worktree-creating", "path": "/workspace/wt"},
            {"sessionId": "s1", "workspacePath": "/workspace/a"}
        ])
        .to_string(),
        stderr: String::new(),
    });
    let result = connect_ok_snapshot(
        channel
            .call("getSourceRunningTasks", args(vec![json!(SERVER_ID)]))
            .await,
    );
    assert_eq!(result["available"], true);
    assert_eq!(result["tasks"].as_array().unwrap().len(), 2);

    // Non-zero exit or transport error yields available false.
    transport.with_default_exec_result(ExecResult {
        exit_code: 1,
        stdout: String::new(),
        stderr: "boom".to_owned(),
    });
    let result = connect_ok_snapshot(
        channel
            .call("getSourceRunningTasks", args(vec![json!(SERVER_ID)]))
            .await,
    );
    assert_eq!(result, json!({"available": false}));
    transport.with_default_exec_result(ExecResult {
        exit_code: 0,
        stdout: "{\"ok\":true}\n".to_owned(),
        stderr: String::new(),
    });

    // Connect then stop: default result lacks `state`, so stop fails and keeps
    // the profile offline with normalized failure fields.
    connect_ok_snapshot(
        channel
            .call("connectProfile", args(vec![json!(PROFILE_ID)]))
            .await,
    );
    let error = channel
        .call("stopSource", args(vec![json!(SERVER_ID)]))
        .await
        .unwrap_err();
    assert_eq!(
        error_message(&error),
        "Remote service did not confirm that it stopped"
    );
    let snapshot = connect_ok_snapshot(channel.call("getSnapshot", args(vec![])).await);
    let state = &snapshot["states"][0];
    assert_eq!(state["state"], "offline");
    assert!(state["error"].as_str().unwrap().contains("did not confirm"));
    assert_eq!(state["retryable"], true);

    // Successful stop.
    transport.with_default_exec_result(ExecResult {
        exit_code: 0,
        stdout: "{\"state\":\"stopped\"}\n".to_owned(),
        stderr: String::new(),
    });
    connect_ok_snapshot(
        channel
            .call("connectProfile", args(vec![json!(PROFILE_ID)]))
            .await,
    );
    transfer.clear_calls();
    let snapshot = connect_ok_snapshot(
        channel
            .call("stopSource", args(vec![json!(SERVER_ID)]))
            .await,
    );
    let state = &snapshot["states"][0];
    assert_eq!(state["state"], "offline");
    assert!(state.get("error").is_none());
    let exec_call = transfer
        .calls()
        .into_iter()
        .find(|call| matches!(call, TransportCall::Exec { .. }))
        .expect("stop exec call");
    match exec_call {
        TransportCall::Exec { argv, kind } => {
            assert_eq!(kind, "ssh");
            assert_eq!(argv, vec!["stop", "--wait", "--json"]);
        }
        other => panic!("unexpected call {other:?}"),
    }

    // Restart failure before reconnection leaves the previous online state.
    transport.with_default_exec_result(ExecResult {
        exit_code: 0,
        stdout: "{\"state\":\"stopping\"}\n".to_owned(),
        stderr: String::new(),
    });
    connect_ok_snapshot(
        channel
            .call("connectProfile", args(vec![json!(PROFILE_ID)]))
            .await,
    );
    let error = channel
        .call("restartSource", args(vec![json!(SERVER_ID)]))
        .await
        .unwrap_err();
    assert_eq!(
        error_message(&error),
        "Remote service did not confirm that it restarted"
    );
    let snapshot = connect_ok_snapshot(channel.call("getSnapshot", args(vec![])).await);
    let state = &snapshot["states"][0];
    assert_eq!(state["state"], "online");
    assert!(state["error"].as_str().unwrap().contains("did not confirm"));

    // Successful restart runs `restart --json` and reconnects.
    transport.with_default_exec_result(ExecResult {
        exit_code: 0,
        stdout: "{\"state\":\"ready\"}\n".to_owned(),
        stderr: String::new(),
    });
    transfer.clear_calls();
    let snapshot = connect_ok_snapshot(
        channel
            .call("restartSource", args(vec![json!(SERVER_ID)]))
            .await,
    );
    let state = &snapshot["states"][0];
    assert_eq!(state["state"], "online");
    assert!(state.get("error").is_none());
    let calls = transfer.calls();
    assert!(
        matches!(calls.first(), Some(TransportCall::Exec { argv, .. }) if argv == &vec!["restart".to_owned(), "--json".to_owned()])
    );
    assert!(calls
        .iter()
        .any(|call| matches!(call, TransportCall::Probe { .. })));
    assert!(calls
        .iter()
        .any(|call| matches!(call, TransportCall::Handshake { .. })));

    // Restart with no active session and failing restart: source stays failed.
    let timeout_new = TempDir::new("mgmt-restart-failed");
    let paths2 = seeded_paths(
        &timeout_new,
        base_settings(
            vec![profile_json(
                PROFILE_ID,
                Some(SERVER_ID),
                "docker",
                json!({"kind":"docker","container":"c1"}),
            )],
            vec![server_json(SERVER_ID, "Box")],
        ),
    );
    let transport2 = MemorySourceServerTransport::new().with_default_exec_result(ExecResult {
        exit_code: 0,
        stdout: "{\"state\":\"starting\"}\n".to_owned(),
        stderr: String::new(),
    });
    let creds2 = credentials();
    let service2 = Arc::new(SourceServerManagementService::with_options(
        ManagementOptions::new(&paths2, Arc::new(transport2)).with_credentials(creds2),
    ));
    let harness2 = Harness::new().await;
    register_source_server_management_channel(&harness2.server, service2);
    let channel2 = harness2.channel(CHANNEL);
    let error = channel2
        .call("restartSource", args(vec![json!(SERVER_ID)]))
        .await
        .unwrap_err();
    assert_eq!(
        error_message(&error),
        "Remote service did not confirm that it restarted"
    );
    let snapshot2 = connect_ok_snapshot(channel2.call("getSnapshot", args(vec![])).await);
    assert_eq!(snapshot2["states"][0]["state"], "failed");
    assert_eq!(snapshot2["states"][0]["retryable"], true);
}

#[tokio::test]
async fn stop_requires_credentials_route_and_lifecycle_conflict_guard() {
    let tmp = TempDir::new("mgmt-stop-route");
    let mut target = ssh_target(None);
    target["passwordCredentialKey"] = json!("missing-key");
    let paths = seeded_paths(
        &tmp,
        base_settings(
            vec![profile_json(PROFILE_ID, Some(SERVER_ID), "ssh", target)],
            vec![server_json(SERVER_ID, "Box")],
        ),
    );
    let transport = MemorySourceServerTransport::new();
    let transport_arc: Arc<dyn SourceServerTransport> = Arc::new(transport.clone());
    let options = ManagementOptions::new(&paths, transport_arc).with_credentials(credentials());
    let service = Arc::new(SourceServerManagementService::with_options(options));
    let harness = Harness::new().await;
    register_source_server_management_channel(&harness.server, service);
    let channel = harness.channel(CHANNEL);

    let error = channel
        .call("stopSource", args(vec![json!(SERVER_ID)]))
        .await
        .unwrap_err();
    let rpc = rpc_error(&error);
    assert_eq!(
        rpc.message,
        format!("Source Server requires interactive credentials: {SERVER_ID}")
    );
    assert_eq!(
        rpc.code.as_ref().and_then(|value| value.as_str()),
        Some("credentials-required")
    );

    // With an in-progress update flight, stop is rejected.
    let tmp2 = TempDir::new("mgmt-stop-conflict");
    let paths2 = seeded_paths(
        &tmp2,
        base_settings(
            vec![profile_json(
                PROFILE_ID,
                Some(SERVER_ID),
                "ssh",
                ssh_target(None),
            )],
            vec![server_json(SERVER_ID, "Box")],
        ),
    );
    let transport2 = MemorySourceServerTransport::new().with_probe_delay_ms(200);
    let service2 = Arc::new(SourceServerManagementService::with_options(
        ManagementOptions::new(&paths2, Arc::new(transport2)).with_credentials(credentials()),
    ));
    let harness2 = Harness::new().await;
    register_source_server_management_channel(&harness2.server, service2.clone());
    let channel2 = harness2.channel(CHANNEL);
    let update_channel = channel2.clone();
    let update_task = tokio::spawn(async move {
        update_channel
            .call("updateSource", args(vec![json!({"profileId": PROFILE_ID})]))
            .await
    });
    // Wait for the update flight to exist (state updating).
    let mut started = false;
    for _ in 0..50 {
        tokio::time::sleep(Duration::from_millis(10)).await;
        if service2
            .get_snapshot(None)
            .unwrap()
            .states
            .iter()
            .any(|state| state.state == "updating")
        {
            started = true;
            break;
        }
    }
    assert!(started);
    let error = channel2
        .call("stopSource", args(vec![json!(SERVER_ID)]))
        .await
        .unwrap_err();
    assert!(error_message(&error).contains("already in progress"));
    let _ = update_task.await.unwrap();
}
