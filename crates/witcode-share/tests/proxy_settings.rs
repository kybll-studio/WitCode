//! Real-socket tests proving `ConversationShareService` builds its HTTP and
//! download clients from persisted proxy settings, honors `httpProxyNoProxy`
//! and fails closed on invalid proxy / CA configuration.

mod support;

use serde_json::{json, Value as Json};
use support::{capabilities_json, MockResponse, MockServer, TempDir};
use witcode_share::{ConversationShareService, ConversationShareServiceOptions};
use witcode_storage::paths::WitcodePaths;

fn write_setting(base_dir: &std::path::Path, value: Json) {
    let dir = base_dir.join(".witcode").join("v2");
    std::fs::create_dir_all(&dir).expect("create setting dir");
    std::fs::write(
        dir.join("setting.json"),
        serde_json::to_vec(&value).expect("serialize setting"),
    )
    .expect("write setting");
}

fn capabilities_response() -> MockResponse {
    MockResponse::json(
        200,
        json!({"code": 0, "msg": "", "data": capabilities_json()}),
    )
}

fn service_for(temp: &TempDir, base_url: &str) -> ConversationShareService {
    let paths = WitcodePaths::with_base_dir(temp.path());
    ConversationShareService::with_options(
        ConversationShareServiceOptions::new(paths)
            .with_base_url(base_url)
            .with_token("share-proxy-token"),
    )
}

#[tokio::test]
async fn conversation_share_applies_persisted_proxy_no_proxy_and_fails_closed() {
    let proxy = MockServer::start(|_| capabilities_response()).await;
    let origin = MockServer::start(|_| capabilities_response()).await;
    let proxy_url = proxy.base_url.trim_end_matches("/api/v1").to_owned();

    // 1. Persisted httpProxy routes share API traffic through the proxy.
    let proxied_tmp = TempDir::new("share-proxy");
    write_setting(proxied_tmp.path(), json!({"httpProxy": proxy_url.clone()}));
    let proxied = service_for(&proxied_tmp, "http://origin.example.test/api/v1");
    proxied
        .get_capabilities()
        .await
        .expect("proxied get_capabilities");
    let proxy_requests = proxy.recorded();
    assert_eq!(proxy_requests.len(), 1);
    assert_eq!(proxy_requests[0].method, "GET");
    assert_eq!(
        proxy_requests[0].path,
        "http://origin.example.test/api/v1/shares/capabilities"
    );
    assert_eq!(
        proxy_requests[0].header("authorization"),
        Some("Bearer share-proxy-token")
    );
    assert!(origin.recorded().is_empty());

    // 2. httpProxyNoProxy sends the request directly to the origin.
    let direct_tmp = TempDir::new("share-no-proxy");
    write_setting(
        direct_tmp.path(),
        json!({
            "httpProxy": proxy_url.clone(),
            "httpProxyNoProxy": "127.0.0.1, localhost",
        }),
    );
    let direct = service_for(&direct_tmp, &origin.base_url);
    direct
        .get_capabilities()
        .await
        .expect("direct get_capabilities");
    let origin_requests = origin.recorded();
    assert_eq!(origin_requests.len(), 1);
    assert_eq!(origin_requests[0].path, "/api/v1/shares/capabilities");
    assert_eq!(proxy.recorded().len(), 1);

    // 3. Invalid proxy URL fails closed without any outbound request.
    let invalid_tmp = TempDir::new("share-invalid-proxy");
    write_setting(
        invalid_tmp.path(),
        json!({"httpProxy": "ftp://127.0.0.1:21"}),
    );
    let invalid = service_for(&invalid_tmp, &origin.base_url);
    let error = invalid
        .get_capabilities()
        .await
        .expect_err("invalid proxy must fail closed");
    assert_eq!(error.name, "ConversationShareClientError");
    assert_eq!(error.kind, "proxy_config_error");
    assert!(error.message.contains("httpProxy"), "{}", error.message);
    assert_eq!(origin.recorded().len(), 1);
    assert_eq!(proxy.recorded().len(), 1);

    // 4. Missing custom CA file fails closed as well.
    let missing_ca = invalid_tmp.path().join("missing-ca.pem");
    write_setting(
        invalid_tmp.path(),
        json!({
            "httpProxy": proxy_url.clone(),
            "httpProxyCaCertPath": missing_ca.to_string_lossy(),
        }),
    );
    let missing_ca_service = service_for(&invalid_tmp, &origin.base_url);
    let error = missing_ca_service
        .get_capabilities()
        .await
        .expect_err("missing CA must fail closed");
    assert_eq!(error.kind, "proxy_config_error");
    assert!(
        error.message.contains("httpProxyCaCertPath"),
        "{}",
        error.message
    );
    assert_eq!(origin.recorded().len(), 1);
    assert_eq!(proxy.recorded().len(), 1);
}
