mod common;

use std::sync::atomic::{AtomicI64, AtomicUsize, Ordering};
use std::sync::Arc;

use common::{
    args, json_f64, json_i64, json_str, rpc_error, to_json, Harness, MockRequest, MockResponse,
    MockServer, TempDir,
};
use rusqlite::{params, Connection};
use serde_json::{json, Value as Json};
use witcode_client_services::usage_stats::{
    UsageStatsChannel, UsageStatsService, UsageStatsServiceOptions,
};
use witcode_client_services::{
    register_usage_stats_channel, CredentialAccess, MemoryCredentialAccess,
};
use witcode_rpc::{ServerChannel, Value};
use witcode_shared::channels::service_channels::USAGE_STATS;
use witcode_storage::paths::{WitcodeEnv, WitcodePaths};

const START_PLAN_PROVIDER: &str = "account:bigmodel-start-plan";
const INDIVIDUAL_PROVIDER: &str = "account:bigmodel-individual-coding-plan";

fn start_plan_access() -> Json {
    json!({
        "type": "zhipu-account",
        "family": "bigmodel",
        "planKind": "start-plan"
    })
}

fn individual_access() -> Json {
    json!({
        "type": "zhipu-account",
        "family": "bigmodel",
        "planKind": "individual-coding-plan"
    })
}

fn start_plan_credentials() -> Arc<MemoryCredentialAccess> {
    Arc::new(MemoryCredentialAccess::with_values([
        ("oauth:active_provider", "bigmodel"),
        (
            "oauth:bigmodel:user_info",
            r#"{"id":"user-1","username":"alice","displayName":"Alice"}"#,
        ),
        ("oauth:bigmodel:access_token", "login-access"),
        ("witcodejwt", "jwt-token"),
    ]))
}

fn env_with_base(base_url: &str) -> WitcodeEnv {
    WitcodeEnv::from_pairs(vec![
        ("WITCODE_BASE_URL".to_owned(), base_url.to_owned()),
        (
            "WITCODE_BIGMODEL_USAGE_QUOTA_URL".to_owned(),
            format!("{base_url}/api/monitor/usage/quota/limit"),
        ),
        ("BIGMODEL_API_BASE_URL".to_owned(), base_url.to_owned()),
    ])
}

fn build_service(
    temp: &TempDir,
    env: WitcodeEnv,
    credentials: Option<Arc<dyn CredentialAccess>>,
    now: Arc<dyn Fn() -> i64 + Send + Sync>,
) -> Arc<UsageStatsService> {
    let paths = WitcodePaths::with_env_and_base(env.clone(), temp.path());
    let mut options = UsageStatsServiceOptions::new(paths)
        .with_env(env)
        .with_now(now);
    if let Some(credentials) = credentials {
        options = options.with_credentials(credentials);
    }
    Arc::new(UsageStatsService::new(options))
}

fn fixed_now(ms: i64) -> Arc<dyn Fn() -> i64 + Send + Sync> {
    Arc::new(move || ms)
}

fn limit_i64(value: &Json, key: &str) -> i64 {
    json_i64(value, &format!("/quota/limits/0/{key}"))
}

fn start_request(extra: Json) -> Json {
    let mut request = json!({
        "preferredProviderId": START_PLAN_PROVIDER,
        "accountAccess": start_plan_access(),
    });
    if let (Some(target), Some(extra)) = (request.as_object_mut(), extra.as_object()) {
        for (key, value) in extra {
            target.insert(key.clone(), value.clone());
        }
    }
    request
}

fn quota_envelope() -> Json {
    json!({
        "success": true,
        "code": 200,
        "data": {
            "level": " pro ",
            "limits": [
                {
                    "type": "TIME_LIMIT",
                    "unit": 5,
                    "number": 1000,
                    "usage": 100,
                    "currentValue": 100,
                    "remaining": 900,
                    "percentage": 10,
                    "nextResetTime": 1760000000000i64
                },
                {
                    "type": "TOKENS_LIMIT",
                    "unit": 3,
                    "number": 5000,
                    "usage": 500,
                    "remaining": 4500
                }
            ]
        }
    })
}

#[tokio::test]
async fn app_usage_snapshot_aggregates_local_sqlite() {
    let temp = TempDir::new("usage-app-local");
    let paths = WitcodePaths::with_base_dir(temp.path());
    let db_path = paths.session_db_path();
    std::fs::create_dir_all(db_path.parent().unwrap()).expect("create db dir");
    let connection = Connection::open(&db_path).expect("open session db");
    connection
        .execute_batch(
            "create table model_usage (
                started_at integer,
                model_id text,
                computed_total_tokens real,
                input_tokens real,
                output_tokens real,
                reasoning_tokens real,
                cache_creation_input_tokens real,
                cache_read_input_tokens real,
                status text,
                time_to_first_token_ms real,
                retry_count integer default 0
            );
            create table turn_usage (
                session_id text,
                started_at integer,
                status text,
                duration_ms real
            );
            create table tool_usage (
                tool_name text,
                started_at integer,
                status text,
                duration_ms real
            );",
        )
        .expect("create tables");
    let day_start: i64 = 1_768_435_200_000; // 2026-01-15T00:00:00Z
    let hour = 3_600_000i64;
    let insert_model = "insert into model_usage (
        started_at, model_id, computed_total_tokens, input_tokens, output_tokens,
        reasoning_tokens, cache_creation_input_tokens, cache_read_input_tokens, status,
        time_to_first_token_ms
    ) values (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)";
    connection
        .execute(
            insert_model,
            params![
                day_start + 10 * hour,
                "glm-4.6",
                1000.0,
                600.0,
                400.0,
                50.0,
                100.0,
                200.0,
                "success",
                120.0
            ],
        )
        .unwrap();
    connection
        .execute(
            insert_model,
            params![
                day_start + 11 * hour,
                "glm-4.6",
                500.0,
                300.0,
                200.0,
                0.0,
                0.0,
                100.0,
                "error",
                240.0
            ],
        )
        .unwrap();
    connection
        .execute(
            insert_model,
            params![
                day_start - 3 * hour,
                "glm-4.5",
                250.0,
                150.0,
                100.0,
                0.0,
                0.0,
                0.0,
                "success",
                Option::<f64>::None
            ],
        )
        .unwrap();
    connection
        .execute(
            "update model_usage set retry_count = 2 where model_id = 'glm-4.6' and status = 'success'",
            [],
        )
        .unwrap();
    for (session, started, status, duration) in [
        ("s1", day_start + 10 * hour, "completed", 5000.0),
        ("s1", day_start + 11 * hour, "completed", 3000.0),
        ("s2", day_start - 3 * hour, "error", 1000.0),
    ] {
        connection
            .execute(
                "insert into turn_usage (session_id, started_at, status, duration_ms) values (?1, ?2, ?3, ?4)",
                params![session, started, status, duration],
            )
            .unwrap();
    }
    for (tool, started, status, duration) in [
        (
            "read_file",
            day_start + 10 * hour + 300_000,
            "success",
            100.0,
        ),
        ("read_file", day_start + 10 * hour + 360_000, "error", 300.0),
        ("bash", day_start - 3 * hour + 60_000, "success", 200.0),
    ] {
        connection
            .execute(
                "insert into tool_usage (tool_name, started_at, status, duration_ms) values (?1, ?2, ?3, ?4)",
                params![tool, started, status, duration],
            )
            .unwrap();
    }
    drop(connection);

    let now_ms: i64 = 1_768_478_400_000; // 2026-01-15T12:00:00Z
    let harness = Harness::new().await;
    let env = WitcodeEnv::default();
    let service = build_service(
        &temp,
        env.clone(),
        Some(Arc::new(MemoryCredentialAccess::new())),
        fixed_now(now_ms),
    );
    register_usage_stats_channel(&harness.server, service);
    let channel = harness.channel(USAGE_STATS);

    let snapshot = to_json(
        &channel
            .call(
                "getAppUsageSnapshot",
                args(vec![json!({ "range": "7d", "timeZone": "UTC" })]),
            )
            .await
            .expect("app usage snapshot"),
    );
    assert_eq!(json_str(&snapshot, "/range"), "7d");
    assert_eq!(json_str(&snapshot, "/timeZone"), "UTC");
    assert_eq!(json_str(&snapshot, "/source"), "agent-db");
    assert_eq!(json_i64(&snapshot, "/generatedAt"), now_ms);
    assert_eq!(json_i64(&snapshot, "/summary/totalTokens"), 1750);
    assert_eq!(json_i64(&snapshot, "/summary/inputTokens"), 1050);
    assert_eq!(json_i64(&snapshot, "/summary/outputTokens"), 700);
    assert_eq!(json_i64(&snapshot, "/summary/reasoningTokens"), 50);
    assert_eq!(json_i64(&snapshot, "/summary/cacheCreationTokens"), 100);
    assert_eq!(json_i64(&snapshot, "/summary/cacheReadTokens"), 300);
    assert!((json_f64(&snapshot, "/summary/modelErrorRate") - 1.0 / 3.0).abs() < 1e-9);
    assert!((json_f64(&snapshot, "/summary/toolErrorRate") - 1.0 / 3.0).abs() < 1e-9);
    assert!((json_f64(&snapshot, "/summary/avgTimeToFirstTokenMs") - 180.0).abs() < 1e-9);
    assert_eq!(json_i64(&snapshot, "/summary/requestCount"), 3);
    assert_eq!(json_i64(&snapshot, "/summary/retryCount"), 2);
    assert_eq!(json_i64(&snapshot, "/summary/totalSessions"), 2);
    assert_eq!(json_i64(&snapshot, "/summary/totalTurns"), 3);
    assert_eq!(json_i64(&snapshot, "/summary/toolCallCount"), 3);
    assert_eq!(json_i64(&snapshot, "/summary/avgTurnDurationMs"), 4000);
    assert_eq!(json_i64(&snapshot, "/summary/longestSessionMs"), 8000);
    assert_eq!(json_i64(&snapshot, "/summary/activeDays"), 2);
    assert_eq!(json_i64(&snapshot, "/summary/currentStreakDays"), 2);
    assert_eq!(json_i64(&snapshot, "/summary/longestStreakDays"), 2);
    assert_eq!(json_i64(&snapshot, "/summary/peakDayTokens"), 1500);
    assert_eq!(
        json_str(&snapshot, "/summary/favoriteModel/modelId"),
        "glm-4.6"
    );
    assert_eq!(
        json_i64(&snapshot, "/summary/favoriteModel/totalTokens"),
        1500
    );
    assert_eq!(snapshot["models"][0]["modelId"], json!("glm-4.6"));
    assert_eq!(snapshot["models"][0]["totalTokens"], json!(1500));
    assert_eq!(snapshot["models"][0]["inputTokens"], json!(900));
    assert_eq!(snapshot["models"][0]["outputTokens"], json!(600));
    assert_eq!(snapshot["models"][0]["requestCount"], json!(2));
    assert_eq!(snapshot["models"][1]["modelId"], json!("glm-4.5"));
    assert_eq!(snapshot["models"][1]["totalTokens"], json!(250));
    assert_eq!(snapshot["tools"][0]["toolName"], json!("read_file"));
    assert_eq!(snapshot["tools"][0]["callCount"], json!(2));
    assert_eq!(snapshot["tools"][0]["errorCount"], json!(1));
    assert_eq!(snapshot["tools"][0]["avgDurationMs"], json!(200));
    assert_eq!(json_str(&snapshot, "/heatmap/startDate"), "2026-01-08");
    assert_eq!(json_str(&snapshot, "/heatmap/endDate"), "2026-01-15");
    assert!(snapshot["heatmap"]["weeks"].is_array());
    assert!(!snapshot["heatmap"]["weeks"].as_array().unwrap().is_empty());
    let daily_models = snapshot["dailyModelUsage"].as_array().unwrap();
    assert!(!daily_models.is_empty());
    let last_day = daily_models.last().unwrap();
    assert_eq!(last_day["date"], json!("2026-01-15"));
    assert_eq!(last_day["models"][0]["modelId"], json!("glm-4.6"));
    assert_eq!(last_day["models"][0]["totalTokens"], json!(1500));

    // Missing/empty database returns a zeroed snapshot rather than failing.
    let empty_temp = TempDir::new("usage-app-empty");
    let empty_service = build_service(
        &empty_temp,
        env,
        Some(Arc::new(MemoryCredentialAccess::new())),
        fixed_now(now_ms),
    );
    register_usage_stats_channel(&harness.server, empty_service);
    let empty_channel = Harness::new().await;
    register_usage_stats_channel(
        &empty_channel.server,
        build_service(
            &empty_temp,
            WitcodeEnv::default(),
            Some(Arc::new(MemoryCredentialAccess::new())),
            fixed_now(now_ms),
        ),
    );
    let empty = to_json(
        &empty_channel
            .channel(USAGE_STATS)
            .call(
                "getAppUsageSnapshot",
                args(vec![json!({ "range": "7d", "timeZone": "UTC" })]),
            )
            .await
            .expect("empty snapshot"),
    );
    assert_eq!(empty["summary"]["totalTokens"], json!(0));
    assert_eq!(empty["models"], json!([]));
    assert_eq!(empty["tools"], json!([]));
    assert_eq!(empty["summary"]["favoriteModel"], Json::Null);
    assert_eq!(json_str(&empty, "/source"), "agent-db");
}

#[tokio::test]
async fn usage_channel_validates_requests_and_reports_unknown_entries() {
    let temp = TempDir::new("usage-validation");
    let harness = Harness::new().await;
    let service = build_service(
        &temp,
        WitcodeEnv::default(),
        Some(Arc::new(MemoryCredentialAccess::new())),
        fixed_now(1_700_000_000_000),
    );
    register_usage_stats_channel(&harness.server, Arc::clone(&service));
    let channel = harness.channel(USAGE_STATS);

    let error = channel
        .call("getAppUsageSnapshot", args(vec![json!("bad")]))
        .await
        .expect_err("invalid request");
    assert_eq!(
        rpc_error(&error).message,
        "Invalid request: expected object, received string"
    );
    let error = channel
        .call(
            "getAppUsageSnapshot",
            args(vec![json!({ "preferredProviderId": 3 })]),
        )
        .await
        .expect_err("invalid property");
    assert_eq!(
        rpc_error(&error).message,
        "Invalid preferredProviderId: expected string, received number"
    );
    let error = channel
        .call("unknownUsageMethod", args(vec![]))
        .await
        .expect_err("unknown method");
    assert_eq!(
        rpc_error(&error).message,
        "Method not found: unknownUsageMethod"
    );
    let direct = UsageStatsChannel::new(service);
    let error = ServerChannel::<String>::listen(
        &direct,
        Arc::new("ctx".to_owned()),
        "onUsageChanged",
        args(vec![]),
        Arc::new(|_| {}),
    )
    .err()
    .expect("unknown event must be rejected");
    assert_eq!(rpc_error(&error).message, "Event not found: onUsageChanged");
}

#[tokio::test]
async fn get_snapshot_with_env_api_key_uses_monitor_endpoints() {
    let temp = TempDir::new("usage-monitor-env");
    let server = MockServer::start(|request: &MockRequest| match request.path() {
        "/api/monitor/usage/model-usage" => MockResponse::json(
            200,
            json!({
                "success": true,
                "code": 200,
                "data": {
                    "x_time": ["2026-01-14", "2026-01-15"],
                    "tokensUsage": [100, 200],
                    "modelCallCount": [2, 4],
                    "totalUsage": {
                        "totalTokensUsage": 300,
                        "totalModelCallCount": 6,
                        "modelSummaryList": [
                            { "modelName": "glm-4.6", "totalTokens": 300 }
                        ]
                    }
                }
            }),
        ),
        "/api/monitor/usage/tool-usage" => MockResponse::json(
            200,
            json!({
                "success": true,
                "data": {
                    "networkSearchCount": [1, 2],
                    "webReadMcpCount": [1, 0],
                    "zreadMcpCount": [0, 0],
                    "totalUsage": {
                        "totalNetworkSearchCount": 3,
                        "totalWebReadMcpCount": 1,
                        "totalZreadMcpCount": 0
                    }
                }
            }),
        ),
        _ => MockResponse::json(
            200,
            json!({ "success": false, "msg": "unexpected monitor path" }),
        ),
    })
    .await;
    let mut env = env_with_base(&server.base_url);
    env.set("WITCODE_BIGMODEL_USAGE_API_KEY", "env-key");
    let service = build_service(
        &temp,
        env,
        Some(Arc::new(MemoryCredentialAccess::new())),
        fixed_now(1_768_478_400_000),
    );
    let harness = Harness::new().await;
    register_usage_stats_channel(&harness.server, service);
    let channel = harness.channel(USAGE_STATS);

    let snapshot = to_json(
        &channel
            .call(
                "getSnapshot",
                args(vec![json!({ "range": "7d", "timeZone": "UTC" })]),
            )
            .await
            .expect("usage snapshot"),
    );
    assert_eq!(json_str(&snapshot, "/source"), "bigmodel-monitor");
    assert_eq!(json_i64(&snapshot, "/summary/totalEstimatedTokens"), 300);
    assert_eq!(json_i64(&snapshot, "/summary/totalSessions"), 6);
    assert_eq!(
        json_str(&snapshot, "/summary/favoriteModel/modelId"),
        "glm-4.6"
    );
    assert_eq!(snapshot["daily"].as_array().unwrap().len(), 2);
    assert_eq!(snapshot["daily"][0]["date"], json!("2026-01-14"));
    assert_eq!(snapshot["daily"][0]["totalEstimatedTokens"], json!(100));
    assert_eq!(snapshot["daily"][1]["messageCount"], json!(4));
    assert_eq!(snapshot["models"][0]["modelId"], json!("glm-4.6"));
    assert_eq!(snapshot["models"][0]["totalEstimatedTokens"], json!(300));
    assert_eq!(snapshot["models"][0]["share"], json!(1));
    assert_eq!(snapshot["tools"][0]["toolCode"], json!("network-search"));
    assert_eq!(snapshot["tools"][0]["totalCalls"], json!(3));
    assert_eq!(snapshot["tools"][1]["totalCalls"], json!(1));
    assert_eq!(
        snapshot["sourceProvider"],
        json!({ "id": "env:bigmodel-usage", "name": "BigModel" })
    );

    let requests = server.requests();
    assert_eq!(requests.len(), 2);
    for request in &requests {
        assert_eq!(request.header("authorization"), Some("env-key"));
        assert!(request.query().contains("startTime="));
        assert!(request.query().contains("endTime="));
    }
    let model_request = requests
        .iter()
        .find(|request| request.path() == "/api/monitor/usage/model-usage")
        .unwrap();
    assert!(model_request.query().contains("startTime="));

    // Without an env key or credentials, getSnapshot reports no_bigmodel_api_key.
    let no_key_service = build_service(
        &temp,
        env_with_base(&server.base_url),
        Some(Arc::new(MemoryCredentialAccess::new())),
        fixed_now(1_768_478_400_000),
    );
    let no_key_harness = Harness::new().await;
    register_usage_stats_channel(&no_key_harness.server, no_key_service);
    let error = no_key_harness
        .channel(USAGE_STATS)
        .call("getSnapshot", args(vec![json!({})]))
        .await
        .expect_err("missing key");
    assert_eq!(rpc_error(&error).message, "no_bigmodel_api_key");
}

#[tokio::test]
async fn coding_plan_usage_snapshot_parses_quota_and_degrades_optional_failures() {
    let temp = TempDir::new("usage-coding-plan-upstream");
    let server = MockServer::start(|request: &MockRequest| {
        let path = request.path();
        let query = request.query();
        if path == "/api/monitor/usage/quota/limit" {
            return MockResponse::json(200, quota_envelope());
        }
        if path.ends_with("/credit-usage/activity") {
            return MockResponse::json(
                200,
                json!({
                    "success": true,
                    "data": {
                        "summary": {
                            "totalTokens": 500,
                            "peakDailyTokens": 300,
                            "peakDailyTokensDate": "2026-01-14",
                            "totalUsageDurationMs": 1200,
                            "currentStreakDays": 2,
                            "longestStreakDays": 3
                        },
                        "series": [
                            { "date": "2026-01-14", "tokens": 300 },
                            { "date": "2026-01-15", "tokens": 200 }
                        ]
                    }
                }),
            );
        }
        if path.ends_with("/credit-usage/usage-detail") && query.contains("usageType=MODEL") {
            return MockResponse::text(500, "model detail down");
        }
        if path.ends_with("/credit-usage/usage-detail") && query.contains("usageType=MCP") {
            return MockResponse::json(
                200,
                json!({
                    "success": true,
                    "data": { "summary": { "totalCalls": 2 } }
                }),
            );
        }
        if path.ends_with("/model-performance-day") {
            return MockResponse::json(
                200,
                json!({
                    "success": true,
                    "data": {
                        "x_time": ["2026-01-15"],
                        "proMaxDecodeSpeed": [42.5]
                    }
                }),
            );
        }
        MockResponse::text(404, "not found")
    })
    .await;
    let service = build_service(
        &temp,
        env_with_base(&server.base_url),
        Some(start_plan_credentials()),
        fixed_now(1_768_478_400_000),
    );
    let harness = Harness::new().await;
    register_usage_stats_channel(&harness.server, service);
    let channel = harness.channel(USAGE_STATS);

    let snapshot = to_json(
        &channel
            .call(
                "getCodingPlanUsageSnapshot",
                args(vec![start_request(
                    json!({ "range": "7d", "timeZone": "UTC" }),
                )]),
            )
            .await
            .expect("coding plan usage snapshot"),
    );
    assert_eq!(json_str(&snapshot, "/range"), "7d");
    assert_eq!(json_i64(&snapshot, "/generatedAt"), 1_768_478_400_000);
    assert_eq!(
        json_str(&snapshot, "/sourceProvider/id"),
        START_PLAN_PROVIDER
    );
    assert_eq!(
        json_str(&snapshot, "/sourceProvider/name"),
        "BigModel - Coding Plan"
    );
    assert_eq!(json_str(&snapshot, "/quota/level"), "pro");
    assert_eq!(snapshot["quota"]["limits"].as_array().unwrap().len(), 2);
    assert_eq!(snapshot["quota"]["limits"][0]["type"], json!("TIME_LIMIT"));
    assert_eq!(snapshot["quota"]["limits"][0]["remaining"], json!(900));
    assert_eq!(json_i64(&snapshot, "/activity/summary/totalTokens"), 500);
    assert_eq!(
        json_i64(&snapshot, "/activity/summary/peakDailyTokens"),
        300
    );
    assert_eq!(
        snapshot["activity"]["summary"]["peakDailyTokensDate"],
        json!("2026-01-14")
    );
    assert_eq!(
        snapshot["activity"]["summary"]["currentStreakDays"],
        json!(2)
    );
    assert!(snapshot["activity"]["heatmap"].is_object());
    assert!(!snapshot["modelUsage"]["xTime"]
        .as_array()
        .unwrap()
        .is_empty());
    assert_eq!(snapshot["modelUsage"]["granularity"], json!("day"));
    assert_eq!(snapshot["health"]["xTime"], json!(["2026-01-15"]));
    assert_eq!(snapshot["health"]["proMaxDecodeSpeed"], json!([42.5]));
    assert!(snapshot["detail"]["model"].is_object());
    assert!(snapshot["detail"]["tool"].is_object());

    let requests = server.requests();
    assert_eq!(requests.len(), 5);
    for request in &requests {
        // Monitor endpoints receive the resolved API key verbatim (no Bearer prefix, matching
        // upstream `createBigModelUsageHeaders`).
        assert_eq!(request.header("authorization"), Some("jwt-token"));
    }
    let quota = requests
        .iter()
        .find(|request| request.path() == "/api/monitor/usage/quota/limit")
        .unwrap();
    assert_eq!(quota.method, "GET");
    assert!(quota.query().is_empty());

    let activity = requests
        .iter()
        .find(|request| request.path().ends_with("/credit-usage/activity"))
        .unwrap();
    assert_eq!(activity.path(), "/api/monitor/credit-usage/activity");
    assert!(activity.query().contains("type=1"));
    assert!(activity.query().contains("startTime="));

    let model_detail = requests
        .iter()
        .filter(|request| request.path().ends_with("/credit-usage/usage-detail"))
        .find(|request| request.query().contains("usageType=MODEL"))
        .unwrap();
    assert!(model_detail.query().contains("type=1"));
    let tool_detail = requests
        .iter()
        .filter(|request| request.path().ends_with("/credit-usage/usage-detail"))
        .find(|request| request.query().contains("usageType=MCP"))
        .unwrap();
    assert!(tool_detail.query().contains("usageType=MCP"));

    let performance = requests
        .iter()
        .find(|request| request.path().ends_with("/model-performance-day"))
        .unwrap();
    assert_eq!(
        performance.path(),
        "/api/monitor/usage/model-performance-day"
    );

    // Invalid coding plan provider id is rejected before HTTP.
    let error = channel
        .call(
            "getCodingPlanUsageSnapshot",
            args(vec![json!({ "preferredProviderId": "zai" })]),
        )
        .await
        .expect_err("non coding plan provider");
    assert_eq!(rpc_error(&error).message, "no_bigmodel_api_key");
    assert_eq!(server.request_count(), 5);
}

#[tokio::test]
async fn coding_plan_regular_tps_caches_and_returns_undefined_when_missing() {
    let temp = TempDir::new("usage-tps-cache");
    let clock = Arc::new(AtomicI64::new(1_768_478_400_000));
    let clock_for_service = Arc::clone(&clock);
    let mode = Arc::new(AtomicUsize::new(0));
    let mode_for_handler = Arc::clone(&mode);
    let server = MockServer::start(move |request: &MockRequest| {
        if !request.path().ends_with("/model-performance-day") {
            return MockResponse::text(404, "not found");
        }
        match mode_for_handler.load(Ordering::SeqCst) {
            0 => MockResponse::json(
                200,
                json!({
                    "success": true,
                    "data": { "proMaxDecodeSpeed": [10, 0, 42.5, null, -3] }
                }),
            ),
            1 => MockResponse::json(
                200,
                json!({
                    "success": true,
                    "data": { "proMaxDecodeSpeed": [0, -1] }
                }),
            ),
            2 => MockResponse::text(500, r#"{"message":"rate limited"}"#),
            _ => MockResponse::json(
                200,
                json!({
                    "success": true,
                    "data": { "proMaxDecodeSpeed": [7.25] }
                }),
            ),
        }
    })
    .await;
    let service = build_service(
        &temp,
        env_with_base(&server.base_url),
        Some(start_plan_credentials()),
        Arc::new(move || clock_for_service.load(Ordering::SeqCst)),
    );
    let harness = Harness::new().await;
    register_usage_stats_channel(&harness.server, service);
    let channel = harness.channel(USAGE_STATS);

    let request = start_request(json!({ "timeZone": "UTC" }));
    let first = channel
        .call("getCodingPlanRegularTps", args(vec![request.clone()]))
        .await
        .expect("tps");
    assert_eq!(first, Value::Float(42.5));
    assert_eq!(server.request_count(), 1);

    // Cached within the 5 minute TTL.
    let cached = channel
        .call("getCodingPlanRegularTps", args(vec![request.clone()]))
        .await
        .expect("cached tps");
    assert_eq!(cached, Value::Float(42.5));
    assert_eq!(server.request_count(), 1);

    // After TTL expiry a new request is made.
    clock.fetch_add(301_000, Ordering::SeqCst);
    mode.store(3, Ordering::SeqCst);
    let refreshed = channel
        .call("getCodingPlanRegularTps", args(vec![request]))
        .await
        .expect("refreshed tps");
    assert_eq!(refreshed, Value::Float(7.25));
    assert_eq!(server.request_count(), 2);

    // A different cache key is used for a different time zone; no positive speed -> undefined.
    mode.store(1, Ordering::SeqCst);
    let shanghai = start_request(json!({ "timeZone": "Asia/Shanghai" }));
    let missing = channel
        .call("getCodingPlanRegularTps", args(vec![shanghai.clone()]))
        .await
        .expect("missing tps");
    assert_eq!(missing, Value::Undefined);
    assert_eq!(server.request_count(), 3);
    let missing_cached = channel
        .call("getCodingPlanRegularTps", args(vec![shanghai]))
        .await
        .expect("missing cached tps");
    assert_eq!(missing_cached, Value::Undefined);
    assert_eq!(server.request_count(), 3);

    // Non-2xx surfaces as ApiError with upstream message extraction.
    mode.store(2, Ordering::SeqCst);
    let london = start_request(json!({ "timeZone": "Europe/London" }));
    let error = channel
        .call("getCodingPlanRegularTps", args(vec![london]))
        .await
        .expect_err("api error");
    let rpc = rpc_error(&error);
    assert_eq!(rpc.name, "ApiError");
    assert_eq!(rpc.message, "rate limited");
    assert_eq!(rpc.status, Some(Value::Int(500)));

    // Non coding-plan providers are rejected up front.
    let error = channel
        .call(
            "getCodingPlanRegularTps",
            args(vec![json!({ "preferredProviderId": "zai" })]),
        )
        .await
        .expect_err("non coding plan");
    assert_eq!(rpc_error(&error).message, "no_bigmodel_api_key");
}

#[tokio::test]
async fn reset_flow_maps_status_use_opportunity_and_history_read() {
    let temp = TempDir::new("usage-reset");
    let server = MockServer::start(|request: &MockRequest| {
        let path = request.path();
        match path {
            "/api/v1/coding-plan/reset/status" => MockResponse::json(
                200,
                json!({
                    "code": 0,
                    "data": {
                        "available_five_hour_resets": [
                            { "expire_at": 1_760_000_000_000i64 }
                        ],
                        "available_week_resets": [
                            { "expire_at": 1_760_100_000_000i64 }
                        ],
                        "latest_five_hour_reset_history": { "used_at": 1_759_999_000_000i64 },
                        "latest_week_reset_history": null,
                        "has_unread_history": true
                    }
                }),
            ),
            "/api/v1/coding-plan/reset/use" => {
                MockResponse::json(200, json!({ "code": 0, "data": { "used": true } }))
            }
            "/api/v1/coding-plan/reset/opportunity" => {
                let body = request.json();
                let idempotency = body
                    .get("idempotency_key")
                    .and_then(Json::as_str)
                    .unwrap_or("");
                match idempotency {
                    "idem-3301" => MockResponse::json(
                        200,
                        json!({
                            "code": 3301,
                            "data": { "granted": false, "next_try_at": 1_760_000_100_000i64 }
                        }),
                    ),
                    "idem-429" => MockResponse::text(429, r#"{"message":"slow down"}"#)
                        .with_header("retry-after", "30"),
                    _ => MockResponse::json(200, json!({ "code": 0, "data": { "granted": true } })),
                }
            }
            "/api/v1/coding-plan/reset/history/read" => {
                MockResponse::json(200, json!({ "code": 0 }))
            }
            _ => MockResponse::text(404, "not found"),
        }
    })
    .await;
    let service = build_service(
        &temp,
        env_with_base(&server.base_url),
        Some(start_plan_credentials()),
        fixed_now(1_768_478_400_000),
    );
    let harness = Harness::new().await;
    register_usage_stats_channel(&harness.server, service);
    let channel = harness.channel(USAGE_STATS);

    let status = to_json(
        &channel
            .call(
                "getCodingPlanResetStatus",
                args(vec![start_request(json!({}))]),
            )
            .await
            .expect("reset status"),
    );
    assert_eq!(
        json_i64(&status, "/availableFiveHourResets/0/expireAt"),
        1_760_000_000_000i64
    );
    assert_eq!(
        status["availableFiveHourResets"].as_array().unwrap().len(),
        1
    );
    assert_eq!(
        json_i64(&status, "/availableWeekResets/0/expireAt"),
        1_760_100_000_000i64
    );
    assert_eq!(status["availableWeekResets"].as_array().unwrap().len(), 1);
    assert_eq!(
        json_i64(&status, "/latestFiveHourResetHistory/usedAt"),
        1_759_999_000_000i64
    );
    assert_eq!(status["latestWeekResetHistory"], Json::Null);
    assert_eq!(status["hasUnreadHistory"], json!(true));

    let status_request = server
        .requests_for_path("/api/v1/coding-plan/reset/status")
        .remove(0);
    assert_eq!(
        status_request.header("authorization"),
        Some("Bearer jwt-token")
    );
    assert_eq!(
        status_request.header("x-bigmodel-authorization"),
        Some("login-access")
    );
    assert_eq!(
        status_request.header("bigmodel-target-type"),
        Some("PERSONAL")
    );
    assert_eq!(status_request.header("content-type"), None);
    assert_eq!(status_request.method, "GET");

    let used = to_json(
        &channel
            .call(
                "useCodingPlanReset",
                args(vec![start_request(json!({
                    "idempotencyKey": " idem-use ",
                    "resetType": "FIVE_HOUR"
                }))]),
            )
            .await
            .expect("use reset"),
    );
    assert_eq!(used, json!({ "used": true }));
    let use_request = server
        .requests_for_path("/api/v1/coding-plan/reset/use")
        .remove(0);
    assert_eq!(use_request.method, "POST");
    assert_eq!(use_request.header("content-type"), Some("application/json"));
    assert_eq!(
        use_request.json(),
        json!({ "idempotency_key": "idem-use", "reset_type": "FIVE_HOUR" })
    );
    assert_eq!(use_request.header("bigmodel-target-type"), Some("PERSONAL"));

    let denied = to_json(
        &channel
            .call(
                "requestCodingPlanResetOpportunity",
                args(vec![start_request(
                    json!({ "idempotencyKey": "idem-3301" }),
                )]),
            )
            .await
            .expect("3301 opportunity"),
    );
    assert_eq!(denied["granted"], json!(false));
    assert_eq!(json_i64(&denied, "/nextTryAt"), 1_760_000_100_000i64);
    let granted = to_json(
        &channel
            .call(
                "requestCodingPlanResetOpportunity",
                args(vec![start_request(
                    json!({ "idempotencyKey": "idem-granted" }),
                )]),
            )
            .await
            .expect("granted opportunity"),
    );
    assert_eq!(granted, json!({ "granted": true, "nextTryAt": Json::Null }));
    let opportunity_body = server
        .requests_for_path("/api/v1/coding-plan/reset/opportunity")
        .remove(0)
        .json();
    assert_eq!(opportunity_body, json!({ "idempotency_key": "idem-3301" }));

    let throttled = channel
        .call(
            "requestCodingPlanResetOpportunity",
            args(vec![start_request(json!({ "idempotencyKey": "idem-429" }))]),
        )
        .await
        .expect_err("429 opportunity");
    assert_eq!(
        rpc_error(&throttled).message,
        "coding_plan_reset_opportunity_throttled"
    );

    let marked = channel
        .call(
            "markCodingPlanResetHistoryRead",
            args(vec![start_request(json!({}))]),
        )
        .await
        .expect("mark history read");
    assert_eq!(marked, Value::Undefined);
    let mark_request = server
        .requests_for_path("/api/v1/coding-plan/reset/history/read")
        .remove(0);
    assert_eq!(mark_request.method, "POST");
    assert_eq!(
        mark_request.header("authorization"),
        Some("Bearer jwt-token")
    );
    assert_eq!(
        mark_request.header("x-bigmodel-authorization"),
        Some("login-access")
    );
    assert_eq!(mark_request.header("bigmodel-target-type"), None);
    assert_eq!(mark_request.header("content-type"), None);
    assert!(mark_request.body.is_empty());

    // Validation errors happen before any HTTP request.
    let error = channel
        .call(
            "useCodingPlanReset",
            args(vec![start_request(
                json!({ "idempotencyKey": "   ", "resetType": "FIVE_HOUR" }),
            )]),
        )
        .await
        .expect_err("empty idempotency key");
    assert_eq!(
        rpc_error(&error).message,
        "coding_plan_reset_invalid_idempotency_key"
    );
    let error = channel
        .call(
            "useCodingPlanReset",
            args(vec![start_request(
                json!({ "idempotencyKey": "idem-x", "resetType": "YEAR" }),
            )]),
        )
        .await
        .expect_err("invalid reset type");
    assert_eq!(
        rpc_error(&error).message,
        "coding_plan_reset_invalid_reset_type"
    );

    // Missing coding plan provider id is rejected for every coding-plan method.
    for method in [
        "getCodingPlanResetStatus",
        "useCodingPlanReset",
        "requestCodingPlanResetOpportunity",
        "markCodingPlanResetHistoryRead",
    ] {
        let error = channel
            .call(method, args(vec![json!({})]))
            .await
            .expect_err("missing provider");
        assert_eq!(rpc_error(&error).message, "no_bigmodel_api_key");
    }
}

#[tokio::test]
async fn credits_and_entitlement_snapshots() {
    let temp = TempDir::new("usage-credits-entitlement");
    let server = MockServer::start(|request: &MockRequest| match request.path() {
        "/api/biz/boosterPack/usage/remaining" => MockResponse::json(
            200,
            json!({
                "code": 200,
                "data": {
                    "remainingPercent": 42.5,
                    "packageCount": 2,
                    "nearestExpireTime": "2026-02-01T00:00:00Z"
                }
            }),
        ),
        "/api/biz/boosterPack/products" => MockResponse::json(
            200,
            json!({
                "code": 200,
                "data": {
                    "purchasable": true,
                    "maxPurchaseNum": 5,
                    "subscriptionVersion": "v2",
                    "products": [{ "id": "p1" }]
                }
            }),
        ),
        "/api/monitor/usage/model-usage" => MockResponse::json(
            200,
            json!({
                "success": true,
                "code": 200,
                "data": {
                    "x_time": ["2026-01-15"],
                    "tokensUsage": [300],
                    "modelCallCount": [6],
                    "totalUsage": {
                        "totalTokensUsage": 300,
                        "totalModelCallCount": 6,
                        "modelSummaryList": [
                            { "modelName": "glm-4.6", "totalTokens": 300 }
                        ]
                    }
                }
            }),
        ),
        "/api/monitor/usage/tool-usage" => MockResponse::json(
            200,
            json!({
                "success": true,
                "data": {
                    "networkSearchCount": [0],
                    "webReadMcpCount": [0],
                    "zreadMcpCount": [0],
                    "totalUsage": {
                        "totalNetworkSearchCount": 0,
                        "totalWebReadMcpCount": 0,
                        "totalZreadMcpCount": 0
                    }
                }
            }),
        ),
        "/api/v1/zcode-plan/billing/balance" => {
            assert_eq!(request.header("authorization"), Some("Bearer jwt-token"));
            assert!(request
                .query()
                .contains(&format!("app_version={}", env!("CARGO_PKG_VERSION"))));
            MockResponse::json(
                200,
                json!({
                    "code": 0,
                    "data": {
                        "server_time": 1_760_000_000i64,
                        "plans": [{
                            "plan_id": "start-plan",
                            "name": "Start Plan",
                            "status": "active",
                            "starts_at": 1_759_000_000i64,
                            "ends_at": 1_761_000_000i64,
                            "entitlements": [{
                                "entitlement_id": "ent-1",
                                "show_name": "Models",
                                "period": "monthly",
                                "effective_at": 1_759_000_000i64
                            }]
                        }],
                        "balances": [{
                            "entitlement_id": "ent-1",
                            "plan_id": "start-plan",
                            "bucket_id": "b1",
                            "meter": "tokens",
                            "unit_type": "token",
                            "show_name": "GLM 4.6",
                            "capabilities": ["model:chat", "model:tool"],
                            "total_units": 1000,
                            "used_units": 100,
                            "remaining_units": 900,
                            "expires_at": 1_760_300_000i64,
                            "period_start": 1_759_000_000i64,
                            "period_end": 1_761_000_000i64
                        }]
                    }
                }),
            )
        }
        _ => MockResponse::text(404, "not found"),
    })
    .await;
    let service = build_service(
        &temp,
        env_with_base(&server.base_url),
        Some(start_plan_credentials()),
        fixed_now(1_768_478_400_000),
    );
    let harness = Harness::new().await;
    register_usage_stats_channel(&harness.server, service);
    let channel = harness.channel(USAGE_STATS);

    let credits = to_json(
        &channel
            .call(
                "getCodingPlanCredits",
                args(vec![json!({
                    "preferredProviderId": INDIVIDUAL_PROVIDER,
                    "accountAccess": individual_access()
                })]),
            )
            .await
            .expect("credits"),
    );
    assert_eq!(json_i64(&credits, "/generatedAt"), 1_768_478_400_000);
    assert_eq!(json_f64(&credits, "/balance/remainingPercent"), 42.5);
    assert_eq!(json_i64(&credits, "/balance/packageCount"), 2);
    assert_eq!(
        json_str(&credits, "/balance/nearestExpireTime"),
        "2026-02-01T00:00:00Z"
    );
    assert_eq!(
        credits["purchase"],
        json!({
            "purchasable": true,
            "maxPurchaseNum": 5,
            "subscriptionVersion": "v2",
            "hasProducts": true
        })
    );
    let credit_requests = server.requests();
    assert_eq!(credit_requests.len(), 2);
    for request in &credit_requests {
        assert_eq!(request.header("authorization"), Some("login-access"));
    }
    let missing_account = channel
        .call("getCodingPlanCredits", args(vec![json!({})]))
        .await
        .expect_err("credits require personal account");
    assert_eq!(
        rpc_error(&missing_account).message,
        "coding_plan_credits_personal_account_required"
    );

    // Entitlement without a request and without credentials is not configured.
    let empty_service = build_service(
        &temp,
        env_with_base(&server.base_url),
        Some(Arc::new(MemoryCredentialAccess::new())),
        fixed_now(1_768_478_400_000),
    );
    let empty_harness = Harness::new().await;
    register_usage_stats_channel(&empty_harness.server, empty_service);
    let empty_channel = empty_harness.channel(USAGE_STATS);
    let not_configured = to_json(
        &empty_channel
            .call("getEntitlementSnapshot", args(vec![]))
            .await
            .expect("not configured entitlement"),
    );
    assert_eq!(json_i64(&not_configured, "/generatedAt"), 1_768_478_400_000);
    assert_eq!(not_configured["authenticated"], json!(true));
    assert_eq!(not_configured["unavailableReason"], json!("not_configured"));
    assert_eq!(not_configured["context"], json!({ "scope": "personal" }));
    assert_eq!(not_configured["provider"], Json::Null);
    assert_eq!(not_configured["remaining"], Json::Null);
    assert_eq!(not_configured["subscription"], Json::Null);
    assert_eq!(not_configured["quota"], Json::Null);
    assert_eq!(not_configured["mcpQuota"], Json::Null);

    // Start plan entitlement via getEntitlementSnapshot (and getSnapshot).
    let request = start_request(json!({}));
    let entitlement = to_json(
        &channel
            .call("getEntitlementSnapshot", args(vec![request.clone()]))
            .await
            .expect("start plan entitlement"),
    );
    assert_eq!(json_i64(&entitlement, "/generatedAt"), 1_768_478_400_000);
    assert_eq!(entitlement["authenticated"], json!(true));
    assert_eq!(json_i64(&entitlement, "/serverTime"), 1_760_000_000_000i64);
    assert_eq!(entitlement["context"], json!({ "scope": "personal" }));
    assert_eq!(
        entitlement["provider"],
        json!({ "id": START_PLAN_PROVIDER, "name": "BigModel - Coding Plan" })
    );
    assert_eq!(json_i64(&entitlement, "/remaining/count"), 900);
    assert_eq!(entitlement["remaining"]["isShow"], json!(true));
    assert!((json_f64(&entitlement, "/remaining/percentage") - 0.9).abs() < 1e-9);
    assert_eq!(
        json_i64(&entitlement, "/remaining/nextResetTime"),
        1_760_300_000_000i64
    );
    let details = &entitlement["subscription"]["details"][0];
    assert_eq!(details["productId"], json!("start-plan"));
    assert_eq!(details["productName"], json!("Start Plan"));
    assert_eq!(details["billingCycle"], json!("monthly"));
    assert_eq!(details["purchaseTime"], Json::Null);
    assert_eq!(details["renewTime"], Json::Null);
    assert_eq!(details["entitlements"][0]["entitlementId"], json!("ent-1"));
    assert_eq!(details["entitlements"][0]["showName"], json!("Models"));
    assert!(details["beginTime"].as_str().unwrap().ends_with('Z'));
    assert_eq!(entitlement["quota"]["level"], json!("Start"));
    let limits = entitlement["quota"]["limits"].as_array().unwrap();
    assert_eq!(limits.len(), 1);
    assert_eq!(limits[0]["type"], json!("ent-1"));
    assert_eq!(limit_i64(&entitlement, "unit"), 1000);
    assert_eq!(limit_i64(&entitlement, "number"), 1000);
    assert_eq!(limit_i64(&entitlement, "usage"), 100);
    assert_eq!(limit_i64(&entitlement, "currentValue"), 100);
    assert_eq!(limit_i64(&entitlement, "remaining"), 900);
    assert!((json_f64(&entitlement, "/quota/limits/0/percentage") - 0.9).abs() < 1e-9);
    assert_eq!(
        limit_i64(&entitlement, "nextResetTime"),
        1_760_300_000_000i64
    );
    assert_eq!(limits[0]["meter"], json!("tokens"));
    assert_eq!(limits[0]["unitType"], json!("token"));
    assert_eq!(limits[0]["period"], json!("monthly"));
    assert_eq!(limits[0]["planId"], json!("start-plan"));
    assert_eq!(limits[0]["bucketId"], json!("b1"));
    assert_eq!(
        limits[0]["usageDetails"],
        json!([
            { "modelCode": "chat", "displayName": "GLM 4.6", "usage": 100 },
            { "modelCode": "tool", "displayName": "GLM 4.6", "usage": 100 }
        ])
    );
    assert!(entitlement.get("mcpQuota").is_none());

    // getSnapshot is the monitor-based usage snapshot; for a start-plan provider it
    // resolves the account credential (raw JWT, no Bearer prefix) and keeps the provider.
    let snapshot = to_json(
        &channel
            .call("getSnapshot", args(vec![request]))
            .await
            .expect("start plan monitor snapshot"),
    );
    assert_eq!(json_str(&snapshot, "/source"), "bigmodel-monitor");
    assert_eq!(
        snapshot["sourceProvider"],
        json!({ "id": START_PLAN_PROVIDER, "name": "BigModel - Coding Plan" })
    );
    assert_eq!(json_i64(&snapshot, "/summary/totalEstimatedTokens"), 300);
    assert_eq!(
        json_str(&snapshot, "/summary/favoriteModel/modelId"),
        "glm-4.6"
    );
    let balance_requests = server.requests_for_path("/api/v1/zcode-plan/billing/balance");
    assert_eq!(balance_requests.len(), 1);
    assert_eq!(
        balance_requests[0].header("authorization"),
        Some("Bearer jwt-token")
    );
    let model_requests = server.requests_for_path("/api/monitor/usage/model-usage");
    assert_eq!(model_requests.len(), 1);
    assert_eq!(model_requests[0].header("authorization"), Some("jwt-token"));
    let tool_requests = server.requests_for_path("/api/monitor/usage/tool-usage");
    assert_eq!(tool_requests.len(), 1);
    assert_eq!(tool_requests[0].header("authorization"), Some("jwt-token"));
}

#[tokio::test]
async fn entitlement_validates_team_account_access_and_requires_material() {
    let temp = TempDir::new("usage-entitlement-team");
    let server = MockServer::start(|_request| MockResponse::text(404, "not found")).await;
    let service = build_service(
        &temp,
        env_with_base(&server.base_url),
        Some(Arc::new(MemoryCredentialAccess::new())),
        fixed_now(1_768_478_400_000),
    );
    let harness = Harness::new().await;
    register_usage_stats_channel(&harness.server, service);
    let channel = harness.channel(USAGE_STATS);

    let error = channel
        .call(
            "getEntitlementSnapshot",
            args(vec![json!({
                "preferredProviderId": "account:bigmodel-team-coding-plan",
                "accountAccess": {
                    "type": "zhipu-account",
                    "family": "bigmodel",
                    "planKind": "team-coding-plan",
                    "organizationId": "org-1",
                    "projectId": "proj-1"
                }
            })]),
        )
        .await
        .expect_err("missing productId");
    assert_eq!(rpc_error(&error).message, "Invalid accountAccess.productId");

    let error = channel
        .call(
            "getEntitlementSnapshot",
            args(vec![json!({
                "preferredProviderId": "account:bigmodel-team-coding-plan",
                "accountAccess": {
                    "type": "zhipu-account",
                    "family": "bigmodel",
                    "planKind": "team-coding-plan",
                    "productId": "prod-1",
                    "organizationId": "org-1",
                    "projectId": "proj-1"
                }
            })]),
        )
        .await
        .expect_err("team requires account material");
    assert_eq!(rpc_error(&error).message, "coding_plan_account_required");
    assert_eq!(server.request_count(), 0);
}
