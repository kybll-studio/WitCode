mod support;

use std::sync::Arc;

use serde_json::{json, Value as Json};
use support::*;
use witcode_oauth::coding_plan::{CodingPlanSubscriptionChannel, OffPeakModelSelectionProvider};
use witcode_oauth::{
    register_coding_plan_subscription_channel, CodingPlanSubscriptionService,
    CodingPlanSubscriptionServiceOptions, MemoryCredentialAccess, ServiceResult,
    CODING_PLAN_SUBSCRIPTION_CHANNEL_NAME,
};

struct StaticOffPeakProvider;

impl OffPeakModelSelectionProvider for StaticOffPeakProvider {
    fn resolve(&self) -> ServiceResult<Json> {
        Ok(json!({
            "revision": 3,
            "providers": [
                { "id": "zai", "models": [{ "id": "glm-5" }] }
            ]
        }))
    }
}

fn service_with(
    tmp: &TempDir,
    creds: Arc<MemoryCredentialAccess>,
    base_from_env: &[(&str, String)],
    extra_env: Vec<(&str, String)>,
) -> Arc<CodingPlanSubscriptionService> {
    let mut pairs = base_from_env.to_vec();
    pairs.extend(extra_env);
    let paths = paths_with_env(tmp.path(), pairs);
    Arc::new(CodingPlanSubscriptionService::with_options(
        CodingPlanSubscriptionServiceOptions::new()
            .paths(paths)
            .credentials(creds),
    ))
}

fn configure_env(server: &MockServer) -> Vec<(&'static str, String)> {
    vec![
        ("WITCODE_BASE_URL", server.base_url().to_owned()),
        ("BIGMODEL_API_BASE_URL", server.base_url().to_owned()),
        ("ZAI_BUSINESS_BASE_URL", server.base_url().to_owned()),
    ]
}

#[tokio::test]
async fn coding_plan_unauthenticated_dispatch_and_static_config_methods() {
    let tmp = TempDir::new("coding-plan-unauth");
    let server =
        MockServer::start(
            |request| match (request.method.as_str(), request.path.as_str()) {
                ("GET", "/api/v1/client/configs") => {
                    assert_eq!(request.header("authorization"), None);
                    assert_eq!(
                        request.query_value("app_version").as_deref(),
                        Some(env!("CARGO_PKG_VERSION"))
                    );
                    assert!(request.query_value("platform").is_some());
                    MockResponse::json(
                        200,
                        json!({
                            "code": 0,
                            "data": {
                                "configs": {
                                    "codingPlanStaticProducts": {
                                        "builtin:bigmodel-coding-plan": { "name": "BigModel Plan" },
                                        "other-product": { "name": "Other" }
                                    },
                                    "codingPlanStaticTeamProducts": {
                                        "account:bigmodel-team-coding-plan": [{
                                            "productId": "team-1",
                                            "productName": "Team Pro",
                                            "tier": "PRO",
                                            "subscribeMode": "CONTINUOUS",
                                            "subscribePeriod": "MONTHLY",
                                            "purchaseMethodName": "Monthly",
                                            "priceCurrency": "CNY"
                                        }]
                                    },
                                    "startPlanPreview": {
                                        "planId": "start-1",
                                        "name": "Start Plan",
                                        "entitlements": [
                                            {
                                                "grantUnits": 100,
                                                "meter": "tokens",
                                                "period": "month",
                                                "showName": "Tokens",
                                                "unitType": "count"
                                            },
                                            {
                                                "grantUnits": "bad",
                                                "meter": "tokens",
                                                "period": "month",
                                                "showName": "Bad",
                                                "unitType": "count"
                                            }
                                        ]
                                    },
                                    "codingPlanBillingDiscount": { "discountPercent": 10 },
                                    "forceUpdate": { "minimalVersion": "4.2.1" },
                                    "offPeak": { "enable_offpeak_task": true },
                                    "dynamicWorkflow": { "mode": "alwaysOn" }
                                }
                            }
                        }),
                    )
                }
                ("GET", "/api/v1/zcode-plan/billing/preview") => {
                    assert_eq!(request.header("authorization"), None);
                    MockResponse::json(
                        200,
                        json!({
                            "code": 0,
                            "data": {
                                "server_time": 1_700_000_000,
                                "plans": [{
                                    "plan_id": "manual-1",
                                    "name": "Manual Plan",
                                    "description": "Claim once",
                                    "priority": 2,
                                    "entitlements": [{
                                        "entitlement_id": "ent-1",
                                        "show_name": "Tokens",
                                        "meter": "tokens",
                                        "unit_type": "count",
                                        "capabilities": ["chat"],
                                        "grant_units": 500,
                                        "period": "month",
                                        "priority": 1
                                    }]
                                }]
                            }
                        }),
                    )
                }
                _ => MockResponse::json(404, json!({ "error": "unexpected" })),
            },
        )
        .await;
    let env = configure_env(&server);
    let paths = paths_with_env(tmp.path(), env);
    let creds = Arc::new(MemoryCredentialAccess::new());
    let service = Arc::new(CodingPlanSubscriptionService::with_options(
        CodingPlanSubscriptionServiceOptions::new()
            .paths(paths)
            .credentials(Arc::clone(&creds) as Arc<dyn witcode_oauth::CredentialAccess>)
            .off_peak_model_selection_provider(Arc::new(StaticOffPeakProvider)),
    ));
    let harness = Harness::new().await;
    register_coding_plan_subscription_channel(&harness.server, Arc::clone(&service));
    let channel = harness
        .client
        .get_channel(CODING_PLAN_SUBSCRIPTION_CHANNEL_NAME);

    let call = |name: &'static str, values: Vec<Json>| {
        let channel = channel.clone();
        async move { channel.call(name, args(values)).await }
    };

    assert_eq!(
        to_json(&call("getModelContextBudgetStrategy", vec![]).await.unwrap()),
        json!("preflight-v1")
    );
    assert_eq!(
        to_json(&call("getStaticProducts", vec![]).await.unwrap()),
        json!({
            "account:bigmodel-individual-coding-plan": { "name": "BigModel Plan" },
            "other-product": { "name": "Other" }
        })
    );
    assert_eq!(
        to_json(&call("getStaticTeamProducts", vec![]).await.unwrap()),
        json!({
            "account:bigmodel-team-coding-plan": [{
                "productId": "team-1",
                "productName": "Team Pro",
                "tier": "PRO",
                "subscribeMode": "CONTINUOUS",
                "subscribePeriod": "MONTHLY",
                "purchaseMethodName": "Monthly",
                "priceCurrency": "CNY"
            }]
        })
    );
    assert_eq!(
        to_json(&call("getStartPlanPreview", vec![]).await.unwrap()),
        json!({
            "planId": "start-1",
            "name": "Start Plan",
            "entitlements": [{
                "grantUnits": 100,
                "meter": "tokens",
                "period": "month",
                "showName": "Tokens",
                "unitType": "count"
            }]
        })
    );
    assert_eq!(
        to_json(&call("getBillingDiscount", vec![]).await.unwrap()),
        json!({ "discountPercent": 10 })
    );
    assert_eq!(
        to_json(&call("getForceUpdateConfig", vec![]).await.unwrap()),
        json!({ "minimalVersion": "4.2.1" })
    );
    assert_eq!(
        to_json(&call("getRequestVerificationConfig", vec![]).await.unwrap()),
        Json::Null
    );
    assert_eq!(
        to_json(
            &call(
                "getDynamicWorkflowClientConfig",
                vec![json!({ "forceRefresh": true })]
            )
            .await
            .unwrap()
        ),
        json!({
            "mode": "alwaysOn",
            "enabled": true,
            "source": "remote",
            "offeredMode": "alwaysOn"
        })
    );
    assert_eq!(
        to_json(&call("getOffPeakClientConfig", vec![]).await.unwrap()),
        json!({
            "enabled": true,
            "modelSelectionView": {
                "revision": 3,
                "providers": [
                    { "id": "zai", "models": [{ "id": "glm-5" }] }
                ]
            }
        })
    );
    assert_eq!(
        to_json(&call("getManualClaimPlanPreviews", vec![]).await.unwrap()),
        json!({
            "serverTime": 1_700_000_000_000.0f64,
            "plans": [{
                "planId": "manual-1",
                "name": "Manual Plan",
                "description": "Claim once",
                "priority": 2,
                "entitlements": [{
                    "entitlementId": "ent-1",
                    "showName": "Tokens",
                    "meter": "tokens",
                    "unitType": "count",
                    "capabilities": ["chat"],
                    "grantUnits": 500,
                    "period": "month",
                    "priority": 1
                }]
            }]
        })
    );
    assert_eq!(
        to_json(
            &call("claimManualPlan", vec![json!({ "planId": "manual-1" })])
                .await
                .unwrap()
        ),
        json!({ "success": false, "code": 401, "message": "" })
    );

    // Not logged in: auth-required calls fail explicitly.
    let error = call(
        "batchPreview",
        vec![json!({ "providerId": "account:bigmodel-individual-coding-plan" })],
    )
    .await
    .unwrap_err();
    assert_eq!(rpc_message(&error), "bigmodel_oauth_required");
    let error = call(
        "batchPreview",
        vec![json!({ "providerId": "account:zai-individual-coding-plan" })],
    )
    .await
    .unwrap_err();
    assert_eq!(rpc_message(&error), "zai_oauth_required");
    let error = call("getEnterpriseBalance", vec![]).await.unwrap_err();
    assert_eq!(rpc_message(&error), "bigmodel_oauth_required");
    let error = call("getEnterprisePricing", vec![json!({ "family": "zai" })])
        .await
        .unwrap_err();
    assert_eq!(rpc_message(&error), "zai_oauth_required");
    let error = call("checkPaypalSupport", vec![]).await.unwrap_err();
    assert_eq!(rpc_message(&error), "bigmodel_oauth_required");
    let error = call(
        "preview",
        vec![json!({ "providerId": "account:bigmodel-individual-coding-plan" })],
    )
    .await
    .unwrap_err();
    assert_eq!(rpc_message(&error), "bigmodel_oauth_required");

    // Unknown method error text.
    let error = call("noSuchMethod", vec![]).await.unwrap_err();
    assert_eq!(rpc_message(&error), "Method not found: noSuchMethod");

    // Unknown event error text (direct channel listen).
    let direct = CodingPlanSubscriptionChannel::new(Arc::clone(&service));
    let listen_error = match <dyn witcode_rpc::ServerChannel<()>>::listen(
        &direct,
        Arc::new(()),
        "onUnknown",
        witcode_rpc::Value::Undefined,
        Arc::new(|_| {}),
    ) {
        Ok(_) => panic!("unknown event must be rejected"),
        Err(error) => error,
    };
    assert_eq!(rpc_message(&listen_error), "Event not found: onUnknown");
}

#[tokio::test]
async fn coding_plan_authenticated_success_and_error_envelopes() {
    let tmp = TempDir::new("coding-plan-auth");
    let server =
        MockServer::start(
            |request| match (request.method.as_str(), request.path.as_str()) {
                ("POST", "/api/biz/pay/batch-preview") => {
                    assert_eq!(request.header("authorization"), Some("bm-access-token"));
                    assert_eq!(request.body_json(), json!({ "invitationCode": "INV-1" }));
                    MockResponse::json(
                        200,
                        json!({ "code": 200, "data": { "items": [{ "productId": "p1" }] } }),
                    )
                }
                ("POST", "/api/biz/pay/preview") => {
                    assert_eq!(request.header("authorization"), Some("bm-access-token"));
                    let body = request.body_json();
                    assert_eq!(body.get("productId"), Some(&json!("p1")));
                    assert_eq!(body.get("salesChannel"), Some(&json!("zcode")));
                    MockResponse::json(200, json!({ "code": 200, "data": { "price": 100 } }))
                }
                ("GET", "/api/biz/pay/check") => {
                    assert_eq!(request.header("authorization"), Some("bm-access-token"));
                    assert_eq!(request.query_value("bizId").as_deref(), Some("ORDER-1"));
                    MockResponse::json(200, json!({ "code": 200, "data": "paid" }))
                }
                ("POST", "/api/biz/pay/product/update/sign") => {
                    assert_eq!(request.header("authorization"), Some("bm-access-token"));
                    MockResponse::json(200, json!({ "code": 400, "msg": "sign failed" }))
                }
                ("POST", "/api/v1/zcode-plan/billing/claim") => {
                    assert_eq!(
                        request.header("authorization"),
                        Some("Bearer jwt-test-token")
                    );
                    assert_eq!(request.body_json(), json!({ "plan_id": "plan-1" }));
                    MockResponse::json(
                        200,
                        json!({
                            "code": 0,
                            "msg": "ok",
                            "data": {
                                "server_time": 1_700_000_000,
                                "plan": {
                                    "user_plan_id": "up-1",
                                    "plan_id": "plan-1",
                                    "status": "active",
                                    "starts_at": 1_700_000_000,
                                    "ends_at": 1_700_003_600,
                                    "entitlements": [{
                                        "entitlement_id": "ent-1",
                                        "show_name": "Tokens"
                                    }]
                                }
                            }
                        }),
                    )
                }
                _ => MockResponse::json(404, json!({ "error": "unexpected" })),
            },
        )
        .await;
    let creds = Arc::new(MemoryCredentialAccess::with_values(bigmodel_seed()));
    let service = service_with(
        &tmp,
        Arc::clone(&creds),
        &configure_env(&server),
        Vec::new(),
    );
    let harness = Harness::new().await;
    register_coding_plan_subscription_channel(&harness.server, Arc::clone(&service));
    let channel = harness
        .client
        .get_channel(CODING_PLAN_SUBSCRIPTION_CHANNEL_NAME);

    let result = to_json(
        &channel
            .call(
                "batchPreview",
                args(vec![json!({
                    "providerId": "account:bigmodel-individual-coding-plan",
                    "invitationCode": "INV-1"
                })]),
            )
            .await
            .unwrap(),
    );
    assert_eq!(result, json!({ "items": [{ "productId": "p1" }] }));

    let result = to_json(
        &channel
            .call(
                "preview",
                args(vec![json!({
                    "providerId": "account:bigmodel-individual-coding-plan",
                    "productId": "p1"
                })]),
            )
            .await
            .unwrap(),
    );
    assert_eq!(result, json!({ "price": 100 }));

    let result = to_json(
        &channel
            .call(
                "checkPayment",
                args(vec![json!({
                    "providerId": "account:bigmodel-individual-coding-plan",
                    "bizId": "ORDER-1"
                })]),
            )
            .await
            .unwrap(),
    );
    assert_eq!(result, json!({ "status": "paid" }));

    let result = to_json(
        &channel
            .call("claimManualPlan", args(vec![json!({ "planId": "plan-1" })]))
            .await
            .unwrap(),
    );
    assert_eq!(
        result,
        json!({
            "success": true,
            "code": 0,
            "message": "ok",
            "serverTime": 1_700_000_000_000.0f64,
            "plan": {
                "userPlanId": "up-1",
                "planId": "plan-1",
                "status": "active",
                "startsAt": 1_700_000_000,
                "endsAt": 1_700_003_600,
                "entitlements": [{ "entitlementId": "ent-1", "showName": "Tokens" }]
            }
        })
    );

    let error = channel
        .call(
            "updateSign",
            args(vec![
                json!({ "providerId": "account:bigmodel-individual-coding-plan", "bizId": "b1" }),
            ]),
        )
        .await
        .unwrap_err();
    assert_eq!(rpc_message(&error), "sign failed");

    let error = channel
        .call(
            "updateSign",
            args(vec![
                json!({ "providerId": "account:zai-individual-coding-plan", "bizId": "b1" }),
            ]),
        )
        .await
        .unwrap_err();
    assert_eq!(
        rpc_message(&error),
        "coding_plan_zai_overseas_payment_required"
    );
    let error = channel
        .call(
            "checkPaypalSupport",
            args(vec![
                json!({ "providerId": "account:bigmodel-individual-coding-plan" }),
            ]),
        )
        .await
        .unwrap_err();
    assert_eq!(
        rpc_message(&error),
        "coding_plan_zai_overseas_payment_required"
    );

    let recorded = server.requests();
    assert!(recorded
        .iter()
        .any(|request| request.path == "/api/biz/pay/batch-preview"));
    assert!(recorded
        .iter()
        .any(|request| request.path == "/api/v1/zcode-plan/billing/claim"));
}

#[tokio::test]
async fn coding_plan_zai_overseas_payment_and_system_busy_errors() {
    let tmp = TempDir::new("coding-plan-zai");
    let server =
        MockServer::start(
            |request| match (request.method.as_str(), request.path.as_str()) {
                ("GET", "/api/pay/paypal/isSupport") => {
                    assert_eq!(request.header("authorization"), Some("zai-access-token"));
                    MockResponse::json(200, json!({ "code": 200, "data": { "supported": true } }))
                }
                ("POST", "/api/pay/paypal/setupToken") => {
                    assert_eq!(request.header("authorization"), Some("zai-access-token"));
                    assert_eq!(
                        request.body_json(),
                        json!({ "returnUrl": "https://return.example" })
                    );
                    MockResponse::json(
                        200,
                        json!({ "code": 200, "data": { "token": "setup-token-1" } }),
                    )
                }
                _ => MockResponse::json(404, json!({ "error": "unexpected" })),
            },
        )
        .await;
    let zai_creds = Arc::new(MemoryCredentialAccess::with_values([
        ("oauth:active_provider", "zai"),
        ("oauth:session_revision", "rev-zai"),
        ("witcodejwt", "jwt-zai-token"),
        ("oauth:zai:access_token", "zai-access-token"),
        (
            "oauth:zai:user_info",
            r#"{"id":"zu1","username":"zai-user","displayName":"Zai User"}"#,
        ),
    ]));
    let zai_service = service_with(&tmp, zai_creds, &configure_env(&server), Vec::new());
    let harness = Harness::new().await;
    register_coding_plan_subscription_channel(&harness.server, Arc::clone(&zai_service));
    let channel = harness
        .client
        .get_channel(CODING_PLAN_SUBSCRIPTION_CHANNEL_NAME);

    let result = to_json(
        &channel
            .call(
                "checkPaypalSupport",
                args(vec![
                    json!({ "providerId": "account:zai-individual-coding-plan" }),
                ]),
            )
            .await
            .unwrap(),
    );
    assert_eq!(result, json!({ "supported": true }));

    let result = to_json(
        &channel
            .call(
                "createPaypalSetupToken",
                args(vec![json!({
                    "providerId": "account:zai-individual-coding-plan",
                    "returnUrl": "https://return.example"
                })]),
            )
            .await
            .unwrap(),
    );
    assert_eq!(result, json!({ "token": "setup-token-1" }));

    let error = channel
        .call(
            "updateSign",
            args(vec![
                json!({ "providerId": "account:zai-individual-coding-plan", "bizId": "b1" }),
            ]),
        )
        .await
        .unwrap_err();
    assert_eq!(
        rpc_message(&error),
        "coding_plan_zai_overseas_payment_required"
    );

    // HTML gateway failure normalizes to coding_plan_system_busy.
    let tmp_busy = TempDir::new("coding-plan-busy");
    let busy_server = MockServer::start(|_request| {
        MockResponse::html(
            502,
            "<!doctype html><html><head><title>502 Bad Gateway</title></head><body>bad gateway</body></html>",
        )
    })
    .await;
    let busy_creds = Arc::new(MemoryCredentialAccess::with_values(bigmodel_seed()));
    let busy_service = service_with(
        &tmp_busy,
        busy_creds,
        &configure_env(&busy_server),
        Vec::new(),
    );
    let busy_harness = Harness::new().await;
    register_coding_plan_subscription_channel(&busy_harness.server, Arc::clone(&busy_service));
    let busy_channel = busy_harness
        .client
        .get_channel(CODING_PLAN_SUBSCRIPTION_CHANNEL_NAME);
    let error = busy_channel
        .call(
            "batchPreview",
            args(vec![
                json!({ "providerId": "account:bigmodel-individual-coding-plan" }),
            ]),
        )
        .await
        .unwrap_err();
    assert_eq!(rpc_message(&error), "coding_plan_system_busy");
    let error = busy_channel
        .call("getStaticProducts", args(vec![]))
        .await
        .unwrap_err();
    assert_eq!(rpc_message(&error), "coding_plan_system_busy");

    // Client-config envelope failure is surfaced with the remote message.
    let tmp_env = TempDir::new("coding-plan-envelope");
    let env_server = MockServer::start(|_request| {
        MockResponse::json(
            200,
            json!({ "code": 400, "msg": "Config unavailable", "data": {} }),
        )
    })
    .await;
    let env_creds = Arc::new(MemoryCredentialAccess::new());
    let env_service = service_with(&tmp_env, env_creds, &configure_env(&env_server), Vec::new());
    let env_harness = Harness::new().await;
    register_coding_plan_subscription_channel(&env_harness.server, Arc::clone(&env_service));
    let env_channel = env_harness
        .client
        .get_channel(CODING_PLAN_SUBSCRIPTION_CHANNEL_NAME);
    let error = env_channel
        .call("getStaticProducts", args(vec![]))
        .await
        .unwrap_err();
    assert_eq!(rpc_message(&error), "Config unavailable");
}
