mod common;

use std::sync::Arc;
use std::time::Duration;

use common::*;
use serde_json::{json, Value as Json};
use witcode_extensions::{
    register_extension_grants_channel, register_extension_views_channel, ExtensionHostError,
    ExtensionHostStatus, ExtensionOptions, ExtensionSandboxRegistrar, ExtensionServices,
};
use witcode_rpc::Value;
use witcode_storage::paths::WitcodePaths;

fn views_options(
    paths: &WitcodePaths,
    workspace: &std::path::Path,
    backend: Arc<TestHostBackend>,
    sandbox: Option<Arc<TestSandboxRegistrar>>,
) -> ExtensionOptions {
    ExtensionOptions {
        paths: paths.clone(),
        backend: Some(backend as Arc<dyn witcode_extensions::ExtensionHostBackend>),
        sandbox: sandbox.map(|value| value as Arc<dyn ExtensionSandboxRegistrar>),
        mention_tools: None,
        inventory_workspace_path: Some(workspace.to_path_buf()),
        plugin_store: None,
    }
}

fn html_open_result(uri: &str) -> Json {
    json!({
        "contents": [{
            "uri": uri,
            "mimeType": "text/html;profile=mcp-app",
            "text": "<!doctype html><html><body>hi</body></html>",
            "_meta": { "prefersBorder": true, "heightHint": 240 }
        }]
    })
}

#[tokio::test]
async fn extension_views_prepare_request_notifications_and_close_flow() {
    let temp = TempDir::new("views-flow");
    let paths = WitcodePaths::with_base_dir(temp.join("base"));
    let workspace = temp.join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    setup_extension_plugin(temp.path(), &paths);
    let backend = TestHostBackend::running(1);
    let sandbox = TestSandboxRegistrar::new();
    let services = ExtensionServices::with_options(views_options(
        &paths,
        &workspace,
        Arc::clone(&backend),
        Some(Arc::clone(&sandbox)),
    ));
    let harness = Harness::new(Duration::from_secs(10)).await;
    register_extension_views_channel(&harness.server, Arc::clone(&services.views));
    register_extension_grants_channel(&harness.server, Arc::clone(&services.grants));
    let views = harness.client.get_channel("extension-views");
    let grants = harness.client.get_channel("extension-grants");
    let plugin = "demo-ext@inline";

    // views.open relay: request/ack round-trip.
    let mut open_sub = views
        .listen("onDynamicViewOpenRequests", Value::Undefined)
        .await
        .expect("listen open requests");
    // `listen` resolves once the EventListen frame is sent; give the server pump a tick to
    // register the subscription before triggering relay requests locally.
    tokio::time::sleep(Duration::from_millis(40)).await;
    let views_service = Arc::clone(&services.views);
    let task = tokio::spawn(async move {
        views_service
            .request_open(
                "demo-ext@inline",
                "panel",
                Some(json!({
                    "kind": "session",
                    "workspace": { "workspacePath": "/ws" },
                    "sessionId": "s1"
                })),
            )
            .await
    });
    let request = recv_json(&mut open_sub).await;
    assert_eq!(request["viewId"], "demo-ext@inline/panel");
    assert_eq!(request["scope"]["kind"], "session");
    assert_eq!(request["scope"]["sessionId"], "s1");
    let request_id = request["requestId"].as_str().unwrap().to_owned();
    call_void(
        &views,
        "ackViewOpen",
        json!({ "requestId": request_id, "ok": true }),
    )
    .await;
    task.await.unwrap().unwrap();

    // Denied views.open maps to internal with the window error.
    let views_service = Arc::clone(&services.views);
    let task = tokio::spawn(async move {
        views_service
            .request_open("demo-ext@inline", "app-view", None)
            .await
    });
    let request = recv_json(&mut open_sub).await;
    assert_eq!(request["scope"], json!({ "kind": "app" }));
    let request_id = request["requestId"].as_str().unwrap().to_owned();
    call_void(
        &views,
        "ackViewOpen",
        json!({ "requestId": request_id, "ok": false, "error": "denied" }),
    )
    .await;
    let failure = task.await.unwrap().unwrap_err();
    assert_eq!(failure.code, "internal");
    assert_eq!(failure.message, "denied");

    // No listeners -> host-unavailable; last listener dispose fails in-flight opens.
    open_sub.dispose();
    let failure = services
        .views
        .request_open("demo-ext@inline", "panel", None)
        .await
        .unwrap_err();
    assert_eq!(failure.code, "host-unavailable");
    assert_eq!(failure.message, "no window is listening");
    let mut open_sub = views
        .listen("onDynamicViewOpenRequests", Value::Undefined)
        .await
        .expect("listen open requests again");
    tokio::time::sleep(Duration::from_millis(40)).await;
    let views_service = Arc::clone(&services.views);
    let task = tokio::spawn(async move {
        views_service
            .request_open("demo-ext@inline", "panel", None)
            .await
    });
    let _request = recv_json(&mut open_sub).await;
    open_sub.dispose();
    let failure = task.await.unwrap().unwrap_err();
    assert_eq!(failure.code, "host-unavailable");
    assert_eq!(failure.message, "no window is listening");

    // Unknown ack request ids are ignored.
    call_void(
        &views,
        "ackViewOpen",
        json!({ "requestId": "missing", "ok": true }),
    )
    .await;
    call_void(
        &views,
        "ackDraftRequest",
        json!({ "requestId": "missing", "ok": true }),
    )
    .await;

    // prepareView errors when no sandbox registrar is configured.
    let no_sandbox_services = ExtensionServices::with_options(views_options(
        &paths,
        &workspace,
        Arc::clone(&backend),
        None,
    ));
    let harness2 = Harness::new(Duration::from_secs(10)).await;
    register_extension_views_channel(&harness2.server, Arc::clone(&no_sandbox_services.views));
    let views_no_sandbox = harness2.client.get_channel("extension-views");
    let scope_workspace = json!({
        "kind": "workspace",
        "workspace": { "workspacePath": "/ws" }
    });
    let no_sandbox = call_error(
        &views_no_sandbox,
        "prepareView",
        json!({
            "viewId": "demo-ext@inline/panel",
            "scope": scope_workspace,
            "ownerWebContentsId": 7
        }),
    )
    .await;
    assert_eq!(error_code(&no_sandbox).as_deref(), Some("internal"));
    assert_eq!(
        error_message(&no_sandbox),
        "extension view sandbox is unavailable"
    );

    // prepareView with default unavailable host backend reports host-unavailable.
    let default_services =
        ExtensionServices::new(WitcodePaths::with_base_dir(temp.join("base-default")));
    let harness3 = Harness::new(Duration::from_secs(10)).await;
    register_extension_views_channel(&harness3.server, Arc::clone(&default_services.views));
    let views_default = harness3.client.get_channel("extension-views");
    let stopped = call_error(
        &views_default,
        "prepareView",
        json!({
            "viewId": "demo-ext@inline/panel",
            "scope": scope_workspace,
            "ownerWebContentsId": 7
        }),
    )
    .await;
    assert_eq!(error_code(&stopped).as_deref(), Some("host-unavailable"));
    assert_eq!(error_message(&stopped), "extension host is not running");

    // prepareView rejects undeclared views.
    let undeclared = call_error(
        &views,
        "prepareView",
        json!({
            "viewId": "demo-ext@inline/nope",
            "scope": scope_workspace,
            "ownerWebContentsId": 7
        }),
    )
    .await;
    assert_eq!(error_code(&undeclared).as_deref(), Some("not-declared"));
    assert_eq!(
        error_message(&undeclared),
        "view is not declared: demo-ext@inline/nope"
    );

    // Successful prepareView: HTML pick-up, sandbox registration input, instance bookkeeping.
    backend.state.lock().unwrap().open_view_result =
        Some(Ok(html_open_result("ui://demo-ext@inline/panel")));
    let prepared = call_json(
        &views,
        "prepareView",
        json!({
            "viewId": "demo-ext@inline/panel",
            "scope": scope_workspace,
            "ownerWebContentsId": 42,
            "input": {
                "kind": "file",
                "path": "src/main.rs",
                "workspace": { "workspacePath": "/ws" }
            }
        }),
    )
    .await;
    let instance_id = prepared["instanceId"].as_str().unwrap().to_owned();
    assert!(!instance_id.is_empty());
    assert_eq!(prepared["gen"], 1);
    assert_eq!(prepared["sandbox"]["sandboxId"], "sbx-1");
    {
        let inputs = sandbox.inputs.lock().unwrap();
        assert_eq!(inputs.len(), 1);
        let input = &inputs[0];
        assert_eq!(input["contentKind"], "extension");
        assert_eq!(input["pluginId"], plugin);
        assert_eq!(input["scopeId"], format!("extension-view:{instance_id}"));
        assert_eq!(input["ownerWebContentsId"], 42);
        assert_eq!(input["workspacePath"], "/ws");
        assert_eq!(input["html"], "<!doctype html><html><body>hi</body></html>");
        assert_eq!(input["prefersBorder"], true);
        assert_eq!(input["heightHint"], 240);
        assert_eq!(input["instance"]["runtimeId"], "extension-host:1");
        assert_eq!(input["instance"]["generation"], 1);
        assert_eq!(input["instance"]["token"], instance_id);
        let identity = input["instance"]["appIdentity"].as_str().unwrap();
        assert_eq!(identity.len(), 64);
        assert!(identity.chars().all(|ch| ch.is_ascii_hexdigit()));
    }
    {
        let state = backend.state.lock().unwrap();
        let open_input = state.open_view_inputs.last().unwrap();
        assert_eq!(open_input["instanceId"], instance_id);
        assert_eq!(open_input["viewId"], "demo-ext@inline/panel");
        assert_eq!(open_input["scope"]["kind"], "workspace");
        assert_eq!(open_input["input"]["path"], "src/main.rs");
    }

    // App-scoped views force the scope to app and omit the workspace path.
    let app_prepared = call_json(
        &views,
        "prepareView",
        json!({
            "viewId": "demo-ext@inline/app-view",
            "scope": {
                "kind": "session",
                "workspace": { "workspacePath": "/ws" },
                "sessionId": "s1"
            },
            "ownerWebContentsId": 42
        }),
    )
    .await;
    let app_instance_id = app_prepared["instanceId"].as_str().unwrap().to_owned();
    {
        let state = backend.state.lock().unwrap();
        let open_input = state.open_view_inputs.last().unwrap();
        assert_eq!(open_input["scope"], json!({ "kind": "app" }));
    }
    {
        let inputs = sandbox.inputs.lock().unwrap();
        let input = inputs.last().unwrap();
        assert!(input.get("workspacePath").is_none());
        assert_eq!(input["instance"]["token"], app_instance_id);
    }

    // Resource failures clean up the instance and propagate the upstream error code.
    backend.state.lock().unwrap().open_view_result = Some(Ok(json!({ "contents": [] })));
    let no_contents = call_error(
        &views,
        "prepareView",
        json!({
            "viewId": "demo-ext@inline/panel",
            "scope": scope_workspace,
            "ownerWebContentsId": 42
        }),
    )
    .await;
    assert_eq!(error_code(&no_contents).as_deref(), Some("internal"));
    assert_eq!(
        error_message(&no_contents),
        "MCP resource has no contents: ui://demo-ext@inline/panel"
    );
    {
        let state = backend.state.lock().unwrap();
        assert!(!state.closed_views.is_empty());
    }
    let sandbox_count_before = sandbox.inputs.lock().unwrap().len();

    backend.state.lock().unwrap().open_view_result = Some(Ok(json!({
        "contents": [{ "uri": "ui://demo-ext@inline/panel", "mimeType": "text/plain", "text": "hi" }]
    })));
    let wrong_mime = call_error(
        &views,
        "prepareView",
        json!({
            "viewId": "demo-ext@inline/panel",
            "scope": scope_workspace,
            "ownerWebContentsId": 42
        }),
    )
    .await;
    assert_eq!(
        error_code(&wrong_mime).as_deref(),
        Some("unsupported_mime_type")
    );
    assert_eq!(
        error_message(&wrong_mime),
        "MCP resource mimeType is not HTML: text/plain"
    );
    backend.state.lock().unwrap().open_view_result = Some(Ok(json!({
        "contents": [{
            "uri": "ui://demo-ext@inline/panel",
            "mimeType": "text/html",
            "blob": "aGVsbG8="
        }]
    })));
    let blob = call_error(
        &views,
        "prepareView",
        json!({
            "viewId": "demo-ext@inline/panel",
            "scope": scope_workspace,
            "ownerWebContentsId": 42
        }),
    )
    .await;
    assert_eq!(error_code(&blob).as_deref(), Some("unsupported_mime_type"));
    assert_eq!(
        error_message(&blob),
        "MCP resource must return HTML as text, blob is not accepted"
    );
    assert_eq!(
        sandbox.inputs.lock().unwrap().len(),
        sandbox_count_before,
        "failed resource picks must not register sandboxes"
    );
    backend.state.lock().unwrap().open_view_result =
        Some(Ok(html_open_result("ui://demo-ext@inline/panel")));

    // viewRequest proxies methods through the host.
    backend.state.lock().unwrap().view_request_result = Some(Ok(json!({ "tools": [] })));
    let view_result = call_json(
        &views,
        "viewRequest",
        json!({ "instanceId": instance_id, "method": "tools/list" }),
    )
    .await;
    assert_eq!(view_result, json!({ "tools": [] }));
    call_json(
        &views,
        "viewRequest",
        json!({
            "instanceId": instance_id,
            "method": "tools/call",
            "params": { "name": "hello", "arguments": {} }
        }),
    )
    .await;
    {
        let state = backend.state.lock().unwrap();
        let last = state.view_requests.last().unwrap();
        assert_eq!(last["method"], "tools/call");
        assert_eq!(last["params"]["name"], "hello");
        let first = &state.view_requests[state.view_requests.len() - 2];
        assert_eq!(
            first,
            &json!({ "instanceId": instance_id, "method": "tools/list" })
        );
    }
    let bad_method = call_error(
        &views,
        "viewRequest",
        json!({ "instanceId": instance_id, "method": "bogus/method" }),
    )
    .await;
    assert_eq!(error_code(&bad_method).as_deref(), Some("invalid-input"));
    let missing_instance = call_error(
        &views,
        "viewRequest",
        json!({ "instanceId": "missing", "method": "tools/list" }),
    )
    .await;
    assert_eq!(
        error_code(&missing_instance).as_deref(),
        Some("host-unavailable")
    );
    assert_eq!(
        error_message(&missing_instance),
        "view instance is not open: missing"
    );
    backend.state.lock().unwrap().view_request_result = Some(Err(ExtensionHostError::with_code(
        "internal",
        "tool failed",
    )));
    let failed_request = call_error(
        &views,
        "viewRequest",
        json!({ "instanceId": instance_id, "method": "tools/list" }),
    )
    .await;
    assert_eq!(error_message(&failed_request), "tool failed");
    backend.state.lock().unwrap().view_request_result = Some(Ok(json!({})));

    // Old instances are invalidated after a host generation change.
    backend.emit_status(ExtensionHostStatus::running(2));
    let stale = call_error(
        &views,
        "viewRequest",
        json!({ "instanceId": instance_id, "method": "tools/list" }),
    )
    .await;
    assert_eq!(error_code(&stale).as_deref(), Some("host-unavailable"));
    assert_eq!(
        error_message(&stale),
        format!("view instance is not open: {instance_id}")
    );
    // Closing a stale instance does not call host.closeView.
    let closed_before = backend.state.lock().unwrap().closed_views.len();
    call_void(&views, "closeView", json!({ "instanceId": instance_id })).await;
    assert_eq!(
        backend.state.lock().unwrap().closed_views.len(),
        closed_before
    );

    // Fresh instance on generation 2: notifications + close.
    let prepared2 = call_json(
        &views,
        "prepareView",
        json!({
            "viewId": "demo-ext@inline/panel",
            "scope": scope_workspace,
            "ownerWebContentsId": 42
        }),
    )
    .await;
    assert_eq!(prepared2["gen"], 2);
    let instance_id2 = prepared2["instanceId"].as_str().unwrap().to_owned();
    let mut notifications = views
        .listen(
            "onDynamicViewNotifications",
            Value::from(json!({ "instanceId": instance_id2 })),
        )
        .await
        .expect("listen view notifications");
    tokio::time::sleep(Duration::from_millis(40)).await;
    backend.emit_view_notification(
        &instance_id2,
        "resources/updated",
        Some(json!({ "uri": "ui://demo-ext@inline/panel" })),
    );
    let notification = recv_json(&mut notifications).await;
    assert_eq!(
        notification,
        json!({
            "method": "resources/updated",
            "params": { "uri": "ui://demo-ext@inline/panel" }
        })
    );
    assert!(notification.get("instanceId").is_none());
    // Notifications for a different instance id are not delivered to this listener.
    backend.emit_view_notification("other-instance", "resources/updated", None);
    expect_no_event(&mut notifications, 150).await;
    let bad_listen = direct_listen_error(
        services.views.as_ref(),
        "onDynamicViewNotifications",
        Value::from(json!({ "instanceId": "" })),
    );
    assert!(error_message(&bad_listen).contains("instanceId"));
    call_void(&views, "closeView", json!({ "instanceId": instance_id2 })).await;
    {
        let state = backend.state.lock().unwrap();
        assert_eq!(state.closed_views.last().unwrap(), &instance_id2);
    }
    let after_close = call_error(
        &views,
        "viewRequest",
        json!({ "instanceId": instance_id2, "method": "tools/list" }),
    )
    .await;
    assert_eq!(
        error_message(&after_close),
        format!("view instance is not open: {instance_id2}")
    );
    // Closing an unknown instance is a no-op.
    call_void(&views, "closeView", json!({ "instanceId": "nope" })).await;

    // Draft relay.
    let mut draft_sub = views
        .listen("onDynamicDraftRequests", Value::Undefined)
        .await
        .expect("listen draft requests");
    tokio::time::sleep(Duration::from_millis(40)).await;
    let views_service = Arc::clone(&services.views);
    let task = tokio::spawn(async move {
        views_service
            .request_start_draft(
                "demo-ext@inline",
                "draft text",
                Some(json!({ "workspacePath": "/ws" })),
            )
            .await
    });
    let draft_request = recv_json(&mut draft_sub).await;
    assert_eq!(draft_request["pluginId"], "demo-ext@inline");
    assert_eq!(draft_request["text"], "draft text");
    assert_eq!(draft_request["workspace"]["workspacePath"], "/ws");
    let draft_request_id = draft_request["requestId"].as_str().unwrap().to_owned();
    call_void(
        &views,
        "ackDraftRequest",
        json!({ "requestId": draft_request_id, "ok": true }),
    )
    .await;
    task.await.unwrap().unwrap();

    let views_service = Arc::clone(&services.views);
    let task = tokio::spawn(async move {
        views_service
            .request_start_draft("demo-ext@inline", "draft text", None)
            .await
    });
    let draft_request = recv_json(&mut draft_sub).await;
    let draft_request_id = draft_request["requestId"].as_str().unwrap().to_owned();
    call_void(
        &views,
        "ackDraftRequest",
        json!({ "requestId": draft_request_id, "ok": false, "error": "readonly" }),
    )
    .await;
    let draft_failure = task.await.unwrap().unwrap_err();
    assert_eq!(draft_failure.code, "internal");
    assert_eq!(draft_failure.message, "readonly");
    let empty_draft = services
        .views
        .request_start_draft("demo-ext@inline", "   ", None)
        .await
        .unwrap_err();
    assert_eq!(empty_draft.code, "invalid-input");

    // Notification relay requires the notifications grant and rate-limits per plugin.
    let no_grant = services
        .views
        .request_notification("demo-ext@inline", "Build done", "All tests passed", None)
        .await
        .unwrap();
    assert_eq!(no_grant, json!({ "shown": false, "reason": "disabled" }));
    call_void(
        &grants,
        "grant",
        json!({ "pluginId": "demo-ext@inline", "grants": ["sessions.write", "notifications"] }),
    )
    .await;
    let mut notification_sub = views
        .listen("onDynamicNotificationRequests", Value::Undefined)
        .await
        .expect("listen notification requests");
    tokio::time::sleep(Duration::from_millis(40)).await;

    // Invalid ack results surface as internal errors.
    let views_service = Arc::clone(&services.views);
    let task = tokio::spawn(async move {
        views_service
            .request_notification(
                "demo-ext@inline",
                "Build done",
                "All tests passed",
                Some("panel"),
            )
            .await
    });
    let notification_request = recv_json(&mut notification_sub).await;
    assert_eq!(notification_request["pluginId"], "demo-ext@inline");
    assert_eq!(notification_request["pluginName"], "demo-ext");
    assert_eq!(notification_request["title"], "Build done");
    assert_eq!(notification_request["body"], "All tests passed");
    assert_eq!(notification_request["viewId"], "demo-ext@inline/panel");
    let request_id = notification_request["requestId"]
        .as_str()
        .unwrap()
        .to_owned();
    call_void(
        &views,
        "ackNotificationRequest",
        json!({ "requestId": request_id, "result": { "shown": "yes" } }),
    )
    .await;
    let invalid_result = task.await.unwrap().unwrap_err();
    assert_eq!(invalid_result.code, "internal");
    assert_eq!(
        invalid_result.message,
        "the window returned an invalid notification result"
    );

    // Valid shown result is recorded for rate limiting.
    let views_service = Arc::clone(&services.views);
    let task = tokio::spawn(async move {
        views_service
            .request_notification(
                "demo-ext@inline",
                "Build done",
                "All tests passed",
                Some("panel"),
            )
            .await
    });
    let notification_request = recv_json(&mut notification_sub).await;
    let request_id = notification_request["requestId"]
        .as_str()
        .unwrap()
        .to_owned();
    call_void(
        &views,
        "ackNotificationRequest",
        json!({ "requestId": request_id, "result": { "shown": true } }),
    )
    .await;
    let shown = task.await.unwrap().unwrap();
    assert_eq!(shown, json!({ "shown": true }));

    // Immediate second notification is rate-limited without asking the window.
    let rate_limited = services
        .views
        .request_notification("demo-ext@inline", "Again", "Too soon", None)
        .await
        .unwrap();
    assert_eq!(
        rate_limited,
        json!({ "shown": false, "reason": "rate-limited" })
    );
    expect_no_event(&mut notification_sub, 150).await;

    // Mutting via grants makes notifications return muted.
    call_void(
        &grants,
        "setNotificationsEnabled",
        json!({ "pluginId": "demo-ext@inline", "enabled": false }),
    )
    .await;
    let muted = services
        .views
        .request_notification("demo-ext@inline", "Again", "Muted", None)
        .await
        .unwrap();
    assert_eq!(muted, json!({ "shown": false, "reason": "muted" }));

    let unknown_view = services
        .views
        .request_notification("demo-ext@inline", "Title", "Body", Some("missing"))
        .await
        .unwrap_err();
    assert_eq!(unknown_view.code, "not-declared");
    assert_eq!(unknown_view.message, "view is not declared: missing");
    let bad_title = services
        .views
        .request_notification("demo-ext@inline", "", "Body", None)
        .await
        .unwrap_err();
    assert_eq!(bad_title.code, "invalid-input");

    // Unknown method/event messages.
    let error = views.call("nope", args(vec![json!({})])).await.unwrap_err();
    assert_eq!(error_message(&error), "Method not found: nope");
    let error = direct_listen_error(services.views.as_ref(), "nope", Value::Undefined);
    assert_eq!(error_message(&error), "Event not found: nope");
}
