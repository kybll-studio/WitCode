use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tempfile::tempdir;
use witcode_mcp::{
    CallToolOptions, CancelToken, ClientOptions, CommonServerConfig, InheritedEnvPolicy, McpClient,
    McpError, ProgressNotification, ServerNotification, StdioFraming, StdioServerConfig,
    StdioTransport, StdioTransportOptions,
};

fn mock_bin() -> &'static str {
    env!("CARGO_BIN_EXE_witcode-mcp-mock-server")
}

fn stdio_config(args: Vec<String>, env: BTreeMap<String, String>) -> StdioServerConfig {
    StdioServerConfig {
        command: mock_bin().to_string(),
        args,
        cwd: None,
        env,
        common: CommonServerConfig::default(),
    }
}

fn path_arg(path: &Path) -> String {
    path.to_string_lossy().to_string()
}

async fn connect_client(
    stdio: &StdioServerConfig,
    working_directory: Option<&Path>,
    options: StdioTransportOptions,
) -> McpClient {
    let transport = StdioTransport::from_server_config(stdio, working_directory, &options);
    McpClient::connect(Arc::new(transport), ClientOptions::new())
        .await
        .expect("client should connect")
}

fn read_to_string(path: &Path) -> String {
    std::fs::read_to_string(path).unwrap_or_default()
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

async fn wait_process_dead(pid: u32, timeout_ms: u64) -> bool {
    wait_until(timeout_ms, || {
        !witcode_mcp::process_tree::is_process_alive(pid)
    })
    .await
}

fn args_map(value: Value) -> Map<String, Value> {
    value.as_object().cloned().unwrap_or_default()
}

#[tokio::test(flavor = "multi_thread")]
async fn stdio_lifecycle_initialize_list_call_close() {
    let dir = tempdir().unwrap();
    let log_path = dir.path().join("mock.log");
    let stdio = stdio_config(
        vec![
            "--log".to_string(),
            path_arg(&log_path),
            "--page-size".to_string(),
            "2".to_string(),
        ],
        BTreeMap::new(),
    );
    let client = connect_client(&stdio, Some(dir.path()), StdioTransportOptions::default()).await;
    assert_eq!(client.protocol_version().as_deref(), Some("2025-11-25"));
    assert_eq!(client.protocol_era(), witcode_mcp::ProtocolEra::Legacy);
    assert!(client.supports_tools());
    assert!(client.supports_resources());
    assert!(client.supports_resource_subscribe());
    assert!(client.supports_prompts());
    assert_eq!(client.transport_type(), witcode_mcp::TransportKind::Stdio);
    assert_eq!(
        client.server_info().as_ref().map(|info| info.name.as_str()),
        Some("mock-witcode-mcp")
    );
    let pid = client.pid().expect("stdio pid");
    assert!(witcode_mcp::process_tree::is_process_alive(pid));

    assert!(
        wait_until(3000, || read_to_string(&log_path)
            .contains("notifications/initialized"))
        .await,
        "server should receive notifications/initialized"
    );

    // Pagination: page size 2 over 11 tools.
    let first_page = client.list_tools_page(None).await.unwrap();
    assert_eq!(first_page.tools.len(), 2);
    let mut cursor = first_page.next_cursor.clone().expect("next cursor");
    let mut tool_names: Vec<String> = first_page.tools.iter().map(|t| t.name.clone()).collect();
    let mut page_count = 1;
    loop {
        let page = client.list_tools_page(Some(&cursor)).await.unwrap();
        page_count += 1;
        tool_names.extend(page.tools.iter().map(|t| t.name.clone()));
        match page.next_cursor {
            Some(next) => cursor = next,
            None => break,
        }
    }
    assert!(
        page_count >= 6,
        "expected paginated pages, got {page_count}"
    );
    assert_eq!(tool_names.len(), 11);
    assert!(tool_names.contains(&"echo".to_string()));
    assert!(tool_names.contains(&"add".to_string()));
    let all_tools = client.list_all_tools().await.unwrap();
    assert_eq!(all_tools.len(), 11);
    let add_tool = all_tools.iter().find(|tool| tool.name == "add").unwrap();
    assert_eq!(add_tool.output_schema.as_ref().unwrap()["type"], "object");
    assert_eq!(
        add_tool
            .meta
            .as_ref()
            .and_then(|meta| meta.get("timeoutMs"))
            .and_then(Value::as_u64),
        Some(45_000)
    );

    // tools/call echo: content, structuredContent, _meta and unknown extras pass through.
    let result = client
        .call_tool(
            "echo",
            args_map(json!({"text": "hello"})),
            CallToolOptions::default(),
        )
        .await
        .unwrap();
    assert!(!result.is_error());
    assert_eq!(result.text_contents(), vec!["hello"]);
    assert_eq!(result.content.len(), 2);
    assert_eq!(result.content[1]["type"], "resource_link");
    assert_eq!(result.structured_content, Some(json!({"echo": "hello"})));
    assert_eq!(
        result.meta.as_ref().and_then(|meta| meta.get("mock/trace")),
        Some(&json!("echo-1"))
    );
    assert_eq!(
        result.extra.get("mockExtra"),
        Some(&json!({"passthrough": true}))
    );

    let add = client
        .call_tool(
            "add",
            args_map(json!({"a": 2, "b": 3})),
            CallToolOptions::default(),
        )
        .await
        .unwrap();
    assert_eq!(add.text_contents(), vec!["5"]);
    assert_eq!(add.structured_content, Some(json!({"sum": 5.0})));

    let failed = client
        .call_tool("fail", Map::new(), CallToolOptions::default())
        .await
        .unwrap();
    assert!(failed.is_error());
    assert_eq!(failed.text_contents(), vec!["boom"]);

    let rpc_error = client
        .call_tool("rpc_error", Map::new(), CallToolOptions::default())
        .await
        .unwrap_err();
    match rpc_error {
        McpError::JsonRpc(error) => {
            assert_eq!(error.code, -32602);
            assert_eq!(error.message, "bad params");
            assert_eq!(error.data, Some(json!({"reason": "mock"})));
        }
        other => panic!("expected JsonRpc error, got {other:?}"),
    }

    let null_structured = client
        .call_tool("null_structured", Map::new(), CallToolOptions::default())
        .await
        .unwrap();
    assert!(null_structured.structured_content_present());
    assert_eq!(null_structured.structured_content, Some(Value::Null));

    assert_eq!(client.ping().await.unwrap(), json!({}));

    // Resources and prompts (both paginated with page size 1 in the mock).
    let resources = client.list_all_resources().await.unwrap();
    assert_eq!(resources.len(), 2);
    assert_eq!(resources[0].uri, "ui://mock/widget.html");
    let templates = client.list_all_resource_templates().await.unwrap();
    assert_eq!(templates.len(), 1);
    assert_eq!(templates[0].uri_template, "file:///{path}");
    let ui_resource = client.read_resource("ui://mock/widget.html").await.unwrap();
    assert_eq!(ui_resource.contents.len(), 1);
    assert_eq!(
        ui_resource.contents[0].mime_type.as_deref(),
        Some("text/html;profile=mcp-app")
    );
    assert!(ui_resource.contents[0]
        .text
        .as_deref()
        .unwrap()
        .contains("mock widget"));
    assert_eq!(
        ui_resource.contents[0]
            .meta
            .as_ref()
            .and_then(|meta| meta.get("mock/resource")),
        Some(&json!(true))
    );
    client
        .subscribe_resource("file:///readme.txt")
        .await
        .unwrap();
    client
        .unsubscribe_resource("file:///readme.txt")
        .await
        .unwrap();
    assert!(
        wait_until(2000, || {
            let log = read_to_string(&log_path);
            log.contains("resources/subscribe uri=file:///readme.txt")
                && log.contains("resources/unsubscribe uri=file:///readme.txt")
        })
        .await
    );

    let prompts = client.list_all_prompts().await.unwrap();
    assert_eq!(prompts.len(), 2);
    let mut prompt_args = BTreeMap::new();
    prompt_args.insert("topic".to_string(), "rust".to_string());
    let prompt = client
        .get_prompt("summarize", Some(prompt_args))
        .await
        .unwrap();
    assert_eq!(prompt.messages.len(), 1);
    assert_eq!(prompt.messages[0].content["text"], "Summarize rust");

    let mut notifications = client.subscribe_notifications();
    // Trigger a resource_updated notification via subscribe and check client broadcast.
    client
        .subscribe_resource("file:///readme.txt")
        .await
        .unwrap();
    let received = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if let Ok(ServerNotification::ResourceUpdated { uri }) = notifications.recv().await {
                return uri;
            }
        }
    })
    .await
    .expect("resource updated notification");
    assert_eq!(received, "file:///readme.txt");

    // Close: process and pending state cleaned up.
    client.close().await;
    assert!(client.is_closed());
    assert!(
        wait_process_dead(pid, 4000).await,
        "mock server process should exit"
    );
    assert!(matches!(
        client.ping().await,
        Err(McpError::ConnectionClosed(_))
    ));
}

#[tokio::test(flavor = "multi_thread")]
async fn stdio_content_length_framing() {
    let stdio = stdio_config(
        vec!["--framing".to_string(), "content-length".to_string()],
        BTreeMap::new(),
    );
    let options = StdioTransportOptions {
        framing: StdioFraming::ContentLength,
        ..StdioTransportOptions::default()
    };
    let client = connect_client(&stdio, None, options).await;
    assert_eq!(client.ping().await.unwrap(), json!({}));
    let echo = client
        .call_tool(
            "echo",
            args_map(json!({"text": "framed"})),
            CallToolOptions::default(),
        )
        .await
        .unwrap();
    assert_eq!(echo.text_contents(), vec!["framed"]);
    assert_eq!(client.list_all_tools().await.unwrap().len(), 11);
    client.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn stdio_protocol_version_negotiation_and_rejection() {
    let downgraded = stdio_config(
        vec!["--protocol-version".to_string(), "2025-06-18".to_string()],
        BTreeMap::new(),
    );
    let client = connect_client(&downgraded, None, StdioTransportOptions::default()).await;
    assert_eq!(client.protocol_version().as_deref(), Some("2025-06-18"));
    client.close().await;

    let unsupported = stdio_config(
        vec!["--protocol-version".to_string(), "1999-01-01".to_string()],
        BTreeMap::new(),
    );
    let transport =
        StdioTransport::from_server_config(&unsupported, None, &StdioTransportOptions::default());
    let error = McpClient::connect(Arc::new(transport), ClientOptions::new())
        .await
        .err()
        .expect("unsupported protocol version must fail");
    assert!(
        matches!(error, McpError::UnsupportedProtocolVersion(_)),
        "got {error:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn stdio_timeout_sends_cancelled_notification_and_connection_stays_usable() {
    let dir = tempdir().unwrap();
    let log_path = dir.path().join("timeout.log");
    let stdio = stdio_config(
        vec!["--log".to_string(), path_arg(&log_path)],
        BTreeMap::new(),
    );
    let client = connect_client(&stdio, None, StdioTransportOptions::default()).await;

    let started = Instant::now();
    let error = client
        .call_tool(
            "slow",
            args_map(json!({"ms": 5000})),
            CallToolOptions {
                timeout_ms: Some(200),
                ..CallToolOptions::default()
            },
        )
        .await
        .unwrap_err();
    assert!(
        matches!(
            error,
            McpError::Timeout { ref operation, timeout_ms: 200 } if operation == "tools/call"
        ),
        "got {error:?}"
    );
    assert!(started.elapsed() < Duration::from_secs(3));

    assert!(
        wait_until(3000, || {
            let log = read_to_string(&log_path);
            log.contains("notifications/cancelled requestId=")
                && log.contains("reason=timeout")
                && log.contains("slow cancelled")
        })
        .await,
        "server log did not record cancellation: {}",
        read_to_string(&log_path)
    );

    // Connection remains usable after a timed-out request.
    let echo = client
        .call_tool(
            "echo",
            args_map(json!({"text": "after-timeout"})),
            CallToolOptions::default(),
        )
        .await
        .unwrap();
    assert_eq!(echo.text_contents(), vec!["after-timeout"]);
    client.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn stdio_cancel_token_sends_cancellation_reason() {
    let dir = tempdir().unwrap();
    let log_path = dir.path().join("cancel.log");
    let stdio = stdio_config(
        vec!["--log".to_string(), path_arg(&log_path)],
        BTreeMap::new(),
    );
    let client = connect_client(&stdio, None, StdioTransportOptions::default()).await;

    let cancel = CancelToken::new();
    let client_clone = client.clone();
    let cancel_clone = cancel.clone();
    let task = tokio::spawn(async move {
        client_clone
            .call_tool(
                "slow",
                args_map(json!({"ms": 5000})),
                CallToolOptions {
                    timeout_ms: Some(5000),
                    cancel: Some(cancel_clone),
                    ..CallToolOptions::default()
                },
            )
            .await
    });
    tokio::time::sleep(Duration::from_millis(150)).await;
    cancel.cancel(Some("user-abort".to_string()));
    let result = tokio::time::timeout(Duration::from_secs(3), task)
        .await
        .expect("cancel should not wait for server timeout")
        .unwrap();
    match result {
        Err(McpError::Cancelled { operation, reason }) => {
            assert_eq!(operation, "tools/call");
            assert_eq!(reason.as_deref(), Some("user-abort"));
        }
        other => panic!("expected cancelled error, got {other:?}"),
    }
    assert!(
        wait_until(3000, || {
            let log = read_to_string(&log_path);
            log.contains("notifications/cancelled requestId=")
                && log.contains("reason=user-abort")
                && log.contains("slow cancelled")
        })
        .await,
        "server log: {}",
        read_to_string(&log_path)
    );
    let echo = client
        .call_tool(
            "echo",
            args_map(json!({"text": "still-alive"})),
            CallToolOptions::default(),
        )
        .await
        .unwrap();
    assert_eq!(echo.text_contents(), vec!["still-alive"]);
    client.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn stdio_progress_notifications_and_timeout_reset() {
    let stdio = stdio_config(vec![], BTreeMap::new());
    let client = connect_client(&stdio, None, StdioTransportOptions::default()).await;

    let progress_seen: Arc<Mutex<Vec<ProgressNotification>>> = Arc::new(Mutex::new(Vec::new()));
    let progress_seen_cb = progress_seen.clone();
    let callback: witcode_mcp::ProgressCallback = Arc::new(move |notification| {
        progress_seen_cb.lock().unwrap().push(notification);
    });
    let result = client
        .call_tool(
            "progress",
            args_map(json!({"steps": 4, "delayMs": 150})),
            CallToolOptions {
                timeout_ms: Some(350),
                on_progress: Some(callback.clone()),
                reset_timeout_on_progress: true,
                ..CallToolOptions::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(result.text_contents(), vec!["progress done"]);
    assert_eq!(result.structured_content, Some(json!({"steps": 4})));
    let seen = progress_seen.lock().unwrap().clone();
    assert_eq!(seen.len(), 4, "expected 4 progress notifications");
    assert_eq!(seen[0].progress, 1.0);
    assert_eq!(seen[3].progress, 4.0);
    assert_eq!(seen[3].total, Some(4.0));

    // Same timing with timeout reset disabled: progress arrives but the request times out.
    let timed_out_progress: Arc<Mutex<Vec<ProgressNotification>>> =
        Arc::new(Mutex::new(Vec::new()));
    let timed_out_cb_clone = timed_out_progress.clone();
    let callback2: witcode_mcp::ProgressCallback = Arc::new(move |notification| {
        timed_out_cb_clone.lock().unwrap().push(notification);
    });
    let error = client
        .call_tool(
            "progress",
            args_map(json!({"steps": 4, "delayMs": 150})),
            CallToolOptions {
                timeout_ms: Some(350),
                on_progress: Some(callback2),
                reset_timeout_on_progress: false,
                ..CallToolOptions::default()
            },
        )
        .await
        .unwrap_err();
    assert!(matches!(error, McpError::Timeout { .. }), "got {error:?}");
    assert!(!timed_out_progress.lock().unwrap().is_empty());
    client.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn stdio_stderr_capture_redacts_secrets() {
    let stdio = stdio_config(
        vec![
            "--stderr-text".to_string(),
            "startup MCP_TOKEN=abc123 Authorization: Bearer topsecret".to_string(),
        ],
        BTreeMap::new(),
    );
    let client = connect_client(&stdio, None, StdioTransportOptions::default()).await;
    client
        .call_tool(
            "emit_stderr",
            args_map(json!({"text": "API_KEY=supersecret password='x y' https://user:pass@example.test/x"})),
            CallToolOptions::default(),
        )
        .await
        .unwrap();
    let captured = wait_until(3000, || {
        client
            .stderr_tail()
            .map(|tail| tail.contains("API_KEY=") && tail.contains("startup"))
            .unwrap_or(false)
    })
    .await;
    assert!(
        captured,
        "stderr tail not captured: {:?}",
        client.stderr_tail()
    );
    let tail = client.stderr_tail().unwrap();
    assert!(tail.contains("startup"), "tail: {tail}");
    assert!(tail.contains("API_KEY=[Redacted]"), "tail: {tail}");
    assert!(tail.contains("[Redacted]"), "tail: {tail}");
    for secret in ["abc123", "topsecret", "supersecret", "x y", "user:pass"] {
        assert!(
            !tail.contains(secret),
            "secret leaked in stderr tail: {tail}"
        );
    }
    assert!(tail.chars().count() <= 4000);
    client.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn stdio_env_filtering_allowlist_and_config_env() {
    let dir = tempdir().unwrap();
    let subdir = dir.path().join("server-cwd");
    std::fs::create_dir_all(&subdir).unwrap();
    let forbidden_key = "WITCODE_MCP_TEST_FORBIDDEN_7F3A";
    let allowed_key = "WITCODE_MCP_TEST_ALLOWED_7F3A";
    std::env::set_var(forbidden_key, "host-secret-value");
    std::env::set_var(allowed_key, "extra-allowed-value");

    let mut env = BTreeMap::new();
    env.insert(
        "MCP_MOCK_CONFIG_ENV".to_string(),
        "config-value".to_string(),
    );
    let mut stdio = stdio_config(vec![], env);
    stdio.cwd = Some("server-cwd".to_string());
    stdio.args.push("arg-one".to_string());

    let options = StdioTransportOptions {
        env_policy: InheritedEnvPolicy::Allowlist,
        extra_env_allowlist: vec![allowed_key.to_string()],
        ..StdioTransportOptions::default()
    };
    let client = connect_client(&stdio, Some(dir.path()), options).await;
    let request_keys = ["MCP_MOCK_CONFIG_ENV", forbidden_key, allowed_key, "PATH"];
    let result = client
        .call_tool(
            "env",
            args_map(json!({"keys": request_keys})),
            CallToolOptions::default(),
        )
        .await
        .unwrap();
    let payload = result.structured_content.clone().unwrap();
    let vars = payload["vars"].as_object().unwrap();
    assert_eq!(
        vars.get("MCP_MOCK_CONFIG_ENV"),
        Some(&json!("config-value"))
    );
    assert_eq!(vars.get(forbidden_key), Some(&Value::Null));
    assert_eq!(vars.get(allowed_key), Some(&json!("extra-allowed-value")));
    assert!(vars
        .get("PATH")
        .and_then(Value::as_str)
        .is_some_and(|value| !value.is_empty()));
    let cwd = payload["cwd"].as_str().unwrap();
    let expected = std::fs::canonicalize(&subdir).unwrap();
    let actual =
        std::fs::canonicalize(Path::new(cwd)).unwrap_or_else(|_| Path::new(cwd).to_path_buf());
    assert_eq!(actual, expected);
    let child_args = payload["args"].as_array().unwrap();
    assert!(child_args.iter().any(|value| value == "arg-one"));
    client.close().await;
    std::env::remove_var(forbidden_key);
    std::env::remove_var(allowed_key);
}

#[tokio::test(flavor = "multi_thread")]
async fn stdio_process_tree_cleanup_kills_child_on_close() {
    let dir = tempdir().unwrap();
    let pidfile = dir.path().join("child.pid");
    let stdio = stdio_config(
        vec![
            "--child-pidfile".to_string(),
            path_arg(&pidfile),
            "--child-sleep-ms".to_string(),
            "20000".to_string(),
        ],
        BTreeMap::new(),
    );
    let client = connect_client(&stdio, None, StdioTransportOptions::default()).await;
    let parent_pid = client.pid().expect("mock parent pid");
    assert!(
        wait_until(5000, || pidfile.exists()
            && !read_to_string(&pidfile).trim().is_empty())
        .await,
        "child pidfile was not written"
    );
    let child_pid: u32 = read_to_string(&pidfile).trim().parse().expect("child pid");
    assert_ne!(child_pid, parent_pid);
    assert!(witcode_mcp::process_tree::is_process_alive(parent_pid));
    assert!(witcode_mcp::process_tree::is_process_alive(child_pid));

    client.close().await;
    assert!(
        wait_process_dead(parent_pid, 5000).await,
        "parent mock server should be terminated"
    );
    assert!(
        wait_process_dead(child_pid, 5000).await,
        "child process should be killed with the process tree"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn stdio_crash_reports_exit_code_and_fails_pending_request() {
    let stdio = stdio_config(vec![], BTreeMap::new());
    let client = connect_client(&stdio, None, StdioTransportOptions::default()).await;
    let pid = client.pid().unwrap();

    let error = client
        .call_tool("crash", Map::new(), CallToolOptions::default())
        .await
        .unwrap_err();
    match &error {
        McpError::ConnectionClosed(message) => {
            assert!(
                message.contains("exit code 7") || message.contains("mock server crashing"),
                "unexpected close message: {message}"
            );
        }
        other => panic!("expected ConnectionClosed, got {other:?}"),
    }
    let closed = tokio::time::timeout(Duration::from_secs(3), client.wait_closed())
        .await
        .expect("client should report closed");
    assert_eq!(closed.exit_code, Some(7), "closed info: {closed:?}");
    assert!(closed
        .stderr_tail
        .as_deref()
        .is_some_and(|tail| tail.contains("mock server crashing")));
    assert!(wait_process_dead(pid, 3000).await);
    client.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn stdio_resource_subscription_capability_gating() {
    let stdio = stdio_config(vec!["--no-subscribe".to_string()], BTreeMap::new());
    let client = connect_client(&stdio, None, StdioTransportOptions::default()).await;
    assert!(!client.supports_resource_subscribe());
    let error = client
        .subscribe_resource("file:///readme.txt")
        .await
        .unwrap_err();
    assert!(matches!(error, McpError::NotSupported(_)), "got {error:?}");
    let error = client
        .unsubscribe_resource("file:///readme.txt")
        .await
        .unwrap_err();
    assert!(matches!(error, McpError::NotSupported(_)), "got {error:?}");
    // Resources still listable/readable without subscribe capability.
    assert_eq!(client.list_all_resources().await.unwrap().len(), 2);
    client.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn stdio_concurrent_requests_are_correlated_and_do_not_block_each_other() {
    let dir = tempdir().unwrap();
    let log_path = dir.path().join("concurrent.log");
    let stdio = stdio_config(
        vec!["--log".to_string(), path_arg(&log_path)],
        BTreeMap::new(),
    );
    let client = connect_client(&stdio, None, StdioTransportOptions::default()).await;

    let slow_client = client.clone();
    let slow_task = tokio::spawn(async move {
        slow_client
            .call_tool(
                "slow",
                args_map(json!({"ms": 400})),
                CallToolOptions::default(),
            )
            .await
    });
    tokio::time::sleep(Duration::from_millis(40)).await;
    let started = Instant::now();
    let echo_client = client.clone();
    let echo_task = tokio::spawn(async move {
        echo_client
            .call_tool(
                "echo",
                args_map(json!({"text": "concurrent"})),
                CallToolOptions::default(),
            )
            .await
    });
    let add_task = {
        let add_client = client.clone();
        tokio::spawn(async move {
            add_client
                .call_tool(
                    "add",
                    args_map(json!({"a": 1, "b": 2})),
                    CallToolOptions::default(),
                )
                .await
        })
    };
    let (echo, add) = tokio::join!(echo_task, add_task);
    let echo = echo.unwrap().unwrap();
    let add = add.unwrap().unwrap();
    assert_eq!(echo.text_contents(), vec!["concurrent"]);
    assert_eq!(add.text_contents(), vec!["3"]);
    assert!(
        started.elapsed() < Duration::from_millis(350),
        "fast requests should not wait for the in-flight slow request"
    );

    let slow = slow_task.await.unwrap().unwrap();
    assert_eq!(slow.text_contents(), vec!["slow done"]);

    // Out-of-order concurrent completion: the shorter slow call finishes first.
    let long_client = client.clone();
    let long_task = tokio::spawn(async move {
        long_client
            .call_tool(
                "slow",
                args_map(json!({"ms": 300})),
                CallToolOptions::default(),
            )
            .await
    });
    let short_client = client.clone();
    let short_task = tokio::spawn(async move {
        short_client
            .call_tool(
                "slow",
                args_map(json!({"ms": 40})),
                CallToolOptions::default(),
            )
            .await
    });
    let short = short_task.await.unwrap().unwrap();
    assert_eq!(short.text_contents(), vec!["slow done"]);
    let long = long_task.await.unwrap().unwrap();
    assert_eq!(long.text_contents(), vec!["slow done"]);

    let log = read_to_string(&log_path);
    assert!(log.contains("tools/call slow"));
    assert!(log.contains("tools/call echo"));
    assert!(log.contains("tools/call add"));
    client.close().await;
}
