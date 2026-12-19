//! Host MCP integration tests.
//!
//! Uses the `witcode-mcp-runtime` mock stdio server (`cargo build -p
//! witcode-mcp-runtime --bin witcode-mcp-runtime-mock-server`) to cover:
//!
//! - server lifecycle/statuses and MCP tool registration in the host tool
//!   registry (fail-closed approval through `DenyPermissionBroker`);
//! - workspace-scope trust: untrusted servers never connect and expose no
//!   tools until a trust grant, then connect;
//! - `ToolsChanged` event forwarding and tool-catalog refresh;
//! - the `mcp_server_wait` / `tool_search` ports;
//! - the `witcode-agent` channel (`listMcpServerStatuses`,
//!   `setWorkspaceMcpTrust`) and the plugin-UI resource proxy backed by real
//!   MCP resources.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use serde_json::{json, Map, Number, Value as Json};
use witcode_agent::cancel::CancelToken as AgentCancelToken;
use witcode_agent::tool::{
    ToolCallContext, ToolExecutionOutput, ToolExecutor as AgentToolExecutor, ToolInvocation,
};
use witcode_agent_service::{WitCodeAgentChannel, WitCodeAgentService, WitCodeAgentServiceOptions};
use witcode_host::{
    HostMcpPluginUiBackend, HostMcpRuntime, HostMcpServerWaitPort, HostOptions, HostServices,
    HostToolSearchPort, ToolsBackend, WitcodePaths,
};
use witcode_mcp_runtime::{McpConfigPaths, McpRuntimeEvent};
use witcode_plugin_ui::{PluginUiBridgeBackend, PluginUiPrepareSandboxParams};
use witcode_rpc::{CancellationToken, ServerChannel, Value};
use witcode_tools::{
    CoreError, DenyPermissionBroker, McpServerWaitPort, PermissionBroker, PermissionBrokerRequest,
    PermissionBrokerRequestOptions, PermissionBrokerResult, ToolCall, ToolContext,
    ToolExecutionResult, ToolExecutor, ToolExecutorOptions, ToolSearchPort,
};

// ===========================================================================
// Mock server + config helpers
// ===========================================================================

/// Resolves the `witcode-mcp-runtime` mock stdio server. The binary is built by
/// the acceptance command (`cargo test -p witcode-mcp-runtime`) and lives next to
/// the test executables (`target/<profile>/`).
fn mock_server_bin() -> PathBuf {
    if let Some(value) = std::env::var_os("WITCODE_MCP_MOCK_SERVER") {
        let path = PathBuf::from(value);
        assert!(
            path.is_file(),
            "WITCODE_MCP_MOCK_SERVER does not point to a file: {}",
            path.display()
        );
        return path;
    }
    let exe_name = if cfg!(windows) {
        "witcode-mcp-runtime-mock-server.exe"
    } else {
        "witcode-mcp-runtime-mock-server"
    };
    // The test executable may live in `target/<profile>/deps/` or in a
    // build-script `out/` directory; search the profile directory of every
    // ancestor (and its `deps` child), plus an explicit CARGO_TARGET_DIR.
    let mut roots: Vec<PathBuf> = Vec::new();
    if let Some(target_dir) = std::env::var_os("CARGO_TARGET_DIR") {
        roots.push(PathBuf::from(target_dir));
    }
    let current = std::env::current_exe().expect("current test executable path");
    let mut ancestor = current.parent();
    let mut levels = 0;
    while let Some(directory) = ancestor {
        roots.push(directory.to_path_buf());
        levels += 1;
        if levels > 8 {
            break;
        }
        ancestor = directory.parent();
    }
    for root in &roots {
        for candidate in [root.join(exe_name), root.join("deps").join(exe_name)] {
            if candidate.is_file() {
                return candidate;
            }
        }
    }
    panic!(
        "mock MCP server binary not found; run `cargo build -p witcode-mcp-runtime --bin witcode-mcp-runtime-mock-server` first (searched ancestors of {})",
        current.display()
    );
}

fn mock_server_config(bin: &Path, log_path: &Path, extra_args: &[&str]) -> Json {
    let mut args = vec![
        Json::String("--log".to_string()),
        Json::String(log_path.to_string_lossy().into_owned()),
    ];
    args.extend(
        extra_args
            .iter()
            .map(|arg| Json::String((*arg).to_string())),
    );
    json!({
        "command": bin.to_string_lossy(),
        "args": args,
    })
}

fn write_user_config(paths: &WitcodePaths, servers: Json) {
    let file = paths.cli_config_file();
    write_json(&file, &json!({"mcp": {"servers": servers}}));
}

fn write_workspace_config(workspace: &Path, servers: Json) {
    write_json(
        &workspace.join(".witcode").join("config.json"),
        &json!({"mcp": {"servers": servers}}),
    );
}

fn write_json(path: &Path, value: &Json) {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).expect("create config directory");
    }
    std::fs::write(
        path,
        serde_json::to_string_pretty(value).expect("serialize test config"),
    )
    .expect("write test config");
}

fn read_log(path: &Path) -> String {
    std::fs::read_to_string(path).unwrap_or_default()
}

fn host_mcp_runtime(paths: &WitcodePaths, _base: &Path) -> Arc<HostMcpRuntime> {
    // Derive the user config file from the same paths the test writes it with
    // (`{base}/.witcode/cli/config.json`, matching the production host).
    Arc::new(
        HostMcpRuntime::new(paths.clone())
            .with_config_paths(McpConfigPaths::from_witcode_paths(paths, None)),
    )
}

// ===========================================================================
// Waiting / wire helpers
// ===========================================================================

async fn wait_until<F>(timeout: Duration, mut condition: F) -> bool
where
    F: FnMut() -> bool,
{
    let deadline = Instant::now() + timeout;
    loop {
        if condition() {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

fn statuses_have(runtime: &witcode_mcp_runtime::McpRuntime, server: &str, expected: &str) -> bool {
    runtime
        .server_statuses()
        .get(server)
        .map(|status| status.status.as_str() == expected)
        .unwrap_or(false)
}

fn statuses_connected(runtime: &witcode_mcp_runtime::McpRuntime, server: &str) -> bool {
    runtime
        .server_statuses()
        .get(server)
        .map(|status| status.connected)
        .unwrap_or(false)
}

fn wire_to_json(value: &Value) -> Json {
    match value {
        Value::Undefined | Value::Null => Json::Null,
        Value::Bool(inner) => Json::Bool(*inner),
        Value::Int(inner) => Json::Number(Number::from(*inner)),
        Value::Float(inner) => Number::from_f64(*inner)
            .map(Json::Number)
            .unwrap_or(Json::Null),
        Value::String(inner) => Json::String(inner.clone()),
        Value::Buffer(bytes) | Value::VSBuffer(bytes) => Json::Array(
            bytes
                .iter()
                .map(|byte| Json::Number(Number::from(*byte)))
                .collect(),
        ),
        Value::Array(items) => Json::Array(items.iter().map(wire_to_json).collect()),
        Value::Object(entries) => {
            let mut object = Map::new();
            for (key, value) in entries {
                object.insert(key.clone(), wire_to_json(value));
            }
            Json::Object(object)
        }
    }
}

async fn call_agent(
    channel: &WitCodeAgentChannel,
    method: &str,
    params: Json,
) -> Result<Value, witcode_rpc::Error> {
    <WitCodeAgentChannel as ServerChannel<String>>::call(
        channel,
        Arc::new(String::new()),
        method,
        Value::from(json!([params])),
        CancellationToken::never(),
    )
    .await
}

// ===========================================================================
// Permission brokers + tool execution
// ===========================================================================

/// Allows every approval request (test-only positive path).
struct AllowBroker;

#[async_trait]
impl PermissionBroker for AllowBroker {
    async fn request_permission(
        &self,
        request: PermissionBrokerRequest,
        _options: PermissionBrokerRequestOptions,
    ) -> Result<PermissionBrokerResult, CoreError> {
        let mut result = PermissionBrokerResult::allow();
        result.args_hash = Some(request.args_hash.clone());
        Ok(result)
    }
}

fn execute_tool<'a>(
    backend: &'a Arc<ToolsBackend>,
    workspace: &'a Path,
    broker: Arc<dyn PermissionBroker>,
    tool_name: &'a str,
    input: Json,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = ToolExecutionResult> + Send + 'a>> {
    let executor = ToolExecutor::with_shared_registry(
        Arc::clone(&backend.registry),
        ToolExecutorOptions::new(ToolContext::new(
            workspace,
            workspace,
            "mcp-host-test-session",
        ))
        .with_permission_service(Arc::clone(&backend.permission_service))
        .with_permission_broker(broker)
        .with_permission_timeout_ms(10_000)
        .with_default_timeout_ms(30_000),
    );
    let call = ToolCall::new("mcp-host-call", tool_name.to_string(), input);
    Box::pin(async move { executor.execute(call).await })
}

/// Executes through the real [`ToolsAdapter`] (`ToolsExecutor` + shared permission
/// service/broker), exercising the per-call dynamic MCP registry resolution.
async fn execute_via_agent_adapter(
    backend: &Arc<ToolsBackend>,
    workspace: &Path,
    tool_name: &str,
    input: Json,
) -> ToolExecutionOutput {
    let adapter = backend.tool_adapter(
        workspace,
        workspace,
        "mcp-dynamic-session",
        witcode_tools::CollaborationMode::Build,
    );
    adapter
        .execute(
            ToolInvocation {
                tool_call_id: "mcp-dynamic-call".to_string(),
                name: tool_name.to_string(),
                input,
            },
            ToolCallContext {
                session_id: "mcp-dynamic-session".to_string(),
                turn_id: "mcp-dynamic-turn".to_string(),
                trace_id: "mcp-dynamic-trace".to_string(),
                cancel: AgentCancelToken::new(),
            },
        )
        .await
        .expect("agent tool adapter execution")
}

/// Asserts the `listMcpServerStatuses` payload only contains the strict upstream
/// snapshot fields (the client schema is `.strict()`).
fn assert_strict_mcp_status_snapshot(status: &Json) {
    const ALLOWED: [&str; 10] = [
        "status",
        "workspaceTrust",
        "transport",
        "toolCount",
        "updatedAt",
        "error",
        "failureKind",
        "serverRequestId",
        "protocolEra",
        "authorization",
    ];
    let object = status.as_object().expect("status snapshot object");
    for key in object.keys() {
        assert!(
            ALLOWED.contains(&key.as_str()),
            "unexpected status snapshot field `{key}`: {status}"
        );
    }
    for required in ["status", "transport", "toolCount", "updatedAt"] {
        assert!(
            object.contains_key(required),
            "missing required status snapshot field `{required}`: {status}"
        );
    }
}

fn assert_error_code(error: &witcode_rpc::Error, expected: &str) {
    let rpc = error.as_rpc().expect("rpc error");
    assert!(
        matches!(&rpc.code, Some(Value::String(code)) if code == expected),
        "unexpected error code (expected `{expected}`): {rpc:?}"
    );
}

// ===========================================================================
// 1. Lifecycle, status, tool registration, fail-closed approval
// ===========================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn user_server_connects_status_and_tools_and_deny_broker_blocks_calls() {
    let temp = tempfile::tempdir().expect("temp dir");
    let base = temp.path();
    let workspace = base.join("workspace");
    std::fs::create_dir_all(&workspace).expect("workspace dir");
    let paths = WitcodePaths::with_base_dir(base);
    let bin = mock_server_bin();
    let log_path = base.join("mock.log");
    write_user_config(
        &paths,
        json!({"mock": mock_server_config(&bin, &log_path, &[])}),
    );

    let mcp = host_mcp_runtime(&paths, base);
    let handle = mcp
        .ensure_workspace(&workspace)
        .await
        .expect("workspace runtime");

    assert!(
        wait_until(Duration::from_secs(20), || statuses_connected(
            &handle.runtime,
            "mock"
        ))
        .await,
        "mock server did not connect: {:?}",
        handle.runtime.server_statuses()
    );

    let statuses = handle.runtime.statuses_result_json();
    assert_eq!(statuses["statuses"]["mock"]["status"], "connected");
    assert_eq!(statuses["statuses"]["mock"]["transport"], "stdio");
    assert_eq!(statuses["statuses"]["mock"]["toolCount"], 13);
    assert_strict_mcp_status_snapshot(&statuses["statuses"]["mock"]);
    // 富运行时信息只能通过 server_statuses() 获取，不能泄漏到协议结果里。
    let enriched = handle.runtime.server_statuses();
    assert!(enriched["mock"].connected);
    assert_eq!(
        enriched["mock"]
            .descriptor
            .server_info
            .as_ref()
            .map(|info| info.name.as_str()),
        Some("mock-runtime-mcp")
    );

    // MCP tools are real registry entries with the upstream approval metadata.
    let specs = handle.bridge.tool_specs();
    assert_eq!(specs.len(), 13);
    let echo = specs
        .iter()
        .find(|spec| spec.metadata.name == "mcp__mock__echo")
        .expect("echo tool spec");
    let permission = echo.permission.as_ref().expect("permission spec");
    assert_eq!(permission.permission, "mcp");
    assert!(permission.needs_approval);

    // Deny broker: the call must be rejected before reaching the server.
    let backend = Arc::new(
        ToolsBackend::with_broker(Arc::new(DenyPermissionBroker)).with_mcp_bridge(&handle.bridge),
    );
    assert!(backend.registry.get("mcp__mock__echo").is_some());
    let denied = execute_tool(
        &backend,
        &workspace,
        Arc::new(DenyPermissionBroker),
        "mcp__mock__echo",
        json!({"text": "blocked"}),
    )
    .await;
    assert!(!denied.success, "deny broker must fail closed");
    let denied_error = denied.error.expect("permission error");
    assert_eq!(denied_error.error_type.as_str(), "permission_denied");
    assert!(
        !read_log(&log_path).contains("tools/call echo"),
        "denied MCP tool call must not reach the server"
    );

    // Allow broker: the same tool executes through the real bridge.
    let allowed = execute_tool(
        &backend,
        &workspace,
        Arc::new(AllowBroker),
        "mcp__mock__echo",
        json!({"text": "hello-mcp"}),
    )
    .await;
    assert!(allowed.success, "allow broker call failed: {allowed:?}");
    let content = format!("{:?}", allowed.model_content);
    assert!(
        content.contains("hello-mcp"),
        "unexpected content: {content}"
    );
    assert!(
        wait_until(Duration::from_secs(5), || read_log(&log_path)
            .contains("tools/call echo"))
        .await,
        "mock server did not receive tools/call echo"
    );
}

// ===========================================================================
// 2. Workspace trust gate
// ===========================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn untrusted_workspace_server_stays_offline_until_trusted() {
    let temp = tempfile::tempdir().expect("temp dir");
    let base = temp.path();
    let workspace = base.join("workspace");
    std::fs::create_dir_all(&workspace).expect("workspace dir");
    let paths = WitcodePaths::with_base_dir(base);
    let bin = mock_server_bin();
    let log_path = base.join("trusted.log");
    write_workspace_config(
        &workspace,
        json!({"mock": mock_server_config(&bin, &log_path, &[])}),
    );

    let mcp = host_mcp_runtime(&paths, base);
    let handle = mcp
        .ensure_workspace(&workspace)
        .await
        .expect("workspace runtime");
    assert!(
        wait_until(Duration::from_secs(15), || statuses_have(
            &handle.runtime,
            "mock",
            "untrusted"
        ))
        .await,
        "workspace server must stay untrusted: {:?}",
        handle.runtime.server_statuses()
    );

    let status = handle
        .runtime
        .server_statuses()
        .get("mock")
        .cloned()
        .expect("mock status");
    assert!(!status.connected);
    assert_eq!(status.tool_count, 0);
    assert!(
        status.descriptor.pid.is_none(),
        "untrusted server must not spawn a process"
    );
    assert!(handle.bridge.tool_specs().is_empty());
    let review = status
        .workspace_trust
        .clone()
        .expect("workspace trust review");
    assert!(!review.trusted);
    assert!(
        !read_log(&log_path).contains("request initialize"),
        "untrusted server must never be contacted"
    );

    let updated = mcp
        .set_workspace_trust(&workspace, None, "mock", &review.declaration_digest, true)
        .await
        .expect("grant workspace trust");
    assert!(updated.trusted);
    assert!(
        wait_until(Duration::from_secs(20), || statuses_connected(
            &handle.runtime,
            "mock"
        ))
        .await,
        "trusted server did not connect: {:?}",
        handle.runtime.server_statuses()
    );
    let connected = mcp
        .server_statuses(&workspace, None)
        .await
        .expect("statuses");
    let mock = connected.get("mock").expect("mock status");
    assert_eq!(mock.tool_count, 13);
    assert!(mock.workspace_trust.as_ref().map(|r| r.trusted) == Some(true));
    // The trust decision is persisted in the host MCP trust store.
    assert!(paths
        .data_root_dir()
        .join("security")
        .join("workspace-mcp-trust-v1.json")
        .is_file());
}

// ===========================================================================
// 3. ToolsChanged -> host event + tools revision + registry refresh
// ===========================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tools_changed_event_bumps_revision_and_refreshes_registry() {
    let temp = tempfile::tempdir().expect("temp dir");
    let base = temp.path();
    let workspace = base.join("workspace");
    std::fs::create_dir_all(&workspace).expect("workspace dir");
    let paths = WitcodePaths::with_base_dir(base);
    let bin = mock_server_bin();
    let log_path = base.join("mutate.log");
    write_user_config(
        &paths,
        json!({"mock": mock_server_config(&bin, &log_path, &[])}),
    );

    let mcp = host_mcp_runtime(&paths, base);
    let handle = mcp
        .ensure_workspace(&workspace)
        .await
        .expect("workspace runtime");
    assert!(
        wait_until(Duration::from_secs(20), || statuses_connected(
            &handle.runtime,
            "mock"
        ))
        .await,
        "mock server did not connect"
    );

    let mut events = mcp.subscribe_events();
    let backend =
        Arc::new(ToolsBackend::with_broker(Arc::new(AllowBroker)).with_mcp_bridge(&handle.bridge));
    let mutated = execute_tool(
        &backend,
        &workspace,
        Arc::new(AllowBroker),
        "mcp__mock__mutate",
        json!({}),
    )
    .await;
    assert!(mutated.success, "mutate failed: {mutated:?}");

    let event = tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            match events.recv().await {
                Ok(event)
                    if event.kind() == "tools_changed" && event.server_name() == Some("mock") =>
                {
                    break event;
                }
                Ok(_) => continue,
                Err(tokio::sync::broadcast::error::RecvError::Lagged(skipped)) => {
                    panic!("host MCP event stream lagged ({skipped})");
                }
                Err(error) => panic!("host MCP event stream closed: {error}"),
            }
        }
    })
    .await
    .expect("timed out waiting for tools_changed");
    assert!(event.workspace_path.ends_with("workspace"));
    assert!(event.tools_revision >= 1);
    match &event.event {
        McpRuntimeEvent::ToolsChanged { tool_count, .. } => assert_eq!(*tool_count, 14),
        other => panic!("unexpected event: {other:?}"),
    }

    // Rebuilding the backend from the live bridge picks up the new tool.
    let refreshed = Arc::new(
        ToolsBackend::with_broker(Arc::new(DenyPermissionBroker)).with_mcp_bridge(&handle.bridge),
    );
    assert!(refreshed.registry.get("mcp__mock__dynamic_tool").is_some());
    assert!(handle.runtime.server_statuses()["mock"].tool_count == 14);
}

// ===========================================================================
// 3b. Config file changes (direct writes) are picked up by the host runtime
// ===========================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn config_file_change_rebuilds_workspace_runtime() {
    let temp = tempfile::tempdir().expect("temp dir");
    let base = temp.path();
    let workspace = base.join("workspace");
    std::fs::create_dir_all(&workspace).expect("workspace dir");
    let paths = WitcodePaths::with_base_dir(base);
    let bin = mock_server_bin();
    let mock_log = base.join("reload-mock.log");
    write_user_config(
        &paths,
        json!({"mock": mock_server_config(&bin, &mock_log, &[])}),
    );

    let mcp = host_mcp_runtime(&paths, base);
    let handle = mcp
        .ensure_workspace(&workspace)
        .await
        .expect("workspace runtime");
    assert!(
        wait_until(Duration::from_secs(20), || statuses_connected(
            &handle.runtime,
            "mock"
        ))
        .await,
        "mock server did not connect"
    );

    // The desktop app rewrites the config file directly; the host must notice
    // the metadata change on the next workspace resolution and rebuild.
    let extra_log = base.join("reload-extra.log");
    write_user_config(
        &paths,
        json!({
            "mock": mock_server_config(&bin, &mock_log, &[]),
            "extra": mock_server_config(&bin, &extra_log, &[]),
        }),
    );
    let reloaded = mcp
        .ensure_workspace(&workspace)
        .await
        .expect("reloaded workspace runtime");
    assert!(
        wait_until(Duration::from_secs(20), || {
            statuses_connected(&reloaded.runtime, "mock")
                && statuses_connected(&reloaded.runtime, "extra")
        })
        .await,
        "reloaded runtime did not connect both servers: {:?}",
        reloaded.runtime.server_statuses()
    );
    let names = reloaded.runtime.server_names();
    assert!(names.contains(&"mock".to_string()) && names.contains(&"extra".to_string()));
    assert_eq!(
        reloaded
            .runtime
            .server_statuses()
            .values()
            .filter(|status| status.connected)
            .count(),
        2
    );
}

// ===========================================================================
// 4. mcp_server_wait / tool_search ports
// ===========================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn wait_and_tool_search_ports_report_live_statuses() {
    let temp = tempfile::tempdir().expect("temp dir");
    let base = temp.path();
    let workspace = base.join("workspace");
    std::fs::create_dir_all(&workspace).expect("workspace dir");
    let paths = WitcodePaths::with_base_dir(base);
    let bin = mock_server_bin();
    let mock_log = base.join("ports-mock.log");
    write_user_config(
        &paths,
        json!({
            "mock": mock_server_config(&bin, &mock_log, &[]),
            "broken": {"command": "witcode-host-test-missing-mcp-server-binary"},
        }),
    );

    let mcp = host_mcp_runtime(&paths, base);
    let handle = mcp
        .ensure_workspace(&workspace)
        .await
        .expect("workspace runtime");
    assert!(
        wait_until(Duration::from_secs(20), || statuses_connected(
            &handle.runtime,
            "mock"
        ))
        .await,
        "mock server did not connect"
    );
    let context = ToolContext::new(&workspace, &workspace, "mcp-ports-session");

    let wait_port = HostMcpServerWaitPort::new(Arc::clone(&mcp), workspace.clone(), None);
    let report = wait_port
        .wait(Some(&["mock".to_string()]), 5_000, &context)
        .await
        .expect("wait port");
    assert_eq!(report["ready"], true, "report: {report}");
    assert_eq!(report["connected"], json!(["mock"]));
    assert_eq!(report["stillPending"], json!([]));

    let unknown = wait_port
        .wait(Some(&["not-configured".to_string()]), 100, &context)
        .await
        .expect("wait port unknown");
    assert_eq!(unknown["ready"], false);
    assert_eq!(unknown["unknown"], json!(["not-configured"]));

    // The broken server is started concurrently with the mock server; wait for
    // its spawn failure to be recorded before asserting on the search report.
    assert!(
        wait_until(Duration::from_secs(20), || statuses_have(
            &handle.runtime,
            "broken",
            "failed"
        ))
        .await,
        "broken server never reported failed: {:?}",
        handle.runtime.server_statuses()
    );

    let search_port = HostToolSearchPort::new(Arc::clone(&mcp), workspace.clone(), None);
    let selected = search_port
        .search("select:mcp__mock__echo", 5, &context)
        .await
        .expect("tool search select");
    assert_eq!(selected["matches"], json!(["mcp__mock__echo"]));
    assert!(selected["total_deferred_tools"].as_u64().unwrap_or(0) >= 13);
    let failed = selected["failed_mcp_servers"]
        .as_array()
        .expect("failed server list");
    assert!(
        failed
            .iter()
            .any(|entry| entry["name"] == "broken" && entry["error"].is_string()),
        "failed server not reported: {selected}"
    );

    let keyword = search_port
        .search("echo", 5, &context)
        .await
        .expect("tool search keyword");
    assert_eq!(keyword["matches"], json!(["mcp__mock__echo"]));
}

// ===========================================================================
// 5. witcode-agent channel + plugin-UI resource proxy over real MCP
// ===========================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn agent_channel_and_plugin_ui_read_real_mcp_data() {
    let temp = tempfile::tempdir().expect("temp dir");
    let base = temp.path();
    let workspace = base.join("workspace");
    std::fs::create_dir_all(&workspace).expect("workspace dir");
    let paths = WitcodePaths::with_base_dir(base);
    let bin = mock_server_bin();
    let log_path = base.join("channel.log");
    let mcp_server_name = "plugin:mock-plugin@inline:mock";
    write_workspace_config(
        &workspace,
        json!({mcp_server_name: mock_server_config(&bin, &log_path, &[])}),
    );
    // Plugin catalog entry declaring the mock server (required by the host
    // plugin-UI backend) plus a persisted session bound to this workspace.
    let plugin_root = base.join("plugins").join("mock-plugin");
    write_json(
        &plugin_root.join(".witcode-plugin").join("plugin.json"),
        &json!({
            "name": "mock-plugin",
            "version": "0.1.0",
            "description": "Mock MCP plugin used by mcp_host tests",
            "mcpServers": { "mock": mock_server_config(&bin, &log_path, &[]) }
        }),
    );
    write_json(
        &paths.cli_config_file(),
        &json!({ "plugins": { "dirs": [plugin_root.to_string_lossy()] } }),
    );
    let host = Arc::new(
        HostServices::with_options(
            HostOptions::new(paths.clone())
                .with_mcp_config_paths(McpConfigPaths::from_home(base, None)),
        )
        .expect("host services"),
    );
    let workspace_string = workspace.to_string_lossy().into_owned();
    host.session_service
        .create_session(&json!({
            "workspacePath": workspace_string,
            "sessionId": "mcp-session",
            "persistence": "immediate",
        }))
        .await
        .expect("seed persisted mcp-session");
    let service = WitCodeAgentService::with_options(
        WitCodeAgentServiceOptions::new(Arc::clone(&host))
            .with_plugin_ui_bridge(Arc::clone(&host.plugin_ui_bridge_service)),
    );
    let channel = WitCodeAgentChannel::new(service);

    // Real statuses: workspace server starts untrusted and never connects.
    let mut digest = None;
    let deadline = Instant::now() + Duration::from_secs(15);
    while Instant::now() < deadline {
        let statuses = wire_to_json(
            &call_agent(
                &channel,
                "listMcpServerStatuses",
                json!({"workspacePath": workspace_string}),
            )
            .await
            .expect("listMcpServerStatuses"),
        );
        let mock = &statuses["statuses"][mcp_server_name];
        assert_strict_mcp_status_snapshot(mock);
        if mock["status"].as_str() == Some("untrusted") {
            digest = mock["workspaceTrust"]["declarationDigest"]
                .as_str()
                .map(str::to_string);
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    let digest =
        digest.unwrap_or_else(|| panic!("workspace MCP server never reported untrusted status"));

    // 声明摘要变化：必须返回 workspace_mcp_declaration_changed，让 UI 重新读取声明。
    let changed = wire_to_json(
        &call_agent(
            &channel,
            "setWorkspaceMcpTrust",
            json!({
                "workspacePath": workspace_string,
                "serverName": mcp_server_name,
                "declarationDigest": "0".repeat(64),
                "trusted": true,
            }),
        )
        .await
        .expect("setWorkspaceMcpTrust stale digest"),
    );
    assert_eq!(changed["accepted"], false, "stale digest: {changed}");
    assert_eq!(
        changed["reasonCode"], "workspace_mcp_declaration_changed",
        "stale digest reason: {changed}"
    );

    // 不存在的服务器仍映射为 workspace_mcp_trust_unavailable。
    let unavailable = wire_to_json(
        &call_agent(
            &channel,
            "setWorkspaceMcpTrust",
            json!({
                "workspacePath": workspace_string,
                "serverName": "plugin:mock-plugin@inline:missing",
                "declarationDigest": "0".repeat(64),
                "trusted": true,
            }),
        )
        .await
        .expect("setWorkspaceMcpTrust unknown server"),
    );
    assert_eq!(
        unavailable["accepted"], false,
        "unknown server: {unavailable}"
    );
    assert_eq!(
        unavailable["reasonCode"], "workspace_mcp_trust_unavailable",
        "unknown server reason: {unavailable}"
    );

    let accepted = wire_to_json(
        &call_agent(
            &channel,
            "setWorkspaceMcpTrust",
            json!({
                "workspacePath": workspace_string,
                "serverName": mcp_server_name,
                "declarationDigest": digest,
                "trusted": true,
            }),
        )
        .await
        .expect("setWorkspaceMcpTrust"),
    );
    assert_eq!(accepted["accepted"], true, "trust: {accepted}");

    let mut connected = None;
    let deadline = Instant::now() + Duration::from_secs(20);
    while Instant::now() < deadline {
        let statuses = wire_to_json(
            &call_agent(
                &channel,
                "listMcpServerStatuses",
                json!({"workspacePath": workspace_string}),
            )
            .await
            .expect("listMcpServerStatuses"),
        );
        let mock = &statuses["statuses"][mcp_server_name];
        if mock["status"].as_str() == Some("connected") {
            connected = Some(mock.clone());
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    let connected = connected.expect("MCP server never connected after trust");
    assert_eq!(connected["toolCount"], 13);
    assert_strict_mcp_status_snapshot(&connected);
    assert!(connected.get("connected").is_none());
    assert!(connected.get("descriptor").is_none());

    // 注册 Plugin-UI MCP App 实例：桌面沙箱在 openInstance 时领取身份；这里直接调用
    // backend 的身份发放（sandbox 注册本身仍是 unavailable），验证 agent 侧登记表。
    let plugin_backend = HostMcpPluginUiBackend::new(Arc::clone(&host.mcp))
        .with_plugin_store(host.plugin_management_service.store())
        .with_session_authority(Arc::clone(&host.v4_runtime), host.paths.clone());
    let prepare = PluginUiPrepareSandboxParams {
        workspace_path: workspace_string.clone(),
        workspace_identity: None,
        session_id: "mcp-session".to_string(),
        plugin_id: "mock-plugin@inline".to_string(),
        server_name: mcp_server_name.to_string(),
        scope_id: "scope-1".to_string(),
        resource_uri: "mock://alpha/ui".to_string(),
        owner_web_contents_id: 7,
        csp: None,
        prefers_border: None,
    };
    let instance = plugin_backend
        .open_instance(&prepare)
        .await
        .expect("register plugin UI instance");
    let scope_params = json!({
        "workspacePath": workspace_string,
        "sessionId": "mcp-session",
        "pluginId": "mock-plugin@inline",
        "serverName": mcp_server_name,
        "instance": {
            "runtimeId": instance.runtime_id,
            "generation": instance.generation,
            "appIdentity": instance.app_identity,
            "token": instance.token,
        },
    });

    // 未登记 instance：fail closed。
    let mut unregistered = scope_params.clone();
    unregistered["instance"]["token"] = json!("unregistered-token");
    unregistered["uri"] = json!("mock://alpha/readme");
    let error = call_agent(&channel, "readMcpResourceForUi", unregistered)
        .await
        .expect_err("unregistered instance must be rejected");
    assert_error_code(&error, "mcp_ui_instance_not_registered");

    // 跨插件读取（pluginId 与 serverName 命名空间不匹配）：fail closed。
    let mut cross_plugin = scope_params.clone();
    cross_plugin["pluginId"] = json!("other-plugin");
    cross_plugin["uri"] = json!("mock://alpha/readme");
    let error = call_agent(&channel, "readMcpResourceForUi", cross_plugin)
        .await
        .expect_err("cross-plugin read must be rejected");
    assert_error_code(&error, "mcp_ui_server_forbidden");

    // 同插件 + 已登记 instance + allowlist 内 MIME：正常读取真实 MCP 资源。
    let mut read_params = scope_params.clone();
    read_params["uri"] = json!("mock://alpha/readme");
    let read = wire_to_json(
        &call_agent(&channel, "readMcpResourceForUi", read_params)
            .await
            .expect("readMcpResourceForUi"),
    );
    assert!(
        read["contents"][0]["text"]
            .as_str()
            .unwrap_or_default()
            .contains("hello from mock resource"),
        "read result: {read}"
    );

    let listed = wire_to_json(
        &call_agent(&channel, "listMcpResourcesForUi", scope_params.clone())
            .await
            .expect("listMcpResourcesForUi"),
    );
    let resources = listed["resources"].as_array().expect("resources");
    assert_eq!(resources.len(), 2);
    assert!(resources
        .iter()
        .any(|resource| resource["uri"] == "mock://alpha/readme"));

    let templates = wire_to_json(
        &call_agent(
            &channel,
            "listMcpResourceTemplatesForUi",
            scope_params.clone(),
        )
        .await
        .expect("listMcpResourceTemplatesForUi"),
    );
    assert_eq!(
        templates["resourceTemplates"][0]["uriTemplate"],
        "mock://alpha/{path}"
    );

    // MIME 白名单外：fail closed（不得把二进制/未知类型交给插件 UI）。
    let mut blocked = scope_params.clone();
    blocked["uri"] = json!("mock://alpha/blocked");
    let error = call_agent(&channel, "readMcpResourceForUi", blocked)
        .await
        .expect_err("disallowed MIME must be rejected");
    assert_error_code(&error, "mcp_ui_resource_mime_forbidden");

    // Sandbox preparation stays an explicit unavailable capability.
    let mut open_params = scope_params.clone();
    open_params
        .as_object_mut()
        .expect("scope params object")
        .remove("instance");
    open_params["scopeId"] = json!("scope-1");
    open_params["resourceUri"] = json!("mock://alpha/ui");
    open_params["ownerWebContentsId"] = json!(7);
    let error = call_agent(&channel, "openMcpUiInstance", open_params)
        .await
        .expect_err("openMcpUiInstance must stay unavailable");
    let rpc = error.as_rpc().expect("rpc error");
    assert!(
        matches!(&rpc.code, Some(Value::String(code)) if code == "unavailable"),
        "unexpected openMcpUiInstance error: {rpc:?}"
    );
}

// ===========================================================================
// 6. mcp/list mode "status": read-only, never creates/starts the runtime
// ===========================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn status_only_mode_never_starts_servers_and_returns_strict_snapshots() {
    let temp = tempfile::tempdir().expect("temp dir");
    let base = temp.path();
    let workspace = base.join("workspace");
    std::fs::create_dir_all(&workspace).expect("workspace dir");
    let paths = WitcodePaths::with_base_dir(base);
    let bin = mock_server_bin();
    let log_path = base.join("status-only.log");
    write_user_config(
        &paths,
        json!({"mock": mock_server_config(&bin, &log_path, &[])}),
    );

    let mcp = host_mcp_runtime(&paths, base);
    // 状态模式：只加载已保存配置计算初始快照，不创建 workspace runtime。
    let statuses = mcp
        .statuses_only_json(&workspace, None)
        .expect("status-only payload");
    let mock = &statuses["statuses"]["mock"];
    assert_eq!(mock["status"], "disconnected");
    assert_eq!(mock["transport"], "stdio");
    assert_eq!(mock["toolCount"], 0);
    assert!(mock["updatedAt"]
        .as_str()
        .is_some_and(|value| !value.is_empty()));
    assert_strict_mcp_status_snapshot(mock);

    // 给潜在的 start_all 足够时间暴露副作用：绝不能启动子进程。
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(
        !read_log(&log_path).contains("request initialize"),
        "status-only mode must never spawn/connect MCP servers"
    );

    // 再次 status-only 仍然不启动。
    let again = mcp
        .statuses_only_json(&workspace, None)
        .expect("status-only payload after wait");
    assert_eq!(again["statuses"]["mock"]["status"], "disconnected");
    assert!(!read_log(&log_path).contains("request initialize"));

    // connect 模式（默认）才会懒创建并启动 runtime。
    let handle = mcp
        .ensure_workspace(&workspace)
        .await
        .expect("workspace runtime");
    assert!(
        wait_until(Duration::from_secs(20), || statuses_connected(
            &handle.runtime,
            "mock"
        ))
        .await,
        "connect mode did not start the server"
    );
    assert!(read_log(&log_path).contains("request initialize"));
}

// ===========================================================================
// 7. Mid-turn connections: dynamic tool resolution through the same approval
// ===========================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mid_turn_mcp_tools_resolve_dynamically_through_approval() {
    let temp = tempfile::tempdir().expect("temp dir");
    let base = temp.path();
    let workspace = base.join("workspace");
    std::fs::create_dir_all(&workspace).expect("workspace dir");
    let paths = WitcodePaths::with_base_dir(base);
    let bin = mock_server_bin();
    let log_path = base.join("mid-turn.log");
    let gate_path = base.join("mid-turn.gate");
    let gate_arg = gate_path.to_string_lossy().into_owned();
    write_user_config(
        &paths,
        json!({
            "mock": mock_server_config(&bin, &log_path, &["--init-wait-for-file", &gate_arg]),
        }),
    );

    let mcp = host_mcp_runtime(&paths, base);
    let handle = mcp
        .ensure_workspace(&workspace)
        .await
        .expect("workspace runtime");
    // 模拟 turn 开始时的快照：此刻服务器仍在 initialize 握手中，注册表没有 MCP 工具。
    let deny_backend = Arc::new(
        ToolsBackend::with_broker(Arc::new(DenyPermissionBroker)).with_mcp_bridge(&handle.bridge),
    );
    let allow_backend =
        Arc::new(ToolsBackend::with_broker(Arc::new(AllowBroker)).with_mcp_bridge(&handle.bridge));
    assert!(deny_backend.registry.get("mcp__mock__echo").is_none());
    assert!(allow_backend.registry.get("mcp__mock__echo").is_none());

    // turn 内通过 wait 端口等待服务器连接（打开 initialize gate）。
    assert!(
        wait_until(Duration::from_secs(10), || read_log(&log_path)
            .contains("request initialize"))
        .await,
        "mock server never reached initialize"
    );
    std::fs::write(&gate_path, b"open").expect("open gate");
    let context = ToolContext::new(&workspace, &workspace, "mcp-dynamic-session");
    let wait_port = HostMcpServerWaitPort::new(Arc::clone(&mcp), workspace.clone(), None);
    let report = wait_port
        .wait(Some(&["mock".to_string()]), 10_000, &context)
        .await
        .expect("wait port");
    assert_eq!(report["ready"], true, "report: {report}");

    // 模型工具面实时合并：启动快照之后连接的 MCP 工具在下一步即可见。
    let contracts = allow_backend.tool_contracts();
    assert!(
        contracts
            .iter()
            .any(|contract| contract.name == "mcp__mock__echo"),
        "mid-turn MCP tool missing from model tool contracts"
    );

    // 未审批：动态工具仍被 broker 拒绝，且请求绝不会到达 MCP server。
    let denied = execute_via_agent_adapter(
        &deny_backend,
        &workspace,
        "mcp__mock__echo",
        json!({"text": "blocked"}),
    )
    .await;
    assert!(!denied.success, "deny broker must fail closed: {denied:?}");
    assert_eq!(
        denied.error.as_ref().map(|error| error.error_type.as_str()),
        Some("permission_denied")
    );
    assert!(
        !read_log(&log_path).contains("tools/call echo"),
        "denied mid-turn MCP call must not reach the server"
    );

    // 已审批：同一个动态工具走相同执行路径成功调用。
    let allowed = execute_via_agent_adapter(
        &allow_backend,
        &workspace,
        "mcp__mock__echo",
        json!({"text": "mid-turn"}),
    )
    .await;
    assert!(allowed.success, "allowed mid-turn call failed: {allowed:?}");
    assert!(
        wait_until(Duration::from_secs(5), || read_log(&log_path)
            .contains("tools/call echo"))
        .await,
        "mock server did not receive tools/call echo"
    );
}
