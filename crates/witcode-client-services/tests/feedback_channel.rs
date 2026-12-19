mod common;

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use base64::Engine;
use common::{
    args, json_i64, json_str, rpc_error, to_json, unzip_store_only, wait_for_requests, Harness,
    MockRequest, MockResponse, MockServer, TempDir,
};
use reqwest::Client;
use serde_json::{json, Value as Json};
use witcode_client_services::credentials::{CredentialAccess, MemoryCredentialAccess};
use witcode_client_services::feedback::{
    FeedbackChannel, FeedbackService, FeedbackServiceOptions, FullArchiveHook, PreparedLogArchive,
};
use witcode_client_services::register_feedback_channel;
use witcode_client_services::settings::SettingsSnapshot;
use witcode_rpc::{EventSubscription, ServerChannel, Value};
use witcode_shared::channels::service_channels::FEEDBACK;
use witcode_storage::paths::{WitcodeEnv, WitcodePaths};

fn test_http_client() -> Client {
    Client::builder()
        .no_proxy()
        .build()
        .expect("build test http client")
}

fn test_env() -> WitcodeEnv {
    WitcodeEnv::from_pairs(Vec::<(String, String)>::new())
}

fn fixed_now(ms: i64) -> Arc<dyn Fn() -> i64 + Send + Sync> {
    Arc::new(move || ms)
}

fn system_now() -> Arc<dyn Fn() -> i64 + Send + Sync> {
    Arc::new(|| {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_millis() as i64)
            .unwrap_or(0)
    })
}

fn build_service(
    temp: &TempDir,
    env: WitcodeEnv,
    credentials: Arc<dyn CredentialAccess>,
    base_url: &str,
    now: Arc<dyn Fn() -> i64 + Send + Sync>,
) -> Arc<FeedbackService> {
    let paths = WitcodePaths::with_env_and_base(env.clone(), temp.path());
    Arc::new(FeedbackService::new(
        FeedbackServiceOptions::new(paths)
            .with_env(env)
            .with_credentials(credentials)
            .with_http_client(test_http_client())
            .with_base_url(base_url)
            .with_settings(SettingsSnapshot::default())
            .with_now(now),
    ))
}

async fn collect_until(
    subscription: &mut EventSubscription,
    done: impl Fn(&Json) -> bool,
) -> Vec<Json> {
    let mut events = Vec::new();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            break;
        }
        match tokio::time::timeout(remaining, subscription.recv()).await {
            Ok(Some(value)) => {
                let event = to_json(&value);
                let finished = done(&event);
                events.push(event);
                if finished {
                    break;
                }
            }
            _ => break,
        }
    }
    events
}

fn oss_credential(host: &str, attachment_id: &str, max_size: i64) -> Json {
    json!({
        "attachment_id": attachment_id,
        "max_size": max_size,
        "callback": {
            "url": "https://callback.example/hook",
            "body": "{\"ok\":true}",
            "content_type": "application/json"
        },
        "oss": {
            "host": format!("{host}/oss-upload"),
            "path": format!("feedback/{attachment_id}"),
            "policy": "cG9saWN5",
            "x_oss_signature": "sig=\"quoted\"",
            "x_oss_signature_version": "OSS4-HMAC-SHA256",
            "x_oss_credential": "cred-1",
            "x_oss_security_token": "sec-1",
            "x_oss_date": "20260115T000000Z"
        }
    })
}

fn host_from_request(request: &MockRequest) -> String {
    format!("http://{}", request.header("host").unwrap_or("127.0.0.1"))
}

#[tokio::test]
async fn device_snapshot_and_unknown_entries() {
    let temp = TempDir::new("feedback-device");
    let server = MockServer::start(|_| MockResponse::text(500, "unexpected")).await;
    let harness = Harness::new().await;
    let service = build_service(
        &temp,
        test_env(),
        Arc::new(MemoryCredentialAccess::new()),
        &server.base_url,
        fixed_now(1_700_000_000_000),
    );
    register_feedback_channel(&harness.server, Arc::clone(&service));
    let channel = harness.channel(FEEDBACK);

    let snapshot = to_json(
        &channel
            .call("getDeviceSnapshot", args(vec![]))
            .await
            .expect("device snapshot"),
    );
    assert_eq!(
        json_str(&snapshot, "/appVersion"),
        env!("CARGO_PKG_VERSION")
    );
    assert_eq!(json_str(&snapshot, "/buildCommitId"), "unknown");
    assert_eq!(json_str(&snapshot, "/buildTime"), "unknown");
    assert!(!json_str(&snapshot, "/osType").is_empty());
    assert!(!json_str(&snapshot, "/osPlatform").is_empty());
    assert!(!json_str(&snapshot, "/osArch").is_empty());
    assert!(snapshot.get("nodeVersion").is_none());

    let error = channel
        .call("nope", args(vec![]))
        .await
        .expect_err("unknown method");
    assert_eq!(rpc_error(&error).message, "Method not found: nope");
    let direct = FeedbackChannel::new(service);
    let error = ServerChannel::<String>::listen(
        &direct,
        Arc::new("ctx".to_owned()),
        "nope",
        args(vec![]),
        Arc::new(|_| {}),
    )
    .err()
    .expect("unknown event must be rejected");
    assert_eq!(rpc_error(&error).message, "Event not found: nope");
    assert_eq!(server.request_count(), 0);
}

#[tokio::test]
async fn list_returns_empty_without_credentials_and_filters_with_jwt() {
    let server = MockServer::start(|request: &MockRequest| {
        if request.path() == "/feedback/ticket" && request.method == "GET" {
            return MockResponse::json(
                200,
                json!({
                    "code": 0,
                    "data": {
                        "items": [
                            {
                                "ticket_id": "t1",
                                "title": " Hello ",
                                "status": "closed",
                                "created_at": 1700000000,
                                "updated_at": "2024-01-01T00:00:00"
                            },
                            {
                                "ticket_id": "t2",
                                "title": "World",
                                "status": "open",
                                "created_at": 1700000100,
                                "type": "feature"
                            }
                        ],
                        "total": 2
                    }
                }),
            );
        }
        MockResponse::text(404, "not found")
    })
    .await;

    let temp = TempDir::new("feedback-list");
    let no_creds_harness = Harness::new().await;
    register_feedback_channel(
        &no_creds_harness.server,
        build_service(
            &temp,
            test_env(),
            Arc::new(MemoryCredentialAccess::new()),
            &server.base_url,
            fixed_now(1_700_000_000_000),
        ),
    );
    let empty = to_json(
        &no_creds_harness
            .channel(FEEDBACK)
            .call("list", args(vec![]))
            .await
            .expect("anonymous list"),
    );
    assert_eq!(empty, json!({ "items": [], "total": 0 }));
    assert_eq!(server.request_count(), 0);

    let harness = Harness::new().await;
    register_feedback_channel(
        &harness.server,
        build_service(
            &temp,
            test_env(),
            Arc::new(MemoryCredentialAccess::with_values([(
                "witcodejwt",
                "jwt-1",
            )])),
            &server.base_url,
            fixed_now(1_700_000_000_000),
        ),
    );
    let channel = harness.channel(FEEDBACK);
    let filtered = to_json(
        &channel
            .call(
                "list",
                args(vec![json!({ "limit": 2, "offset": 1, "status": "已归档" })]),
            )
            .await
            .expect("filtered list"),
    );
    assert_eq!(filtered["total"], json!(1));
    let items = filtered["items"].as_array().unwrap();
    assert_eq!(items.len(), 1);
    assert_eq!(items[0]["id"], json!("t1"));
    assert_eq!(items[0]["title"], json!("Hello"));
    assert_eq!(items[0]["type"], json!("bug"));
    assert_eq!(items[0]["status"], json!("已归档"));
    assert_eq!(items[0]["created_at"], json!("2023-11-14T22:13:20.000Z"));
    assert_eq!(items[0]["updated_at"], json!("2024-01-01T00:00:00Z"));

    let requests = server.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].method, "GET");
    assert_eq!(requests[0].path(), "/feedback/ticket");
    assert_eq!(requests[0].query(), "limit=2&offset=1");
    assert_eq!(requests[0].header("authorization"), Some("Bearer jwt-1"));
    assert!(requests[0]
        .header("x-request-id")
        .map(|value| !value.is_empty())
        .unwrap_or(false));

    let submitted = to_json(
        &channel
            .call("list", args(vec![json!({ "status": "已提交" })]))
            .await
            .expect("status filter list"),
    );
    assert_eq!(submitted["total"], json!(1));
    assert_eq!(submitted["items"][0]["id"], json!("t2"));
    let requests = server.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[1].path(), "/feedback/ticket");
    assert!(requests[1].query().is_empty());
}

#[tokio::test]
async fn create_anonymous_issues_access_token_redacts_and_maps_detail() {
    let temp = TempDir::new("feedback-create-anon");
    let server = MockServer::start(|request: &MockRequest| match request.path() {
        "/feedback/access-token" => {
            assert_eq!(request.method, "POST");
            assert_eq!(request.header("authorization"), None);
            assert_eq!(request.header("x-feedback-accesstoken"), None);
            MockResponse::json(
                200,
                json!({ "code": 0, "data": { "access_token": "anon-1" } }),
            )
        }
        "/feedback/ticket" => {
            assert_eq!(request.method, "POST");
            MockResponse::json(
                200,
                json!({
                    "code": 0,
                    "data": {
                        "ticket_id": "tk-1",
                        "status": "submitted",
                        "created_at": 1700000000,
                        "updated_at": null
                    }
                }),
            )
        }
        _ => MockResponse::text(404, "not found"),
    })
    .await;
    let credentials = Arc::new(MemoryCredentialAccess::new());
    let env = WitcodeEnv::from_pairs([("WITCODE_ENV", "beta")]);
    let harness = Harness::new().await;
    register_feedback_channel(
        &harness.server,
        build_service(
            &temp,
            env,
            credentials.clone(),
            &server.base_url,
            fixed_now(1_700_000_000_000),
        ),
    );
    let channel = harness.channel(FEEDBACK);
    let input = json!({
        "title": " Crash with token=secret123 ",
        "description": "Line1 apiKey=abc123 password=hunter2",
        "type": "bug",
        "severity": "P2-中",
        "module": "chat",
        "framework": "witcode-agent",
        "source": "desktop",
        "contact": { "email": "a@b.com" },
        "locale": "zh-CN"
    });
    let detail = to_json(
        &channel
            .call("create", args(vec![input.clone()]))
            .await
            .expect("anonymous create"),
    );
    assert_eq!(detail["id"], json!("tk-1"));
    assert_eq!(detail["title"], input["title"]);
    assert_eq!(detail["description"], input["description"]);
    assert_eq!(detail["type"], json!("bug"));
    assert_eq!(detail["status"], json!("已提交"));
    assert_eq!(detail["created_at"], json!("2023-11-14T22:13:20.000Z"));
    assert_eq!(detail["updated_at"], json!("2023-11-14T22:13:20.000Z"));
    assert_eq!(detail["severity"], json!("P2-中"));
    assert_eq!(detail["module"], json!("chat"));
    assert_eq!(detail["framework"], json!("witcode-agent"));
    assert_eq!(detail["reporter"], Json::Null);
    assert_eq!(detail["attachments"], json!([]));
    assert_eq!(detail["comments"], json!([]));
    assert_eq!(detail["events"], json!([]));
    assert_eq!(
        detail["device"]["appVersion"],
        json!(env!("CARGO_PKG_VERSION"))
    );

    let requests = server.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0].path(), "/feedback/access-token");
    let ticket_request = &requests[1];
    assert_eq!(ticket_request.path(), "/feedback/ticket");
    assert_eq!(ticket_request.header("authorization"), None);
    assert_eq!(
        ticket_request.header("x-feedback-accesstoken"),
        Some("anon-1")
    );
    assert_eq!(
        ticket_request.header("content-type"),
        Some("application/json")
    );
    assert_eq!(ticket_request.header("accept-language"), Some("zh-CN"));
    assert!(ticket_request
        .header("x-request-id")
        .map(|value| !value.is_empty())
        .unwrap_or(false));

    let body = ticket_request.json();
    let title = body["title"].as_str().unwrap();
    assert!(title.contains("[REDACTED]"), "title was {title}");
    assert!(!title.contains("secret123"), "title was {title}");
    let description = body["content"]["description"].as_str().unwrap();
    assert!(
        description.contains("[REDACTED]"),
        "description was {description}"
    );
    assert!(
        !description.contains("abc123"),
        "description was {description}"
    );
    assert!(
        !description.contains("hunter2"),
        "description was {description}"
    );
    assert_eq!(body["content"]["category"], json!("bug"));
    assert_eq!(body["content"]["function"], json!("chat"));
    assert_eq!(body["content"]["severity"], json!("P2-中"));
    assert_eq!(body["contact"], json!({ "email": "a@b.com" }));
    let environment = &body["environment"];
    assert_eq!(environment["app_version"], json!(env!("CARGO_PKG_VERSION")));
    assert_eq!(environment["release_channel"], json!("beta"));
    assert!(environment["platform"]
        .as_str()
        .map(|value| value.contains('-'))
        .unwrap_or(false));
    assert!(environment["os_category"].is_string());
    assert!(environment["os_version"].is_string());
    assert_eq!(environment["agent_framework"], json!("witcode-agent"));
    assert_eq!(environment["source"], json!("desktop"));
    assert_eq!(
        environment["os_type"], detail["device"]["osType"],
        "environment should carry the built device snapshot"
    );

    let snapshot = credentials.snapshot();
    assert_eq!(
        snapshot
            .get("witcodefeedbackaccesstoken")
            .map(String::as_str),
        Some("anon-1")
    );
}

#[tokio::test]
async fn create_signed_in_uses_jwt_and_custom_device() {
    let temp = TempDir::new("feedback-create-jwt");
    let server = MockServer::start(|request: &MockRequest| {
        if request.path() == "/feedback/ticket" {
            assert_eq!(request.header("authorization"), Some("Bearer jwt-9"));
            assert_eq!(request.header("x-feedback-accesstoken"), None);
            return MockResponse::json(
                200,
                json!({
                    "code": 0,
                    "data": {
                        "ticket_id": "tk-9",
                        "status": "open",
                        "created_at": 1710000000,
                        "updated_at": 1710000000
                    }
                }),
            );
        }
        MockResponse::text(404, "not found")
    })
    .await;
    let harness = Harness::new().await;
    register_feedback_channel(
        &harness.server,
        build_service(
            &temp,
            test_env(),
            Arc::new(MemoryCredentialAccess::with_values([(
                "witcodejwt",
                "jwt-9",
            )])),
            &server.base_url,
            fixed_now(1_700_000_000_000),
        ),
    );
    let device = json!({
        "appVersion": "4.2.0",
        "osPlatform": "darwin",
        "osArch": "arm64",
        "osVersion": "14.0",
        "agentFramework": "witcode-agent",
        "agentModel": "glm-4.6"
    });
    let reporter = json!({ "name": "Alice", "email": "alice@example.com" });
    let detail = to_json(
        &harness
            .channel(FEEDBACK)
            .call(
                "create",
                args(vec![json!({
                    "title": "Feature request",
                    "description": "Please add dark mode",
                    "type": "feature",
                    "reporter": reporter,
                    "device": device
                })]),
            )
            .await
            .expect("signed in create"),
    );
    assert_eq!(detail["id"], json!("tk-9"));
    assert_eq!(detail["type"], json!("feature"));
    assert_eq!(detail["status"], json!("已提交"));
    assert_eq!(detail["reporter"], reporter);
    assert_eq!(detail["device"], device);
    assert_eq!(detail["created_at"], json!("2024-03-09T16:00:00.000Z"));
    assert_eq!(detail["updated_at"], json!("2024-03-09T16:00:00.000Z"));

    let requests = server.requests();
    assert_eq!(requests.len(), 1);
    let body = requests[0].json();
    let environment = &body["environment"];
    assert_eq!(environment["platform"], json!("darwin-aarch64"));
    assert_eq!(environment["os_category"], json!("darwin"));
    assert_eq!(environment["os_version"], json!("14.0"));
    assert_eq!(environment["agent_framework"], json!("witcode-agent"));
    assert_eq!(environment["agent_model"], json!("glm-4.6"));
    assert_eq!(environment["release_channel"], json!("stable"));
    assert_eq!(environment["app_version"], json!("4.2.0"));
}

#[tokio::test]
async fn create_retries_once_after_invalid_access_token_and_surfaces_api_errors() {
    let temp = TempDir::new("feedback-create-retry");
    let tokens = Arc::new(Mutex::new(Vec::<String>::new()));
    let tokens_for_handler = Arc::clone(&tokens);
    let server = MockServer::start(move |request: &MockRequest| match request.path() {
        "/feedback/access-token" => MockResponse::json(
            200,
            json!({ "code": 0, "data": { "access_token": "new-token" } }),
        ),
        "/feedback/ticket" => {
            let token = request
                .header("x-feedback-accesstoken")
                .unwrap_or("")
                .to_owned();
            tokens_for_handler.lock().unwrap().push(token.clone());
            if token == "stale-token" {
                MockResponse::json(200, json!({ "code": 3601, "msg": "invalid token" }))
            } else {
                MockResponse::json(
                    200,
                    json!({
                        "code": 0,
                        "data": {
                            "ticket_id": "tk-2",
                            "status": "submitted",
                            "created_at": 1700000000
                        }
                    }),
                )
            }
        }
        _ => MockResponse::text(404, "not found"),
    })
    .await;
    let credentials = Arc::new(MemoryCredentialAccess::with_values([(
        "witcodefeedbackaccesstoken",
        "stale-token",
    )]));
    let harness = Harness::new().await;
    register_feedback_channel(
        &harness.server,
        build_service(
            &temp,
            test_env(),
            credentials.clone(),
            &server.base_url,
            fixed_now(1_700_000_000_000),
        ),
    );
    let detail = to_json(
        &harness
            .channel(FEEDBACK)
            .call(
                "create",
                args(vec![json!({
                    "title": "Hi",
                    "description": "Body",
                    "type": "bug"
                })]),
            )
            .await
            .expect("create after token retry"),
    );
    assert_eq!(detail["id"], json!("tk-2"));
    let requests = server.requests();
    assert_eq!(requests.len(), 3);
    assert_eq!(requests[0].path(), "/feedback/ticket");
    assert_eq!(requests[1].path(), "/feedback/access-token");
    assert_eq!(requests[2].path(), "/feedback/ticket");
    assert_eq!(
        *tokens.lock().unwrap(),
        vec!["stale-token".to_owned(), "new-token".to_owned()]
    );
    assert_eq!(
        credentials
            .snapshot()
            .get("witcodefeedbackaccesstoken")
            .map(String::as_str),
        Some("new-token")
    );

    // A non-token business error propagates as FeedbackApiError and keeps the stored token.
    let failing_server = MockServer::start(|request: &MockRequest| {
        if request.path() == "/feedback/ticket" {
            return MockResponse::json(200, json!({ "code": 4001, "msg": "bad request" }));
        }
        MockResponse::text(404, "not found")
    })
    .await;
    let failing_credentials = Arc::new(MemoryCredentialAccess::with_values([(
        "witcodefeedbackaccesstoken",
        "keep-me",
    )]));
    let failing_harness = Harness::new().await;
    register_feedback_channel(
        &failing_harness.server,
        build_service(
            &temp,
            test_env(),
            failing_credentials.clone(),
            &failing_server.base_url,
            fixed_now(1_700_000_000_000),
        ),
    );
    let error = failing_harness
        .channel(FEEDBACK)
        .call(
            "create",
            args(vec![
                json!({ "title": "x", "description": "y", "type": "bug" }),
            ]),
        )
        .await
        .expect_err("business error");
    let rpc = rpc_error(&error);
    assert_eq!(rpc.name, "FeedbackApiError");
    assert_eq!(rpc.message, "bad request");
    assert_eq!(rpc.code, Some(Value::Int(4001)));
    assert_eq!(
        failing_credentials
            .snapshot()
            .get("witcodefeedbackaccesstoken")
            .map(String::as_str),
        Some("keep-me")
    );

    // A second 3601 after retry deletes the newly issued token and fails.
    let always_invalid_server = MockServer::start(|request: &MockRequest| match request.path() {
        "/feedback/access-token" => MockResponse::json(
            200,
            json!({ "code": 0, "data": { "access_token": "still-bad" } }),
        ),
        "/feedback/ticket" => {
            MockResponse::json(200, json!({ "code": 3601, "msg": "invalid token" }))
        }
        _ => MockResponse::text(404, "not found"),
    })
    .await;
    let retry_credentials = Arc::new(MemoryCredentialAccess::with_values([(
        "witcodefeedbackaccesstoken",
        "old-bad",
    )]));
    let retry_harness = Harness::new().await;
    register_feedback_channel(
        &retry_harness.server,
        build_service(
            &temp,
            test_env(),
            retry_credentials.clone(),
            &always_invalid_server.base_url,
            fixed_now(1_700_000_000_000),
        ),
    );
    let error = retry_harness
        .channel(FEEDBACK)
        .call(
            "create",
            args(vec![
                json!({ "title": "x", "description": "y", "type": "bug" }),
            ]),
        )
        .await
        .expect_err("still invalid");
    let rpc = rpc_error(&error);
    assert_eq!(rpc.name, "FeedbackApiError");
    assert_eq!(rpc.code, Some(Value::Int(3601)));
    assert!(!retry_credentials
        .snapshot()
        .contains_key("witcodefeedbackaccesstoken"));
}

#[tokio::test]
async fn cancel_create_aborts_pending_request() {
    let temp = TempDir::new("feedback-cancel-create");
    let server = MockServer::start(|request: &MockRequest| {
        if request.path() == "/feedback/ticket" {
            return MockResponse::json(
                200,
                json!({
                    "code": 0,
                    "data": {
                        "ticket_id": "tk-slow",
                        "status": "submitted",
                        "created_at": 1700000000
                    }
                }),
            )
            .with_delay(Duration::from_secs(3));
        }
        MockResponse::text(404, "not found")
    })
    .await;
    let harness = Harness::new().await;
    register_feedback_channel(
        &harness.server,
        build_service(
            &temp,
            test_env(),
            Arc::new(MemoryCredentialAccess::with_values([(
                "witcodejwt",
                "jwt-op",
            )])),
            &server.base_url,
            fixed_now(1_700_000_000_000),
        ),
    );
    let channel = harness.channel(FEEDBACK);
    let call_channel = channel.clone();
    let task = tokio::spawn(async move {
        call_channel
            .call(
                "create",
                args(vec![
                    json!({ "title": "Slow", "description": "Slow", "type": "bug" }),
                    json!({ "operationId": "op-1" }),
                ]),
            )
            .await
    });
    wait_for_requests(&server, 1).await;

    let canceled = channel
        .call("cancelCreate", args(vec![json!("op-1")]))
        .await
        .expect("cancelCreate");
    assert_eq!(canceled, Value::Undefined);
    let result = tokio::time::timeout(Duration::from_secs(2), task)
        .await
        .expect("create task should finish after cancel")
        .expect("join");
    let error = result.expect_err("create should be aborted");
    let rpc = rpc_error(&error);
    assert_eq!(rpc.name, "AbortError");
    assert_eq!(rpc.message, "This operation was aborted");

    let blank = channel
        .call("cancelCreate", args(vec![json!("   ")]))
        .await
        .expect("blank cancel");
    assert_eq!(blank, Value::Undefined);
}

#[tokio::test]
async fn get_maps_ticket_detail_and_encodes_id() {
    let temp = TempDir::new("feedback-get-detail");
    let ticket = json!({
        "ticket_id": "ticket 1/2",
        "title": " Login broken ",
        "status": "open",
        "created_at": 1700000000,
        "updated_at": null,
        "content": {
            "category": "usage",
            "description": " detail with token=secret ",
            "severity": "P2-中"
        },
        "environment": {
            "app_version": "4.2.0",
            "os_platform": "darwin",
            "os_arch": "arm64",
            "os_release": "23.0",
            "os_version": "14.0",
            "agent_model_option_count": 3,
            "agent_model_options_preview": ["glm-4.6", 1, null, "glm-4.5"]
        },
        "attachments": [
            {
                "attachment_id": "att-1",
                "file_name": "log.zip",
                "size": 12,
                "content_type": "application/zip",
                "download_url": " https://cdn.example/x ",
                "created_at": 1700000000
            }
        ],
        "messages": [
            {
                "message_id": "m-1",
                "sender_type": "staff",
                "content": { "text": " We are on it " },
                "created_at": 1700000100
            },
            {
                "message_id": "m-2",
                "sender_type": "user",
                "content": { "text": " Thanks " },
                "created_at": 1700000200,
                "attachments": [
                    {
                        "attachment_id": "att-2",
                        "file_name": "shot.png",
                        "size": 34,
                        "content_type": "image/png",
                        "download_url": "https://cdn.example/y"
                    }
                ]
            }
        ]
    });
    let ticket_for_handler = ticket.clone();
    let server = MockServer::start(move |request: &MockRequest| {
        if request.method == "GET" && request.path() == "/feedback/ticket/ticket%201%2F2" {
            return MockResponse::json(200, json!({ "code": 0, "data": ticket_for_handler }));
        }
        MockResponse::text(404, "not found")
    })
    .await;
    let harness = Harness::new().await;
    register_feedback_channel(
        &harness.server,
        build_service(
            &temp,
            test_env(),
            Arc::new(MemoryCredentialAccess::with_values([(
                "witcodejwt",
                "jwt-get",
            )])),
            &server.base_url,
            fixed_now(1_700_000_000_000),
        ),
    );
    let detail = to_json(
        &harness
            .channel(FEEDBACK)
            .call("get", args(vec![json!("ticket 1/2")]))
            .await
            .expect("ticket detail"),
    );
    assert_eq!(detail["id"], json!("ticket 1/2"));
    assert_eq!(detail["title"], json!("Login broken"));
    assert_eq!(detail["type"], json!("usage"));
    assert_eq!(detail["status"], json!("已提交"));
    assert_eq!(detail["description"], json!("detail with token=secret"));
    assert_eq!(detail["created_at"], json!("2023-11-14T22:13:20.000Z"));
    assert_eq!(detail["updated_at"], json!("2023-11-14T22:13:20.000Z"));
    assert_eq!(detail["severity"], json!("P2-中"));

    let attachment = &detail["attachments"][0];
    assert!(attachment["id"].is_number());
    assert!(json_i64(attachment, "/id") > 0);
    assert_eq!(attachment["kind"], json!("log"));
    assert_eq!(attachment["filename"], json!("log.zip"));
    assert_eq!(attachment["size"], json!(12));
    assert_eq!(attachment["redacted"], json!(false));
    assert_eq!(attachment["content_type"], json!("application/zip"));
    assert_eq!(attachment["download_url"], json!("https://cdn.example/x"));
    assert_eq!(attachment["preview_url"], Json::Null);
    assert_eq!(attachment["created_at"], json!("2023-11-14T22:13:20.000Z"));

    let device = &detail["device"];
    assert_eq!(device["appVersion"], json!("4.2.0"));
    assert_eq!(device["osPlatform"], json!("darwin"));
    assert_eq!(device["osRelease"], json!("23.0"));
    assert_eq!(device["osVersion"], json!("14.0"));
    assert_eq!(device["osArch"], json!("arm64"));
    assert_eq!(device["agentModelOptionCount"], json!(3));
    assert_eq!(
        device["agentModelOptionsPreview"],
        json!(["glm-4.6", "glm-4.5"])
    );

    let comments = detail["comments"].as_array().unwrap();
    assert_eq!(comments.len(), 2);
    assert_eq!(comments[0]["message_id"], json!("m-1"));
    assert_eq!(comments[0]["body"], json!("We are on it"));
    assert_eq!(comments[0]["is_staff"], json!(true));
    assert_eq!(comments[0]["attachments"], json!([]));
    assert_eq!(comments[0]["created_at"], json!("2023-11-14T22:15:00.000Z"));
    assert!(json_i64(&comments[0], "/id") > 0);
    assert_eq!(comments[1]["message_id"], json!("m-2"));
    assert_eq!(comments[1]["body"], json!("Thanks"));
    assert_eq!(comments[1]["is_staff"], json!(false));
    assert_eq!(comments[1]["created_at"], json!("2023-11-14T22:16:40.000Z"));
    let comment_attachment = &comments[1]["attachments"][0];
    assert_eq!(comment_attachment["filename"], json!("shot.png"));
    assert_eq!(comment_attachment["size"], json!(34));
    assert_eq!(comment_attachment["content_type"], json!("image/png"));
    assert_eq!(
        comment_attachment["download_url"],
        json!("https://cdn.example/y")
    );
    assert_eq!(comment_attachment["preview_url"], Json::Null);
    assert!(comment_attachment.get("kind").is_none());

    let events = detail["events"].as_array().unwrap();
    assert_eq!(events.len(), 3);
    assert_eq!(events[0]["type"], json!("created"));
    assert_eq!(events[0]["summary"], json!("已提交"));
    assert_eq!(events[0]["created_at"], json!("2023-11-14T22:13:20.000Z"));
    assert_eq!(events[1]["type"], json!("staff_replied"));
    assert_eq!(events[1]["summary"], json!("客服已回复"));
    assert_eq!(events[1]["payload"]["comment_id"], comments[0]["id"]);
    assert_eq!(events[1]["created_at"], comments[0]["created_at"]);
    assert_eq!(events[2]["type"], json!("user_replied"));
    assert_eq!(events[2]["summary"], json!("用户补充了反馈"));
    assert_eq!(events[2]["payload"]["comment_id"], comments[1]["id"]);

    let requests = server.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].method, "GET");
    assert_eq!(requests[0].header("authorization"), Some("Bearer jwt-get"));

    let no_creds_harness = Harness::new().await;
    register_feedback_channel(
        &no_creds_harness.server,
        build_service(
            &temp,
            test_env(),
            Arc::new(MemoryCredentialAccess::new()),
            &server.base_url,
            fixed_now(1_700_000_000_000),
        ),
    );
    let no_creds = no_creds_harness.channel(FEEDBACK);
    let error = no_creds
        .call("get", args(vec![json!("ticket 1/2")]))
        .await
        .expect_err("missing credential");
    assert_eq!(rpc_error(&error).message, "Missing feedback credential");
    let error = no_creds
        .call("comment", args(vec![json!("t1"), json!("hello")]))
        .await
        .expect_err("missing credential");
    assert_eq!(rpc_error(&error).message, "Missing feedback credential");
    let error = no_creds
        .call("attachLogsFromExport", args(vec![json!("t1")]))
        .await
        .expect_err("missing credential");
    assert_eq!(rpc_error(&error).message, "Missing feedback credential");
    assert_eq!(server.request_count(), 1);
}

#[tokio::test]
async fn comment_posts_redacted_text_and_maps_message() {
    let temp = TempDir::new("feedback-comment");
    let server = MockServer::start(|request: &MockRequest| {
        if request.method == "POST" && request.path() == "/feedback/ticket/c1/message" {
            assert_eq!(request.header("x-feedback-accesstoken"), Some("anon-cmt"));
            assert_eq!(request.header("authorization"), None);
            return MockResponse::json(
                200,
                json!({
                    "code": 0,
                    "data": {
                        "message_id": "m-9",
                        "sender_type": "user",
                        "content": { "text": "ok" },
                        "created_at": 1700000100
                    }
                }),
            );
        }
        MockResponse::text(404, "not found")
    })
    .await;
    let harness = Harness::new().await;
    register_feedback_channel(
        &harness.server,
        build_service(
            &temp,
            test_env(),
            Arc::new(MemoryCredentialAccess::with_values([(
                "witcodefeedbackaccesstoken",
                "anon-cmt",
            )])),
            &server.base_url,
            fixed_now(1_700_000_000_000),
        ),
    );
    let comment = to_json(
        &harness
            .channel(FEEDBACK)
            .call(
                "comment",
                args(vec![json!("c1"), json!(" password=hunter2 extra ")]),
            )
            .await
            .expect("comment"),
    );
    assert_eq!(comment["message_id"], json!("m-9"));
    assert_eq!(comment["body"], json!("ok"));
    assert_eq!(comment["is_staff"], json!(false));
    assert_eq!(comment["attachments"], json!([]));
    assert_eq!(comment["created_at"], json!("2023-11-14T22:15:00.000Z"));
    assert!(json_i64(&comment, "/id") > 0);

    let requests = server.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].header("content-type"), Some("application/json"));
    let body = requests[0].json();
    let text = body["content"]["text"].as_str().unwrap();
    assert!(text.contains("[REDACTED]"), "comment text was {text}");
    assert!(!text.contains("hunter2"), "comment text was {text}");
}

#[tokio::test]
async fn upload_attachment_sends_oss_multipart_form_and_maps_attachment() {
    let temp = TempDir::new("feedback-upload");
    let source_dir = temp.path().join("source");
    std::fs::create_dir_all(&source_dir).unwrap();
    let file_path = source_dir.join("payload.bin");
    std::fs::write(&file_path, b"hello world!").unwrap();
    let file_path_text = file_path.to_string_lossy().into_owned();

    let server = MockServer::start(|request: &MockRequest| match request.path() {
        "/feedback/attachment/upload-credential" => {
            let host = host_from_request(request);
            MockResponse::json(
                200,
                json!({ "code": 0, "data": oss_credential(&host, "att-9", 100) }),
            )
        }
        "/oss-upload" => MockResponse::text(200, "ok"),
        _ => MockResponse::text(404, "not found"),
    })
    .await;
    let harness = Harness::new().await;
    register_feedback_channel(
        &harness.server,
        build_service(
            &temp,
            test_env(),
            Arc::new(MemoryCredentialAccess::with_values([(
                "witcodejwt",
                "jwt-up",
            )])),
            &server.base_url,
            fixed_now(1_700_000_000_000),
        ),
    );
    let attachment = to_json(
        &harness
            .channel(FEEDBACK)
            .call(
                "uploadAttachment",
                args(vec![
                    json!("tk-1"),
                    json!("log"),
                    json!({
                        "path": file_path_text,
                        "filename": "weird\"name\n.zip",
                        "contentType": null,
                        "messageId": "m-1"
                    }),
                ]),
            )
            .await
            .expect("upload attachment"),
    );
    assert!(json_i64(&attachment, "/id") > 0);
    assert_eq!(attachment["kind"], json!("log"));
    assert_eq!(attachment["filename"], json!("weird\"name\n.zip"));
    assert_eq!(attachment["size"], json!(12));
    assert_eq!(attachment["redacted"], json!(false));
    assert_eq!(attachment["content_type"], json!("application/zip"));
    assert_eq!(attachment["download_url"], Json::Null);
    assert_eq!(attachment["preview_url"], Json::Null);
    assert_eq!(attachment["created_at"], json!("2023-11-14T22:13:20.000Z"));

    let requests = server.requests();
    assert_eq!(requests.len(), 2);
    let credential_request = &requests[0];
    assert_eq!(credential_request.method, "POST");
    assert_eq!(
        credential_request.path(),
        "/feedback/attachment/upload-credential"
    );
    assert_eq!(
        credential_request.header("authorization"),
        Some("Bearer jwt-up")
    );
    assert_eq!(
        credential_request.json(),
        json!({
            "ticket_id": "tk-1",
            "message_id": "m-1",
            "file_name": "weird\"name\n.zip",
            "size": 12
        })
    );

    let oss_request = &requests[1];
    assert_eq!(oss_request.method, "POST");
    assert_eq!(oss_request.path(), "/oss-upload");
    let content_type = oss_request.header("content-type").expect("content type");
    let boundary = content_type
        .split_once("boundary=")
        .map(|(_, boundary)| boundary.to_owned())
        .expect("multipart boundary");
    assert!(content_type.starts_with("multipart/form-data; boundary=----witcode-feedback-"));
    assert_eq!(
        oss_request.header("content-length"),
        Some(oss_request.body.len().to_string().as_str())
    );
    let body_text = String::from_utf8_lossy(&oss_request.body).into_owned();
    assert_eq!(
        oss_request.body.len().to_string(),
        oss_request.header("content-length").unwrap()
    );
    let field_names = [
        "key",
        "policy",
        "x-oss-signature",
        "x-oss-signature-version",
        "x-oss-credential",
        "x-oss-security-token",
        "x-oss-date",
        "callback",
        "success_action_status",
    ];
    let mut last_position = 0usize;
    for field in field_names {
        let marker = format!("name=\"{field}\"\r\n\r\n");
        let position = body_text
            .find(&marker)
            .unwrap_or_else(|| panic!("missing multipart field {field} in body"));
        assert!(
            position >= last_position,
            "multipart field {field} is out of order"
        );
        last_position = position;
    }
    for (field, value) in [
        ("key", "feedback/att-9"),
        ("policy", "cG9saWN5"),
        ("x-oss-signature", "sig=\"quoted\""),
        ("x-oss-signature-version", "OSS4-HMAC-SHA256"),
        ("x-oss-credential", "cred-1"),
        ("x-oss-security-token", "sec-1"),
        ("x-oss-date", "20260115T000000Z"),
        ("success_action_status", "200"),
    ] {
        let marker = format!("name=\"{field}\"\r\n\r\n");
        let start = body_text.find(&marker).unwrap() + marker.len();
        let end = body_text[start..].find("\r\n").unwrap() + start;
        assert_eq!(&body_text[start..end], value, "field {field}");
    }
    let callback_marker = "name=\"callback\"\r\n\r\n";
    let callback_start = body_text.find(callback_marker).unwrap() + callback_marker.len();
    let callback_end = body_text[callback_start..].find("\r\n").unwrap() + callback_start;
    let callback_decoded = base64::engine::general_purpose::STANDARD
        .decode(&body_text[callback_start..callback_end])
        .expect("callback base64");
    assert_eq!(
        String::from_utf8(callback_decoded).unwrap(),
        r#"{"callbackUrl":"https://callback.example/hook","callbackBody":"{\"ok\":true}","callbackBodyType":"application/json"}"#
    );
    assert!(body_text.contains(
        "Content-Disposition: form-data; name=\"file\"; filename=\"weird_name_.zip\"\r\nContent-Type: application/zip\r\n\r\nhello world!\r\n"
    ));
    assert!(body_text.ends_with(&format!("\r\n--{boundary}--\r\n")));
}

#[tokio::test]
async fn upload_attachment_validates_max_size_and_maps_oss_errors() {
    let temp = TempDir::new("feedback-upload-errors");
    let file_path = temp.path().join("payload.bin");
    std::fs::write(&file_path, b"hello world!").unwrap();
    let file_path_text = file_path.to_string_lossy().into_owned();

    let max_size_server = MockServer::start(|request: &MockRequest| {
        if request.path() == "/feedback/attachment/upload-credential" {
            let host = host_from_request(request);
            return MockResponse::json(
                200,
                json!({ "code": 0, "data": oss_credential(&host, "att-small", 5) }),
            );
        }
        MockResponse::text(200, "should not be called")
    })
    .await;
    let harness = Harness::new().await;
    register_feedback_channel(
        &harness.server,
        build_service(
            &temp,
            test_env(),
            Arc::new(MemoryCredentialAccess::with_values([(
                "witcodejwt",
                "jwt-up",
            )])),
            &max_size_server.base_url,
            fixed_now(1_700_000_000_000),
        ),
    );
    let error = harness
        .channel(FEEDBACK)
        .call(
            "uploadAttachment",
            args(vec![
                json!("tk-1"),
                json!("other"),
                json!({ "path": file_path_text }),
            ]),
        )
        .await
        .expect_err("max size exceeded");
    assert_eq!(
        rpc_error(&error).message,
        "Feedback attachment exceeds max size 5"
    );
    assert_eq!(max_size_server.requests().len(), 1);
    assert_eq!(
        max_size_server.requests()[0].path(),
        "/feedback/attachment/upload-credential"
    );

    let oss_error_server = MockServer::start(|request: &MockRequest| match request.path() {
        "/feedback/attachment/upload-credential" => {
            let host = host_from_request(request);
            MockResponse::json(
                200,
                json!({ "code": 0, "data": oss_credential(&host, "att-err", 100) }),
            )
        }
        "/oss-upload" => MockResponse::text(403, "denied"),
        _ => MockResponse::text(404, "not found"),
    })
    .await;
    let error_harness = Harness::new().await;
    register_feedback_channel(
        &error_harness.server,
        build_service(
            &temp,
            test_env(),
            Arc::new(MemoryCredentialAccess::with_values([(
                "witcodejwt",
                "jwt-up",
            )])),
            &oss_error_server.base_url,
            fixed_now(1_700_000_000_000),
        ),
    );
    let error = error_harness
        .channel(FEEDBACK)
        .call(
            "uploadAttachment",
            args(vec![
                json!("tk-1"),
                json!("other"),
                json!({ "path": file_path_text, "filename": "payload.bin" }),
            ]),
        )
        .await
        .expect_err("oss error");
    assert_eq!(
        rpc_error(&error).message,
        "OSS upload failed: HTTP 403: denied"
    );
}

#[tokio::test]
async fn upload_with_progress_emits_events_and_cancel_upload_aborts() {
    let temp = TempDir::new("feedback-upload-progress");
    let file_path = temp.path().join("data.bin");
    std::fs::write(&file_path, b"data").unwrap();
    let file_path_text = file_path.to_string_lossy().into_owned();
    let slow = Arc::new(AtomicBool::new(true));
    let slow_for_handler = Arc::clone(&slow);
    let server = MockServer::start(move |request: &MockRequest| match request.path() {
        "/feedback/attachment/upload-credential" => {
            let host = host_from_request(request);
            MockResponse::json(
                200,
                json!({ "code": 0, "data": oss_credential(&host, "att-p", 1000) }),
            )
        }
        "/oss-upload" => {
            let response = MockResponse::text(200, "ok");
            if slow_for_handler.load(Ordering::SeqCst) {
                response.with_delay(Duration::from_secs(3))
            } else {
                response
            }
        }
        _ => MockResponse::text(404, "not found"),
    })
    .await;
    let harness = Harness::new().await;
    register_feedback_channel(
        &harness.server,
        build_service(
            &temp,
            test_env(),
            Arc::new(MemoryCredentialAccess::with_values([(
                "witcodejwt",
                "jwt-prog",
            )])),
            &server.base_url,
            fixed_now(1_700_000_000_000),
        ),
    );
    let channel = harness.channel(FEEDBACK);
    let mut cancel_subscription = channel
        .listen("onDynamicUploadProgress", Value::String("p1".to_owned()))
        .await
        .expect("listen progress p1");
    let call_channel = channel.clone();
    let file_for_call = file_path_text.clone();
    let task = tokio::spawn(async move {
        call_channel
            .call(
                "uploadAttachmentWithProgress",
                args(vec![
                    json!("tk-1"),
                    json!("log"),
                    json!({ "path": file_for_call, "filename": "data.bin" }),
                    json!("p1"),
                ]),
            )
            .await
    });
    wait_for_requests(&server, 2).await;
    let canceled = channel
        .call("cancelUpload", args(vec![json!("p1")]))
        .await
        .expect("cancelUpload");
    assert_eq!(canceled, Value::Undefined);
    let result = tokio::time::timeout(Duration::from_secs(2), task)
        .await
        .expect("upload task should finish after cancel")
        .expect("join");
    let error = result.expect_err("upload should be canceled");
    let rpc = rpc_error(&error);
    assert_eq!(rpc.name, "FeedbackUploadCanceledError");
    assert_eq!(rpc.message, "Feedback upload canceled");

    let events = collect_until(&mut cancel_subscription, |event| {
        event["phase"] == json!("canceled")
    })
    .await;
    assert!(!events.is_empty(), "expected progress events");
    assert_eq!(
        events[0],
        json!({
            "id": "p1",
            "phase": "preparing",
            "uploadedBytes": 0,
            "totalBytes": 0
        })
    );
    assert!(events.iter().all(|event| event["id"] == json!("p1")));
    let last = events.last().unwrap();
    assert_eq!(
        last,
        &json!({
            "id": "p1",
            "phase": "canceled",
            "uploadedBytes": 0,
            "totalBytes": 0
        })
    );
    cancel_subscription.dispose();

    // Successful path emits preparing + complete and returns the attachment.
    slow.store(false, Ordering::SeqCst);
    let mut success_subscription = channel
        .listen("onDynamicUploadProgress", Value::String("p2".to_owned()))
        .await
        .expect("listen progress p2");
    let attachment = to_json(
        &channel
            .call(
                "uploadAttachmentWithProgress",
                args(vec![
                    json!("tk-2"),
                    json!("log"),
                    json!({ "path": file_path_text, "filename": "data.bin" }),
                    json!("p2"),
                ]),
            )
            .await
            .expect("successful progress upload"),
    );
    assert_eq!(attachment["kind"], json!("log"));
    assert_eq!(attachment["filename"], json!("data.bin"));
    assert_eq!(attachment["size"], json!(4));
    let success_events = collect_until(&mut success_subscription, |event| {
        event["phase"] == json!("complete") && event["uploadedBytes"] == json!(4)
    })
    .await;
    assert!(!success_events.is_empty());
    assert_eq!(
        success_events[0],
        json!({
            "id": "p2",
            "phase": "preparing",
            "uploadedBytes": 0,
            "totalBytes": 0
        })
    );
    assert!(success_events.iter().any(|event| {
        event["phase"] == json!("complete")
            && event["uploadedBytes"] == json!(4)
            && event["totalBytes"] == json!(4)
    }));
    assert!(success_events
        .iter()
        .all(|event| event["id"] == json!("p2")));
    success_subscription.dispose();

    // Non-string event arguments map to the "undefined" channel key.
    let odd = channel
        .listen("onDynamicUploadProgress", Value::Null)
        .await
        .expect("undefined progress subscription");
    odd.dispose();
}

#[tokio::test]
async fn upload_attachment_data_cleans_temp_dir_and_uses_renderer_filename() {
    let temp = TempDir::new("feedback-upload-data");
    let server = MockServer::start(|request: &MockRequest| match request.path() {
        "/feedback/attachment/upload-credential" => {
            let host = host_from_request(request);
            MockResponse::json(
                200,
                json!({ "code": 0, "data": oss_credential(&host, "att-data", 100) }),
            )
        }
        "/oss-upload" => MockResponse::text(200, "ok"),
        _ => MockResponse::text(404, "not found"),
    })
    .await;
    let env = test_env();
    let paths = WitcodePaths::with_env_and_base(env.clone(), temp.path());
    let attachment_root = paths.feedback_attachment_dir();
    let harness = Harness::new().await;
    register_feedback_channel(
        &harness.server,
        build_service(
            &temp,
            env,
            Arc::new(MemoryCredentialAccess::with_values([(
                "witcodejwt",
                "jwt-data",
            )])),
            &server.base_url,
            fixed_now(1_700_000_000_000),
        ),
    );
    let data = base64::engine::general_purpose::STANDARD.encode(b"data-bytes");
    let attachment = to_json(
        &harness
            .channel(FEEDBACK)
            .call(
                "uploadAttachmentData",
                args(vec![
                    json!("tk-data"),
                    json!("document"),
                    json!({
                        "dataBase64": data,
                        "filename": "C:\\ignored\\name.txt",
                        "contentType": "text/plain",
                        "messageId": "m-5"
                    }),
                ]),
            )
            .await
            .expect("upload attachment data"),
    );
    assert_eq!(attachment["kind"], json!("document"));
    assert_eq!(attachment["filename"], json!("name.txt"));
    assert_eq!(attachment["size"], json!(10));
    assert_eq!(attachment["content_type"], json!("text/plain"));
    assert!(json_i64(&attachment, "/id") > 0);

    let requests = server.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(
        requests[0].json(),
        json!({
            "ticket_id": "tk-data",
            "message_id": "m-5",
            "file_name": "name.txt",
            "size": 10
        })
    );
    let oss_body = String::from_utf8_lossy(&requests[1].body).into_owned();
    assert!(oss_body.contains("name=\"file\"; filename=\"name.txt\""));
    assert!(oss_body.contains("Content-Type: text/plain"));
    assert!(oss_body.contains("data-bytes"));

    if attachment_root.exists() {
        let leftovers: Vec<PathBuf> = std::fs::read_dir(&attachment_root)
            .unwrap()
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .collect();
        assert!(
            leftovers.is_empty(),
            "temp attachment directories were not cleaned: {leftovers:?}"
        );
    }
}

#[tokio::test]
async fn prepare_compact_log_archive_redacts_and_packages_logs_and_memory() {
    let temp = TempDir::new("feedback-archive");
    let env = test_env();
    let paths = WitcodePaths::with_env_and_base(env.clone(), temp.path());
    let logs_dir = paths.app_config_dir().join("logs");
    std::fs::create_dir_all(&logs_dir).unwrap();
    std::fs::write(
        logs_dir.join("app.log"),
        "[2026-01-01T00:00:00Z] [info] hello token=secret123 apiKey=abc456 Bearer tok_xyz\n[2026-01-01T00:00:01Z] [error] failed password=hunter2\n",
    )
    .unwrap();
    let memory_dir = paths
        .os_home_dir()
        .join(".witcode")
        .join("cli")
        .join("memory-diagnostics");
    std::fs::create_dir_all(&memory_dir).unwrap();
    let memory_name = "memory-1-123e4567-e89b-12d3-a456-426614174000.jsonl";
    let memory_record = json!({
        "format": "witcode-cli-memory-v1",
        "timestamp": 1000,
        "instanceId": "123e4567-e89b-12d3-a456-426614174000",
        "pid": 42,
        "version": "4.2.0",
        "commit": "abc123",
        "node": "22",
        "v8": "12",
        "bundleSha256": "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
        "sampler": {
            "state": "active",
            "intervalBytes": 1024,
            "windowStartedAt": 1,
            "profileCapturedAt": 2,
            "durationMs": 3
        },
        "samples": [
            {
                "at": 10,
                "rss": 100,
                "heapUsed": 50,
                "counters": { "sessions": 2, "secretField": 9 }
            }
        ],
        "allocations": [
            {
                "bytes": 64,
                "stack": [ { "name": "foo", "line": 1, "column": 2 } ]
            }
        ]
    });
    std::fs::write(memory_dir.join(memory_name), memory_record.to_string()).unwrap();

    let server = MockServer::start(|_| MockResponse::text(500, "unexpected")).await;
    let harness = Harness::new().await;
    register_feedback_channel(
        &harness.server,
        build_service(
            &temp,
            env.clone(),
            Arc::new(MemoryCredentialAccess::new()),
            &server.base_url,
            system_now(),
        ),
    );
    let channel = harness.channel(FEEDBACK);
    let mut progress_subscription = channel
        .listen(
            "onDynamicUploadProgress",
            Value::String("prep-1".to_owned()),
        )
        .await
        .expect("listen prep progress");
    let archive = to_json(
        &channel
            .call(
                "prepareCompactLogArchive",
                args(vec![json!({ "progressId": "prep-1" })]),
            )
            .await
            .expect("prepare archive"),
    );
    let archive_path = PathBuf::from(json_str(&archive, "/path"));
    let size = json_i64(&archive, "/size");
    assert!(size > 0);
    assert!(archive_path.exists());
    assert_eq!(std::fs::metadata(&archive_path).unwrap().len(), size as u64);
    assert!(archive_path.ends_with("witcode-diagnostic-logs.zip"));

    let progress_events = collect_until(&mut progress_subscription, |event| {
        event["phase"] == json!("preparing") && event["totalBytes"] == json!(size)
    })
    .await;
    assert!(progress_events.len() >= 2, "events: {progress_events:?}");
    assert_eq!(progress_events[0]["phase"], json!("preparing"));
    assert_eq!(progress_events[0]["uploadedBytes"], json!(0));
    assert_eq!(progress_events[0]["totalBytes"], json!(0));
    assert_eq!(progress_events[0]["id"], json!("prep-1"));
    let last = progress_events.last().unwrap();
    assert_eq!(last["phase"], json!("preparing"));
    assert_eq!(last["uploadedBytes"], json!(size));
    assert_eq!(last["totalBytes"], json!(size));
    progress_subscription.dispose();

    let bytes = std::fs::read(&archive_path).unwrap();
    let entries = unzip_store_only(&bytes);
    let log_entry = entries
        .iter()
        .find(|(name, _)| name == "logs/app.log")
        .expect("logs/app.log in archive");
    let log_text = String::from_utf8_lossy(&log_entry.1).into_owned();
    assert!(log_text.contains("hello"), "log entry was {log_text}");
    assert!(
        log_text.contains("***REDACTED***"),
        "log entry was {log_text}"
    );
    for secret in ["secret123", "abc456", "tok_xyz", "hunter2"] {
        assert!(
            !log_text.contains(secret),
            "secret {secret} leaked: {log_text}"
        );
    }
    let memory_entry_name = format!(".witcode/cli/memory-diagnostics/{memory_name}");
    let memory_entry = entries
        .iter()
        .find(|(name, _)| name == &memory_entry_name)
        .unwrap_or_else(|| panic!("missing {memory_entry_name} in archive"));
    let memory_text = String::from_utf8_lossy(&memory_entry.1).into_owned();
    assert!(memory_text.ends_with('\n'));
    let sanitized: Json =
        serde_json::from_str(memory_text.trim_end()).expect("sanitized memory json");
    assert_eq!(sanitized["format"], json!("witcode-cli-memory-v1"));
    assert_eq!(
        sanitized["instanceId"],
        json!("123e4567-e89b-12d3-a456-426614174000")
    );
    assert_eq!(
        sanitized["bundleSha256"],
        json!("0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef")
    );
    assert_eq!(sanitized["samples"][0]["counters"]["sessions"], json!(2));
    assert!(sanitized["samples"][0]["counters"]
        .get("secretField")
        .is_none());
    assert_eq!(sanitized["allocations"][0]["bytes"], json!(64));
    assert_eq!(
        sanitized["allocations"][0]["stack"][0]["name"],
        json!("foo")
    );

    let about_entry = entries
        .iter()
        .find(|(name, _)| name == "about.txt")
        .expect("about.txt in archive");
    let about = String::from_utf8_lossy(&about_entry.1).into_owned();
    assert!(about.starts_with("WitCode diagnostic logs\n"));
    assert!(about.contains("\ntimestamp: "));
    let expected_app_version = format!("\nappVersion: {}\n", env!("CARGO_PKG_VERSION"));
    assert!(about.contains(&expected_app_version));
    assert!(about.contains("\ncommit: unknown\n"));
    assert!(about.contains("\nnode: unknown\n"));
    assert!(about.contains("\nincludedLogFiles: 2\n"));
    assert!(about.contains("\ntruncatedLogFiles: 0\n"));
    assert!(about.contains("\nskippedLogFiles: 0\n"));
    assert!(about.contains("\nskippedLogFilesByReason: {}\n"));
    assert!(about.contains("\nScope: diagnostic text logs modified today"));
    assert!(!about.ends_with('\n'));

    // Cleanup removes the archive and its parent directory.
    let cleanup = channel
        .call(
            "cleanupPreparedLogArchive",
            args(vec![json!(archive_path.to_string_lossy())]),
        )
        .await
        .expect("cleanup archive");
    assert_eq!(cleanup, Value::Undefined);
    assert!(!archive_path.exists());
    assert!(!archive_path.parent().unwrap().exists());
}

#[tokio::test]
async fn reveal_and_full_log_archive_hooks_are_invoked() {
    let temp = TempDir::new("feedback-hooks");
    let env = test_env();
    let paths = WitcodePaths::with_env_and_base(env.clone(), temp.path());
    let revealed: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let revealed_for_hook = Arc::clone(&revealed);
    let hook: witcode_client_services::feedback::RevealPathHook = Arc::new(move |path: String| {
        let revealed_for_hook = Arc::clone(&revealed_for_hook);
        Box::pin(async move {
            revealed_for_hook.lock().unwrap().push(path);
            Ok(())
        })
    });
    let captured_source: Arc<Mutex<Option<PathBuf>>> = Arc::new(Mutex::new(None));
    let captured_for_hook = Arc::clone(&captured_source);
    let full_archive_path = temp.path().join("full-archive.zip");
    let full_path_for_hook = full_archive_path.clone();
    let full_hook: FullArchiveHook = Arc::new(move |source_dir, progress| {
        let captured_for_hook = Arc::clone(&captured_for_hook);
        let full_path = full_path_for_hook.clone();
        Box::pin(async move {
            if let Some(callback) = progress {
                callback(5, 10);
                callback(10, 10);
            }
            *captured_for_hook.lock().unwrap() = Some(source_dir);
            std::fs::write(&full_path, b"full-archive")?;
            let size = std::fs::metadata(&full_path)?.len();
            Ok(PreparedLogArchive {
                path: full_path,
                size,
            })
        })
    });
    let service = Arc::new(FeedbackService::new(
        FeedbackServiceOptions::new(paths.clone())
            .with_env(env)
            .with_credentials(Arc::new(MemoryCredentialAccess::new()))
            .with_http_client(test_http_client())
            .with_base_url("http://127.0.0.1:1")
            .with_settings(SettingsSnapshot::default())
            .with_reveal_path(hook)
            .with_create_full_log_archive(full_hook)
            .with_now(system_now()),
    ));
    let harness = Harness::new().await;
    register_feedback_channel(&harness.server, service);
    let channel = harness.channel(FEEDBACK);

    let revealed_result = channel
        .call("revealLogArchive", args(vec![json!("C:/tmp/archive.zip")]))
        .await
        .expect("reveal archive");
    assert_eq!(revealed_result, Value::Undefined);
    assert_eq!(
        *revealed.lock().unwrap(),
        vec!["C:/tmp/archive.zip".to_owned()]
    );

    let mut progress_subscription = channel
        .listen(
            "onDynamicUploadProgress",
            Value::String("prep-full".to_owned()),
        )
        .await
        .expect("listen full progress");
    let archive = to_json(
        &channel
            .call(
                "prepareCompactLogArchive",
                args(vec![json!({ "full": true, "progressId": "prep-full" })]),
            )
            .await
            .expect("full archive"),
    );
    assert_eq!(
        json_str(&archive, "/path"),
        full_archive_path.to_string_lossy()
    );
    assert_eq!(json_i64(&archive, "/size"), 12);
    assert_eq!(
        captured_source.lock().unwrap().as_deref(),
        Some(paths.app_config_dir().as_path())
    );
    let events = collect_until(&mut progress_subscription, |event| {
        event["phase"] == json!("preparing") && event["uploadedBytes"] == json!(10)
    })
    .await;
    assert!(events.iter().any(|event| {
        event["id"] == json!("prep-full")
            && event["phase"] == json!("preparing")
            && event["uploadedBytes"] == json!(10)
            && event["totalBytes"] == json!(10)
    }));
    progress_subscription.dispose();

    // Without a full hook, `full: true` falls back to the diagnostic archive builder.
    let fallback_harness = Harness::new().await;
    register_feedback_channel(
        &fallback_harness.server,
        build_service(
            &temp,
            test_env(),
            Arc::new(MemoryCredentialAccess::new()),
            "http://127.0.0.1:1",
            system_now(),
        ),
    );
    let fallback = to_json(
        &fallback_harness
            .channel(FEEDBACK)
            .call(
                "prepareCompactLogArchive",
                args(vec![json!({ "full": true })]),
            )
            .await
            .expect("fallback full archive"),
    );
    let fallback_path = PathBuf::from(json_str(&fallback, "/path"));
    assert!(fallback_path.exists());
    assert!(fallback_path.ends_with("witcode-diagnostic-logs.zip"));
    fallback_harness
        .channel(FEEDBACK)
        .call(
            "cleanupPreparedLogArchive",
            args(vec![json!(fallback_path.to_string_lossy())]),
        )
        .await
        .expect("cleanup fallback");
    assert!(!fallback_path.exists());
}

#[tokio::test]
async fn attach_logs_from_export_uploads_zip_and_cleans_archive() {
    let temp = TempDir::new("feedback-attach-logs");
    let env = test_env();
    let paths = WitcodePaths::with_env_and_base(env.clone(), temp.path());
    let logs_dir = paths.app_config_dir().join("logs");
    std::fs::create_dir_all(&logs_dir).unwrap();
    std::fs::write(
        logs_dir.join("app.log"),
        "[2026-01-01T00:00:00Z] [info] attach-log-entry\n",
    )
    .unwrap();
    let server = MockServer::start(|request: &MockRequest| match request.path() {
        "/feedback/attachment/upload-credential" => {
            let host = host_from_request(request);
            MockResponse::json(
                200,
                json!({ "code": 0, "data": oss_credential(&host, "att-log", 10_000) }),
            )
        }
        "/oss-upload" => MockResponse::text(200, "ok"),
        _ => MockResponse::text(404, "not found"),
    })
    .await;
    let harness = Harness::new().await;
    register_feedback_channel(
        &harness.server,
        build_service(
            &temp,
            env,
            Arc::new(MemoryCredentialAccess::with_values([(
                "witcodejwt",
                "jwt-attach",
            )])),
            &server.base_url,
            system_now(),
        ),
    );
    let attachment = to_json(
        &harness
            .channel(FEEDBACK)
            .call(
                "attachLogsFromExport",
                args(vec![json!("tk-log"), json!({ "full": false })]),
            )
            .await
            .expect("attach logs"),
    );
    assert_eq!(attachment["kind"], json!("log"));
    assert_eq!(attachment["filename"], json!("witcode-diagnostic-logs.zip"));
    assert_eq!(attachment["content_type"], json!("application/zip"));
    let size = json_i64(&attachment, "/size");
    assert!(size > 0);

    let requests = server.requests();
    assert_eq!(requests.len(), 2);
    let credential_body = requests[0].json();
    assert_eq!(credential_body["ticket_id"], json!("tk-log"));
    assert_eq!(
        credential_body["file_name"],
        json!("witcode-diagnostic-logs.zip")
    );
    assert_eq!(credential_body["size"], json!(size));
    assert!(credential_body.get("message_id").is_none());
    assert!(requests[0].header("authorization") == Some("Bearer jwt-attach"));
    let oss_request = &requests[1];
    assert_eq!(oss_request.path(), "/oss-upload");
    let marker = b"PK\x03\x04";
    assert!(
        oss_request
            .body
            .windows(marker.len())
            .any(|window| window == marker),
        "OSS multipart body should include the ZIP payload"
    );
    let body_text = String::from_utf8_lossy(&oss_request.body);
    assert!(body_text.contains("filename=\"witcode-diagnostic-logs.zip\""));
    assert!(body_text.contains("Content-Type: application/zip"));

    let archive_root = paths.feedback_log_archive_dir();
    if archive_root.exists() {
        let leftovers: Vec<PathBuf> = std::fs::read_dir(&archive_root)
            .unwrap()
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .collect();
        assert!(
            leftovers.is_empty(),
            "prepared log archives should be cleaned up: {leftovers:?}"
        );
    }
}
