//! Real-socket tests proving `witcode-client-services` default clients read and
//! apply the persisted `httpProxy` / `httpProxyNoProxy` / `httpProxyCaCertPath`
//! settings, and fail closed on invalid proxy configuration.

mod common;

use common::{MockRequest, MockResponse, MockServer, TempDir};
use serde_json::{json, Value as Json};
use witcode_client_services::{ClientScenesService, ClientScenesServiceOptions};
use witcode_storage::paths::WitcodePaths;

fn write_setting(paths: &WitcodePaths, value: Json) {
    let path = paths.setting_file();
    std::fs::create_dir_all(path.parent().expect("setting parent")).unwrap();
    std::fs::write(&path, serde_json::to_vec(&value).unwrap()).unwrap();
}

fn scenes_service(temp: &TempDir, origin: &str, settings: Json) -> ClientScenesService {
    let paths = WitcodePaths::with_base_dir(temp.path());
    write_setting(&paths, settings);
    ClientScenesService::new(ClientScenesServiceOptions::new(paths).with_endpoint_origin(origin))
}

#[tokio::test]
async fn client_scenes_applies_persisted_proxy_no_proxy_and_fails_closed() {
    let proxy = MockServer::start(|_request: &MockRequest| {
        MockResponse::json(200, json!({"code": 0, "data": {"source": "proxy"}}))
    })
    .await;
    let origin = MockServer::start(|_request: &MockRequest| {
        MockResponse::json(200, json!({"code": 0, "data": {"source": "origin"}}))
    })
    .await;
    let remote_origin = "http://origin.example.test";

    // 1. Persisted httpProxy routes the default client through the proxy using
    //    an absolute-form request URI for the remote origin.
    let proxied = scenes_service(
        &TempDir::new("proxy-set"),
        remote_origin,
        json!({"httpProxy": proxy.base_url}),
    );
    let response = proxied.list().await.expect("proxied list");
    assert_eq!(response["data"]["source"], "proxy");
    let proxy_requests = proxy.requests();
    assert_eq!(proxy_requests.len(), 1);
    assert_eq!(proxy_requests[0].method, "GET");
    assert_eq!(
        proxy_requests[0].target,
        "http://origin.example.test/api/v1/client/scenes"
    );
    assert_eq!(origin.request_count(), 0);

    // 2. httpProxyNoProxy bypasses the proxy and talks to the origin directly.
    let direct = scenes_service(
        &TempDir::new("no-proxy-set"),
        &origin.base_url,
        json!({
            "httpProxy": proxy.base_url,
            "httpProxyNoProxy": "127.0.0.1, localhost",
        }),
    );
    let response = direct.list().await.expect("direct list");
    assert_eq!(response["data"]["source"], "origin");
    let origin_requests = origin.requests();
    assert_eq!(origin_requests.len(), 1);
    assert_eq!(origin_requests[0].path(), "/api/v1/client/scenes");
    assert_eq!(proxy.request_count(), 1);

    // 3. Invalid proxy URL: constructor stays infallible but the request fails
    //    with a clear ProxyConfigError and never silently connects directly.
    let invalid_proxy = scenes_service(
        &TempDir::new("invalid-proxy-set"),
        &origin.base_url,
        json!({"httpProxy": "ftp://127.0.0.1:21"}),
    );
    let error = invalid_proxy
        .list()
        .await
        .expect_err("invalid proxy must fail closed");
    assert_eq!(error.name, "ProxyConfigError");
    assert!(error.message.contains("httpProxy"), "{}", error.message);
    assert_eq!(origin.request_count(), 1);
    assert_eq!(proxy.request_count(), 1);

    // 4. Missing CA certificate file also fails closed with a clear error.
    let missing_ca = TempDir::new("missing-ca");
    let missing_ca_path = missing_ca.path().join("missing-ca.pem");
    let invalid_ca = scenes_service(
        &TempDir::new("invalid-ca-set"),
        &origin.base_url,
        json!({
            "httpProxy": proxy.base_url,
            "httpProxyCaCertPath": missing_ca_path.to_string_lossy(),
        }),
    );
    let error = invalid_ca
        .list()
        .await
        .expect_err("missing CA must fail closed");
    assert_eq!(error.name, "ProxyConfigError");
    assert!(
        error.message.contains("httpProxyCaCertPath"),
        "{}",
        error.message
    );
    assert_eq!(origin.request_count(), 1);
    assert_eq!(proxy.request_count(), 1);
}
