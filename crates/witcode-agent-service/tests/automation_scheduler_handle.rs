//! Scheduler host-integration tests for W3-H1 / W3-L6:
//! - starting the scheduler with an explicit runtime handle from a thread that
//!   is NOT inside a Tokio runtime context (mirrors Tauri's synchronous
//!   `.setup` initialization);
//! - the first scheduler tick is delayed by one poll interval so host assembly
//!   can complete before due automations run.

use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::json;
use tempfile::TempDir;
use witcode_agent_service::{
    spawn_automation_scheduler, spawn_automation_scheduler_with_handle, AutomationCreateRequest,
    AutomationStore, AutomationWorkspace, SqliteAutomationStore, WitCodeAgentService,
};
use witcode_host::{HostOptions, HostServices, WitcodePaths};

#[test]
fn explicit_handle_starts_scheduler_outside_tokio_context_and_delays_first_tick() {
    let dir = TempDir::new().expect("tempdir");
    let data_dir = dir.path().join("data");
    std::fs::create_dir_all(&data_dir).expect("data dir");
    let paths = WitcodePaths::with_base_dir(data_dir);
    let host = Arc::new(
        HostServices::with_options(
            HostOptions::new(paths.clone())
                .with_client_endpoint_origin("http://127.0.0.1:9")
                .with_client_request_timeout(Duration::from_millis(200))
                .with_permission_timeout_ms(Some(5_000)),
        )
        .expect("host services start"),
    );
    let service = WitCodeAgentService::new(host);

    // Prepare a due automation row that claim_due deterministically quarantines
    // (invalid workspace path) without needing a provider/model turn.
    let store = SqliteAutomationStore::new(paths.tasks_index_db_path());
    let workspace_path = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace_path).expect("workspace dir");
    let workspace = AutomationWorkspace::new(workspace_path.to_string_lossy().to_string(), None)
        .expect("workspace");
    let created = store
        .create(&AutomationCreateRequest::new(
            workspace,
            json!({"prompt": "due", "title": "Due", "cronExpr": "* * * * *"}),
        ))
        .expect("create due automation");
    let automation_id = created["automationId"].as_str().unwrap().to_string();
    {
        let conn = rusqlite::Connection::open(paths.tasks_index_db_path()).expect("open db");
        conn.execute(
            "UPDATE automations SET next_run_at = 0, workspace_path = '   ' WHERE automation_id = ?1",
            rusqlite::params![automation_id],
        )
        .expect("force due malformed row");
    }

    // Standard test threads are not inside a Tokio runtime context.
    assert!(
        tokio::runtime::Handle::try_current().is_err(),
        "test thread must not be inside a Tokio runtime context"
    );
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("tokio runtime");
    let handle = runtime.handle().clone();
    assert!(
        tokio::runtime::Handle::try_current().is_err(),
        "building a runtime handle must not enter its context"
    );

    // The context-dependent convenience wrapper cannot start here and logs a
    // warning; the explicit-handle entry point must start the loop.
    assert!(
        spawn_automation_scheduler(&service).is_none(),
        "try_current-based spawn cannot work outside a runtime context"
    );

    let poll_interval = Duration::from_millis(1_000);
    let scheduler_handle = spawn_automation_scheduler_with_handle(&handle, &service, poll_interval);

    // The spawned task starts promptly on the explicit runtime and marks the
    // service, even though the caller's thread has no Tokio context.
    let start_deadline = Instant::now() + Duration::from_secs(5);
    while !service.automation_scheduler_started() {
        assert!(
            Instant::now() < start_deadline,
            "scheduler task did not start from explicit handle outside Tokio context"
        );
        std::thread::sleep(Duration::from_millis(10));
    }

    // First tick is delayed by one poll interval: shortly after startup the due
    // row must still be untouched.
    std::thread::sleep(Duration::from_millis(200));
    let record = store
        .list_all()
        .expect("list automations")
        .into_iter()
        .find(|record| record["automationId"] == json!(automation_id))
        .expect("automation record");
    assert_eq!(
        record["lifecycleStatus"],
        json!("active"),
        "first tick must not run immediately during host assembly"
    );
    assert!(record.get("lastError").is_none());

    // Once the poll interval elapses the scheduler loop claims due rows and
    // quarantines the malformed automation.
    let deadline = Instant::now() + Duration::from_secs(8);
    loop {
        let record = store
            .list_all()
            .expect("list automations")
            .into_iter()
            .find(|record| record["automationId"] == json!(automation_id))
            .expect("automation record");
        if record["lifecycleStatus"] == json!("failed") {
            assert_eq!(record["enabled"], json!(false));
            assert!(
                record["lastError"]
                    .as_str()
                    .is_some_and(|message| message.contains("workspace")),
                "unexpected lastError: {}",
                record["lastError"]
            );
            break;
        }
        assert!(
            Instant::now() < deadline,
            "scheduler did not claim the due automation after the initial poll delay: {record}"
        );
        std::thread::sleep(Duration::from_millis(25));
    }

    scheduler_handle.abort();
    drop(service);
    drop(runtime);
}
