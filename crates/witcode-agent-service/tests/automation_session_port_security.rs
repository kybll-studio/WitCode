//! Security tests for the session-resolving automation port (W3-M6 / W3-L1):
//! - soft-deleted persisted session rows never authorize automation tools,
//!   even when a stale in-memory mapping still exists;
//! - storage failures are surfaced as `StorageError`, not folded into
//!   `PermissionDenied`.
//!
//! Both scenarios run sequentially inside one test function so the session DB
//! migration/writer timing of a restarted harness is never raced by another
//! harness in the same test binary.

mod common;

use std::time::Duration;

use common::{call_json, ServiceHarness, TestDir, TEST_MODEL, TEST_PROVIDER};
use serde_json::{json, Value as Json};
use witcode_agent_service::automation_port_for_sessions;
use witcode_tools::{CoreErrorType, ToolContext};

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

async fn create_identity_session(
    channel: &witcode_rpc::Channel,
    ws: &str,
    identity: &str,
    session_id: &str,
) {
    let created = call_json(
        channel,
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
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn soft_deleted_sessions_and_storage_errors_fail_closed() {
    // ── 1) Soft-deleted session with stale in-memory mapping ──────────────
    {
        let dir = TestDir::new("g12-session-soft-deleted");
        let workspace = dir.path().join("workspace");
        let other = dir.path().join("other-workspace");
        std::fs::create_dir_all(&workspace).unwrap();
        std::fs::create_dir_all(&other).unwrap();
        let ws = workspace.to_string_lossy().to_string();
        let session_id = "ses-g12-soft-deleted";

        let harness = ServiceHarness::new(&dir, None).await;
        let channel = harness.agent();
        create_identity_session(&channel, &ws, "remote-soft-delete", session_id).await;
        let port = automation_port_for_sessions(&harness.service);
        let ctx = ToolContext::new(&other, &other, session_id);
        // Sanity: live session resolves and lists.
        port.list(&ctx).await.expect("live session resolves");

        wait_until_session_db_writable(&dir).await;
        let session_db = harness.service.paths().session_db_path();
        {
            let conn = rusqlite::Connection::open(&session_db).expect("open session db");
            conn.busy_timeout(Duration::from_secs(5)).unwrap();
            let changed = conn
                .execute(
                    "UPDATE session SET time_deleted = 1700000000000 WHERE id = ?1",
                    rusqlite::params![session_id],
                )
                .expect("soft delete session");
            assert_eq!(changed, 1, "session row must exist before soft delete");
        }

        // The in-memory mapping still exists in this service instance, but the
        // resolver must reject soft-deleted persisted rows authoritatively.
        let error = port
            .list(&ctx)
            .await
            .expect_err("soft-deleted session must not authorize automation tools");
        assert_eq!(error.error_type, CoreErrorType::PermissionDenied);
        assert!(
            error.message.contains("cannot resolve a workspace"),
            "unexpected error: {}",
            error.message
        );

        // Cold start (no in-memory state at all) stays fail-closed too.
        wait_until_session_db_writable(&dir).await;
        let restarted = ServiceHarness::new(&dir, None).await;
        let restarted_port = automation_port_for_sessions(&restarted.service);
        let error = restarted_port
            .list(&ctx)
            .await
            .expect_err("soft-deleted session must stay rejected after restart");
        assert_eq!(error.error_type, CoreErrorType::PermissionDenied);
    }

    // ── 2) Storage failure is surfaced as StorageError, not PermissionDenied ──
    {
        let dir = TestDir::new("g12-session-storage-error");
        let workspace = dir.path().join("workspace");
        let other = dir.path().join("other-workspace");
        std::fs::create_dir_all(&workspace).unwrap();
        std::fs::create_dir_all(&other).unwrap();
        let ws = workspace.to_string_lossy().to_string();
        let session_id = "ses-g12-storage-error";

        let harness = ServiceHarness::new(&dir, None).await;
        let channel = harness.agent();
        create_identity_session(&channel, &ws, "remote-storage-error", session_id).await;
        wait_until_session_db_writable(&dir).await;
        let session_db = harness.service.paths().session_db_path();
        {
            let conn = rusqlite::Connection::open(&session_db).expect("open session db");
            conn.busy_timeout(Duration::from_secs(5)).unwrap();
            conn.execute_batch("DROP TABLE session;")
                .expect("break session table to simulate a storage failure");
        }

        let port = automation_port_for_sessions(&harness.service);
        let ctx = ToolContext::new(&other, &other, session_id);
        let error = port
            .list(&ctx)
            .await
            .expect_err("storage failure must fail closed");
        assert_eq!(
            error.error_type,
            CoreErrorType::StorageError,
            "storage failures must not be folded into PermissionDenied: {}",
            error.message
        );
        assert!(
            error.message.contains("session") || error.message.contains("database"),
            "unexpected error message: {}",
            error.message
        );
    }
}
