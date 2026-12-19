//! G7-2 host integration tests: `HostNodeReplPort` + `HostServices` wiring.
//!
//! Every test that exercises JavaScript runs real Node.js (resolved from
//! `WITCODE_NODE_BINARY` / `PATH`); nothing here mocks the JS engine.

#![allow(clippy::result_large_err)]

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use witcode_agent::types::CollaborationMode as AgentMode;
use witcode_host::agent::node_repl::resolve_node_binary;
use witcode_host::{HostOptions, HostServices, NodeReplOptions, WitcodePaths};
use witcode_tools::tool::handlers::{format_js_model_content, JsHandler};
use witcode_tools::{
    CancelToken, CoreErrorType, NodeReplPort, NodeReplRequest, ToolContext, ToolError, ToolHandler,
    ToolPorts,
};

fn node_bin() -> PathBuf {
    resolve_node_binary(None).expect("real Node.js is required for host node_repl tests")
}

fn host_dir(root: &Path, name: &str) -> PathBuf {
    let dir = root.join(name);
    std::fs::create_dir_all(&dir).expect("create host base dir");
    dir
}

fn build_services(base_dir: &Path, options: NodeReplOptions) -> HostServices {
    HostServices::with_options(
        HostOptions::new(WitcodePaths::with_base_dir(base_dir))
            .with_node_repl(options)
            .with_client_endpoint_origin("http://127.0.0.1:9"),
    )
    .expect("host services should start")
}

fn node_repl_options(runtime_dir: &Path) -> NodeReplOptions {
    NodeReplOptions {
        runtime_dir: Some(runtime_dir.to_path_buf()),
        ..NodeReplOptions::default()
    }
}

/// Builds `ToolPorts` exactly the way `run_turn` does from the runtime's
/// attached overrides, so the test observes real wiring rather than hand-built
/// ports.
fn tool_ports_from_overrides(services: &HostServices) -> ToolPorts {
    let mut ports = ToolPorts::default();
    if let Some(overrides) = services.agent.tool_port_overrides() {
        overrides.apply_to(&mut ports);
    }
    ports
}

fn context_for(workspace: &Path, session_id: &str, ports: ToolPorts) -> ToolContext {
    ToolContext::new(workspace, workspace, session_id).with_ports(ports)
}

async fn call_js(context: &ToolContext, input: Value) -> Result<Value, ToolError> {
    JsHandler.handle(input, context).await
}

fn pid_alive(node: &Path, pid: u32) -> bool {
    let script = "const pid=Number(process.argv[process.argv.length-1]); try { process.kill(pid,0); process.stdout.write('alive'); } catch { process.stdout.write('dead'); }";
    std::process::Command::new(node)
        .args(["-e", script, &pid.to_string()])
        .output()
        .map(|output| String::from_utf8_lossy(&output.stdout).contains("alive"))
        .unwrap_or(false)
}

async fn wait_pid_dead(node: &Path, pid: u32, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        if !pid_alive(node, pid) {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn disabled_or_unresolvable_node_fails_closed_without_attaching() {
    assert!(NodeReplOptions::default().enabled);

    let dir = tempfile::tempdir().expect("tempdir");
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let runtime_dir = dir.path().join("runtime");

    // Disabled via options.
    let disabled = build_services(
        &host_dir(dir.path(), "host-disabled"),
        NodeReplOptions {
            enabled: false,
            runtime_dir: Some(runtime_dir.clone()),
            ..NodeReplOptions::default()
        },
    );
    assert!(!disabled.node_repl_available());
    assert!(disabled.node_repl_manager().is_none());
    assert!(disabled.node_repl_port().is_none());
    assert!(disabled
        .agent
        .tool_port_overrides()
        .and_then(|overrides| overrides.node_repl.get())
        .is_none());
    assert!(disabled.agent.node_repl_lifecycle().is_none());

    let context = context_for(
        &workspace,
        "sess-disabled",
        tool_ports_from_overrides(&disabled),
    );
    assert!(context.ports.node_repl.is_none());
    let error = call_js(&context, json!({"code": "1 + 1", "title": "fail closed"}))
        .await
        .expect_err("disabled node_repl must fail closed");
    match error {
        ToolError::Core(core) => {
            assert_eq!(core.error_type, CoreErrorType::ConfigurationError);
            assert!(
                core.message.contains("no JS engine configured"),
                "unexpected message: {}",
                core.message
            );
        }
        other => panic!("expected configuration CoreError, got {other:?}"),
    }
    disabled.dispose_node_repl().await;

    // Enabled, but Node cannot be resolved from the configured override.
    let missing_node = dir.path().join("missing-node-binary");
    assert!(!missing_node.exists());
    let missing = build_services(
        &host_dir(dir.path(), "host-missing-node"),
        NodeReplOptions {
            enabled: true,
            node_binary: Some(missing_node),
            runtime_dir: Some(runtime_dir),
            ..NodeReplOptions::default()
        },
    );
    assert!(!missing.node_repl_available());
    assert!(missing.node_repl_port().is_none());
    assert!(missing
        .agent
        .tool_port_overrides()
        .and_then(|overrides| overrides.node_repl.get())
        .is_none());

    let context = context_for(
        &workspace,
        "sess-missing-node",
        tool_ports_from_overrides(&missing),
    );
    let error = call_js(&context, json!({"code": "1 + 1", "title": "fail closed"}))
        .await
        .expect_err("unresolvable Node must fail closed");
    match error {
        ToolError::Core(core) => {
            assert_eq!(core.error_type, CoreErrorType::ConfigurationError);
            assert!(
                core.message.contains("no JS engine configured"),
                "unexpected message: {}",
                core.message
            );
        }
        other => panic!("expected configuration CoreError, got {other:?}"),
    }
    missing.dispose_node_repl().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn js_handler_and_direct_port_run_real_node_and_preserve_state() {
    let dir = tempfile::tempdir().expect("tempdir");
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let runtime_dir = dir.path().join("runtime");

    let services = build_services(
        &host_dir(dir.path(), "host"),
        node_repl_options(&runtime_dir),
    );
    let port = services
        .node_repl_port()
        .expect("real Node.js in PATH is required for the host node_repl test")
        .clone();
    assert!(port.node_available());
    assert!(services.node_repl_available());
    assert!(services.node_repl_manager().is_some());
    assert!(services
        .agent
        .tool_port_overrides()
        .and_then(|overrides| overrides.node_repl.get())
        .is_some());
    assert!(services.agent.node_repl_lifecycle().is_some());

    let context = context_for(&workspace, "sess-js", tool_ports_from_overrides(&services));
    assert!(context.ports.node_repl.is_some());

    // Basic eval through the real `js` handler.
    let output = call_js(&context, json!({"code": "1 + 2", "title": "add"}))
        .await
        .expect("js should succeed");
    assert_eq!(output["result"], json!("3"));
    assert_eq!(output["logs"], json!(""));
    assert!(output.get("error").is_none());
    assert_eq!(format_js_model_content(&output), "=> 3");

    // console.log is captured in logs and rendered before `=> result`.
    let output = call_js(
        &context,
        json!({"code": "console.log('hi'); 6 * 7", "title": "log"}),
    )
    .await
    .expect("js with logs should succeed");
    assert_eq!(output["result"], json!("42"));
    let logs = output["logs"].as_str().expect("logs string");
    assert!(logs.contains("hi"), "logs: {logs:?}");
    let formatted = format_js_model_content(&output);
    assert!(formatted.contains("hi"), "formatted: {formatted:?}");
    assert!(formatted.ends_with("=> 42"), "formatted: {formatted:?}");

    // Persistent bindings across calls share one worker process.
    call_js(&context, json!({"code": "const a = 41", "title": "bind"}))
        .await
        .expect("binding declaration should succeed");
    let output = call_js(&context, json!({"code": "a + 1", "title": "use binding"}))
        .await
        .expect("bound identifier should resolve");
    assert_eq!(output["result"], json!("42"));

    // Direct `NodeReplPort` path (same adapter, trait object).
    let port_trait: std::sync::Arc<dyn NodeReplPort> = port.clone();
    let request = NodeReplRequest {
        code: "globalThis.b = 7; b * 3".to_owned(),
        timeout_ms: 5_000,
        title: Some("direct".to_owned()),
        working_directory: workspace.clone(),
    };
    let direct = port_trait
        .execute(request, &context)
        .await
        .expect("direct port execute");
    assert_eq!(direct["result"], json!("21"));

    // Worker PID stays stable across calls in one session.
    let pid = port.worker_pid("sess-js").expect("worker pid after eval");
    let output = call_js(&context, json!({"code": "process.pid", "title": "pid"}))
        .await
        .expect("process.pid should evaluate");
    assert_eq!(output["result"], json!(pid.to_string()));
    assert_eq!(port.worker_pid("sess-js"), Some(pid));

    services.dispose_node_repl().await;
    assert_eq!(port.active_worker_count(), 0);
    assert!(wait_pid_dead(&node_bin(), pid, Duration::from_secs(3)).await);
    // Dispose is idempotent.
    services.dispose_node_repl().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn release_sessions_under_disposes_session_worker() {
    let dir = tempfile::tempdir().expect("tempdir");
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let runtime_dir = dir.path().join("runtime");

    let node = node_bin();
    let services = build_services(
        &host_dir(dir.path(), "host"),
        node_repl_options(&runtime_dir),
    );
    let port = services
        .node_repl_port()
        .expect("real Node.js in PATH is required for the host node_repl test")
        .clone();
    let session_id = "sess-release";

    services
        .agent
        .open_session(workspace.clone(), None, session_id, AgentMode::Build)
        .await
        .expect("open session");

    let context = context_for(&workspace, session_id, tool_ports_from_overrides(&services));
    let output = call_js(&context, json!({"code": "process.pid", "title": "pid"}))
        .await
        .expect("js should succeed");
    let pid: u32 = output["result"]
        .as_str()
        .expect("pid string")
        .parse()
        .expect("numeric pid");
    assert_eq!(port.worker_pid(session_id), Some(pid));
    assert!(pid_alive(&node, pid), "worker {pid} should be alive");

    let directory = workspace.to_string_lossy().to_string();
    let (released, busy) = services.agent.release_sessions_under(&directory);
    assert_eq!(released, vec![session_id.to_owned()]);
    assert!(busy.is_empty(), "unexpected busy sessions: {busy:?}");

    assert!(
        wait_pid_dead(&node, pid, Duration::from_secs(5)).await,
        "released session worker {pid} was not disposed"
    );
    assert_eq!(port.worker_pid(session_id), None);

    // The next call in the same session id builds a fresh worker with a new pid.
    let output = call_js(&context, json!({"code": "process.pid", "title": "new pid"}))
        .await
        .expect("js after release should succeed");
    let new_pid: u32 = output["result"]
        .as_str()
        .expect("pid string")
        .parse()
        .expect("numeric pid");
    assert_ne!(new_pid, pid, "released worker must be replaced");
    assert!(pid_alive(&node, new_pid));

    // HostServices-level per-session dispose is idempotent and kills the worker.
    services.dispose_node_repl_session(session_id).await;
    services.dispose_node_repl_session(session_id).await;
    assert!(
        wait_pid_dead(&node, new_pid, Duration::from_secs(5)).await,
        "worker {new_pid} was not disposed by dispose_node_repl_session"
    );
    services.dispose_node_repl().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn timeout_maps_to_timeout_error_with_kernel_reset_and_recovers() {
    let dir = tempfile::tempdir().expect("tempdir");
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let runtime_dir = dir.path().join("runtime");

    let services = build_services(
        &host_dir(dir.path(), "host"),
        node_repl_options(&runtime_dir),
    );
    assert!(
        services.node_repl_port().is_some(),
        "real Node.js in PATH is required for the host node_repl test"
    );
    let context = context_for(
        &workspace,
        "sess-timeout",
        tool_ports_from_overrides(&services),
    );

    call_js(
        &context,
        json!({"code": "const doomed = 1", "title": "bind"}),
    )
    .await
    .expect("binding declaration should succeed");

    let started = Instant::now();
    let output = call_js(
        &context,
        json!({
            "code": "await new Promise(r => setTimeout(r, 60_000))",
            "title": "sleep past timeout",
            "timeout_ms": 100
        }),
    )
    .await
    .expect("a JS timeout is a completed tool result, not a transport error");
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "timeout took too long: {:?}",
        started.elapsed()
    );
    assert!(output.get("result").is_none(), "output: {output}");
    let error = output.get("error").expect("timeout error payload");
    assert_eq!(error["name"], json!("TimeoutError"));
    let message = error["message"].as_str().expect("error message");
    assert!(
        message.contains("kernel reset"),
        "timeout message must mention kernel reset: {message}"
    );
    let formatted = format_js_model_content(&output);
    assert!(formatted.starts_with("TimeoutError:"), "{formatted}");
    assert!(formatted.contains("kernel reset"), "{formatted}");

    // The kernel was reset: the earlier binding is gone and the session recovers.
    let after = call_js(
        &context,
        json!({"code": "typeof doomed", "title": "after reset"}),
    )
    .await
    .expect("eval after timeout should succeed");
    assert_eq!(after["result"], json!("undefined"));
    let alive = call_js(&context, json!({"code": "1 + 1", "title": "recovered"}))
        .await
        .expect("eval after timeout should succeed");
    assert_eq!(alive["result"], json!("2"));

    services.dispose_node_repl().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancellation_maps_to_tool_cancelled_error_and_kills_worker() {
    let dir = tempfile::tempdir().expect("tempdir");
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let runtime_dir = dir.path().join("runtime");

    let node = node_bin();
    let services = build_services(
        &host_dir(dir.path(), "host"),
        node_repl_options(&runtime_dir),
    );
    let port = services
        .node_repl_port()
        .expect("real Node.js in PATH is required for the host node_repl test")
        .clone();
    let session_id = "sess-cancel";

    let cancel = CancelToken::new();
    let cancel_for_task = cancel.clone();
    let ports = tool_ports_from_overrides(&services);
    let workspace_for_task = workspace.clone();
    let task = tokio::spawn(async move {
        let context = ToolContext::new(workspace_for_task.clone(), workspace_for_task, session_id)
            .with_ports(ports)
            .with_cancel(cancel_for_task);
        call_js(
            &context,
            json!({
                "code": "await new Promise(r => setTimeout(r, 60_000))",
                "title": "cancelled eval",
                "timeout_ms": 60_000
            }),
        )
        .await
    });

    // Wait for the worker to spawn and enter the pending eval.
    let deadline = Instant::now() + Duration::from_secs(5);
    let pid = loop {
        if let Some(pid) = port.worker_pid(session_id) {
            break pid;
        }
        assert!(
            Instant::now() < deadline,
            "worker did not start for cancellation test"
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    };
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert!(pid_alive(&node, pid), "worker {pid} should be running");

    cancel.cancel();
    let outcome = tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .expect("cancellation should settle promptly")
        .expect("cancel task should not panic");
    match outcome {
        Err(ToolError::Core(error)) => {
            assert_eq!(error.error_type, CoreErrorType::ToolCancelled);
            assert_eq!(error.message, "JavaScript execution was cancelled");
        }
        other => panic!("expected cancelled CoreError, got {other:?}"),
    }
    assert!(
        wait_pid_dead(&node, pid, Duration::from_secs(5)).await,
        "cancelled worker {pid} is still alive"
    );

    // Next call on the same session gets a fresh worker and succeeds.
    let context = context_for(&workspace, session_id, tool_ports_from_overrides(&services));
    let output = call_js(&context, json!({"code": "1 + 1", "title": "after cancel"}))
        .await
        .expect("js after cancellation should succeed");
    assert_eq!(output["result"], json!("2"));
    let new_pid = port
        .worker_pid(session_id)
        .expect("fresh worker pid after cancel");
    assert_ne!(new_pid, pid);

    services.dispose_node_repl().await;
}
