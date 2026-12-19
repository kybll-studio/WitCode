//! W3 authoritative session-mode wiring + W11 workspace normalization tests.

mod common;

use std::path::Path;
use std::sync::Arc;

use common::mock_server::{
    anthropic_text_sse, anthropic_tool_use_sse, sse_response, AnthropicToolUse, CapturedRequest,
    MockServer,
};
use common::{build_provider_client, ManualBrokerHarness, TEST_MODEL, TEST_PROVIDER};
use rusqlite::Connection;
use serde_json::{json, Value};
use witcode_agent::runtime::ModelRetryPolicy;
use witcode_agent::turn::TurnResultType;
use witcode_agent::types::CollaborationMode as AgentMode;
use witcode_host::{
    AgentProviderResolver, AgentTurnRequest, HostOptions, HostServices, ProviderAdapter,
    StaticProviderResolver, WitcodePaths, WorkspaceAgentRuntime, WorkspaceAgentRuntimeOptions,
};
use witcode_provider::ApiType;
use witcode_tools::CollaborationMode as ToolsMode;
use witcode_v4::runtime::InMemoryRuntime;

fn fast_retry() -> ModelRetryPolicy {
    ModelRetryPolicy {
        initial_delay_ms: 0,
        max_delay_ms: 0,
        ..ModelRetryPolicy::default()
    }
}

fn build_agent_runtime(
    paths: WitcodePaths,
    v4_runtime: Arc<InMemoryRuntime>,
    resolver: Arc<dyn AgentProviderResolver>,
    broker: Arc<dyn witcode_tools::PermissionBroker>,
) -> Arc<WorkspaceAgentRuntime> {
    WorkspaceAgentRuntime::new(WorkspaceAgentRuntimeOptions {
        paths,
        v4_runtime,
        provider_resolver: resolver,
        permission_broker: broker,
        permission_timeout_ms: Some(5_000),
        max_steps: 8,
        model_retry: fast_retry(),
        session_service: None,
        preinstalled_environment: None,
        settings: None,
        preferences_source: None,
        runtime_preferences: None,
    })
    .expect("agent runtime should open its SQLite store")
}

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

fn tool_result_texts(requests: &[CapturedRequest]) -> Vec<String> {
    requests
        .iter()
        .flat_map(|request| {
            request.body["messages"]
                .as_array()
                .cloned()
                .unwrap_or_default()
        })
        .flat_map(|message| message["content"].as_array().cloned().unwrap_or_default())
        .filter(|block| block["type"] == json!("tool_result"))
        .filter_map(|block| match block.get("content") {
            Some(Value::String(text)) => Some(text.clone()),
            Some(Value::Array(parts)) => Some(
                parts
                    .iter()
                    .filter_map(|part| part.get("text").and_then(Value::as_str))
                    .collect::<Vec<_>>()
                    .join("\n"),
            ),
            _ => None,
        })
        .collect()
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

fn host_services(
    dir: &Path,
    server: &MockServer,
    session_id: &str,
    broker: &Arc<dyn witcode_tools::PermissionBroker>,
) -> Arc<HostServices> {
    Arc::new(
        HostServices::with_options(
            HostOptions::new(WitcodePaths::with_base_dir(dir))
                .with_provider_resolver(static_resolver(server, session_id))
                .with_approval_broker(Arc::clone(broker))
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

fn session_workspace_id(paths: &WitcodePaths, session_id: &str) -> Option<String> {
    let conn = Connection::open(paths.session_db_path()).expect("open session db");
    conn.query_row(
        "select workspace_id from session where id = ?1",
        [session_id],
        |row| row.get(0),
    )
    .ok()
}

// ---------------------------------------------------------------------------
// W3-a: Plan turn, ExitPlanMode followed by Write in the SAME turn
// ---------------------------------------------------------------------------

#[tokio::test]
async fn plan_turn_exit_then_write_in_same_turn_uses_new_mode_and_persists() {
    let dir = tempfile::tempdir().unwrap();
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let target = workspace.join("after-exit.txt");
    let session_id = "ses-mode-plan-exit";

    let server = MockServer::spawn(vec![
        sse_response(anthropic_tool_use_sse(
            &[],
            &[AnthropicToolUse::new(
                "toolu_exit_1",
                "ExitPlanMode",
                json!({"plan": "1. implement"}),
            )],
            10,
            5,
        )),
        sse_response(anthropic_tool_use_sse(
            &[],
            &[write_tool_use(
                "toolu_write_1",
                &target,
                "written after exit\n",
            )],
            10,
            5,
        )),
        sse_response(anthropic_text_sse(&["built"], 10, 4)),
    ])
    .await;

    let broker = ManualBrokerHarness::allow_all();
    let agent = build_agent_runtime(
        WitcodePaths::with_base_dir(dir.path()),
        Arc::new(InMemoryRuntime::with_defaults()),
        static_resolver(&server, session_id),
        broker.broker_trait(),
    );
    let result = agent
        .run_turn(
            AgentTurnRequest::new(workspace.clone(), session_id, "exit plan and write")
                .with_model(TEST_PROVIDER, TEST_MODEL)
                .with_mode(AgentMode::Plan),
        )
        .await
        .expect("turn should succeed");
    assert_eq!(result.outcome.result_type, TurnResultType::Success);
    assert_eq!(
        std::fs::read_to_string(&target).expect("write must succeed after ExitPlanMode"),
        "written after exit\n"
    );
    let requests = server.finish().await;
    let results = tool_result_texts(&requests).join("\n---\n");
    assert!(results.contains("\"approved\":true"), "{results}");
    assert!(results.contains("\"mode\":\"build\""), "{results}");
    assert!(
        results.contains("File created successfully"),
        "Write tool result after ExitPlanMode must succeed: {results}"
    );
    let snapshot = result.snapshot.expect("snapshot");
    assert_eq!(snapshot.config.mode, "build");
    assert_eq!(snapshot.config.plan_enabled, Some(false));

    let write_requests: Vec<_> = broker
        .requests()
        .into_iter()
        .filter(|request| request.tool_name == "Write")
        .collect();
    assert!(
        write_requests
            .iter()
            .all(|request| request.mode == ToolsMode::Build),
        "outer approval gate must evaluate Write in the new Build mode: {write_requests:?}"
    );
}

// ---------------------------------------------------------------------------
// W3-b: Build turn, EnterPlanMode followed by Write in the SAME turn
// ---------------------------------------------------------------------------

#[tokio::test]
async fn build_turn_enter_plan_then_write_is_denied_without_broker_ask() {
    let dir = tempfile::tempdir().unwrap();
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let target = workspace.join("blocked-in-plan.txt");
    let session_id = "ses-mode-enter-plan";

    let server = MockServer::spawn(vec![
        sse_response(anthropic_tool_use_sse(
            &[],
            &[AnthropicToolUse::new(
                "toolu_enter_1",
                "EnterPlanMode",
                json!({}),
            )],
            10,
            5,
        )),
        sse_response(anthropic_tool_use_sse(
            &[],
            &[write_tool_use(
                "toolu_write_2",
                &target,
                "must not be written\n",
            )],
            10,
            5,
        )),
        sse_response(anthropic_text_sse(&["blocked"], 10, 4)),
    ])
    .await;

    let broker = ManualBrokerHarness::allow_all();
    let agent = build_agent_runtime(
        WitcodePaths::with_base_dir(dir.path()),
        Arc::new(InMemoryRuntime::with_defaults()),
        static_resolver(&server, session_id),
        broker.broker_trait(),
    );
    let result = agent
        .run_turn(
            AgentTurnRequest::new(workspace.clone(), session_id, "enter plan and write")
                .with_model(TEST_PROVIDER, TEST_MODEL)
                .with_mode(AgentMode::Build),
        )
        .await
        .expect("turn should complete with denied tool");
    assert_eq!(result.outcome.result_type, TurnResultType::Success);
    assert!(
        !target.exists(),
        "Write after EnterPlanMode must never touch the workspace"
    );
    let requests = server.finish().await;
    let results = tool_result_texts(&requests).join("\n---\n");
    assert!(results.contains("\"mode\":\"plan\""), "{results}");
    assert!(
        results.contains("Plan mode only allows read-only")
            || results.to_lowercase().contains("plan mode"),
        "Write tool result must report plan-mode denial: {results}"
    );
    let snapshot = result.snapshot.expect("snapshot");
    assert_eq!(snapshot.config.mode, "plan");
    assert_eq!(snapshot.config.plan_enabled, Some(true));
    assert!(
        broker
            .requests()
            .iter()
            .all(|request| request.tool_name != "Write"),
        "plan-mode denial must happen before any broker approval ask: {:?}",
        broker.requests()
    );
}

// ---------------------------------------------------------------------------
// W3-c: cross-turn authoritative mode through WitCodeSessionService + V4/DB
// ---------------------------------------------------------------------------

#[tokio::test]
async fn cross_turn_mode_is_authoritative_across_service_v4_snapshot_and_db() {
    let dir = tempfile::tempdir().unwrap();
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let blocked = workspace.join("blocked.txt");
    let after_exit = workspace.join("after-exit.txt");
    let session_id = "ses-mode-authority";

    let server = MockServer::spawn(vec![
        // Turn 1: EnterPlanMode -> text
        sse_response(anthropic_tool_use_sse(
            &[],
            &[AnthropicToolUse::new(
                "toolu_a_enter",
                "EnterPlanMode",
                json!({}),
            )],
            10,
            5,
        )),
        sse_response(anthropic_text_sse(&["entered"], 10, 4)),
        // Turn 2: Write (must be denied because authoritative mode is plan)
        sse_response(anthropic_tool_use_sse(
            &[],
            &[write_tool_use("toolu_a_write_blocked", &blocked, "no\n")],
            10,
            5,
        )),
        sse_response(anthropic_text_sse(&["still planning"], 10, 4)),
        // Turn 3: ExitPlanMode -> Write -> text
        sse_response(anthropic_tool_use_sse(
            &[],
            &[AnthropicToolUse::new(
                "toolu_a_exit",
                "ExitPlanMode",
                json!({"plan": "1. done"}),
            )],
            10,
            5,
        )),
        sse_response(anthropic_tool_use_sse(
            &[],
            &[write_tool_use("toolu_a_write_ok", &after_exit, "built\n")],
            10,
            5,
        )),
        sse_response(anthropic_text_sse(&["built"], 10, 4)),
    ])
    .await;

    let broker = ManualBrokerHarness::allow_all();
    let services = host_services(dir.path(), &server, session_id, &broker.broker_trait());
    let paths = services.paths.clone();

    // Turn 1 (Build -> EnterPlanMode).
    let turn1 = services
        .agent
        .run_turn(
            AgentTurnRequest::new(workspace.clone(), session_id, "enter plan")
                .with_model(TEST_PROVIDER, TEST_MODEL)
                .with_mode(AgentMode::Build),
        )
        .await
        .expect("turn 1");
    assert_eq!(turn1.outcome.result_type, TurnResultType::Success);
    assert_eq!(turn1.snapshot.as_ref().unwrap().config.mode, "plan");
    let snapshot = services
        .agent
        .conversation_snapshot(session_id)
        .await
        .expect("live snapshot after turn 1");
    assert_eq!(snapshot.config.mode, "plan");
    assert_eq!(snapshot.config.plan_enabled, Some(true));
    assert_eq!(
        session_permission(&paths, session_id).as_deref(),
        Some(json!({"mode": "plan"}).to_string().as_str()),
        "session service set_mode must persist the new authoritative mode"
    );

    // Turn 2: caller still passes the stale Build mode; the snapshot/service
    // Plan mode is authoritative, so Write must be denied without a broker ask.
    let turn2 = services
        .agent
        .run_turn(
            AgentTurnRequest::new(workspace.clone(), session_id, "write while plan")
                .with_model(TEST_PROVIDER, TEST_MODEL)
                .with_mode(AgentMode::Build),
        )
        .await
        .expect("turn 2");
    assert!(!blocked.exists(), "Plan mode must block Write across turns");
    assert_eq!(turn2.snapshot.as_ref().unwrap().config.mode, "plan");
    assert!(
        broker
            .requests()
            .iter()
            .all(|request| request.tool_name != "Write"),
        "cross-turn plan-mode denial must not ask the broker"
    );
    assert_eq!(
        session_permission(&paths, session_id).as_deref(),
        Some(json!({"mode": "plan"}).to_string().as_str())
    );

    // Turn 3: ExitPlanMode -> Write in the same turn, then verify both the V4
    // snapshot and the persisted session row converge on build.
    let turn3 = services
        .agent
        .run_turn(
            AgentTurnRequest::new(workspace.clone(), session_id, "exit and write")
                .with_model(TEST_PROVIDER, TEST_MODEL)
                .with_mode(AgentMode::Build),
        )
        .await
        .expect("turn 3");
    assert_eq!(
        std::fs::read_to_string(&after_exit).expect("write after exit"),
        "built\n"
    );
    assert_eq!(turn3.snapshot.as_ref().unwrap().config.mode, "build");
    let snapshot = services
        .agent
        .conversation_snapshot(session_id)
        .await
        .expect("live snapshot after turn 3");
    assert_eq!(snapshot.config.mode, "build");
    assert_eq!(snapshot.config.plan_enabled, Some(false));
    assert_eq!(
        session_permission(&paths, session_id).as_deref(),
        Some(json!({"mode": "build"}).to_string().as_str())
    );
    assert!(
        broker
            .requests()
            .iter()
            .any(|request| request.tool_name == "Write" && request.mode == ToolsMode::Build),
        "Write after ExitPlanMode must be approved in Build mode"
    );

    let requests = server.finish().await;
    let results = tool_result_texts(&requests).join("\n---\n");
    assert!(
        results.contains("Plan mode only allows read-only"),
        "{results}"
    );
    assert!(results.contains("File created successfully"), "{results}");
}

// ---------------------------------------------------------------------------
// W11: whitespace workspace path/identity normalization
// ---------------------------------------------------------------------------

#[tokio::test]
async fn whitespace_workspace_path_and_identity_are_trimmed_consistently() {
    let dir = tempfile::tempdir().unwrap();
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let workspace_text = workspace.to_string_lossy().to_string();
    let padded_path = std::path::PathBuf::from(format!("  {workspace_text}  "));
    let session_id = "ses-whitespace";

    let server = MockServer::spawn(vec![sse_response(anthropic_text_sse(&["hi"], 10, 4))]).await;
    let broker = ManualBrokerHarness::allow_all();
    let services = host_services(dir.path(), &server, session_id, &broker.broker_trait());
    let paths = services.paths.clone();

    let info = services
        .agent
        .open_session(
            padded_path.clone(),
            Some("  ws-identity  "),
            format!("  {session_id}  ").as_str(),
            AgentMode::Build,
        )
        .await
        .expect("open session with padded workspace");
    assert_eq!(info.session_id, session_id);
    assert_eq!(info.workspace_key, "ws-identity");
    assert_eq!(info.workspace_path, workspace);

    // A padded request must bind to the same normalized session/workspace
    // (no "already bound to workspace" mismatch).
    let result = services
        .agent
        .run_turn(
            AgentTurnRequest::new(padded_path, session_id, "hello")
                .with_workspace_identity("  ws-identity  ")
                .with_model(TEST_PROVIDER, TEST_MODEL),
        )
        .await
        .expect("turn with padded workspace and identity");
    assert_eq!(result.workspace_key, "ws-identity");
    assert_eq!(result.snapshot.unwrap().config.mode, "build");
    assert_eq!(
        session_workspace_id(&paths, session_id).as_deref(),
        Some("ws-identity")
    );
    // Session service trim semantics agree with the host.
    let listed = services
        .session_service
        .list_sessions(&json!({
            "workspacePath": format!("  {workspace_text}  "),
            "workspaceIdentity": "  ws-identity  ",
        }))
        .await
        .expect("listSessions");
    let ids: Vec<&str> = listed
        .as_array()
        .expect("array")
        .iter()
        .filter_map(|entry| entry["sessionId"].as_str())
        .collect();
    assert_eq!(ids, vec![session_id]);

    let requests = server.finish().await;
    assert_eq!(requests.len(), 1);
    let messages = requests[0].body["messages"].as_array().expect("messages");
    assert_eq!(messages.len(), 1);
}
