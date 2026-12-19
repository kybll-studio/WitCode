mod common;

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use common::*;
use serde_json::json;
use witcode_extension_supervisor::{
    Declarations, ExtensionHostState, ExtensionHostStatus, ExtensionSupervisor, SupervisorError,
    UnavailableCapabilityHost,
};

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn activation_and_spawn_failures_are_explicit() {
    let temp = TempDir::new("broken");
    let mock = MockHost::new();
    let declarations = Declarations::new(vec![
        demo_declaration(temp.path()),
        broken_declaration(temp.path()),
    ]);
    let supervisor =
        start_supervisor(&temp, test_config(&temp), mock.as_host(), declarations).await;
    wait_plugin_active(&supervisor, "demo-plugin").await;

    let failed = wait_plugin_state(&supervisor, "broken-plugin", "failed").await;
    let reason = failed["reason"].as_str().expect("failed reason");
    assert!(
        reason.contains("boom during activation"),
        "unexpected failed reason: {reason}"
    );

    // The failing plugin must not take down the healthy one.
    let echo = run_demo(&supervisor, "echo", None).await.expect("echo");
    assert_eq!(echo["command"], "echo");

    let ping = run_local(&supervisor, "broken-plugin", "ping", None)
        .await
        .expect_err("broken plugin command must fail");
    assert_eq!(rpc_code(&ping), Some("internal"));

    let logs = log_messages(&supervisor);
    assert!(
        logs.contains("activation failed: boom during activation"),
        "activation failure must be logged: {logs}"
    );
    supervisor.dispose().await.expect("dispose");

    // Spawn failure: an explicit error and a stopped status with a reason.
    let temp2 = TempDir::new("spawn-fail");
    let mut config = test_config(&temp2);
    config.node_binary = Some(temp2.join("does-not-exist-node"));
    let supervisor2 = ExtensionSupervisor::new(config, mock.as_host()).expect("create supervisor");
    let error = supervisor2.start().await.expect_err("spawn must fail");
    assert!(
        matches!(error, SupervisorError::Spawn(_)),
        "unexpected: {error:?}"
    );
    let status = supervisor2.status();
    assert_eq!(status.state, ExtensionHostState::Stopped);
    assert!(
        status
            .reason
            .as_deref()
            .unwrap_or("")
            .contains("failed to start extension host"),
        "unexpected status: {status:?}"
    );
    assert!(log_messages(&supervisor2).contains("failed to start extension host"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn crash_restarts_with_backoff_and_stops_when_budget_is_exhausted() {
    let temp = TempDir::new("crash");
    let mock = MockHost::new();
    let mut config = test_config(&temp);
    config.request_timeout = Duration::from_secs(5);
    let supervisor = start_demo(&temp, config, &mock).await;
    assert_eq!(supervisor.generation(), 1);

    let observed = Arc::new(Mutex::new(Vec::<ExtensionHostStatus>::new()));
    let mut status_rx = supervisor.subscribe_status();
    let collector = {
        let observed = Arc::clone(&observed);
        tokio::spawn(async move {
            while let Ok(status) = status_rx.recv().await {
                observed.lock().expect("observed lock").push(status);
            }
        })
    };

    let pid1 = run_demo(&supervisor, "pid", None).await.expect("pid")["pid"]
        .as_u64()
        .expect("pid value");

    // Crashes 1..=3 restart with backoff; crash 4 exceeds the budget.
    for crash_number in 1..=3u64 {
        let error = run_demo(&supervisor, "crash", None)
            .await
            .expect_err("crash command must fail while host dies");
        assert!(
            matches!(error, SupervisorError::Unavailable(_)),
            "crash {crash_number}: unexpected error {error:?}"
        );
        let generation = crash_number + 1;
        let status =
            wait_running_generation(&supervisor, generation, Duration::from_secs(10)).await;
        assert_eq!(status.state, ExtensionHostState::Running);
        assert_eq!(supervisor.generation(), generation);
        wait_plugin_active(&supervisor, "demo-plugin").await;
        let pid = run_demo(&supervisor, "pid", None).await.expect("pid")["pid"]
            .as_u64()
            .expect("pid value");
        assert_ne!(pid, pid1, "restart must spawn a new Node process");
    }

    let error = run_demo(&supervisor, "crash", None)
        .await
        .expect_err("4th crash must fail");
    assert!(matches!(error, SupervisorError::Unavailable(_)));
    let stopped = wait_status(
        &supervisor,
        "stopped after crash budget exhausted",
        Duration::from_secs(5),
        |status| status.state == ExtensionHostState::Stopped,
    )
    .await;
    assert_eq!(stopped.gen, 4);
    let reason = stopped.reason.as_deref().unwrap_or("");
    assert!(
        reason.contains("crash budget exhausted"),
        "unexpected stopped reason: {reason}"
    );
    assert!(logs_containing(
        &supervisor,
        "crash budget exhausted (4 in 1 min)"
    ));

    // No hidden restart happens after the budget is spent.
    tokio::time::sleep(Duration::from_millis(350)).await;
    assert_eq!(supervisor.status().state, ExtensionHostState::Stopped);
    let echo = run_demo(&supervisor, "echo", None)
        .await
        .expect_err("stopped host must reject commands");
    assert!(matches!(echo, SupervisorError::Unavailable(_)));

    {
        let events = observed.lock().expect("observed lock");
        assert!(
            events
                .iter()
                .any(|status| status.state == ExtensionHostState::Restarting && status.gen == 1),
            "expected a restarting status for gen 1, saw {events:?}"
        );
    }

    // reload resets the crash budget and works while stopped.
    supervisor.reload().await.expect("reload while stopped");
    let reloaded = wait_running_generation(&supervisor, 5, Duration::from_secs(10)).await;
    assert_eq!(reloaded.state, ExtensionHostState::Running);
    wait_plugin_active(&supervisor, "demo-plugin").await;
    let error = run_demo(&supervisor, "crash", None)
        .await
        .expect_err("crash after reload must fail");
    assert!(matches!(error, SupervisorError::Unavailable(_)));
    let recovered = wait_running_generation(&supervisor, 6, Duration::from_secs(10)).await;
    assert_eq!(recovered.state, ExtensionHostState::Running);
    assert_eq!(
        run_demo(&supervisor, "echo", None).await.expect("echo")["command"],
        "echo"
    );

    collector.abort();
    supervisor.dispose().await.expect("dispose");
}

fn logs_containing(supervisor: &ExtensionSupervisor, needle: &str) -> bool {
    log_messages(supervisor).contains(needle)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unresponsive_host_is_killed_and_restarted() {
    let temp = TempDir::new("hang");
    let mock = MockHost::new();
    let mut config = test_config(&temp);
    config.probe_interval = Duration::from_millis(120);
    config.probe_max_misses = 2;
    config.request_timeout = Duration::from_secs(5);
    let supervisor = start_demo(&temp, config, &mock).await;
    let pid1 = run_demo(&supervisor, "pid", None).await.expect("pid")["pid"]
        .as_u64()
        .expect("pid value");

    let hang = run_demo(&supervisor, "hang", None)
        .await
        .expect_err("hung host request must fail once killed");
    assert!(
        matches!(
            hang,
            SupervisorError::Unavailable(_) | SupervisorError::Timeout { .. }
        ),
        "unexpected hang error: {hang:?}"
    );

    let status = wait_running_generation(&supervisor, 2, Duration::from_secs(10)).await;
    assert_eq!(status.state, ExtensionHostState::Running);
    wait_plugin_active(&supervisor, "demo-plugin").await;
    let pid2 = run_demo(&supervisor, "pid", None).await.expect("pid")["pid"]
        .as_u64()
        .expect("pid value");
    assert_ne!(
        pid1, pid2,
        "unresponsive host must be replaced by a new process"
    );
    assert_eq!(
        run_demo(&supervisor, "echo", None).await.expect("echo")["command"],
        "echo"
    );
    let logs = log_messages(&supervisor);
    assert!(
        logs.contains("unresponsive"),
        "expected unresponsive log: {logs}"
    );
    assert!(
        logs.contains("restarting in 50ms (restart 1/3)"),
        "expected restart log: {logs}"
    );

    supervisor.dispose().await.expect("dispose");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn planned_restart_on_declaration_change_does_not_spend_crash_budget() {
    let temp = TempDir::new("planned");
    let mock = MockHost::new();
    let supervisor = start_demo(&temp, test_config(&temp), &mock).await;
    let pid1 = run_demo(&supervisor, "pid", None).await.expect("pid")["pid"]
        .as_u64()
        .expect("pid value");

    let mut declarations = demo_declarations(temp.path());
    declarations.plugins[0].version = Some("1.0.1".into());
    supervisor
        .set_declarations(&declarations)
        .await
        .expect("set updated declarations");

    let status = wait_running_generation(&supervisor, 2, Duration::from_secs(10)).await;
    assert_eq!(status.state, ExtensionHostState::Running);
    wait_plugin_active(&supervisor, "demo-plugin").await;
    let pid2 = run_demo(&supervisor, "pid", None).await.expect("pid")["pid"]
        .as_u64()
        .expect("pid value");
    assert_ne!(pid1, pid2, "planned restart must respawn the host");
    assert_eq!(
        run_demo(&supervisor, "echo", None).await.expect("echo")["command"],
        "echo"
    );
    let logs = log_messages(&supervisor);
    assert!(
        logs.contains("planned restart requested: manifest changed: demo-plugin"),
        "expected planned restart log: {logs}"
    );
    assert!(
        !logs.contains("crash budget exhausted"),
        "planned restart must not exhaust the crash budget: {logs}"
    );

    // A crash after the planned restart still gets the full automatic restart
    // budget (planned restarts do not count as crashes).
    let error = run_demo(&supervisor, "crash", None)
        .await
        .expect_err("crash must fail");
    assert!(matches!(error, SupervisorError::Unavailable(_)));
    wait_running_generation(&supervisor, 3, Duration::from_secs(10)).await;

    supervisor.dispose().await.expect("dispose");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dispose_is_graceful_and_rejects_follow_up_requests() {
    let temp = TempDir::new("dispose");
    let mock = MockHost::new();
    let mut config = test_config(&temp);
    config.dispose_timeout = Duration::from_secs(2);
    let supervisor = start_demo(&temp, config, &mock).await;

    supervisor.dispose().await.expect("dispose");
    let status = supervisor.status();
    assert_eq!(status.state, ExtensionHostState::Stopped);
    assert!(status.reason.is_none());

    let echo = run_demo(&supervisor, "echo", None)
        .await
        .expect_err("disposed supervisor must reject commands");
    assert!(
        matches!(echo, SupervisorError::Unavailable(_)),
        "unexpected: {echo:?}"
    );
    let start = supervisor
        .start()
        .await
        .expect_err("disposed supervisor cannot restart");
    assert!(
        matches!(start, SupervisorError::Unavailable(_)),
        "unexpected: {start:?}"
    );
    let reload = supervisor
        .reload()
        .await
        .expect_err("disposed supervisor cannot reload");
    assert!(
        matches!(reload, SupervisorError::Unavailable(_)),
        "unexpected: {reload:?}"
    );

    wait_until("deactivate log captured", Duration::from_secs(3), || {
        log_messages(&supervisor).contains("demo-plugin deactivated")
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dispose_force_kills_host_blocked_in_deactivate() {
    let temp = TempDir::new("force-kill");
    let mock = MockHost::new();
    let mut config = test_config(&temp);
    config.dispose_timeout = Duration::from_millis(200);
    config.request_timeout = Duration::from_secs(5);
    let supervisor = start_demo(&temp, config, &mock).await;

    let hang = run_demo(&supervisor, "hang-deactivate", None)
        .await
        .expect("hang-deactivate");
    assert_eq!(hang["ok"], true);

    let started = Instant::now();
    supervisor.dispose().await.expect("dispose");
    let elapsed = started.elapsed();
    assert_eq!(supervisor.status().state, ExtensionHostState::Stopped);
    assert!(
        elapsed >= Duration::from_millis(150),
        "dispose must wait for the grace period before force killing; elapsed={elapsed:?}"
    );
    let logs = log_messages(&supervisor);
    assert!(
        logs.contains("dispose timed out; force killing"),
        "expected force kill log: {logs}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn timeouts_and_missing_capability_bridge_fail_closed() {
    let temp = TempDir::new("timeout");
    let mock = MockHost::new();
    let mut config = test_config(&temp);
    config.request_timeout = Duration::from_millis(200);
    let supervisor = start_demo(&temp, config, &mock).await;

    let error = run_demo(&supervisor, "never", None)
        .await
        .expect_err("never command must time out");
    match &error {
        SupervisorError::Timeout { method, timeout_ms } => {
            assert_eq!(method, "executeCommand");
            assert_eq!(*timeout_ms, 200);
        }
        other => panic!("unexpected timeout error: {other:?}"),
    }
    assert_eq!(error.code(), "timeout");
    // Timeout must not wedge the host: later commands still succeed.
    let echo = run_demo(&supervisor, "echo", None)
        .await
        .expect("echo after timeout");
    assert_eq!(echo["command"], "echo");
    supervisor.dispose().await.expect("dispose");

    // No host bridge: capability calls fail closed with host-unavailable.
    let temp2 = TempDir::new("nobridge");
    let declarations = demo_declarations(temp2.path());
    let supervisor2 = start_supervisor(
        &temp2,
        test_config(&temp2),
        Arc::new(UnavailableCapabilityHost),
        declarations,
    )
    .await;
    wait_plugin_active(&supervisor2, "demo-plugin").await;

    let context = run_demo(
        &supervisor2,
        "call-host",
        Some(json!({ "capability": "context.get", "input": {} })),
    )
    .await
    .expect("call-host without bridge");
    assert_eq!(context["ok"], false);
    assert_eq!(context["error"]["code"], "host-unavailable");

    let open_view = run_demo(
        &supervisor2,
        "open-view",
        Some(json!({ "viewId": "panel" })),
    )
    .await
    .expect("open-view without bridge");
    assert_eq!(open_view["ok"], false);
    assert_eq!(open_view["error"]["code"], "host-unavailable");

    // Host-channel views still work without a capability bridge.
    let opened = supervisor2
        .open_view(json!({
            "instanceId": "v",
            "viewId": "demo-plugin/panel",
            "scope": { "kind": "app" }
        }))
        .await
        .expect("openView without bridge");
    assert_eq!(opened["contents"][0]["uri"], "ui://demo-plugin/panel");
    supervisor2.dispose().await.expect("dispose2");
}
