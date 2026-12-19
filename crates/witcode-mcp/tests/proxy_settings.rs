//! Real-socket tests for MCP Streamable HTTP proxy settings.

#[path = "support/proxy_fixture.rs"]
mod proxy_fixture;

use std::collections::BTreeMap;

use proxy_fixture::MockHttpEndpoint;
use serde_json::json;
use witcode_mcp::transport::http::ProxySettings;
use witcode_mcp::{HttpTransportConfig, McpError, StreamableHttpTransport, Transport};

fn config(url: &str) -> HttpTransportConfig {
    HttpTransportConfig::new(url, BTreeMap::new()).unwrap()
}

#[tokio::test]
async fn streamable_http_uses_proxy_no_proxy_and_rejects_bad_ca() {
    let proxy = MockHttpEndpoint::start_json_rpc().await;
    let origin = MockHttpEndpoint::start_json_rpc().await;
    let remote = "http://origin.example.test/mcp";

    // 1. Explicit proxy settings route MCP requests through the proxy using
    //    the absolute-form request target.
    let proxied_settings = ProxySettings::from_values(Some(&proxy.base_url()), None, None).unwrap();
    let proxied =
        StreamableHttpTransport::new_with_proxy_settings(config(remote), &proxied_settings)
            .expect("proxied transport builds");
    proxied
        .send(json!({"jsonrpc": "2.0", "id": 1, "method": "ping"}))
        .await
        .expect("proxied send");
    let proxy_requests = proxy.requests();
    assert_eq!(proxy_requests.len(), 1);
    assert_eq!(proxy_requests[0].method, "POST");
    assert_eq!(
        proxy_requests[0].request_line,
        format!("POST {remote} HTTP/1.1")
    );
    let body: serde_json::Value = serde_json::from_str(&proxy_requests[0].body).unwrap();
    assert_eq!(body["method"], "ping");
    assert_eq!(origin.request_count(), 0);

    // 2. httpProxyNoProxy bypasses the proxy and reaches the origin directly.
    let direct_settings =
        ProxySettings::from_values(Some(&proxy.base_url()), Some("127.0.0.1, localhost"), None)
            .unwrap();
    let direct =
        StreamableHttpTransport::new_with_proxy_settings(config(&origin.url()), &direct_settings)
            .expect("direct transport builds");
    direct
        .send(json!({"jsonrpc": "2.0", "id": 2, "method": "ping"}))
        .await
        .expect("direct send");
    let origin_requests = origin.requests();
    assert_eq!(origin_requests.len(), 1);
    assert_eq!(origin_requests[0].target, "/mcp");
    assert_eq!(proxy.request_count(), 1);

    // 3. Invalid persisted CA path fails construction with a clear error.
    let missing_ca = tempfile::tempdir().unwrap();
    let bad_ca_path = missing_ca.path().join("missing-ca.pem");
    let bad_settings =
        ProxySettings::from_values(Some(&proxy.base_url()), None, bad_ca_path.to_str()).unwrap();
    let error = StreamableHttpTransport::new_with_proxy_settings(config(remote), &bad_settings)
        .map(|_| ())
        .expect_err("missing CA must fail");
    match error {
        McpError::Config(message) => {
            assert!(message.contains("httpProxyCaCertPath"), "{message}");
        }
        other => panic!("unexpected error: {other:?}"),
    }
    assert_eq!(proxy.request_count(), 1);
    assert_eq!(origin.request_count(), 1);
}
