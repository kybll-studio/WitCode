//! The advisory `<total_tokens>` reminder is accounted **per session** in a
//! shared host process: one session's usage never reduces another session's
//! remaining amount, a session's own later turns see its earlier usage, and a
//! new runtime (process restart) starts from the full budget again.

mod common;

use std::sync::Arc;

use common::mock_server::{anthropic_text_sse, sse_response, MockServer};
use common::{build_provider_client, ManualBrokerHarness, TEST_MODEL, TEST_PROVIDER};
use witcode_host::{
    ProviderAdapter, SessionRuntimePreferences, StaticProviderResolver, WitcodePaths,
    WorkspaceAgentRuntime, WorkspaceAgentRuntimeOptions,
};
use witcode_provider::ApiType;
use witcode_v4::runtime::InMemoryRuntime;

fn reminder_preferences() -> SessionRuntimePreferences {
    SessionRuntimePreferences {
        total_tokens_reminder: true,
        ..SessionRuntimePreferences::default()
    }
}

fn build_runtime(
    paths: WitcodePaths,
    base_url: &str,
    preferences: SessionRuntimePreferences,
) -> Arc<WorkspaceAgentRuntime> {
    let client = build_provider_client(ApiType::AnthropicMessages, base_url, TEST_MODEL, "ses");
    let resolver = Arc::new(StaticProviderResolver::new(
        Arc::new(ProviderAdapter::new(client)),
        TEST_PROVIDER,
        TEST_MODEL,
    ));
    WorkspaceAgentRuntime::new(WorkspaceAgentRuntimeOptions {
        paths,
        v4_runtime: Arc::new(InMemoryRuntime::with_defaults()),
        provider_resolver: resolver,
        permission_broker: ManualBrokerHarness::allow_all().broker_trait(),
        permission_timeout_ms: Some(5_000),
        max_steps: 4,
        model_retry: witcode_agent::runtime::ModelRetryPolicy {
            initial_delay_ms: 0,
            max_delay_ms: 0,
            ..witcode_agent::runtime::ModelRetryPolicy::default()
        },
        session_service: None,
        preinstalled_environment: None,
        settings: None,
        preferences_source: None,
        runtime_preferences: Some(preferences),
    })
    .expect("agent runtime should open its SQLite store")
}

/// True when the request carries the dynamic per-request reminder for
/// `remaining` tokens. The static full-budget system line also contains
/// `<total_tokens>` but lives outside `<system-reminder>`, so requiring the
/// wrapper distinguishes the two.
fn has_dynamic_reminder(body: &serde_json::Value, remaining: u64) -> bool {
    let needle = format!("<total_tokens>{remaining} tokens left</total_tokens>");
    let mut found = false;
    fn walk(value: &serde_json::Value, needle: &str, found: &mut bool) {
        match value {
            serde_json::Value::String(text) => {
                *found |= text.contains("<system-reminder>") && text.contains(needle);
            }
            serde_json::Value::Array(items) => {
                for item in items {
                    walk(item, needle, found);
                }
            }
            serde_json::Value::Object(map) => {
                for value in map.values() {
                    walk(value, needle, found);
                }
            }
            _ => {}
        }
    }
    walk(body, &needle, &mut found);
    found
}

#[tokio::test]
async fn reminder_accounting_is_per_session_and_accumulates_per_turn() {
    let dir = tempfile::tempdir().expect("tempdir");
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    // Every turn reports 100 input + 50 output = 150 total tokens.
    let response = || sse_response(anthropic_text_sse(&["ok"], 100, 50));
    let server = MockServer::spawn(vec![response(), response(), response(), response()]).await;
    let agent = build_runtime(
        WitcodePaths::with_base_dir(dir.path()),
        &server.base_url,
        reminder_preferences(),
    );

    let turn = |session_id: &'static str| {
        let workspace = workspace.clone();
        let agent = Arc::clone(&agent);
        async move {
            agent
                .run_turn(
                    witcode_host::AgentTurnRequest::new(workspace, session_id, "hello")
                        .with_model(TEST_PROVIDER, TEST_MODEL),
                )
                .await
                .expect("turn succeeds")
        }
    };

    // Interleaved turns: each session only sees its own usage.
    turn("ses-a").await;
    turn("ses-b").await;
    turn("ses-a").await;
    turn("ses-b").await;

    assert_eq!(agent.session_total_tokens_used("ses-a"), 300);
    assert_eq!(agent.session_total_tokens_used("ses-b"), 300);

    let requests = server.finish().await;
    assert_eq!(requests.len(), 4);
    // First turn of each session: full advisory budget.
    assert!(has_dynamic_reminder(&requests[0].body, 15_000_000));
    assert!(has_dynamic_reminder(&requests[1].body, 15_000_000));
    // Second turn of each session: decremented only by its own first turn.
    assert!(has_dynamic_reminder(&requests[2].body, 14_999_850));
    assert!(has_dynamic_reminder(&requests[3].body, 14_999_850));
    assert!(!has_dynamic_reminder(&requests[2].body, 14_999_700));
    assert!(!has_dynamic_reminder(&requests[3].body, 14_999_700));
}

#[tokio::test]
async fn new_runtime_starts_the_token_ledger_from_zero() {
    let dir = tempfile::tempdir().expect("tempdir");
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let paths = WitcodePaths::with_base_dir(dir.path());

    let first_server =
        MockServer::spawn(vec![sse_response(anthropic_text_sse(&["first"], 100, 50))]).await;
    let first = build_runtime(
        paths.clone(),
        &first_server.base_url,
        reminder_preferences(),
    );
    first
        .run_turn(
            witcode_host::AgentTurnRequest::new(workspace.clone(), "ses-restart", "hello")
                .with_model(TEST_PROVIDER, TEST_MODEL),
        )
        .await
        .expect("first turn succeeds");
    assert_eq!(first.session_total_tokens_used("ses-restart"), 150);
    first_server.finish().await;
    drop(first);

    // A fresh runtime models a host process restart: the in-memory ledger is
    // gone even though the session itself is restored from storage.
    let second_server =
        MockServer::spawn(vec![sse_response(anthropic_text_sse(&["second"], 100, 50))]).await;
    let second = build_runtime(paths, &second_server.base_url, reminder_preferences());
    second
        .run_turn(
            witcode_host::AgentTurnRequest::new(workspace.clone(), "ses-restart", "again")
                .with_model(TEST_PROVIDER, TEST_MODEL),
        )
        .await
        .expect("second turn succeeds");
    assert_eq!(second.session_total_tokens_used("ses-restart"), 150);

    let requests = second_server.finish().await;
    assert_eq!(requests.len(), 1);
    assert!(has_dynamic_reminder(&requests[0].body, 15_000_000));
    assert!(!has_dynamic_reminder(&requests[0].body, 14_999_850));
}
