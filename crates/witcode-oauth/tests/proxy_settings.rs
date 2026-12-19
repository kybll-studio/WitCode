//! Real-socket tests proving `witcode-oauth` services read persisted proxy
//! settings, honor `httpProxyNoProxy`, and fail closed on invalid config.

mod support;

use serde_json::{json, Value as Json};
use support::{paths_with_env, MockRequest, MockResponse, MockServer, TempDir, TestClock};
use witcode_oauth::{OAuthService, OAuthServiceOptions};

fn write_setting(root: &std::path::Path, value: Json) {
    let dir = root.join(".witcode").join("v2");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("setting.json"),
        serde_json::to_vec(&value).unwrap(),
    )
    .unwrap();
}

fn init_response() -> MockResponse {
    MockResponse::json(
        200,
        json!({
            "code": 0,
            "data": {
                "flow_id": "proxy-flow",
                "authorize_url": "https://witcode.example/login?state=state-proxy-1",
                "expires_at": 1_800_000_600,
                "poll_interval_sec": 1
            }
        }),
    )
}

#[tokio::test]
async fn oauth_service_applies_persisted_proxy_no_proxy_and_fails_closed() {
    let proxy = MockServer::start(|request: &MockRequest| {
        if request.method == "POST" {
            init_response()
        } else {
            MockResponse::json(404, json!({"error": "unexpected method"}))
        }
    })
    .await;
    let origin = MockServer::start(|request: &MockRequest| {
        if request.method == "POST" && request.path == "/api/v1/oauth/cli/init" {
            init_response()
        } else {
            MockResponse::json(404, json!({"error": "unexpected path"}))
        }
    })
    .await;
    let remote_origin = "http://origin.example.test";

    // 1. Persisted httpProxy routes the default client through the local proxy.
    let proxied_tmp = TempDir::new("oauth-proxy");
    write_setting(proxied_tmp.path(), json!({"httpProxy": proxy.base_url()}));
    let proxied = OAuthService::with_options(
        OAuthServiceOptions::new()
            .paths(paths_with_env(
                proxied_tmp.path(),
                vec![("WITCODE_BASE_URL", remote_origin.to_owned())],
            ))
            .clock(TestClock::new(1_800_000_000_000)),
    );
    proxied
        .start_oauth_with_polling("bigmodel")
        .await
        .expect("proxied start_oauth_with_polling");
    let proxy_requests = proxy.requests();
    assert_eq!(proxy_requests.len(), 1);
    assert_eq!(proxy_requests[0].method, "POST");
    assert_eq!(
        proxy_requests[0].target,
        "http://origin.example.test/api/v1/oauth/cli/init"
    );
    assert_eq!(
        proxy_requests[0].body_json(),
        json!({"provider": "bigmodel"})
    );
    assert_eq!(origin.request_count(), 0);

    // 2. httpProxyNoProxy sends the request directly to the origin.
    let direct_tmp = TempDir::new("oauth-no-proxy");
    write_setting(
        direct_tmp.path(),
        json!({
            "httpProxy": proxy.base_url(),
            "httpProxyNoProxy": "127.0.0.1, localhost",
        }),
    );
    let direct = OAuthService::with_options(
        OAuthServiceOptions::new()
            .paths(paths_with_env(
                direct_tmp.path(),
                vec![("WITCODE_BASE_URL", origin.base_url().to_owned())],
            ))
            .clock(TestClock::new(1_800_000_000_000)),
    );
    direct
        .start_oauth_with_polling("bigmodel")
        .await
        .expect("direct start_oauth_with_polling");
    let origin_requests = origin.requests();
    assert_eq!(origin_requests.len(), 1);
    assert_eq!(origin_requests[0].path, "/api/v1/oauth/cli/init");
    assert_eq!(proxy.request_count(), 1);

    // 3. Invalid stored proxy URL fails closed with a clear error.
    let invalid_tmp = TempDir::new("oauth-invalid-proxy");
    write_setting(
        invalid_tmp.path(),
        json!({"httpProxy": "ftp://127.0.0.1:21"}),
    );
    let invalid = OAuthService::with_options(
        OAuthServiceOptions::new()
            .paths(paths_with_env(
                invalid_tmp.path(),
                vec![("WITCODE_BASE_URL", origin.base_url().to_owned())],
            ))
            .clock(TestClock::new(1_800_000_000_000)),
    );
    let error = invalid
        .start_oauth_with_polling("bigmodel")
        .await
        .expect_err("invalid proxy must fail closed");
    assert_eq!(error.name, "ProxyConfigError");
    assert!(error.message.contains("httpProxy"), "{}", error.message);
    assert_eq!(origin.request_count(), 1);
    assert_eq!(proxy.request_count(), 1);
}
