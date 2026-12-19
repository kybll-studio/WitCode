mod common;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use common::{
    args, direct_listen_error, error_message, sha256_hex, to_json, Harness, MockResponse,
    MockServer, TempDir,
};
use serde_json::{json, Value as Json};
use witcode_misc_services::{
    parse_marketing_touch_response, register_marketing_touch_channel, MarketingTouchChannel,
    MarketingTouchService, MarketingTouchServiceOptions,
};
use witcode_rpc::Value;
use witcode_shared::channels::service_channels::MARKETING_TOUCH;

const DEVICE_MID: &str = "6f1d7a1e-6a8e-4d2b-9a5e-3f4a1b2c3d4e";

fn valid_touch_response() -> Json {
    let asset_sha = sha256_hex(b"asset");
    json!({
        "code": 0,
        "data": {
            "server_time": 1_700_000_000,
            "language": "zh-CN",
            "deliveries": [
                {
                    "campaign_id": "camp-1",
                    "priority": 10,
                    "resource_position": "banner",
                    "banner": {
                        "background": {
                            "type": "image",
                            "image": {
                                "default": {
                                    "src": "https://cdn.example.com/asset.png",
                                    "sha256": asset_sha
                                }
                            }
                        },
                        "buttons": [
                            {
                                "text": { "format": "plaintext", "content": "Got it" },
                                "action": { "type": "close" }
                            }
                        ]
                    }
                },
                {
                    "campaign_id": "bad",
                    "priority": 999,
                    "resource_position": "banner"
                }
            ]
        }
    })
}

#[tokio::test]
async fn marketing_query_and_report_round_trip() {
    let reject_action = Arc::new(AtomicBool::new(false));
    let reject_for_server = Arc::clone(&reject_action);
    let server = MockServer::start(move |request| {
        if request.method == "GET" && request.path() == "/api/v1/marketing/touch" {
            return MockResponse::json(200, valid_touch_response());
        }
        if request.method == "POST" && request.path() == "/api/v1/marketing/touch/action" {
            if reject_for_server.load(Ordering::SeqCst) {
                return MockResponse::json(200, json!({ "code": 1, "msg": "rejected" }));
            }
            return MockResponse::json(200, json!({ "code": 0 }));
        }
        MockResponse::text(404, "not found")
    })
    .await;

    let token = Arc::new(Mutex::new(Some("token-1".to_owned())));
    let token_for_provider = Arc::clone(&token);
    let seen_snapshots = Arc::new(Mutex::new(Vec::new()));
    let snapshots_for_hook = Arc::clone(&seen_snapshots);
    let service = Arc::new(MarketingTouchService::new(
        MarketingTouchServiceOptions::new(
            server.base_url.clone(),
            "4.2.0",
            Arc::new(move || {
                let value = token_for_provider
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .clone();
                Box::pin(async move { Ok(value) })
            }),
            Arc::new(|| Some(DEVICE_MID.to_owned())),
        )
        .with_on_snapshot(Arc::new(move |snapshot| {
            snapshots_for_hook
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .push((snapshot.language.clone(), snapshot.assets.len()));
        })),
    ));
    let harness = Harness::new().await;
    register_marketing_touch_channel(&harness.server, Arc::clone(&service));
    let channel = harness.channel(MARKETING_TOUCH);

    let result = to_json(
        &channel
            .call("query", args(vec![json!({ "locale": "zh-CN" })]))
            .await
            .expect("query"),
    );
    assert_eq!(result["serverTime"], json!(1_700_000_000_000_i64));
    assert_eq!(result["language"], json!("zh-CN"));
    assert_eq!(result["rejectedCount"], json!(1));
    let deliveries = result["deliveries"].as_array().expect("deliveries");
    assert_eq!(deliveries.len(), 1);
    assert_eq!(deliveries[0]["campaign_id"], json!("camp-1"));
    let scope = result["scope"].as_str().expect("scope").to_owned();
    assert!(uuid::Uuid::parse_str(&scope).is_ok());
    {
        let snapshots = seen_snapshots.lock().unwrap();
        assert_eq!(snapshots.as_slice(), &[("zh-CN".to_owned(), 1usize)]);
    }

    let touch_requests = server.requests_for_path("/api/v1/marketing/touch");
    assert_eq!(touch_requests.len(), 1);
    let request = &touch_requests[0];
    assert_eq!(request.header("x-device-mid"), Some(DEVICE_MID));
    assert_eq!(request.header("x-client-language"), Some("zh-CN"));
    assert_eq!(request.header("x-witcode-app-version"), Some("4.2.0"));
    assert_eq!(request.header("authorization"), Some("Bearer token-1"));
    assert!(request.query().starts_with("seq="));

    // report succeeds for the matching scope and sends the action body.
    let reported = channel
        .call(
            "report",
            args(vec![json!({
                "locale": "zh-CN",
                "scope": scope,
                "campaignId": " camp-1 ",
                "actionType": "confirm"
            })]),
        )
        .await
        .expect("report");
    assert!(matches!(reported, Value::Undefined));
    let action_requests = server.requests_for_path("/api/v1/marketing/touch/action");
    assert_eq!(action_requests.len(), 1);
    assert_eq!(action_requests[0].method, "POST");
    assert_eq!(
        action_requests[0].json(),
        json!({ "campaign_id": "camp-1", "action_type": "confirm" })
    );
    assert_eq!(
        action_requests[0].header("authorization"),
        Some("Bearer token-1")
    );

    // A non-zero report envelope is an explicit failure, never a fake success.
    reject_action.store(true, Ordering::SeqCst);
    let rejected = channel
        .call(
            "report",
            args(vec![json!({
                "locale": "zh-CN",
                "scope": scope,
                "campaignId": "camp-1",
                "actionType": "cancel"
            })]),
        )
        .await
        .expect_err("rejected report");
    assert_eq!(
        error_message(&rejected),
        "Invalid marketing touch report response"
    );
    reject_action.store(false, Ordering::SeqCst);

    // Token change regenerates the identity scope; the old scope is rejected.
    *token.lock().unwrap() = Some("token-2".to_owned());
    let second = to_json(
        &channel
            .call("query", args(vec![json!({ "locale": "zh-CN" })]))
            .await
            .expect("second query"),
    );
    let second_scope = second["scope"].as_str().expect("scope 2").to_owned();
    assert_ne!(scope, second_scope);
    let stale = channel
        .call(
            "report",
            args(vec![json!({
                "locale": "zh-CN",
                "scope": scope,
                "campaignId": "camp-1",
                "actionType": "confirm"
            })]),
        )
        .await
        .expect_err("stale scope");
    assert_eq!(error_message(&stale), "marketing_identity_changed");
    channel
        .call(
            "report",
            args(vec![json!({
                "locale": "zh-CN",
                "scope": second_scope,
                "campaignId": "camp-1",
                "actionType": "cancel"
            })]),
        )
        .await
        .expect("report with new scope");
    let touch_requests = server.requests_for_path("/api/v1/marketing/touch");
    assert_eq!(
        touch_requests
            .last()
            .and_then(|r| r.header("authorization")),
        Some("Bearer token-2")
    );

    // Validation and unknown method/event errors.
    let bad_locale = channel
        .call("query", args(vec![json!({ "locale": "fr-FR" })]))
        .await
        .expect_err("unsupported locale");
    assert_eq!(error_message(&bad_locale), "Unsupported locale: fr-FR");

    let bad_report = channel
        .call(
            "report",
            args(vec![json!({
                "locale": "zh-CN",
                "scope": "not-a-uuid",
                "campaignId": "camp-1",
                "actionType": "confirm"
            })]),
        )
        .await
        .expect_err("bad scope");
    assert_eq!(error_message(&bad_report), "scope must be a UUID");

    let error = channel
        .call("nope", args(vec![]))
        .await
        .expect_err("method");
    assert_eq!(error_message(&error), "Method not found: nope");
    let direct = MarketingTouchChannel::new(Arc::clone(&service));
    let error = direct_listen_error(&direct, "onNope", Value::Undefined);
    assert_eq!(error_message(&error), "Event not found: onNope");

    // Outer envelope errors are surfaced, not converted to empty snapshots.
    let invalid = parse_marketing_touch_response(&json!({ "code": 1, "data": {} }))
        .expect_err("invalid envelope");
    assert_eq!(invalid.message, "Invalid marketing touch response");
    assert!(parse_marketing_touch_response(&valid_touch_response()).is_ok());
}

#[tokio::test]
async fn marketing_http_failures_and_identity_provider_errors_are_explicit() {
    let server = MockServer::start(|request| match request.path() {
        "/api/v1/marketing/touch" => {
            MockResponse::json(500, json!({ "message": "touch backend down" }))
        }
        _ => MockResponse::text(404, "not found"),
    })
    .await;
    let token_should_fail = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&token_should_fail);
    let service = Arc::new(MarketingTouchService::new(
        MarketingTouchServiceOptions::new(
            server.base_url.clone(),
            "4.2.0",
            Arc::new(move || {
                let should_fail = flag.load(Ordering::SeqCst);
                Box::pin(async move {
                    if should_fail {
                        Err(witcode_misc_services::ServiceError::new(
                            "token provider down",
                        ))
                    } else {
                        Ok(Some("token".to_owned()))
                    }
                })
            }),
            Arc::new(|| Some(DEVICE_MID.to_owned())),
        ),
    ));
    let harness = Harness::new().await;
    register_marketing_touch_channel(&harness.server, Arc::clone(&service));
    let channel = harness.channel(MARKETING_TOUCH);

    let error = channel
        .call("query", args(vec![json!({ "locale": "zh-CN" })]))
        .await
        .expect_err("http 500");
    assert_eq!(error_message(&error), "touch backend down");

    token_should_fail.store(true, Ordering::SeqCst);
    let error = channel
        .call("query", args(vec![json!({ "locale": "zh-CN" })]))
        .await
        .expect_err("token provider error");
    assert_eq!(error_message(&error), "token provider down");

    // Invalid device mid fails closed before any HTTP request is made.
    let bad_mid_service = Arc::new(MarketingTouchService::new(
        MarketingTouchServiceOptions::new(
            "http://127.0.0.1:9",
            "4.2.0",
            Arc::new(|| Box::pin(async { Ok(Some("token".to_owned())) })),
            Arc::new(|| Some("not-a-uuid".to_owned())),
        ),
    ));
    let bad_harness = Harness::new().await;
    register_marketing_touch_channel(&bad_harness.server, bad_mid_service);
    let error = bad_harness
        .channel(MARKETING_TOUCH)
        .call("query", args(vec![json!({ "locale": "en-US" })]))
        .await
        .expect_err("bad mid");
    assert_eq!(
        error_message(&error),
        "getDeviceMid must return a valid UUID"
    );

    // No device mid at all also fails closed.
    let missing_mid_service = Arc::new(MarketingTouchService::new(
        MarketingTouchServiceOptions::new(
            "http://127.0.0.1:9",
            "4.2.0",
            Arc::new(|| Box::pin(async { Ok(None) })),
            Arc::new(|| None),
        ),
    ));
    let error = missing_mid_service
        .query("zh-CN")
        .await
        .expect_err("missing mid");
    assert_eq!(error.message, "getDeviceMid must return a valid UUID");
    let _ = TempDir::new("marketing-unused");
}
