mod common;

use std::sync::Arc;
use std::time::Duration;

use common::{args, rpc_error, to_json, Harness, MockRequest, MockResponse, MockServer, TempDir};
use serde_json::{json, Value as Json};
use witcode_client_services::client_scenes::{
    ClientScenesChannel, ClientScenesService, ClientScenesServiceOptions,
};
use witcode_client_services::register_client_scenes_channel;
use witcode_rpc::{ServerChannel, Value};
use witcode_shared::channels::service_channels::CLIENT_SCENES;

fn build_service(temp: &TempDir, base_url: &str) -> Arc<ClientScenesService> {
    Arc::new(ClientScenesService::new(
        ClientScenesServiceOptions::new(witcode_storage::paths::WitcodePaths::with_base_dir(
            temp.path(),
        ))
        .with_endpoint_origin(base_url)
        .with_request_timeout(Duration::from_secs(2)),
    ))
}

#[tokio::test]
async fn list_returns_parsed_scene_payload() {
    let temp = TempDir::new("client-scenes-ok");
    let payload: Json = json!({
        "code": 0,
        "data": {
            "scenes": [
                { "id": "scene-1", "title": "Build a feature", "category": "coding" },
                { "id": "scene-2", "title": "Debug an issue", "category": "coding" }
            ],
            "total": 2
        }
    });
    let payload_for_server = payload.clone();
    let server =
        MockServer::start(move |_request| MockResponse::json(200, payload_for_server.clone()))
            .await;
    let harness = Harness::new().await;
    register_client_scenes_channel(&harness.server, build_service(&temp, &server.base_url));
    let channel = harness.channel(CLIENT_SCENES);

    let result = to_json(&channel.call("list", args(vec![])).await.expect("list"));
    assert_eq!(result, payload);
    let requests = server.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].method, "GET");
    assert_eq!(requests[0].path(), "/api/v1/client/scenes");
    assert_eq!(requests[0].header("accept"), Some("application/json"));
}

#[tokio::test]
async fn list_maps_non_success_envelopes_and_http_errors() {
    let temp = TempDir::new("client-scenes-errors");
    let response = Arc::new(std::sync::Mutex::new(0usize));
    let response_for_server = Arc::clone(&response);
    let server = MockServer::start(move |_request: &MockRequest| {
        let mut index = response_for_server.lock().unwrap();
        let current = *index;
        *index += 1;
        match current {
            0 => MockResponse::text(500, r#"{"msg":"server busy"}"#)
                .with_header("x-request-id", "req-9"),
            1 => MockResponse::text(200, "not-json-at-all"),
            2 => MockResponse::text(404, "missing scene"),
            3 => MockResponse::text(502, "   "),
            4 => MockResponse::json(200, json!({ "code": 0, "data": { "scenes": [] } })),
            _ => MockResponse::text(500, ""),
        }
    })
    .await;
    let harness = Harness::new().await;
    register_client_scenes_channel(&harness.server, build_service(&temp, &server.base_url));
    let channel = harness.channel(CLIENT_SCENES);

    let error = channel.call("list", args(vec![])).await.expect_err("500");
    let rpc = rpc_error(&error);
    assert_eq!(rpc.name, "ApiError");
    assert_eq!(rpc.message, "server busy");
    assert_eq!(rpc.status, Some(Value::Int(500)));
    let details = rpc.details.as_ref().expect("diagnostic headers");
    assert_eq!(
        details.get("x-request-id").and_then(Value::as_str),
        Some("req-9")
    );

    let error = channel
        .call("list", args(vec![]))
        .await
        .expect_err("invalid json");
    let rpc = rpc_error(&error);
    assert_eq!(rpc.name, "ApiError");
    assert_eq!(rpc.status, Some(Value::Int(200)));
    assert!(!rpc.message.is_empty());

    let error = channel.call("list", args(vec![])).await.expect_err("404");
    let rpc = rpc_error(&error);
    assert_eq!(rpc.name, "ApiError");
    assert_eq!(rpc.message, "missing scene");
    assert_eq!(rpc.status, Some(Value::Int(404)));

    let error = channel
        .call("list", args(vec![]))
        .await
        .expect_err("502 empty");
    assert_eq!(rpc_error(&error).message, "HTTP 502");

    // Upstream readApiJson does not validate `code`; the payload is passed through.
    let result = to_json(
        &channel
            .call("list", args(vec![]))
            .await
            .expect("envelope passes"),
    );
    assert_eq!(result, json!({ "code": 0, "data": { "scenes": [] } }));

    let error = channel
        .call("list", args(vec![]))
        .await
        .expect_err("500 empty");
    assert_eq!(rpc_error(&error).message, "HTTP 500");

    // Direct service error carries the structured ServiceError fields.
    let service = build_service(&temp, &server.base_url);
    let direct = service.list().await.expect_err("direct service error");
    assert_eq!(direct.name, "ApiError");
    assert_eq!(direct.message, "HTTP 500");
    assert_eq!(direct.status, Some(500));
    assert_eq!(server.request_count(), 7);
}

#[tokio::test]
async fn channel_reports_unknown_method_and_event() {
    let temp = TempDir::new("client-scenes-unknown");
    let server = MockServer::start(|_request| MockResponse::text(500, "unreachable")).await;
    let harness = Harness::new().await;
    let service = build_service(&temp, &server.base_url);
    register_client_scenes_channel(&harness.server, Arc::clone(&service));
    let channel = harness.channel(CLIENT_SCENES);

    let error = channel
        .call("getScene", args(vec![json!("scene-1")]))
        .await
        .expect_err("unknown method");
    assert_eq!(rpc_error(&error).message, "Method not found: getScene");

    let direct = ClientScenesChannel::new(service);
    let error = ServerChannel::<String>::listen(
        &direct,
        Arc::new("ctx".to_owned()),
        "onSceneChanged",
        args(vec![]),
        Arc::new(|_| {}),
    )
    .err()
    .expect("unknown event must be rejected");
    assert_eq!(rpc_error(&error).message, "Event not found: onSceneChanged");
    assert_eq!(server.request_count(), 0);
}
