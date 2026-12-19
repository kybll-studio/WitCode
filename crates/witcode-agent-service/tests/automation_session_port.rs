mod common;

use std::time::Duration;

use common::{call_json, ServiceHarness, TestDir, TEST_MODEL, TEST_PROVIDER};
use serde_json::{json, Value as Json};
use witcode_agent_service::{automation_port_for_sessions, HostAutomationPort};
use witcode_tools::{AutomationPort, CoreErrorType, ToolContext};

/// Waits until the session SQLite database accepts a write transaction again
/// (startup migrations use a short fixed busy timeout, so a restarted harness
/// must not race the previous harness's background writer).
async fn wait_until_session_db_writable(dir: &TestDir) {
    let paths = witcode_host::WitcodePaths::with_base_dir(dir.path().join("data"));
    let db_path = paths.session_db_path();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    loop {
        let writable = match rusqlite::Connection::open(&db_path) {
            Ok(conn) => {
                let _ = conn.busy_timeout(Duration::from_millis(0));
                conn.execute_batch("BEGIN IMMEDIATE; ROLLBACK;").is_ok()
            }
            Err(_) => false,
        };
        if writable {
            return;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "session database stayed locked after the turns completed"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn session_resolving_port_uses_identity_and_falls_back_to_persisted_session_row() {
    let dir = TestDir::new("g12-session-port");
    let workspace = dir.path().join("workspace");
    let other = dir.path().join("other-workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    std::fs::create_dir_all(&other).unwrap();
    let ws = workspace.to_string_lossy().to_string();
    let identity = "remote-identity-1";
    let session_id = "ses-g12-port";

    let automation_id;
    {
        let harness = ServiceHarness::new(&dir, None).await;
        let channel = harness.agent();
        let created = call_json(
            &channel,
            "createSession",
            json!({
                "workspacePath": ws,
                "workspaceIdentity": identity,
                "sessionId": session_id,
                "mode": "build",
                "model": {"providerId": TEST_PROVIDER, "modelId": TEST_MODEL}
            }),
        )
        .await;
        assert_eq!(
            created.pointer("/session/sessionId").and_then(Json::as_str),
            Some(session_id)
        );

        let port = automation_port_for_sessions(&harness.service);
        // The ToolContext deliberately points at a different workspace root:
        // the resolver must use the session's workspace (+ identity), never
        // fall back to `workspace_root`.
        let ctx = ToolContext::new(&other, &other, session_id);
        let listed = port
            .list(&ctx)
            .await
            .expect("list via session-resolved workspace");
        assert!(
            listed.is_empty(),
            "new workspace has no automations: {listed:?}"
        );

        let created_automation = port
            .create(
                &json!({
                    "prompt": "port prompt",
                    "title": "port title",
                    "cron": "* * * * *"
                }),
                &ctx,
            )
            .await
            .expect("create via session-resolved workspace");
        assert_eq!(created_automation["workspaceKey"], json!(identity));
        assert_eq!(created_automation["workspaceIdentity"], json!(identity));
        assert_eq!(created_automation["workspacePath"], json!(ws));
        assert_eq!(created_automation["targetTaskId"], json!(session_id));
        automation_id = created_automation["automationId"]
            .as_str()
            .expect("automationId")
            .to_string();

        let listed = port.list(&ctx).await.expect("list after create");
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0]["automationId"], json!(automation_id));

        // Unknown / empty session ids fail closed.
        let unknown_ctx = ToolContext::new(&other, &other, "ses-unknown");
        let unknown_error = port
            .list(&unknown_ctx)
            .await
            .expect_err("unknown session must fail closed");
        assert_eq!(unknown_error.error_type, CoreErrorType::PermissionDenied);
        assert!(
            unknown_error.message.contains("cannot resolve a workspace"),
            "unexpected error message: {}",
            unknown_error.message
        );
        let empty_ctx = ToolContext::new(&other, &other, "   ");
        let empty_error = port
            .list(&empty_ctx)
            .await
            .expect_err("empty session id must fail closed");
        assert_eq!(empty_error.error_type, CoreErrorType::PermissionDenied);

        // A plain unbound port stays fail-closed even when the session is
        // known: resolving sessions is an explicit opt-in, never a fallback.
        let unbound = HostAutomationPort::new(harness.service.paths().tasks_index_db_path());
        let unbound_error = unbound
            .list(&ctx)
            .await
            .expect_err("unbound port must fail closed");
        assert_eq!(unbound_error.error_type, CoreErrorType::PermissionDenied);
        assert!(
            unbound_error.message.contains("not bound to a workspace"),
            "unexpected error message: {}",
            unbound_error.message
        );
    }

    // Cold start: a fresh service has empty in-memory session state, so the
    // resolver must read the persisted `session.directory` + `session.workspace_id`.
    wait_until_session_db_writable(&dir).await;
    {
        let restarted = ServiceHarness::new(&dir, None).await;
        let port = automation_port_for_sessions(&restarted.service);
        let ctx = ToolContext::new(&other, &other, session_id);
        let listed = port
            .list(&ctx)
            .await
            .expect("list via persisted session row");
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0]["automationId"], json!(automation_id));
        assert_eq!(listed[0]["workspaceKey"], json!(identity));

        let unknown_ctx = ToolContext::new(&other, &other, "ses-still-unknown");
        let error = port
            .list(&unknown_ctx)
            .await
            .expect_err("persisted fallback must still fail closed for unknown sessions");
        assert_eq!(error.error_type, CoreErrorType::PermissionDenied);
    }
}
