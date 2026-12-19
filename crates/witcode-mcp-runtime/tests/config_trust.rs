mod support {
    #[path = "common.rs"]
    pub mod common;
}

use std::time::Duration;

use serde_json::json;
use witcode_mcp::{CommonServerConfig, McpServerStatusKind, ServerConfig, ServerSourceKind};
use witcode_mcp_runtime::{
    load_mcp_config_file, load_mcp_config_from_paths, McpConfigPaths, McpConfigScope, McpRuntime,
    McpRuntimeError, McpRuntimeEvent, McpRuntimeOptions,
};

use support::common::{mock_server_bin, mock_stdio_config, read_log, wait_for_log, TempDir};

const MOCK_TOOL_COUNT: usize = 13;

#[test]
fn loads_user_and_workspace_configs_with_fallback_rules() {
    let temp = TempDir::new("config-layers");
    let home = temp.join("home");
    let workspace = temp.join("workspace");
    let paths = McpConfigPaths::from_home(&home, Some(&workspace));

    let user_primary = temp.write_json(
        ".dummy-user-primary",
        &json!({
            "mcp": {
                "servers": {
                    "shared": {"command": "user-shared", "args": ["u"]},
                    "user_only": {
                        "command": "node",
                        "args": ["u.js"],
                        "environment": {"SECRET": "x"},
                        "enable": false
                    }
                }
            }
        }),
    );
    assert!(user_primary.exists());
    temp.write_json(
        "home/.witcode/cli/config.json",
        &json!({
            "mcp": {
                "servers": {
                    "shared": {"command": "user-shared", "args": ["u"]},
                    "user_only": {
                        "command": "node",
                        "args": ["u.js"],
                        "environment": {"SECRET": "x"},
                        "enable": false
                    }
                }
            }
        }),
    );
    temp.write_json(
        "home/.agents/mcp.json",
        &json!({"mcpServers": {"user_fallback": {"command": "should-not-load"}}}),
    );
    let workspace_primary = temp.write_json(
        "workspace/.witcode/config.json",
        &json!({
            "mcp": {
                "servers": {
                    "shared": {"command": "workspace-shared", "args": ["w"]},
                    "remote": {
                        "type": "remote",
                        "url": "https://example.test/mcp",
                        "http_headers": {"Authorization": "Bearer token"}
                    }
                }
            }
        }),
    );
    temp.write_json(
        "workspace/.agents/mcp.json",
        &json!({"mcpServers": {"workspace_fallback": {"command": "should-not-load"}}}),
    );

    let loaded = load_mcp_config_from_paths(&paths).expect("load config paths");
    assert!(loaded.diagnostics.is_empty(), "{:?}", loaded.diagnostics);
    assert!(loaded.servers.contains_key("shared"));
    assert!(loaded.servers.contains_key("user_only"));
    assert!(loaded.servers.contains_key("remote"));
    assert!(!loaded.servers.contains_key("user_fallback"));
    assert!(!loaded.servers.contains_key("workspace_fallback"));

    let shared = &loaded.servers["shared"];
    assert_eq!(shared.origin.scope, McpConfigScope::Workspace);
    assert_eq!(shared.origin.source_kind, ServerSourceKind::Workspace);
    assert_eq!(
        shared.origin.config_path.as_deref(),
        Some(workspace_primary.as_path())
    );
    assert_eq!(
        shared.config.source_kind(),
        Some(ServerSourceKind::Workspace)
    );
    match &shared.config {
        ServerConfig::Stdio(stdio) => assert_eq!(stdio.command, "workspace-shared"),
        other => panic!("expected stdio, got {other:?}"),
    }

    let user_only = &loaded.servers["user_only"];
    assert_eq!(user_only.origin.scope, McpConfigScope::User);
    assert_eq!(user_only.origin.source_kind, ServerSourceKind::User);
    assert!(!user_only.config.enabled());

    let remote = &loaded.servers["remote"];
    assert_eq!(remote.origin.scope, McpConfigScope::Workspace);
    match &remote.config {
        ServerConfig::Http(http) => {
            assert_eq!(http.url, "https://example.test/mcp");
            assert_eq!(
                http.headers.get("Authorization").map(String::as_str),
                Some("Bearer token")
            );
        }
        other => panic!("expected http, got {other:?}"),
    }

    // Zero-entry primary files fall back to `.agents/mcp.json`.
    let home2 = temp.join("home2");
    let workspace2 = temp.join("workspace2");
    let paths2 = McpConfigPaths::from_home(&home2, Some(&workspace2));
    temp.write_json(
        "home2/.witcode/cli/config.json",
        &json!({"mcp": {"servers": {}}}),
    );
    let user_fallback = temp.write_json(
        "home2/.agents/mcp.json",
        &json!({"mcpServers": {"fb_user": {"command": "fb-user"}}}),
    );
    let workspace_fallback = temp.write_json(
        "workspace2/.agents/mcp.json",
        &json!({"mcpServers": {"fb_ws": {"command": "fb-ws"}}}),
    );
    let loaded2 = load_mcp_config_from_paths(&paths2).expect("load fallback configs");
    assert_eq!(loaded2.servers.len(), 2);
    let fb_user = &loaded2.servers["fb_user"];
    assert_eq!(fb_user.origin.scope, McpConfigScope::User);
    assert_eq!(
        fb_user.origin.config_path.as_deref(),
        Some(user_fallback.as_path())
    );
    assert_eq!(fb_user.origin.source_paths.len(), 1);
    assert_eq!(
        std::path::PathBuf::from(&fb_user.origin.source_paths[0]),
        user_fallback
    );
    let fb_ws = &loaded2.servers["fb_ws"];
    assert_eq!(fb_ws.origin.scope, McpConfigScope::Workspace);
    assert_eq!(
        fb_ws.origin.config_path.as_deref(),
        Some(workspace_fallback.as_path())
    );

    // A primary file with raw entries (even invalid ones) suppresses the fallback; invalid
    // entries become diagnostics.
    let home3 = temp.join("home3");
    let workspace3 = temp.join("workspace3");
    let paths3 = McpConfigPaths::from_home(&home3, Some(&workspace3));
    stack_primary(&temp, "home3", "workspace3");
    let loaded3 = load_mcp_config_from_paths(&paths3).expect("load primary with invalid entry");
    assert!(!loaded3.servers.contains_key("ws_fallback"));
    assert!(!loaded3.servers.contains_key("user_fallback"));
    assert!(loaded3
        .diagnostics
        .iter()
        .any(|d| d.message.contains("unknown field")));
}

fn stack_primary(temp: &TempDir, home: &str, workspace: &str) {
    temp.write_json(
        &format!("{home}/.witcode/cli/config.json"),
        &json!({"mcp": {"servers": {"broken_user": {"command": "x", "bogus": true}}}}),
    );
    temp.write_json(
        &format!("{home}/.agents/mcp.json"),
        &json!({"mcpServers": {"user_fallback": {"command": "nope"}}}),
    );
    temp.write_json(
        &format!("{workspace}/.witcode/config.json"),
        &json!({"mcp": {"servers": {"broken_ws": {"command": "x", "bogus": true}}}}),
    );
    temp.write_json(
        &format!("{workspace}/.agents/mcp.json"),
        &json!({"mcpServers": {"ws_fallback": {"command": "nope"}}}),
    );
}

#[test]
fn config_parse_errors_are_explicit_and_empty_names_are_diagnostics() {
    let temp = TempDir::new("config-errors");
    let bad_json = temp.write("bad.json", "{ not valid json");
    let error = load_mcp_config_file(&bad_json, McpConfigScope::User).unwrap_err();
    match &error {
        McpRuntimeError::ConfigFileParse { path, message } => {
            assert_eq!(path, &bad_json);
            assert!(message.contains("invalid JSON"), "{message}");
        }
        other => panic!("expected ConfigFileParse, got {other:?}"),
    }
    assert!(error
        .to_string()
        .contains("failed to parse MCP configuration file"));

    let array_root = temp.write("array.json", "[]");
    let error = load_mcp_config_file(&array_root, McpConfigScope::User).unwrap_err();
    assert!(matches!(error, McpRuntimeError::ConfigFileParse { .. }));
    assert!(error.to_string().contains("JSON object"));

    let bad_container = temp.write("bad-container.json", r#"{"mcp":{"servers":[]}}"#);
    let error = load_mcp_config_file(&bad_container, McpConfigScope::Workspace).unwrap_err();
    match &error {
        McpRuntimeError::ConfigFileParse { message, .. } => {
            assert!(
                message.contains("mcp.servers must be an object"),
                "{message}"
            );
        }
        other => panic!("expected ConfigFileParse, got {other:?}"),
    }

    let empty_name = temp.write(
        "empty-name.json",
        r#"{"mcp":{"servers":{"":{"command":"x"}}}}"#,
    );
    let parsed = load_mcp_config_file(&empty_name, McpConfigScope::User)
        .expect("valid shape")
        .expect("file present");
    assert!(parsed.servers.is_empty());
    assert_eq!(parsed.diagnostics.len(), 1);
    assert!(parsed.diagnostics[0].message.contains("must not be empty"));

    let missing = temp.join("does-not-exist.json");
    assert!(load_mcp_config_file(&missing, McpConfigScope::User)
        .unwrap()
        .is_none());

    // Runtime loading surfaces the explicit file parse error instead of silently ignoring it.
    let home = temp.join("rt-home");
    let workspace = temp.join("rt-workspace");
    temp.write("rt-home/.witcode/cli/config.json", "{ broken");
    let options = McpRuntimeOptions::new()
        .with_working_directory(temp.path().to_path_buf())
        .with_config_paths(McpConfigPaths::from_home(&home, Some(&workspace)))
        .with_load_config_files(true);
    let error = match McpRuntime::load(options) {
        Ok(_) => panic!("expected parse error"),
        Err(error) => error,
    };
    assert!(
        matches!(error, McpRuntimeError::ConfigFileParse { .. }),
        "{error:?}"
    );
}

fn workspace_runtime(
    temp: &TempDir,
    workspace_config: &std::path::Path,
    store_path: &std::path::Path,
    workspace_dir: &std::path::Path,
) -> McpRuntime {
    let paths = McpConfigPaths {
        user_config: temp.join("no-user-config.json"),
        user_agents_config: temp.join("no-user-agents.json"),
        workspace_config: Some(workspace_config.to_path_buf()),
        workspace_agents_config: None,
    };
    McpRuntime::load(
        McpRuntimeOptions::new()
            .with_working_directory(workspace_dir.to_path_buf())
            .with_config_paths(paths)
            .with_load_config_files(true)
            .with_trust_store_path(store_path.to_path_buf()),
    )
    .expect("build workspace runtime")
}

#[tokio::test]
async fn untrusted_workspace_server_never_connects_until_granted_and_revocable() {
    let temp = TempDir::new("trust-flow");
    let workspace = temp.join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let log_path = temp.join("mock.log");
    let store_path = temp.join("security/workspace-mcp-trust-v1.json");
    let config_path = temp.write_json(
        "workspace/.witcode/config.json",
        &json!({
            "mcp": {
                "servers": {
                    "ws_mock": {
                        "command": mock_server_bin(),
                        "args": ["--log", log_path.to_string_lossy()]
                    }
                }
            }
        }),
    );

    let runtime = workspace_runtime(&temp, &config_path, &store_path, &workspace);
    let status = runtime.server_status("ws_mock").expect("status");
    assert_eq!(status.status, McpServerStatusKind::Untrusted);
    assert!(!status.connected);
    assert!(status.error.is_some());
    assert_eq!(
        status.descriptor.transport,
        witcode_mcp::TransportKind::Stdio
    );
    assert_eq!(
        status.descriptor.source_kind,
        Some(ServerSourceKind::Workspace)
    );
    assert_eq!(status.descriptor.scope, McpConfigScope::Workspace);
    assert_eq!(
        status.descriptor.config_path.as_deref(),
        Some(config_path.to_string_lossy().as_ref())
    );
    let review = runtime
        .trust_review("ws_mock")
        .expect("workspace trust review");
    assert!(!review.trusted);
    assert!(review.configured_enabled);
    assert_eq!(review.declaration_digest.len(), 64);
    assert!(review
        .declaration_digest
        .chars()
        .all(|ch| ch.is_ascii_hexdigit() && !ch.is_ascii_uppercase()));
    assert_eq!(
        review.source_paths,
        vec![config_path.to_string_lossy().into_owned()]
    );

    let start_error = runtime.start_server("ws_mock").await.unwrap_err();
    assert!(start_error.is_untrusted(), "{start_error:?}");

    let outcome = runtime.start_all().await.expect("start_all outcome");
    assert!(!outcome.connected_names().contains(&"ws_mock".to_string()));
    assert!(matches!(
        outcome.error("ws_mock"),
        Some(McpRuntimeError::ServerUntrusted { .. })
    ));
    assert_eq!(
        outcome.status("ws_mock").map(|status| status.status),
        Some(McpServerStatusKind::Untrusted)
    );
    assert!(
        !log_path.exists(),
        "untrusted server process must never start"
    );

    let qualified = witcode_mcp::to_mcp_tool_name("ws_mock", "echo");
    let call_error = runtime
        .call_tool(&qualified, json!({"text": "hi"}), None)
        .await
        .unwrap_err();
    assert!(call_error.is_untrusted(), "{call_error:?}");

    // Stale/mismatched digests are rejected without writing the store.
    let stale = runtime
        .set_workspace_trust(
            "ws_mock",
            "0000000000000000000000000000000000000000000000000000000000000000",
            true,
        )
        .unwrap_err();
    assert!(matches!(
        stale,
        McpRuntimeError::TrustDeclarationChanged { .. }
    ));
    assert!(!store_path.exists());

    // Granting trust persists the store and leaves the server disconnected until started.
    let granted = runtime
        .grant_workspace_trust("ws_mock")
        .expect("grant trust");
    assert!(granted.trusted);
    assert!(store_path.exists());
    let status = runtime.server_status("ws_mock").unwrap();
    assert_eq!(status.status, McpServerStatusKind::Disconnected);
    assert_eq!(
        status.workspace_trust.as_ref().map(|r| r.trusted),
        Some(true)
    );

    let status = runtime
        .start_server("ws_mock")
        .await
        .expect("start trusted server");
    assert_eq!(status.status, McpServerStatusKind::Connected);
    assert_eq!(status.tool_count, MOCK_TOOL_COUNT);
    assert!(runtime
        .list_tools()
        .iter()
        .any(|entry| entry.name == qualified));

    let result = runtime
        .call_tool(&qualified, json!({"text": "trusted"}), None)
        .await
        .expect("call trusted tool");
    assert_eq!(result.text_contents(), vec!["trusted", "echo-tail"]);

    // Revoking tears down the live connection immediately and returns to fail-closed.
    let revoked = runtime
        .revoke_workspace_trust("ws_mock")
        .expect("revoke trust");
    assert!(!revoked.trusted);
    let status = runtime.server_status("ws_mock").unwrap();
    assert_eq!(status.status, McpServerStatusKind::Untrusted);
    assert!(!status.connected);
    assert!(runtime.list_tools().is_empty());
    let error = runtime
        .call_tool(&qualified, json!({"text": "after revoke"}), None)
        .await
        .unwrap_err();
    assert!(error.is_untrusted(), "{error:?}");
    let error = runtime.start_server("ws_mock").await.unwrap_err();
    assert!(error.is_untrusted(), "{error:?}");

    runtime.shutdown().await;
}

#[tokio::test]
async fn revoking_trust_cancels_in_flight_connection() {
    let temp = TempDir::new("trust-revoke-connect");
    let workspace = temp.join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let log_path = temp.join("mock.log");
    let gate_path = temp.join("init.gate");
    let store_path = temp.join("security/workspace-mcp-trust-v1.json");
    let gate_arg = gate_path.to_string_lossy().into_owned();
    let config_path = temp.write_json(
        "workspace/.witcode/config.json",
        &json!({
            "mcp": {
                "servers": {
                    "ws_mock": {
                        "command": mock_server_bin(),
                        "args": [
                            "--log",
                            log_path.to_string_lossy(),
                            "--init-wait-for-file",
                            gate_arg
                        ]
                    }
                }
            }
        }),
    );

    let runtime = workspace_runtime(&temp, &config_path, &store_path, &workspace);
    runtime
        .grant_workspace_trust("ws_mock")
        .expect("grant trust");

    let start_runtime = runtime.clone();
    let start = tokio::spawn(async move { start_runtime.start_server("ws_mock").await });
    assert!(
        wait_for_log(&log_path, "request initialize", Duration::from_secs(10)).await,
        "mock server never reached initialize"
    );

    // 连接仍在 initialize 握手中（gate 文件不存在）时撤销信任。
    let revoked = runtime
        .revoke_workspace_trust("ws_mock")
        .expect("revoke trust");
    assert!(!revoked.trusted);

    // 不开 gate：如果连接没有被取消，mock 会等待 30s；这里必须在 5s 内失败返回。
    let result = tokio::time::timeout(Duration::from_secs(5), start)
        .await
        .expect("revoked in-flight connection was not cancelled")
        .expect("start task");
    assert!(
        result.is_err(),
        "in-flight connect must not report Connected after revoke: {result:?}"
    );

    let status = runtime.server_status("ws_mock").expect("status");
    assert_eq!(status.status, McpServerStatusKind::Untrusted);
    assert!(!status.connected);
    assert!(runtime.list_tools().is_empty());

    // 进程必须已被终止：之后即使打开 gate，也不会再出现 tools/list。
    std::fs::write(&gate_path, b"open").unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;
    let log = read_log(&log_path);
    assert!(
        !log.contains("request tools/list"),
        "cancelled connection must never list tools: {log}"
    );

    runtime.shutdown().await;
}

#[tokio::test]
async fn changed_workspace_declaration_digest_requires_new_trust() {
    let temp = TempDir::new("trust-digest");
    let workspace = temp.join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let log_path = temp.join("mock.log");
    let store_path = temp.join("security/workspace-mcp-trust-v1.json");
    let config_path = temp.write_json(
        "workspace/.witcode/config.json",
        &json!({
            "mcp": {
                "servers": {
                    "ws_mock": {
                        "command": mock_server_bin(),
                        "args": ["--log", log_path.to_string_lossy()]
                    }
                }
            }
        }),
    );

    let runtime = workspace_runtime(&temp, &config_path, &store_path, &workspace);
    let old_digest = runtime
        .grant_workspace_trust("ws_mock")
        .expect("grant trust")
        .declaration_digest;
    runtime
        .start_server("ws_mock")
        .await
        .expect("start granted server");
    runtime.shutdown().await;

    // Change the declaration (different args) and reload with the same store.
    temp.write_json(
        "workspace/.witcode/config.json",
        &json!({
            "mcp": {
                "servers": {
                    "ws_mock": {
                        "command": mock_server_bin(),
                        "args": ["--log", log_path.to_string_lossy(), "--no-resources"]
                    }
                }
            }
        }),
    );
    let runtime2 = workspace_runtime(&temp, &config_path, &store_path, &workspace);
    let review = runtime2.trust_review("ws_mock").unwrap();
    assert!(!review.trusted);
    assert_ne!(review.declaration_digest, old_digest);
    let status = runtime2.server_status("ws_mock").unwrap();
    assert_eq!(status.status, McpServerStatusKind::Untrusted);
    assert!(runtime2
        .start_server("ws_mock")
        .await
        .unwrap_err()
        .is_untrusted());

    // Trusting the new digest works.
    let granted = runtime2
        .grant_workspace_trust("ws_mock")
        .expect("grant new declaration");
    assert!(granted.trusted);
    let status = runtime2
        .start_server("ws_mock")
        .await
        .expect("start newly granted");
    assert_eq!(status.status, McpServerStatusKind::Connected);
    runtime2.shutdown().await;
}

#[tokio::test]
async fn start_all_is_concurrent_isolates_failures_and_lifecycle_works() {
    let temp = TempDir::new("lifecycle");
    let log_a = temp.join("a.log");
    let log_b = temp.join("b.log");
    let log_fail = temp.join("fail.log");
    let log_disabled = temp.join("disabled.log");
    let log_alpha = temp.join("alpha.log");

    // Both gated servers only complete initialize once the gate file exists. Sequential
    // startup would never let the second server reach initialize, so observing both
    // "request initialize" log entries before opening the gate proves start_all is concurrent
    // without relying on wall-clock timing.
    let gate_path = temp.join("init.gate");
    let gate_arg = gate_path.to_string_lossy().into_owned();
    let slow_a = ServerConfig::Stdio(mock_stdio_config(
        &log_a,
        &["--init-wait-for-file", &gate_arg],
    ));
    let slow_b = ServerConfig::Stdio(mock_stdio_config(
        &log_b,
        &["--init-wait-for-file", &gate_arg],
    ));
    let failing = ServerConfig::Stdio(mock_stdio_config(&log_fail, &["--init-error"]));
    let mut disabled_config = mock_stdio_config(&log_disabled, &[]);
    disabled_config.common = CommonServerConfig {
        enabled: Some(false),
        ..CommonServerConfig::default()
    };
    let alpha = ServerConfig::Stdio(mock_stdio_config(&log_alpha, &[]));

    let runtime = McpRuntime::load(
        McpRuntimeOptions::new()
            .with_working_directory(temp.path().to_path_buf())
            .with_server("slow_a", slow_a)
            .with_server("slow_b", slow_b)
            .with_server("failing", failing)
            .with_server("disabled", ServerConfig::Stdio(disabled_config))
            .with_server("alpha", alpha),
    )
    .expect("build runtime");

    let mut events = runtime.subscribe_events();
    let statuses = runtime.server_statuses();
    assert_eq!(statuses.len(), 5);
    assert_eq!(statuses["alpha"].status, McpServerStatusKind::Disconnected);
    assert_eq!(statuses["alpha"].tool_count, 0);
    assert!(statuses["alpha"].descriptor.enabled);
    assert_eq!(statuses["disabled"].status, McpServerStatusKind::Disabled);
    assert!(!statuses["disabled"].descriptor.enabled);
    assert_eq!(statuses["disabled"].descriptor.scope, McpConfigScope::User);

    let starter = runtime.clone();
    let start_task = tokio::spawn(async move { starter.start_all().await });
    assert!(
        wait_for_log(&log_a, "request initialize", Duration::from_secs(20)).await,
        "slow_a never reached initialize"
    );
    assert!(
        wait_for_log(&log_b, "request initialize", Duration::from_secs(20)).await,
        "slow_b never reached initialize (start_all appears sequential)"
    );
    std::fs::write(&gate_path, b"go").expect("open init gate");
    let outcome = tokio::time::timeout(Duration::from_secs(30), start_task)
        .await
        .expect("start_all completes after gate")
        .expect("start_all task join")
        .expect("start_all outcome");
    let mut connected = outcome.connected_names();
    connected.sort();
    assert_eq!(connected, vec!["alpha", "slow_a", "slow_b"]);
    assert!(outcome.errors.contains_key("failing"));
    assert!(outcome.errors.contains_key("disabled"));
    assert!(!outcome.errors.contains_key("alpha"));
    assert!(matches!(
        outcome.error("failing"),
        Some(McpRuntimeError::ServerStartFailed { message, .. }) if message.contains("mock initialize failure")
    ));
    assert!(matches!(
        outcome.error("disabled"),
        Some(McpRuntimeError::ServerDisabled { .. })
    ));

    let statuses = runtime.server_statuses();
    assert_eq!(statuses["slow_a"].status, McpServerStatusKind::Connected);
    assert_eq!(statuses["slow_b"].status, McpServerStatusKind::Connected);
    assert_eq!(statuses["alpha"].status, McpServerStatusKind::Connected);
    assert_eq!(statuses["alpha"].tool_count, MOCK_TOOL_COUNT);
    assert_eq!(
        statuses["alpha"]
            .descriptor
            .protocol_version_negotiated
            .as_deref(),
        Some("2025-11-25")
    );
    assert_eq!(statuses["failing"].status, McpServerStatusKind::Failed);
    assert!(statuses["failing"]
        .error
        .as_deref()
        .unwrap_or("")
        .contains("mock initialize failure"));
    assert_eq!(statuses["failing"].last_error, statuses["failing"].error);
    assert_eq!(statuses["failing"].tool_count, 0);
    assert_eq!(statuses["disabled"].status, McpServerStatusKind::Disabled);
    assert!(!log_disabled.exists());

    // Upstream-aligned strict JSON shape: 只含 WitCodeMcpServerStatusSnapshot 字段，
    // `connected` / `descriptor` 等富化细节只能通过 server_statuses() 获取。
    let json_statuses = runtime.statuses_result_json();
    assert_eq!(json_statuses["statuses"]["alpha"]["status"], "connected");
    assert_eq!(json_statuses["statuses"]["alpha"]["transport"], "stdio");
    assert_eq!(
        json_statuses["statuses"]["alpha"]["toolCount"],
        MOCK_TOOL_COUNT
    );
    assert!(json_statuses["statuses"]["alpha"]
        .get("connected")
        .is_none());
    assert!(json_statuses["statuses"]["alpha"]
        .get("descriptor")
        .is_none());
    assert!(!statuses["alpha"].descriptor.redacted_config.is_empty());
    assert_eq!(json_statuses["statuses"]["failing"]["status"], "failed");
    assert!(json_statuses["statuses"]["failing"]["failureKind"]
        .as_str()
        .is_some());

    // start_server on a failed / disabled / unknown server yields explicit errors.
    let error = runtime.start_server("failing").await.unwrap_err();
    assert!(
        matches!(error, McpRuntimeError::ServerStartFailed { .. }),
        "{error:?}"
    );
    let error = runtime.start_server("disabled").await.unwrap_err();
    assert!(error.is_disabled(), "{error:?}");
    let error = runtime.start_server("missing").await.unwrap_err();
    assert!(matches!(error, McpRuntimeError::ServerNotFound(_)));
    let disabled_call = runtime
        .call_tool("mcp__disabled__echo", json!({}), None)
        .await
        .unwrap_err();
    assert!(disabled_call.is_disabled(), "{disabled_call:?}");
    let failed_call = runtime
        .call_tool("mcp__failing__echo", json!({}), None)
        .await
        .unwrap_err();
    assert!(
        matches!(&failed_call, McpRuntimeError::ServerNotConnected { server, status } if server == "failing" && status == "failed"),
        "{failed_call:?}"
    );
    assert_eq!(
        runtime.stop_server("disabled").await.unwrap().status,
        McpServerStatusKind::Disabled
    );

    // Events include status changes with descriptors.
    let mut saw_alpha_connected = false;
    while let Ok(event) = events.try_recv() {
        if let McpRuntimeEvent::ServerStatusChanged {
            name,
            status,
            descriptor,
        } = &event
        {
            if name == "alpha"
                && status.status == McpServerStatusKind::Connected
                && descriptor.name == "alpha"
            {
                saw_alpha_connected = true;
            }
        }
    }
    assert!(saw_alpha_connected, "expected alpha connected status event");

    // Stop / start / restart on a healthy server.
    let stopped = runtime.stop_server("alpha").await.expect("stop alpha");
    assert_eq!(stopped.status, McpServerStatusKind::Disconnected);
    let status = runtime.server_status("alpha").unwrap();
    assert_eq!(status.status, McpServerStatusKind::Disconnected);
    assert_eq!(status.tool_count, 0);
    assert!(runtime.server_tools("alpha").is_empty());
    let error = runtime
        .call_tool("mcp__alpha__echo", json!({"text": "offline"}), None)
        .await
        .unwrap_err();
    assert!(
        matches!(&error, McpRuntimeError::ServerNotConnected { server, status } if server == "alpha" && status == "disconnected"),
        "{error:?}"
    );
    assert!(matches!(
        runtime
            .read_resource("alpha", "mock://alpha/readme")
            .await
            .unwrap_err(),
        McpRuntimeError::ServerNotConnected { .. }
    ));
    assert!(matches!(
        runtime.list_resources("alpha").await.unwrap_err(),
        McpRuntimeError::ServerNotConnected { .. }
    ));
    assert!(matches!(
        runtime.list_prompts("alpha").await.unwrap_err(),
        McpRuntimeError::ServerNotConnected { .. }
    ));

    let started = runtime.start_server("alpha").await.expect("start alpha");
    assert_eq!(started.status, McpServerStatusKind::Connected);
    assert!(runtime
        .call_tool("mcp__alpha__echo", json!({"text": "online"}), None)
        .await
        .is_ok());
    let log_before_restart = support::common::read_log(&log_alpha)
        .matches("request initialize")
        .count();
    let restarted = runtime
        .restart_server("alpha")
        .await
        .expect("restart alpha");
    assert_eq!(restarted.status, McpServerStatusKind::Connected);
    assert!(
        support::common::wait_for_log(&log_alpha, "request initialize", Duration::from_secs(3))
            .await
    );
    let log_after_restart = support::common::read_log(&log_alpha)
        .matches("request initialize")
        .count();
    assert_eq!(log_after_restart, log_before_restart + 1);
    assert_eq!(
        runtime.server_status("alpha").unwrap().tool_count,
        MOCK_TOOL_COUNT
    );
    let result = runtime
        .call_tool("mcp__alpha__echo", json!({"text": "restarted"}), None)
        .await
        .expect("call after restart");
    assert_eq!(result.text_contents(), vec!["restarted", "echo-tail"]);

    // Restarting a broken server yields the start error.
    let error = runtime.restart_server("failing").await.unwrap_err();
    assert!(
        matches!(error, McpRuntimeError::ServerStartFailed { .. }),
        "{error:?}"
    );

    // Shutdown is idempotent and closed operations fail explicitly.
    let mut shutdown_events = runtime.subscribe_events();
    runtime.shutdown().await;
    assert!(runtime.is_closed());
    runtime.shutdown().await;
    assert!(matches!(
        runtime.start_server("alpha").await.unwrap_err(),
        McpRuntimeError::Closed
    ));
    assert!(matches!(
        runtime.start_all().await.unwrap_err(),
        McpRuntimeError::Closed
    ));
    assert!(matches!(
        runtime.stop_server("alpha").await.unwrap_err(),
        McpRuntimeError::Closed
    ));
    assert!(matches!(
        runtime.restart_server("alpha").await.unwrap_err(),
        McpRuntimeError::Closed
    ));
    assert!(matches!(
        runtime
            .call_tool("mcp__alpha__echo", json!({}), None)
            .await
            .unwrap_err(),
        McpRuntimeError::Closed
    ));
    assert!(matches!(
        runtime.list_resources("alpha").await.unwrap_err(),
        McpRuntimeError::Closed
    ));
    let mut saw_shutdown = false;
    while let Ok(event) = shutdown_events.try_recv() {
        if matches!(event, McpRuntimeEvent::Shutdown) {
            saw_shutdown = true;
        }
    }
    assert!(saw_shutdown, "expected Shutdown event");
}

#[tokio::test]
async fn from_witcode_paths_loads_files_and_uses_default_trust_store() {
    let temp = TempDir::new("witcode-paths");
    let base = temp.join("base");
    let workspace = base.join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let user_log = temp.join("user.log");
    let ws_log = temp.join("ws.log");
    temp.write_json(
        "base/.witcode/cli/config.json",
        &json!({
            "mcp": {
                "servers": {
                    "user_mock": {
                        "command": mock_server_bin(),
                        "args": ["--log", user_log.to_string_lossy()]
                    }
                }
            }
        }),
    );
    temp.write_json(
        "base/workspace/.witcode/config.json",
        &json!({
            "mcp": {
                "servers": {
                    "ws_mock": {
                        "command": mock_server_bin(),
                        "args": ["--log", ws_log.to_string_lossy()]
                    }
                }
            }
        }),
    );

    let paths = witcode_storage::paths::WitcodePaths::with_base_dir(&base);
    let runtime = McpRuntime::from_witcode_paths(paths, &workspace).expect("from_witcode_paths");
    assert_eq!(runtime.server_names(), vec!["user_mock", "ws_mock"]);
    assert_eq!(
        runtime.server_status("user_mock").unwrap().status,
        McpServerStatusKind::Disconnected
    );
    assert_eq!(
        runtime.server_status("ws_mock").unwrap().status,
        McpServerStatusKind::Untrusted
    );

    let outcome = runtime.start_all().await.expect("start_all");
    assert_eq!(outcome.connected_names(), vec!["user_mock"]);
    assert!(matches!(
        outcome.error("ws_mock"),
        Some(McpRuntimeError::ServerUntrusted { .. })
    ));
    assert!(!ws_log.exists());
    let result = runtime
        .call_tool(
            "mcp__user_mock__echo",
            json!({"text": "from-witcode"}),
            None,
        )
        .await
        .expect("call user mock");
    assert_eq!(result.text_contents(), vec!["from-witcode", "echo-tail"]);
    assert!(runtime
        .start_server("ws_mock")
        .await
        .unwrap_err()
        .is_untrusted());

    // Default store location: `{storageRoot}/security/workspace-mcp-trust-v1.json`.
    let store_path = base.join(".witcode/security/workspace-mcp-trust-v1.json");
    assert!(!store_path.exists());
    let granted = runtime.grant_workspace_trust("ws_mock").expect("grant");
    assert!(granted.trusted);
    assert!(store_path.exists());
    assert_eq!(
        runtime.server_status("ws_mock").unwrap().status,
        McpServerStatusKind::Disconnected
    );
    let started = runtime
        .start_server("ws_mock")
        .await
        .expect("start granted");
    assert_eq!(started.status, McpServerStatusKind::Connected);
    assert_eq!(started.tool_count, MOCK_TOOL_COUNT);
    assert!(runtime
        .call_tool("mcp__ws_mock__echo", json!({"text": "trusted"}), None)
        .await
        .is_ok());

    runtime.shutdown().await;
}
