#[path = "support/mock_http.rs"]
mod mock_http;

use mock_http::{json_args, MockHttpBehavior, MockHttpServer};
use serde_json::{json, Map};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use witcode_mcp::{
    CallToolOptions, ClientOptions, FailureKind, HttpTransportConfig, McpClient, McpError,
    ProgressNotification, StreamableHttpTransport, TransportKind,
};

async fn connect_http(
    server: &MockHttpServer,
    headers: BTreeMap<String, String>,
) -> Result<McpClient, McpError> {
    let config = HttpTransportConfig::new(&server.url(), headers)?;
    let transport = StreamableHttpTransport::new(config)?;
    McpClient::connect(
        Arc::new(transport),
        ClientOptions::new().with_timeout_ms(5000),
    )
    .await
}

#[tokio::test(flavor = "multi_thread")]
async fn streamable_http_json_sse_headers_and_delete_session() {
    let server = MockHttpServer::start(MockHttpBehavior::default()).await;
    let mut headers = BTreeMap::new();
    headers.insert("X-Api-Key".to_string(), "test-secret".to_string());
    let client = connect_http(&server, headers).await.expect("HTTP connect");
    assert_eq!(client.transport_type(), TransportKind::Http);
    assert_eq!(client.protocol_version().as_deref(), Some("2025-11-25"));
    assert_eq!(client.session_id().as_deref(), Some("session-1"));
    assert!(client.supports_tools());

    {
        let state = server.state.lock().unwrap();
        let initialize = state.requests_for("POST", "initialize");
        assert_eq!(initialize.len(), 1);
        let init_headers = &initialize[0].headers;
        let accept = init_headers.get("accept").cloned().unwrap_or_default();
        assert!(accept.contains("application/json"), "accept: {accept}");
        assert!(accept.contains("text/event-stream"), "accept: {accept}");
        assert_eq!(
            init_headers.get("content-type").map(String::as_str),
            Some("application/json")
        );
        assert_eq!(
            init_headers.get("x-api-key").map(String::as_str),
            Some("test-secret")
        );
        assert_eq!(initialize[0].path, "/mcp");

        let initialized = state.requests_for("POST", "notifications/initialized");
        assert_eq!(initialized.len(), 1);
        assert_eq!(
            initialized[0]
                .headers
                .get("mcp-session-id")
                .map(String::as_str),
            Some("session-1")
        );
        assert_eq!(
            initialized[0]
                .headers
                .get("mcp-protocol-version")
                .map(String::as_str),
            Some("2025-11-25")
        );
    }

    assert_eq!(client.ping().await.unwrap(), json!({}));
    let tools = client.list_all_tools().await.unwrap();
    assert_eq!(tools.len(), 3);
    assert!(tools.iter().any(|tool| tool.name == "echo"));

    // Plain JSON response tool call.
    let echo = client
        .call_tool(
            "echo",
            json_args(json!({"text": "hi"})),
            CallToolOptions::default(),
        )
        .await
        .unwrap();
    assert_eq!(echo.text_contents(), vec!["http:hi"]);
    assert_eq!(echo.structured_content, Some(json!({"echo": "hi"})));
    assert_eq!(
        echo.meta.as_ref().and_then(|meta| meta.get("transport")),
        Some(&json!("http"))
    );
    assert_eq!(
        echo.extra.get("passthrough"),
        Some(&json!({"custom": true}))
    );

    // SSE streamed response with progress notifications.
    let progress_seen: Arc<Mutex<Vec<ProgressNotification>>> = Arc::new(Mutex::new(Vec::new()));
    let progress_clone = progress_seen.clone();
    let callback: witcode_mcp::ProgressCallback = Arc::new(move |notification| {
        progress_clone.lock().unwrap().push(notification);
    });
    let sse_result = client
        .call_tool(
            "progress",
            Map::new(),
            CallToolOptions {
                on_progress: Some(callback),
                ..CallToolOptions::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(sse_result.text_contents(), vec!["sse done"]);
    assert_eq!(sse_result.structured_content, Some(json!({"via": "sse"})));
    let seen = progress_seen.lock().unwrap().clone();
    assert_eq!(seen.len(), 2, "expected 2 SSE progress notifications");
    assert_eq!(seen[0].progress, 1.0);
    assert_eq!(seen[1].progress, 2.0);
    assert_eq!(seen[1].total, Some(2.0));

    // SSE response without progress token (multiple data lines + keepalive comment).
    let sse_plain = client
        .call_tool("progress", Map::new(), CallToolOptions::default())
        .await
        .unwrap();
    assert_eq!(sse_plain.text_contents(), vec!["sse done"]);

    let failed = client
        .call_tool("fail", Map::new(), CallToolOptions::default())
        .await
        .unwrap();
    assert!(failed.is_error());

    let rpc_error = client
        .call_tool("missing", Map::new(), CallToolOptions::default())
        .await
        .unwrap_err();
    assert!(matches!(
        rpc_error,
        McpError::JsonRpc(ref error) if error.code == -32602
    ));

    {
        let state = server.state.lock().unwrap();
        let calls = state.requests_for("POST", "tools/call");
        assert!(calls.len() >= 5);
        for request in calls {
            assert_eq!(
                request.headers.get("mcp-session-id").map(String::as_str),
                Some("session-1")
            );
            assert_eq!(
                request
                    .headers
                    .get("mcp-protocol-version")
                    .map(String::as_str),
                Some("2025-11-25")
            );
            let accept = request.headers.get("accept").cloned().unwrap_or_default();
            assert!(accept.contains("application/json"));
            assert!(accept.contains("text/event-stream"));
        }
    }

    client.close().await;
    {
        let state = server.state.lock().unwrap();
        assert!(state.deleted_sessions.contains(&"session-1".to_string()));
        let deletes: Vec<_> = state
            .requests
            .iter()
            .filter(|request| request.method == "DELETE")
            .collect();
        assert_eq!(deletes.len(), 1);
        assert_eq!(
            deletes[0].headers.get("mcp-session-id").map(String::as_str),
            Some("session-1")
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn streamable_http_unauthorized_normalizes_http_status() {
    let server = MockHttpServer::start(MockHttpBehavior {
        unauthorized: true,
        ..MockHttpBehavior::default()
    })
    .await;
    let error = connect_http(&server, BTreeMap::new())
        .await
        .err()
        .expect("401 must fail connect");
    match &error {
        McpError::HttpStatus { status, .. } => assert_eq!(*status, 401),
        other => panic!("expected HttpStatus(401), got {other:?}"),
    }
    assert_eq!(error.failure_kind(), FailureKind::NotAuthenticated);
    assert_eq!(error.error_code().as_deref(), Some("401"));
}

#[tokio::test(flavor = "multi_thread")]
async fn streamable_http_session_expiry_404_is_normalized() {
    let server = MockHttpServer::start(MockHttpBehavior {
        expire_first_tool_call: true,
        expire_status: 404,
        ..MockHttpBehavior::default()
    })
    .await;
    let client = connect_http(&server, BTreeMap::new())
        .await
        .expect("connect");
    assert_eq!(client.session_id().as_deref(), Some("session-1"));

    let error = client
        .call_tool(
            "echo",
            json_args(json!({"text": "x"})),
            CallToolOptions::default(),
        )
        .await
        .unwrap_err();
    match &error {
        McpError::SessionExpired { status, body } => {
            assert_eq!(*status, 404);
            assert!(body.contains("Session not found"), "body: {body}");
        }
        other => panic!("expected SessionExpired, got {other:?}"),
    }
    assert!(error.is_reconnect_retryable());
    assert!(client.session_id().is_none());
    client.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn streamable_http_session_expiry_400_body_is_normalized() {
    let server = MockHttpServer::start(MockHttpBehavior {
        expire_first_tool_call: true,
        expire_status: 400,
        ..MockHttpBehavior::default()
    })
    .await;
    let client = connect_http(&server, BTreeMap::new())
        .await
        .expect("connect");
    let error = client
        .call_tool(
            "echo",
            json_args(json!({"text": "x"})),
            CallToolOptions::default(),
        )
        .await
        .unwrap_err();
    match &error {
        McpError::SessionExpired { status, body } => {
            assert_eq!(*status, 400);
            assert!(body.contains("Server not initialized"), "body: {body}");
        }
        other => panic!("expected SessionExpired, got {other:?}"),
    }
    assert!(error.is_reconnect_retryable());
    client.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn streamable_http_rejects_invalid_url_and_protocol_version() {
    let invalid = HttpTransportConfig::new("ftp://127.0.0.1/mcp", BTreeMap::new());
    assert!(matches!(invalid, Err(McpError::Config(_))));

    let server = MockHttpServer::start(MockHttpBehavior {
        protocol_version: "1999-01-01".to_string(),
        ..MockHttpBehavior::default()
    })
    .await;
    let error = connect_http(&server, BTreeMap::new())
        .await
        .err()
        .expect("unsupported protocol version must fail");
    assert!(
        matches!(error, McpError::UnsupportedProtocolVersion(_)),
        "got {error:?}"
    );
}
