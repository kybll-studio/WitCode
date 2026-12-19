mod support {
    #[path = "common.rs"]
    pub mod common;
    #[path = "mock_http.rs"]
    pub mod mock_http;
}

use std::collections::BTreeMap;
use std::time::Duration;

use serde_json::json;
use witcode_mcp::{
    CommonServerConfig, FailureKind, HttpServerConfig, McpServerStatusKind, ServerConfig,
    TransportKind,
};
use witcode_mcp_runtime::{McpRuntime, McpRuntimeError, McpRuntimeOptions};

use support::common::{wait_until, TempDir};
use support::mock_http::{MockHttpBehavior, MockHttpServer};

fn http_config(url: &str, headers: BTreeMap<String, String>) -> ServerConfig {
    ServerConfig::Http(HttpServerConfig {
        url: url.to_string(),
        headers,
        oauth: None,
        common: CommonServerConfig::default(),
    })
}

#[tokio::test]
async fn streamable_http_connect_call_redaction_stop_restart_and_shutdown() {
    let temp = TempDir::new("http-lifecycle");
    let http_server = MockHttpServer::start(MockHttpBehavior::default()).await;
    let mut headers = BTreeMap::new();
    headers.insert(
        "Authorization".to_string(),
        "Bearer super-secret".to_string(),
    );
    headers.insert("X-Api-Key".to_string(), "secret-key-value".to_string());

    let runtime = McpRuntime::load(
        McpRuntimeOptions::new()
            .with_working_directory(temp.path().to_path_buf())
            .with_server("http_mock", http_config(&http_server.url(), headers)),
    )
    .expect("build http runtime");

    let status = runtime.server_status("http_mock").expect("status");
    assert_eq!(status.status, McpServerStatusKind::Disconnected);
    assert_eq!(status.transport, TransportKind::Http);
    assert_eq!(status.descriptor.transport, TransportKind::Http);
    assert!(status.descriptor.redacted_config.contains("Authorization"));
    assert!(status.descriptor.redacted_config.contains("X-Api-Key"));
    assert!(!status.descriptor.redacted_config.contains("super-secret"));
    assert!(!status
        .descriptor
        .redacted_config
        .contains("secret-key-value"));
    let serialized = serde_json::to_string(&runtime.server_statuses()).unwrap();
    assert!(!serialized.contains("super-secret"));
    assert!(!serialized.contains("secret-key-value"));

    let mut events = runtime.subscribe_events();
    let started = runtime.start_server("http_mock").await.expect("start http");
    assert_eq!(started.status, McpServerStatusKind::Connected);
    assert_eq!(started.tool_count, 2);
    assert_eq!(http_server.request_count("initialize"), 1);
    assert_eq!(http_server.request_count("tools/list"), 1);
    let session_id = started.session_id.clone().expect("http session id");
    assert!(session_id.starts_with("mock-http-session-"));

    // Custom headers and the negotiated session header are sent on the wire.
    let (initialize_headers, tools_list_headers) = {
        let state = http_server.state.lock().unwrap();
        let initialize_headers = state.requests_for("initialize")[0].headers.clone();
        let tools_list_headers = state.requests_for("tools/list")[0].headers.clone();
        (initialize_headers, tools_list_headers)
    };
    assert_eq!(
        initialize_headers.get("authorization").map(String::as_str),
        Some("Bearer super-secret")
    );
    assert_eq!(
        initialize_headers.get("x-api-key").map(String::as_str),
        Some("secret-key-value")
    );
    assert_eq!(
        tools_list_headers.get("mcp-session-id").map(String::as_str),
        Some(session_id.as_str())
    );

    let tools = runtime.list_tools();
    let names: Vec<&str> = tools.iter().map(|tool| tool.name.as_str()).collect();
    assert!(names.contains(&"mcp__http_mock__http_echo"));
    assert!(names.contains(&"mcp__http_mock__http_fail"));
    let echo_tool = runtime.find_tool("mcp__http_mock__http_echo").unwrap();
    assert_eq!(
        echo_tool
            .annotations
            .as_ref()
            .and_then(|annotations| annotations.read_only_hint),
        Some(true)
    );

    let result = runtime
        .call_tool("mcp__http_mock__http_echo", json!({"text": "hello"}), None)
        .await
        .expect("http_echo call");
    assert!(!result.is_error());
    assert_eq!(result.text_contents(), vec!["http:hello"]);
    assert_eq!(result.structured_content, Some(json!({"text": "hello"})));

    let failed = runtime
        .call_tool("mcp__http_mock__http_fail", json!({}), None)
        .await
        .expect("http_fail call");
    assert!(failed.is_error());
    assert_eq!(failed.text_contents(), vec!["http boom"]);

    let error = runtime
        .call_tool("mcp__http_mock__missing", json!({}), None)
        .await
        .unwrap_err();
    assert!(
        matches!(error, McpRuntimeError::ToolNotFound(_)),
        "{error:?}"
    );

    // Stop disconnects and sends DELETE for the HTTP session.
    let stopped = runtime.stop_server("http_mock").await.expect("stop http");
    assert_eq!(stopped.status, McpServerStatusKind::Disconnected);
    assert!(
        wait_until(Duration::from_secs(3), || {
            http_server.deleted_sessions().contains(&session_id)
        })
        .await,
        "expected DELETE for session {session_id}; deleted={:?}",
        http_server.deleted_sessions()
    );
    assert!(runtime.list_tools().is_empty());
    let error = runtime
        .call_tool(
            "mcp__http_mock__http_echo",
            json!({"text": "offline"}),
            None,
        )
        .await
        .unwrap_err();
    assert!(
        matches!(error, McpRuntimeError::ServerNotConnected { .. }),
        "{error:?}"
    );

    // Start again opens a new session, restart forces another fresh connection.
    let restarted = runtime
        .start_server("http_mock")
        .await
        .expect("start again");
    assert_eq!(restarted.status, McpServerStatusKind::Connected);
    let second_session = restarted.session_id.clone().expect("second session");
    assert_ne!(second_session, session_id);
    assert!(runtime
        .call_tool("mcp__http_mock__http_echo", json!({"text": "again"}), None)
        .await
        .is_ok());
    assert_eq!(http_server.request_count("initialize"), 2);

    let forced = runtime
        .restart_server("http_mock")
        .await
        .expect("restart http");
    assert_eq!(forced.status, McpServerStatusKind::Connected);
    let third_session = forced.session_id.clone().expect("third session");
    assert_ne!(third_session, second_session);
    assert_eq!(http_server.request_count("initialize"), 3);
    assert!(
        wait_until(Duration::from_secs(3), || {
            http_server.deleted_sessions().contains(&second_session)
        })
        .await,
        "expected DELETE for restarted session {second_session}; deleted={:?}",
        http_server.deleted_sessions()
    );
    let after_restart = runtime
        .call_tool(
            "mcp__http_mock__http_echo",
            json!({"text": "restarted"}),
            None,
        )
        .await
        .expect("call after restart");
    assert_eq!(after_restart.text_contents(), vec!["http:restarted"]);

    // Status event includes http transport descriptor.
    let mut saw_connected_event = false;
    while let Ok(event) = events.try_recv() {
        if let witcode_mcp_runtime::McpRuntimeEvent::ServerStatusChanged {
            name, descriptor, ..
        } = event
        {
            if name == "http_mock" && descriptor.transport == TransportKind::Http {
                saw_connected_event = true;
            }
        }
    }
    assert!(saw_connected_event);

    // Shutdown closes the active session.
    runtime.shutdown().await;
    assert!(runtime.is_closed());
    assert!(
        wait_until(Duration::from_secs(3), || {
            http_server.deleted_sessions().contains(&third_session)
        })
        .await,
        "expected DELETE on shutdown; deleted={:?}",
        http_server.deleted_sessions()
    );
    assert!(matches!(
        runtime.start_server("http_mock").await.unwrap_err(),
        McpRuntimeError::Closed
    ));
}

#[tokio::test]
async fn http_unauthorized_start_failure_is_reported_in_status() {
    let temp = TempDir::new("http-unauthorized");
    let http_server = MockHttpServer::start(MockHttpBehavior {
        unauthorized: true,
        ..MockHttpBehavior::default()
    })
    .await;
    let runtime = McpRuntime::load(
        McpRuntimeOptions::new()
            .with_working_directory(temp.path().to_path_buf())
            .with_server(
                "http_denied",
                http_config(&http_server.url(), BTreeMap::new()),
            ),
    )
    .expect("runtime");

    let error = runtime.start_server("http_denied").await.unwrap_err();
    match &error {
        McpRuntimeError::ServerStartFailed {
            server,
            message,
            failure_kind,
        } => {
            assert_eq!(server, "http_denied");
            assert!(message.contains("401"), "{message}");
            assert_eq!(*failure_kind, Some(FailureKind::NotAuthenticated));
        }
        other => panic!("expected ServerStartFailed, got {other:?}"),
    }
    let status = runtime.server_status("http_denied").unwrap();
    assert_eq!(status.status, McpServerStatusKind::Failed);
    assert_eq!(status.failure_kind, Some(FailureKind::NotAuthenticated));
    assert!(status.error.as_deref().unwrap_or("").contains("401"));
    assert_eq!(status.tool_count, 0);
    assert!(runtime.list_tools().is_empty());
    assert!(matches!(
        runtime
            .call_tool("mcp__http_denied__http_echo", json!({}), None)
            .await
            .unwrap_err(),
        McpRuntimeError::ServerNotConnected { .. }
    ));

    // Other servers are unaffected: a parallel failing server does not poison healthy ones.
    let outcome = runtime.start_all().await.expect("start_all");
    assert!(outcome.errors.contains_key("http_denied"));

    runtime.shutdown().await;
}
