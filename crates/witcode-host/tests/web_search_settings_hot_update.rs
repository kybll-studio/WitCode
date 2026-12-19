//! P0-8: `webSearchEndpoint` from settings is applied to the host WebSearch
//! backend without restarting the host (SettingService update listener and the
//! explicit `refresh_web_search_endpoint` path), and clearing/invalidating the
//! endpoint keeps `WebSearch` fail-closed.

#![allow(clippy::result_large_err)]

use std::time::{Duration, Instant};

use serde_json::json;
use witcode_host::{HostOptions, HostServices, WitcodePaths};

async fn wait_until(what: &str, predicate: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if predicate() {
            return;
        }
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[tokio::test]
async fn web_search_endpoint_setting_hot_updates_backend_and_clears_fail_closed() {
    let dir = tempfile::tempdir().expect("tempdir");
    let paths = WitcodePaths::with_base_dir(dir.path());
    let services = HostServices::with_options(
        HostOptions::new(paths).with_client_endpoint_origin("http://127.0.0.1:9"),
    )
    .expect("host services");
    assert!(services.agent.web_search_backend().is_none());

    services
        .setting_service
        .update(
            &json!({ "webSearchEndpoint": "https://search.example.com/v1/search" }),
            None,
        )
        .await
        .expect("save valid webSearchEndpoint");
    wait_until("web search backend attached after settings update", || {
        services.agent.web_search_backend().is_some()
    })
    .await;

    // Explicit refresh path succeeds for the configured endpoint.
    services
        .refresh_web_search_endpoint()
        .await
        .expect("refresh valid endpoint");
    assert!(services.agent.web_search_backend().is_some());

    // Invalid values are rejected by the settings schema and never replace the
    // live backend.
    let error = services
        .setting_service
        .update(
            &json!({ "webSearchEndpoint": "ftp://search.example.com/search" }),
            None,
        )
        .await
        .expect_err("invalid endpoint must be rejected on save");
    assert!(error.to_string().contains("webSearchEndpoint"), "{error}");
    assert!(services.agent.web_search_backend().is_some());

    // Clearing the endpoint removes the backend (WebSearch fails closed).
    services
        .setting_service
        .update(&json!({ "webSearchEndpoint": "" }), None)
        .await
        .expect("clear webSearchEndpoint");
    wait_until("web search backend cleared after blank setting", || {
        services.agent.web_search_backend().is_none()
    })
    .await;
    services
        .refresh_web_search_endpoint()
        .await
        .expect("refresh blank endpoint");
    assert!(services.agent.web_search_backend().is_none());
}

#[test]
fn static_invalid_web_search_endpoint_still_fails_closed() {
    let dir = tempfile::tempdir().expect("tempdir");
    let paths = WitcodePaths::with_base_dir(dir.path());
    let error = HostServices::with_options(
        HostOptions::new(paths)
            .with_client_endpoint_origin("http://127.0.0.1:9")
            .with_web_search_endpoint("ftp://search.example.invalid/search"),
    )
    .err()
    .expect("invalid static endpoint must fail host construction");
    assert!(
        error.to_string().contains("http or https"),
        "unexpected error: {error}"
    );
}
