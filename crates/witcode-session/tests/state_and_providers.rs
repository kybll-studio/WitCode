mod support;

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use serde_json::{json, Value as Json};
use support::*;
use witcode_rpc::Value;
use witcode_session::provider_headers::{
    ProviderRequestAuth, ProviderRuntimeHeadersRequest, ProviderRuntimeHeadersResponder,
    ProviderRuntimeHeadersResponderResponse,
};

#[tokio::test]
async fn set_model_thought_level_and_mode_update_state_and_v4_runtime() {
    let dir = TestDir::new();
    let workspace = dir.join("project");
    let workspace_str = workspace.to_string_lossy().to_string();
    let (bridge, runtime) = with_bridge();
    let env = TestEnv::new(dir.path(), |options| {
        options.v4_bridge = bridge_option(&bridge);
        options.model_catalog = Some(Arc::new(TestCatalog));
    })
    .await;

    let primary = model_selection(MODEL_PRIMARY.0, MODEL_PRIMARY.1, None);
    let created = env
        .call(
            "createSession",
            json!({
                "workspacePath": workspace_str,
                "workspaceIdentity": "ws-state",
                "sessionId": "sess_state_1",
                "model": primary
            }),
        )
        .await
        .expect("createSession");
    let created_at = created["session"]["createdAt"].as_i64().unwrap();
    let updated_at = created["session"]["updatedAt"].as_i64().unwrap();
    assert_eq!(created["runtime"]["stateRevision"], json!(1));
    assert_eq!(created["runtime"]["eventSeq"], json!(1));
    // Thought levels are enabled from the catalog, but no reasoning level is selected yet.
    assert_eq!(created["settings"]["thoughtLevel"]["enabled"], json!(true));
    assert!(created["settings"]["thoughtLevel"].get("current").is_none());
    assert_eq!(
        created["settings"]["thoughtLevel"]["defaultLevel"],
        json!("medium")
    );
    // Without a reasoning level the V4 create config defaults thought to "medium".
    let v4 = runtime_snapshot_json(&runtime, "sess_state_1")
        .await
        .unwrap();
    assert_eq!(v4["config"]["thought"], json!("medium"));
    assert_eq!(
        v4["config"]["modelSelection"],
        json!({ "providerId": "witcode", "modelId": "glm-4.6" })
    );

    let target = json!({
        "workspacePath": workspace_str,
        "workspaceIdentity": "ws-state",
        "sessionId": "sess_state_1"
    });

    // ── setModel validation ────────────────────────────────────────────────
    let error = env
        .call(
            "setModel",
            json!({ "workspacePath": workspace_str, "workspaceIdentity": "ws-state", "sessionId": "sess_state_1" }),
        )
        .await
        .unwrap_err();
    assert_code(&error, "-32602");
    assert_eq!(error.message(), "model is required");
    let error = env
        .call(
            "setModel",
            json!({ "workspacePath": workspace_str, "workspaceIdentity": "ws-state", "sessionId": "sess_state_1", "model": { "providerId": "", "modelId": "x" } }),
        )
        .await
        .unwrap_err();
    assert_code(&error, "-32602");
    assert!(error.message().contains("model"));
    let error = env
        .call("setModel", task_target(&workspace_str, "sess_missing"))
        .await
        .unwrap_err();
    // Missing model is checked before session lookup, so supply a valid model to hit the session check.
    assert_code(&error, "-32602");
    let error = env
        .call(
            "setModel",
            json!({
                "workspacePath": workspace_str,
                "sessionId": "sess_missing",
                "model": primary
            }),
        )
        .await
        .unwrap_err();
    assert_code(&error, "-32004");
    assert_eq!(error.message(), "Session is not active: sess_missing");

    // Stale revision data is surfaced with actual/expected details.
    let error = env
        .call(
            "setModel",
            json!({
                "workspacePath": workspace_str,
                "workspaceIdentity": "ws-state",
                "sessionId": "sess_state_1",
                "model": model_selection(MODEL_PRIMARY.0, MODEL_PRIMARY.1, Some("high")),
                "expectedRevision": 0
            }),
        )
        .await
        .unwrap_err();
    assert_code(&error, "-32009");
    assert_eq!(error.message(), "Session state revision mismatch");
    assert_eq!(
        rpc_data(&error),
        Some(json!({ "actualRevision": 1, "expectedRevision": 0 }))
    );

    // ── setModel success ───────────────────────────────────────────────────
    let high = model_selection(MODEL_PRIMARY.0, MODEL_PRIMARY.1, Some("high"));
    let after_model = env
        .call(
            "setModel",
            json!({
                "workspacePath": workspace_str,
                "workspaceIdentity": "ws-state",
                "sessionId": "sess_state_1",
                "model": high,
                "expectedRevision": 1
            }),
        )
        .await
        .expect("setModel");
    assert_eq!(after_model["session"]["model"], high);
    assert_eq!(after_model["settings"]["model"]["current"], high);
    assert_eq!(
        after_model["settings"]["thoughtLevel"]["current"],
        json!("high")
    );
    assert_eq!(after_model["runtime"]["stateRevision"], json!(2));
    assert_eq!(after_model["runtime"]["eventSeq"], json!(2));
    // Config-only mutations keep updatedAt unchanged.
    assert_eq!(after_model["session"]["createdAt"], json!(created_at));
    assert_eq!(after_model["session"]["updatedAt"], json!(updated_at));
    let v4 = runtime_snapshot_json(&runtime, "sess_state_1")
        .await
        .unwrap();
    assert_eq!(v4["config"]["modelSelection"], high);
    assert_eq!(v4["config"]["thought"], json!("high"));
    assert_eq!(v4["config"]["provider"], json!("witcode"));
    assert_eq!(v4["config"]["model"], json!("glm-4.6"));
    {
        let conn = open_session_db(&env.paths);
        let data: String = conn
            .query_row(
                "select data from session_entry where session_id = ?1 and type = 'runtime/model_selection'",
                ["sess_state_1"],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(
            serde_json::from_str::<Json>(&data).unwrap(),
            json!({ "modelSelection": high })
        );
        let time_updated: i64 = conn
            .query_row(
                "select time_updated from session where id = ?1",
                ["sess_state_1"],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(time_updated, updated_at);
    }

    // Stale revision after the mutation.
    let error = env
        .call(
            "setModel",
            json!({
                "workspacePath": workspace_str,
                "workspaceIdentity": "ws-state",
                "sessionId": "sess_state_1",
                "model": high,
                "expectedRevision": 1
            }),
        )
        .await
        .unwrap_err();
    assert_code(&error, "-32009");
    assert_eq!(
        rpc_data(&error),
        Some(json!({ "actualRevision": 2, "expectedRevision": 1 }))
    );

    // ── setThoughtLevel validation ─────────────────────────────────────────
    for params in [
        json!({ "workspacePath": workspace_str, "workspaceIdentity": "ws-state", "sessionId": "sess_state_1" }),
        json!({ "workspacePath": workspace_str, "workspaceIdentity": "ws-state", "sessionId": "sess_state_1", "thoughtLevel": "   " }),
        json!({ "workspacePath": workspace_str, "workspaceIdentity": "ws-state", "sessionId": "sess_missing" }),
    ] {
        let error = env.call("setThoughtLevel", params).await.unwrap_err();
        assert_code(&error, "-32602");
        assert_eq!(error.message(), "thoughtLevel is required");
    }
    let error = env
        .call(
            "setThoughtLevel",
            json!({
                "workspacePath": workspace_str,
                "workspaceIdentity": "ws-state",
                "sessionId": "sess_state_1",
                "thoughtLevel": 7
            }),
        )
        .await
        .unwrap_err();
    assert_code(&error, "-32602");
    assert_eq!(error.message(), "thoughtLevel must be a string");
    let error = env
        .call(
            "setThoughtLevel",
            json!({
                "workspacePath": workspace_str,
                "workspaceIdentity": "ws-state",
                "sessionId": "sess_state_1",
                "thoughtLevel": "extreme"
            }),
        )
        .await
        .unwrap_err();
    assert_eq!(error.message(), "Unsupported reasoning effort: extreme");
    let error = env
        .call(
            "setThoughtLevel",
            json!({
                "workspacePath": workspace_str,
                "workspaceIdentity": "ws-state",
                "sessionId": "sess_state_1",
                "thoughtLevel": "low",
                "expectedRevision": 1
            }),
        )
        .await
        .unwrap_err();
    assert_code(&error, "-32009");
    assert_eq!(
        rpc_data(&error),
        Some(json!({ "actualRevision": 2, "expectedRevision": 1 }))
    );

    // ── setThoughtLevel success ────────────────────────────────────────────
    let after_thought = env
        .call(
            "setThoughtLevel",
            json!({
                "workspacePath": workspace_str,
                "workspaceIdentity": "ws-state",
                "sessionId": "sess_state_1",
                "thoughtLevel": "low",
                "expectedRevision": 2
            }),
        )
        .await
        .expect("setThoughtLevel");
    let low = model_selection(MODEL_PRIMARY.0, MODEL_PRIMARY.1, Some("low"));
    assert_eq!(after_thought["session"]["model"], low);
    assert_eq!(
        after_thought["settings"]["thoughtLevel"]["current"],
        json!("low")
    );
    assert_eq!(after_thought["runtime"]["stateRevision"], json!(3));
    assert_eq!(after_thought["runtime"]["eventSeq"], json!(3));
    assert_eq!(after_thought["session"]["updatedAt"], json!(updated_at));
    let v4 = runtime_snapshot_json(&runtime, "sess_state_1")
        .await
        .unwrap();
    assert_eq!(v4["config"]["modelSelection"], low);
    assert_eq!(v4["config"]["thought"], json!("low"));

    // Switch to the secondary model (no catalog thought levels).
    let secondary = model_selection(MODEL_SECONDARY.0, MODEL_SECONDARY.1, None);
    let after_secondary = env
        .call(
            "setModel",
            json!({
                "workspacePath": workspace_str,
                "workspaceIdentity": "ws-state",
                "sessionId": "sess_state_1",
                "model": secondary,
                "expectedRevision": 3
            }),
        )
        .await
        .expect("setModel secondary");
    assert_eq!(after_secondary["session"]["model"], secondary);
    assert_eq!(after_secondary["runtime"]["stateRevision"], json!(4));
    assert_eq!(after_secondary["runtime"]["eventSeq"], json!(4));
    assert_eq!(
        after_secondary["settings"]["thoughtLevel"]["enabled"],
        json!(false)
    );
    assert!(after_secondary["settings"]["thoughtLevel"]
        .get("current")
        .is_none());
    assert!(after_secondary["settings"]["thoughtLevel"]
        .get("defaultLevel")
        .is_none());
    assert_eq!(
        after_secondary["settings"]["thoughtLevel"]["available"],
        json!([])
    );
    let v4 = runtime_snapshot_json(&runtime, "sess_state_1")
        .await
        .unwrap();
    assert_eq!(v4["config"]["modelSelection"], secondary);
    assert_eq!(v4["config"]["thought"], json!(""));
    let error = env
        .call(
            "setThoughtLevel",
            json!({
                "workspacePath": workspace_str,
                "workspaceIdentity": "ws-state",
                "sessionId": "sess_state_1",
                "thoughtLevel": "low"
            }),
        )
        .await
        .unwrap_err();
    assert_eq!(error.message(), "Unsupported reasoning effort: low");

    // ── setMode validation + transitions ───────────────────────────────────
    let error = env
        .call(
            "setMode",
            json!({ "workspacePath": workspace_str, "workspaceIdentity": "ws-state", "sessionId": "sess_state_1", "mode": "chaos" }),
        )
        .await
        .unwrap_err();
    assert_code(&error, "-32602");
    assert!(error.message().contains("mode must be one of"));
    let error = env
        .call(
            "setMode",
            json!({ "workspacePath": workspace_str, "workspaceIdentity": "ws-state", "sessionId": "sess_state_1" }),
        )
        .await
        .unwrap_err();
    assert_code(&error, "-32602");
    let error = env
        .call(
            "setMode",
            json!({ "workspacePath": workspace_str, "sessionId": "sess_missing", "mode": "build" }),
        )
        .await
        .unwrap_err();
    assert_code(&error, "-32004");
    assert_eq!(error.message(), "Session is not active: sess_missing");
    let error = env
        .call(
            "setMode",
            json!({ "workspacePath": workspace_str, "workspaceIdentity": "ws-state", "sessionId": "sess_state_1", "mode": "plan", "expectedRevision": 2 }),
        )
        .await
        .unwrap_err();
    assert_code(&error, "-32009");
    assert_eq!(
        rpc_data(&error),
        Some(json!({ "actualRevision": 4, "expectedRevision": 2 }))
    );

    let planned = env
        .call(
            "setMode",
            json!({
                "workspacePath": workspace_str,
                "workspaceIdentity": "ws-state",
                "sessionId": "sess_state_1",
                "mode": "plan",
                "expectedRevision": 4
            }),
        )
        .await
        .expect("setMode plan");
    assert_eq!(planned["session"]["mode"], json!("plan"));
    assert_eq!(planned["projection"]["mode"], json!("plan"));
    assert_eq!(planned["settings"]["mode"], json!({ "current": "plan" }));
    assert_eq!(planned["runtime"]["stateRevision"], json!(5));
    assert_eq!(planned["runtime"]["eventSeq"], json!(5));
    assert_eq!(planned["session"]["updatedAt"], json!(updated_at));
    let v4 = runtime_snapshot_json(&runtime, "sess_state_1")
        .await
        .unwrap();
    assert_eq!(v4["config"]["mode"], json!("plan"));
    assert_eq!(v4["config"]["planEnabled"], json!(true));
    {
        let conn = open_session_db(&env.paths);
        let execution: String = conn
            .query_row(
                "select data from session_entry where session_id = ?1 and type = 'runtime/execution_state'",
                ["sess_state_1"],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(
            serde_json::from_str::<Json>(&execution).unwrap(),
            json!({ "mode": "build", "planEnabled": true })
        );
    }

    let yolo = env
        .call(
            "setMode",
            json!({
                "workspacePath": workspace_str,
                "workspaceIdentity": "ws-state",
                "sessionId": "sess_state_1",
                "mode": "yolo",
                "expectedRevision": 5
            }),
        )
        .await
        .expect("setMode yolo");
    assert_eq!(yolo["session"]["mode"], json!("yolo"));
    assert_eq!(yolo["runtime"]["stateRevision"], json!(6));
    assert_eq!(yolo["runtime"]["eventSeq"], json!(6));
    let v4 = runtime_snapshot_json(&runtime, "sess_state_1")
        .await
        .unwrap();
    assert_eq!(v4["config"]["mode"], json!("yolo"));
    assert_eq!(v4["config"]["planEnabled"], json!(false));
    {
        let conn = open_session_db(&env.paths);
        let execution: String = conn
            .query_row(
                "select data from session_entry where session_id = ?1 and type = 'runtime/execution_state'",
                ["sess_state_1"],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(
            serde_json::from_str::<Json>(&execution).unwrap(),
            json!({ "mode": "yolo", "planEnabled": false })
        );
        let permission: String = conn
            .query_row(
                "select permission from session where id = ?1",
                ["sess_state_1"],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(
            serde_json::from_str::<Json>(&permission).unwrap(),
            json!({ "mode": "yolo" })
        );
    }

    // `auto` is legal for the host service; it is not a V4 switchable mode so the
    // V4 runtime keeps its previous collaboration mode.
    let auto = env
        .call(
            "setMode",
            json!({
                "workspacePath": workspace_str,
                "workspaceIdentity": "ws-state",
                "sessionId": "sess_state_1",
                "mode": "auto",
                "expectedRevision": 6
            }),
        )
        .await
        .expect("setMode auto");
    assert_eq!(auto["session"]["mode"], json!("auto"));
    assert_eq!(auto["settings"]["mode"], json!({ "current": "auto" }));
    assert_eq!(auto["runtime"]["stateRevision"], json!(7));
    assert_eq!(auto["runtime"]["eventSeq"], json!(7));
    let v4 = runtime_snapshot_json(&runtime, "sess_state_1")
        .await
        .unwrap();
    assert_eq!(v4["config"]["mode"], json!("yolo"));
    {
        let conn = open_session_db(&env.paths);
        let execution: String = conn
            .query_row(
                "select data from session_entry where session_id = ?1 and type = 'runtime/execution_state'",
                ["sess_state_1"],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(
            serde_json::from_str::<Json>(&execution).unwrap(),
            json!({ "mode": "auto", "planEnabled": false })
        );
    }

    // Every mutation appended a persisted session.updated event with its reason.
    let events = env
        .call("readSessionEvents", target)
        .await
        .expect("readSessionEvents");
    let events = events.as_array().unwrap();
    let summary: Vec<(i64, &str, Option<&str>)> = events
        .iter()
        .map(|event| {
            (
                event["seq"].as_i64().unwrap(),
                event["type"].as_str().unwrap(),
                event["payload"]["reason"].as_str(),
            )
        })
        .collect();
    assert_eq!(
        summary,
        vec![
            (1, "session.created", None),
            (2, "session.updated", Some("model_changed")),
            (3, "session.updated", Some("thought_level_changed")),
            (4, "session.updated", Some("model_changed")),
            (5, "session.updated", Some("mode_changed")),
            (6, "session.updated", Some("mode_changed")),
            (7, "session.updated", Some("mode_changed")),
        ]
    );
    assert_eq!(
        events[4]["payload"],
        json!({ "reason": "mode_changed", "mode": "plan" })
    );
    assert_eq!(
        events[6]["payload"],
        json!({ "reason": "mode_changed", "mode": "auto" })
    );
    assert_eq!(
        events[2]["payload"],
        json!({ "reason": "thought_level_changed", "thoughtLevel": "low" })
    );
    assert_eq!(
        events[3]["payload"],
        json!({ "reason": "model_changed", "model": secondary })
    );

    // ReadSession messageLimit only trims messages; state fields remain.
    let limited = env
        .call(
            "readSession",
            json!({
                "workspacePath": workspace_str,
                "workspaceIdentity": "ws-state",
                "sessionId": "sess_state_1",
                "messageLimit": 1
            }),
        )
        .await
        .unwrap();
    assert_eq!(limited["messages"], json!([]));
    assert_eq!(limited["session"]["mode"], json!("auto"));
}

#[tokio::test]
async fn set_thought_level_requires_a_selected_model() {
    let dir = TestDir::new();
    let workspace = dir.join("project");
    let workspace_str = workspace.to_string_lossy().to_string();
    let env = TestEnv::new(dir.path(), |options| {
        options.model_catalog = Some(Arc::new(TestCatalog));
    })
    .await;
    env.call(
        "createSession",
        json!({
            "workspacePath": workspace_str,
            "sessionId": "sess_no_model",
            "mode": "build"
        }),
    )
    .await
    .expect("createSession without model");
    let error = env
        .call(
            "setThoughtLevel",
            json!({
                "workspacePath": workspace_str,
                "sessionId": "sess_no_model",
                "thoughtLevel": "high"
            }),
        )
        .await
        .unwrap_err();
    assert_eq!(
        error.message(),
        "Select a model before choosing reasoning effort"
    );
}

// ── respondProviderRuntimeHeaders ───────────────────────────────────────────

fn respond_params(workspace: &str, session_id: &str, request_id: &str, response: Json) -> Json {
    json!({
        "workspacePath": workspace,
        "sessionId": session_id,
        "requestId": request_id,
        "response": response
    })
}

#[tokio::test]
async fn respond_provider_runtime_headers_without_responder_returns_explicit_errors() {
    let dir = TestDir::new();
    let workspace = dir.join("provider-ws");
    let workspace_str = workspace.to_string_lossy().to_string();
    let env = TestEnv::new(dir.path(), |_| {}).await;

    env.service
        .register_provider_runtime_headers_request(ProviderRuntimeHeadersRequest::new(
            &workspace_str,
            "sess_provider",
            "req_1",
            true,
        ));
    env.service
        .register_provider_runtime_headers_request(ProviderRuntimeHeadersRequest::new(
            &workspace_str,
            "sess_provider",
            "req_no_interaction",
            false,
        ));

    // Unknown request is reported before any responder access.
    let error = env
        .call(
            "respondProviderRuntimeHeaders",
            respond_params(
                &workspace_str,
                "sess_provider",
                "req_unknown",
                json!({ "headersApplied": false }),
            ),
        )
        .await
        .unwrap_err();
    assert_eq!(
        error.message(),
        "WitCode provider runtime headers request not found: req_unknown"
    );

    // Request that does not require interaction is rejected explicitly.
    let error = env
        .call(
            "respondProviderRuntimeHeaders",
            respond_params(
                &workspace_str,
                "sess_provider",
                "req_no_interaction",
                json!({ "headersApplied": true }),
            ),
        )
        .await
        .unwrap_err();
    assert_eq!(
        error.message(),
        "Provider runtime headers request does not require interaction"
    );

    // Without an injected responder the service never fakes success.
    let error = env
        .call(
            "respondProviderRuntimeHeaders",
            respond_params(
                &workspace_str,
                "sess_provider",
                "req_1",
                json!({ "headersApplied": false, "errorMessage": "denied" }),
            ),
        )
        .await
        .unwrap_err();
    assert_eq!(
        error.message(),
        "Provider runtime headers responder is not configured"
    );
    // The pending request is still pending (not falsely consumed); same error again.
    let error = env
        .call(
            "respondProviderRuntimeHeaders",
            respond_params(
                &workspace_str,
                "sess_provider",
                "req_1",
                json!({ "headersApplied": true }),
            ),
        )
        .await
        .unwrap_err();
    assert_eq!(
        error.message(),
        "Provider runtime headers responder is not configured"
    );

    // Parameter shapes are validated before delivery.
    for (params, needle) in [
        (
            json!({
                "workspacePath": workspace_str,
                "sessionId": "sess_provider",
                "response": { "headersApplied": true }
            }),
            "requestId must be a non-empty string",
        ),
        (
            json!({
                "workspacePath": workspace_str,
                "sessionId": "sess_provider",
                "requestId": "req_1",
                "response": "nope"
            }),
            "response must be an object",
        ),
        (
            respond_params(&workspace_str, "sess_provider", "req_1", json!({})),
            "response.headersApplied must be a boolean",
        ),
        (
            respond_params(
                &workspace_str,
                "sess_provider",
                "req_1",
                json!({ "headersApplied": false, "runtimeProviderHeaders": { "x": 1 } }),
            ),
            "response.runtimeProviderHeaders values must be strings",
        ),
        (
            respond_params(
                &workspace_str,
                "sess_provider",
                "req_1",
                json!({ "headersApplied": true, "errorMessage": 3 }),
            ),
            "response.errorMessage must be a string",
        ),
    ] {
        let error = env
            .call("respondProviderRuntimeHeaders", params)
            .await
            .unwrap_err();
        assert_code(&error, "-32602");
        assert!(
            error.message().contains(needle),
            "expected `{needle}` in `{}`",
            error.message()
        );
    }
}

#[tokio::test]
async fn respond_provider_runtime_headers_delivers_resolved_auth_or_not_applied() {
    let dir = TestDir::new();
    let workspace = dir.join("provider-ws");
    let workspace_str = workspace.to_string_lossy().to_string();
    let responder = Arc::new(MockResponder::new());
    let env = TestEnv::new(dir.path(), |options| {
        options.provider_runtime_headers_responder =
            Some(Arc::clone(&responder) as Arc<dyn ProviderRuntimeHeadersResponder>);
    })
    .await;

    let register = |request_id: &str, interaction_required: bool| {
        env.service
            .register_provider_runtime_headers_request(ProviderRuntimeHeadersRequest::new(
                &workspace_str,
                "sess_provider",
                request_id,
                interaction_required,
            ));
    };

    // headersApplied = false forwards the UI error message as NotApplied.
    register("req_cancel", true);
    let result = env
        .call_raw(
            "respondProviderRuntimeHeaders",
            respond_params(
                &workspace_str,
                "sess_provider",
                "req_cancel",
                json!({ "headersApplied": false, "errorMessage": "user cancelled" }),
            ),
        )
        .await
        .expect("headersApplied false");
    assert!(matches!(result, Value::Undefined));
    assert_eq!(
        responder.recorded_responses(),
        vec![ProviderRuntimeHeadersResponderResponse::NotApplied {
            error_message: Some("user cancelled".to_string())
        }]
    );
    assert_eq!(responder.recorded_requests()[0].request_id, "req_cancel");
    assert_eq!(responder.recorded_requests()[0].session_id, "sess_provider");
    assert_eq!(
        responder.recorded_requests()[0].workspace_key,
        workspace_str
    );
    // The request is consumed once delivered.
    let error = env
        .call(
            "respondProviderRuntimeHeaders",
            respond_params(
                &workspace_str,
                "sess_provider",
                "req_cancel",
                json!({ "headersApplied": false }),
            ),
        )
        .await
        .unwrap_err();
    assert_eq!(
        error.message(),
        "WitCode provider runtime headers request not found: req_cancel"
    );

    // headersApplied = true without account auth -> NotApplied "Provider request auth is missing".
    register("req_missing_auth", true);
    env.call_raw(
        "respondProviderRuntimeHeaders",
        respond_params(
            &workspace_str,
            "sess_provider",
            "req_missing_auth",
            json!({
                "headersApplied": true,
                "runtimeProviderHeaders": { "x-runtime": "must-not-be-used" }
            }),
        ),
    )
    .await
    .expect("missing auth is delivered as NotApplied");
    assert_eq!(
        responder.recorded_responses().last().cloned(),
        Some(ProviderRuntimeHeadersResponderResponse::NotApplied {
            error_message: Some("Provider request auth is missing".to_string())
        })
    );

    // Resolved account auth is delivered as Applied. UI runtimeProviderHeaders are
    // discarded by the request-verification allowlist placeholder; only resolver
    // headers survive (empty header values are dropped).
    let mut resolver_headers = BTreeMap::new();
    resolver_headers.insert("x-account".to_string(), "account-token".to_string());
    resolver_headers.insert("x-empty".to_string(), String::new());
    responder.set_auth(Ok(Some(ProviderRequestAuth {
        api_key: Some("sk-test-key".to_string()),
        api_key_id: Some("key-1".to_string()),
        account_scope: Some("account-scope-1".to_string()),
        headers: resolver_headers,
    })));
    register("req_applied", true);
    let result = env
        .call_raw(
            "respondProviderRuntimeHeaders",
            respond_params(
                &workspace_str,
                "sess_provider",
                "req_applied",
                json!({
                    "headersApplied": true,
                    "runtimeProviderHeaders": {
                        "x-runtime": "ignored",
                        "x-empty-runtime": ""
                    }
                }),
            ),
        )
        .await
        .expect("headersApplied true with auth");
    assert!(matches!(result, Value::Undefined));
    let last = responder
        .recorded_responses()
        .last()
        .cloned()
        .expect("recorded response");
    match last {
        ProviderRuntimeHeadersResponderResponse::Applied { request_auth } => {
            assert_eq!(request_auth.api_key.as_deref(), Some("sk-test-key"));
            assert_eq!(request_auth.api_key_id.as_deref(), Some("key-1"));
            assert_eq!(
                request_auth.account_scope.as_deref(),
                Some("account-scope-1")
            );
            let mut expected_headers = BTreeMap::new();
            expected_headers.insert("x-account".to_string(), "account-token".to_string());
            assert_eq!(request_auth.headers, expected_headers);
            assert!(request_auth.has_material());
        }
        other => panic!("expected Applied response, got {other:?}"),
    }

    // Auth resolver errors are delivered as NotApplied with the resolver message.
    responder.set_auth(Err("resolver unavailable".to_string()));
    register("req_resolver_err", true);
    env.call_raw(
        "respondProviderRuntimeHeaders",
        respond_params(
            &workspace_str,
            "sess_provider",
            "req_resolver_err",
            json!({ "headersApplied": true }),
        ),
    )
    .await
    .expect("resolver error delivered");
    assert_eq!(
        responder.recorded_responses().last().cloned(),
        Some(ProviderRuntimeHeadersResponderResponse::NotApplied {
            error_message: Some("resolver unavailable".to_string())
        })
    );

    // Delivery failures surface as RPC errors and do not leave the request pending.
    responder.set_auth(Ok(None));
    responder.set_delivery_error(Some("transport closed"));
    register("req_delivery_err", true);
    let error = env
        .call(
            "respondProviderRuntimeHeaders",
            respond_params(
                &workspace_str,
                "sess_provider",
                "req_delivery_err",
                json!({ "headersApplied": false, "errorMessage": "denied" }),
            ),
        )
        .await
        .unwrap_err();
    assert_eq!(
        error.message(),
        "Provider runtime headers response failed: transport closed"
    );
    let error = env
        .call(
            "respondProviderRuntimeHeaders",
            respond_params(
                &workspace_str,
                "sess_provider",
                "req_delivery_err",
                json!({ "headersApplied": false }),
            ),
        )
        .await
        .unwrap_err();
    assert_eq!(
        error.message(),
        "WitCode provider runtime headers request not found: req_delivery_err"
    );
    responder.set_delivery_error(None);

    // A concurrent response for the same request while account auth resolution
    // is still in flight is rejected as "already pending".
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    responder.set_gate(Arc::clone(&entered), Arc::clone(&release));
    register("req_concurrent", true);
    let channel = env.channel();
    let pending_params = respond_params(
        &workspace_str,
        "sess_provider",
        "req_concurrent",
        json!({ "headersApplied": true }),
    );
    let first = tokio::spawn(async move {
        channel
            .call("respondProviderRuntimeHeaders", args(vec![pending_params]))
            .await
    });
    tokio::time::timeout(Duration::from_secs(2), entered.notified())
        .await
        .expect("resolve_account_request_auth entered");
    let error = env
        .call(
            "respondProviderRuntimeHeaders",
            respond_params(
                &workspace_str,
                "sess_provider",
                "req_concurrent",
                json!({ "headersApplied": false }),
            ),
        )
        .await
        .unwrap_err();
    assert_eq!(
        error.message(),
        "WitCode provider runtime headers response already pending: req_concurrent"
    );
    release.notify_one();
    let first_result = tokio::time::timeout(Duration::from_secs(2), first)
        .await
        .expect("first response completes")
        .expect("join")
        .expect("first response succeeds");
    assert!(matches!(first_result, Value::Undefined));
    // Once delivered the pending entry is gone.
    let error = env
        .call(
            "respondProviderRuntimeHeaders",
            respond_params(
                &workspace_str,
                "sess_provider",
                "req_concurrent",
                json!({ "headersApplied": false }),
            ),
        )
        .await
        .unwrap_err();
    assert_eq!(
        error.message(),
        "WitCode provider runtime headers request not found: req_concurrent"
    );
}
