#[path = "support/mock_http.rs"]
mod mock_http;

use mock_http::{json_args, MockHttpBehavior, MockHttpServer};
use serde_json::{json, Map};
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tempfile::tempdir;
use witcode_mcp::{
    extract_mcp_servers_from_config, parse_server_config_value, CallToolOptions,
    DiagnosticSeverity, FailureKind, McpAppsDisplayMode, McpAppsToolVisibility, McpManager,
    McpManagerEvent, McpManagerOptions, McpServerStatusKind, McpToolDescriptor, ProtocolEra,
    ServerConfig, ServerSourceKind, TransportKind, WorkspaceMcpTrustStore, WorkspaceTrustGate,
    CONFIG_MCP_SERVER_INVALID,
};

fn mock_bin() -> &'static str {
    env!("CARGO_BIN_EXE_witcode-mcp-mock-server")
}

fn path_arg(path: &Path) -> String {
    path.to_string_lossy().to_string()
}

async fn wait_until<F: FnMut() -> bool>(timeout_ms: u64, mut predicate: F) -> bool {
    let deadline = Instant::now() + Duration::from_millis(timeout_ms);
    loop {
        if predicate() {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

fn make_stdio_config(args: Vec<String>, source: Option<ServerSourceKind>) -> ServerConfig {
    let mut config = parse_server_config_value(&json!({
        "type": "stdio",
        "command": mock_bin(),
        "args": args
    }))
    .unwrap();
    if let Some(source) = source {
        config.set_source(source);
    }
    config
}

fn find_tool<'a>(tools: &'a [McpToolDescriptor], prefixed_name: &str) -> &'a McpToolDescriptor {
    tools
        .iter()
        .find(|tool| tool.name == prefixed_name)
        .unwrap_or_else(|| {
            panic!(
                "tool {prefixed_name} not found in {:?}",
                tools.iter().map(|t| &t.name).collect::<Vec<_>>()
            )
        })
}

#[tokio::test(flavor = "multi_thread")]
async fn manager_multi_server_status_tools_and_disconnect() {
    let dir = tempdir().unwrap();
    let log_path = dir.path().join("alpha.log");
    let http_server = MockHttpServer::start(MockHttpBehavior::default()).await;
    let options = McpManagerOptions::default().with_working_directory(dir.path());
    let manager = McpManager::new(options);

    manager
        .add_server(
            "alpha",
            make_stdio_config(
                vec![
                    "--log".to_string(),
                    path_arg(&log_path),
                    "--page-size".to_string(),
                    "2".to_string(),
                ],
                Some(ServerSourceKind::User),
            ),
        )
        .unwrap();
    let mut beta_config = parse_server_config_value(&json!({
        "type": "http",
        "url": http_server.url(),
        "headers": {"X-Test": "1"}
    }))
    .unwrap();
    beta_config.set_source(ServerSourceKind::User);
    manager.add_server("beta", beta_config).unwrap();
    let mut off_config = parse_server_config_value(&json!({
        "type": "stdio",
        "command": mock_bin(),
        "enabled": false
    }))
    .unwrap();
    off_config.set_source(ServerSourceKind::User);
    manager.add_server("off", off_config).unwrap();

    assert_eq!(
        manager.status("alpha").unwrap().status,
        McpServerStatusKind::Disconnected
    );
    assert_eq!(
        manager.status("beta").unwrap().status,
        McpServerStatusKind::Disconnected
    );
    assert_eq!(
        manager.status("off").unwrap().status,
        McpServerStatusKind::Disabled
    );
    assert_eq!(
        manager.status("alpha").unwrap().transport,
        TransportKind::Stdio
    );
    assert_eq!(
        manager.status("beta").unwrap().transport,
        TransportKind::Http
    );

    let mut events = manager.subscribe();
    let alpha_status = manager.connect_server("alpha").await.unwrap();
    assert_eq!(alpha_status.status, McpServerStatusKind::Connected);
    assert_eq!(alpha_status.tool_count, 11);
    assert_eq!(alpha_status.protocol_era, Some(ProtocolEra::Legacy));
    assert!(alpha_status.workspace_trust.is_none());
    assert!(alpha_status.error.is_none());
    assert!(alpha_status.failure_kind.is_none());
    let alpha_pid = alpha_status.pid.expect("alpha pid");
    assert_eq!(alpha_status.protocol_version.as_deref(), Some("2025-11-25"));

    // Status JSON matches the upstream snapshot shape (never leaks Rust-only extras).
    let serialized = serde_json::to_value(&alpha_status).unwrap();
    assert_eq!(serialized["status"], "connected");
    assert_eq!(serialized["transport"], "stdio");
    assert_eq!(serialized["toolCount"], 11);
    assert_eq!(serialized["protocolEra"], "legacy");
    assert!(serialized["updatedAt"].is_string());
    assert!(serialized.get("name").is_none());
    assert!(serialized.get("protocolVersion").is_none());
    assert!(serialized.get("workspaceTrust").is_none());
    assert!(serialized.get("error").is_none());
    assert!(serialized.get("failureKind").is_none());

    // Manager events include connected status.
    let mut saw_connected = false;
    for _ in 0..6 {
        match tokio::time::timeout(Duration::from_millis(200), events.recv()).await {
            Ok(Ok(McpManagerEvent::StatusChanged { name, status }))
                if name == "alpha" && status.status == McpServerStatusKind::Connected =>
            {
                saw_connected = true;
                break;
            }
            Ok(Ok(_)) | Err(_) => {}
            Ok(Err(_)) => break,
        }
    }
    assert!(saw_connected, "expected connected status event");

    let tools = manager.server_tools("alpha");
    assert_eq!(tools.len(), 11);
    assert!(tools
        .iter()
        .all(|tool| tool.name.starts_with("mcp__alpha__")));
    let add = find_tool(&tools, "mcp__alpha__add");
    assert_eq!(add.server_name, "alpha");
    assert_eq!(add.tool_name, "add");
    assert!(add.always_load);
    assert_eq!(add.search_hint.as_deref(), Some("add two numbers"));
    assert_eq!(add.timeout_ms, Some(45_000));
    assert!(add.output_schema.is_some());
    assert_eq!(
        add.visibility,
        vec![McpAppsToolVisibility::Model, McpAppsToolVisibility::App]
    );
    let ui = add.ui.as_ref().expect("add ui meta");
    assert_eq!(ui.resource_uri, "ui://mock/widget.html");
    assert_eq!(ui.prefers_border, Some(true));
    assert_eq!(
        ui.csp.as_ref().and_then(|csp| csp.connect_domains.clone()),
        Some(vec!["https://api.example.test".to_string()])
    );
    let echo = find_tool(&tools, "mcp__alpha__echo");
    let echo_ui = echo.ui.as_ref().expect("echo legacy ui meta");
    assert_eq!(echo_ui.resource_uri, "ui://mock/widget.html");
    assert_eq!(
        echo_ui.preferred_display_mode,
        Some(McpAppsDisplayMode::Inline)
    );
    assert_eq!(
        echo_ui
            .csp
            .as_ref()
            .and_then(|csp| csp.connect_domains.clone()),
        Some(vec!["https://api.example.test".to_string()])
    );
    assert_eq!(
        echo.visibility,
        vec![McpAppsToolVisibility::Model, McpAppsToolVisibility::App]
    );

    let add_result = manager
        .call_tool(
            "mcp__alpha__add",
            json_args(json!({"a": 4, "b": 6})),
            CallToolOptions::default(),
        )
        .await
        .unwrap();
    assert_eq!(add_result.text_contents(), vec!["10"]);
    assert_eq!(add_result.structured_content, Some(json!({"sum": 10.0})));

    // Second (HTTP) server connects and contributes prefixed tool names.
    let beta_status = manager.connect_server("beta").await.unwrap();
    assert_eq!(beta_status.status, McpServerStatusKind::Connected);
    assert_eq!(beta_status.transport, TransportKind::Http);
    assert_eq!(beta_status.tool_count, 3);
    assert_eq!(beta_status.session_id.as_deref(), Some("session-1"));
    let beta_tools = manager.server_tools("beta");
    let beta_echo = find_tool(&beta_tools, "mcp__beta__echo");
    assert_eq!(beta_echo.tool_name, "echo");
    let beta_progress = find_tool(&beta_tools, "mcp__beta__progress");
    assert_eq!(beta_progress.visibility, vec![McpAppsToolVisibility::Model]);
    assert_eq!(
        beta_progress.ui.as_ref().map(|ui| ui.resource_uri.as_str()),
        Some("ui://http/widget.html")
    );
    let beta_result = manager
        .call_tool(
            "mcp__beta__echo",
            json_args(json!({"text": "web"})),
            CallToolOptions::default(),
        )
        .await
        .unwrap();
    assert_eq!(beta_result.text_contents(), vec!["http:web"]);
    assert_eq!(
        manager.list_tools().len(),
        14,
        "11 stdio tools + 3 http tools"
    );
    assert_eq!(manager.list_visible_tools().len(), 14);

    // Disabled server stays disabled and has no tools.
    let off_status = manager.connect_server("off").await.unwrap();
    assert_eq!(off_status.status, McpServerStatusKind::Disabled);
    assert_eq!(off_status.tool_count, 0);
    assert!(manager.server_tools("off").is_empty());

    // Disconnect cleans up the stdio process and removes tools.
    let disconnected = manager.disconnect_server("alpha").await.unwrap();
    assert_eq!(disconnected.status, McpServerStatusKind::Disconnected);
    assert_eq!(disconnected.tool_count, 0);
    assert!(manager.server_tools("alpha").is_empty());
    assert!(
        wait_until(4000, || !witcode_mcp::process_tree::is_process_alive(
            alpha_pid
        ))
        .await
    );
    assert!(matches!(
        manager
            .call_tool("mcp__alpha__echo", Map::new(), CallToolOptions::default())
            .await,
        Err(witcode_mcp::McpError::Protocol(_))
    ));

    manager.close().await;
    assert!(manager.is_closed());
    assert_eq!(
        manager.status("beta").unwrap().status,
        McpServerStatusKind::Disconnected
    );
    assert!(http_server
        .state
        .lock()
        .unwrap()
        .deleted_sessions
        .contains(&"session-1".to_string()));
    assert!(matches!(
        manager.connect_server("alpha").await,
        Err(witcode_mcp::McpError::ConnectionClosed(_))
    ));
    assert!(matches!(
        manager.connect_server("missing").await,
        Err(witcode_mcp::McpError::ServerNotFound(_))
    ));
}

#[tokio::test(flavor = "multi_thread")]
async fn manager_workspace_trust_gate_pending_approval_and_invalidation() {
    let dir = tempdir().unwrap();
    let store_path = dir
        .path()
        .join("security")
        .join("workspace-mcp-trust-v1.json");
    let store = WorkspaceMcpTrustStore::new(&store_path, "ws-1", dir.path());
    let source_paths = vec!["/repo/witcode.json".to_string()];
    let gate = Arc::new(WorkspaceTrustGate::new(store.clone(), source_paths.clone()));
    let options = McpManagerOptions::default()
        .with_working_directory(dir.path())
        .with_trust_gate(gate);
    let manager = McpManager::new(options);

    let log_path = dir.path().join("docs.log");
    let config = make_stdio_config(
        vec!["--log".to_string(), path_arg(&log_path)],
        Some(ServerSourceKind::Workspace),
    );
    manager.add_server("docs", config.clone()).unwrap();
    let initial = manager.status("docs").unwrap();
    assert_eq!(initial.status, McpServerStatusKind::Untrusted);
    assert!(initial.pending_trust());
    assert_eq!(initial.tool_count, 0);
    let review = initial.workspace_trust.clone().expect("trust review");
    assert_eq!(review.declaration_digest.len(), 64);
    assert!(!review.trusted);
    assert!(review.configured_enabled);
    assert_eq!(review.transport, TransportKind::Stdio);
    assert_eq!(review.source_paths, source_paths);
    let display_cwd = path_arg(dir.path());
    assert_eq!(review.display, config.redacted_display(Some(&display_cwd)));
    let serialized = serde_json::to_value(&initial).unwrap();
    assert_eq!(
        serialized["workspaceTrust"]["declarationDigest"],
        review.declaration_digest
    );
    assert_eq!(serialized["workspaceTrust"]["configuredEnabled"], true);

    // Pending trust cannot be connected and never spawns the process.
    let pending_status = manager.connect_server("docs").await.unwrap();
    assert_eq!(pending_status.status, McpServerStatusKind::Untrusted);
    assert!(pending_status.pending_trust());
    assert!(!log_path.exists(), "untrusted server must not be started");

    // Approval for this exact declaration digest enables connection.
    store
        .decide("docs", &review.declaration_digest, true)
        .unwrap();
    let connected = manager.connect_server("docs").await.unwrap();
    assert_eq!(connected.status, McpServerStatusKind::Connected);
    assert_eq!(connected.tool_count, 11);
    assert!(!connected.pending_trust());
    let connected_review = connected.workspace_trust.clone().unwrap();
    assert!(connected_review.trusted);
    assert_eq!(
        connected_review.declaration_digest,
        review.declaration_digest
    );
    let connected_pid = connected.pid.expect("docs pid");

    // Revoking trust while connected tears the connection down on the next connect.
    store
        .decide("docs", &review.declaration_digest, false)
        .unwrap();
    let revoked = manager.connect_server("docs").await.unwrap();
    assert_eq!(revoked.status, McpServerStatusKind::Untrusted);
    assert!(revoked.pending_trust());
    assert!(revoked
        .workspace_trust
        .as_ref()
        .is_some_and(|review| !review.trusted));
    assert!(
        wait_until(4000, || !witcode_mcp::process_tree::is_process_alive(
            connected_pid
        ))
        .await,
        "revoking trust must terminate the running server"
    );

    // Changing the declaration invalidates trust until re-approved.
    let mut changed = config.clone();
    if let ServerConfig::Stdio(stdio) = &mut changed {
        stdio.env.insert("CHANGED".to_string(), "1".to_string());
    }
    manager.add_server("docs", changed.clone()).unwrap();
    let changed_initial = manager.status("docs").unwrap();
    assert_eq!(changed_initial.status, McpServerStatusKind::Untrusted);
    let changed_review = changed_initial.workspace_trust.clone().unwrap();
    assert_ne!(changed_review.declaration_digest, review.declaration_digest);
    assert!(!changed_review.trusted);
    let changed_connect = manager.connect_server("docs").await.unwrap();
    assert_eq!(changed_connect.status, McpServerStatusKind::Untrusted);

    // Disabled workspace server shows disabled with review metadata.
    let mut disabled = changed.clone();
    disabled.common_mut().enabled = Some(false);
    manager.add_server("disabled-ws", disabled).unwrap();
    let disabled_status = manager.connect_server("disabled-ws").await.unwrap();
    assert_eq!(disabled_status.status, McpServerStatusKind::Disabled);
    let disabled_review = disabled_status.workspace_trust.clone().unwrap();
    assert!(!disabled_review.configured_enabled);
    assert!(!disabled_status.pending_trust());

    // Workspace configs without a trust gate fail closed.
    let manager_without_gate =
        McpManager::new(McpManagerOptions::default().with_working_directory(dir.path()));
    let log_without_gate = dir.path().join("without-gate.log");
    manager_without_gate
        .add_server(
            "ws-no-gate",
            make_stdio_config(
                vec!["--log".to_string(), path_arg(&log_without_gate)],
                Some(ServerSourceKind::Workspace),
            ),
        )
        .unwrap();
    assert_eq!(
        manager_without_gate.status("ws-no-gate").unwrap().status,
        McpServerStatusKind::Untrusted
    );
    let no_gate_status = manager_without_gate
        .connect_server("ws-no-gate")
        .await
        .unwrap();
    assert_eq!(no_gate_status.status, McpServerStatusKind::Untrusted);
    assert!(no_gate_status.error.is_some());
    assert!(!log_without_gate.exists());
    manager_without_gate.close().await;

    manager.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn manager_notifications_refresh_tools_and_forward_resource_updates() {
    let dir = tempdir().unwrap();
    let log_path = dir.path().join("notify.log");
    let manager = McpManager::new(McpManagerOptions::default().with_working_directory(dir.path()));
    manager
        .add_server(
            "notify",
            make_stdio_config(vec!["--log".to_string(), path_arg(&log_path)], None),
        )
        .unwrap();
    let mut events = manager.subscribe();
    let status = manager.connect_server("notify").await.unwrap();
    assert_eq!(status.tool_count, 11);

    let mutate = manager
        .call_tool(
            "mcp__notify__mutate",
            Map::new(),
            CallToolOptions::default(),
        )
        .await
        .unwrap();
    assert_eq!(mutate.text_contents(), vec!["mutated"]);

    let refreshed = wait_until(4000, || {
        manager
            .status("notify")
            .map(|status| status.tool_count == 12)
            .unwrap_or(false)
    })
    .await;
    assert!(
        refreshed,
        "tool catalog was not refreshed after list_changed"
    );
    let tools = manager.server_tools("notify");
    let dynamic = find_tool(&tools, "mcp__notify__dynamic_tool");
    assert_eq!(dynamic.timeout_ms, Some(1000));
    assert_eq!(manager.refresh_tools("notify").await.unwrap(), 12);

    let mut saw_tools_changed = false;
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline {
        match tokio::time::timeout(Duration::from_millis(200), events.recv()).await {
            Ok(Ok(McpManagerEvent::ToolsChanged { name, tool_count }))
                if name == "notify" && tool_count == 12 =>
            {
                saw_tools_changed = true;
                break;
            }
            Ok(Ok(_)) | Err(_) => {}
            Ok(Err(_)) => break,
        }
    }
    assert!(saw_tools_changed, "expected ToolsChanged event");

    manager
        .subscribe_resource("notify", "file:///readme.txt")
        .await
        .unwrap();
    let mut saw_resource_updated = false;
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        match tokio::time::timeout(Duration::from_millis(250), events.recv()).await {
            Ok(Ok(McpManagerEvent::ResourceUpdated { name, uri }))
                if name == "notify" && uri == "file:///readme.txt" =>
            {
                saw_resource_updated = true;
                break;
            }
            Ok(Ok(_)) | Err(_) => {}
            Ok(Err(_)) => break,
        }
    }
    assert!(saw_resource_updated, "expected ResourceUpdated event");
    manager
        .unsubscribe_resource("notify", "file:///readme.txt")
        .await
        .unwrap();
    manager.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn manager_unexpected_disconnect_marks_failed_and_allows_reconnect() {
    let dir = tempdir().unwrap();
    let manager = McpManager::new(McpManagerOptions::default().with_working_directory(dir.path()));
    manager
        .add_server(
            "crashy",
            make_stdio_config(vec![], Some(ServerSourceKind::User)),
        )
        .unwrap();
    let mut events = manager.subscribe();
    let connected = manager.connect_server("crashy").await.unwrap();
    assert_eq!(connected.status, McpServerStatusKind::Connected);
    let first_pid = connected.pid.unwrap();
    assert!(witcode_mcp::process_tree::is_process_alive(first_pid));

    let error = manager
        .call_tool("mcp__crashy__crash", Map::new(), CallToolOptions::default())
        .await
        .unwrap_err();
    assert!(
        matches!(error, witcode_mcp::McpError::ConnectionClosed(_)),
        "got {error:?}"
    );

    let failed = wait_until(4000, || {
        manager
            .status("crashy")
            .map(|status| status.status == McpServerStatusKind::Failed)
            .unwrap_or(false)
    })
    .await;
    assert!(failed, "unexpected disconnect was not reflected in status");
    let status = manager.status("crashy").unwrap();
    assert_eq!(status.failure_kind, Some(FailureKind::UnexpectedDisconnect));
    assert_eq!(status.tool_count, 0);
    assert!(status
        .error
        .as_deref()
        .unwrap_or("")
        .contains("connection lost"));
    assert!(status
        .stderr
        .as_deref()
        .unwrap_or("")
        .contains("mock server crashing"));
    assert!(manager.server_tools("crashy").is_empty());
    assert!(
        wait_until(3000, || !witcode_mcp::process_tree::is_process_alive(
            first_pid
        ))
        .await
    );

    let mut saw_failed_event = false;
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline {
        match tokio::time::timeout(Duration::from_millis(200), events.recv()).await {
            Ok(Ok(McpManagerEvent::StatusChanged { name, status }))
                if name == "crashy" && status.status == McpServerStatusKind::Failed =>
            {
                saw_failed_event = true;
                break;
            }
            Ok(Ok(_)) | Err(_) => {}
            Ok(Err(_)) => break,
        }
    }
    assert!(saw_failed_event, "expected failed status event");

    let reconnected = manager.connect_server("crashy").await.unwrap();
    assert_eq!(reconnected.status, McpServerStatusKind::Connected);
    assert_eq!(reconnected.tool_count, 11);
    let echo = manager
        .call_tool(
            "mcp__crashy__echo",
            json_args(json!({"text": "back"})),
            CallToolOptions::default(),
        )
        .await
        .unwrap();
    assert_eq!(echo.text_contents(), vec!["back"]);
    manager.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn manager_connect_failure_statuses() {
    let dir = tempdir().unwrap();
    let manager = McpManager::new(McpManagerOptions::default().with_working_directory(dir.path()));
    let unauthorized = MockHttpServer::start(MockHttpBehavior {
        unauthorized: true,
        ..MockHttpBehavior::default()
    })
    .await;

    let missing_command = dir.path().join("definitely-missing-mcp-binary.exe");
    manager
        .add_server(
            "missing",
            parse_server_config_value(&json!({
                "type": "stdio",
                "command": missing_command.to_string_lossy()
            }))
            .unwrap(),
        )
        .unwrap();
    let missing = manager.connect_server("missing").await.unwrap();
    assert_eq!(missing.status, McpServerStatusKind::Failed);
    assert_eq!(missing.failure_kind, Some(FailureKind::ProcessStartFailed));
    assert!(missing
        .error
        .as_deref()
        .is_some_and(|error| !error.is_empty()));
    let serialized = serde_json::to_value(&missing).unwrap();
    assert_eq!(serialized["status"], "failed");
    assert_eq!(serialized["failureKind"], "process_start_failed");

    manager
        .add_server(
            "sse",
            parse_server_config_value(&json!({
                "type": "sse",
                "url": "http://127.0.0.1:9/sse"
            }))
            .unwrap(),
        )
        .unwrap();
    let sse = manager.connect_server("sse").await.unwrap();
    assert_eq!(sse.status, McpServerStatusKind::Failed);
    assert_eq!(sse.failure_kind, Some(FailureKind::RuntimeUnavailable));
    assert!(sse
        .error
        .as_deref()
        .unwrap_or("")
        .to_lowercase()
        .contains("sse"));

    manager
        .add_server(
            "modern",
            parse_server_config_value(&json!({
                "type": "http",
                "url": "http://127.0.0.1:9/mcp",
                "protocolVersion": "2026-07-28"
            }))
            .unwrap(),
        )
        .unwrap();
    let modern = manager.connect_server("modern").await.unwrap();
    assert_eq!(modern.status, McpServerStatusKind::Failed);
    assert_eq!(
        modern.failure_kind,
        Some(FailureKind::ProtocolNegotiationFailed)
    );

    manager
        .add_server(
            "bad-version",
            make_stdio_config(
                vec!["--protocol-version".to_string(), "1999-01-01".to_string()],
                Some(ServerSourceKind::User),
            ),
        )
        .unwrap();
    let bad_version = manager.connect_server("bad-version").await.unwrap();
    assert_eq!(bad_version.status, McpServerStatusKind::Failed);
    assert_eq!(
        bad_version.failure_kind,
        Some(FailureKind::ProtocolNegotiationFailed)
    );
    assert!(bad_version
        .error
        .as_deref()
        .unwrap_or("")
        .to_lowercase()
        .contains("not supported"));

    manager
        .add_server(
            "unauthorized",
            parse_server_config_value(&json!({
                "type": "http",
                "url": unauthorized.url()
            }))
            .unwrap(),
        )
        .unwrap();
    let unauthorized_status = manager.connect_server("unauthorized").await.unwrap();
    assert_eq!(unauthorized_status.status, McpServerStatusKind::Failed);
    assert_eq!(
        unauthorized_status.failure_kind,
        Some(FailureKind::NotAuthenticated)
    );
    assert!(unauthorized_status
        .error
        .as_deref()
        .unwrap_or("")
        .contains("401"));

    manager
        .add_server(
            "bad-url",
            parse_server_config_value(&json!({
                "type": "http",
                "url": "ftp://127.0.0.1/mcp"
            }))
            .unwrap(),
        )
        .unwrap();
    let bad_url = manager.connect_server("bad-url").await.unwrap();
    assert_eq!(bad_url.status, McpServerStatusKind::Failed);
    assert_eq!(bad_url.failure_kind, Some(FailureKind::ConfigInvalid));

    manager.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn manager_http_session_expiry_reconnects_and_retries_tool_call() {
    let dir = tempdir().unwrap();
    let http_server = MockHttpServer::start(MockHttpBehavior {
        expire_first_tool_call: true,
        expire_status: 404,
        ..MockHttpBehavior::default()
    })
    .await;
    let manager = McpManager::new(McpManagerOptions::default().with_working_directory(dir.path()));
    manager
        .add_server(
            "web",
            parse_server_config_value(&json!({
                "type": "http",
                "url": http_server.url()
            }))
            .unwrap(),
        )
        .unwrap();
    let connected = manager.connect_server("web").await.unwrap();
    assert_eq!(connected.status, McpServerStatusKind::Connected);
    assert_eq!(connected.session_id.as_deref(), Some("session-1"));
    assert_eq!(connected.tool_count, 3);
    assert!(manager
        .server_tools("web")
        .iter()
        .any(|tool| tool.name == "mcp__web__echo"));

    let result = manager
        .call_tool(
            "mcp__web__echo",
            json_args(json!({"text": "retry"})),
            CallToolOptions::default(),
        )
        .await
        .unwrap();
    assert_eq!(result.text_contents(), vec!["http:retry"]);
    assert_eq!(result.structured_content, Some(json!({"echo": "retry"})));

    {
        let state = http_server.state.lock().unwrap();
        let initialize = state.requests_for("POST", "initialize");
        assert_eq!(
            initialize.len(),
            2,
            "manager must reconnect after session expiry"
        );
        assert_eq!(state.active_session.as_deref(), Some("session-2"));
        assert_eq!(state.session_counter, 2);
        let calls = state.requests_for("POST", "tools/call");
        assert_eq!(calls.len(), 2, "one expired call plus one retried call");
        let tool_list = state.requests_for("POST", "tools/list");
        assert_eq!(tool_list.len(), 2, "tools are listed again after reconnect");
    }
    let status = manager.status("web").unwrap();
    assert_eq!(status.status, McpServerStatusKind::Connected);
    assert_eq!(status.session_id.as_deref(), Some("session-2"));
    assert_eq!(status.tool_count, 3);

    // Subsequent call uses the new session without reconnecting again.
    let second = manager
        .call_tool(
            "mcp__web__echo",
            json_args(json!({"text": "again"})),
            CallToolOptions::default(),
        )
        .await
        .unwrap();
    assert_eq!(second.text_contents(), vec!["http:again"]);
    assert_eq!(
        http_server
            .state
            .lock()
            .unwrap()
            .requests_for("POST", "initialize")
            .len(),
        2
    );

    manager.close().await;
    assert!(http_server
        .state
        .lock()
        .unwrap()
        .deleted_sessions
        .contains(&"session-2".to_string()));
}

#[tokio::test(flavor = "multi_thread")]
async fn manager_add_config_servers_reports_diagnostics() {
    let dir = tempdir().unwrap();
    let manager = McpManager::new(McpManagerOptions::default().with_working_directory(dir.path()));
    let root = json!({
        "mcp": {
            "servers": {
                "good": {"command": mock_bin()},
                "bad": {"command": "x", "unknownField": true},
                "disabled": {"command": mock_bin(), "enable": false}
            }
        }
    });
    let (servers, parsed_diagnostics) = extract_mcp_servers_from_config(&root).unwrap();
    assert_eq!(parsed_diagnostics.len(), 1);
    let (names, diagnostics) = manager
        .add_config_servers(&root, Some(ServerSourceKind::User))
        .unwrap();
    assert_eq!(names, vec!["disabled".to_string(), "good".to_string()]);
    assert_eq!(diagnostics.len(), 1);
    assert_eq!(diagnostics[0].code, CONFIG_MCP_SERVER_INVALID);
    assert_eq!(diagnostics[0].severity, DiagnosticSeverity::Warning);
    assert_eq!(diagnostics[0].path, "mcp.servers.bad");
    assert!(parsed_diagnostics[0].message.contains("unknownField"));
    assert_eq!(servers.len(), 2);

    assert_eq!(manager.status("bad"), None);
    assert_eq!(
        manager.status("disabled").unwrap().status,
        McpServerStatusKind::Disabled
    );
    assert_eq!(
        manager.status("good").unwrap().status,
        McpServerStatusKind::Disconnected
    );

    let statuses = manager.connect_all().await.unwrap();
    assert_eq!(statuses.len(), 2);
    assert_eq!(statuses["good"].status, McpServerStatusKind::Connected);
    assert_eq!(statuses["disabled"].status, McpServerStatusKind::Disabled);
    assert_eq!(manager.statuses().len(), 2);
    let some_tool = manager
        .server_tools("good")
        .into_iter()
        .find(|tool| tool.name == "mcp__good__echo");
    assert!(some_tool.is_some());
    manager.close().await;
}
