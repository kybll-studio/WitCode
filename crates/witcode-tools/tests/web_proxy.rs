//! Real-socket tests for WebFetch / WebSearch applying proxy settings.

#[path = "support/web_proxy_fixture.rs"]
mod web_proxy_fixture;

use serde_json::{json, Value as Json};
use web_proxy_fixture::{MockWebEndpoint, MockWebResponse};
use witcode_tools::tool::context::ToolContext;
use witcode_tools::tool::handlers::web::{HttpWebSearchBackend, ProxySettings, WebFetchHandler};
use witcode_tools::tool::ports::{WebSearchBackend, WebSearchRequest};
use witcode_tools::{ToolError, ToolHandler};

fn context() -> ToolContext {
    ToolContext::new(
        std::env::temp_dir(),
        std::env::temp_dir(),
        "session-web-proxy",
    )
}

async fn webfetch(settings: ProxySettings, url: &str) -> Result<Json, Box<ToolError>> {
    WebFetchHandler::with_proxy_settings(settings)
        .handle(json!({"url": url, "prompt": "summarize"}), &context())
        .await
        .map_err(Box::new)
}

#[tokio::test]
async fn webfetch_applies_proxy_no_proxy_and_reports_config_errors() {
    let proxy = MockWebEndpoint::start(|_request| {
        MockWebResponse::html(
            "<html><body><h1>Proxied Page</h1><p>served by proxy</p></body></html>",
        )
    })
    .await;
    let origin = MockWebEndpoint::start(|_request| {
        MockWebResponse::html(
            "<html><body><h1>Direct Page</h1><p>served by origin</p></body></html>",
        )
    })
    .await;

    // 1. httpProxy routes WebFetch through the proxy with an absolute-form URI.
    let proxy_settings = ProxySettings::from_values(Some(&proxy.base_url()), None, None).unwrap();
    let proxied_url = format!("{}/proxied", origin.base_url());
    let output = webfetch(proxy_settings, &proxied_url)
        .await
        .expect("proxied webfetch");
    assert_eq!(output["status"], 200);
    assert!(output["result"].as_str().unwrap().contains("Proxied Page"));
    let proxy_requests = proxy.requests();
    assert_eq!(proxy_requests.len(), 1);
    assert_eq!(
        proxy_requests[0].request_line,
        format!("GET {proxied_url} HTTP/1.1")
    );
    assert_eq!(origin.request_count(), 0);

    // 2. httpProxyNoProxy bypasses the proxy and reaches the loopback origin.
    let direct_settings =
        ProxySettings::from_values(Some(&proxy.base_url()), Some("127.0.0.1, localhost"), None)
            .unwrap();
    let direct_url = format!("{}/direct", origin.base_url());
    let output = webfetch(direct_settings, &direct_url)
        .await
        .expect("direct webfetch");
    assert!(output["result"].as_str().unwrap().contains("Direct Page"));
    let origin_requests = origin.requests();
    assert_eq!(origin_requests.len(), 1);
    assert_eq!(origin_requests[0].target, "/direct");
    assert_eq!(proxy.request_count(), 1);

    // 3. Invalid proxy URLs are rejected while parsing the settings.
    assert!(ProxySettings::from_values(Some("ftp://127.0.0.1:21"), None, None).is_err());

    // 4. Missing CA certificate: client construction fails closed with a clear
    //    error code and never silently connects directly.
    let dir = tempfile::tempdir().unwrap();
    let missing_ca = dir.path().join("missing-ca.pem");
    let bad_settings =
        ProxySettings::from_values(Some(&proxy.base_url()), None, missing_ca.to_str()).unwrap();
    let error = webfetch(bad_settings, &format!("{}/blocked", origin.base_url()))
        .await
        .expect_err("invalid CA must fail");
    match *error {
        ToolError::Core(core) => {
            assert_eq!(core.code.as_deref(), Some("webfetch_proxy_config_error"));
            assert!(
                core.message.contains("httpProxyCaCertPath"),
                "{}",
                core.message
            );
        }
        other => panic!("unexpected error: {other:?}"),
    }
    assert_eq!(origin.request_count(), 1);
    assert_eq!(proxy.request_count(), 1);
}

#[tokio::test]
async fn websearch_backend_applies_proxy_no_proxy_and_rejects_bad_ca() {
    let proxy = MockWebEndpoint::start(|_request| {
        MockWebResponse::json(
            r#"{"results":[{"title":"Proxied Result","url":"https://example.com/proxied"}]}"#,
        )
    })
    .await;
    let origin = MockWebEndpoint::start(|_request| {
        MockWebResponse::json(
            r#"{"results":[{"title":"Direct Result","url":"https://example.com/direct"}]}"#,
        )
    })
    .await;

    let request = WebSearchRequest {
        query: "rust".to_owned(),
        ..WebSearchRequest::default()
    };

    // 1. Proxy settings route WebSearch requests through the proxy.
    let proxy_settings = ProxySettings::from_values(Some(&proxy.base_url()), None, None).unwrap();
    let backend = HttpWebSearchBackend::new_with_proxy_settings(
        "http://origin.example.test/search",
        &proxy_settings,
    )
    .expect("proxied backend");
    let result = backend
        .search(request.clone())
        .await
        .expect("proxied search");
    assert_eq!(result["results"][0]["title"], "Proxied Result");
    let proxy_requests = proxy.requests();
    assert_eq!(proxy_requests.len(), 1);
    assert!(
        proxy_requests[0]
            .target
            .starts_with("http://origin.example.test/search?"),
        "unexpected proxy target: {}",
        proxy_requests[0].target
    );
    assert!(proxy_requests[0].target.contains("q=rust"));
    assert_eq!(origin.request_count(), 0);

    // 2. no_proxy sends WebSearch directly to the loopback origin.
    let direct_settings =
        ProxySettings::from_values(Some(&proxy.base_url()), Some("127.0.0.1, localhost"), None)
            .unwrap();
    let direct = HttpWebSearchBackend::new_with_proxy_settings(
        format!("{}/search", origin.base_url()),
        &direct_settings,
    )
    .expect("direct backend");
    let result = direct.search(request).await.expect("direct search");
    assert_eq!(result["results"][0]["title"], "Direct Result");
    let origin_requests = origin.requests();
    assert_eq!(origin_requests.len(), 1);
    assert!(origin_requests[0].target.starts_with("/search?"));
    assert_eq!(proxy.request_count(), 1);

    // 3. Missing CA file fails backend construction with a clear message.
    let dir = tempfile::tempdir().unwrap();
    let missing_ca = dir.path().join("missing-ca.pem");
    let bad_settings =
        ProxySettings::from_values(Some(&proxy.base_url()), None, missing_ca.to_str()).unwrap();
    let error = HttpWebSearchBackend::new_with_proxy_settings(
        "http://origin.example.test/search",
        &bad_settings,
    )
    .map(|_| ())
    .expect_err("missing CA must fail");
    assert!(
        error.message.contains("httpProxyCaCertPath"),
        "{}",
        error.message
    );
}
