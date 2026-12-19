mod common;

use std::sync::Arc;
use std::time::{Duration, Instant};

use common::{
    args, direct_listen_error, error_message, to_json, Harness, MockResponse, MockServer,
};
use serde_json::{json, Value as Json};
use witcode_misc_services::util::StaticFuture;
use witcode_misc_services::{
    build_highspeed_coding_plan_auth_headers, parse_highspeed_draw_response,
    register_highspeed_card_channel, resolve_highspeed_draw_provider_id,
    resolve_highspeed_provider_id, HealthyIdentityResolver, HighspeedCardChannel,
    HighspeedCardService, HighspeedCardServiceOptions, HighspeedDrawRequest, HighspeedDrawResponse,
    HighspeedHeaderProvider, HighspeedHealthyIdentity, HighspeedInferenceAuth,
    HighspeedInferenceMode, HighspeedServiceTransport, HttpHighspeedTransport,
    HttpHighspeedTransportOptions, ServiceError, ServiceResult,
};
use witcode_rpc::Value;
use witcode_shared::channels::service_channels::HIGHSPEED_CARD;

const NOW: i64 = 1_700_000_000_000;

fn ok_headers(pairs: Vec<(&'static str, &'static str)>) -> HighspeedHeaderProvider {
    Arc::new(move || {
        let pairs: Vec<(String, String)> = pairs
            .iter()
            .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
            .collect();
        Box::pin(async move { Ok(pairs) }) as StaticFuture<ServiceResult<Vec<(String, String)>>>
    })
}

fn failing_headers(message: &'static str) -> HighspeedHeaderProvider {
    Arc::new(move || {
        Box::pin(async move { Err(ServiceError::new(message)) })
            as StaticFuture<ServiceResult<Vec<(String, String)>>>
    })
}

fn test_auth() -> HighspeedInferenceAuth {
    HighspeedInferenceAuth {
        account_scope: Some("acct-1".to_owned()),
        owner_key: Some("owner-1".to_owned()),
        witcode_jwt: "jwt-1".to_owned(),
        family: "zai".to_owned(),
        coding_plan_authorization: "cp-jwt-1".to_owned(),
        target_type: "INDIVIDUAL".to_owned(),
        organization_id: None,
        project_id: None,
    }
}

fn healthy_identity() -> HealthyIdentityResolver {
    Arc::new(|| {
        Box::pin(async {
            Ok(Some(HighspeedHealthyIdentity {
                owner_key: "owner-1".to_owned(),
                session_scope: "scope-1".to_owned(),
                witcode_jwt: "jwt-1".to_owned(),
            }))
        })
    })
}

fn build_service(
    base_url: &str,
    draw_headers: HighspeedHeaderProvider,
    healthy_headers: HighspeedHeaderProvider,
) -> Arc<HighspeedCardService> {
    let mut options = HttpHighspeedTransportOptions::new(
        format!("{base_url}/api/v1/highspeed/draw"),
        format!("{base_url}/api/v1/highspeed/"),
        draw_headers,
        healthy_headers,
    );
    options.request_timeout = Some(Duration::from_secs(3));
    let transport = Arc::new(HttpHighspeedTransport::with_options(options));
    build_service_with_transport(transport)
}

fn build_service_with_transport(
    transport: Arc<dyn HighspeedServiceTransport>,
) -> Arc<HighspeedCardService> {
    Arc::new(HighspeedCardService::new(
        HighspeedCardServiceOptions::new(transport)
            .with_resolve_inference_auth(Arc::new(|| Box::pin(async { Ok(test_auth()) })))
            .with_resolve_healthy_identity(healthy_identity())
            .with_now(Arc::new(|| NOW)),
    ))
}

fn draw_success(card_task_id: &str) -> Json {
    json!({
        "code": 0,
        "msg": "ok",
        "data": {
            "card": {
                "card_id": "card-1",
                "task_id": card_task_id,
                "provider": "builtin:zai-coding-plan",
                "model": "glm-5",
                "issued_at": NOW,
                "expires_at": NOW + 60_000
            },
            "next_draw_at": NOW + 5_000
        }
    })
}

#[tokio::test]
async fn highspeed_prepare_healthy_invalidate_and_snapshot() {
    let server = MockServer::start(|request| match request.path() {
        "/api/v1/highspeed/draw" => MockResponse::json(200, draw_success("task-1")),
        "/api/v1/highspeed/card-1/healthy" => MockResponse::json(
            200,
            json!({
                "code": 0,
                "msg": "ok",
                "data": {
                    "card_id": "card-1",
                    "prompt_tokens": 10,
                    "completion_tokens": 20,
                    "duration_seconds": 2
                }
            }),
        ),
        _ => MockResponse::text(404, "not found"),
    })
    .await;
    let service = build_service(
        &server.base_url,
        ok_headers(vec![("X-Draw-Auth", "draw-jwt")]),
        ok_headers(vec![("X-Healthy-Auth", "healthy-jwt")]),
    );
    let harness = Harness::new().await;
    register_highspeed_card_channel(&harness.server, Arc::clone(&service));
    let channel = harness.channel(HIGHSPEED_CARD);

    let accelerated = to_json(
        &channel
            .call(
                "prepareTurn",
                args(vec![json!({
                    "taskId": "task-1",
                    "providerId": "account:zai-individual-coding-plan",
                    "model": "glm-5",
                    "reasoningLevel": "high"
                })]),
            )
            .await
            .expect("prepareTurn"),
    );
    assert_eq!(accelerated["kind"], json!("accelerated"));
    assert_eq!(accelerated["card"]["cardId"], json!("card-1"));
    assert_eq!(accelerated["nextDrawAt"], json!(NOW + 5_000));
    let execution = &accelerated["execution"];
    assert_eq!(
        execution["modelSelection"]["providerId"],
        json!("account:zai-highspeed-card")
    );
    assert_eq!(execution["modelSelection"]["modelId"], json!("glm-5"));
    assert_eq!(
        execution["modelSelection"]["options"]["reasoningLevel"],
        json!("high")
    );
    assert_eq!(execution["requestAuth"]["apiKey"], json!("jwt-1"));
    assert_eq!(
        execution["requestAuth"]["headers"]["Authorization"],
        json!("Bearer jwt-1")
    );
    assert_eq!(
        execution["requestAuth"]["headers"]["X-Bigmodel-Authorization"],
        json!("Bearer cp-jwt-1")
    );
    assert_eq!(
        execution["requestAuth"]["headers"]["Bigmodel-Target-Type"],
        json!("INDIVIDUAL")
    );
    assert_eq!(
        execution["requestAuth"]["headers"]["X-Highspeed-Card-ID"],
        json!("card-1")
    );
    assert_eq!(
        execution["selectionFallback"]["providerId"],
        json!("account:zai-highspeed-card")
    );
    assert_eq!(
        execution["selectionFallback"]["rules"][0]["reason"],
        json!("highspeed_card_expired")
    );
    assert_eq!(
        execution["selectionFallback"]["rules"][0]["providerErrorCode"],
        json!("3402")
    );
    assert_eq!(
        execution["selectionFallback"]["rules"][1]["reason"],
        json!("highspeed_request_failed")
    );
    assert_eq!(
        execution["selectionFallback"]["target"]["providerId"],
        json!("account:zai-individual-coding-plan")
    );
    assert_eq!(
        execution["selectionFallback"]["target"]["options"]["reasoningLevel"],
        json!("high")
    );

    let draw_requests = server.requests_for_path("/api/v1/highspeed/draw");
    assert_eq!(draw_requests.len(), 1);
    assert_eq!(draw_requests[0].method, "POST");
    assert_eq!(
        draw_requests[0].json(),
        json!({
            "task_id": "task-1",
            "provider": "builtin:zai-coding-plan",
            "model": "glm-5"
        })
    );
    assert_eq!(
        draw_requests[0].header("authorization"),
        Some("Bearer jwt-1")
    );
    assert_eq!(
        draw_requests[0].header("x-bigmodel-authorization"),
        Some("Bearer cp-jwt-1")
    );
    assert_eq!(
        draw_requests[0].header("bigmodel-target-type"),
        Some("INDIVIDUAL")
    );
    assert!(draw_requests[0].header("x-request-id").is_some());
    assert!(draw_requests[0]
        .header("content-type")
        .is_some_and(|value| value.contains("application/json")));

    let snapshot = to_json(
        &channel
            .call("getSnapshot", args(vec![]))
            .await
            .expect("snapshot"),
    );
    assert_eq!(snapshot["card"]["cardId"], json!("card-1"));
    assert_eq!(snapshot["nextDrawAt"], json!(NOW + 5_000));
    assert_eq!(snapshot["drawing"], json!(false));

    let owner_key = channel
        .call("getCurrentOwnerKey", args(vec![]))
        .await
        .expect("owner key");
    assert_eq!(owner_key, Value::String("owner-1".to_owned()));

    let usage = to_json(
        &channel
            .call("healthy", args(vec![json!("card-1"), json!("owner-1")]))
            .await
            .expect("healthy"),
    );
    assert_eq!(usage["cardId"], json!("card-1"));
    assert_eq!(usage["promptTokens"], json!(10));
    assert_eq!(usage["completionTokens"], json!(20));
    assert_eq!(usage["durationSeconds"], json!(2));
    let healthy_requests = server.requests_for_path("/api/v1/highspeed/card-1/healthy");
    assert_eq!(healthy_requests.len(), 1);
    assert_eq!(
        healthy_requests[0].header("authorization"),
        Some("Bearer jwt-1")
    );
    assert!(healthy_requests[0].header("x-request-id").is_some());

    // Unknown owner key returns null without issuing another request.
    let null_usage = channel
        .call(
            "healthy",
            args(vec![json!("card-1"), json!("someone-else")]),
        )
        .await
        .expect("healthy other owner");
    assert_eq!(null_usage, Value::Null);
    assert_eq!(
        server
            .requests_for_path("/api/v1/highspeed/card-1/healthy")
            .len(),
        1
    );

    let invalidated_other = channel
        .call("invalidateCard", args(vec![json!("card-x")]))
        .await
        .expect("invalidate other");
    assert_eq!(invalidated_other, Value::Bool(false));
    let invalidated = channel
        .call("invalidateCard", args(vec![json!("card-1")]))
        .await
        .expect("invalidate");
    assert_eq!(invalidated, Value::Bool(true));
    let after = to_json(
        &channel
            .call("getSnapshot", args(vec![]))
            .await
            .expect("snapshot after"),
    );
    assert_eq!(after["card"], Json::Null);
    assert_eq!(after["nextDrawAt"], json!(NOW + 5_000));

    // Now inside cooldown: fallback without drawing again.
    let cooldown = to_json(
        &channel
            .call(
                "prepareTurn",
                args(vec![json!({
                    "taskId": "task-2",
                    "providerId": "account:zai-individual-coding-plan",
                    "model": "glm-5"
                })]),
            )
            .await
            .expect("cooldown"),
    );
    assert_eq!(cooldown["kind"], json!("fallback"));
    assert_eq!(cooldown["reason"], json!("cooldown"));
    assert_eq!(cooldown["nextDrawAt"], json!(NOW + 5_000));
    assert_eq!(server.requests_for_path("/api/v1/highspeed/draw").len(), 1);

    // Automation and unsupported provider short-circuit explicitly.
    let automation = service
        .prepare_turn(
            witcode_misc_services::HighspeedPrepareTurnParams::from_json(&json!({
                "taskId": "task-3",
                "providerId": "account:zai-individual-coding-plan",
                "model": "glm-5",
                "automationId": "  auto-1 "
            }))
            .expect("params"),
        )
        .await
        .expect("automation");
    assert_eq!(
        serde_json::to_value(&automation).unwrap()["reason"],
        json!("automation")
    );
    assert_eq!(server.requests_for_path("/api/v1/highspeed/draw").len(), 1);

    let error = channel
        .call("nope", args(vec![]))
        .await
        .expect_err("method");
    assert_eq!(error_message(&error), "Method not found: nope");
    let direct = HighspeedCardChannel::new(Arc::clone(&service));
    let error = direct_listen_error(&direct, "onNope", Value::Undefined);
    assert_eq!(error_message(&error), "Event not found: onNope");
}

#[tokio::test]
async fn highspeed_fallback_reasons_and_draw_failures() {
    // draw-miss then cooldown
    let server = MockServer::start(|request| match request.path() {
        "/api/v1/highspeed/draw" => MockResponse::json(
            200,
            json!({
                "code": 0,
                "msg": "ok",
                "data": { "card": null, "next_draw_at": NOW + 30_000 }
            }),
        ),
        _ => MockResponse::text(404, "not found"),
    })
    .await;
    let service = build_service(&server.base_url, ok_headers(vec![]), ok_headers(vec![]));
    let params = witcode_misc_services::HighspeedPrepareTurnParams::from_json(&json!({
        "taskId": "task-1",
        "providerId": "account:bigmodel-individual-coding-plan",
        "model": "glm-5"
    }))
    .expect("params");
    let miss = serde_json::to_value(service.prepare_turn(params.clone()).await.unwrap()).unwrap();
    assert_eq!(miss["kind"], json!("fallback"));
    assert_eq!(miss["reason"], json!("draw-miss"));
    assert_eq!(miss["nextDrawAt"], json!(NOW + 30_000));
    let cooldown =
        serde_json::to_value(service.prepare_turn(params.clone()).await.unwrap()).unwrap();
    assert_eq!(cooldown["reason"], json!("cooldown"));
    assert_eq!(server.requests_for_path("/api/v1/highspeed/draw").len(), 1);
    let draw = server.requests_for_path("/api/v1/highspeed/draw");
    assert_eq!(
        draw[0].json()["provider"],
        json!("builtin:bigmodel-coding-plan")
    );

    // foreign card
    let server = MockServer::start(|request| match request.path() {
        "/api/v1/highspeed/draw" => MockResponse::json(200, draw_success("other-task")),
        _ => MockResponse::text(404, "not found"),
    })
    .await;
    let service = build_service(&server.base_url, ok_headers(vec![]), ok_headers(vec![]));
    let foreign =
        serde_json::to_value(service.prepare_turn(params.clone()).await.unwrap()).unwrap();
    assert_eq!(foreign["kind"], json!("fallback"));
    assert_eq!(foreign["reason"], json!("foreign-card"));
    assert_eq!(foreign["card"]["cardId"], json!("card-1"));
    assert_eq!(foreign["nextDrawAt"], json!(NOW + 5_000));

    // Unknown provider id => unavailable without drawing.
    let no_draw_server = MockServer::start(|_| MockResponse::text(500, "unused")).await;
    let service = build_service(
        &no_draw_server.base_url,
        ok_headers(vec![]),
        ok_headers(vec![]),
    );
    let unsupported = witcode_misc_services::HighspeedPrepareTurnParams::from_json(&json!({
        "taskId": "task-1",
        "providerId": "account:unknown",
        "model": "glm-5"
    }))
    .unwrap();
    let unavailable =
        serde_json::to_value(service.prepare_turn(unsupported).await.unwrap()).unwrap();
    assert_eq!(unavailable["reason"], json!("unavailable"));
    assert_eq!(no_draw_server.request_count(), 0);
}

struct DelayedTransport;
impl HighspeedServiceTransport for DelayedTransport {
    fn draw(
        &self,
        _request: HighspeedDrawRequest,
        _headers: Option<Vec<(String, String)>>,
    ) -> StaticFuture<ServiceResult<HighspeedDrawResponse>> {
        Box::pin(async {
            tokio::time::sleep(Duration::from_millis(200)).await;
            parse_highspeed_draw_response(&draw_success("task-1"))
        })
    }

    fn healthy(
        &self,
        _card_id: String,
        _headers: Option<Vec<(String, String)>>,
    ) -> StaticFuture<ServiceResult<witcode_misc_services::HighspeedCardUsage>> {
        Box::pin(async { Err(ServiceError::new("unused")) })
    }
}

#[tokio::test]
async fn highspeed_timeout_returns_draw_timeout_and_late_draw_is_not_lost() {
    let service = build_service_with_transport(Arc::new(DelayedTransport));
    let params = witcode_misc_services::HighspeedPrepareTurnParams::from_json(&json!({
        "taskId": "task-1",
        "providerId": "account:zai-individual-coding-plan",
        "model": "glm-5",
        "waitBudgetMs": 25
    }))
    .expect("params");
    let started = Instant::now();
    let result = serde_json::to_value(service.prepare_turn(params.clone()).await.unwrap()).unwrap();
    assert_eq!(result["kind"], json!("fallback"));
    assert_eq!(result["reason"], json!("draw-timeout"));
    assert!(started.elapsed() < Duration::from_millis(180));

    // The in-flight draw is shared and eventually finishes in the background.
    tokio::time::sleep(Duration::from_millis(250)).await;
    let snapshot = service.get_snapshot().await;
    assert!(!snapshot.drawing);
    assert_eq!(
        snapshot.card.as_ref().map(|card| card.card_id.as_str()),
        Some("card-1")
    );
}

#[tokio::test]
async fn highspeed_draw_errors_and_missing_credentials_are_surfaced() {
    let params = || {
        witcode_misc_services::HighspeedPrepareTurnParams::from_json(&json!({
            "taskId": "task-1",
            "providerId": "account:zai-individual-coding-plan",
            "model": "glm-5"
        }))
        .expect("params")
    };

    // Business error code.
    let server = MockServer::start(|_| {
        MockResponse::json(
            200,
            json!({ "code": 40001, "msg": "bad", "data": { "card": null, "next_draw_at": 0 } }),
        )
    })
    .await;
    let service = build_service(&server.base_url, ok_headers(vec![]), ok_headers(vec![]));
    let error = service
        .prepare_turn(params())
        .await
        .expect_err("business error");
    assert_eq!(error.message, "highspeed draw failed: business code 40001");

    // HTTP error status.
    let server = MockServer::start(|_| MockResponse::text(500, "oops")).await;
    let service = build_service(&server.base_url, ok_headers(vec![]), ok_headers(vec![]));
    let error = service
        .prepare_turn(params())
        .await
        .expect_err("http error");
    assert_eq!(error.message, "highspeed draw failed: 500");

    // Invalid response schema.
    let server = MockServer::start(|_| {
        MockResponse::json(200, json!({ "code": 0, "msg": "ok", "data": {} }))
    })
    .await;
    let service = build_service(&server.base_url, ok_headers(vec![]), ok_headers(vec![]));
    let error = service
        .prepare_turn(params())
        .await
        .expect_err("invalid schema");
    assert!(error
        .message
        .starts_with("highspeed draw failed: invalid response"));
    assert_eq!(error.name, "HighspeedInvalidResponse");

    // Missing credentials fail before the HTTP request and never fake success.
    let server = MockServer::start(|_| MockResponse::json(200, draw_success("task-1"))).await;
    let mut transport_options = HttpHighspeedTransportOptions::new(
        format!("{}/api/v1/highspeed/draw", server.base_url),
        format!("{}/api/v1/highspeed/", server.base_url),
        failing_headers("highspeed request requires WitCode JWT"),
        ok_headers(vec![]),
    );
    transport_options.request_timeout = Some(Duration::from_secs(3));
    let service = Arc::new(HighspeedCardService::new(
        HighspeedCardServiceOptions::new(Arc::new(HttpHighspeedTransport::with_options(
            transport_options,
        )))
        .with_resolve_inference_auth(Arc::new(|| Box::pin(async { Ok(test_auth()) })))
        .with_resolve_healthy_identity(healthy_identity())
        .with_inference_mode(HighspeedInferenceMode::SessionDefault)
        .with_now(Arc::new(|| NOW)),
    ));
    let error = service
        .prepare_turn(params())
        .await
        .expect_err("missing jwt");
    assert_eq!(error.message, "highspeed request requires WitCode JWT");
    assert_eq!(server.request_count(), 0);
}

#[test]
fn highspeed_header_and_schema_helpers() {
    assert_eq!(
        resolve_highspeed_provider_id("zai"),
        Some("account:zai-highspeed-card")
    );
    assert_eq!(
        resolve_highspeed_provider_id("bigmodel"),
        Some("account:bigmodel-highspeed-card")
    );
    assert_eq!(resolve_highspeed_provider_id("other"), None);
    assert_eq!(
        resolve_highspeed_draw_provider_id("account:zai-individual-coding-plan"),
        Some("builtin:zai-coding-plan")
    );
    assert_eq!(
        resolve_highspeed_draw_provider_id("account:zai-team-coding-plan"),
        Some("builtin:zai-coding-plan")
    );
    assert_eq!(
        resolve_highspeed_draw_provider_id("account:bigmodel-team-coding-plan"),
        Some("builtin:bigmodel-coding-plan")
    );
    assert_eq!(
        resolve_highspeed_draw_provider_id("builtin:zai-coding-plan"),
        None
    );

    let mut auth = test_auth();
    auth.witcode_jwt = "  ".to_owned();
    assert_eq!(
        build_highspeed_coding_plan_auth_headers(&auth)
            .unwrap_err()
            .message,
        "highspeed request requires WitCode JWT"
    );
    let mut auth = test_auth();
    auth.coding_plan_authorization = "".to_owned();
    assert_eq!(
        build_highspeed_coding_plan_auth_headers(&auth)
            .unwrap_err()
            .message,
        "highspeed request requires Coding Plan jwt"
    );
    let mut auth = test_auth();
    auth.target_type = "TEAM".to_owned();
    assert_eq!(
        build_highspeed_coding_plan_auth_headers(&auth)
            .unwrap_err()
            .message,
        "highspeed team request requires organization and project"
    );
    auth.organization_id = Some("org-1".to_owned());
    auth.project_id = Some("proj-1".to_owned());
    auth.witcode_jwt = "Bearer jwt-x".to_owned();
    auth.coding_plan_authorization = "bearer cp-x".to_owned();
    let headers = build_highspeed_coding_plan_auth_headers(&auth).expect("team headers");
    let map: std::collections::HashMap<_, _> = headers.into_iter().collect();
    assert_eq!(
        map.get("Authorization").map(String::as_str),
        Some("Bearer jwt-x")
    );
    assert_eq!(
        map.get("X-Bigmodel-Authorization").map(String::as_str),
        Some("bearer cp-x")
    );
    assert_eq!(
        map.get("Bigmodel-Organization").map(String::as_str),
        Some("org-1")
    );
    assert_eq!(
        map.get("Bigmodel-Project").map(String::as_str),
        Some("proj-1")
    );

    assert!(parse_highspeed_draw_response(&json!({ "code": 0 })).is_err());
    assert!(parse_highspeed_draw_response(&json!({
        "code": 0, "msg": "ok", "data": { "card": null, "next_draw_at": -1 }
    }))
    .is_err());
}
