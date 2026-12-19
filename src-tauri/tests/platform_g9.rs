//! G9 integration coverage: R2 remote session runtime (memory transport), R0 web remote
//! controller runtime, print CDP decoding and honest G9 platform module results.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{json, Value};
use witcode_desktop_lib::platform::cua;
use witcode_desktop_lib::platform::microphone;
use witcode_desktop_lib::platform::preinstalled;
use witcode_desktop_lib::platform::print;
use witcode_desktop_lib::platform::remote::{PlatformEventEmitter, RemoteRuntime};
use witcode_desktop_lib::platform::web_remote_control::{parse_start_context, WebRemoteRuntime};
use witcode_remote::CompatibilityManifest;
use witcode_remote_host::{
    HostExitDetail, MemoryRemoteSessionTransport, MemoryTransportCall,
    SourceServerTransportAdapter, DEFAULT_MEMORY_SOURCE_SERVER_ID,
};

type Collected = Arc<Mutex<Vec<(String, Value)>>>;

fn collecting_emitter() -> (Collected, PlatformEventEmitter) {
    let collected: Collected = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&collected);
    let emitter: PlatformEventEmitter = Arc::new(move |event, payload| {
        sink.lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push((event.to_owned(), payload));
    });
    (collected, emitter)
}

fn runtime_with(
    transport: MemoryRemoteSessionTransport,
) -> (RemoteRuntime, MemoryRemoteSessionTransport, Collected) {
    let (events, emitter) = collecting_emitter();
    let runtime = RemoteRuntime::from_transport(Arc::new(transport.clone()), emitter);
    (runtime, transport, events)
}

fn server_target() -> Value {
    json!({
        "kind": "server",
        "url": "https://device.example:8443",
        "name": "devbox",
        "token": "top-secret-token",
        "serverId": "srv-hint"
    })
}

fn events_named(events: &Collected, name: &str) -> Vec<Value> {
    events
        .lock()
        .unwrap()
        .iter()
        .filter(|(event, _)| event == name)
        .map(|(_, payload)| payload.clone())
        .collect()
}

async fn wait_for(mut condition: impl FnMut() -> bool) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while !condition() {
        assert!(
            tokio::time::Instant::now() < deadline,
            "condition was not met before timeout"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

#[tokio::test]
async fn remote_runtime_dispatches_connect_bind_dispose_and_emits_logs() {
    let (runtime, transport, events) = runtime_with(MemoryRemoteSessionTransport::new());

    let connected = runtime
        .connect_remote(server_target(), Some("req-1".to_owned()), None)
        .await;
    assert_eq!(connected["success"], json!(true));
    let session_id = connected["sessionId"]
        .as_str()
        .expect("sessionId in connect result")
        .to_owned();
    assert!(!connected.to_string().contains("top-secret-token"));
    assert_eq!(
        transport.calls(),
        vec![MemoryTransportCall::Connect {
            kind: "server".to_owned(),
            has_password: false,
            has_passphrase: false,
            has_token: true,
        }]
    );

    // onRemoteConnectionLog bridge: live events plus the retained ring buffer snapshot.
    let logs = events_named(&events, "onRemoteConnectionLog");
    assert!(logs.len() >= 2, "expected connect logs, got {logs:?}");
    assert_eq!(logs[0]["requestId"], json!("req-1"));
    assert_eq!(logs[1]["sessionId"], json!(session_id));
    assert!(logs
        .iter()
        .all(|entry| !entry.to_string().contains("top-secret-token")));
    let snapshot = runtime.connection_logs();
    assert!(snapshot.len() >= 2);
    assert_eq!(snapshot[1]["sessionId"], json!(session_id));

    // bindRemoteWorkspaceSessionContext structured IPC result.
    let bound = runtime.bind_remote_workspace_session_context(&json!({
        "remoteSessionId": session_id,
        "workspacePath": " /work/app/ ",
        "workspacePurpose": "project"
    }));
    assert_eq!(bound["success"], json!(true));
    assert_eq!(
        bound["result"]["workspaceIdentity"],
        json!(format!(
            "remote:server:{DEFAULT_MEMORY_SOURCE_SERVER_ID}:/work/app"
        ))
    );
    assert_eq!(bound["result"]["workspacePath"], json!("/work/app/"));
    assert_eq!(bound["result"]["workspacePurpose"], json!("project"));

    let missing = runtime.bind_remote_workspace_session_context(&json!({
        "remoteSessionId": "missing-session",
        "workspacePath": "/work/app"
    }));
    assert_eq!(missing["success"], json!(false));
    assert_eq!(
        missing["reasonCode"],
        json!("remote-workspace-bind-session-missing")
    );
    assert_eq!(missing["retryable"], json!(true));

    // requestSourceSettingsAttachment fails explicitly when no attachment provider exists.
    let attachment_error = runtime
        .request_source_settings_attachment(DEFAULT_MEMORY_SOURCE_SERVER_ID)
        .await
        .unwrap_err();
    assert!(!attachment_error.is_empty());

    // disposeRemoteSession closes the transport and is idempotent for unknown ids.
    runtime.dispose_remote_session(&session_id).await.unwrap();
    assert_eq!(transport.closed_handles().len(), 1);
    runtime.dispose_remote_session(&session_id).await.unwrap();
    runtime.dispose_remote_session("missing").await.unwrap();
    assert_eq!(transport.closed_handles().len(), 1);
    let after_dispose = runtime.bind_remote_workspace_session_context(&json!({
        "remoteSessionId": session_id,
        "workspacePath": "/work/app"
    }));
    assert_eq!(after_dispose["success"], json!(false));
}

#[tokio::test]
async fn remote_runtime_settings_attachment_returns_provider_id_when_supported() {
    let (runtime, transport, _events) =
        runtime_with(MemoryRemoteSessionTransport::new().with_settings_attachments(true));
    let connected = runtime
        .connect_remote(server_target(), Some("req-att".to_owned()), None)
        .await;
    assert_eq!(connected["success"], json!(true));
    let attachment = runtime
        .request_source_settings_attachment(DEFAULT_MEMORY_SOURCE_SERVER_ID)
        .await
        .unwrap();
    assert_eq!(
        attachment.as_object().unwrap().keys().collect::<Vec<_>>(),
        vec!["attachmentId"]
    );
    assert!(attachment["attachmentId"]
        .as_str()
        .unwrap()
        .starts_with("memory-settings-attachment-"));
    assert!(transport
        .calls()
        .iter()
        .any(|call| matches!(call, MemoryTransportCall::RequestSettingsAttachment { .. })));
}

#[tokio::test]
async fn remote_runtime_invalid_target_is_structured_failure_without_transport() {
    let (runtime, transport, _events) = runtime_with(MemoryRemoteSessionTransport::new());
    let result = runtime
        .connect_remote(json!({ "kind": "ftp", "host": "x" }), None, None)
        .await;
    assert_eq!(result["success"], json!(false));
    assert!(result["error"]
        .as_str()
        .is_some_and(|text| !text.is_empty()));
    assert!(transport.calls().is_empty());
}

#[tokio::test]
async fn remote_runtime_cancel_pending_connection_cancels_inflight_connect() {
    let transport = MemoryRemoteSessionTransport::new().with_connect_delay_ms(2_000);
    let started = transport.connect_started_notify();
    let (events, emitter) = collecting_emitter();
    let runtime = Arc::new(RemoteRuntime::from_transport(
        Arc::new(transport.clone()),
        emitter,
    ));

    let connect_runtime = Arc::clone(&runtime);
    let handle = tokio::spawn(async move {
        connect_runtime
            .connect_remote(server_target(), Some("req-cancel".to_owned()), None)
            .await
    });
    tokio::time::timeout(Duration::from_secs(5), started.notified())
        .await
        .expect("transport connect started");
    runtime.cancel_pending_remote_connection(Some("req-cancel"));
    let result = tokio::time::timeout(Duration::from_secs(5), handle)
        .await
        .expect("connect task finishes")
        .expect("connect task did not panic");
    assert_eq!(result["success"], json!(false));
    assert_eq!(result["reasonCode"], json!("remote-connection-canceled"));
    assert_eq!(result["retryable"], json!(true));
    assert!(transport.closed_handles().is_empty());
    wait_for(|| {
        events_named(&events, "onRemoteConnectionLog")
            .iter()
            .any(|entry| entry["message"] == json!("Remote connection canceled"))
    })
    .await;
    // Unknown request ids are a no-op.
    runtime.cancel_pending_remote_connection(Some("missing-id"));
    runtime.cancel_pending_remote_connection(None);
}

#[tokio::test]
async fn remote_runtime_host_exit_and_reconnect_emit_session_events() {
    let (runtime, _transport, events) =
        runtime_with(MemoryRemoteSessionTransport::new().with_source_server_id("srv-recover"));
    let connected = runtime
        .connect_remote(server_target(), Some("req-recover".to_owned()), None)
        .await;
    let session_id = connected["sessionId"].as_str().unwrap().to_owned();
    let bound = runtime.bind_remote_workspace_session_context(&json!({
        "remoteSessionId": session_id,
        "workspacePath": "/work/app",
        "workspacePurpose": "project"
    }));
    assert_eq!(bound["success"], json!(true));

    let closed = runtime
        .handle_host_exit(
            &session_id,
            HostExitDetail {
                exit_code: Some(1),
                ..HostExitDetail::default()
            },
        )
        .await
        .expect("closed event");
    assert_eq!(closed["sessionId"], json!(session_id));
    assert_eq!(closed["reason"], json!("host-exit"));
    assert_eq!(closed["exitCode"], json!(1));
    let closed_events = events_named(&events, "onRemoteSessionClosed");
    assert_eq!(closed_events.len(), 1);
    assert_eq!(closed_events[0]["sessionId"], json!(session_id));
    assert_eq!(closed_events[0]["reason"], json!("host-exit"));

    let reconnected = runtime
        .handle_session_reconnected(&session_id, None)
        .unwrap()
        .expect("reconnected event");
    assert_eq!(reconnected["previousSessionId"], json!(session_id));
    let new_session = reconnected["sessionId"].as_str().unwrap().to_owned();
    assert_ne!(new_session, session_id);
    assert_eq!(reconnected["workspacePath"], json!("/work/app"));
    assert_eq!(
        reconnected["workspaceIdentity"],
        json!("remote:server:srv-recover:/work/app")
    );
    let reconnected_events = events_named(&events, "onRemoteSessionReconnected");
    assert_eq!(reconnected_events.len(), 1);
    assert_eq!(
        reconnected_events[0]["previousSessionId"],
        json!(session_id)
    );
    assert_eq!(reconnected_events[0]["sessionId"], json!(new_session));

    // The old logical session id is gone after reconnect rotation.
    let stale = runtime.bind_remote_workspace_session_context(&json!({
        "remoteSessionId": session_id,
        "workspacePath": "/work/app"
    }));
    assert_eq!(stale["success"], json!(false));
    runtime.dispose_remote_session(&new_session).await.unwrap();
}

#[tokio::test]
async fn remote_runtime_production_adapter_fails_closed_for_unavailable_transports() {
    let version = env!("CARGO_PKG_VERSION");
    let adapter = SourceServerTransportAdapter::new(Arc::new(
        witcode_remote::CliSourceServerTransport::new(),
    ))
    .with_compatibility_manifest(CompatibilityManifest::new(version, version));
    let (events, emitter) = collecting_emitter();
    let runtime = RemoteRuntime::from_transport(Arc::new(adapter), emitter);

    // No server endpoint transport is configured: fail explicitly, never fabricate a session.
    let result = runtime
        .connect_remote(
            json!({ "kind": "server", "url": "https://device.example:8443", "token": "secret-token" }),
            Some("req-no-endpoint".to_owned()),
            None,
        )
        .await;
    assert_eq!(result["success"], json!(false));
    assert_eq!(result["reasonCode"], json!("remote-connection-unknown"));
    assert_eq!(result["retryable"], json!(false));
    let error = result["error"].as_str().unwrap_or("");
    assert!(
        error.contains("Server target transport is unavailable"),
        "unexpected error: {error}"
    );
    assert!(!result.to_string().contains("secret-token"));

    // No settings attachment provider: explicit error, no fabricated attachment id.
    let attachment = runtime
        .request_source_settings_attachment("11111111-1111-4111-8111-111111111111")
        .await
        .unwrap_err();
    assert!(!attachment.is_empty());
    assert!(!events.lock().unwrap().is_empty());
}

#[test]
fn print_cdp_response_decoding_and_result_shape() {
    // Top-level `data` (flat CDP result) and nested `result.data`.
    let pdf = b"%PDF-1.7\n";
    let encoded = {
        use base64::Engine as _;
        base64::engine::general_purpose::STANDARD.encode(pdf)
    };
    assert_eq!(
        print::decode_print_to_pdf_cdp_response(&json!({ "data": encoded }).to_string()).unwrap(),
        pdf
    );
    assert_eq!(
        print::decode_print_to_pdf_cdp_response(
            &json!({ "result": { "data": encoded } }).to_string()
        )
        .unwrap(),
        pdf
    );
    // Explicit CDP error, invalid base64, and non-PDF payloads are rejected.
    assert!(print::decode_print_to_pdf_cdp_response(
        &json!({ "error": { "code": -32000, "message": "Printing failed" } }).to_string()
    )
    .is_err());
    assert!(
        print::decode_print_to_pdf_cdp_response(&json!({ "data": "%%%" }).to_string()).is_err()
    );
    let not_pdf = {
        use base64::Engine as _;
        base64::engine::general_purpose::STANDARD.encode(b"not a pdf")
    };
    assert!(
        print::decode_print_to_pdf_cdp_response(&json!({ "data": not_pdf }).to_string()).is_err()
    );
    assert!(print::decode_print_to_pdf_cdp_response("not json").is_err());

    let success = print::pdf_success_result(pdf);
    assert_eq!(success["success"], json!(true));
    assert_eq!(success["mimeType"], json!("application/pdf"));
    assert_eq!(success["size"], json!(pdf.len()));
    assert_eq!(success["dataBase64"], json!(encoded));
    assert_eq!(
        print::print_error(print::PRINT_IN_PROGRESS),
        json!({ "success": false, "error": "print_in_progress" })
    );
    assert_eq!(
        print::print_error(print::PRINT_FAILED),
        json!({ "success": false, "error": "print_failed" })
    );
    assert_eq!(
        print::print_error(print::PRINT_UNSUPPORTED),
        json!({ "success": false, "error": "print_unsupported" })
    );
    assert!(print::PRINT_TO_PDF_PARAMS.contains("preferCSSPageSize"));
}

#[test]
fn web_remote_runtime_is_honest_about_status_start_stop_auth_and_workspaces() {
    use witcode_web_remote::{LoopbackHost, RemoteLimits, RemoteState};

    let runtime =
        WebRemoteRuntime::with_loopback(LoopbackHost::V4, 0, RemoteLimits::default()).unwrap();
    assert_eq!(runtime.status_json(), json!({ "status": "idle" }));
    assert_eq!(
        serde_json::to_string(&runtime.status_json()).unwrap(),
        r#"{"status":"idle"}"#
    );

    let context = parse_start_context(&json!({ "workspacePath": "/tmp/ws" })).unwrap();
    let started = runtime.start(context.clone()).unwrap();
    assert_eq!(started["status"], json!("running"));
    assert!(started["connectUrl"]
        .as_str()
        .is_some_and(|url| url.starts_with("http://127.0.0.1:")));
    assert_eq!(runtime.status_json()["status"], json!("running"));
    assert_eq!(runtime.state(), RemoteState::Running);
    assert!(runtime.is_running());
    assert!(runtime.bound_port().is_some());

    // A repeated start is rejected without disturbing the live session.
    assert_eq!(
        runtime.start(context.clone()).unwrap_err(),
        "web remote control session is already running"
    );
    assert_eq!(runtime.state(), RemoteState::Running);
    assert_eq!(runtime.stop().unwrap(), json!({ "status": "idle" }));
    assert!(!runtime.is_running());

    // Signed-out drives the controller to auth-required; signed-in restores idle.
    assert_eq!(
        runtime.apply_auth_state(false).unwrap(),
        json!({ "status": "auth-required" })
    );
    assert_eq!(
        runtime.start(context.clone()).unwrap_err(),
        "remote auth is required"
    );
    assert_eq!(
        runtime.apply_auth_state(true).unwrap(),
        json!({ "status": "idle" })
    );
    // stop is idempotent from idle and reports the controller's status.
    assert_eq!(runtime.stop().unwrap(), json!({ "status": "idle" }));

    runtime
        .sync_workspaces(&json!([
            { "workspacePath": "/w", "label": "W", "kind": "local", "connectionState": "connected" }
        ]))
        .unwrap();
    assert_eq!(runtime.workspace_targets().len(), 1);
    assert!(runtime
        .sync_workspaces(&json!([{ "workspacePath": "/w" }]))
        .is_err());
    assert_eq!(runtime.workspace_targets().len(), 1);
}

#[test]
fn g9_microphone_preinstalled_and_cua_report_honest_values() {
    // Microphone: reset is macOS-only and honestly fails; probe is a contract value.
    assert_eq!(microphone::reset_microphone_access(), "failed");
    let access = microphone::ensure_microphone_access();
    assert!(matches!(access, "granted" | "denied" | "unsupported"));
    assert_eq!(
        microphone::MicrophoneSettingsTarget::parse("privacy")
            .unwrap()
            .uri(),
        "ms-settings:privacy-microphone"
    );
    assert_eq!(
        microphone::MicrophoneSettingsTarget::parse("sound")
            .unwrap()
            .uri(),
        "ms-settings:sound"
    );

    // Preinstalled tools: the static fallback snapshot stays honest when no runtime is
    // initialized; the real runtime path is covered by the async test below.
    assert_eq!(
        preinstalled::state_snapshot(),
        json!({
            "autoInstallEnabled": false,
            "tools": [],
            "runtimeAvailable": false,
            "unavailableReason": "installer-runtime-unavailable"
        })
    );
    let command =
        preinstalled::parse_command(&json!({ "type": "prepare", "toolId": "ripgrep" })).unwrap();
    let error = preinstalled::command_unavailable_error(command.command_type());
    assert!(error.contains("unavailable"));
    assert!(error.contains("预装工具安装器当前不可用"));
    assert!(!error.contains("本版本未内置"));
    assert!(!error.chars().any(char::is_control));
    assert!(!error.contains('\\') && !error.contains('/'));

    // CUA: this desktop build implements no CUA permission surface on any platform, so every
    // call reports the honest "not implemented in this desktop build" error (never "only
    // supported on macOS", which would be false on macOS builds).
    let onboarding = cua::unsupported_onboarding_result();
    assert_eq!(onboarding["success"], json!(false));
    let onboarding_error = onboarding["error"].as_str().unwrap();
    assert!(onboarding_error.contains("not implemented in this desktop build"));
    assert!(!onboarding_error.contains("only supported on macOS"));
    let drag = cua::unsupported_prepare_drag_result();
    assert_eq!(drag["success"], json!(false));
    assert!(drag["error"]
        .as_str()
        .unwrap()
        .contains("not implemented in this desktop build"));
    let drag_error = cua::start_drag_unavailable_error();
    assert!(drag_error.contains("not implemented in this desktop build"));
    assert!(!drag_error.contains("only supported on macOS"));
    let cancel_error = cua::cancel_unavailable_error("op-1");
    assert!(cancel_error.contains("op-1"));
    assert!(cancel_error.contains("not implemented in this desktop build"));

    // Action parsing: all new G9/G8 methods resolve instead of "not implemented".
    use witcode_desktop_lib::platform::parse_action;
    for (method, args) in [
        ("connectRemote", Some(json!([{ "kind": "wsl" }]))),
        ("cancelPendingRemoteConnection", None),
        (
            "bindRemoteWorkspaceSessionContext",
            Some(json!([{ "remoteSessionId": "s", "workspacePath": "/w" }])),
        ),
        ("disposeRemoteSession", Some(json!(["s"]))),
        ("requestSourceSettingsAttachment", Some(json!(["srv"]))),
        ("getWebRemoteControlStatus", None),
        (
            "startWebRemoteControl",
            Some(json!([{ "workspacePath": "/w" }])),
        ),
        ("stopWebRemoteControl", None),
        (
            "syncWebRemoteControlWorkspaces",
            Some(json!([[
                { "workspacePath": "/w", "label": "W", "kind": "local" }
            ]])),
        ),
        (
            "notifyWebRemoteControlAuthStateChanged",
            Some(json!([{ "state": "signed-out" }])),
        ),
        ("printPageToPdf", None),
        ("openUpdateStatusWindow", None),
        ("microphoneEnsureAccess", None),
        ("microphoneResetAccess", None),
        ("microphoneOpenSettings", Some(json!(["privacy"]))),
        ("getPreinstalledToolsState", None),
        (
            "executePreinstalledToolsCommand",
            Some(json!([{ "type": "cancel", "toolId": "ripgrep" }])),
        ),
        ("openCuaPermissionOnboarding", None),
        ("cancelCuaPermissionOnboarding", Some(json!(["op-1"]))),
        ("prepareCuaHelperPermissionDrag", None),
        ("startCuaHelperPermissionDrag", None),
        ("isLocalDevelopmentRuntime", None),
    ] {
        assert!(
            parse_action(method, args).is_ok(),
            "expected {method} to parse into an action"
        );
    }
    assert!(parse_action("stillNotImplemented", Some(json!([]))).is_err());
}

/// RAII temp directory so assertion panics still clean up the test tree.
struct PreinstalledTestTempDir {
    path: std::path::PathBuf,
}

impl PreinstalledTestTempDir {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!(
            "witcode-platform-g9-preinstalled-{}",
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&path).unwrap();
        Self { path }
    }

    fn path(&self) -> &std::path::Path {
        &self.path
    }
}

impl Drop for PreinstalledTestTempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn g9_preinstalled_runtime_reports_available_state_and_rejects_unknown_tools() {
    let root = PreinstalledTestTempDir::new();
    let config = preinstalled::PreinstalledToolsRuntimeConfig::new(
        root.path().join("data"),
        root.path().join("config"),
    );
    let runtime = Arc::new(preinstalled::PreinstalledToolsRuntime::new());
    let installer = runtime.start(config).await.expect("start runtime");

    // Default build without an injected catalog is an available runtime with zero tools
    // (UI shows the empty state and enables the auto-install switch).
    let snapshot = runtime.snapshot();
    assert_eq!(snapshot["runtimeAvailable"], json!(true));
    assert_eq!(snapshot["tools"], json!([]));
    assert_eq!(snapshot["autoInstallEnabled"], json!(false));
    assert!(snapshot.get("unavailableReason").is_none());
    let text = snapshot.to_string();
    assert!(!text.contains('\\') && !text.contains('/'));

    // Strict parsing still rejects malformed arguments before any installer call.
    for bad in [
        json!({ "type": "prepare", "toolId": "Bad_ID" }),
        json!({ "type": "set-auto-install", "enabled": true, "extra": 1 }),
        json!({ "type": "unknown" }),
        json!([]),
    ] {
        assert!(preinstalled::parse_command(&bad).is_err(), "{bad}");
    }

    // Unknown tool with no catalog fails explicitly, bounded and path-free.
    let command =
        preinstalled::parse_command(&json!({ "type": "prepare", "toolId": "ripgrep" })).unwrap();
    let error = preinstalled::execute_command(&runtime, command)
        .await
        .expect_err("unknown tool must fail");
    assert!(error.contains("(runtime)"), "{error}");
    assert!(error.contains("unknown tool id"), "{error}");
    assert!(!error.chars().any(char::is_control), "{error}");
    assert!(!error.contains('\\') && !error.contains('/'), "{error}");
    assert!(error.len() < 400, "error was not bounded: {}", error.len());

    installer.dispose().await.expect("dispose");
}
