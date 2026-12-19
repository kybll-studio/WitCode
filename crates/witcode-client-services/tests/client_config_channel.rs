mod common;

use std::sync::atomic::{AtomicI64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use common::{args, json_str, rpc_error, to_json, Harness, MockResponse, MockServer, TempDir};
use serde_json::{json, Value as Json};
use witcode_client_services::client_config::{
    to_bearer_authorization, ClientConfigChannel, ClientConfigService, ClientConfigServiceOptions,
};
use witcode_client_services::{register_client_config_channel, MemoryCredentialAccess};
use witcode_rpc::ServerChannel;
use witcode_shared::channels::service_channels::CLIENT_CONFIG;

fn config_payload(zsrc_url: &str, refresh_seconds: i64) -> Json {
    json!({
        "code": 0,
        "data": {
            "configs": {
                "pluginStoreOrder": {
                    "code": {
                        "categoryOrder": ["plugA", "plugB"],
                        "pluginOrder": { "code": ["p1", "p1", "p2"] }
                    }
                },
                "uiPluginRecommendations": [
                    { "pluginId": "com.example.one", "surfaceId": "sidebar" },
                    { "pluginId": "com.example.two", "surfaceId": "panel" }
                ],
                "zsrc": { "url": zsrc_url },
                "draftModelMigration": {
                    "revision": 3,
                    "targetModelId": "glm-4.6",
                    "sourceModelIds": ["glm-4.5", "glm-4"],
                    "notice": {
                        "zh-CN": " 升级模型 ",
                        "en": "Upgrade model",
                        "bad_locale": "ignored",
                        "fr": "   "
                    }
                },
                "codingPlanBoosterPack": {
                    "bigmodel": true,
                    "zai": false,
                    "zai_cn": true
                },
                "clientConfigRefreshIntervalSeconds": refresh_seconds
            }
        }
    })
}

fn build_service(
    temp: &TempDir,
    base_url: &str,
    credentials: Option<Arc<MemoryCredentialAccess>>,
    clock: Arc<AtomicI64>,
) -> Arc<ClientConfigService> {
    let mut options = ClientConfigServiceOptions::new(
        witcode_storage::paths::WitcodePaths::with_base_dir(temp.path()),
    )
    .with_endpoint_origin(base_url)
    .with_app_version("4.2.0")
    .with_platform("win32-x64")
    .with_request_timeout(Duration::from_secs(2))
    .with_stale_read_wait(Duration::from_millis(80))
    .with_failure_retry_ms(60_000)
    .with_now(Arc::new(move || clock.load(Ordering::SeqCst)));
    if let Some(credentials) = credentials {
        options = options.with_credentials(credentials);
    }
    Arc::new(ClientConfigService::new(options))
}

#[tokio::test]
async fn get_snapshot_parses_cache_refreshes_stale_and_force_refresh() {
    let temp = TempDir::new("client-config-cache");
    let mode = Arc::new(AtomicUsize::new(0));
    let mode_for_handler = Arc::clone(&mode);
    let server = MockServer::start(
        move |_request| match mode_for_handler.load(Ordering::SeqCst) {
            0 => MockResponse::json(200, config_payload("https://cdn.example/v1.json", 120)),
            1 => MockResponse::json(200, config_payload("https://cdn.example/v2.json", 120)),
            2 => MockResponse::text(500, "boom"),
            _ => MockResponse::json(200, json!({ "code": 1, "msg": "bad" })),
        },
    )
    .await;
    let clock = Arc::new(AtomicI64::new(1_700_000_000_000));
    let service = build_service(&temp, &server.base_url, None, Arc::clone(&clock));
    let harness = Harness::new().await;
    register_client_config_channel(&harness.server, Arc::clone(&service));
    let channel = harness.channel(CLIENT_CONFIG);

    let first = to_json(
        &channel
            .call("getSnapshot", args(vec![]))
            .await
            .expect("first snapshot"),
    );
    assert_eq!(json_str(&first, "/zsrcUrl"), "https://cdn.example/v1.json");
    assert_eq!(
        first["pluginStoreOrder"]["code"]["categoryOrder"],
        json!(["plugA", "plugB"])
    );
    assert_eq!(
        first["pluginStoreOrder"]["code"]["pluginOrder"]["code"],
        json!(["p1", "p2"])
    );
    assert_eq!(
        first["uiPluginRecommendations"],
        json!([
            { "pluginId": "com.example.one", "surfaceId": "sidebar" },
            { "pluginId": "com.example.two", "surfaceId": "panel" }
        ])
    );
    assert_eq!(first["draftModelMigration"]["revision"], json!(3));
    assert_eq!(
        first["draftModelMigration"]["notice"],
        json!({ "zh-CN": "升级模型", "en": "Upgrade model" })
    );
    assert_eq!(
        first["codingPlanBoosterPack"],
        json!({ "bigmodel": true, "zai": false, "zai_cn": true })
    );
    assert_eq!(server.request_count(), 1);
    let request = server.requests().remove(0);
    assert_eq!(request.method, "GET");
    assert_eq!(request.path(), "/api/v1/client/configs");
    assert!(request.query().contains("app_version=4.2.0"));
    assert!(request.query().contains("platform=win32-x64"));
    assert_eq!(request.header("accept"), Some("application/json"));
    assert_eq!(request.header("authorization"), None);

    // Cached while fresh (120s refresh interval) — no second request.
    let cached = to_json(
        &channel
            .call("getSnapshot", args(vec![json!({})]))
            .await
            .expect("cached"),
    );
    assert_eq!(json_str(&cached, "/zsrcUrl"), "https://cdn.example/v1.json");
    assert_eq!(server.request_count(), 1);

    // Expire the cache: next read triggers a refresh and returns the new snapshot.
    clock.fetch_add(130_000, Ordering::SeqCst);
    mode.store(1, Ordering::SeqCst);
    let refreshed = to_json(
        &channel
            .call("getSnapshot", args(vec![]))
            .await
            .expect("refresh"),
    );
    assert_eq!(
        json_str(&refreshed, "/zsrcUrl"),
        "https://cdn.example/v2.json"
    );
    assert_eq!(server.request_count(), 2);

    // Failed refresh with a stale snapshot returns the stale snapshot and arms retry backoff.
    clock.fetch_add(130_000, Ordering::SeqCst);
    mode.store(2, Ordering::SeqCst);
    let stale = to_json(
        &channel
            .call("getSnapshot", args(vec![]))
            .await
            .expect("stale"),
    );
    assert_eq!(json_str(&stale, "/zsrcUrl"), "https://cdn.example/v2.json");
    assert_eq!(server.request_count(), 3);
    let backed_off = to_json(
        &channel
            .call("getSnapshot", args(vec![]))
            .await
            .expect("backoff"),
    );
    assert_eq!(
        json_str(&backed_off, "/zsrcUrl"),
        "https://cdn.example/v2.json"
    );
    assert_eq!(server.request_count(), 3);

    // forceRefresh bypasses the stale/backoff short-circuit and succeeds.
    mode.store(1, Ordering::SeqCst);
    let forced = to_json(
        &channel
            .call("getSnapshot", args(vec![json!({ "forceRefresh": true })]))
            .await
            .expect("forced refresh"),
    );
    assert_eq!(json_str(&forced, "/zsrcUrl"), "https://cdn.example/v2.json");
    assert_eq!(server.request_count(), 4);
}

#[tokio::test]
async fn get_snapshot_reports_http_and_parse_errors_without_stale() {
    let temp = TempDir::new("client-config-errors");
    let mode = Arc::new(AtomicUsize::new(0));
    let mode_for_handler = Arc::clone(&mode);
    let server = MockServer::start(
        move |_request| match mode_for_handler.load(Ordering::SeqCst) {
            0 => MockResponse::text(500, "boom"),
            1 => MockResponse::text(200, "not-json"),
            2 => MockResponse::json(200, json!({ "code": 1, "data": {} })),
            3 => MockResponse::json(200, json!({ "code": 0, "data": { "configs": 5 } })),
            _ => MockResponse::json(200, json!({ "code": 0, "data": null })),
        },
    )
    .await;
    let clock = Arc::new(AtomicI64::new(1_700_000_000_000));
    let service = build_service(&temp, &server.base_url, None, clock);
    let harness = Harness::new().await;
    register_client_config_channel(&harness.server, Arc::clone(&service));
    let channel = harness.channel(CLIENT_CONFIG);

    for (mode_value, expected) in [
        (0usize, "Public client config HTTP 500"),
        (1, "Invalid public client config response"),
        (2, "Invalid public client config response"),
        (3, "Invalid public client config response"),
    ] {
        mode.store(mode_value, Ordering::SeqCst);
        let error = channel
            .call("getSnapshot", args(vec![]))
            .await
            .expect_err("request should fail");
        assert_eq!(rpc_error(&error).message, expected);
    }
    assert_eq!(server.request_count(), 4);

    // Invalid option types fail before any HTTP request.
    let error = channel
        .call("getSnapshot", args(vec![json!({ "forceRefresh": "yes" })]))
        .await
        .expect_err("invalid forceRefresh");
    assert_eq!(
        rpc_error(&error).message,
        "Invalid options.forceRefresh: expected boolean, received string"
    );
    let error = channel
        .call("getSnapshot", args(vec![json!("bad")]))
        .await
        .expect_err("invalid options");
    assert_eq!(
        rpc_error(&error).message,
        "Invalid options: expected object, received string"
    );
    assert_eq!(server.request_count(), 4);

    // Unknown method and event messages. The RPC client resolves `listen`
    // immediately and reports server listen failures as EventError, so the
    // channel's error text is verified directly on the adapter.
    let error = channel
        .call("missingMethod", args(vec![]))
        .await
        .expect_err("unknown method");
    assert_eq!(rpc_error(&error).message, "Method not found: missingMethod");
    let direct = ClientConfigChannel::new(Arc::clone(&service));
    let error = ServerChannel::<String>::listen(
        &direct,
        Arc::new("ctx".to_owned()),
        "missingEvent",
        args(vec![]),
        Arc::new(|_| {}),
    )
    .err()
    .expect("unknown event must be rejected");
    assert_eq!(rpc_error(&error).message, "Event not found: missingEvent");

    // Empty configs is accepted.
    mode.store(4, Ordering::SeqCst);
    let empty = to_json(
        &channel
            .call("getSnapshot", args(vec![json!({})]))
            .await
            .expect("empty"),
    );
    assert_eq!(empty["zsrcUrl"], Json::Null);
    assert_eq!(empty["uiPluginRecommendations"], json!([]));
    assert_eq!(
        empty["codingPlanBoosterPack"],
        json!({ "bigmodel": false, "zai": false, "zai_cn": false })
    );
}

#[tokio::test]
async fn get_snapshot_sends_bearer_token_and_parses_refresh_defaults() {
    let temp = TempDir::new("client-config-auth");
    let server = MockServer::start(|_request| {
        MockResponse::json(
            200,
            json!({
                "code": 0,
                "data": {
                    "configs": {
                        "clientConfigRefreshIntervalSeconds": 5
                    }
                }
            }),
        )
    })
    .await;
    let clock = Arc::new(AtomicI64::new(1_700_000_000_000));
    let credentials = Arc::new(MemoryCredentialAccess::with_values([(
        "witcodejwt",
        "  token-abc  ",
    )]));
    let service = build_service(
        &temp,
        &server.base_url,
        Some(Arc::clone(&credentials)),
        Arc::clone(&clock),
    );
    let harness = Harness::new().await;
    register_client_config_channel(&harness.server, Arc::clone(&service));
    let channel = harness.channel(CLIENT_CONFIG);

    let snapshot = to_json(
        &channel
            .call("getSnapshot", args(vec![]))
            .await
            .expect("snapshot"),
    );
    assert_eq!(snapshot["pluginStoreOrder"], Json::Null);
    let request = server.requests().remove(0);
    assert_eq!(request.header("authorization"), Some("Bearer token-abc"));

    // Minimum refresh clamp is 60s: call at +59s still cached, +61s refreshes.
    clock.fetch_add(59_000, Ordering::SeqCst);
    let _ = channel
        .call("getSnapshot", args(vec![]))
        .await
        .expect("cached");
    assert_eq!(server.request_count(), 1);
    clock.fetch_add(2_000, Ordering::SeqCst);
    let _ = channel
        .call("getSnapshot", args(vec![]))
        .await
        .expect("refresh");
    assert_eq!(server.request_count(), 2);

    assert_eq!(
        to_bearer_authorization("  token-abc  "),
        Some("Bearer token-abc".to_owned())
    );
    assert_eq!(to_bearer_authorization("   "), None);
    assert_eq!(to_bearer_authorization("bad token"), None);
    assert_eq!(to_bearer_authorization("line\nbreak"), None);
}

#[tokio::test]
async fn get_snapshot_response_fields_match_parser_contract() {
    let temp = TempDir::new("client-config-fields");
    let server = MockServer::start(|_request| {
        MockResponse::json(
            200,
            json!({
                "code": 0,
                "data": {
                    "configs": {
                        "draftModelMigration": {
                            "revision": 0,
                            "targetModelId": "x"
                        },
                        "zsrc": { "url": "ftp://invalid" },
                        "codingPlanBoosterPack": { "bigmodel": "true" }
                    }
                }
            }),
        )
    })
    .await;
    let clock = Arc::new(AtomicI64::new(1_700_000_000_000));
    let service = build_service(&temp, &server.base_url, None, clock);
    let harness = Harness::new().await;
    register_client_config_channel(&harness.server, service);
    let channel = harness.channel(CLIENT_CONFIG);
    let snapshot = to_json(
        &channel
            .call("getSnapshot", args(vec![]))
            .await
            .expect("snapshot"),
    );
    assert_eq!(snapshot["draftModelMigration"], Json::Null);
    assert_eq!(snapshot["zsrcUrl"], Json::Null);
    assert_eq!(
        snapshot["codingPlanBoosterPack"],
        json!({ "bigmodel": false, "zai": false, "zai_cn": false })
    );
}
