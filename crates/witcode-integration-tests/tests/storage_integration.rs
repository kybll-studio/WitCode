//! Storage integration tests: `WitcodePaths` + real SQLite migrations from
//! `witcode-storage`, exercised through the `ContextStore` adapter and through
//! real `AgentRuntime` turns that persist history to disk and reload it.

use std::path::Path;
use std::sync::Arc;

use serde_json::{json, Value};

use witcode_agent::runtime::{AgentRuntime, ContextStore, EventSink, TurnRequest};
use witcode_agent::turn::TurnResultType;
use witcode_agent::types::{CollaborationMode, ModelInputMessage, ModelRole, ModelToolCall};
use witcode_integration_tests::mock_server::{anthropic_text_sse, sse_response, MockServer};
use witcode_integration_tests::provider_adapter::ProviderAdapter;
use witcode_integration_tests::storage_adapter::SqliteContextStore;
use witcode_integration_tests::test_support::{
    agent_config, build_provider_client, build_runtime, message_text, EventCollector,
    ManualBrokerHarness, TEST_MODEL,
};
use witcode_integration_tests::tools_backend::ToolsBackend;
use witcode_provider::ApiType;
use witcode_storage::paths::WitcodePaths;
use witcode_storage::sqlite::session_db::SESSION_MIGRATION_COUNT;
use witcode_tools::CollaborationMode as ToolsCollaborationMode;

fn build_runtime_with_store(
    server: &MockServer,
    workspace: &Path,
    session_id: &str,
    store: Arc<SqliteContextStore>,
) -> (AgentRuntime, Arc<EventCollector>, ManualBrokerHarness) {
    let harness = ManualBrokerHarness::allow_all();
    let backend = Arc::new(ToolsBackend::with_broker(harness.broker_trait()));
    let provider = Arc::new(ProviderAdapter::new(build_provider_client(
        ApiType::AnthropicMessages,
        &server.base_url,
        TEST_MODEL,
        session_id,
    )));
    let tools = Arc::new(backend.tool_adapter(
        workspace,
        workspace,
        session_id,
        ToolsCollaborationMode::Build,
    ));
    let approval =
        Arc::new(backend.approval_gate(workspace, workspace, ToolsCollaborationMode::Build));
    let collector = EventCollector::new();
    let sink: Arc<dyn EventSink> = collector.clone();
    let config = agent_config(session_id, workspace, CollaborationMode::Build);
    let runtime = build_runtime(provider, tools, approval, sink, Some(store), config);
    (runtime, collector, harness)
}

fn wire_text(message: &Value) -> String {
    match &message["content"] {
        Value::String(text) => text.clone(),
        Value::Array(blocks) => blocks
            .iter()
            .filter_map(|block| block["text"].as_str())
            .collect::<Vec<_>>()
            .join(""),
        other => other.to_string(),
    }
}

#[tokio::test]
async fn witcode_paths_and_sqlite_migrations_initialize_under_tempdir() {
    let dir = tempfile::tempdir().expect("tempdir");
    let paths = WitcodePaths::with_base_dir(dir.path());
    let db_path = paths.cli_db_file();
    assert!(
        db_path.starts_with(dir.path()),
        "CLI database must stay inside the temp base dir: {}",
        db_path.display()
    );
    assert_eq!(
        db_path.file_name().and_then(|name| name.to_str()),
        Some("db.sqlite")
    );
    assert!(!db_path.exists(), "database is created on open");

    let store = SqliteContextStore::open_with_paths(&paths).expect("initialize session database");
    assert_eq!(store.path(), db_path.as_path());
    assert!(db_path.exists(), "SessionDatabase::open created db.sqlite");
    assert_eq!(store.applied_migrations().len(), SESSION_MIGRATION_COUNT);
    assert_eq!(
        store.applied_migrations().last().map(String::as_str),
        Some("0027_session_owner_project_path")
    );
    assert_eq!(store.message_count("missing-session").expect("count"), 0);
    assert!(store
        .load_messages("missing-session")
        .await
        .expect("empty load")
        .is_empty());
}

#[tokio::test]
async fn sqlite_context_store_load_append_replace_roundtrip_persists_across_reopen() {
    let dir = tempfile::tempdir().expect("tempdir");
    let paths = WitcodePaths::with_base_dir(dir.path());
    let session_id = "ses-storage";
    let store = SqliteContextStore::open_with_paths(&paths).expect("open store");
    let db_path = store.path().to_path_buf();

    let messages = vec![
        ModelInputMessage::user("first question"),
        ModelInputMessage::assistant_with_tool_calls(
            "calling Read",
            vec![ModelToolCall::new(
                "call_1",
                "Read",
                json!({"file_path": "a.txt"}),
            )],
        ),
        ModelInputMessage::tool("line 1: hello", "call_1", "Read").with_is_error(true),
    ];
    for message in &messages {
        store
            .append_message(session_id, message.clone())
            .await
            .expect("append message");
    }
    let loaded = store
        .load_messages(session_id)
        .await
        .expect("load appended");
    assert_eq!(loaded, messages);
    assert_eq!(store.message_count(session_id).expect("count"), 3);
    assert_eq!(
        store.sequence_values(session_id).expect("sequences"),
        vec![Some(0), Some(1), Some(2)]
    );

    // Reopen from disk in a brand-new SessionDatabase instance.
    drop(store);
    let reopened = SqliteContextStore::open_at(&db_path).expect("reopen store");
    let from_disk = reopened
        .load_messages(session_id)
        .await
        .expect("load after reopen");
    assert_eq!(from_disk, messages);
    assert_eq!(message_text(&from_disk[0].content), "first question");
    assert_eq!(from_disk[2].role, ModelRole::Tool);
    assert_eq!(from_disk[2].tool_call_id.as_deref(), Some("call_1"));
    assert_eq!(from_disk[2].is_error, Some(true));

    // replace_messages rewrites history atomically (used by compaction).
    let replacement = vec![
        ModelInputMessage::user("[compacted summary]"),
        ModelInputMessage::assistant("summary acknowledgement"),
    ];
    reopened
        .replace_messages(session_id, replacement.clone())
        .await
        .expect("replace messages");
    let after_replace = reopened
        .load_messages(session_id)
        .await
        .expect("load after replace");
    assert_eq!(after_replace, replacement);
    assert_eq!(reopened.message_count(session_id).expect("count"), 2);
    assert_eq!(
        reopened.sequence_values(session_id).expect("sequences"),
        vec![Some(0), Some(1)]
    );

    // Replacing an unrelated session does not disturb this one.
    reopened
        .replace_messages("ses-other", vec![ModelInputMessage::user("isolated")])
        .await
        .expect("replace other session");
    let isolated = reopened
        .load_messages("ses-other")
        .await
        .expect("load other session");
    assert_eq!(isolated, vec![ModelInputMessage::user("isolated")]);
    assert_eq!(
        reopened
            .load_messages(session_id)
            .await
            .expect("load original"),
        replacement
    );
}

#[tokio::test]
async fn agent_runtime_history_persists_in_sqlite_and_is_reloaded_on_next_turn() {
    let dir = tempfile::tempdir().expect("tempdir");
    let workspace = dir.path().to_path_buf();
    let paths = WitcodePaths::with_base_dir(dir.path());
    let session_id = "ses-history";

    // ---- Turn 1 on a fresh database ----
    let server1 =
        MockServer::spawn(vec![sse_response(anthropic_text_sse(&["Hello 1"], 10, 5))]).await;
    let store1 = Arc::new(SqliteContextStore::open_with_paths(&paths).expect("open store"));
    let db_path = store1.path().to_path_buf();
    let (runtime1, collector1, harness1) =
        build_runtime_with_store(&server1, &workspace, session_id, store1.clone());
    let outcome1 = runtime1
        .run_turn(TurnRequest::new("Hi"))
        .await
        .expect("first turn");
    assert_eq!(outcome1.result_type, TurnResultType::Success);
    assert_eq!(outcome1.response, "Hello 1");
    assert!(!collector1.types().is_empty());
    let requests1 = server1.finish().await;
    assert_eq!(requests1.len(), 1);
    assert_eq!(store1.message_count(session_id).expect("count"), 2);
    let persisted_first = store1
        .load_messages(session_id)
        .await
        .expect("persisted first turn");
    assert_eq!(
        persisted_first,
        vec![
            ModelInputMessage::user("Hi"),
            ModelInputMessage::assistant("Hello 1"),
        ]
    );

    // Close the runtime/store, then open a new database connection and runtime.
    drop(runtime1);
    drop(harness1);
    drop(store1);

    let server2 =
        MockServer::spawn(vec![sse_response(anthropic_text_sse(&["Hello 2"], 14, 6))]).await;
    let store2 = Arc::new(SqliteContextStore::open_at(&db_path).expect("reopen store"));
    let loaded_before_turn2 = store2
        .load_messages(session_id)
        .await
        .expect("load history from disk");
    assert_eq!(
        loaded_before_turn2,
        vec![
            ModelInputMessage::user("Hi"),
            ModelInputMessage::assistant("Hello 1"),
        ]
    );

    let (runtime2, _collector2, _harness2) =
        build_runtime_with_store(&server2, &workspace, session_id, store2.clone());
    let outcome2 = runtime2
        .run_turn(TurnRequest::new("Again"))
        .await
        .expect("second turn after restart");
    assert_eq!(outcome2.result_type, TurnResultType::Success);
    assert_eq!(outcome2.response, "Hello 2");

    // The second provider request must carry the persisted history + new input.
    let requests2 = server2.finish().await;
    assert_eq!(requests2.len(), 1);
    let body_messages = requests2[0].body["messages"]
        .as_array()
        .expect("second turn messages");
    assert_eq!(body_messages.len(), 3);
    assert_eq!(body_messages[0]["role"], json!("user"));
    assert_eq!(wire_text(&body_messages[0]), "Hi");
    assert_eq!(body_messages[1]["role"], json!("assistant"));
    assert_eq!(wire_text(&body_messages[1]), "Hello 1");
    assert_eq!(body_messages[2]["role"], json!("user"));
    assert_eq!(wire_text(&body_messages[2]), "Again");

    let persisted_second = store2
        .load_messages(session_id)
        .await
        .expect("persisted second turn");
    assert_eq!(
        persisted_second,
        vec![
            ModelInputMessage::user("Hi"),
            ModelInputMessage::assistant("Hello 1"),
            ModelInputMessage::user("Again"),
            ModelInputMessage::assistant("Hello 2"),
        ]
    );
    assert_eq!(store2.message_count(session_id).expect("count"), 4);
}
