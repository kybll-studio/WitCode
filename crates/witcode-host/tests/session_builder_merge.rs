//! G13-b host wiring tests: `WitCodeSessionService::ensure_session_for_turn` is
//! the single session-creation authority when `HostServices` constructs the
//! agent runtime, the legacy `register_session` fallback is skipped, and cold
//! recovery / deferred drafts / pre-created rows all land on complete rows.

mod common;

use std::path::Path;
use std::sync::Arc;

use common::mock_server::{anthropic_text_sse, sse_response, MockServer};
use common::{build_provider_client, TEST_MODEL, TEST_PROVIDER};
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
use witcode_v4::runtime::InMemoryRuntime;

fn fast_retry() -> ModelRetryPolicy {
    ModelRetryPolicy {
        initial_delay_ms: 0,
        max_delay_ms: 0,
        ..ModelRetryPolicy::default()
    }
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

fn model_selection(provider: &str, model: &str) -> Value {
    json!({ "providerId": provider, "modelId": model })
}

async fn text_server(reply: &str) -> MockServer {
    MockServer::spawn(vec![sse_response(anthropic_text_sse(&[reply], 10, 4))]).await
}

fn host_services(dir: &Path, server: &MockServer, session_id: &str) -> Arc<HostServices> {
    let services = HostServices::with_options(
        HostOptions::new(WitcodePaths::with_base_dir(dir))
            .with_provider_resolver(static_resolver(server, session_id))
            .with_client_endpoint_origin("http://127.0.0.1:9"),
    )
    .expect("host services should start");
    Arc::new(services)
}

fn build_legacy_agent_runtime(
    paths: WitcodePaths,
    v4_runtime: Arc<InMemoryRuntime>,
    resolver: Arc<dyn AgentProviderResolver>,
) -> Arc<WorkspaceAgentRuntime> {
    WorkspaceAgentRuntime::new(WorkspaceAgentRuntimeOptions {
        paths,
        v4_runtime,
        provider_resolver: resolver,
        permission_broker: Arc::new(witcode_tools::DenyPermissionBroker),
        permission_timeout_ms: Some(5_000),
        max_steps: 8,
        model_retry: fast_retry(),
        session_service: None,
        preinstalled_environment: None,
        settings: None,
        preferences_source: None,
        runtime_preferences: None,
    })
    .expect("legacy runtime should open its SQLite store")
}

// ---------------------------------------------------------------------------
// SQLite session database views (the real witcode-storage / witcode-session DB)
// ---------------------------------------------------------------------------

fn open_db(paths: &WitcodePaths) -> Connection {
    Connection::open(paths.session_db_path()).expect("open session database")
}

#[derive(Debug, Clone, PartialEq)]
struct SessionRow {
    project_id: String,
    workspace_id: Option<String>,
    parent_id: Option<String>,
    trace_id: Option<String>,
    task_type: Option<String>,
    title: String,
    title_source: Option<String>,
    version: String,
    permission: Option<String>,
}

fn session_row(paths: &WitcodePaths, session_id: &str) -> Option<SessionRow> {
    let conn = open_db(paths);
    conn.query_row(
        "select project_id, workspace_id, parent_id, trace_id, task_type, title, \
         title_source, version, permission from session where id = ?1",
        [session_id],
        |row| {
            Ok(SessionRow {
                project_id: row.get(0)?,
                workspace_id: row.get(1)?,
                parent_id: row.get(2)?,
                trace_id: row.get(3)?,
                task_type: row.get(4)?,
                title: row.get(5)?,
                title_source: row.get(6)?,
                version: row.get(7)?,
                permission: row.get(8)?,
            })
        },
    )
    .ok()
}

fn session_count(paths: &WitcodePaths, session_id: &str) -> i64 {
    let conn = open_db(paths);
    conn.query_row(
        "select count(*) from session where id = ?1",
        [session_id],
        |row| row.get(0),
    )
    .unwrap_or(-1)
}

fn total_session_count(paths: &WitcodePaths) -> i64 {
    let conn = open_db(paths);
    conn.query_row("select count(*) from session", [], |row| row.get(0))
        .unwrap_or(-1)
}

fn entries(paths: &WitcodePaths, session_id: &str) -> Vec<(String, Value)> {
    let conn = open_db(paths);
    let mut statement = conn
        .prepare("select type, data from session_entry where session_id = ?1 order by type")
        .unwrap();
    let rows = statement
        .query_map([session_id], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })
        .unwrap();
    rows.map(|row| {
        let (type_name, data) = row.unwrap();
        (type_name, serde_json::from_str::<Value>(&data).unwrap())
    })
    .collect()
}

fn events(paths: &WitcodePaths, session_id: &str) -> Vec<(i64, String, Value)> {
    let conn = open_db(paths);
    // The legacy inline fallback path never initializes the witcode-session
    // tables, so a missing table means "no session-service events".
    let Ok(mut statement) = conn.prepare(
        "select seq, type, payload from witcode_session_events where session_id = ?1 order by seq",
    ) else {
        return Vec::new();
    };
    let rows = statement
        .query_map([session_id], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, Option<String>>(2)?,
            ))
        })
        .unwrap();
    rows.map(|row| {
        let (seq, type_name, payload) = row.unwrap();
        let payload = payload
            .map(|text| serde_json::from_str::<Value>(&text).unwrap())
            .unwrap_or(Value::Null);
        (seq, type_name, payload)
    })
    .collect()
}

#[derive(Debug, Clone)]
struct RuntimeMeta {
    state_revision: i64,
    event_seq: i64,
    closed: i64,
    v4_snapshot: Option<Value>,
}

fn runtime_meta(paths: &WitcodePaths, session_id: &str) -> Option<RuntimeMeta> {
    let conn = open_db(paths);
    conn.query_row(
        "select state_revision, event_seq, closed, v4_snapshot from witcode_session_runtime \
         where session_id = ?1",
        [session_id],
        |row| {
            let snapshot: Option<String> = row.get(3)?;
            Ok(RuntimeMeta {
                state_revision: row.get(0)?,
                event_seq: row.get(1)?,
                closed: row.get(2)?,
                v4_snapshot: snapshot.map(|text| serde_json::from_str::<Value>(&text).unwrap()),
            })
        },
    )
    .ok()
}

async fn live_snapshot_json(services: &HostServices, session_id: &str) -> Value {
    let snapshot = services
        .agent
        .conversation_snapshot(session_id)
        .await
        .expect("live V4 snapshot");
    serde_json::to_value(snapshot).expect("serialize snapshot")
}

async fn live_snapshot_seq(services: &HostServices, session_id: &str) -> i64 {
    services
        .agent
        .conversation_snapshot(session_id)
        .await
        .expect("live V4 snapshot")
        .seq
}

// ---------------------------------------------------------------------------
// H1: new session through run_turn (single creation authority)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn run_turn_creates_complete_session_through_session_service() {
    let dir = tempfile::tempdir().unwrap();
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let workspace_str = workspace.to_string_lossy().to_string();
    let session_id = "ses-g13-new";
    let server = text_server("Hello from the new session.").await;
    let services = host_services(dir.path(), &server, session_id);
    let paths = services.paths.clone();

    let result = services
        .agent
        .run_turn(
            AgentTurnRequest::new(workspace.clone(), session_id, "hello")
                .with_workspace_identity("ws-g13")
                .with_model(TEST_PROVIDER, TEST_MODEL),
        )
        .await
        .expect("turn should succeed");
    assert_eq!(result.outcome.result_type, TurnResultType::Success);
    let requests = server.finish().await;
    assert_eq!(requests.len(), 1);
    assert!(result.persisted_messages > 0);

    assert_eq!(session_count(&paths, session_id), 1);
    let row = session_row(&paths, session_id).expect("session row");
    assert_eq!(row.task_type.as_deref(), Some("interactive"));
    assert_ne!(row.project_id, "witcode-host");
    assert!(
        row.project_id.starts_with("proj_"),
        "unexpected project_id: {}",
        row.project_id
    );
    assert_eq!(row.workspace_id.as_deref(), Some("ws-g13"));
    assert_eq!(row.title, "New session");
    assert_eq!(row.title_source.as_deref(), Some("default"));
    assert_eq!(row.version, "4.2.0");
    assert_eq!(
        row.permission.as_deref(),
        Some(json!({ "mode": "build" }).to_string().as_str())
    );
    assert_eq!(row.parent_id, None);

    let session_entries = entries(&paths, session_id);
    assert_eq!(session_entries.len(), 2, "{session_entries:?}");
    assert_eq!(session_entries[0].0, "runtime/execution_state");
    assert_eq!(
        session_entries[0].1,
        json!({ "mode": "build", "planEnabled": false })
    );
    assert_eq!(session_entries[1].0, "runtime/model_selection");
    assert_eq!(
        session_entries[1].1,
        json!({ "modelSelection": model_selection(TEST_PROVIDER, TEST_MODEL) })
    );

    let session_events = events(&paths, session_id);
    assert_eq!(session_events.len(), 1, "{session_events:?}");
    assert_eq!(session_events[0].0, 1);
    assert_eq!(session_events[0].1, "session.created");
    assert_eq!(
        session_events[0].2,
        json!({ "mode": "build", "contextWindow": 0 })
    );

    let meta = runtime_meta(&paths, session_id).expect("runtime meta");
    assert_eq!(meta.closed, 0);
    assert!(meta.state_revision >= 1);
    assert!(meta.event_seq >= 1);
    assert!(meta.v4_snapshot.is_some());

    let live = live_snapshot_json(&services, session_id).await;
    assert_eq!(live["config"]["mode"], json!("build"));
    assert_eq!(
        live["config"]["modelSelection"],
        model_selection(TEST_PROVIDER, TEST_MODEL)
    );

    let listed = services
        .session_service
        .list_sessions(&json!({
            "workspacePath": workspace_str,
            "workspaceIdentity": "ws-g13"
        }))
        .await
        .expect("listSessions");
    let ids: Vec<&str> = listed
        .as_array()
        .expect("listSessions array")
        .iter()
        .map(|entry| entry["sessionId"].as_str().unwrap())
        .collect();
    assert_eq!(ids, vec![session_id]);
    assert!(services.agent.store().message_count(session_id).unwrap() > 0);
}

// ---------------------------------------------------------------------------
// H2: pre-created row is preserved (no overwrite, no duplicate creation)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn pre_created_session_row_is_preserved_by_run_turn() {
    let dir = tempfile::tempdir().unwrap();
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let workspace_str = workspace.to_string_lossy().to_string();
    let session_id = "ses-g13-precreated";
    let server = text_server("Turn on pre-created session.").await;
    let services = host_services(dir.path(), &server, session_id);
    let paths = services.paths.clone();

    services
        .session_service
        .create_session(&json!({
            "workspacePath": workspace_str,
            "workspaceIdentity": "ws-g13",
            "sessionId": session_id,
            "persistence": "immediate",
            "mode": "plan",
            "model": model_selection(TEST_PROVIDER, TEST_MODEL),
            "parentSessionId": "sess_parent",
            "sessionTraceId": "trace-pre"
        }))
        .await
        .expect("createSession");

    let row_before = session_row(&paths, session_id).expect("row after createSession");
    assert_eq!(row_before.title, "New session");
    assert_eq!(row_before.trace_id.as_deref(), Some("trace-pre"));
    assert_eq!(row_before.parent_id.as_deref(), Some("sess_parent"));
    assert_eq!(
        row_before.permission.as_deref(),
        Some(json!({ "mode": "plan" }).to_string().as_str())
    );
    let entries_before = entries(&paths, session_id);
    assert_eq!(entries_before.len(), 2);
    assert_eq!(
        entries_before[0],
        (
            "runtime/execution_state".to_string(),
            json!({ "mode": "build", "planEnabled": true })
        )
    );
    let events_before = events(&paths, session_id);
    assert_eq!(events_before.len(), 1);
    assert_eq!(events_before[0].1, "session.created");
    assert_eq!(
        events_before[0].2,
        json!({ "mode": "plan", "contextWindow": 0 })
    );

    // The turn runs in the same mode/model as the pre-created session.
    let result = services
        .agent
        .run_turn(
            AgentTurnRequest::new(workspace.clone(), session_id, "continue pre-created")
                .with_workspace_identity("ws-g13")
                .with_mode(AgentMode::Plan)
                .with_model(TEST_PROVIDER, TEST_MODEL),
        )
        .await
        .expect("turn should succeed without sessionAlreadyExists");
    assert_eq!(result.outcome.result_type, TurnResultType::Success);
    let requests = server.finish().await;
    assert_eq!(requests.len(), 1);

    assert_eq!(session_count(&paths, session_id), 1);
    let row_after = session_row(&paths, session_id).expect("row after turn");
    assert_eq!(
        row_after, row_before,
        "run_turn must not overwrite the pre-created row"
    );
    assert_eq!(entries(&paths, session_id), entries_before);
    assert_eq!(events(&paths, session_id), events_before);

    let live = live_snapshot_json(&services, session_id).await;
    assert_eq!(live["config"]["mode"], json!("plan"));
    assert_eq!(
        live["config"]["modelSelection"],
        model_selection(TEST_PROVIDER, TEST_MODEL)
    );
    let meta = runtime_meta(&paths, session_id).expect("runtime meta");
    assert!(meta.v4_snapshot.is_some());
}

// ---------------------------------------------------------------------------
// H3: consecutive turns on the same session reuse the row / event
// ---------------------------------------------------------------------------

#[tokio::test]
async fn consecutive_turns_do_not_recreate_session() {
    let dir = tempfile::tempdir().unwrap();
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let session_id = "ses-g13-consecutive";
    let server = MockServer::spawn(vec![
        sse_response(anthropic_text_sse(&["first reply"], 10, 4)),
        sse_response(anthropic_text_sse(&["second reply"], 10, 4)),
    ])
    .await;
    let services = host_services(dir.path(), &server, session_id);
    let paths = services.paths.clone();

    let first = services
        .agent
        .run_turn(
            AgentTurnRequest::new(workspace.clone(), session_id, "first turn")
                .with_workspace_identity("ws-g13")
                .with_model(TEST_PROVIDER, TEST_MODEL),
        )
        .await
        .expect("turn 1");
    assert_eq!(first.outcome.result_type, TurnResultType::Success);
    let first_seq = live_snapshot_seq(&services, session_id).await;
    let first_persisted = first.persisted_messages;

    let second = services
        .agent
        .run_turn(
            AgentTurnRequest::new(workspace.clone(), session_id, "second turn")
                .with_workspace_identity("ws-g13")
                .with_model(TEST_PROVIDER, TEST_MODEL),
        )
        .await
        .expect("turn 2");
    assert_eq!(second.outcome.result_type, TurnResultType::Success);
    let _requests = server.finish().await;

    assert_eq!(session_count(&paths, session_id), 1);
    assert_eq!(total_session_count(&paths), 1);
    let row = session_row(&paths, session_id).expect("row");
    assert_eq!(row.task_type.as_deref(), Some("interactive"));
    assert_eq!(row.workspace_id.as_deref(), Some("ws-g13"));
    assert_eq!(entries(&paths, session_id).len(), 2);
    let session_events = events(&paths, session_id);
    assert_eq!(
        session_events.len(),
        1,
        "session.created must not be duplicated: {session_events:?}"
    );
    assert_eq!(session_events[0].1, "session.created");
    let second_seq = live_snapshot_seq(&services, session_id).await;
    assert!(
        second_seq > first_seq,
        "second turn should advance V4 sequence: {first_seq} -> {second_seq}"
    );
    assert!(
        second.persisted_messages >= first_persisted,
        "history must keep growing: {} -> {}",
        first_persisted,
        second.persisted_messages
    );
}

// ---------------------------------------------------------------------------
// H4: deferred draft promoted by the first turn
// ---------------------------------------------------------------------------

#[tokio::test]
async fn deferred_draft_is_promoted_by_run_turn() {
    let dir = tempfile::tempdir().unwrap();
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let workspace_str = workspace.to_string_lossy().to_string();
    let session_id = "ses-g13-deferred";
    let server = text_server("Promoted draft reply.").await;
    let services = host_services(dir.path(), &server, session_id);
    let paths = services.paths.clone();

    services
        .session_service
        .create_session(&json!({
            "workspacePath": workspace_str,
            "workspaceIdentity": "ws-g13",
            "sessionId": session_id,
            "persistence": "deferred",
            "mode": "build",
            "model": model_selection(TEST_PROVIDER, TEST_MODEL),
            "sessionTraceId": "trace-deferred"
        }))
        .await
        .expect("create deferred draft");
    assert!(
        services
            .agent
            .v4_runtime()
            .snapshot(session_id)
            .await
            .is_none(),
        "deferred draft must not create a V4 session before the first turn"
    );

    let result = services
        .agent
        .run_turn(
            AgentTurnRequest::new(workspace.clone(), session_id, "promote draft")
                .with_workspace_identity("ws-g13")
                .with_model(TEST_PROVIDER, TEST_MODEL),
        )
        .await
        .expect("turn should promote the deferred draft");
    assert_eq!(result.outcome.result_type, TurnResultType::Success);
    let requests = server.finish().await;
    assert_eq!(requests.len(), 1);

    assert_eq!(session_count(&paths, session_id), 1);
    let row = session_row(&paths, session_id).expect("promoted row");
    assert_eq!(row.task_type.as_deref(), Some("interactive"));
    assert_ne!(row.project_id, "witcode-host");
    assert!(row.project_id.starts_with("proj_"));
    assert_eq!(row.workspace_id.as_deref(), Some("ws-g13"));
    assert_eq!(row.title, "New session");
    assert_eq!(row.title_source.as_deref(), Some("default"));
    assert_eq!(row.version, "4.2.0");
    assert_eq!(row.trace_id.as_deref(), Some("trace-deferred"));
    assert_eq!(
        row.permission.as_deref(),
        Some(json!({ "mode": "build" }).to_string().as_str())
    );

    let session_entries = entries(&paths, session_id);
    assert_eq!(session_entries.len(), 2, "{session_entries:?}");
    assert_eq!(session_entries[0].0, "runtime/execution_state");
    assert_eq!(
        session_entries[0].1,
        json!({ "mode": "build", "planEnabled": false })
    );
    assert_eq!(session_entries[1].0, "runtime/model_selection");
    assert_eq!(
        session_entries[1].1,
        json!({ "modelSelection": model_selection(TEST_PROVIDER, TEST_MODEL) })
    );

    let session_events = events(&paths, session_id);
    assert_eq!(session_events.len(), 1, "{session_events:?}");
    assert_eq!(session_events[0].1, "session.created");
    assert_eq!(
        session_events[0].2,
        json!({ "mode": "build", "contextWindow": 0 })
    );

    let meta = runtime_meta(&paths, session_id).expect("runtime meta after promotion");
    assert!(meta.v4_snapshot.is_some());
    assert!(
        services
            .agent
            .v4_runtime()
            .snapshot(session_id)
            .await
            .is_some(),
        "V4 snapshot must exist after promotion"
    );
}

// ---------------------------------------------------------------------------
// H5: cold recovery across HostServices instances
// ---------------------------------------------------------------------------

#[tokio::test]
async fn cold_recovery_resumes_persisted_session_across_services() {
    let dir = tempfile::tempdir().unwrap();
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let session_id = "ses-g13-cold";

    // First host process: creates the full session row + persists history.
    let server_one = text_server("First reply from cold session.").await;
    let services_one = host_services(dir.path(), &server_one, session_id);
    let paths = services_one.paths.clone();
    let first = services_one
        .agent
        .run_turn(
            AgentTurnRequest::new(workspace.clone(), session_id, "first turn from H5")
                .with_workspace_identity("ws-g13")
                .with_model(TEST_PROVIDER, TEST_MODEL),
        )
        .await
        .expect("turn 1");
    assert_eq!(first.outcome.result_type, TurnResultType::Success);
    let requests_one = server_one.finish().await;
    assert_eq!(requests_one.len(), 1);
    let persisted_after_first = services_one
        .agent
        .store()
        .message_count(session_id)
        .unwrap();
    assert!(persisted_after_first > 0);
    let events_after_first = events(&paths, session_id);
    assert_eq!(events_after_first.len(), 1);
    drop(services_one);

    // Second host process: fresh V4 runtime, same persisted session database.
    let server_two = text_server("Second reply after cold recovery.").await;
    let services_two = host_services(dir.path(), &server_two, session_id);
    assert!(
        services_two
            .agent
            .v4_runtime()
            .snapshot(session_id)
            .await
            .is_none(),
        "fresh host process must start with an empty V4 runtime"
    );
    let second = services_two
        .agent
        .run_turn(
            AgentTurnRequest::new(workspace.clone(), session_id, "second turn from H5")
                .with_workspace_identity("ws-g13")
                .with_model(TEST_PROVIDER, TEST_MODEL),
        )
        .await
        .expect("cold recovery turn should succeed");
    assert_eq!(second.outcome.result_type, TurnResultType::Success);
    let requests_two = server_two.finish().await;
    assert_eq!(requests_two.len(), 1);
    let request_text = requests_two[0].body.to_string();
    assert!(
        request_text.contains("first turn from H5"),
        "recovered session must replay persisted history: {request_text}"
    );

    assert_eq!(session_count(&paths, session_id), 1);
    let row = session_row(&paths, session_id).expect("persisted row");
    assert_eq!(row.task_type.as_deref(), Some("interactive"));
    assert_ne!(row.project_id, "witcode-host");
    assert_eq!(row.workspace_id.as_deref(), Some("ws-g13"));
    assert_eq!(row.title, "New session");
    assert_eq!(row.version, "4.2.0");
    let session_events = events(&paths, session_id);
    assert_eq!(
        session_events.len(),
        1,
        "cold recovery must not append a second session.created: {session_events:?}"
    );
    assert_eq!(session_events[0].1, "session.created");
    assert_eq!(entries(&paths, session_id).len(), 2);
    let meta = runtime_meta(&paths, session_id).expect("runtime meta");
    assert!(meta.v4_snapshot.is_some());
    assert!(
        services_two
            .agent
            .v4_runtime()
            .snapshot(session_id)
            .await
            .is_some(),
        "V4 session must be rebuilt on resume"
    );
    let persisted_after_second = services_two
        .agent
        .store()
        .message_count(session_id)
        .unwrap();
    assert!(
        persisted_after_second > persisted_after_first,
        "second turn history must persist: {persisted_after_first} -> {persisted_after_second}"
    );
}

// ---------------------------------------------------------------------------
// H6: HostServices wires the shared session service into the agent runtime
// ---------------------------------------------------------------------------

#[tokio::test]
async fn host_services_shares_session_service_with_agent_runtime() {
    let dir = tempfile::tempdir().unwrap();
    let paths = WitcodePaths::with_base_dir(dir.path());
    let services = HostServices::with_options(
        HostOptions::new(paths).with_client_endpoint_origin("http://127.0.0.1:9"),
    )
    .expect("host services");
    let shared = services
        .agent
        .session_service()
        .expect("agent runtime must receive the session authority");
    assert!(
        Arc::ptr_eq(shared, &services.session_service),
        "agent runtime and HostServices must share one WitCodeSessionService"
    );
    assert!(
        Arc::ptr_eq(services.agent.v4_runtime(), &services.v4_runtime),
        "agent runtime and HostServices must share one V4 runtime"
    );
}

// ---------------------------------------------------------------------------
// H7: no session authority => legacy inline fallback still works
// ---------------------------------------------------------------------------

#[tokio::test]
async fn direct_runtime_without_session_service_keeps_legacy_fallback() {
    let dir = tempfile::tempdir().unwrap();
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let session_id = "ses-g13-legacy";
    let server = text_server("Legacy fallback reply.").await;
    let paths = WitcodePaths::with_base_dir(dir.path());
    let agent = build_legacy_agent_runtime(
        paths.clone(),
        Arc::new(InMemoryRuntime::with_defaults()),
        static_resolver(&server, session_id),
    );
    assert!(agent.session_service().is_none());

    let result = agent
        .run_turn(
            AgentTurnRequest::new(workspace.clone(), session_id, "legacy fallback")
                .with_workspace_identity("ws-g13")
                .with_model(TEST_PROVIDER, TEST_MODEL),
        )
        .await
        .expect("legacy turn should succeed");
    assert_eq!(result.outcome.result_type, TurnResultType::Success);
    let requests = server.finish().await;
    assert_eq!(requests.len(), 1);

    // The legacy `register_session` row is the only persisted session row and
    // carries the `witcode-host` project marker.
    assert_eq!(session_count(&paths, session_id), 1);
    let row = session_row(&paths, session_id).expect("legacy session row");
    assert_eq!(row.project_id, "witcode-host");
    assert_eq!(row.title, "New session");
    assert_eq!(entries(&paths, session_id).len(), 0);
    assert_eq!(events(&paths, session_id).len(), 0);
    assert!(
        agent.v4_runtime().snapshot(session_id).await.is_some(),
        "legacy fallback must still create the V4 session"
    );
}
