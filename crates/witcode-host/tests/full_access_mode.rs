//! QA-009: an explicit "Full access" (yolo) submission must actually run in
//! Yolo mode instead of being silently downgraded to a stale Build snapshot.

mod common;

use std::path::Path;
use std::sync::Arc;

use common::mock_server::{
    anthropic_text_sse, anthropic_tool_use_sse, sse_response, AnthropicToolUse, MockServer,
};
use common::{build_provider_client, ManualBrokerHarness, TEST_MODEL, TEST_PROVIDER};
use rusqlite::Connection;
use serde_json::json;
use witcode_agent::turn::TurnResultType;
use witcode_agent::types::CollaborationMode as AgentMode;
use witcode_host::{
    AgentProviderResolver, AgentTurnRequest, HostOptions, HostServices, ProviderAdapter,
    StaticProviderResolver, WitcodePaths,
};
use witcode_provider::ApiType;
use witcode_tools::PermissionBroker;

fn static_resolver(server: &MockServer, session_id: &str) -> Arc<dyn AgentProviderResolver> {
    let client = build_provider_client(
        ApiType::AnthropicMessages,
        &server.base_url,
        TEST_MODEL,
        session_id,
    );
    Arc::new(StaticProviderResolver::new(
        Arc::new(ProviderAdapter::new(client)),
        TEST_PROVIDER,
        TEST_MODEL,
    ))
}

fn host_services(
    dir: &Path,
    server: &MockServer,
    session_id: &str,
    broker: Arc<dyn PermissionBroker>,
) -> Arc<HostServices> {
    Arc::new(
        HostServices::with_options(
            HostOptions::new(WitcodePaths::with_base_dir(dir))
                .with_provider_resolver(static_resolver(server, session_id))
                .with_approval_broker(broker)
                .with_client_endpoint_origin("http://127.0.0.1:9"),
        )
        .expect("host services"),
    )
}

fn session_permission(paths: &WitcodePaths, session_id: &str) -> Option<String> {
    let conn = Connection::open(paths.session_db_path()).expect("open session db");
    conn.query_row(
        "select permission from session where id = ?1",
        [session_id],
        |row| row.get(0),
    )
    .ok()
}

fn write_tool_use(id: &str, path: &Path, content: &str) -> AnthropicToolUse {
    AnthropicToolUse::new(
        id,
        "Write",
        json!({
            "file_path": path.to_string_lossy().to_string(),
            "content": content,
        }),
    )
}

async fn create_build_session(services: &HostServices, workspace: &Path, session_id: &str) {
    services
        .session_service
        .create_session(&json!({
            "workspacePath": workspace.to_string_lossy().to_string(),
            "sessionId": session_id,
            "persistence": "immediate",
            "mode": "build",
            "model": {"providerId": TEST_PROVIDER, "modelId": TEST_MODEL}
        }))
        .await
        .expect("create build session");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn explicit_full_access_allows_write_and_edit_without_broker_and_persists() {
    let dir = tempfile::tempdir().unwrap();
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let target = workspace.join("full-access.txt");
    let target_text = target.to_string_lossy().to_string();
    let session_id = "ses-full-access-yolo";

    let server = MockServer::spawn(vec![
        sse_response(anthropic_tool_use_sse(
            &[],
            &[write_tool_use("toolu_fa_write", &target, "before\n")],
            10,
            5,
        )),
        sse_response(anthropic_tool_use_sse(
            &[],
            &[AnthropicToolUse::new(
                "toolu_fa_read",
                "Read",
                json!({ "file_path": target_text }),
            )],
            10,
            5,
        )),
        sse_response(anthropic_tool_use_sse(
            &[],
            &[AnthropicToolUse::new(
                "toolu_fa_edit",
                "Edit",
                json!({
                    "file_path": target_text,
                    "old_string": "before",
                    "new_string": "after",
                }),
            )],
            10,
            5,
        )),
        sse_response(anthropic_text_sse(&["full access done"], 10, 4)),
    ])
    .await;

    let broker = ManualBrokerHarness::allow_all();
    let services = host_services(dir.path(), &server, session_id, broker.broker_trait());
    let paths = services.paths.clone();
    create_build_session(&services, &workspace, session_id).await;
    assert_eq!(
        session_permission(&paths, session_id).as_deref(),
        Some(json!({"mode": "build"}).to_string().as_str()),
        "draft/pre-created session starts in build before the user switches to Full access"
    );

    let result = services
        .agent
        .run_turn(
            AgentTurnRequest::new(workspace.clone(), session_id, "write and edit a file")
                .with_model(TEST_PROVIDER, TEST_MODEL)
                .with_mode(AgentMode::Yolo)
                .with_source_command_id("cmd-ui-full-access"),
        )
        .await
        .expect("turn should succeed");
    assert_eq!(result.outcome.result_type, TurnResultType::Success);
    assert_eq!(
        std::fs::read_to_string(&target).expect("Write+Edit must land on disk"),
        "after\n"
    );
    let requests = broker.requests();
    assert!(
        requests.is_empty(),
        "Full access must allow Write/Edit without asking the permission broker: {requests:?}"
    );

    let snapshot = result.snapshot.as_ref().expect("snapshot");
    assert_eq!(snapshot.config.mode, "yolo");
    assert_eq!(snapshot.config.plan_enabled, Some(false));
    let turn_started = result
        .v4_events
        .iter()
        .find(|event| event.event_type == "turn_started")
        .expect("turn_started event");
    assert_eq!(turn_started.payload["mode"], json!("yolo"));
    assert_eq!(turn_started.payload["planEnabled"], json!(false));
    assert_eq!(turn_started.payload["intent"]["mode"], json!("yolo"));
    assert_eq!(
        session_permission(&paths, session_id).as_deref(),
        Some(json!({"mode": "yolo"}).to_string().as_str()),
        "the explicit mode must be persisted to the session service/DB"
    );

    let provider_requests = server.finish().await;
    assert_eq!(provider_requests.len(), 4);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn explicit_full_access_clears_stale_plan_flag_and_allows_write() {
    let dir = tempfile::tempdir().unwrap();
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let target = workspace.join("after-plan.txt");
    let session_id = "ses-full-access-over-plan";

    let server = MockServer::spawn(vec![
        sse_response(anthropic_tool_use_sse(
            &[],
            &[write_tool_use("toolu_fa_plan_write", &target, "written\n")],
            10,
            5,
        )),
        sse_response(anthropic_text_sse(&["done"], 10, 4)),
    ])
    .await;

    let broker = ManualBrokerHarness::allow_all();
    let services = host_services(dir.path(), &server, session_id, broker.broker_trait());
    let paths = services.paths.clone();
    services
        .session_service
        .create_session(&json!({
            "workspacePath": workspace.to_string_lossy().to_string(),
            "sessionId": session_id,
            "persistence": "immediate",
            "mode": "plan",
            "model": {"providerId": TEST_PROVIDER, "modelId": TEST_MODEL}
        }))
        .await
        .expect("create plan session");
    let before = services
        .v4_runtime
        .snapshot(session_id)
        .await
        .expect("plan snapshot");
    assert_eq!(before.config.mode, "plan");
    assert_eq!(before.config.plan_enabled, Some(true));

    let result = services
        .agent
        .run_turn(
            AgentTurnRequest::new(workspace.clone(), session_id, "write after plan")
                .with_model(TEST_PROVIDER, TEST_MODEL)
                .with_mode(AgentMode::Yolo)
                .with_source_command_id("cmd-ui-full-access-after-plan"),
        )
        .await
        .expect("turn should succeed");
    assert_eq!(result.outcome.result_type, TurnResultType::Success);
    assert_eq!(
        std::fs::read_to_string(&target).expect("Write must land"),
        "written\n"
    );
    let requests = broker.requests();
    assert!(
        requests.is_empty(),
        "switching to Full access from Plan must not keep asking: {requests:?}"
    );
    let snapshot = result.snapshot.as_ref().expect("snapshot");
    assert_eq!(snapshot.config.mode, "yolo");
    assert_eq!(
        snapshot.config.plan_enabled,
        Some(false),
        "stale planEnabled=true must not keep Yolo disabled"
    );
    assert_eq!(
        session_permission(&paths, session_id).as_deref(),
        Some(json!({"mode": "yolo"}).to_string().as_str())
    );
    server.finish().await;
}
