mod common;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::{Duration, Instant};

use common::TempDir;
use serde_json::Value as Json;
use witcode_extension_supervisor::repl::{
    NodeReplCancel, NodeReplConfig, NodeReplError, NodeReplManager, ReplOutput, ReplRequest,
    IMAGES_TRUNCATION_NOTE, LOGS_TRUNCATION_MARKER, MAX_TIMEOUT_MS, OUTPUT_TRUNCATION_MARKER,
    RESPONSE_META_TRUNCATION_NOTE,
};
use witcode_extension_supervisor::{resolve_node_binary, NetworkSettings};

fn node_bin() -> PathBuf {
    resolve_node_binary(None).expect("real Node.js is required for supervisor repl tests")
}

fn manager_config(node: &Path, temp: &TempDir) -> NodeReplConfig {
    NodeReplConfig {
        node_binary: Some(node.to_path_buf()),
        runtime_dir: Some(temp.join("runtime")),
        ..NodeReplConfig::default()
    }
}

fn new_manager(node: &Path, temp: &TempDir) -> Arc<NodeReplManager> {
    NodeReplManager::new(manager_config(node, temp))
}

async fn eval(manager: &NodeReplManager, session: &str, dir: &Path, code: &str) -> ReplOutput {
    manager
        .execute(
            session,
            ReplRequest::new(code, 10_000, dir),
            NodeReplCancel::new(),
        )
        .await
        .expect("execute should not fail with a transport error")
}

async fn eval_result(manager: &NodeReplManager, session: &str, dir: &Path, code: &str) -> String {
    let output = eval(manager, session, dir, code).await;
    assert!(
        output.error.is_none(),
        "unexpected error: {:?} (logs: {:?})",
        output.error,
        output.logs
    );
    output.result.unwrap_or_default()
}

async fn eval_pid(manager: &NodeReplManager, session: &str, dir: &Path) -> u32 {
    eval_result(manager, session, dir, "process.pid")
        .await
        .parse::<u32>()
        .expect("process.pid should be an integer")
}

async fn pid_alive(node: &Path, pid: u32) -> bool {
    let script = "const pid=Number(process.argv[process.argv.length-1]); try { process.kill(pid,0); process.stdout.write('alive'); } catch { process.stdout.write('dead'); }";
    let output = tokio::process::Command::new(node)
        .args(["-e", script])
        .arg(pid.to_string())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output()
        .await;
    match output {
        Ok(output) => String::from_utf8_lossy(&output.stdout).contains("alive"),
        Err(_) => false,
    }
}

async fn wait_pid_dead(node: &Path, pid: u32, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        if !pid_alive(node, pid).await {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

fn worker_scripts(dir: &Path) -> Vec<PathBuf> {
    match fs::read_dir(dir) {
        Ok(entries) => entries
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| path.extension().and_then(|ext| ext.to_str()) == Some("mjs"))
            .collect(),
        Err(_) => Vec::new(),
    }
}

async fn wait_until<F: FnMut() -> bool>(mut condition: F, timeout: Duration) -> bool {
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

fn js_string_literal(path: &Path) -> String {
    let normalized = path.to_string_lossy().replace('\\', "/");
    serde_json::to_string(&normalized).expect("encode path literal")
}

/// Long-lived Node process used to probe PID liveness without spawning a new
/// process per check (a freshly spawned probe could reuse the just-freed PID
/// on Windows and report a false "alive").
struct PidProbe {
    child: tokio::process::Child,
    stdin: tokio::process::ChildStdin,
    stdout: tokio::io::BufReader<tokio::process::ChildStdout>,
}

impl PidProbe {
    async fn start(node: &Path) -> Self {
        const SCRIPT: &str = r#"const readline = require('node:readline');
const rl = readline.createInterface({ input: process.stdin, crlfDelay: Infinity });
rl.on('line', (line) => {
  const pid = Number(line.trim());
  let alive = false;
  try { process.kill(pid, 0); alive = true; } catch {}
  process.stdout.write(alive ? 'alive\n' : 'dead\n');
});
"#;
        let mut child = tokio::process::Command::new(node)
            .args(["-e", SCRIPT])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn pid probe");
        let stdin = child.stdin.take().expect("probe stdin");
        let stdout = tokio::io::BufReader::new(child.stdout.take().expect("probe stdout"));
        Self {
            child,
            stdin,
            stdout,
        }
    }

    async fn is_alive(&mut self, pid: u32) -> bool {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
        self.stdin
            .write_all(format!("{pid}\n").as_bytes())
            .await
            .expect("write probe");
        self.stdin.flush().await.expect("flush probe");
        let mut line = String::new();
        self.stdout.read_line(&mut line).await.expect("read probe");
        line.trim() == "alive"
    }

    async fn shutdown(mut self) {
        let _ = self.child.kill().await;
        let _ = self.child.wait().await;
    }
}

fn canonical(path: &Path) -> PathBuf {
    let raw = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let text = raw.to_string_lossy();
    if let Some(rest) = text.strip_prefix(r"\\?\") {
        PathBuf::from(rest)
    } else {
        raw
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn eval_logs_and_simple_errors() {
    let temp = TempDir::new("repl-basic");
    let node = node_bin();
    let manager = new_manager(&node, &temp);
    assert!(manager.node_available());
    let dir = temp.path();

    let output = eval(&manager, "basic", dir, "1 + 2").await;
    assert_eq!(output.result.as_deref(), Some("3"));
    assert_eq!(output.logs, "");
    assert!(output.error.is_none());

    // `title` is metadata only and does not affect evaluation.
    let titled = manager
        .execute(
            "basic",
            ReplRequest::new("1 + 3", 10_000, dir).with_title("add"),
            NodeReplCancel::new(),
        )
        .await
        .expect("titled execute");
    assert_eq!(titled.result.as_deref(), Some("4"));

    let output = eval(&manager, "basic", dir, r#"console.log("hi")"#).await;
    assert!(output.logs.contains("hi"), "logs: {:?}", output.logs);
    assert!(output.error.is_none());
    assert!(output.result.is_none());

    // Main-realm stdout writes are routed to logs instead of corrupting JSON-RPC.
    let output = eval(
        &manager,
        "basic",
        dir,
        "process.stdout.write('from-stdout\\n'); 2 + 2",
    )
    .await;
    assert_eq!(output.result.as_deref(), Some("4"));
    assert!(
        output.logs.contains("from-stdout"),
        "logs: {:?}",
        output.logs
    );
    assert!(output.error.is_none());

    manager.dispose_all().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn state_persists_across_calls_and_redeclaration_is_syntax_error() {
    let temp = TempDir::new("repl-state");
    let node = node_bin();
    let manager = new_manager(&node, &temp);
    let dir = temp.path();

    let output = eval(&manager, "state", dir, "const a = 10").await;
    assert!(output.error.is_none(), "{:?}", output.error);
    assert_eq!(eval_result(&manager, "state", dir, "a + 5").await, "15");

    let output = eval(&manager, "state", dir, "globalThis.b = 2").await;
    assert!(output.error.is_none(), "{:?}", output.error);
    assert_eq!(eval_result(&manager, "state", dir, "b + 1").await, "3");

    let output = eval(&manager, "state", dir, "function f() { return 4; }").await;
    assert!(output.error.is_none(), "{:?}", output.error);
    assert_eq!(eval_result(&manager, "state", dir, "f()").await, "4");

    let output = eval(&manager, "state", dir, "await Promise.resolve(7)").await;
    assert!(output.error.is_none(), "{:?}", output.error);
    assert_eq!(output.result.as_deref(), Some("7"));

    // Redeclaring a lexical binding is a SyntaxError and must not clear state.
    let output = eval(&manager, "state", dir, "const a = 1").await;
    let error = output.error.expect("redeclaration error");
    assert_eq!(error.name, "SyntaxError");
    assert!(
        error.message.contains("already been declared"),
        "message: {}",
        error.message
    );
    assert_eq!(eval_result(&manager, "state", dir, "a").await, "10");

    // Top-level await that also declares a binding uses the async fallback and
    // copies the declaration to the persistent global.
    let output = eval(
        &manager,
        "state",
        dir,
        "await Promise.resolve(); const later = 21;",
    )
    .await;
    assert!(output.error.is_none(), "{:?}", output.error);
    assert_eq!(eval_result(&manager, "state", dir, "later + 1").await, "22");

    manager.dispose_all().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn error_shapes_for_throw_syntax_and_rejection() {
    let temp = TempDir::new("repl-errors");
    let node = node_bin();
    let manager = new_manager(&node, &temp);
    let dir = temp.path();

    let output = eval(&manager, "errors", dir, r#"throw new TypeError("boom")"#).await;
    let error = output.error.expect("type error");
    assert_eq!(error.name, "TypeError");
    assert!(error.message.contains("boom"), "message: {}", error.message);
    assert!(
        error
            .stack
            .as_deref()
            .map(|s| !s.is_empty())
            .unwrap_or(false),
        "stack should be present"
    );
    assert_eq!(eval_result(&manager, "errors", dir, "1 + 1").await, "2");

    let output = eval(&manager, "errors", dir, "let =").await;
    let error = output.error.expect("syntax error");
    assert_eq!(error.name, "SyntaxError");
    assert!(!error.message.is_empty());

    let output = eval(&manager, "errors", dir, r#"Promise.reject("x")"#).await;
    let error = output.error.expect("rejection error");
    assert!(error.message.contains('x'), "message: {}", error.message);
    assert_eq!(eval_result(&manager, "errors", dir, "3 + 3").await, "6");

    let output = eval(
        &manager,
        "errors",
        dir,
        r#"Promise.reject(new Error("bad"))"#,
    )
    .await;
    let error = output.error.expect("error rejection");
    assert_eq!(error.name, "Error");
    assert!(error.message.contains("bad"), "message: {}", error.message);

    manager.dispose_all().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn timeouts_reset_kernel_for_sync_and_async_hangs() {
    let temp = TempDir::new("repl-timeout");
    let node = node_bin();
    let manager = new_manager(&node, &temp);
    let dir = temp.path();

    let output = eval(&manager, "timeout", dir, "const marker = 99").await;
    assert!(output.error.is_none(), "{:?}", output.error);

    let started = Instant::now();
    let output = manager
        .execute(
            "timeout",
            ReplRequest::new("while (true) {}", 200, dir),
            NodeReplCancel::new(),
        )
        .await
        .expect("sync timeout returns a structured output");
    assert!(
        started.elapsed() < Duration::from_millis(3000),
        "sync timeout took {:?}",
        started.elapsed()
    );
    let error = output.error.expect("sync timeout error");
    assert_eq!(error.name, "TimeoutError");
    assert!(
        error.message.contains("kernel reset"),
        "message: {}",
        error.message
    );
    assert!(output.kernel_reset);
    assert_eq!(
        eval_result(&manager, "timeout", dir, "typeof marker").await,
        "undefined"
    );

    let started = Instant::now();
    let output = manager
        .execute(
            "timeout",
            ReplRequest::new("await new Promise(() => {})", 200, dir),
            NodeReplCancel::new(),
        )
        .await
        .expect("async timeout returns a structured output");
    assert!(
        started.elapsed() < Duration::from_millis(3000),
        "async timeout took {:?}",
        started.elapsed()
    );
    let error = output.error.expect("async timeout error");
    assert_eq!(error.name, "TimeoutError");
    assert!(
        error.message.contains("kernel reset"),
        "message: {}",
        error.message
    );
    assert!(output.kernel_reset);
    assert_eq!(eval_result(&manager, "timeout", dir, "2 + 2").await, "4");

    manager.dispose_all().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn watchdog_kills_blocked_worker_and_rebuilds() {
    let temp = TempDir::new("repl-watchdog");
    let node = node_bin();
    let config = NodeReplConfig {
        eval_timeout_grace_ms: 200,
        ..manager_config(&node, &temp)
    };
    let manager = NodeReplManager::new(config);
    let dir = temp.path();

    let pid_before = eval_pid(&manager, "watchdog", dir).await;
    let output = eval(&manager, "watchdog", dir, "const marker = 1").await;
    assert!(output.error.is_none(), "{:?}", output.error);

    // `await` yields to the microtask queue and then blocks the event loop, so
    // the worker's own timers cannot fire; only the Rust watchdog can stop it.
    let started = Instant::now();
    let output = manager
        .execute(
            "watchdog",
            ReplRequest::new("await Promise.resolve(); while (true) {}", 100, dir),
            NodeReplCancel::new(),
        )
        .await
        .expect("watchdog timeout returns a structured output");
    assert!(
        started.elapsed() < Duration::from_millis(2500),
        "watchdog timeout took {:?}",
        started.elapsed()
    );
    let error = output.error.expect("watchdog timeout error");
    assert_eq!(error.name, "TimeoutError");
    assert!(
        error.message.contains("kernel reset"),
        "message: {}",
        error.message
    );
    assert!(output.kernel_reset);

    let pid_after = eval_pid(&manager, "watchdog", dir).await;
    assert_ne!(pid_before, pid_after, "watchdog must rebuild the worker");
    assert_eq!(
        eval_result(&manager, "watchdog", dir, "typeof marker").await,
        "undefined"
    );

    manager.dispose_all().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancel_and_dropped_future_kill_worker() {
    let temp = TempDir::new("repl-cancel");
    let node = node_bin();
    let manager = new_manager(&node, &temp);
    let dir = temp.path().to_path_buf();

    let pid1 = eval_pid(&manager, "cancel", &dir).await;
    let output = eval(&manager, "cancel", &dir, "const keep = 1").await;
    assert!(output.error.is_none(), "{:?}", output.error);

    // Cooperative cancellation while an async evaluation is pending.
    let cancel = NodeReplCancel::new();
    let cancel_trigger = cancel.clone();
    let manager_clone = Arc::clone(&manager);
    let dir_clone = dir.clone();
    let task = tokio::spawn(async move {
        manager_clone
            .execute(
                "cancel",
                ReplRequest::new("await new Promise(() => {})", 10_000, dir_clone),
                cancel,
            )
            .await
    });
    tokio::time::sleep(Duration::from_millis(250)).await;
    cancel_trigger.cancel();
    let joined = tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .expect("cancel task timed out")
        .expect("cancel task panicked");
    assert!(
        matches!(joined, Err(NodeReplError::Cancelled)),
        "unexpected cancel result: {joined:?}"
    );
    assert!(
        wait_pid_dead(&node, pid1, Duration::from_secs(3)).await,
        "cancelled worker {pid1} is still alive"
    );
    let pid2 = eval_pid(&manager, "cancel", &dir).await;
    assert_ne!(pid1, pid2);
    assert_eq!(
        eval_result(&manager, "cancel", &dir, "typeof keep").await,
        "undefined"
    );

    // Dropping a pending execute future (executor timeout) must kill the worker.
    {
        let manager_drop = Arc::clone(&manager);
        let dir_drop = dir.clone();
        let future = manager_drop.execute(
            "cancel",
            ReplRequest::new("await new Promise(() => {})", 10_000, dir_drop),
            NodeReplCancel::new(),
        );
        let timed = tokio::time::timeout(Duration::from_millis(250), future).await;
        assert!(timed.is_err(), "execute future should still be pending");
    }
    assert!(
        wait_pid_dead(&node, pid2, Duration::from_secs(3)).await,
        "worker {pid2} survived a dropped execute future"
    );
    let pid3 = eval_pid(&manager, "cancel", &dir).await;
    assert_ne!(pid2, pid3);
    assert_eq!(
        eval_result(&manager, "cancel", &dir, "typeof keep").await,
        "undefined"
    );

    manager.dispose_all().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn output_limits_truncate_logs_results_images_and_meta() {
    let temp = TempDir::new("repl-limits");
    let node = node_bin();
    let config = NodeReplConfig {
        logs_max_bytes: 4096,
        result_max_bytes: 4096,
        images_max_bytes: 1000,
        max_images: 2,
        ..manager_config(&node, &temp)
    };
    let manager = NodeReplManager::new(config);
    let dir = temp.path();

    let output = eval(&manager, "limits", dir, r#"console.log("x".repeat(20000))"#).await;
    assert!(output.error.is_none(), "{:?}", output.error);
    assert!(
        output.logs.ends_with("[logs truncated]"),
        "tail: {:?}",
        &output.logs[output.logs.len().saturating_sub(40)..]
    );
    assert!(
        output.logs.len() <= 4096 + LOGS_TRUNCATION_MARKER.len() + 2,
        "logs len {}",
        output.logs.len()
    );

    let output = eval(&manager, "limits", dir, r#""y".repeat(20000)"#).await;
    let result = output.result.expect("truncated result");
    assert!(result.ends_with("[output truncated]"));
    assert!(
        result.len() <= 4096 + OUTPUT_TRUNCATION_MARKER.len() + 2,
        "result len {}",
        result.len()
    );

    let output = eval(
        &manager,
        "limits",
        dir,
        r#"nodeRepl.emitImage("A".repeat(400), "image/png"); nodeRepl.emitImage("B".repeat(400), "image/png"); nodeRepl.emitImage("C".repeat(400), "image/png"); nodeRepl.emitImage("D".repeat(400), "image/png"); "done""#,
    )
    .await;
    assert!(output.error.is_none(), "{:?}", output.error);
    assert_eq!(output.result.as_deref(), Some("done"));
    assert_eq!(output.images.len(), 2);
    assert_eq!(output.images[0].mime_type, "image/png");
    assert_eq!(output.images[0].base64.len(), 400);
    assert!(
        output.logs.contains("[images truncated]"),
        "logs: {:?}",
        output.logs
    );

    let output = eval(
        &manager,
        "limits",
        dir,
        r#"nodeRepl.setResponseMeta({ big: "z".repeat(200000) }); 1"#,
    )
    .await;
    assert!(output.response_meta.is_none());
    assert!(
        output.logs.contains("[responseMeta truncated]"),
        "logs: {:?}",
        output.logs
    );

    // Default limits: 64 KiB for logs and results.
    let default_manager = new_manager(&node, &temp);
    let output = eval(
        &default_manager,
        "defaults",
        dir,
        r#"console.log("x".repeat(200000))"#,
    )
    .await;
    assert!(output.logs.ends_with("[logs truncated]"));
    assert!(
        output.logs.len() <= 64 * 1024 + LOGS_TRUNCATION_MARKER.len() + 2,
        "default logs len {}",
        output.logs.len()
    );
    assert!(output.logs.len() >= 64 * 1024 - 4);
    let output = eval(&default_manager, "defaults", dir, r#""y".repeat(200000)"#).await;
    let result = output.result.expect("default truncated result");
    assert!(result.ends_with("[output truncated]"));
    assert!(result.len() <= 64 * 1024 + OUTPUT_TRUNCATION_MARKER.len() + 2);
    assert!(result.len() >= 64 * 1024 - 4);

    manager.dispose_all().await;
    default_manager.dispose_all().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn session_reuse_isolation_dispose_all_and_limits() {
    let temp = TempDir::new("repl-lifecycle");
    let node = node_bin();
    let manager = new_manager(&node, &temp);
    let dir = temp.path();

    let pid_a = eval_pid(&manager, "session-a", dir).await;
    assert_eq!(pid_a, eval_pid(&manager, "session-a", dir).await);
    let pid_b = eval_pid(&manager, "session-b", dir).await;
    assert_ne!(pid_a, pid_b);

    let output = eval(&manager, "session-a", dir, "const secret = 1").await;
    assert!(output.error.is_none(), "{:?}", output.error);
    assert_eq!(
        eval_result(&manager, "session-b", dir, "typeof secret").await,
        "undefined"
    );

    manager.dispose_session("session-a").await;
    assert!(
        wait_pid_dead(&node, pid_a, Duration::from_secs(3)).await,
        "disposed worker {pid_a} is still alive"
    );
    assert_eq!(eval_pid(&manager, "session-b", dir).await, pid_b);
    let pid_a2 = eval_pid(&manager, "session-a", dir).await;
    assert_ne!(pid_a, pid_a2);
    assert_eq!(
        eval_result(&manager, "session-a", dir, "typeof secret").await,
        "undefined"
    );
    // Idempotent dispose.
    manager.dispose_session("session-a").await;
    assert!(wait_pid_dead(&node, pid_a2, Duration::from_secs(3)).await);

    let pid_c = eval_pid(&manager, "session-b", dir).await; // existing worker pid_b
    let pid_d = eval_pid(&manager, "session-c", dir).await;
    assert_ne!(pid_c, pid_d);
    manager.dispose_all().await;
    assert!(wait_pid_dead(&node, pid_c, Duration::from_secs(3)).await);
    assert!(wait_pid_dead(&node, pid_d, Duration::from_secs(3)).await);
    assert_eq!(manager.active_worker_count(), 0);
    assert_eq!(manager.session_count(), 0);

    // Worker limit enforcement.
    let limited_temp = TempDir::new("repl-limit");
    let limited_config = NodeReplConfig {
        max_workers: 1,
        ..manager_config(&node, &limited_temp)
    };
    let limited = NodeReplManager::new(limited_config);
    let limited_dir = limited_temp.path();
    let _ = eval_pid(&limited, "limit-a", limited_dir).await;
    let error = limited
        .execute(
            "limit-b",
            ReplRequest::new("1 + 1", 10_000, limited_dir),
            NodeReplCancel::new(),
        )
        .await
        .expect_err("second worker should hit the limit");
    assert!(matches!(error, NodeReplError::LimitExceeded), "{error:?}");
    limited.dispose_session("limit-a").await;
    assert_eq!(
        eval_result(&limited, "limit-b", limited_dir, "1 + 1").await,
        "2"
    );
    limited.dispose_all().await;
    manager.dispose_all().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn process_exit_is_reported_and_next_call_rebuilds() {
    let temp = TempDir::new("repl-exit");
    let node = node_bin();
    let manager = new_manager(&node, &temp);
    let dir = temp.path();

    let pid_before = eval_pid(&manager, "exit", dir).await;
    let output = eval(&manager, "exit", dir, "const saved = 5").await;
    assert!(output.error.is_none(), "{:?}", output.error);

    let output = eval(&manager, "exit", dir, "process.exit(1)").await;
    let error = output.error.expect("process exit error");
    assert_eq!(error.name, "Error");
    assert!(
        error.message.contains("kernel reset"),
        "message: {}",
        error.message
    );
    assert!(
        error.message.contains("code=1"),
        "message: {}",
        error.message
    );
    assert!(output.kernel_reset);

    let pid_after = eval_pid(&manager, "exit", dir).await;
    assert_ne!(pid_before, pid_after);
    assert_eq!(
        eval_result(&manager, "exit", dir, "typeof saved").await,
        "undefined"
    );

    manager.dispose_all().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn idle_timeout_reaps_worker_and_drop_kills_worker() {
    let temp = TempDir::new("repl-idle");
    let node = node_bin();
    let config = NodeReplConfig {
        idle_timeout: Some(Duration::from_millis(80)),
        ..manager_config(&node, &temp)
    };
    let manager = NodeReplManager::new(config);
    let dir = temp.path();

    let pid1 = eval_pid(&manager, "idle", dir).await;
    assert!(
        wait_pid_dead(&node, pid1, Duration::from_secs(3)).await,
        "idle worker {pid1} was not reaped"
    );
    assert_eq!(manager.active_worker_count(), 0);
    let pid2 = eval_pid(&manager, "idle", dir).await;
    assert_ne!(pid1, pid2);
    manager.dispose_all().await;

    // Manager drop synchronously kills live workers as a last-resort guard.
    let drop_temp = TempDir::new("repl-drop");
    let drop_manager = new_manager(&node, &drop_temp);
    let pid3 = eval_pid(&drop_manager, "drop", drop_temp.path()).await;
    drop(drop_manager);
    assert!(
        wait_pid_dead(&node, pid3, Duration::from_secs(3)).await,
        "worker {pid3} survived manager drop"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn working_directory_require_and_import_module() {
    let temp = TempDir::new("repl-wd");
    let node = node_bin();
    let manager = new_manager(&node, &temp);
    let work = temp.join("work");
    fs::create_dir_all(&work).expect("create work dir");
    fs::write(work.join("m.cjs"), "module.exports = { value: 42 };\n").expect("write cjs");
    fs::write(work.join("m.mjs"), "export const value = 43;\n").expect("write mjs");

    assert_eq!(
        eval_result(&manager, "wd", &work, r#"require("./m.cjs").value"#).await,
        "42"
    );
    assert_eq!(
        eval_result(
            &manager,
            "wd",
            &work,
            r#"(await importModule("./m.mjs")).value"#
        )
        .await,
        "43"
    );
    let cwd = eval_result(&manager, "wd", &work, "nodeRepl.cwd").await;
    assert_eq!(
        canonical(Path::new(&cwd)).to_string_lossy().to_lowercase(),
        canonical(&work).to_string_lossy().to_lowercase(),
        "nodeRepl.cwd = {cwd}"
    );

    let work2 = temp.join("work2");
    fs::create_dir_all(&work2).expect("create work2 dir");
    fs::write(work2.join("m2.cjs"), "module.exports = 'second';\n").expect("write m2");
    assert_eq!(
        eval_result(&manager, "wd", &work2, r#"require("./m2.cjs")"#).await,
        "second"
    );
    let cwd2 = eval_result(&manager, "wd", &work2, "nodeRepl.cwd").await;
    assert_eq!(
        canonical(Path::new(&cwd2)).to_string_lossy().to_lowercase(),
        canonical(&work2).to_string_lossy().to_lowercase(),
        "nodeRepl.cwd = {cwd2}"
    );

    let missing = temp.join("missing-dir");
    let error = manager
        .execute(
            "wd",
            ReplRequest::new("1 + 1", 10_000, &missing),
            NodeReplCancel::new(),
        )
        .await
        .expect_err("missing working directory must be rejected");
    match error {
        NodeReplError::InvalidInput(message) => {
            assert!(
                message.contains("working directory does not exist"),
                "message: {message}"
            );
        }
        other => panic!("unexpected error: {other:?}"),
    }
    // Invalid input must not break the session.
    assert_eq!(eval_result(&manager, "wd", &work, "1 + 1").await, "2");

    manager.dispose_all().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn environment_is_sandboxed_to_allowlist_and_network_settings() {
    let temp = TempDir::new("repl-env");
    let node = node_bin();
    std::env::set_var("WITCODE_TEST_SECRET", "secret-value");
    let config = NodeReplConfig {
        node_binary: Some(node.clone()),
        runtime_dir: Some(temp.join("runtime")),
        network: NetworkSettings {
            http_proxy: Some("127.0.0.1:7890".into()),
            https_proxy: Some("http://proxy.local:8443".into()),
            no_proxy: Some("localhost,127.0.0.1".into()),
            node_extra_ca_certs: Some(PathBuf::from("C:/tmp/witcode-ca.pem")),
        },
        ..NodeReplConfig::default()
    };
    let manager = NodeReplManager::new(config);
    let dir = temp.path();
    let code = r#"JSON.stringify({
  secret: typeof process.env.WITCODE_TEST_SECRET === "undefined" ? null : process.env.WITCODE_TEST_SECRET,
  label: process.env.WITCODE_PROCESS_LABEL,
  hasPath: typeof process.env.PATH === "string" && process.env.PATH.length > 0,
  httpProxy: process.env.http_proxy || process.env.HTTP_PROXY || null,
  httpsProxy: process.env.https_proxy || process.env.HTTPS_PROXY || null,
  noProxy: process.env.no_proxy || process.env.NO_PROXY || null,
  ca: process.env.NODE_EXTRA_CA_CERTS || process.env.node_extra_ca_certs || null,
  session: process.env.WITCODE_NODE_REPL_SESSION || null,
  nodeBinary: typeof process.env.WITCODE_NODE_BINARY === "undefined" ? null : process.env.WITCODE_NODE_BINARY
})"#;
    let raw = eval_result(&manager, "env", dir, code).await;
    let parsed: Json = serde_json::from_str(&raw).expect("env JSON");
    assert_eq!(parsed["secret"], Json::Null, "secret leaked: {parsed}");
    assert_eq!(parsed["label"], "node-repl");
    assert_eq!(parsed["hasPath"], true);
    assert_eq!(parsed["httpProxy"], "http://127.0.0.1:7890");
    assert_eq!(parsed["httpsProxy"], "http://proxy.local:8443");
    assert_eq!(parsed["noProxy"], "localhost,127.0.0.1");
    assert_eq!(parsed["ca"], "C:/tmp/witcode-ca.pem");
    assert!(parsed["session"]
        .as_str()
        .map(|s| !s.is_empty())
        .unwrap_or(false));
    assert_eq!(parsed["nodeBinary"], Json::Null);

    manager.dispose_all().await;
    std::env::remove_var("WITCODE_TEST_SECRET");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn concurrent_calls_serialize_per_session_and_do_not_block_other_sessions() {
    let temp = TempDir::new("repl-concurrency");
    let node = node_bin();
    let manager = new_manager(&node, &temp);
    let dir = temp.path().to_path_buf();

    let first_manager = Arc::clone(&manager);
    let first_dir = dir.clone();
    let first = tokio::spawn(async move {
        first_manager
            .execute(
                "serial",
                ReplRequest::new(
                    "(globalThis.counter = (globalThis.counter || 0) + 1, await new Promise((r) => setTimeout(r, 150)), globalThis.counter)",
                    10_000,
                    first_dir,
                ),
                NodeReplCancel::new(),
            )
            .await
    });
    let second_manager = Arc::clone(&manager);
    let second_dir = dir.clone();
    let second = tokio::spawn(async move {
        second_manager
            .execute(
                "serial",
                ReplRequest::new(
                    "(globalThis.counter = (globalThis.counter || 0) + 1, globalThis.counter)",
                    10_000,
                    second_dir,
                ),
                NodeReplCancel::new(),
            )
            .await
    });
    let (first, second) = tokio::join!(first, second);
    let first_value = first
        .expect("first join")
        .expect("first execute")
        .result
        .expect("first result");
    let second_value = second
        .expect("second join")
        .expect("second execute")
        .result
        .expect("second result");
    let mut values = vec![first_value, second_value];
    values.sort();
    assert_eq!(values, vec!["1", "2"]);
    assert_eq!(
        eval_result(&manager, "serial", &dir, "globalThis.counter").await,
        "2"
    );

    // A hanging session must not block a different session.
    let slow_manager = Arc::clone(&manager);
    let slow_dir = dir.clone();
    let slow = tokio::spawn(async move {
        slow_manager
            .execute(
                "slow",
                ReplRequest::new("while (true) {}", 2000, slow_dir),
                NodeReplCancel::new(),
            )
            .await
    });
    // Let the slow evaluation start and occupy its worker.
    tokio::time::sleep(Duration::from_millis(150)).await;
    let started = Instant::now();
    let fast = tokio::time::timeout(
        Duration::from_millis(1500),
        manager.execute(
            "fast",
            ReplRequest::new("1 + 1", 10_000, dir.clone()),
            NodeReplCancel::new(),
        ),
    )
    .await
    .expect("fast session was blocked by slow session")
    .expect("fast execute");
    assert_eq!(fast.result.as_deref(), Some("2"));
    assert!(
        started.elapsed() < Duration::from_millis(1500),
        "fast session took {:?}",
        started.elapsed()
    );
    let slow_output = tokio::time::timeout(Duration::from_secs(6), slow)
        .await
        .expect("slow join timed out")
        .expect("slow task panicked")
        .expect("slow execute");
    let error = slow_output.error.expect("slow timeout error");
    assert_eq!(error.name, "TimeoutError");
    assert!(error.message.contains("kernel reset"));

    manager.dispose_all().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn missing_node_binary_is_reported_without_panicking() {
    let temp = TempDir::new("repl-missing-node");
    let missing = temp.join("no-such-node-binary");
    let config = NodeReplConfig {
        node_binary: Some(missing),
        runtime_dir: Some(temp.join("runtime")),
        ..NodeReplConfig::default()
    };
    let manager = NodeReplManager::new(config);
    assert!(!manager.node_available());
    let error = manager
        .execute(
            "missing-node",
            ReplRequest::new("1 + 1", 5_000, temp.path()),
            NodeReplCancel::new(),
        )
        .await
        .expect_err("missing node binary must fail");
    assert!(matches!(error, NodeReplError::NodeNotFound(_)), "{error:?}");
    assert_eq!(manager.active_worker_count(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn large_error_fields_are_bounded_and_do_not_break_protocol() {
    let temp = TempDir::new("repl-error-bounds");
    let node = node_bin();
    let manager = new_manager(&node, &temp);
    let dir = temp.path();

    assert_eq!(
        eval_result(&manager, "err-bounds", dir, "const kept = 41; kept").await,
        "41"
    );
    let pid = manager.worker_pid("err-bounds").expect("worker pid");

    let output = eval(
        &manager,
        "err-bounds",
        dir,
        r#"throw new Error("x".repeat(300_000))"#,
    )
    .await;
    let error = output.error.expect("bounded error");
    assert_eq!(error.name, "Error");
    assert!(error.message.ends_with("[truncated]"), "message tail");
    assert!(
        error.message.len() <= 16 * 1024 + "\n[truncated]".len(),
        "message len {}",
        error.message.len()
    );
    let stack = error.stack.expect("bounded stack");
    assert!(stack.ends_with("[truncated]"), "stack tail");
    assert!(
        stack.len() <= 16 * 1024 + "\n[truncated]".len(),
        "stack len {}",
        stack.len()
    );
    assert!(!output.kernel_reset);

    // Deep recursion stack is bounded too.
    let output = eval(
        &manager,
        "err-bounds",
        dir,
        "(function rec() { return rec(); })()",
    )
    .await;
    let error = output.error.expect("recursion error");
    assert_eq!(error.name, "RangeError");
    let stack = error.stack.unwrap_or_default();
    assert!(
        stack.len() <= 16 * 1024 + "\n[truncated]".len(),
        "recursion stack len {}",
        stack.len()
    );
    assert!(!output.kernel_reset);

    // Explicit huge stack property.
    let output = eval(
        &manager,
        "err-bounds",
        dir,
        r#"const e = new Error("bigstack"); e.stack = "frame\n".repeat(100_000); throw e;"#,
    )
    .await;
    let error = output.error.expect("explicit stack error");
    assert_eq!(error.message, "bigstack");
    let stack = error.stack.expect("stack");
    assert!(stack.ends_with("[truncated]"));
    assert!(stack.len() <= 16 * 1024 + "\n[truncated]".len());

    // A >8 MiB error previously produced a response line above the Rust wire
    // limit (Protocol error + worker kill); now it is bounded in the worker.
    let output = eval(
        &manager,
        "err-bounds",
        dir,
        r#"throw new Error("z".repeat(9_000_000))"#,
    )
    .await;
    let error = output.error.expect("huge message error");
    assert!(error.message.ends_with("[truncated]"));
    assert!(error.message.len() <= 16 * 1024 + "\n[truncated]".len());

    // Errors do not reset the kernel; the binding and worker survive.
    assert_eq!(manager.worker_pid("err-bounds"), Some(pid));
    assert_eq!(
        eval_result(&manager, "err-bounds", dir, "kept + 1").await,
        "42"
    );
    manager.dispose_all().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn emit_image_validates_mime_base64_and_counts_mime_bytes() {
    let temp = TempDir::new("repl-images-validate");
    let node = node_bin();
    let config = NodeReplConfig {
        images_max_bytes: 200,
        max_images: 4,
        ..manager_config(&node, &temp)
    };
    let manager = NodeReplManager::new(config);
    let dir = temp.path();

    // Non-image MIME types are rejected.
    let output = eval(
        &manager,
        "img",
        dir,
        r#"nodeRepl.emitImage("A".repeat(40), "text/html"); 1"#,
    )
    .await;
    assert_eq!(output.result.as_deref(), Some("1"));
    assert!(output.images.is_empty());
    assert!(
        output.logs.contains("[images truncated]"),
        "{:?}",
        output.logs
    );

    let output = eval(
        &manager,
        "img",
        dir,
        r#"nodeRepl.emitImage("A".repeat(40), "image/svg+xml"); nodeRepl.emitImage("A".repeat(40), "image/png" + "x".repeat(200)); 2"#,
    )
    .await;
    assert_eq!(output.result.as_deref(), Some("2"));
    assert!(output.images.is_empty());
    assert!(output.logs.contains("[images truncated]"));

    // Invalid base64 shape is rejected.
    let output = eval(
        &manager,
        "img",
        dir,
        r#"nodeRepl.emitImage("not base64!!!", "image/png"); 3"#,
    )
    .await;
    assert_eq!(output.result.as_deref(), Some("3"));
    assert!(output.images.is_empty());
    assert!(output.logs.contains("[images truncated]"));

    // Valid images: MIME is normalized, default is image/png, and MIME bytes
    // count toward the image byte budget.
    let output = eval(
        &manager,
        "img",
        dir,
        r#"nodeRepl.emitImage("AAAA".repeat(10), " IMAGE/PNG "); nodeRepl.emitImage("BBBB".repeat(10)); nodeRepl.emitImage("CCCC", "image/jpeg"); 4"#,
    )
    .await;
    assert_eq!(output.result.as_deref(), Some("4"));
    assert_eq!(output.images.len(), 3);
    assert_eq!(output.images[0].mime_type, "image/png");
    assert_eq!(output.images[1].mime_type, "image/png");
    assert_eq!(output.images[2].mime_type, "image/jpeg");
    assert!(!output.logs.contains("[images truncated]"));

    // 192 base64 bytes + 9 MIME bytes > 200: rejected because MIME counts.
    let output = eval(
        &manager,
        "img",
        dir,
        r#"nodeRepl.emitImage("A".repeat(192), "image/png"); 5"#,
    )
    .await;
    assert_eq!(output.result.as_deref(), Some("5"));
    assert!(output.images.is_empty());
    assert!(output.logs.contains("[images truncated]"));

    // Oversized bytes are rejected before base64 conversion / allocation.
    let output = eval(
        &manager,
        "img",
        dir,
        r#"nodeRepl.emitImage({ bytes: new Uint8Array(1_000_000) }); "big""#,
    )
    .await;
    assert_eq!(output.result.as_deref(), Some("big"));
    assert!(output.images.is_empty());
    assert!(output.logs.contains("[images truncated]"));

    let output = eval(
        &manager,
        "img",
        dir,
        r#"nodeRepl.emitImage({ bytes: new TextEncoder().encode("hi") }); 6"#,
    )
    .await;
    assert_eq!(output.result.as_deref(), Some("6"));
    assert_eq!(output.images.len(), 1);
    assert_eq!(output.images[0].base64, "aGk=");
    assert_eq!(output.images[0].mime_type, "image/png");

    // emitImage parameter shape errors are TypeError.
    let output = eval(&manager, "img", dir, "nodeRepl.emitImage()").await;
    let error = output.error.expect("type error");
    assert_eq!(error.name, "TypeError");
    assert!(error.message.contains("emitImage"));

    manager.dispose_all().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn truncation_markers_combine_without_false_logs_marker() {
    let temp = TempDir::new("repl-markers");
    let node = node_bin();
    let config = NodeReplConfig {
        logs_max_bytes: 4096,
        result_max_bytes: 4096,
        images_max_bytes: 1000,
        max_images: 1,
        response_meta_max_bytes: 64,
        ..manager_config(&node, &temp)
    };
    let manager = NodeReplManager::new(config);
    let dir = temp.path();

    // Logs exactly fill the budget (not truncated) while images and meta are
    // truncated: all content is preserved and no false `[logs truncated]`.
    let output = eval(
        &manager,
        "markers",
        dir,
        r#"nodeRepl.write("x".repeat(4096)); nodeRepl.emitImage("A".repeat(40), "image/png"); nodeRepl.emitImage("B".repeat(40), "image/png"); nodeRepl.setResponseMeta({ big: "z".repeat(500) }); "done""#,
    )
    .await;
    assert!(output.error.is_none(), "{:?}", output.error);
    assert_eq!(output.result.as_deref(), Some("done"));
    assert_eq!(output.images.len(), 1);
    assert!(output.response_meta.is_none());
    assert_eq!(
        output.logs,
        format!(
            "{}{IMAGES_TRUNCATION_NOTE}{RESPONSE_META_TRUNCATION_NOTE}",
            "x".repeat(4096)
        )
    );
    assert!(!output.logs.contains("[logs truncated]"));

    // Logs actually truncated + images + meta: all three markers appear.
    let output = eval(
        &manager,
        "markers",
        dir,
        r#"nodeRepl.write("y".repeat(5000)); nodeRepl.emitImage("A".repeat(40), "image/png"); nodeRepl.emitImage("B".repeat(40), "image/png"); nodeRepl.setResponseMeta({ big: "z".repeat(500) }); "done2""#,
    )
    .await;
    assert_eq!(output.result.as_deref(), Some("done2"));
    assert_eq!(
        output.logs,
        format!(
            "{}{LOGS_TRUNCATION_MARKER}{IMAGES_TRUNCATION_NOTE}{RESPONSE_META_TRUNCATION_NOTE}",
            "y".repeat(4096)
        )
    );

    // Logs exactly full and nothing else truncated: no markers at all.
    let output = eval(
        &manager,
        "markers",
        dir,
        r#"nodeRepl.write("q".repeat(4096)); 1"#,
    )
    .await;
    assert_eq!(output.result.as_deref(), Some("1"));
    assert_eq!(output.logs, "q".repeat(4096));

    manager.dispose_all().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn idle_exited_worker_is_probed_and_next_call_rebuilds() {
    let temp = TempDir::new("repl-idle-death");
    let node = node_bin();
    let config = NodeReplConfig {
        max_workers: 1,
        idle_timeout: None,
        ..manager_config(&node, &temp)
    };
    let manager = NodeReplManager::new(config);
    let dir = temp.path();

    let pid1 = eval_pid(&manager, "idle-death", dir).await;
    let output = eval(
        &manager,
        "idle-death",
        dir,
        "setTimeout(() => process.exit(0), 20); 1",
    )
    .await;
    assert_eq!(output.result.as_deref(), Some("1"));
    assert!(
        wait_pid_dead(&node, pid1, Duration::from_secs(3)).await,
        "worker {pid1} did not exit"
    );
    // Probing detects the idle exit and releases the slot/counter.
    assert_eq!(manager.worker_pid("idle-death"), None);
    assert_eq!(manager.active_worker_count(), 0);

    // max_workers=1: a different session can spawn immediately because the
    // dead worker no longer occupies a slot.
    let other_pid = eval_pid(&manager, "other", dir).await;
    assert_ne!(other_pid, pid1);
    manager.dispose_session("other").await;

    // Same session transparently rebuilds on its next call (no EOF error).
    let output = eval(&manager, "idle-death", dir, "6 * 7").await;
    assert!(output.error.is_none(), "{:?}", output.error);
    assert_eq!(output.result.as_deref(), Some("42"));
    let pid2 = manager.worker_pid("idle-death").expect("rebuilt pid");
    assert_ne!(pid2, pid1);

    // External-style kill via scheduled SIGKILL while idle.
    let output = eval(
        &manager,
        "idle-death",
        dir,
        "setTimeout(() => process.kill(process.pid, 'SIGKILL'), 20); 1",
    )
    .await;
    assert_eq!(output.result.as_deref(), Some("1"));
    assert!(
        wait_pid_dead(&node, pid2, Duration::from_secs(3)).await,
        "worker {pid2} did not die"
    );
    assert_eq!(manager.worker_pid("idle-death"), None);
    assert_eq!(manager.active_worker_count(), 0);
    let pid3 = eval_pid(&manager, "idle-death", dir).await;
    assert_ne!(pid3, pid2);

    manager.dispose_all().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dispose_waits_for_in_flight_worker_and_cleans_runtime() {
    let temp = TempDir::new("repl-dispose-inflight");
    let node = node_bin();
    let runtime_dir = temp.join("runtime");
    let config = NodeReplConfig {
        runtime_dir: Some(runtime_dir.clone()),
        ..manager_config(&node, &temp)
    };
    let manager = NodeReplManager::new(config);
    let dir = temp.path().to_path_buf();
    let mut probe = PidProbe::start(&node).await;

    let exec_manager = Arc::clone(&manager);
    let exec_dir = dir.clone();
    let task = tokio::spawn(async move {
        exec_manager
            .execute(
                "busy",
                ReplRequest::new("await new Promise(() => {})", 10_000, exec_dir),
                NodeReplCancel::new(),
            )
            .await
    });
    let pid = wait_until(
        || manager.worker_pid("busy").is_some(),
        Duration::from_secs(5),
    )
    .await;
    assert!(pid, "worker did not start");
    let pid = manager.worker_pid("busy").expect("pid");
    tokio::time::sleep(Duration::from_millis(200)).await;

    manager.dispose_session("busy").await;
    assert!(
        !probe.is_alive(pid).await,
        "worker {pid} still alive when dispose_session returned"
    );
    assert!(
        worker_scripts(&runtime_dir).is_empty(),
        "leftover scripts: {:?}",
        worker_scripts(&runtime_dir)
    );
    let output = tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .expect("in-flight execute did not finish")
        .expect("task panic")
        .expect("execute transport result");
    let error = output.error.expect("killed worker error");
    assert!(error.message.contains("exited unexpectedly"), "{error:?}");
    assert!(output.kernel_reset);

    // dispose_all also waits for in-flight workers to exit/reap.
    let exec_manager = Arc::clone(&manager);
    let exec_dir = dir.clone();
    let task = tokio::spawn(async move {
        exec_manager
            .execute(
                "busy-all",
                ReplRequest::new("await new Promise(() => {})", 10_000, exec_dir),
                NodeReplCancel::new(),
            )
            .await
    });
    assert!(
        wait_until(
            || manager.worker_pid("busy-all").is_some(),
            Duration::from_secs(5)
        )
        .await,
        "worker did not start"
    );
    let pid2 = manager.worker_pid("busy-all").expect("pid2");
    tokio::time::sleep(Duration::from_millis(200)).await;
    manager.dispose_all().await;
    assert!(
        !probe.is_alive(pid2).await,
        "worker {pid2} still alive when dispose_all returned"
    );
    assert!(
        worker_scripts(&runtime_dir).is_empty(),
        "leftover scripts: {:?}",
        worker_scripts(&runtime_dir)
    );
    tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .expect("in-flight execute did not finish")
        .expect("task panic")
        .expect("execute transport result");
    assert_eq!(manager.session_count(), 0);
    assert_eq!(manager.active_worker_count(), 0);
    probe.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancel_while_queued_for_session_lock_has_no_side_effects() {
    let temp = TempDir::new("repl-queue-cancel");
    let node = node_bin();
    let manager = new_manager(&node, &temp);
    let dir = temp.path().to_path_buf();

    let first_manager = Arc::clone(&manager);
    let first_dir = dir.clone();
    let first_task = tokio::spawn(async move {
        first_manager
            .execute(
                "queued",
                ReplRequest::new("await new Promise(() => {})", 10_000, first_dir),
                NodeReplCancel::new(),
            )
            .await
    });
    assert!(
        wait_until(
            || manager.worker_pid("queued").is_some(),
            Duration::from_secs(5)
        )
        .await,
        "first worker did not start"
    );
    let pid = manager.worker_pid("queued").expect("pid");
    tokio::time::sleep(Duration::from_millis(200)).await;

    let marker = temp.join("queued-side-effect.txt");
    let marker_literal = js_string_literal(&marker);
    let code = format!("require('fs').writeFileSync({marker_literal}, 'ran'); \"queued\"");
    let cancel = NodeReplCancel::new();
    let cancel_trigger = cancel.clone();
    let second_manager = Arc::clone(&manager);
    let second_dir = dir.clone();
    let second_task = tokio::spawn(async move {
        second_manager
            .execute("queued", ReplRequest::new(code, 10_000, second_dir), cancel)
            .await
    });
    tokio::time::sleep(Duration::from_millis(150)).await;
    cancel_trigger.cancel();
    let second = tokio::time::timeout(Duration::from_secs(5), second_task)
        .await
        .expect("queued execute did not finish")
        .expect("queued task panic");
    assert!(
        matches!(second, Err(NodeReplError::Cancelled)),
        "unexpected queued result: {second:?}"
    );
    assert!(
        !marker.exists(),
        "cancelled queued call executed side effect"
    );
    assert_eq!(
        manager.worker_pid("queued"),
        Some(pid),
        "queued cancel must not kill the running worker"
    );

    manager.dispose_all().await;
    let _ = tokio::time::timeout(Duration::from_secs(5), first_task).await;
    assert_eq!(manager.active_worker_count(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn timer_errors_and_unhandled_rejections_appear_in_logs() {
    let temp = TempDir::new("repl-async-errors");
    let node = node_bin();
    let manager = new_manager(&node, &temp);
    let dir = temp.path();

    let output = eval(
        &manager,
        "async-err",
        dir,
        r#"setTimeout(() => { throw new Error("timer-boom"); }, 20); await new Promise((resolve) => setTimeout(resolve, 120)); return "ok";"#,
    )
    .await;
    assert!(output.error.is_none(), "{:?}", output.error);
    assert_eq!(output.result.as_deref(), Some("ok"));
    assert!(
        output.logs.contains("Uncaught") && output.logs.contains("timer-boom"),
        "logs: {:?}",
        output.logs
    );

    let output = eval(
        &manager,
        "async-err",
        dir,
        r#"void Promise.reject(new Error("reject-boom")); await new Promise((resolve) => setTimeout(resolve, 80)); return "after";"#,
    )
    .await;
    assert!(output.error.is_none(), "{:?}", output.error);
    assert_eq!(output.result.as_deref(), Some("after"));
    assert!(
        output.logs.contains("[unhandled rejection]") && output.logs.contains("reject-boom"),
        "logs: {:?}",
        output.logs
    );

    // Error fired between calls is buffered and visible in the next call.
    let output = eval(
        &manager,
        "async-err",
        dir,
        r#"setTimeout(() => { throw new Error("next-boom"); }, 30); 1"#,
    )
    .await;
    assert_eq!(output.result.as_deref(), Some("1"));
    tokio::time::sleep(Duration::from_millis(250)).await;
    let output = eval(&manager, "async-err", dir, "2").await;
    assert!(output.error.is_none(), "{:?}", output.error);
    assert_eq!(output.result.as_deref(), Some("2"));
    assert!(
        output.logs.contains("next-boom") && output.logs.contains("Uncaught"),
        "logs: {:?}",
        output.logs
    );

    // Main-realm uncaughtException (untracked node:timers) is also visible and
    // does not kill the worker.
    let pid = manager.worker_pid("async-err").expect("pid");
    let output = eval(
        &manager,
        "async-err",
        dir,
        r#"require("node:timers").setTimeout(() => { throw new Error("main-realm-boom"); }, 20); await new Promise((resolve) => setTimeout(resolve, 120)); return "main-ok";"#,
    )
    .await;
    assert!(output.error.is_none(), "{:?}", output.error);
    assert_eq!(output.result.as_deref(), Some("main-ok"));
    assert!(
        output.logs.contains("main-realm-boom"),
        "logs: {:?}",
        output.logs
    );
    assert_eq!(manager.worker_pid("async-err"), Some(pid));

    manager.dispose_all().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn timeout_classification_ignores_forged_user_errors() {
    let temp = TempDir::new("repl-timeout-forge");
    let node = node_bin();
    let manager = new_manager(&node, &temp);
    let dir = temp.path();

    let declared = eval(&manager, "timeout-forge", dir, "const keep = 7").await;
    assert!(declared.error.is_none(), "{:?}", declared.error);

    for code in [
        r#"throw Object.assign(new Error("fake-timeout"), { name: "TimeoutError", code: "ERR_SCRIPT_EXECUTION_TIMEOUT" })"#,
        r#"throw Object.assign(new Error(""), { name: "TimeoutError" })"#,
        r#"throw Object.assign(new Error("not really timed out"), { code: "ERR_SCRIPT_EXECUTION_TIMEOUT", message: "Script execution timed out after 1ms" })"#,
        r#"throw Object.assign(new Error("Script execution timed out after 1ms"), { name: "TimeoutError" })"#,
    ] {
        let output = eval(&manager, "timeout-forge", dir, code).await;
        let error = output.error.expect("user error");
        assert!(!output.kernel_reset, "forged error reset kernel: {code}");
        assert!(
            !error.message.contains("kernel reset"),
            "message rewritten: {}",
            error.message
        );
        assert_eq!(
            eval_result(&manager, "timeout-forge", dir, "keep").await,
            "7",
            "kernel was reset by forged error: {code}"
        );
    }
    let output = eval(
        &manager,
        "timeout-forge",
        dir,
        r#"throw Object.assign(new Error(""), { name: "TimeoutError" })"#,
    )
    .await;
    let error = output.error.expect("empty message error");
    assert_eq!(error.name, "TimeoutError");
    assert_eq!(error.message, "");

    // A real async timeout (private marker) still resets the kernel.
    let output = manager
        .execute(
            "timeout-forge",
            ReplRequest::new("await new Promise(() => {})", 200, dir),
            NodeReplCancel::new(),
        )
        .await
        .expect("real timeout returns structured output");
    let error = output.error.expect("real timeout error");
    assert_eq!(error.name, "TimeoutError");
    assert!(error.message.contains("kernel reset"), "{}", error.message);
    assert!(output.kernel_reset);
    assert_eq!(
        eval_result(&manager, "timeout-forge", dir, "typeof keep").await,
        "undefined"
    );

    manager.dispose_all().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reset_kernel_clears_tracked_timers_and_console_stats() {
    let temp = TempDir::new("repl-reset-clean");
    let node = node_bin();
    let manager = new_manager(&node, &temp);
    let dir = temp.path();
    let marker = temp.join("late-timer.txt");
    let marker_literal = js_string_literal(&marker);

    let code = format!(
        r#"console.time("t"); console.count("c"); setTimeout(() => {{ require("fs").writeFileSync({marker_literal}, "late"); }}, 120); while (true) {{}}"#
    );
    let output = manager
        .execute(
            "reset-clean",
            ReplRequest::new(code, 100, dir),
            NodeReplCancel::new(),
        )
        .await
        .expect("sync timeout returns structured output");
    let error = output.error.expect("timeout error");
    assert_eq!(error.name, "TimeoutError");
    assert!(error.message.contains("kernel reset"));
    assert!(output.kernel_reset);

    tokio::time::sleep(Duration::from_millis(350)).await;
    assert!(
        !marker.exists(),
        "tracked timer survived kernel reset: {:?}",
        fs::read_to_string(&marker)
    );
    let output = eval(
        &manager,
        "reset-clean",
        dir,
        r#"console.timeEnd("t"); console.count("c"); 1"#,
    )
    .await;
    assert_eq!(output.result.as_deref(), Some("1"));
    assert_eq!(output.logs, "c: 1\n");
    assert!(!output.logs.contains("t:"));

    manager.dispose_all().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn require_process_facade_is_protected_and_exit_still_rebuilds() {
    let temp = TempDir::new("repl-process-facade");
    let node = node_bin();
    let manager = new_manager(&node, &temp);
    let dir = temp.path();

    let raw = eval_result(
        &manager,
        "proc",
        dir,
        r#"(() => {
  const rp = require("process");
  const p2 = require("node:process");
  const same = rp === process && p2 === process;
  const sameStream = rp.stdout === process.stdout && rp.stderr === process.stderr && rp.stdin === process.stdin;
  const frozen = Object.isFrozen(process.stdout) && Object.isFrozen(process.stderr) && Object.isFrozen(process.stdin);
  try { process.stdout._write = () => {}; } catch {}
  const setBlocked = process.stdout._write === undefined;
  try { process.facadeMutation = 123; } catch {}
  const propBlocked = process.facadeMutation === undefined;
  const fn = () => {};
  const chained = process.on("witcode-test", fn) === process && process.removeListener("witcode-test", fn) === process;
  return JSON.stringify({
    same,
    sameStream,
    frozen,
    setBlocked,
    propBlocked,
    chained,
    internalWrite: typeof process.stdout._write,
    childProcess: typeof require("child_process").spawn,
  });
})()"#,
    )
    .await;
    let parsed: Json = serde_json::from_str(&raw).expect("facade JSON");
    assert_eq!(parsed["same"], true, "{parsed}");
    assert_eq!(parsed["sameStream"], true, "{parsed}");
    assert_eq!(parsed["frozen"], true, "{parsed}");
    assert_eq!(parsed["setBlocked"], true, "{parsed}");
    assert_eq!(parsed["propBlocked"], true, "{parsed}");
    assert_eq!(parsed["chained"], true, "{parsed}");
    assert_eq!(parsed["internalWrite"], "undefined", "{parsed}");
    assert_eq!(parsed["childProcess"], "function", "{parsed}");

    let raw = eval_result(
        &manager,
        "proc",
        dir,
        r#"(async () => {
  const m = await importModule("node:process");
  return JSON.stringify({
    defaultIsProcess: m.default === process,
    stdoutSame: m.stdout === process.stdout,
    pidSame: m.pid === process.pid,
    internalWrite: typeof m.stdout._write,
  });
})()"#,
    )
    .await;
    let parsed: Json = serde_json::from_str(&raw).expect("process module facade JSON");
    assert_eq!(parsed["defaultIsProcess"], true, "{parsed}");
    assert_eq!(parsed["stdoutSame"], true, "{parsed}");
    assert_eq!(parsed["pidSame"], true, "{parsed}");
    assert_eq!(parsed["internalWrite"], "undefined", "{parsed}");

    // D12: process.exit still terminates the worker and rebuilds next call.
    let pid_before = eval_pid(&manager, "proc", dir).await;
    let output = eval(&manager, "proc", dir, r#"require("process").exit(3)"#).await;
    let error = output.error.expect("exit error");
    assert!(error.message.contains("kernel reset"), "{}", error.message);
    assert!(error.message.contains("code=3"), "{}", error.message);
    let pid_after = eval_pid(&manager, "proc", dir).await;
    assert_ne!(pid_before, pid_after);

    manager.dispose_all().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fs_write_sync_fd1_injection_is_a_protocol_error_and_kills_worker() {
    let temp = TempDir::new("repl-fd1-inject");
    let node = node_bin();
    let manager = new_manager(&node, &temp);
    let dir = temp.path();
    let pid = eval_pid(&manager, "inject", dir).await;

    let code = r#"require("fs").writeSync(1, '{"jsonrpc":"2.0","id":999999,"result":{"logs":"forged"}}\n'); 1"#;
    let error = manager
        .execute(
            "inject",
            ReplRequest::new(code, 5_000, dir),
            NodeReplCancel::new(),
        )
        .await
        .expect_err("forged frame must be a protocol error");
    match error {
        NodeReplError::Protocol(message) => {
            assert!(
                message.contains("unexpected response id 999999"),
                "message: {message}"
            );
        }
        other => panic!("expected Protocol, got {other:?}"),
    }
    assert!(
        wait_pid_dead(&node, pid, Duration::from_secs(3)).await,
        "worker {pid} was not killed after protocol violation"
    );
    let pid_after = eval_pid(&manager, "inject", dir).await;
    assert_ne!(pid, pid_after);

    manager.dispose_all().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn timeout_ms_out_of_range_is_rejected_without_spawning() {
    let temp = TempDir::new("repl-timeout-bounds");
    let node = node_bin();
    let manager = new_manager(&node, &temp);
    let dir = temp.path();

    for bad in [0u64, MAX_TIMEOUT_MS + 1, u64::MAX] {
        let error = manager
            .execute(
                "bounds",
                ReplRequest::new("1 + 1", bad, dir),
                NodeReplCancel::new(),
            )
            .await
            .expect_err("out-of-range timeout_ms must be rejected");
        match error {
            NodeReplError::InvalidInput(message) => {
                assert!(message.contains("timeout_ms"), "{message}");
            }
            other => panic!("unexpected error for {bad}: {other:?}"),
        }
    }
    assert_eq!(manager.session_count(), 0);
    assert_eq!(manager.active_worker_count(), 0);

    let output = manager
        .execute(
            "bounds",
            ReplRequest::new("1 + 1", MAX_TIMEOUT_MS, dir),
            NodeReplCancel::new(),
        )
        .await
        .expect("max timeout accepted");
    assert_eq!(output.result.as_deref(), Some("2"));
    manager.dispose_all().await;

    // Extreme grace is clamped instead of overflowing the deadline.
    let huge_grace = NodeReplManager::new(NodeReplConfig {
        eval_timeout_grace_ms: u64::MAX,
        ..manager_config(&node, &temp)
    });
    let output = huge_grace
        .execute(
            "grace",
            ReplRequest::new("1 + 2", 1_000, dir),
            NodeReplCancel::new(),
        )
        .await
        .expect("clamped grace");
    assert_eq!(output.result.as_deref(), Some("3"));
    huge_grace.dispose_all().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn idle_timeout_zero_disables_reaping_and_idle_reap_removes_entries() {
    let temp = TempDir::new("repl-idle-zero");
    let node = node_bin();
    let dir = temp.path();
    let zero = NodeReplManager::new(NodeReplConfig {
        idle_timeout: Some(Duration::ZERO),
        ..manager_config(&node, &temp)
    });
    let pid = eval_pid(&zero, "zero", dir).await;
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert_eq!(zero.reap_idle_sessions().await, 0);
    assert_eq!(zero.session_count(), 1);
    assert_eq!(zero.worker_pid("zero"), Some(pid));
    assert!(pid_alive(&node, pid).await);
    zero.dispose_all().await;

    let idle_temp = TempDir::new("repl-idle-entry");
    let idle = NodeReplManager::new(NodeReplConfig {
        idle_timeout: Some(Duration::from_millis(80)),
        ..manager_config(&node, &idle_temp)
    });
    let idle_dir = idle_temp.path();
    let pid1 = eval_pid(&idle, "idle-entry", idle_dir).await;
    assert!(
        wait_until(
            || idle.session_count() == 0 && idle.active_worker_count() == 0,
            Duration::from_secs(5)
        )
        .await,
        "idle reaper did not remove the session entry (sessions={}, workers={})",
        idle.session_count(),
        idle.active_worker_count()
    );
    assert!(
        wait_pid_dead(&node, pid1, Duration::from_secs(3)).await,
        "idle worker {pid1} still alive"
    );
    let pid2 = eval_pid(&idle, "idle-entry", idle_dir).await;
    assert_ne!(pid1, pid2);
    idle.dispose_all().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn huge_outputs_are_bounded_without_killing_worker() {
    let temp = TempDir::new("repl-huge-outputs");
    let node = node_bin();
    let config = NodeReplConfig {
        logs_max_bytes: 4096,
        result_max_bytes: 4096,
        images_max_bytes: 1000,
        max_images: 2,
        response_meta_max_bytes: 1024,
        ..manager_config(&node, &temp)
    };
    let manager = NodeReplManager::new(config);
    let dir = temp.path();
    let pid = eval_pid(&manager, "huge", dir).await;

    let output = eval(
        &manager,
        "huge",
        dir,
        r#"console.log("x".repeat(5_000_000)); 1"#,
    )
    .await;
    assert!(output.error.is_none(), "{:?}", output.error);
    assert_eq!(output.result.as_deref(), Some("1"));
    assert!(output.logs.ends_with("[logs truncated]"));
    assert!(output.logs.len() <= 4096 + LOGS_TRUNCATION_MARKER.len() + 2);

    let output = eval(&manager, "huge", dir, r#""y".repeat(5_000_000)"#).await;
    assert!(output.error.is_none(), "{:?}", output.error);
    let result = output.result.expect("result");
    assert!(result.ends_with("[output truncated]"));
    assert!(result.len() <= 4096 + OUTPUT_TRUNCATION_MARKER.len() + 2);

    let output = eval(
        &manager,
        "huge",
        dir,
        r#"nodeRepl.setResponseMeta({ big: "z".repeat(5_000_000) }); 2"#,
    )
    .await;
    assert!(output.error.is_none(), "{:?}", output.error);
    assert_eq!(output.result.as_deref(), Some("2"));
    assert!(output.response_meta.is_none());
    assert!(output.logs.contains("[responseMeta truncated]"));

    let output = eval(
        &manager,
        "huge",
        dir,
        r#"nodeRepl.emitImage({ bytes: new Uint8Array(1_000_000) }); 3"#,
    )
    .await;
    assert!(output.error.is_none(), "{:?}", output.error);
    assert_eq!(output.result.as_deref(), Some("3"));
    assert!(output.images.is_empty());
    assert!(output.logs.contains("[images truncated]"));

    let output = eval(
        &manager,
        "huge",
        dir,
        r#"console.log({ nested: { big: "w".repeat(2_000_000) }, arr: new Array(100_000).fill(1) }); 4"#,
    )
    .await;
    assert!(output.error.is_none(), "{:?}", output.error);
    assert_eq!(output.result.as_deref(), Some("4"));
    assert!(output.logs.len() <= 4096 + LOGS_TRUNCATION_MARKER.len() + 2);

    assert_eq!(
        manager.worker_pid("huge"),
        Some(pid),
        "worker did not survive huge outputs"
    );
    assert_eq!(eval_result(&manager, "huge", dir, "2 + 3").await, "5");
    manager.dispose_all().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn required_module_main_realm_console_is_routed_to_logs() {
    let temp = TempDir::new("repl-module-console");
    let node = node_bin();
    let manager = new_manager(&node, &temp);
    let dir = temp.path();
    fs::write(
        dir.join("log-mod.cjs"),
        "console.log('module-main-realm-log');\nprocess.stdout.write('module-stdout-log\\n');\nmodule.exports = 5;\n",
    )
    .expect("write module");

    let output = eval(&manager, "mod-console", dir, r#"require("./log-mod.cjs")"#).await;
    assert!(output.error.is_none(), "{:?}", output.error);
    assert_eq!(output.result.as_deref(), Some("5"));
    assert!(
        output.logs.contains("module-main-realm-log"),
        "logs: {:?}",
        output.logs
    );
    assert!(
        output.logs.contains("module-stdout-log"),
        "logs: {:?}",
        output.logs
    );
    manager.dispose_all().await;
}
