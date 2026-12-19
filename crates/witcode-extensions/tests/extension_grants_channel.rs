mod common;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use common::*;
use serde_json::{json, Value as Json};
use witcode_extensions::{
    register_extension_grants_channel, register_extensions_channel, ExtensionOptions,
    ExtensionServices, PluginStore,
};
use witcode_rpc::Value;
use witcode_storage::paths::WitcodePaths;

fn create_holder_plugin(root: &std::path::Path) {
    write_plugin_manifest(
        root,
        &json!({
            "name": "holder",
            "version": "1.0.0",
            "description": "Holder plugin",
            "extension": {
                "engines": { "witcode": "^1.4.0" },
                "main": "main.js",
                "grants": ["sessions.read", "notifications"],
                "contributes": {
                    "commands": [{ "id": "hello", "title": "Hello" }],
                    "views": [{ "id": "panel", "title": "Panel" }]
                }
            }
        }),
    );
}

fn grants_options(
    paths: &WitcodePaths,
    workspace: &std::path::Path,
    backend: Arc<TestHostBackend>,
) -> ExtensionOptions {
    ExtensionOptions {
        paths: paths.clone(),
        backend: Some(backend as Arc<dyn witcode_extensions::ExtensionHostBackend>),
        sandbox: None,
        mention_tools: None,
        inventory_workspace_path: Some(workspace.to_path_buf()),
        plugin_store: None,
    }
}

#[tokio::test]
async fn extension_grants_persist_events_audit_and_enable_impact() {
    let temp = TempDir::new("grants-flow");
    let paths = WitcodePaths::with_base_dir(temp.join("base"));
    let workspace = temp.join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let holder_dir = temp.path().join("plugins").join("holder");
    create_holder_plugin(&holder_dir);
    set_user_plugin_dirs(&paths, std::slice::from_ref(&holder_dir));

    let backend = TestHostBackend::running(1);
    let services =
        ExtensionServices::with_options(grants_options(&paths, &workspace, Arc::clone(&backend)));
    let harness = Harness::new(Duration::from_secs(10)).await;
    register_extension_grants_channel(&harness.server, Arc::clone(&services.grants));
    let channel = harness.client.get_channel("extension-grants");
    let holder = "holder@inline";

    // Initial grants snapshot is pushed immediately on subscribe.
    let mut grants_sub = channel
        .listen("onDynamicGrants", Value::Undefined)
        .await
        .expect("listen grants");
    let initial = recv_json(&mut grants_sub).await;
    assert_eq!(initial["rev"], 1);
    let plugin_state = &initial["plugins"][0];
    assert_eq!(plugin_state["pluginId"], holder);
    assert_eq!(plugin_state["name"], "holder");
    assert_eq!(
        plugin_state["declared"],
        json!(["sessions.read", "notifications"])
    );
    assert_eq!(plugin_state["granted"], json!([]));
    assert_eq!(plugin_state["recorded"], json!([]));
    assert_eq!(plugin_state["status"], "needs-consent");
    assert!(plugin_state.get("notificationsEnabled").is_none());
    assert!(!paths.extensions_grants_file().exists());

    // Requested grants must match the manifest declaration (order-insensitive, normalized).
    let mismatch = call_error(
        &channel,
        "grant",
        json!({ "pluginId": holder, "grants": ["sessions.read"] }),
    )
    .await;
    assert_eq!(
        error_message(&mismatch),
        "the grant request does not match the plugin manifest"
    );
    assert_eq!(error_code(&mismatch).as_deref(), Some("invalid-input"));
    let empty_grants = call_error(
        &channel,
        "grant",
        json!({ "pluginId": holder, "grants": [] }),
    )
    .await;
    assert_eq!(error_code(&empty_grants).as_deref(), Some("invalid-input"));

    call_void(
        &channel,
        "grant",
        json!({ "pluginId": holder, "grants": ["notifications", "sessions.read"] }),
    )
    .await;
    let granted_event = recv_json(&mut grants_sub).await;
    assert_eq!(granted_event["rev"], 2);
    let state = &granted_event["plugins"][0];
    assert_eq!(state["status"], "granted");
    assert_eq!(state["granted"], json!(["sessions.read", "notifications"]));
    assert_eq!(state["recorded"], json!(["sessions.read", "notifications"]));
    assert_eq!(state["consentedVersion"], "1.0.0");
    assert_eq!(state["notificationsEnabled"], true);
    assert!(state["consentedAt"].as_f64().unwrap() > 0.0);

    // Persisted grants file mirrors the upstream format.
    let grants_file = read_json(&paths.extensions_grants_file());
    assert_eq!(grants_file["version"], 1);
    let record = &grants_file["plugins"][holder];
    assert_eq!(record["grants"], json!(["sessions.read", "notifications"]));
    assert_eq!(record["consentedVersion"], "1.0.0");
    assert_eq!(record["consentRevision"], 2);
    assert!(record["consentedAt"].as_i64().unwrap() > 0);
    assert!(record.get("notificationsOff").is_none());

    // Audit log written under audit/<date>.jsonl.
    let recent = call_json(&channel, "getRecentActions", json!({ "pluginId": holder })).await;
    let entries = recent["entries"].as_array().unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0]["v"], 1);
    assert_eq!(entries[0]["pluginId"], holder);
    assert_eq!(entries[0]["capability"], "grants.grant");
    assert_eq!(entries[0]["grant"], "sessions.read");
    assert_eq!(entries[0]["outcome"], "ok");
    assert_eq!(entries[0]["gen"], 1);
    let audit_dir = paths.extensions_audit_dir();
    let audit_files: Vec<_> = std::fs::read_dir(&audit_dir).unwrap().flatten().collect();
    assert_eq!(audit_files.len(), 1);
    let limited = call_json(
        &channel,
        "getRecentActions",
        json!({ "pluginId": holder, "limit": 50 }),
    )
    .await;
    assert_eq!(limited["entries"].as_array().unwrap().len(), 1);
    let bad_limit = call_error(
        &channel,
        "getRecentActions",
        json!({ "pluginId": holder, "limit": 0 }),
    )
    .await;
    assert!(error_message(&bad_limit).contains("between 1 and 50"));

    // describeEnable excludes the plugin itself and lists other session holders.
    let self_impact = call_json(&channel, "describeEnable", json!({ "pluginId": holder })).await;
    assert_eq!(self_impact, json!({ "confirm": false, "holders": [] }));
    let other_impact = call_json(
        &channel,
        "describeEnable",
        json!({ "pluginId": "newbie@inline" }),
    )
    .await;
    assert_eq!(other_impact["confirm"], false);
    assert_eq!(
        other_impact["holders"],
        json!([{
            "pluginId": holder,
            "name": "holder",
            "granted": ["sessions.read", "notifications"]
        }])
    );

    // Notifications toggle is audited and idempotent.
    call_void(
        &channel,
        "setNotificationsEnabled",
        json!({ "pluginId": holder, "enabled": false }),
    )
    .await;
    let muted_event = recv_json(&mut grants_sub).await;
    assert_eq!(muted_event["rev"], 3);
    assert_eq!(muted_event["plugins"][0]["notificationsEnabled"], false);
    let grants_file = read_json(&paths.extensions_grants_file());
    assert_eq!(grants_file["plugins"][holder]["notificationsOff"], true);
    let recent = call_json(&channel, "getRecentActions", json!({ "pluginId": holder })).await;
    let entries = recent["entries"].as_array().unwrap();
    assert_eq!(entries.len(), 2);
    assert_eq!(entries[0]["capability"], "grants.notifications.off");
    assert_eq!(entries[0]["grant"], "notifications");
    call_void(
        &channel,
        "setNotificationsEnabled",
        json!({ "pluginId": holder, "enabled": false }),
    )
    .await;
    expect_no_event(&mut grants_sub, 150).await;
    let recent = call_json(&channel, "getRecentActions", json!({ "pluginId": holder })).await;
    assert_eq!(recent["entries"].as_array().unwrap().len(), 2);
    let not_granted = call_error(
        &channel,
        "setNotificationsEnabled",
        json!({ "pluginId": "ghost@inline", "enabled": true }),
    )
    .await;
    assert_eq!(
        error_message(&not_granted),
        "notifications are not granted to this plugin"
    );
    assert_eq!(error_code(&not_granted).as_deref(), Some("not-granted"));

    // Revoking a plugin without a record is a silent no-op; revoking with a record audits.
    call_void(&channel, "revoke", json!({ "pluginId": "ghost@inline" })).await;
    call_void(&channel, "revoke", json!({ "pluginId": holder })).await;
    let revoked_event = recv_json(&mut grants_sub).await;
    assert_eq!(revoked_event["rev"], 4);
    assert_eq!(revoked_event["plugins"][0]["status"], "needs-consent");
    assert_eq!(revoked_event["plugins"][0]["granted"], json!([]));
    let grants_file = read_json(&paths.extensions_grants_file());
    assert_eq!(grants_file["plugins"], json!({}));
    let recent = call_json(&channel, "getRecentActions", json!({ "pluginId": holder })).await;
    let entries = recent["entries"].as_array().unwrap();
    assert_eq!(entries.len(), 3);
    assert_eq!(entries[0]["capability"], "grants.revoke");
    assert_eq!(entries[0]["grant"], "sessions.read");

    // Activation decisions require a pending activation record.
    let no_activation = call_error(
        &channel,
        "decideActivation",
        json!({ "pluginId": holder, "allow": true }),
    )
    .await;
    assert_eq!(
        error_message(&no_activation),
        "the extension is not waiting for activation"
    );

    // Grant request relay: no listener -> host-unavailable.
    let no_listener = services.grants.request_grant(holder).await.unwrap_err();
    assert_eq!(no_listener.code, "host-unavailable");
    assert_eq!(no_listener.message, "no window is listening");

    let mut request_sub = channel
        .listen("onDynamicGrantRequests", Value::Undefined)
        .await
        .expect("listen grant requests");
    tokio::time::sleep(Duration::from_millis(40)).await;

    // Denied ack maps to host-unavailable with the window's error.
    let grants_service = Arc::clone(&services.grants);
    let task = tokio::spawn(async move { grants_service.request_grant(holder).await });
    let request = recv_json(&mut request_sub).await;
    assert_eq!(request["pluginId"], holder);
    let request_id = request["requestId"].as_str().unwrap().to_owned();
    call_void(
        &channel,
        "ackGrantRequest",
        json!({ "requestId": request_id, "ok": false, "error": "dismissed" }),
    )
    .await;
    let result = task.await.unwrap();
    assert_eq!(result.unwrap_err().message, "dismissed");

    // Accepted ack resolves with the current granted list (after the dialog calls grant).
    let grants_service = Arc::clone(&services.grants);
    let task = tokio::spawn(async move { grants_service.request_grant(holder).await });
    let request = recv_json(&mut request_sub).await;
    let request_id = request["requestId"].as_str().unwrap().to_owned();
    call_void(
        &channel,
        "grant",
        json!({ "pluginId": holder, "grants": ["sessions.read", "notifications"] }),
    )
    .await;
    let _grant_event = recv_json(&mut grants_sub).await;
    call_void(
        &channel,
        "ackGrantRequest",
        json!({ "requestId": request_id, "ok": true }),
    )
    .await;
    let result = task.await.unwrap().unwrap();
    assert_eq!(result, vec!["sessions.read", "notifications"]);

    // In-flight requests for the same plugin are merged into one dialog request.
    call_void(&channel, "revoke", json!({ "pluginId": holder })).await;
    let _revoked_event = recv_json(&mut grants_sub).await;
    let first_service = Arc::clone(&services.grants);
    let second_service = Arc::clone(&services.grants);
    let first = tokio::spawn(async move { first_service.request_grant(holder).await });
    let second = tokio::spawn(async move { second_service.request_grant(holder).await });
    let request = recv_json(&mut request_sub).await;
    let request_id = request["requestId"].as_str().unwrap().to_owned();
    expect_no_event(&mut request_sub, 150).await;
    call_void(
        &channel,
        "ackGrantRequest",
        json!({ "requestId": request_id, "ok": true }),
    )
    .await;
    assert_eq!(first.await.unwrap().unwrap(), Vec::<String>::new());
    assert_eq!(second.await.unwrap().unwrap(), Vec::<String>::new());

    // Last listener unsubscribing fails in-flight requests with host-unavailable.
    request_sub.dispose();
    let request_sub2 = channel
        .listen("onDynamicGrantRequests", Value::Undefined)
        .await
        .expect("listen grant requests again");
    tokio::time::sleep(Duration::from_millis(40)).await;
    let grants_service = Arc::clone(&services.grants);
    let task = tokio::spawn(async move { grants_service.request_grant(holder).await });
    let mut request_sub2 = request_sub2;
    let request = recv_json(&mut request_sub2).await;
    assert_eq!(request["pluginId"], holder);
    request_sub2.dispose();
    let failure = task.await.unwrap().unwrap_err();
    assert_eq!(failure.code, "host-unavailable");
    assert_eq!(failure.message, "no window is listening");

    // Unknown method/event messages.
    let error = channel
        .call("nope", args(vec![json!({})]))
        .await
        .unwrap_err();
    assert_eq!(error_message(&error), "Method not found: nope");
    let error = direct_listen_error(services.grants.as_ref(), "nope", Value::Undefined);
    assert_eq!(error_message(&error), "Event not found: nope");
}

#[tokio::test]
async fn extension_grants_activation_hold_for_new_extensions_after_install() {
    let temp = TempDir::new("grants-activation");
    let paths = WitcodePaths::with_base_dir(temp.join("base"));
    let workspace = temp.join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let holder_dir = temp.path().join("plugins").join("holder");
    create_holder_plugin(&holder_dir);
    set_user_plugin_dirs(&paths, std::slice::from_ref(&holder_dir));

    let backend = TestHostBackend::running(1);
    let services =
        ExtensionServices::with_options(grants_options(&paths, &workspace, Arc::clone(&backend)));
    let harness = Harness::new(Duration::from_secs(10)).await;
    register_extension_grants_channel(&harness.server, Arc::clone(&services.grants));
    register_extensions_channel(&harness.server, Arc::clone(&services.extensions));
    let grants_channel = harness.client.get_channel("extension-grants");
    let extensions_channel = harness.client.get_channel("extensions");
    let holder = "holder@inline";

    // Grant the holder a session grant so newly installed extensions require confirmation.
    call_void(
        &grants_channel,
        "grant",
        json!({ "pluginId": holder, "grants": ["sessions.read", "notifications"] }),
    )
    .await;

    let mut contributions = extensions_channel
        .listen("onDynamicContributions", Value::Undefined)
        .await
        .expect("listen contributions");
    let initial = recv_json(&mut contributions).await;
    assert_eq!(initial["kind"], "static");
    assert_eq!(
        recv_json(&mut contributions).await,
        json!({ "kind": "detached" })
    );

    // Install a new extension plugin and refresh: it waits for activation confirmation.
    let newbie_dir = temp.path().join("plugins").join("newbie");
    create_minimal_extension_plugin(&newbie_dir, "newbie", "1.0.0");
    set_user_plugin_dirs(&paths, &[holder_dir.clone(), newbie_dir.clone()]);
    services.runtime.refresh_for_plugins();
    let refreshed = recv_json(&mut contributions).await;
    assert_eq!(refreshed["kind"], "static");
    let plugins = refreshed["table"]["plugins"].as_array().unwrap();
    assert_eq!(plugins.len(), 2);
    let newbie = plugins
        .iter()
        .find(|plugin| plugin["pluginId"] == "newbie@inline")
        .expect("newbie entry");
    assert_eq!(newbie["activation"], "pending");
    let holder_entry = plugins
        .iter()
        .find(|plugin| plugin["pluginId"] == holder)
        .unwrap();
    assert!(holder_entry.get("activation").is_none());
    {
        let declarations = backend
            .state
            .lock()
            .unwrap()
            .declarations
            .last()
            .cloned()
            .unwrap();
        assert_eq!(declarations["plugins"].as_array().unwrap().len(), 1);
        assert_eq!(declarations["plugins"][0]["pluginId"], holder);
    }
    let grants_file = read_json(&paths.extensions_grants_file());
    assert_eq!(
        grants_file["activations"]["newbie@inline"]["state"],
        "pending"
    );
    // describeEnable now reports confirm=true because newbie carries extension code.
    let impact = call_json(
        &grants_channel,
        "describeEnable",
        json!({ "pluginId": "newbie@inline" }),
    )
    .await;
    assert_eq!(impact["confirm"], true);
    assert_eq!(impact["holders"].as_array().unwrap().len(), 1);

    // Allowing activation removes the hold and pushes the declaration.
    call_void(
        &grants_channel,
        "decideActivation",
        json!({ "pluginId": "newbie@inline", "allow": true }),
    )
    .await;
    let after_allow = recv_json(&mut contributions).await;
    assert_eq!(after_allow["kind"], "static");
    let allowed = after_allow["table"]["plugins"]
        .as_array()
        .unwrap()
        .iter()
        .find(|plugin| plugin["pluginId"] == "newbie@inline")
        .unwrap();
    assert!(allowed.get("activation").is_none());
    {
        let declarations = backend
            .state
            .lock()
            .unwrap()
            .declarations
            .last()
            .cloned()
            .unwrap();
        assert_eq!(declarations["plugins"].as_array().unwrap().len(), 2);
    }
    // Deciding again fails because the plugin is no longer waiting.
    let again = call_error(
        &grants_channel,
        "decideActivation",
        json!({ "pluginId": "newbie@inline", "allow": true }),
    )
    .await;
    assert_eq!(
        error_message(&again),
        "the extension is not waiting for activation"
    );

    // A second new plugin declined afterwards stays declined and excluded from declarations.
    let declined_dir = temp.path().join("plugins").join("declined");
    create_minimal_extension_plugin(&declined_dir, "declined", "1.0.0");
    set_user_plugin_dirs(&paths, &[holder_dir, newbie_dir, declined_dir]);
    services.runtime.refresh_for_plugins();
    let pending_second = recv_json(&mut contributions).await;
    let entry = pending_second["table"]["plugins"]
        .as_array()
        .unwrap()
        .iter()
        .find(|plugin| plugin["pluginId"] == "declined@inline")
        .unwrap();
    assert_eq!(entry["activation"], "pending");
    call_void(
        &grants_channel,
        "decideActivation",
        json!({ "pluginId": "declined@inline", "allow": false }),
    )
    .await;
    let after_decline = recv_json(&mut contributions).await;
    let entry = after_decline["table"]["plugins"]
        .as_array()
        .unwrap()
        .iter()
        .find(|plugin| plugin["pluginId"] == "declined@inline")
        .unwrap();
    assert_eq!(entry["activation"], "declined");
    let grants_file = read_json(&paths.extensions_grants_file());
    assert_eq!(
        grants_file["activations"]["declined@inline"]["state"],
        "declined"
    );
    {
        let declarations = backend
            .state
            .lock()
            .unwrap()
            .declarations
            .last()
            .cloned()
            .unwrap();
        assert_eq!(declarations["plugins"].as_array().unwrap().len(), 2);
    }
    // A later refresh keeps the declined hold.
    services.runtime.refresh_for_plugins();
    let refreshed_again = recv_json(&mut contributions).await;
    let entry = refreshed_again["table"]["plugins"]
        .as_array()
        .unwrap()
        .iter()
        .find(|plugin| plugin["pluginId"] == "declined@inline")
        .unwrap();
    assert_eq!(entry["activation"], "declined");
}

#[tokio::test]
async fn install_after_grant_holds_new_extension_on_auto_refresh() {
    let temp = TempDir::new("grants-install-refresh");
    let paths = WitcodePaths::with_base_dir(temp.join("base"));
    let workspace = temp.join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let holder_dir = temp.path().join("plugins").join("holder");
    create_holder_plugin(&holder_dir);
    set_user_plugin_dirs(&paths, std::slice::from_ref(&holder_dir));

    let store = Arc::new(PluginStore::new(paths.clone()));
    let backend = TestHostBackend::running(1);
    let mut options = grants_options(&paths, &workspace, Arc::clone(&backend));
    options.plugin_store = Some(Arc::clone(&store));
    let services = ExtensionServices::with_options(options);
    let holder = "holder@inline";

    // 已有扩展持有会话权限：后续安装的扩展必须先经过激活确认。
    services
        .runtime
        .grant(
            holder,
            &["sessions.read".to_owned(), "notifications".to_owned()],
        )
        .expect("grant holder");

    // 安装链路只写 PluginStore（新插件目录 + 默认启用会使 revision 变化），不会显式刷新 runtime。
    let newbie_dir = temp.path().join("plugins").join("newbie");
    create_minimal_extension_plugin(&newbie_dir, "newbie", "1.0.0");
    set_user_plugin_dirs(&paths, &[holder_dir, newbie_dir]);
    store
        .enable_plugins_by_default_in_config("", "user", &["newbie@inline".to_owned()])
        .expect("enable plugin by default");

    // 下一次静态表查询自动刷新：新插件进入 pending，不进入声明表也不能执行命令。
    let events = Arc::new(Mutex::new(Vec::<Json>::new()));
    let events_for_listener = Arc::clone(&events);
    let _subscription = services
        .runtime
        .subscribe_contributions(Arc::new(move |value: Value| {
            events_for_listener.lock().unwrap().push(to_json(&value));
        }));
    let static_message = events
        .lock()
        .unwrap()
        .iter()
        .find(|event| event["kind"] == "static")
        .cloned()
        .expect("static table message");
    let plugins = static_message["table"]["plugins"].as_array().unwrap();
    let newbie = plugins
        .iter()
        .find(|plugin| plugin["pluginId"] == "newbie@inline")
        .expect("newbie entry");
    assert_eq!(newbie["activation"], "pending");
    assert!(!services.runtime.command_declared("newbie@inline/ping"));
    assert!(services.runtime.command_declared("holder@inline/hello"));
    {
        let declarations = backend
            .state
            .lock()
            .unwrap()
            .declarations
            .last()
            .cloned()
            .expect("declarations pushed");
        assert_eq!(declarations["plugins"].as_array().unwrap().len(), 1);
        assert_eq!(declarations["plugins"][0]["pluginId"], holder);
    }
    let grants_file = read_json(&paths.extensions_grants_file());
    assert_eq!(
        grants_file["activations"]["newbie@inline"]["state"],
        "pending"
    );

    // 既有授权确认流程不受影响：允许后新插件进入声明表并可执行命令。
    services
        .runtime
        .decide_activation("newbie@inline", true)
        .expect("allow activation");
    assert!(services.runtime.command_declared("newbie@inline/ping"));
    let declarations = backend
        .state
        .lock()
        .unwrap()
        .declarations
        .last()
        .cloned()
        .unwrap();
    assert_eq!(declarations["plugins"].as_array().unwrap().len(), 2);
}
