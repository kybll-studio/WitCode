mod support;

use std::sync::Arc;

use serde_json::json;
use witcode_share::{
    implemented_channel_names, register_conversation_share_channel, ConversationShareService,
    ConversationShareServiceOptions,
};
use witcode_storage::paths::WitcodePaths;

use support::{
    args, capabilities_json, rpc_details, to_json, Harness, MockResponse, MockServer, TempDir,
};

fn managed_item(status: &str) -> serde_json::Value {
    json!({
        "share_id": "sid-1",
        "share_code": "code-1",
        "share_url": "https://zcode.z.ai/share/code-1",
        "title": "Shared report",
        "access_mode": "private",
        "status": status,
        "created_at": 1_700_000_000_000_i64,
        "expires_at": 1_700_086_400_000_i64,
        "source_session_id": "sess-1",
        "artifact_url_max_ttl_seconds": 30
    })
}

#[tokio::test]
async fn unknown_method_and_event_errors_use_contract_text() {
    let temp = TempDir::new("protocol-unknown");
    let harness = Harness::new().await;
    let service = ConversationShareService::with_options(
        ConversationShareServiceOptions::new(WitcodePaths::with_base_dir(temp.path()))
            .with_base_url("http://127.0.0.1:1/api/v1"),
    );
    let direct = Arc::new(witcode_share::ConversationShareChannel::new(Arc::new(
        service,
    )));
    harness
        .server
        .register_channel("conversation-share", direct.clone());
    let channel = harness.channel("conversation-share");
    let error = channel
        .call("doesNotExist", args(vec![]))
        .await
        .unwrap_err();
    assert_eq!(error.message(), "Method not found: doesNotExist");
    let error = witcode_rpc::ServerChannel::<String>::listen(
        direct.as_ref(),
        Arc::new("test-ctx".to_owned()),
        "onUnknownEvent",
        witcode_rpc::Value::String("op".to_owned()),
        Arc::new(|_| {}),
    )
    .err()
    .expect("unknown event must fail");
    assert_eq!(error.message(), "Event not found: onUnknownEvent");
    assert_eq!(implemented_channel_names(), ["conversation-share"]);
}

#[tokio::test]
async fn capabilities_require_auth_and_send_bearer_header() {
    let temp = TempDir::new("protocol-cap");
    let server = MockServer::start(|request| {
        assert_eq!(request.path, "/api/v1/shares/capabilities");
        if request.header("authorization") != Some("Bearer secret-token") {
            return MockResponse::json(401, json!({"code": 3201, "msg": "missing token"}));
        }
        MockResponse::json(
            200,
            json!({"code": 0, "msg": "", "data": capabilities_json()}),
        )
    })
    .await;

    // No token configured -> clear local authentication_required error, no HTTP call.
    let harness = Harness::new().await;
    let service = ConversationShareService::with_options(
        ConversationShareServiceOptions::new(WitcodePaths::with_base_dir(temp.path()))
            .with_base_url(&server.base_url)
            .with_token_provider(Arc::new(|| Box::pin(async { None }))),
    );
    register_conversation_share_channel(&harness.server, service);
    let channel = harness.channel("conversation-share");
    let error = channel
        .call("getCapabilities", args(vec![]))
        .await
        .unwrap_err();
    assert_eq!(
        error.message(),
        "Conversation share authentication required"
    );
    let rpc = error.as_rpc().expect("rpc error");
    assert_eq!(rpc.name, "ConversationShareClientError");
    assert_eq!(
        rpc.kind,
        Some(witcode_rpc::Value::String(
            "authentication_required".to_owned()
        ))
    );
    assert_eq!(rpc.status, Some(witcode_rpc::Value::Int(401)));
    let details = rpc_details(&error);
    assert_eq!(details["status"], 401);
    assert!(details["reasonCode"].is_string());
    assert!(server.recorded().is_empty());

    // Token configured -> success and Authorization header present.
    let harness = Harness::new().await;
    let service = ConversationShareService::with_options(
        ConversationShareServiceOptions::new(WitcodePaths::with_base_dir(temp.path()))
            .with_base_url(&server.base_url)
            .with_token("secret-token"),
    );
    register_conversation_share_channel(&harness.server, service);
    let channel = harness.channel("conversation-share");
    let value = channel
        .call("getCapabilities", args(vec![]))
        .await
        .expect("capabilities");
    let caps = to_json(&value);
    assert_eq!(caps["schema_version"], 1);
    assert_eq!(caps["max_rows"], 1000);
    assert_eq!(caps["allowed_artifacts"].as_array().unwrap().len(), 3);
    assert_eq!(caps["access_modes"].as_array().unwrap().len(), 3);
    let requests = server.recorded();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].method, "GET");
    assert_eq!(
        requests[0].header("authorization"),
        Some("Bearer secret-token")
    );
    assert!(requests[0].header("x-request-id").is_some());
}

#[tokio::test]
async fn http_errors_map_to_classified_rpc_errors() {
    let temp = TempDir::new("protocol-errors");
    // Rate limited envelope with Retry-After seconds.
    let rate_server = MockServer::start(|_| {
        MockResponse::json(429, json!({"code": 3002, "msg": "slow down"}))
            .with_header("Retry-After", "2")
    })
    .await;
    let harness = Harness::new().await;
    let service = ConversationShareService::with_options(
        ConversationShareServiceOptions::new(WitcodePaths::with_base_dir(temp.path()))
            .with_base_url(&rate_server.base_url)
            .with_token("t"),
    );
    register_conversation_share_channel(&harness.server, service);
    let channel = harness.channel("conversation-share");
    let error = channel
        .call("getCapabilities", args(vec![]))
        .await
        .unwrap_err();
    let rpc = error.as_rpc().expect("rpc error");
    assert_eq!(rpc.name, "ConversationShareClientError");
    assert_eq!(
        rpc.kind,
        Some(witcode_rpc::Value::String("rate_limited".to_owned()))
    );
    assert_eq!(rpc.code, Some(witcode_rpc::Value::Int(3002)));
    assert_eq!(rpc.status, Some(witcode_rpc::Value::Int(429)));
    assert_eq!(rpc.retry_after_ms, Some(witcode_rpc::Value::Int(2000)));
    assert_eq!(rpc.message, "slow down");

    // Non-JSON gateway failure.
    let gateway_server =
        MockServer::start(|_| MockResponse::bytes(503, "text/html", b"<html>down</html>".to_vec()))
            .await;
    let harness = Harness::new().await;
    let service = ConversationShareService::with_options(
        ConversationShareServiceOptions::new(WitcodePaths::with_base_dir(temp.path()))
            .with_base_url(&gateway_server.base_url)
            .with_token("t"),
    );
    register_conversation_share_channel(&harness.server, service);
    let channel = harness.channel("conversation-share");
    let error = channel
        .call("getCapabilities", args(vec![]))
        .await
        .unwrap_err();
    let rpc = error.as_rpc().expect("rpc error");
    assert_eq!(
        rpc.kind,
        Some(witcode_rpc::Value::String("service_unavailable".to_owned()))
    );
    assert_eq!(rpc.message, "Conversation share API failed with HTTP 503");
    assert_eq!(rpc.status, Some(witcode_rpc::Value::Int(503)));

    // Success status with invalid JSON -> invalid_contract.
    let broken_server =
        MockServer::start(|_| MockResponse::bytes(200, "application/json", b"not-json".to_vec()))
            .await;
    let harness = Harness::new().await;
    let service = ConversationShareService::with_options(
        ConversationShareServiceOptions::new(WitcodePaths::with_base_dir(temp.path()))
            .with_base_url(&broken_server.base_url)
            .with_token("t"),
    );
    register_conversation_share_channel(&harness.server, service);
    let channel = harness.channel("conversation-share");
    let error = channel
        .call("getCapabilities", args(vec![]))
        .await
        .unwrap_err();
    let rpc = error.as_rpc().expect("rpc error");
    assert_eq!(
        rpc.kind,
        Some(witcode_rpc::Value::String("invalid_contract".to_owned()))
    );
    assert_eq!(
        rpc.message,
        "Conversation share API response does not match the client contract"
    );
}

#[tokio::test]
async fn managed_share_methods_round_trip() {
    let temp = TempDir::new("protocol-managed");
    let server =
        MockServer::start(
            |request| match (request.method.as_str(), request.path.as_str()) {
                ("GET", path) if path.starts_with("/api/v1/shares/mine?") => MockResponse::json(
                    200,
                    json!({
                        "code": 0,
                        "msg": "",
                        "data": {"items": [managed_item("active")], "next_cursor": "cur-2"}
                    }),
                ),
                ("POST", "/api/v1/shares/mine/sid-1/revoke") => MockResponse::json(
                    200,
                    json!({"code": 0, "msg": "", "data": managed_item("revoked")}),
                ),
                ("POST", "/api/v1/shares/mine/sid-1/restore") => MockResponse::json(
                    200,
                    json!({"code": 0, "msg": "", "data": managed_item("active")}),
                ),
                ("DELETE", "/api/v1/shares/mine/sid-1") => {
                    MockResponse::json(200, json!({"code": 0, "msg": "", "data": null}))
                }
                other => MockResponse::json(
                    404,
                    json!({"code": 3211, "msg": format!("unexpected {other:?}")}),
                ),
            },
        )
        .await;
    let harness = Harness::new().await;
    let service = ConversationShareService::with_options(
        ConversationShareServiceOptions::new(WitcodePaths::with_base_dir(temp.path()))
            .with_base_url(&server.base_url)
            .with_token("token-managed"),
    );
    register_conversation_share_channel(&harness.server, service);
    let channel = harness.channel("conversation-share");

    let listed = channel
        .call("listManagedShares", args(vec![json!({"cursor": "a b"})]))
        .await
        .expect("list managed shares");
    let listed = to_json(&listed);
    assert_eq!(listed["items"][0]["share_id"], "sid-1");
    assert_eq!(listed["next_cursor"], "cur-2");
    let revoke = channel
        .call("revokeManagedShare", args(vec![json!("sid-1")]))
        .await
        .expect("revoke");
    assert_eq!(to_json(&revoke)["status"], "revoked");
    let restore = channel
        .call("restoreManagedShare", args(vec![json!("sid-1")]))
        .await
        .expect("restore");
    assert_eq!(to_json(&restore)["status"], "active");
    let deleted = channel
        .call("deleteManagedShare", args(vec![json!("sid-1")]))
        .await
        .expect("delete");
    assert_eq!(to_json(&deleted), serde_json::Value::Null);

    let requests = server.recorded();
    assert_eq!(
        requests[0].path,
        "/api/v1/shares/mine?limit=20&cursor=a%20b"
    );
    assert!(requests
        .iter()
        .all(|request| request.header("authorization") == Some("Bearer token-managed")));
    assert!(requests
        .iter()
        .any(|request| request.method == "DELETE" && request.path == "/api/v1/shares/mine/sid-1"));
}
