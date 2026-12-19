//! Real-socket tests proving the shared no-redirect misc HTTP client and
//! services built on it read persisted proxy settings, route through
//! `httpProxy`, honor `httpProxyNoProxy`, keep the no-redirect policy and fail
//! closed on invalid proxy / CA configuration.

mod common;

use common::{MockResponse, MockServer, TempDir};
use serde_json::json;
use witcode_misc_services::http::{no_redirect_http_client_with_settings, ProxySettings};
use witcode_misc_services::{
    HttpOffPeakServerClient, HttpOffPeakServerClientOptions, OffPeakCredentials,
    OffPeakServerClient,
};

fn credentials() -> OffPeakCredentials {
    OffPeakCredentials {
        jwt: "jwt-proxy".to_owned(),
        coding_plan_api_key: "key-proxy".to_owned(),
        kind: "zai-personal".to_owned(),
        organization_id: None,
        project_id: None,
    }
}

fn write_setting(base_dir: &std::path::Path, value: serde_json::Value) {
    let dir = base_dir.join(".witcode").join("v2");
    std::fs::create_dir_all(&dir).expect("create setting dir");
    std::fs::write(
        dir.join("setting.json"),
        serde_json::to_vec(&value).expect("serialize setting"),
    )
    .expect("write setting");
}

#[tokio::test]
async fn misc_no_redirect_http_client_applies_proxy_no_proxy_and_fails_closed() {
    let temp = TempDir::new("http-proxy");
    let data_base = temp.join("data");
    let desktop_home = temp.join("home");
    std::fs::create_dir_all(&data_base).expect("create data base");
    std::fs::create_dir_all(&desktop_home).expect("create desktop home");

    let previous_data_base = std::env::var_os("WITCODE_DATA_BASE_DIR");
    let previous_desktop = std::env::var_os("WITCODE_DESKTOP_HOME_DIR");
    std::env::set_var("WITCODE_DATA_BASE_DIR", &data_base);
    std::env::set_var("WITCODE_DESKTOP_HOME_DIR", &desktop_home);

    let origin = MockServer::start(|request| {
        if request
            .target
            .ends_with("/api/v1/off-peak/ticket/availability")
        {
            MockResponse::json(200, json!({"code": 0, "data": {"can_take_number": true}}))
        } else {
            MockResponse::text(404, "not found")
        }
    })
    .await;
    let origin_base = origin.base_url.clone();
    let proxy = MockServer::start(move |request| {
        if request.target.ends_with("/redirect") {
            MockResponse::empty(302)
                .with_header("location", &format!("{origin_base}/redirect-target"))
        } else if request
            .target
            .ends_with("/api/v1/off-peak/ticket/availability")
        {
            MockResponse::json(200, json!({"code": 0, "data": {"can_take_number": true}}))
        } else {
            MockResponse::text(404, "unexpected target")
        }
    })
    .await;

    // 1. Persisted httpProxy routes the default off-peak HTTP client through the proxy.
    write_setting(&data_base, json!({"httpProxy": proxy.base_url.clone()}));
    let proxied = HttpOffPeakServerClient::new(HttpOffPeakServerClientOptions::new(
        "http://origin.example.test",
        credentials(),
    ));
    let availability = proxied
        .get_take_number_availability()
        .await
        .expect("proxied availability");
    assert!(availability.can_take_number);
    let proxy_requests = proxy.requests();
    assert_eq!(proxy_requests.len(), 1);
    assert_eq!(proxy_requests[0].method, "GET");
    assert_eq!(
        proxy_requests[0].target,
        "http://origin.example.test/api/v1/off-peak/ticket/availability"
    );
    assert!(origin.requests().is_empty());

    // 2. httpProxyNoProxy sends the request directly to the origin.
    write_setting(
        &data_base,
        json!({
            "httpProxy": proxy.base_url.clone(),
            "httpProxyNoProxy": "127.0.0.1, localhost",
        }),
    );
    let direct = HttpOffPeakServerClient::new(HttpOffPeakServerClientOptions::new(
        origin.base_url.clone(),
        credentials(),
    ));
    let availability = direct
        .get_take_number_availability()
        .await
        .expect("direct availability");
    assert!(availability.can_take_number);
    let origin_requests = origin.requests();
    assert_eq!(origin_requests.len(), 1);
    assert_eq!(
        origin_requests[0].target,
        "/api/v1/off-peak/ticket/availability"
    );
    assert_eq!(proxy.requests().len(), 1);

    // 3. Invalid proxy URL fails closed with an explicit error, no direct fallback.
    write_setting(&data_base, json!({"httpProxy": "ftp://127.0.0.1:21"}));
    let invalid = HttpOffPeakServerClient::new(HttpOffPeakServerClientOptions::new(
        origin.base_url.clone(),
        credentials(),
    ));
    let error = invalid
        .get_take_number_availability()
        .await
        .expect_err("invalid proxy must fail closed");
    assert_eq!(error.name, "ProxyConfigError");
    assert!(error.message.contains("httpProxy"), "{}", error.message);
    assert_eq!(origin.requests().len(), 1);
    assert_eq!(proxy.requests().len(), 1);

    // 4. The no-redirect policy is preserved when the proxy is applied.
    let settings = ProxySettings::from_values(Some(&proxy.base_url), None, None)
        .expect("valid proxy settings");
    let client = no_redirect_http_client_with_settings(&settings).expect("no-redirect client");
    let response = client
        .get("http://origin.example.test/redirect")
        .send()
        .await
        .expect("redirect response");
    assert_eq!(response.status().as_u16(), 302);
    assert_eq!(origin.requests().len(), 1);
    assert_eq!(proxy.requests().len(), 2);
    assert_eq!(
        proxy.requests()[1].target,
        "http://origin.example.test/redirect"
    );

    // 5. Unavailable custom CA file fails client construction.
    let missing_ca = temp.join("missing-ca.pem");
    let missing_ca_text = missing_ca.to_string_lossy().into_owned();
    let settings = ProxySettings::from_values(Some(&proxy.base_url), None, Some(&missing_ca_text))
        .expect("settings parse");
    let error = no_redirect_http_client_with_settings(&settings)
        .map(|_| ())
        .expect_err("missing CA must fail closed");
    assert!(error.to_string().contains("httpProxyCaCertPath"), "{error}");
    assert_eq!(origin.requests().len(), 1);
    assert_eq!(proxy.requests().len(), 2);

    match previous_data_base {
        Some(value) => std::env::set_var("WITCODE_DATA_BASE_DIR", value),
        None => std::env::remove_var("WITCODE_DATA_BASE_DIR"),
    }
    match previous_desktop {
        Some(value) => std::env::set_var("WITCODE_DESKTOP_HOME_DIR", value),
        None => std::env::remove_var("WITCODE_DESKTOP_HOME_DIR"),
    }
}
