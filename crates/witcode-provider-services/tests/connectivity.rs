mod support;

use std::sync::Arc;
use std::time::Duration;

use serde_json::json;
use support::{
    anthropic_sse_success, args, build_services, find_provider, request_json_body, spawn_mock_http,
    test_paths, to_json, Harness, MockHttpResponse, TempDir,
};
use witcode_provider_services::channels::register_provider_settings_channel;
use witcode_provider_services::ProviderRuntime;
use witcode_provider_services::{ProviderSettingsChannel, ProviderSettingsService};
use witcode_rpc::Channel;

const FAKE_API_KEY: &str = "test-key-not-real";

struct ProbeSetup {
    _dir: TempDir,
    _harness: Harness,
    channel: Channel,
    provider_id: String,
}

async fn setup_executable_provider(mock_base_url: &str) -> ProbeSetup {
    let dir = TempDir::new("connectivity");
    let paths = test_paths(dir.path());
    let services = build_services(paths.clone());
    let harness = Harness::new(Duration::from_millis(500)).await;
    register_provider_settings_channel(&harness.server, Arc::clone(&services.provider_settings));
    let channel = harness
        .client
        .get_channel(ProviderSettingsChannel::channel_name());

    let created = to_json(
        &channel
            .call(
                "createPersonalProvider",
                args(vec![json!({ "providerName": "Probe Lab" })]),
            )
            .await
            .expect("create provider"),
    );
    let provider_id = created["providerId"]
        .as_str()
        .expect("providerId")
        .to_string();
    channel
        .call(
            "savePersonalProviderOverlay",
            args(vec![
                json!(provider_id),
                json!({
                    "api": {
                        "type": "anthropic-messages",
                        "baseUrl": mock_base_url
                    },
                    "access": {
                        "type": "api-key",
                        "apiKey": FAKE_API_KEY
                    }
                }),
            ]),
        )
        .await
        .expect("save provider overlay");
    let view = to_json(
        &channel
            .call(
                "addPersonalModel",
                args(vec![
                    json!(provider_id),
                    json!("probe-model"),
                    json!({}),
                    json!(true),
                ]),
            )
            .await
            .expect("add probe model"),
    );
    let provider = find_provider(&view, &provider_id);
    assert_eq!(provider["executable"], true);
    assert_eq!(provider["issues"], json!([]));
    assert_eq!(
        support::find_model(provider, "probe-model")["executable"],
        true
    );

    ProbeSetup {
        _dir: dir,
        _harness: harness,
        channel,
        provider_id,
    }
}

#[tokio::test]
async fn connectivity_probe_sends_real_streaming_request_and_reports_success() {
    let (base_url, captured) = spawn_mock_http(MockHttpResponse {
        status: 200,
        content_type: "text/event-stream".to_string(),
        body: anthropic_sse_success("probe-model"),
    })
    .await;
    let setup = setup_executable_provider(&base_url).await;

    let result = to_json(
        &setup
            .channel
            .call(
                "testModelConnectivity",
                args(vec![json!({
                    "workspacePath": "C:\\tmp\\probe-workspace",
                    "workspaceIdentity": "probe",
                    "providerId": setup.provider_id,
                    "modelId": "probe-model"
                })]),
            )
            .await
            .expect("testModelConnectivity"),
    );
    assert_eq!(result, json!({ "success": true }));

    let raw_request = captured
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .clone()
        .expect("mock server captured request");
    let lower = raw_request.to_ascii_lowercase();
    assert!(
        lower.starts_with("post /v1/messages http/1.1"),
        "unexpected request line: {}",
        raw_request.lines().next().unwrap_or_default()
    );
    assert!(
        lower.contains("x-api-key: test-key-not-real"),
        "missing fake api key header: {raw_request}"
    );
    assert!(
        lower.contains("authorization: bearer test-key-not-real"),
        "missing authorization header: {raw_request}"
    );
    assert!(
        lower.contains("anthropic-version: 2023-06-01"),
        "missing anthropic-version header: {raw_request}"
    );

    let body = request_json_body(&raw_request);
    assert_eq!(body["model"], "probe-model");
    assert_eq!(body["stream"], true);
    assert_eq!(body["max_tokens"], 512);
    assert!(body["system"].is_array());
    let serialized = body.to_string();
    assert!(serialized.contains("You are WitCode connectivity probe."));
    assert!(serialized.contains("\"hi\""));
    let messages = body["messages"].as_array().expect("messages");
    assert_eq!(messages.last().unwrap()["role"], "user");

    // Eligibility failures are reported with explicit error codes.
    let unknown_provider = to_json(
        &setup
            .channel
            .call(
                "testModelConnectivity",
                args(vec![json!({
                    "providerId": "ghost-provider",
                    "modelId": "probe-model"
                })]),
            )
            .await
            .expect("unknown provider probe"),
    );
    assert_eq!(
        unknown_provider,
        json!({
            "success": false,
            "error": {
                "code": "provider-unavailable",
                "message": "This provider is currently unavailable for connectivity testing."
            }
        })
    );

    let unknown_model = to_json(
        &setup
            .channel
            .call(
                "testModelConnectivity",
                args(vec![json!({
                    "providerId": setup.provider_id,
                    "modelId": "ghost-model"
                })]),
            )
            .await
            .expect("unknown model probe"),
    );
    assert_eq!(
        unknown_model,
        json!({
            "success": false,
            "error": {
                "code": "model-unavailable",
                "message": "This model is currently unavailable for connectivity testing."
            }
        })
    );

    // Disabling the model makes it unavailable without any network call.
    setup
        .channel
        .call(
            "setPersonalModelEnabled",
            args(vec![
                json!(setup.provider_id),
                json!("probe-model"),
                json!(false),
            ]),
        )
        .await
        .expect("disable probe model");
    let disabled = to_json(
        &setup
            .channel
            .call(
                "testModelConnectivity",
                args(vec![json!({
                    "providerId": setup.provider_id,
                    "modelId": "probe-model"
                })]),
            )
            .await
            .expect("disabled probe"),
    );
    assert_eq!(disabled["success"], false);
    assert_eq!(disabled["error"]["code"], "model-unavailable");

    // Missing required input fields are argument errors.
    let error = setup
        .channel
        .call(
            "testModelConnectivity",
            args(vec![json!({ "providerId": "p" })]),
        )
        .await
        .unwrap_err();
    assert_eq!(error.to_string(), "Missing argument: modelId");
}

#[tokio::test]
async fn connectivity_probe_reports_http_failure_without_fake_success() {
    let (base_url, captured) = spawn_mock_http(MockHttpResponse {
        status: 401,
        content_type: "application/json".to_string(),
        body: json!({
            "error": {
                "type": "authentication_error",
                "message": "invalid x-api-key"
            }
        })
        .to_string(),
    })
    .await;
    let setup = setup_executable_provider(&base_url).await;

    let result = to_json(
        &setup
            .channel
            .call(
                "testModelConnectivity",
                args(vec![json!({
                    "providerId": setup.provider_id,
                    "modelId": "probe-model"
                })]),
            )
            .await
            .expect("testModelConnectivity"),
    );
    assert_eq!(result["success"], false);
    assert!(result["error"].get("code").is_none());
    let message = result["error"]["message"].as_str().expect("error message");
    assert!(!message.is_empty(), "error message must not be empty");
    assert!(
        captured.lock().unwrap().is_some(),
        "mock server should have received the request"
    );
}

#[tokio::test]
async fn connectivity_probe_reports_stream_error_without_fake_success() {
    let (base_url, captured) = spawn_mock_http(MockHttpResponse {
        status: 200,
        content_type: "text/event-stream".to_string(),
        body: "event: error\ndata: {\"type\":\"error\",\"error\":{\"type\":\"overloaded_error\",\"message\":\"Overloaded\"}}\n\n"
            .to_string(),
    })
    .await;
    let setup = setup_executable_provider(&base_url).await;

    let result = to_json(
        &setup
            .channel
            .call(
                "testModelConnectivity",
                args(vec![json!({
                    "providerId": setup.provider_id,
                    "modelId": "probe-model"
                })]),
            )
            .await
            .expect("testModelConnectivity"),
    );
    assert_eq!(result["success"], false);
    assert!(result["error"].get("code").is_none());
    let message = result["error"]["message"].as_str().expect("error message");
    assert!(
        message.contains("Overloaded"),
        "unexpected stream error message: {message}"
    );
    assert!(captured.lock().unwrap().is_some());
}

// Keep the runtime import exercised for the helper constructor path used by
// consumers that build the service from paths.
#[test]
fn service_from_paths_constructs() {
    let dir = TempDir::new("connectivity-ctor");
    let service =
        ProviderSettingsService::from_paths(test_paths(dir.path())).expect("from_paths service");
    let runtime: Arc<ProviderRuntime> = Arc::clone(service.runtime());
    assert!(runtime.current_snapshot().is_none());
}
