mod support;

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{json, Value as Json};
use support::*;
use witcode_oauth::oauth::providers::{AdapterFuture, OAuthProviderAdapter};
use witcode_oauth::oauth::{
    OAuthCallbackParams, OAuthProviderContext, OAuthProviderMeta, OAuthTokenSet, OAuthUserProfile,
};
use witcode_oauth::{
    register_all, register_oauth_channel, BotsService, CodingPlanSubscriptionService,
    MemoryCredentialAccess, OAuthService, OAuthServiceOptions, ServiceError, ServiceResult,
    OAUTH_CHANNEL_NAME, OAUTH_SESSION_EVENT,
};

fn build_service(
    tmp: &TempDir,
    creds: Arc<MemoryCredentialAccess>,
    env: Vec<(&str, String)>,
    extra: impl FnOnce(OAuthServiceOptions) -> OAuthServiceOptions,
) -> Arc<OAuthService> {
    let paths = paths_with_env(tmp.path(), env);
    let options = OAuthServiceOptions::new().paths(paths).credentials(creds);
    Arc::new(OAuthService::with_options(extra(options)))
}

#[tokio::test]
async fn oauth_channel_dispatches_queries_and_unknown_errors() {
    let tmp = TempDir::new("oauth-dispatch");
    let creds = Arc::new(MemoryCredentialAccess::new());
    let service = build_service(&tmp, Arc::clone(&creds), Vec::new(), |options| options);
    let harness = Harness::new().await;
    register_oauth_channel(&harness.server, Arc::clone(&service));
    let channel = harness.client.get_channel(OAUTH_CHANNEL_NAME);

    let providers = to_json(&channel.call("getProviders", args(vec![])).await.unwrap());
    let providers = providers.as_array().expect("providers array");
    assert_eq!(providers.len(), 3);
    let ids: Vec<&str> = providers
        .iter()
        .filter_map(|provider| provider.get("id").and_then(Json::as_str))
        .collect();
    assert_eq!(ids, vec!["bigmodel", "zai", "zai_cn"]);
    assert_eq!(
        providers[0].get("displayName").and_then(Json::as_str),
        Some("BigModel")
    );
    assert_eq!(
        providers[0].get("enabled").and_then(Json::as_bool),
        Some(true)
    );

    assert_eq!(
        to_json(
            &channel
                .call("getActiveProvider", args(vec![]))
                .await
                .unwrap()
        ),
        Json::Null
    );
    assert_eq!(
        to_json(
            &channel
                .call("getWebsiteSession", args(vec![]))
                .await
                .unwrap()
        ),
        Json::Null
    );
    assert_eq!(
        to_json(&channel.call("restoreSession", args(vec![])).await.unwrap()),
        Json::Null
    );
    assert_eq!(
        to_json(
            &channel
                .call("restoreCachedSession", args(vec![]))
                .await
                .unwrap()
        ),
        Json::Null
    );
    assert_eq!(
        to_json(
            &channel
                .call("restoreCachedSessionState", args(vec![]))
                .await
                .unwrap()
        ),
        json!({ "status": "signed-out" })
    );
    assert_eq!(
        to_json(
            &channel
                .call("getAccountAvailability", args(vec![]))
                .await
                .unwrap()
        ),
        json!({
            "loginProvider": null,
            "userId": null,
            "sessionRevision": null,
            "families": []
        })
    );
    assert_eq!(
        to_json(
            &channel
                .call("refreshAccountProfile", args(vec![]))
                .await
                .unwrap()
        ),
        json!({
            "loginProvider": null,
            "userId": null,
            "sessionRevision": null,
            "families": []
        })
    );
    assert!(matches!(
        channel.call("cancelPending", args(vec![])).await.unwrap(),
        witcode_rpc::Value::Undefined
    ));
    assert!(matches!(
        channel.call("logoutAll", args(vec![])).await.unwrap(),
        witcode_rpc::Value::Undefined
    ));

    let error = channel
        .call("noSuchMethod", args(vec![]))
        .await
        .unwrap_err();
    assert_eq!(rpc_message(&error), "Method not found: noSuchMethod");
    let direct = witcode_oauth::OAuthChannel::new(Arc::clone(&service));
    let listen_error = match <dyn witcode_rpc::ServerChannel<()>>::listen(
        &direct,
        Arc::new(()),
        "noSuchEvent",
        witcode_rpc::Value::Undefined,
        Arc::new(|_| {}),
    ) {
        Ok(_) => panic!("unknown event must be rejected"),
        Err(error) => error,
    };
    assert_eq!(rpc_message(&listen_error), "Event not found: noSuchEvent");
}

#[tokio::test]
async fn oauth_start_oauth_with_polling_completes_and_emits_session_event() {
    let tmp = TempDir::new("oauth-poll");
    let clock = TestClock::new(1_800_000_000_000);
    let poll_calls = Arc::new(AtomicUsize::new(0));
    let poll_calls_for_server = Arc::clone(&poll_calls);
    let server =
        MockServer::start(
            move |request| match (request.method.as_str(), request.path.as_str()) {
                ("POST", "/api/v1/oauth/cli/init") => {
                    let body = request.body_json();
                    assert_eq!(body, json!({ "provider": "bigmodel" }));
                    MockResponse::json(
                        200,
                        json!({
                            "code": 0,
                            "data": {
                                "flow_id": "flow-1",
                                "authorize_url": "https://witcode.example/login?state=state-poll-1",
                                "expires_at": 1_800_000_600,
                                "poll_interval_sec": 1
                            }
                        }),
                    )
                }
                ("GET", "/api/v1/oauth/cli/poll/flow-1") => {
                    let call = poll_calls_for_server.fetch_add(1, Ordering::SeqCst);
                    if call == 0 {
                        MockResponse::json(
                            200,
                            json!({ "code": 0, "data": { "status": "pending" } }),
                        )
                    } else {
                        MockResponse::json(
                            200,
                            json!({
                                "code": 0,
                                "data": {
                                    "status": "ready",
                                    "token": "jwt-poll-token",
                                    "user": {
                                        "user_id": "u-poll",
                                        "name": "Poll Tester",
                                        "email": "poll@example.com",
                                        "avatar": "https://example.com/poll.png"
                                    },
                                    "bigmodel": {
                                        "access_token": "poll-access-token",
                                        "refresh_token": "poll-refresh-token"
                                    }
                                }
                            }),
                        )
                    }
                }
                _ => MockResponse::json(404, json!({ "error": "unexpected" })),
            },
        )
        .await;
    let creds = Arc::new(MemoryCredentialAccess::new());
    let service = build_service(
        &tmp,
        Arc::clone(&creds),
        vec![("WITCODE_BASE_URL", server.base_url().to_owned())],
        |options| options.clock(clock.clone()),
    );
    let harness = Harness::new().await;
    register_oauth_channel(&harness.server, Arc::clone(&service));
    let channel = harness.client.get_channel(OAUTH_CHANNEL_NAME);
    let mut events = channel
        .listen(OAUTH_SESSION_EVENT, args(vec![]))
        .await
        .expect("listen onDidChangeSession");

    let started = to_json(
        &channel
            .call("startOAuthWithPolling", args(vec![json!("bigmodel")]))
            .await
            .unwrap(),
    );
    assert_eq!(
        started.get("provider").and_then(Json::as_str),
        Some("bigmodel")
    );
    assert_eq!(
        started.get("state").and_then(Json::as_str),
        Some("state-poll-1")
    );
    let authorize_url = started
        .get("authorizeUrl")
        .and_then(Json::as_str)
        .expect("authorizeUrl");
    assert!(authorize_url.contains("state=state-poll-1"));
    assert!(authorize_url.contains("redirect="));

    let first_poll = channel
        .call("pollPendingOAuth", args(vec![]))
        .await
        .unwrap();
    assert_eq!(to_json(&first_poll), Json::Null);
    clock.advance(1_000);
    let second_poll = to_json(
        &channel
            .call("pollPendingOAuth", args(vec![]))
            .await
            .unwrap(),
    );
    assert_eq!(
        second_poll,
        json!({
            "kind": "session",
            "provider": "bigmodel",
            "userInfo": {
                "id": "u-poll",
                "username": "Poll Tester",
                "displayName": "Poll Tester",
                "avatarUrl": "https://example.com/poll.png"
            }
        })
    );
    assert_eq!(recv_event(&mut events).await, json!("signed-in"));

    let requests = server.requests();
    let init = requests
        .iter()
        .find(|request| request.path == "/api/v1/oauth/cli/init")
        .expect("init request");
    let init_auth = init.header("authorization").expect("init auth");
    assert!(init_auth.starts_with("Bearer "));
    let init_token = init_auth.trim_start_matches("Bearer ").to_owned();
    assert_eq!(init_token.len(), 64);
    let polls: Vec<_> = requests
        .iter()
        .filter(|request| request.path == "/api/v1/oauth/cli/poll/flow-1")
        .collect();
    assert_eq!(polls.len(), 2);
    for poll in &polls {
        assert_eq!(poll.header("authorization"), Some(init_auth));
    }

    assert_eq!(
        to_json(
            &channel
                .call("getActiveProvider", args(vec![]))
                .await
                .unwrap()
        ),
        json!("bigmodel")
    );
    let snapshot = creds.snapshot();
    assert_eq!(
        snapshot
            .get("oauth:bigmodel:access_token")
            .map(String::as_str),
        Some("poll-access-token")
    );
    assert_eq!(
        snapshot
            .get("oauth:bigmodel:refresh_token")
            .map(String::as_str),
        Some("poll-refresh-token")
    );
    assert_eq!(
        snapshot.get("witcodejwt").map(String::as_str),
        Some("jwt-poll-token")
    );
    assert_eq!(
        snapshot.get("oauth:active_provider").map(String::as_str),
        Some("bigmodel")
    );

    let availability = to_json(
        &channel
            .call("getAccountAvailability", args(vec![]))
            .await
            .unwrap(),
    );
    assert_eq!(availability.get("loginProvider"), Some(&json!("bigmodel")));
    assert_eq!(availability.get("userId"), Some(&json!("u-poll")));
    assert_eq!(availability.get("families"), Some(&json!(["bigmodel"])));

    let restored = to_json(
        &channel
            .call("restoreCachedSessionState", args(vec![]))
            .await
            .unwrap(),
    );
    assert_eq!(restored.get("status"), Some(&json!("authenticated")));
    assert_eq!(restored.pointer("/userInfo/id"), Some(&json!("u-poll")));

    let website = to_json(
        &channel
            .call("getWebsiteSession", args(vec![]))
            .await
            .unwrap(),
    );
    assert_eq!(website.get("loginProvider"), Some(&json!("bigmodel")));
    assert_eq!(website.get("userId"), Some(&json!("u-poll")));
    assert_eq!(
        website.get("witcodeJwtToken"),
        Some(&json!("jwt-poll-token"))
    );
    assert_eq!(
        website.get("legacyOAuthToken"),
        Some(&json!("poll-access-token"))
    );
}

#[tokio::test]
async fn oauth_short_flow_callback_restore_refresh_profile_and_logout() {
    let tmp = TempDir::new("oauth-short");
    let server =
        MockServer::start(
            move |request| match (request.method.as_str(), request.path.as_str()) {
                ("POST", "/api/v1/oauth/token") => {
                    let body = request.body_json();
                    assert_eq!(body.get("provider"), Some(&json!("bigmodel")));
                    assert_eq!(body.get("code"), Some(&json!("auth-code-1")));
                    MockResponse::json(
                        200,
                        json!({
                            "code": 0,
                            "data": {
                                "token": "jwt-short-token",
                                "bigmodel": {
                                    "access_token": "bm-access-short",
                                    "refresh_token": "bm-refresh-short"
                                }
                            }
                        }),
                    )
                }
                ("GET", "/api/biz/customer/getCustomerInfo") => {
                    assert_eq!(request.header("authorization"), Some("bm-access-short"));
                    MockResponse::json(
                        200,
                        json!({
                            "data": {
                                "customerNumber": "cust-99",
                                "customerName": "Short Tester",
                                "avatar": "https://example.com/short.png"
                            }
                        }),
                    )
                }
                ("GET", "/api/v1/oauth/profile") => {
                    assert_eq!(
                        request.header("authorization"),
                        Some("Bearer jwt-short-token")
                    );
                    MockResponse::json(
                        200,
                        json!({
                            "code": 0,
                            "data": {
                                "user": { "user_id": "cust-99" },
                                "bigmodel": {
                                    "customer_id": "cust-99",
                                    "access_token": "linked-bm-access"
                                }
                            }
                        }),
                    )
                }
                _ => MockResponse::json(404, json!({ "error": "unexpected" })),
            },
        )
        .await;
    let creds = Arc::new(MemoryCredentialAccess::new());
    let service = build_service(
        &tmp,
        Arc::clone(&creds),
        vec![
            ("WITCODE_BASE_URL", server.base_url().to_owned()),
            ("BIGMODEL_API_BASE_URL", server.base_url().to_owned()),
        ],
        |options| options,
    );
    let harness = Harness::new().await;
    register_oauth_channel(&harness.server, Arc::clone(&service));
    let channel = harness.client.get_channel(OAUTH_CHANNEL_NAME);
    let mut events = channel
        .listen(OAUTH_SESSION_EVENT, args(vec![]))
        .await
        .expect("listen onDidChangeSession");

    let started = to_json(
        &channel
            .call("startOAuth", args(vec![json!("bigmodel")]))
            .await
            .unwrap(),
    );
    let state = started
        .get("state")
        .and_then(Json::as_str)
        .expect("state")
        .to_owned();
    let authorize_url = started
        .get("authorizeUrl")
        .and_then(Json::as_str)
        .expect("authorizeUrl");
    assert!(authorize_url.contains(&format!("state={state}")));
    assert!(authorize_url.contains("appId=zcode"));

    // Wrong state must fail without consuming the pending flow.
    let error = channel
        .call(
            "handleCallback",
            args(vec![json!("witcode://oauth/callback?code=bad&state=wrong")]),
        )
        .await
        .unwrap_err();
    assert_eq!(rpc_message(&error), "OAuth state 不匹配或已过期");

    let callback_url = format!("witcode://oauth/callback?authCode=auth-code-1&state={state}");
    let result = to_json(
        &channel
            .call("handleCallback", args(vec![json!(callback_url)]))
            .await
            .unwrap(),
    );
    assert_eq!(result.get("kind").and_then(Json::as_str), Some("session"));
    assert_eq!(
        result.get("provider").and_then(Json::as_str),
        Some("bigmodel")
    );
    assert_eq!(result.pointer("/userInfo/id"), Some(&json!("cust-99")));
    assert_eq!(
        result.pointer("/userInfo/username"),
        Some(&json!("Short Tester"))
    );
    assert_eq!(recv_event(&mut events).await, json!("signed-in"));
    assert_eq!(
        to_json(
            &channel
                .call("getActiveProvider", args(vec![]))
                .await
                .unwrap()
        ),
        json!("bigmodel")
    );

    // Duplicate callback returns the duplicate marker and does not re-exchange.
    let duplicate = to_json(
        &channel
            .call("handleCallback", args(vec![json!(callback_url)]))
            .await
            .unwrap(),
    );
    assert_eq!(
        duplicate,
        json!({ "kind": "duplicate", "provider": "bigmodel" })
    );
    let token_requests: Vec<_> = server
        .requests()
        .into_iter()
        .filter(|request| request.path == "/api/v1/oauth/token")
        .collect();
    assert_eq!(token_requests.len(), 1);
    let token_body = token_requests[0].body_json();
    assert_eq!(
        token_body.get("redirect_uri"),
        Some(&json!(format!(
            "{}/app/oauth/login?redirect=witcode%3A%2F%2Foauth%2Fcallback&app_version={}",
            server.base_url(),
            env!("CARGO_PKG_VERSION")
        )))
    );

    let snapshot = creds.snapshot();
    assert_eq!(
        snapshot
            .get("oauth:bigmodel:access_token")
            .map(String::as_str),
        Some("bm-access-short")
    );
    assert_eq!(
        snapshot
            .get("oauth:bigmodel:refresh_token")
            .map(String::as_str),
        Some("bm-refresh-short")
    );
    assert_eq!(
        snapshot.get("witcodejwt").map(String::as_str),
        Some("jwt-short-token")
    );

    // restoreSession revalidates through userinfo and returns the profile.
    let restored = to_json(&channel.call("restoreSession", args(vec![])).await.unwrap());
    assert_eq!(restored.get("id"), Some(&json!("cust-99")));
    assert_eq!(restored.get("displayName"), Some(&json!("Short Tester")));

    // Refresh profile via the website JWT and link BigModel material.
    let availability = to_json(
        &channel
            .call("refreshAccountProfile", args(vec![]))
            .await
            .unwrap(),
    );
    assert_eq!(availability.get("loginProvider"), Some(&json!("bigmodel")));
    assert_eq!(availability.get("userId"), Some(&json!("cust-99")));
    assert_eq!(availability.get("families"), Some(&json!(["bigmodel"])));
    assert_eq!(
        creds
            .snapshot()
            .get("oauth:linked_bigmodel")
            .map(|value| value.contains("linked-bm-access")),
        Some(true)
    );

    // Built-in adapters have no refresh-token exchange; error is explicit.
    let error = channel
        .call("refreshToken", args(vec![]))
        .await
        .unwrap_err();
    assert!(rpc_message(&error).contains("暂未提供 refresh token 交换接口"));

    let logout = channel
        .call("logout", args(vec![json!("bigmodel")]))
        .await
        .unwrap();
    assert!(matches!(logout, witcode_rpc::Value::Undefined));
    assert_eq!(recv_event(&mut events).await, json!("signed-out"));
    assert_eq!(
        to_json(
            &channel
                .call("getActiveProvider", args(vec![]))
                .await
                .unwrap()
        ),
        Json::Null
    );
    let snapshot = creds.snapshot();
    assert!(!snapshot.contains_key("oauth:active_provider"));
    assert!(!snapshot.contains_key("oauth:bigmodel:access_token"));
    assert!(!snapshot.contains_key("oauth:bigmodel:refresh_token"));
    assert!(!snapshot.contains_key("witcodejwt"));
}

struct RefreshableAdapter {
    refresh_calls: Arc<AtomicUsize>,
}

impl OAuthProviderAdapter for RefreshableAdapter {
    fn meta(&self) -> OAuthProviderMeta {
        OAuthProviderMeta {
            id: "bigmodel".to_owned(),
            display_name: "BigModel".to_owned(),
            enabled: true,
            order: -1,
        }
    }

    fn redirect_uri(&self) -> String {
        "witcode://oauth/callback".to_owned()
    }

    fn parse_callback_params(&self, url: &str) -> ServiceResult<OAuthCallbackParams> {
        let parsed = url::Url::parse(url).map_err(|error| ServiceError::new(error.to_string()))?;
        let mut code = None;
        let mut state = None;
        for (key, value) in parsed.query_pairs() {
            if key == "code" {
                code = Some(value.into_owned());
            } else if key == "state" {
                state = Some(value.into_owned());
            }
        }
        Ok(OAuthCallbackParams {
            state: state.ok_or_else(|| ServiceError::new("missing state"))?,
            code: code.ok_or_else(|| ServiceError::new("missing code"))?,
            attribution: None,
        })
    }

    fn build_authorize_url(&self, context: &OAuthProviderContext) -> ServiceResult<String> {
        Ok(format!(
            "https://refresh.example/authorize?state={}",
            context.state
        ))
    }

    fn exchange_token<'a>(
        &'a self,
        _params: &'a OAuthCallbackParams,
        _context: &'a OAuthProviderContext,
    ) -> AdapterFuture<'a, OAuthTokenSet> {
        Box::pin(async move {
            Ok(OAuthTokenSet {
                access_token: "initial-access".to_owned(),
                refresh_token: Some("initial-refresh".to_owned()),
                expires_at: None,
                witcode_jwt_token: Some("refresh-jwt".to_owned()),
                linked_big_model: None,
            })
        })
    }

    fn supports_user_info(&self) -> bool {
        true
    }

    fn fetch_user_info<'a>(
        &'a self,
        _token_set: &'a OAuthTokenSet,
        _context: &'a OAuthProviderContext,
    ) -> AdapterFuture<'a, OAuthUserProfile> {
        Box::pin(async move {
            Ok(OAuthUserProfile {
                id: "u-refresh".to_owned(),
                username: "refresher".to_owned(),
                display_name: "Refresher".to_owned(),
                avatar_url: None,
                raw_profile: None,
            })
        })
    }

    fn supports_refresh_token(&self) -> bool {
        true
    }

    fn refresh_token<'a>(
        &'a self,
        _token_set: &'a OAuthTokenSet,
        _context: &'a OAuthProviderContext,
    ) -> AdapterFuture<'a, OAuthTokenSet> {
        self.refresh_calls.fetch_add(1, Ordering::SeqCst);
        Box::pin(async move {
            Ok(OAuthTokenSet {
                access_token: "refreshed-access".to_owned(),
                refresh_token: Some("refreshed-refresh".to_owned()),
                expires_at: None,
                witcode_jwt_token: None,
                linked_big_model: None,
            })
        })
    }
}

#[tokio::test]
async fn oauth_refresh_token_and_logout_all_with_injected_adapter() {
    let tmp = TempDir::new("oauth-refresh");
    let refresh_calls = Arc::new(AtomicUsize::new(0));
    let adapter = Arc::new(RefreshableAdapter {
        refresh_calls: Arc::clone(&refresh_calls),
    });
    let creds = Arc::new(MemoryCredentialAccess::with_values([
        ("oauth:active_provider", "bigmodel"),
        ("oauth:session_revision", "rev-1"),
        ("witcodejwt", "refresh-jwt"),
        ("oauth:bigmodel:access_token", "initial-access"),
        ("oauth:bigmodel:refresh_token", "initial-refresh"),
        (
            "oauth:bigmodel:user_info",
            r#"{"id":"u-refresh","username":"refresher","displayName":"Refresher"}"#,
        ),
    ]));
    let service = build_service(&tmp, Arc::clone(&creds), Vec::new(), |options| {
        options.adapter(adapter)
    });
    let harness = Harness::new().await;
    register_oauth_channel(&harness.server, Arc::clone(&service));
    let channel = harness.client.get_channel(OAUTH_CHANNEL_NAME);
    let mut events = channel
        .listen(OAUTH_SESSION_EVENT, args(vec![]))
        .await
        .expect("listen onDidChangeSession");

    let result = channel.call("refreshToken", args(vec![])).await.unwrap();
    assert!(matches!(result, witcode_rpc::Value::Undefined));
    assert_eq!(refresh_calls.load(Ordering::SeqCst), 1);
    let snapshot = creds.snapshot();
    assert_eq!(
        snapshot
            .get("oauth:bigmodel:access_token")
            .map(String::as_str),
        Some("refreshed-access")
    );
    assert_eq!(
        snapshot
            .get("oauth:bigmodel:refresh_token")
            .map(String::as_str),
        Some("refreshed-refresh")
    );
    assert_eq!(
        snapshot.get("witcodejwt").map(String::as_str),
        Some("refresh-jwt")
    );
    assert_ne!(
        snapshot.get("oauth:session_revision").map(String::as_str),
        Some("rev-1")
    );

    assert_eq!(
        to_json(
            &channel
                .call("getActiveProvider", args(vec![]))
                .await
                .unwrap()
        ),
        json!("bigmodel")
    );
    let logout_all = channel.call("logoutAll", args(vec![])).await.unwrap();
    assert!(matches!(logout_all, witcode_rpc::Value::Undefined));
    assert_eq!(recv_event(&mut events).await, json!("signed-out"));
    assert_eq!(
        to_json(
            &channel
                .call("getActiveProvider", args(vec![]))
                .await
                .unwrap()
        ),
        Json::Null
    );
    let snapshot = creds.snapshot();
    assert!(!snapshot.contains_key("oauth:active_provider"));
    assert!(!snapshot.contains_key("oauth:bigmodel:access_token"));
    assert!(!snapshot.contains_key("oauth:bigmodel:refresh_token"));
    assert!(!snapshot.contains_key("witcodejwt"));

    // Logging out with no active session is an idempotent no-op.
    assert!(matches!(
        channel.call("logout", args(vec![])).await.unwrap(),
        witcode_rpc::Value::Undefined
    ));
    assert_eq!(
        to_json(
            &channel
                .call("getActiveProvider", args(vec![]))
                .await
                .unwrap()
        ),
        Json::Null
    );
}

#[tokio::test]
async fn register_all_registers_three_channels_on_one_server() {
    let tmp = TempDir::new("oauth-register-all");
    let creds = Arc::new(MemoryCredentialAccess::new());
    let paths = test_paths(tmp.path());
    let oauth = Arc::new(OAuthService::with_options(
        OAuthServiceOptions::new()
            .paths(paths.clone())
            .credentials(Arc::clone(&creds) as Arc<dyn witcode_oauth::CredentialAccess>),
    ));
    let coding_plan = Arc::new(CodingPlanSubscriptionService::with_options(
        witcode_oauth::CodingPlanSubscriptionServiceOptions::new()
            .paths(paths.clone())
            .credentials(Arc::clone(&creds) as Arc<dyn witcode_oauth::CredentialAccess>),
    ));
    let bots = Arc::new(BotsService::with_options(
        witcode_oauth::BotsServiceOptions::new(paths).credentials(creds),
    ));
    let harness = Harness::new().await;
    register_all(&harness.server, oauth, coding_plan, bots);
    assert_eq!(
        witcode_oauth::implemented_channel_names(),
        ["oauth", "coding-plan-subscription", "bots"]
    );
    let oauth_channel = harness.client.get_channel(OAUTH_CHANNEL_NAME);
    let providers = to_json(
        &oauth_channel
            .call("getProviders", args(vec![]))
            .await
            .unwrap(),
    );
    assert_eq!(providers.as_array().map(Vec::len), Some(3));
    let bots_channel = harness.client.get_channel(witcode_oauth::BOTS_CHANNEL_NAME);
    let config = to_json(&bots_channel.call("getConfig", args(vec![])).await.unwrap());
    assert_eq!(config, json!({ "version": 3, "bots": [] }));
    let plan_channel = harness
        .client
        .get_channel(witcode_oauth::CODING_PLAN_SUBSCRIPTION_CHANNEL_NAME);
    let error = plan_channel
        .call(
            "batchPreview",
            args(vec![
                json!({ "providerId": "account:bigmodel-individual-coding-plan" }),
            ]),
        )
        .await
        .unwrap_err();
    assert_eq!(rpc_message(&error), "bigmodel_oauth_required");
}

#[tokio::test]
async fn oauth_cancel_pending_invalidates_the_started_flow() {
    let tmp = TempDir::new("oauth-cancel");
    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as i64)
        .unwrap_or(0);
    let service = build_service(
        &tmp,
        Arc::new(MemoryCredentialAccess::new()),
        vec![
            ("WITCODE_BASE_URL", "http://127.0.0.1:9".to_owned()),
            ("BIGMODEL_API_BASE_URL", "http://127.0.0.1:9".to_owned()),
        ],
        |options| options.clock(TestClock::new(now_ms)),
    );
    let harness = Harness::new().await;
    register_oauth_channel(&harness.server, Arc::clone(&service));
    let channel = harness.client.get_channel(OAUTH_CHANNEL_NAME);
    let started = to_json(
        &channel
            .call("startOAuth", args(vec![json!("bigmodel")]))
            .await
            .unwrap(),
    );
    let state = started
        .get("state")
        .and_then(Json::as_str)
        .expect("state")
        .to_owned();
    assert!(matches!(
        channel
            .call("cancelPending", args(vec![json!("bigmodel")]))
            .await
            .unwrap(),
        witcode_rpc::Value::Undefined
    ));
    let error = channel
        .call(
            "handleCallback",
            args(vec![json!(format!(
                "witcode://oauth/callback?code=abc&state={state}"
            ))]),
        )
        .await
        .unwrap_err();
    assert_eq!(rpc_message(&error), "OAuth state 不匹配或已过期");
}
