mod common;

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use common::{args, direct_listen_error, error_message, rpc_error, to_json, Harness};
use serde_json::json;
use witcode_misc_services::util::StaticFuture;
use witcode_misc_services::{
    register_cua_permission_channel, register_cua_pip_session_channel, CuaPermissionBackend,
    CuaPermissionBackendOutcome, CuaPermissionBackendStatus, CuaPermissionChannel,
    CuaPermissionQuery, CuaPermissionRestartParams, CuaPermissionService,
    CuaPermissionServiceOptions, CuaPermissionState, CuaPipSessionBackend, CuaPipSessionChannel,
    CuaPipSessionService, CuaPipSessionServiceOptions, PipSessionEvent, PipTurnOutcome,
    ServiceError, ServiceResult,
};
use witcode_rpc::Value;
use witcode_shared::channels::service_channels::{CUA_PERMISSION, CUA_PIP_SESSION};

struct FakePermissionBackend {
    queries: Mutex<Vec<CuaPermissionQuery>>,
    restarts: Mutex<Vec<CuaPermissionRestartParams>>,
    outcome: Mutex<Result<CuaPermissionBackendOutcome, ServiceError>>,
    restart_result: Mutex<Result<(), ServiceError>>,
}

impl FakePermissionBackend {
    fn new(outcome: CuaPermissionBackendOutcome) -> Self {
        Self {
            queries: Mutex::new(Vec::new()),
            restarts: Mutex::new(Vec::new()),
            outcome: Mutex::new(Ok(outcome)),
            restart_result: Mutex::new(Ok(())),
        }
    }

    fn set_outcome(&self, outcome: Result<CuaPermissionBackendOutcome, ServiceError>) {
        *self.outcome.lock().unwrap() = outcome;
    }

    fn set_restart_result(&self, result: Result<(), ServiceError>) {
        *self.restart_result.lock().unwrap() = result;
    }

    fn queries(&self) -> Vec<CuaPermissionQuery> {
        self.queries.lock().unwrap().clone()
    }

    fn restarts(&self) -> Vec<CuaPermissionRestartParams> {
        self.restarts.lock().unwrap().clone()
    }
}

impl CuaPermissionBackend for FakePermissionBackend {
    fn query_status(
        &self,
        query: CuaPermissionQuery,
    ) -> StaticFuture<ServiceResult<CuaPermissionBackendOutcome>> {
        self.queries.lock().unwrap().push(query);
        let outcome = self.outcome.lock().unwrap().clone();
        Box::pin(async move { outcome })
    }

    fn restart_helper(
        &self,
        params: CuaPermissionRestartParams,
    ) -> StaticFuture<ServiceResult<()>> {
        self.restarts.lock().unwrap().push(params);
        let result = self.restart_result.lock().unwrap().clone();
        Box::pin(async move { result })
    }
}

fn backend_status() -> CuaPermissionBackendStatus {
    CuaPermissionBackendStatus {
        grant_owner: Some("owner-1".to_owned()),
        grant_owner_display_name: None,
        accessibility: CuaPermissionState::Granted,
        accessibility_probe_ok: true,
        screen_recording: CuaPermissionState::Stale,
        screen_capture_probe_ok: false,
    }
}

#[tokio::test]
async fn cua_permission_status_platform_enabled_and_backend_branches() {
    // Fail-closed default: no backend, never reports available.
    let default_service = Arc::new(CuaPermissionService::unavailable());
    assert_eq!(
        default_service.platform(),
        witcode_misc_services::cua_permission::default_node_platform()
    );
    let harness = Harness::new().await;
    register_cua_permission_channel(&harness.server, Arc::clone(&default_service));
    let channel = harness.channel(CUA_PERMISSION);

    // Platform gating happens before enabled/backend checks.
    let linux = Arc::new(CuaPermissionService::new(
        CuaPermissionServiceOptions::new().with_platform("linux"),
    ));
    let linux_status = linux
        .get_status(CuaPermissionQuery {
            workspace_path: "/ws".to_owned(),
            workspace_identity: None,
            options: None,
        })
        .await;
    assert_eq!(
        to_json(&json_to_value_status(&linux_status)),
        json!({
            "available": false,
            "reason": "CUA permissions are only available on macOS and Windows."
        })
    );

    let disabled = Arc::new(CuaPermissionService::new(
        CuaPermissionServiceOptions::new()
            .with_platform("win32")
            .with_cua_enabled(false),
    ));
    let disabled_harness = Harness::new().await;
    register_cua_permission_channel(&disabled_harness.server, Arc::clone(&disabled));
    let disabled_status = to_json(
        &disabled_harness
            .channel(CUA_PERMISSION)
            .call("getStatus", args(vec![json!("/ws")]))
            .await
            .expect("disabled status"),
    );
    assert_eq!(
        disabled_status,
        json!({
            "available": false,
            "reason": "WitCode Computer Use is not enabled (plugin off or not product mode)."
        })
    );

    // Windows without a backend fails closed with the build-unavailable reason.
    let win_status = to_json(
        &harness
            .channel(CUA_PERMISSION)
            .call("getStatus", args(vec![json!("/ws")]))
            .await
            .expect("win status"),
    );
    assert_eq!(
        win_status,
        json!({
            "available": false,
            "reason": "Computer Use is not available in this build."
        })
    );

    // macOS/Win platforms with a backend return the broker status.
    let backend = Arc::new(FakePermissionBackend::new(
        CuaPermissionBackendOutcome::Available(backend_status()),
    ));
    let mac = Arc::new(CuaPermissionService::new(
        CuaPermissionServiceOptions::new()
            .with_platform("darwin")
            .with_backend(backend.clone()),
    ));
    let mac_harness = Harness::new().await;
    register_cua_permission_channel(&mac_harness.server, Arc::clone(&mac));
    let mac_channel = mac_harness.channel(CUA_PERMISSION);
    let status = to_json(
        &mac_channel
            .call(
                "getStatus",
                args(vec![
                    json!("/workspace"),
                    json!("  ident  "),
                    json!({ "probeScreenCapture": true }),
                ]),
            )
            .await
            .expect("available status"),
    );
    assert_eq!(
        status,
        json!({
            "available": true,
            "grantOwner": "owner-1",
            "grantOwnerDisplayName": "owner-1",
            "accessibility": "granted",
            "accessibilityProbeOk": true,
            "screenRecording": "stale",
            "screenCaptureProbeOk": false
        })
    );
    let queries = backend.queries();
    assert_eq!(queries.len(), 1);
    assert_eq!(queries[0].workspace_path, "/workspace");
    assert_eq!(queries[0].workspace_identity.as_deref(), Some("  ident  "));
    assert_eq!(
        queries[0].options,
        Some(json!({ "probeScreenCapture": true }))
    );

    // Explicit display name is preferred over the owner id.
    backend.set_outcome(Ok(CuaPermissionBackendOutcome::Available(
        CuaPermissionBackendStatus {
            grant_owner_display_name: Some("Owner Display".to_owned()),
            screen_capture_probe_ok: true,
            ..backend_status()
        },
    )));
    let status = to_json(
        &mac_channel
            .call("getStatus", args(vec![json!("/workspace"), json!(null)]))
            .await
            .expect("display name status"),
    );
    assert_eq!(status["grantOwnerDisplayName"], json!("Owner Display"));
    assert_eq!(status["grantOwner"], json!("owner-1"));
    let queries = backend.queries();
    assert_eq!(queries.last().unwrap().workspace_identity, None);
    assert_eq!(queries.last().unwrap().options, None);

    // Unavailable outcomes carry reason and optional idle flag.
    backend.set_outcome(Ok(CuaPermissionBackendOutcome::Unavailable {
        reason: "helper idle".to_owned(),
        idle: true,
    }));
    let status = to_json(
        &mac_channel
            .call("getStatus", args(vec![json!("/workspace")]))
            .await
            .expect("idle status"),
    );
    assert_eq!(
        status,
        json!({ "available": false, "reason": "helper idle", "idle": true })
    );
    backend.set_outcome(Ok(CuaPermissionBackendOutcome::Unavailable {
        reason: "helper missing".to_owned(),
        idle: false,
    }));
    let status = to_json(
        &mac_channel
            .call("getStatus", args(vec![json!("/workspace")]))
            .await
            .expect("missing status"),
    );
    assert_eq!(
        status,
        json!({ "available": false, "reason": "helper missing" })
    );
    backend.set_outcome(Err(ServiceError::new("helper crashed")));
    let status = to_json(
        &mac_channel
            .call("getStatus", args(vec![json!("/workspace")]))
            .await
            .expect("error status"),
    );
    assert_eq!(
        status,
        json!({
            "available": false,
            "reason": "Could not read Computer Use Helper permission status: helper crashed"
        })
    );

    // Argument validation.
    let error = mac_channel
        .call("getStatus", args(vec![]))
        .await
        .expect_err("missing workspace");
    assert!(!error_message(&error).is_empty());
    let error = mac_channel
        .call("getStatus", args(vec![json!(5)]))
        .await
        .expect_err("non string workspace");
    assert!(error_message(&error).contains("workspacePath"));
    let error = mac_channel
        .call("getStatus", args(vec![json!("/ws"), json!(5)]))
        .await
        .expect_err("bad identity");
    assert!(error_message(&error).contains("workspaceIdentity"));
    let error = mac_channel
        .call("getStatus", args(vec![json!("/ws"), json!(null), json!(5)]))
        .await
        .expect_err("bad options");
    assert_eq!(error_message(&error), "options must be an object");

    let error = channel
        .call("nope", args(vec![]))
        .await
        .expect_err("method");
    assert_eq!(error_message(&error), "Method not found: nope");
    let direct = CuaPermissionChannel::new(Arc::clone(&default_service));
    let error = direct_listen_error(&direct, "onChange", Value::Undefined);
    assert_eq!(error_message(&error), "Event not found: onChange");
}

#[tokio::test]
async fn cua_permission_restart_helper_platform_and_error_mapping() {
    let backend = Arc::new(FakePermissionBackend::new(
        CuaPermissionBackendOutcome::Unavailable {
            reason: "idle".to_owned(),
            idle: false,
        },
    ));

    // Restart is only implemented on macOS platforms.
    let windows = CuaPermissionService::new(
        CuaPermissionServiceOptions::new()
            .with_platform("win32")
            .with_backend(backend.clone()),
    );
    let result = windows
        .restart_helper(CuaPermissionRestartParams {
            workspace_path: None,
            workspace_identity: None,
            onboarding_session_id: None,
            reason: None,
            options: None,
        })
        .await;
    assert_eq!(
        serde_json::to_value(&result).unwrap(),
        json!({
            "ok": false,
            "reason": "CUA permissions are only available on macOS."
        })
    );

    let disabled = CuaPermissionService::new(
        CuaPermissionServiceOptions::new()
            .with_platform("darwin")
            .with_cua_enabled(false)
            .with_backend(backend.clone()),
    );
    let result = disabled
        .restart_helper(CuaPermissionRestartParams {
            workspace_path: None,
            workspace_identity: None,
            onboarding_session_id: None,
            reason: None,
            options: None,
        })
        .await;
    assert!(!result.ok);
    assert_eq!(
        result.reason.as_deref(),
        Some("WitCode Computer Use is not enabled (plugin off or not product mode).")
    );

    let no_backend =
        CuaPermissionService::new(CuaPermissionServiceOptions::new().with_platform("darwin"));
    let result = no_backend
        .restart_helper(CuaPermissionRestartParams {
            workspace_path: None,
            workspace_identity: None,
            onboarding_session_id: None,
            reason: None,
            options: None,
        })
        .await;
    assert_eq!(
        result.reason.as_deref(),
        Some("Computer Use is not available in this build.")
    );

    let service = Arc::new(CuaPermissionService::new(
        CuaPermissionServiceOptions::new()
            .with_platform("macos")
            .with_backend(backend.clone()),
    ));
    let harness = Harness::new().await;
    register_cua_permission_channel(&harness.server, Arc::clone(&service));
    let channel = harness.channel(CUA_PERMISSION);

    let ok = to_json(
        &channel
            .call(
                "restartHelper",
                args(vec![
                    json!("/ws"),
                    json!(null),
                    json!({
                        "onboardingSessionId": "onb-1",
                        "reason": "user-request",
                        "extraFlag": true
                    }),
                ]),
            )
            .await
            .expect("restart ok"),
    );
    assert_eq!(ok, json!({ "ok": true }));
    let restarts = backend.restarts();
    assert_eq!(restarts.len(), 1);
    assert_eq!(restarts[0].workspace_path.as_deref(), Some("/ws"));
    assert_eq!(restarts[0].workspace_identity, None);
    assert_eq!(restarts[0].onboarding_session_id.as_deref(), Some("onb-1"));
    assert_eq!(restarts[0].reason.as_deref(), Some("user-request"));
    assert_eq!(restarts[0].options, Some(json!({ "extraFlag": true })));

    // Typed options are removed from the remaining raw options object.
    let ok = to_json(
        &channel
            .call(
                "restartHelper",
                args(vec![
                    json!("/ws"),
                    json!("ident"),
                    json!({ "onboardingSessionId": "onb-2", "reason": "retry" }),
                ]),
            )
            .await
            .expect("restart typed options"),
    );
    assert_eq!(ok, json!({ "ok": true }));
    let restarts = backend.restarts();
    let last = restarts.last().unwrap();
    assert_eq!(last.workspace_identity.as_deref(), Some("ident"));
    assert_eq!(last.onboarding_session_id.as_deref(), Some("onb-2"));
    assert_eq!(last.reason.as_deref(), Some("retry"));
    assert_eq!(last.options, None);

    // No arguments is valid.
    let ok = to_json(
        &channel
            .call("restartHelper", args(vec![]))
            .await
            .expect("restart no args"),
    );
    assert_eq!(ok, json!({ "ok": true }));
    let last = backend.restarts().pop().unwrap();
    assert_eq!(last.workspace_path, None);
    assert_eq!(last.onboarding_session_id, None);
    assert_eq!(last.options, None);

    // Backend errors map to the documented reasons.
    backend.set_restart_result(Err(ServiceError::named("CuaLifecycleDisposed", "gone")));
    let result = to_json(
        &channel
            .call("restartHelper", args(vec![]))
            .await
            .expect("disposed"),
    );
    assert_eq!(
        result,
        json!({
            "ok": false,
            "reason": "WitCode Computer Use lifecycle is disposed."
        })
    );
    backend.set_restart_result(Err(ServiceError::named("CuaNotEnabled", "off")));
    let result = to_json(
        &channel
            .call("restartHelper", args(vec![]))
            .await
            .expect("not enabled"),
    );
    assert_eq!(
        result,
        json!({
            "ok": false,
            "reason": "WitCode Computer Use is not enabled (plugin off or not product mode)."
        })
    );
    backend.set_restart_result(Err(ServiceError::named("Boom", "kaput")));
    let result = to_json(
        &channel
            .call("restartHelper", args(vec![]))
            .await
            .expect("generic error"),
    );
    assert_eq!(
        result,
        json!({
            "ok": false,
            "reason": "Failed to restart WitCode Computer Use: kaput"
        })
    );

    // Channel option validation errors surface as RPC errors.
    let error = channel
        .call(
            "restartHelper",
            args(vec![json!("/ws"), json!(null), json!("bad")]),
        )
        .await
        .expect_err("bad options");
    assert_eq!(error_message(&error), "options must be an object");
    let error = channel
        .call(
            "restartHelper",
            args(vec![json!("/ws"), json!(null), json!({ "reason": 5 })]),
        )
        .await
        .expect_err("bad reason");
    assert_eq!(error_message(&error), "reason must be a string");
    let error = channel
        .call(
            "restartHelper",
            args(vec![
                json!("/ws"),
                json!(null),
                json!({ "onboardingSessionId": 5 }),
            ]),
        )
        .await
        .expect_err("bad onboarding");
    assert_eq!(
        error_message(&error),
        "onboardingSessionId must be a string"
    );
}

fn json_to_value_status(status: &witcode_misc_services::CuaPermissionStatusResult) -> Value {
    witcode_misc_services::wire::json_to_value(serde_json::to_value(status).expect("status json"))
}

#[derive(Clone)]
struct FakePipBackend {
    published: Arc<Mutex<Vec<PipSessionEvent>>>,
    close_calls: Arc<AtomicUsize>,
    failure: Arc<Mutex<Option<ServiceError>>>,
}

impl FakePipBackend {
    fn new() -> Self {
        Self {
            published: Arc::new(Mutex::new(Vec::new())),
            close_calls: Arc::new(AtomicUsize::new(0)),
            failure: Arc::new(Mutex::new(None)),
        }
    }

    fn published(&self) -> Vec<PipSessionEvent> {
        self.published.lock().unwrap().clone()
    }

    fn close_calls(&self) -> usize {
        self.close_calls.load(Ordering::SeqCst)
    }

    fn set_failure(&self, failure: Option<ServiceError>) {
        *self.failure.lock().unwrap() = failure;
    }
}

impl CuaPipSessionBackend for FakePipBackend {
    fn publish(&self, event: PipSessionEvent) -> StaticFuture<ServiceResult<()>> {
        let published = Arc::clone(&self.published);
        let failure = Arc::clone(&self.failure);
        Box::pin(async move {
            let failure = failure.lock().unwrap().clone();
            if let Some(error) = failure {
                return Err(error);
            }
            published.lock().unwrap().push(event);
            Ok(())
        })
    }

    fn close(&self) -> StaticFuture<ServiceResult<()>> {
        let close_calls = Arc::clone(&self.close_calls);
        Box::pin(async move {
            close_calls.fetch_add(1, Ordering::SeqCst);
            Ok(())
        })
    }
}

#[tokio::test]
async fn cua_pip_fail_closed_disabled_disposed_and_validation() {
    // No backend -> explicit CuaUnavailable error.
    let unavailable = Arc::new(CuaPipSessionService::unavailable());
    let harness = Harness::new().await;
    register_cua_pip_session_channel(&harness.server, Arc::clone(&unavailable));
    let channel = harness.channel(CUA_PIP_SESSION);
    let focus = json!({
        "kind": "focus-changed",
        "sessionId": "s1",
        "revision": 1,
        "sourceWindowId": "win-1"
    });
    let lifecycle = json!({
        "kind": "turn-started",
        "sessionId": "s1",
        "turnId": "t1"
    });
    let error = channel
        .call("publishFocus", args(vec![focus.clone()]))
        .await
        .expect_err("no backend focus");
    let rpc = rpc_error(&error);
    assert_eq!(rpc.name, "CuaUnavailable");
    assert_eq!(
        rpc.message,
        "Computer Use PiP session transport is not available in this build."
    );
    let error = channel
        .call("publishLifecycle", args(vec![lifecycle.clone()]))
        .await
        .expect_err("no backend lifecycle");
    assert_eq!(rpc_error(&error).name, "CuaUnavailable");

    let disposed = channel
        .call("dispose", args(vec![]))
        .await
        .expect("dispose unavailable");
    assert!(matches!(disposed, Value::Undefined));
    assert!(unavailable.is_disposed());
    let error = channel
        .call("publishFocus", args(vec![focus.clone()]))
        .await
        .expect_err("disposed focus");
    let rpc = rpc_error(&error);
    assert_eq!(rpc.name, "CuaPipSessionDisposed");
    assert_eq!(rpc.message, "Computer Use PiP session service is disposed.");
    let error = channel
        .call("dispose", args(vec![]))
        .await
        .expect("dispose again");
    assert!(matches!(error, Value::Undefined));

    let error = channel
        .call("nope", args(vec![]))
        .await
        .expect_err("method");
    assert_eq!(error_message(&error), "Method not found: nope");
    let direct = CuaPipSessionChannel::new(Arc::clone(&unavailable));
    let error = direct_listen_error(&direct, "onEvent", Value::Undefined);
    assert_eq!(error_message(&error), "Event not found: onEvent");

    // Disabled transport rejects publishes before touching the backend.
    let disabled_backend = Arc::new(FakePipBackend::new());
    let disabled = Arc::new(CuaPipSessionService::new(
        CuaPipSessionServiceOptions::new()
            .with_enabled(false)
            .with_backend(disabled_backend.clone()),
    ));
    let disabled_harness = Harness::new().await;
    register_cua_pip_session_channel(&disabled_harness.server, Arc::clone(&disabled));
    let disabled_channel = disabled_harness.channel(CUA_PIP_SESSION);
    let error = disabled_channel
        .call("publishFocus", args(vec![focus.clone()]))
        .await
        .expect_err("disabled focus");
    let rpc = rpc_error(&error);
    assert_eq!(rpc.name, "CuaUnavailable");
    assert_eq!(
        rpc.message,
        "Computer Use PiP session transport is disabled."
    );
    assert!(disabled_backend.published().is_empty());
    disabled_channel
        .call("dispose", args(vec![]))
        .await
        .expect("dispose disabled");
    disabled_channel
        .call("dispose", args(vec![]))
        .await
        .expect("dispose disabled again");
    assert_eq!(disabled_backend.close_calls(), 1);

    // Event type mismatches and malformed payloads.
    let backend = Arc::new(FakePipBackend::new());
    let service = Arc::new(CuaPipSessionService::new(
        CuaPipSessionServiceOptions::new().with_backend(backend.clone()),
    ));
    let harness_ok = Harness::new().await;
    register_cua_pip_session_channel(&harness_ok.server, Arc::clone(&service));
    let ok_channel = harness_ok.channel(CUA_PIP_SESSION);

    let error = ok_channel
        .call("publishFocus", args(vec![lifecycle.clone()]))
        .await
        .expect_err("focus with lifecycle");
    let rpc = rpc_error(&error);
    assert_eq!(rpc.name, "InvalidPipSessionEvent");
    assert_eq!(
        rpc.message,
        "publishFocus requires a focus-changed event (got turn-started)"
    );
    let error = ok_channel
        .call("publishLifecycle", args(vec![focus.clone()]))
        .await
        .expect_err("lifecycle with focus");
    let rpc = rpc_error(&error);
    assert_eq!(rpc.name, "InvalidPipSessionEvent");
    assert_eq!(
        rpc.message,
        "publishLifecycle requires a non-focus lifecycle event (got focus-changed)"
    );
    assert!(backend.published().is_empty());

    let error = ok_channel
        .call(
            "publishLifecycle",
            args(vec![json!({ "kind": "nope", "sessionId": "s" })]),
        )
        .await
        .expect_err("unknown kind");
    assert_eq!(error_message(&error), "unknown PipSessionEvent kind: nope");
    let error = ok_channel
        .call("publishLifecycle", args(vec![json!({ "sessionId": "s" })]))
        .await
        .expect_err("missing kind");
    assert_eq!(error_message(&error), "kind must be a string");
    let error = ok_channel
        .call("publishFocus", args(vec![json!(5)]))
        .await
        .expect_err("non-object event");
    assert!(error_message(&error).contains("event"));
    let error = ok_channel
        .call("publishFocus", args(vec![]))
        .await
        .expect_err("missing event");
    assert!(!error_message(&error).is_empty());

    let invalid_events: Vec<(serde_json::Value, &str)> = vec![
        (
            json!({ "kind": "focus-changed", "revision": 1, "sourceWindowId": "w" }),
            "sessionId is required",
        ),
        (
            json!({ "kind": "focus-changed", "sessionId": "", "revision": 1, "sourceWindowId": "w" }),
            "sessionId must be null or a non-empty string",
        ),
        (
            json!({ "kind": "focus-changed", "sessionId": 5, "revision": 1, "sourceWindowId": "w" }),
            "sessionId must be null or a string",
        ),
        (
            json!({ "kind": "focus-changed", "sessionId": null, "sourceWindowId": "w" }),
            "revision must be an integer",
        ),
        (
            json!({ "kind": "focus-changed", "sessionId": null, "revision": 1, "sourceWindowId": "" }),
            "sourceWindowId must be a non-empty string",
        ),
        (
            json!({ "kind": "turn-started", "sessionId": "s1" }),
            "turnId must be a non-empty string",
        ),
        (
            json!({ "kind": "turn-started", "sessionId": "", "turnId": "t1" }),
            "sessionId must be a non-empty string",
        ),
        (
            json!({ "kind": "turn-ended", "sessionId": "s1", "outcome": "weird" }),
            "outcome must be \"completed\" or \"failed\"",
        ),
        (
            json!({ "kind": "turn-ended", "sessionId": "s1", "sequenceNumber": "1" }),
            "sequenceNumber must be an integer",
        ),
        (
            json!({ "kind": "turn-ended", "sessionId": "s1", "eventId": 5 }),
            "eventId must be a string",
        ),
        (
            json!({ "kind": "turn-ended", "sessionId": "s1", "turnId": 5 }),
            "turnId must be a string",
        ),
        (
            json!({ "kind": "turn-ended", "sessionId": "s1", "toolCallId": 5 }),
            "toolCallId must be a string",
        ),
        (
            json!({ "kind": "session-closed", "sessionId": "" }),
            "sessionId must be a non-empty string",
        ),
    ];
    for (event, expected) in invalid_events {
        let error = ok_channel
            .call("publishLifecycle", args(vec![event]))
            .await
            .expect_err("invalid event");
        assert_eq!(error_message(&error), expected);
    }

    // Direct service misuse is rejected before reaching the backend.
    let focus_event = PipSessionEvent::from_json(&focus).unwrap();
    let turn_event = PipSessionEvent::from_json(&lifecycle).unwrap();
    assert_eq!(
        service.publish_focus(turn_event).await.unwrap_err().name,
        "InvalidPipSessionEvent"
    );
    assert_eq!(
        service
            .publish_lifecycle(focus_event)
            .await
            .unwrap_err()
            .name,
        "InvalidPipSessionEvent"
    );
    assert!(backend.published().is_empty());
}

#[tokio::test]
async fn cua_pip_publishes_events_round_trips_and_closes() {
    let backend = Arc::new(FakePipBackend::new());
    let service = Arc::new(CuaPipSessionService::new(
        CuaPipSessionServiceOptions::new().with_backend(backend.clone()),
    ));
    let harness = Harness::new().await;
    register_cua_pip_session_channel(&harness.server, Arc::clone(&service));
    let channel = harness.channel(CUA_PIP_SESSION);

    let focus_null = json!({
        "kind": "focus-changed",
        "sessionId": null,
        "revision": 2,
        "sourceWindowId": "win-2",
        "sequenceNumber": 7,
        "eventId": "ev-1"
    });
    let focus_some = json!({
        "kind": "focus-changed",
        "sessionId": "s1",
        "revision": 3,
        "sourceWindowId": "win-3"
    });
    for payload in [focus_null, focus_some] {
        let result = channel
            .call("publishFocus", args(vec![payload]))
            .await
            .expect("publish focus");
        assert!(matches!(result, Value::Undefined));
    }

    let lifecycle_events = vec![
        json!({
            "kind": "turn-started",
            "sessionId": "s1",
            "turnId": "turn-1",
            "sequenceNumber": 1,
            "eventId": "ev-2"
        }),
        json!({
            "kind": "turn-completed",
            "sessionId": "s1",
            "turnId": "turn-1",
            "outcome": "completed",
            "toolCallId": "tool-1"
        }),
        json!({
            "kind": "turn-failed",
            "sessionId": "s1",
            "outcome": "failed"
        }),
        json!({
            "kind": "turn-ended",
            "sessionId": "s1"
        }),
        json!({
            "kind": "tool-scheduled",
            "sessionId": "s1",
            "turnId": "turn-1",
            "toolCallId": "tool-2"
        }),
        json!({
            "kind": "tool-started",
            "sessionId": "s1",
            "turnId": "turn-1",
            "toolCallId": "tool-2",
            "sequenceNumber": 9
        }),
        json!({
            "kind": "session-closed",
            "sessionId": "s1",
            "eventId": "ev-end"
        }),
    ];
    for payload in &lifecycle_events {
        let result = channel
            .call("publishLifecycle", args(vec![payload.clone()]))
            .await
            .expect("publish lifecycle");
        assert!(matches!(result, Value::Undefined));
    }

    let published = backend.published();
    assert_eq!(published.len(), 2 + lifecycle_events.len());
    assert!(published[0].is_focus());
    assert_eq!(published[0].kind(), "focus-changed");
    assert_eq!(published[0].session_id(), None);
    assert_eq!(
        published[0],
        PipSessionEvent::FocusChanged {
            session_id: None,
            revision: 2,
            source_window_id: "win-2".to_owned(),
            sequence_number: Some(7),
            event_id: Some("ev-1".to_owned()),
        }
    );
    assert_eq!(published[1].session_id(), Some("s1"));
    assert_eq!(
        published[2],
        PipSessionEvent::TurnStarted {
            session_id: "s1".to_owned(),
            turn_id: "turn-1".to_owned(),
            sequence_number: Some(1),
            event_id: Some("ev-2".to_owned()),
        }
    );
    assert_eq!(
        published[3],
        PipSessionEvent::TurnCompleted {
            session_id: "s1".to_owned(),
            turn_id: Some("turn-1".to_owned()),
            sequence_number: None,
            event_id: None,
            outcome: Some(PipTurnOutcome::Completed),
            tool_call_id: Some("tool-1".to_owned()),
        }
    );
    assert_eq!(published[4].kind(), "turn-failed");
    assert_eq!(published[4].session_id(), Some("s1"));
    assert_eq!(published[5].kind(), "turn-ended");
    assert_eq!(published[6].kind(), "tool-scheduled");
    assert_eq!(published[7].kind(), "tool-started");
    assert_eq!(published[8].kind(), "session-closed");

    // Every published event round-trips through JSON without losing fields.
    for (index, event) in published.iter().enumerate() {
        let json_value = serde_json::to_value(event).expect("serialize event");
        let parsed = PipSessionEvent::from_json(&json_value).expect("reparse event");
        assert_eq!(&parsed, event, "event {index} round trip");
    }
    let focus_none_json = serde_json::to_value(&published[0]).unwrap();
    assert_eq!(focus_none_json["sessionId"], serde_json::Value::Null);

    // Serialization omits absent optional fields.
    let minimal = PipSessionEvent::TurnStarted {
        session_id: "s1".to_owned(),
        turn_id: "t1".to_owned(),
        sequence_number: None,
        event_id: None,
    };
    assert_eq!(
        serde_json::to_value(&minimal).unwrap(),
        json!({ "kind": "turn-started", "sessionId": "s1", "turnId": "t1" })
    );
    assert_eq!(
        serde_json::to_value(PipTurnOutcome::Completed).unwrap(),
        json!("completed")
    );
    assert_eq!(
        serde_json::to_value(PipTurnOutcome::Failed).unwrap(),
        json!("failed")
    );

    // Backend publish failures surface as RPC errors and do not fake success.
    backend.set_failure(Some(ServiceError::named(
        "CuaPublishFailed",
        "pip transport down",
    )));
    let error = channel
        .call(
            "publishFocus",
            args(vec![json!({
                "kind": "focus-changed",
                "sessionId": "s1",
                "revision": 4,
                "sourceWindowId": "win-4"
            })]),
        )
        .await
        .expect_err("publish failure");
    let rpc = rpc_error(&error);
    assert_eq!(rpc.name, "CuaPublishFailed");
    assert_eq!(rpc.message, "pip transport down");
    backend.set_failure(None);

    // Dispose closes the transport exactly once and rejects later publishes.
    let disposed = channel
        .call("dispose", args(vec![]))
        .await
        .expect("dispose");
    assert!(matches!(disposed, Value::Undefined));
    assert!(service.is_disposed());
    assert_eq!(backend.close_calls(), 1);
    channel
        .call("dispose", args(vec![]))
        .await
        .expect("dispose twice");
    assert_eq!(backend.close_calls(), 1);
    let error = channel
        .call(
            "publishLifecycle",
            args(vec![json!({ "kind": "session-closed", "sessionId": "s1" })]),
        )
        .await
        .expect_err("publish after dispose");
    let rpc = rpc_error(&error);
    assert_eq!(rpc.name, "CuaPipSessionDisposed");
    assert_eq!(rpc.message, "Computer Use PiP session service is disposed.");
}
