//! Durable subagent task registry tests (SPEC §8.2).
//!
//! Covers: reservations written before the child starts, terminal outcome
//! updates, rebuilding history after a host restart, explicit settlement of
//! leftover `running` records as `interrupted` (never a Running ghost, never
//! fabricated success/resume/metrics), stale notification discard,
//! cross-session filtering, corrupt-store fail-closed startup, unwritable
//! store launch rejection and foreground/background cancellation linkage.

mod common;

use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use common::mock_server::{
    anthropic_text_sse, anthropic_tool_use_sse, sse_response, AnthropicToolUse, CapturedRequest,
    MockResponse, MockServer,
};
use common::{build_provider_client, ManualBrokerHarness, TEST_MODEL, TEST_PROVIDER};
use serde_json::{json, Value};
use tokio::sync::{watch, Notify};
use witcode_agent::error::CoreError;
use witcode_agent::provider::{ModelProvider, ModelRequest, ProviderCallContext};
use witcode_agent::runtime::ModelRetryPolicy;
use witcode_agent::types::ModelTextResult;
use witcode_agent::BoxFuture;
use witcode_host::agent::subagent_store::subagent_tasks_file;
use witcode_host::{
    AgentProviderRequest, AgentProviderResolver, AgentTurnRequest, HostError, HostOptions,
    HostServices, ProviderAdapter, ResolvedAgentProvider, SubagentRegistry, SubagentReservation,
    SubagentReservationOptions, SubagentTaskStatus, SubagentTaskStore, WitcodePaths,
    SUBAGENT_INTERRUPTED_SUMMARY,
};
use witcode_provider::ApiType;
use witcode_tools::CancelToken;

fn fast_retry() -> ModelRetryPolicy {
    ModelRetryPolicy {
        max_attempts: 1,
        initial_delay_ms: 0,
        max_delay_ms: 0,
    }
}

fn provider_adapter(base_url: &str, session_id: &str) -> Arc<dyn ModelProvider> {
    Arc::new(ProviderAdapter::new(build_provider_client(
        ApiType::AnthropicMessages,
        base_url,
        TEST_MODEL,
        session_id,
    )))
}

struct SplitResolver {
    parent: Arc<dyn ModelProvider>,
    child: Arc<dyn ModelProvider>,
}

impl AgentProviderResolver for SplitResolver {
    fn resolve<'a>(
        &'a self,
        request: &'a AgentProviderRequest,
    ) -> BoxFuture<'a, Result<ResolvedAgentProvider, CoreError>> {
        Box::pin(async move {
            let provider = if request.session_id.starts_with("subagent_") {
                Arc::clone(&self.child)
            } else {
                Arc::clone(&self.parent)
            };
            Ok(ResolvedAgentProvider {
                provider,
                provider_id: TEST_PROVIDER.to_string(),
                model_id: TEST_MODEL.to_string(),
                reasoning_level: None,
            })
        })
    }
}

fn build_host_with_providers(
    dir: &tempfile::TempDir,
    parent: Arc<dyn ModelProvider>,
    child: Arc<dyn ModelProvider>,
    broker: Arc<dyn witcode_tools::PermissionBroker>,
) -> Arc<HostServices> {
    let resolver: Arc<dyn AgentProviderResolver> = Arc::new(SplitResolver { parent, child });
    let options = HostOptions::new(common::foreground_subagent_test_paths(dir.path()))
        .with_provider_resolver(resolver)
        .with_approval_broker(broker)
        .with_permission_timeout_ms(Some(5_000))
        .with_model_retry(fast_retry());
    Arc::new(HostServices::with_options(options).expect("host services should start"))
}

fn build_split_host(
    dir: &tempfile::TempDir,
    parent_server: &MockServer,
    child_server: &MockServer,
    broker: Arc<dyn witcode_tools::PermissionBroker>,
) -> Arc<HostServices> {
    let parent = provider_adapter(&parent_server.base_url, "ses-persist-parent-provider");
    let child = provider_adapter(&child_server.base_url, "ses-persist-child-provider");
    build_host_with_providers(dir, parent, child, broker)
}

fn text_reply(text: &str) -> MockResponse {
    sse_response(anthropic_text_sse(&[text], 10, 5))
}

fn agent_tool_use(
    tool_call_id: &str,
    description: &str,
    prompt: &str,
    subagent_type: Option<&str>,
    run_in_background: Option<bool>,
) -> AnthropicToolUse {
    let mut input = json!({
        "description": description,
        "prompt": prompt,
    });
    if let Some(subagent_type) = subagent_type {
        input["subagent_type"] = json!(subagent_type);
    }
    if let Some(run_in_background) = run_in_background {
        input["run_in_background"] = json!(run_in_background);
    }
    AnthropicToolUse::new(tool_call_id, "Agent", input)
}

fn tool_use_reply(tool: AnthropicToolUse) -> MockResponse {
    sse_response(anthropic_tool_use_sse(&["Launching."], &[tool], 20, 8))
}

fn tool_result_texts(requests: &[CapturedRequest], index: usize) -> Vec<String> {
    let request = requests
        .get(index)
        .unwrap_or_else(|| panic!("missing provider request at index {index}"));
    request.body["messages"]
        .as_array()
        .expect("messages array")
        .iter()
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

struct GatedProvider {
    inner: Arc<dyn ModelProvider>,
    started: watch::Sender<bool>,
    release: Arc<Notify>,
}

impl ModelProvider for GatedProvider {
    fn stream_text<'a>(
        &'a self,
        request: ModelRequest,
        ctx: ProviderCallContext<'a>,
    ) -> BoxFuture<'a, Result<ModelTextResult, CoreError>> {
        Box::pin(async move {
            self.started.send_replace(true);
            tokio::select! {
                biased;
                _ = ctx.cancel.cancelled() => return Err(CoreError::turn_cancelled()),
                _ = self.release.notified() => {}
            }
            self.inner.stream_text(request, ctx).await
        })
    }
}

fn gate_child_provider(
    inner: Arc<dyn ModelProvider>,
) -> (Arc<dyn ModelProvider>, watch::Receiver<bool>, Arc<Notify>) {
    let (started, started_rx) = watch::channel(false);
    let release = Arc::new(Notify::new());
    let provider: Arc<dyn ModelProvider> = Arc::new(GatedProvider {
        inner,
        started,
        release: Arc::clone(&release),
    });
    (provider, started_rx, release)
}

async fn wait_for_child_started(mut started_rx: watch::Receiver<bool>) {
    tokio::time::timeout(
        Duration::from_secs(5),
        started_rx.wait_for(|started| *started),
    )
    .await
    .expect("background child provider did not start in time")
    .expect("child provider start watch closed");
}

async fn wait_until<F>(timeout: Duration, what: &str, mut predicate: F)
where
    F: FnMut() -> bool,
{
    let deadline = Instant::now() + timeout;
    loop {
        if predicate() {
            return;
        }
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

async fn run_parent_turn(
    services: &HostServices,
    workspace: &Path,
    session_id: &str,
    input: &str,
) -> witcode_host::AgentTurnResult {
    services
        .agent
        .run_turn(
            AgentTurnRequest::new(workspace.to_path_buf(), session_id, input)
                .with_model(TEST_PROVIDER, TEST_MODEL),
        )
        .await
        .expect("parent turn should succeed")
}

fn read_store_json(path: &Path) -> Value {
    let raw = std::fs::read_to_string(path).expect("task store file");
    serde_json::from_str(&raw).expect("task store JSON")
}

fn reservation(
    id: &str,
    parent_session_id: &str,
    child_session_id: &str,
    background: bool,
) -> (SubagentReservation, SubagentReservationOptions) {
    let cancel = CancelToken::new();
    (
        SubagentReservation {
            agent_id: format!("agent_{id}"),
            task_id: format!("agent_{id}"),
            execution_id: format!("exec_{id}"),
            parent_session_id: parent_session_id.to_string(),
            child_session_id: child_session_id.to_string(),
            agent_type: "general-purpose".to_string(),
            description: "seeded test subagent".to_string(),
            tools: None,
            disallowed_tools: Vec::new(),
            cancel,
        },
        SubagentReservationOptions {
            background,
            parent_tool_call_id: Some(format!("tc_{id}")),
        },
    )
}

// ---------------------------------------------------------------------------
// 1. Completed background task survives a restart with full metadata
// ---------------------------------------------------------------------------

#[tokio::test]
async fn completed_background_task_survives_restart_with_metadata_and_filters() {
    let dir = tempfile::tempdir().expect("tempdir");
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let parent_session = "ses-persist-completed";
    let other_session = "ses-persist-unrelated";
    let prompt_secret = "PROMPT_SECRET_DO_NOT_PERSIST_7f3a";

    let broker = ManualBrokerHarness::allow_all();
    let parent_server = MockServer::spawn(vec![
        tool_use_reply(agent_tool_use(
            "toolu_persist_bg",
            "Persist metadata task",
            prompt_secret,
            None,
            Some(true),
        )),
        text_reply("parent moved on"),
    ])
    .await;
    let child_server = MockServer::spawn(vec![text_reply("child result persisted")]).await;
    let services = build_split_host(&dir, &parent_server, &child_server, broker.broker_trait());

    let result = run_parent_turn(&services, &workspace, parent_session, "launch persist").await;
    assert_eq!(result.outcome.response, "parent moved on");
    wait_until(Duration::from_secs(5), "background task completion", || {
        services
            .agent
            .list_background_tasks(Some(parent_session))
            .first()
            .is_some_and(|task| task.status == SubagentTaskStatus::Completed)
    })
    .await;
    wait_until(Duration::from_secs(5), "subagent registry drain", || {
        services.agent.subagent_registry().is_empty()
    })
    .await;

    let before = services.agent.list_background_tasks(Some(parent_session));
    assert_eq!(before.len(), 1);
    let before = before[0].clone();
    assert_eq!(before.status, SubagentTaskStatus::Completed);
    assert!(before.background);
    assert_eq!(before.depth, 1);
    assert_eq!(before.parent_session_id, parent_session);
    assert_eq!(before.root_session_id, parent_session);
    assert_eq!(before.description, "Persist metadata task");
    assert_eq!(before.agent_type, "general-purpose");
    assert!(before.agent_id.starts_with("agent_"));
    assert_eq!(before.task_id, before.agent_id);
    assert!(before.execution_id.starts_with("exec_"));
    assert!(before.child_session_id.starts_with("subagent_"));
    assert_eq!(
        before.parent_tool_call_id.as_deref(),
        Some("toolu_persist_bg")
    );
    assert_eq!(before.summary.as_deref(), Some("child result persisted"));
    assert!(before.ended_at_ms.is_some());
    assert!(before.ended_at_ms.unwrap() >= before.started_at_ms);
    assert!(before.total_duration_ms.is_some());
    assert!(before.total_tokens.is_some());
    assert!(before.total_tool_use_count.is_some());
    assert!(
        before.generation.is_some_and(|generation| generation > 0),
        "settled task must record the real spawn generation: {before:?}"
    );
    assert_eq!(
        services
            .agent
            .subagent_registry()
            .pending_background_notifications(parent_session),
        1,
        "a background completion queues one undelivered notice before restart"
    );

    // Cross-session filters never leak the task to an unrelated session.
    assert!(services
        .agent
        .list_background_tasks(Some(other_session))
        .is_empty());
    assert!(services
        .agent
        .list_subagents(Some(other_session))
        .is_empty());

    // The durable file contains only safe metadata, never the prompt.
    let paths = WitcodePaths::with_base_dir(dir.path());
    let store_path = subagent_tasks_file(&paths);
    let raw = std::fs::read_to_string(&store_path).expect("task store written");
    assert!(
        !raw.contains(prompt_secret),
        "subagent prompt must never be persisted: {raw}"
    );
    assert!(
        !raw.contains("\"prompt\""),
        "no prompt field may be persisted: {raw}"
    );
    let stored = read_store_json(&store_path);
    assert_eq!(stored["version"], json!(1));
    let stored_tasks = stored["tasks"].as_array().expect("tasks array");
    assert_eq!(stored_tasks.len(), 1);
    let stored_task = &stored_tasks[0];
    assert_eq!(stored_task["status"], json!("completed"));
    assert_eq!(stored_task["executionId"], json!(before.execution_id));
    assert_eq!(stored_task["taskId"], json!(before.task_id));
    assert_eq!(stored_task["agentId"], json!(before.agent_id));
    assert_eq!(
        stored_task["childSessionId"],
        json!(before.child_session_id)
    );
    assert_eq!(stored_task["parentSessionId"], json!(parent_session));
    assert_eq!(stored_task["rootSessionId"], json!(parent_session));
    assert_eq!(stored_task["background"], json!(true));
    assert_eq!(stored_task["depth"], json!(1));
    assert_eq!(stored_task["description"], json!("Persist metadata task"));
    assert_eq!(stored_task["summary"], json!("child result persisted"));
    assert_eq!(
        stored_task["generation"],
        json!(before.generation.expect("generation")),
        "durable record must carry the spawn generation"
    );
    let keys: Vec<&str> = stored_task
        .as_object()
        .expect("record object")
        .keys()
        .map(String::as_str)
        .collect();
    for expected in [
        "agentId",
        "taskId",
        "executionId",
        "parentSessionId",
        "childSessionId",
        "rootSessionId",
        "agentType",
        "description",
        "status",
        "background",
        "depth",
        "startedAtMs",
        "endedAtMs",
        "parentToolCallId",
        "summary",
        "totalDurationMs",
        "totalTokens",
        "totalToolUseCount",
        "generation",
    ] {
        assert!(keys.contains(&expected), "missing stored field {expected}");
    }

    let parent_requests = parent_server.finish().await;
    let child_requests = child_server.finish().await;
    assert_eq!(parent_requests.len(), 2);
    assert_eq!(child_requests.len(), 1);
    drop(services);

    // ── simulated process restart over the same data directory ──
    let restart_server = MockServer::spawn(vec![text_reply("unused")]).await;
    let provider = provider_adapter(&restart_server.base_url, "ses-persist-restart-provider");
    let restarted = build_host_with_providers(
        &dir,
        Arc::clone(&provider),
        provider,
        ManualBrokerHarness::allow_all().broker_trait(),
    );
    let report = restarted.agent.subagent_recovery_report();
    assert_eq!(report.loaded_tasks, 1);
    assert!(report.interrupted_tasks.is_empty());
    assert_eq!(report.dropped_overflow, 0);
    assert_eq!(report.cleared_notifications, 0);
    assert!(restarted.agent.subagent_registry().is_empty());

    let after = restarted.agent.list_background_tasks(Some(parent_session));
    assert_eq!(after.len(), 1);
    assert_eq!(after[0], before, "restart must rebuild identical metadata");
    assert_eq!(
        restarted.agent.list_subagents(Some(parent_session)).len(),
        1
    );
    assert_eq!(
        restarted.agent.subagent_recovery_report().loaded_tasks,
        restarted.agent.list_subagents(None).len()
    );
    assert!(restarted
        .agent
        .list_background_tasks(Some(other_session))
        .is_empty());
    assert!(restarted
        .agent
        .list_subagents(Some(other_session))
        .is_empty());
    assert_eq!(
        restarted
            .agent
            .subagent_registry()
            .pending_background_notifications(parent_session),
        0,
        "stale undelivered notifications must not survive a restart"
    );
    assert!(
        !restarted
            .agent
            .stop_subagent(&before.task_id, &before.execution_id)
            .await,
        "settled history is not a stoppable running ghost"
    );
    assert_eq!(
        restarted.agent.cancel_subagents_for_session(parent_session),
        0
    );

    let stored_after = read_store_json(&store_path);
    assert_eq!(stored_after["tasks"][0]["status"], json!("completed"));
    restart_server.abort();
}

// ---------------------------------------------------------------------------
// 2. Running record from a dead process is settled as interrupted
// ---------------------------------------------------------------------------

#[tokio::test]
async fn leftover_running_record_is_settled_interrupted_on_restart() {
    let dir = tempfile::tempdir().expect("tempdir");
    let paths = WitcodePaths::with_base_dir(dir.path());
    let parent_session = "ses-persist-restart-running";
    let other_session = "ses-persist-restart-other";

    // Simulate a previous process that reserved a background task and died
    // before settling it (the exact durable state left by a crash).
    let registry = SubagentRegistry::open_with_store(SubagentTaskStore::for_paths(&paths), 3, 20)
        .expect("open empty task store");
    let (reserve, options) = reservation("restart", parent_session, "subagent_restart", true);
    registry
        .try_reserve_with_options(reserve, options)
        .expect("reserve running task");
    let started_before = registry
        .list_tasks(Some(parent_session))
        .first()
        .map(|task| task.started_at_ms)
        .expect("running record");
    drop(registry);

    let store_path = subagent_tasks_file(&paths);
    let stored_running = read_store_json(&store_path);
    assert_eq!(stored_running["tasks"][0]["status"], json!("running"));

    let server = MockServer::spawn(vec![text_reply("unused")]).await;
    let provider = provider_adapter(&server.base_url, "ses-persist-restart-running-provider");
    let restarted = build_host_with_providers(
        &dir,
        Arc::clone(&provider),
        provider,
        ManualBrokerHarness::allow_all().broker_trait(),
    );

    let report = restarted.agent.subagent_recovery_report();
    assert_eq!(report.loaded_tasks, 1);
    assert_eq!(report.interrupted_tasks.len(), 1);
    assert_eq!(
        report.interrupted_tasks[0].status,
        SubagentTaskStatus::Interrupted
    );
    assert_eq!(report.dropped_overflow, 0);
    assert_eq!(report.cleared_notifications, 0);
    assert!(restarted.agent.subagent_registry().is_empty());
    assert_eq!(
        restarted.agent.subagent_registry().store_path(),
        Some(store_path.as_path())
    );

    let tasks = restarted.agent.list_background_tasks(Some(parent_session));
    assert_eq!(tasks.len(), 1);
    let task = &tasks[0];
    assert_eq!(task.status, SubagentTaskStatus::Interrupted);
    assert_ne!(task.status, SubagentTaskStatus::Running);
    assert_ne!(task.status, SubagentTaskStatus::Completed);
    assert_eq!(task.execution_id, "exec_restart");
    assert_eq!(task.task_id, "agent_restart");
    assert_eq!(task.agent_id, "agent_restart");
    assert_eq!(task.child_session_id, "subagent_restart");
    assert_eq!(task.parent_session_id, parent_session);
    assert_eq!(task.root_session_id, parent_session);
    assert_eq!(task.agent_type, "general-purpose");
    assert_eq!(task.description, "seeded test subagent");
    assert!(task.background);
    assert_eq!(task.depth, 1);
    assert_eq!(task.parent_tool_call_id.as_deref(), Some("tc_restart"));
    assert_eq!(task.started_at_ms, started_before);
    let ended_at = task.ended_at_ms.expect("interrupted record has endedAtMs");
    assert!(ended_at >= task.started_at_ms);
    assert_eq!(task.summary.as_deref(), Some(SUBAGENT_INTERRUPTED_SUMMARY));
    // Metrics are unknown after a crash and must not be fabricated.
    assert_eq!(task.total_duration_ms, None);
    assert_eq!(task.total_tokens, None);
    assert_eq!(task.total_tool_use_count, None);

    assert!(restarted
        .agent
        .list_subagents(None)
        .iter()
        .all(|task| task.status != SubagentTaskStatus::Running));
    assert!(restarted
        .agent
        .list_subagents(Some(other_session))
        .is_empty());
    assert!(restarted
        .agent
        .list_background_tasks(Some(other_session))
        .is_empty());
    assert_eq!(
        restarted
            .agent
            .subagent_registry()
            .pending_background_notifications(parent_session),
        0,
        "interrupted recovery must not enqueue stale task notifications"
    );
    assert!(
        !restarted
            .agent
            .stop_subagent("agent_restart", "exec_restart")
            .await,
        "interrupted tasks are not stoppable running ghosts"
    );
    assert_eq!(
        restarted.agent.cancel_subagents_for_session(parent_session),
        0
    );

    let stored = read_store_json(&store_path);
    assert_eq!(stored["tasks"][0]["status"], json!("interrupted"));
    assert_eq!(
        stored["tasks"][0]["summary"],
        json!(SUBAGENT_INTERRUPTED_SUMMARY)
    );
    assert!(stored["tasks"][0].get("totalTokens").is_none());

    // A second open is idempotent: no new interruptions, same timestamps.
    let reopened = SubagentRegistry::open_with_store(SubagentTaskStore::for_paths(&paths), 3, 20)
        .expect("reopen store");
    assert!(reopened.recovery_report().interrupted_tasks.is_empty());
    assert_eq!(reopened.recovery_report().loaded_tasks, 1);
    let reopened_task = &reopened.list_tasks(Some(parent_session))[0];
    assert_eq!(reopened_task.status, SubagentTaskStatus::Interrupted);
    assert_eq!(reopened_task.ended_at_ms, task.ended_at_ms);

    server.abort();
}

// ---------------------------------------------------------------------------
// 2b. Restart keeps per-session/tree filtering for nested tasks
// ---------------------------------------------------------------------------

#[test]
fn restart_preserves_cross_session_filtering_and_nested_depth() {
    let dir = tempfile::tempdir().expect("tempdir");
    let paths = WitcodePaths::with_base_dir(dir.path());
    let store = SubagentTaskStore::for_paths(&paths);
    let registry = SubagentRegistry::open_with_store(store.clone(), 3, 20).expect("open store");

    let (first, first_options) = reservation("a1", "ses-root-a", "subagent_a1", true);
    registry
        .try_reserve_with_options(first, first_options)
        .expect("reserve root A child");
    let (nested, nested_options) = reservation("a2", "subagent_a1", "subagent_a2", false);
    registry
        .try_reserve_with_options(nested, nested_options)
        .expect("reserve nested child");
    let (other, other_options) = reservation("b1", "ses-root-b", "subagent_b1", true);
    registry
        .try_reserve_with_options(other, other_options)
        .expect("reserve root B child");
    drop(registry);

    let reopened = SubagentRegistry::open_with_store(store, 3, 20).expect("reopen store");
    assert_eq!(reopened.recovery_report().interrupted_tasks.len(), 3);
    assert_eq!(reopened.recovery_report().loaded_tasks, 3);

    let root_a: Vec<_> = reopened
        .list_tasks(Some("ses-root-a"))
        .into_iter()
        .map(|task| (task.execution_id, task.status, task.depth))
        .collect();
    assert_eq!(
        root_a,
        vec![
            ("exec_a1".to_string(), SubagentTaskStatus::Interrupted, 1),
            ("exec_a2".to_string(), SubagentTaskStatus::Interrupted, 2),
        ]
    );
    let child_a: Vec<_> = reopened
        .list_tasks(Some("subagent_a1"))
        .into_iter()
        .map(|task| task.execution_id)
        .collect();
    assert_eq!(child_a, vec!["exec_a1".to_string(), "exec_a2".to_string()]);
    let root_b: Vec<_> = reopened
        .list_tasks(Some("ses-root-b"))
        .into_iter()
        .map(|task| task.execution_id)
        .collect();
    assert_eq!(root_b, vec!["exec_b1".to_string()]);
    let background_a: Vec<_> = reopened
        .list_background_tasks(Some("ses-root-a"))
        .into_iter()
        .map(|task| task.execution_id)
        .collect();
    assert_eq!(background_a, vec!["exec_a1".to_string()]);
    assert!(reopened
        .list_tasks(Some("ses-root-a"))
        .iter()
        .all(|task| task.status == SubagentTaskStatus::Interrupted));
    assert_eq!(
        reopened
            .list_background_tasks(Some("ses-root-b"))
            .into_iter()
            .map(|task| task.execution_id)
            .collect::<Vec<_>>(),
        vec!["exec_b1".to_string()]
    );
    assert_eq!(reopened.list_tasks(None).len(), 3);
}

// ---------------------------------------------------------------------------
// 3. Corrupt store fails host startup closed and is preserved
// ---------------------------------------------------------------------------

#[test]
fn corrupt_task_store_fails_host_startup_closed_without_overwrite() {
    let dir = tempfile::tempdir().expect("tempdir");
    let paths = WitcodePaths::with_base_dir(dir.path());
    let store_path = subagent_tasks_file(&paths);
    std::fs::create_dir_all(store_path.parent().unwrap()).unwrap();
    let corrupt = b"{ this is not a valid task store";
    std::fs::write(&store_path, corrupt).unwrap();

    let error = match HostServices::with_options(HostOptions::new(paths.clone())) {
        Ok(_) => panic!("host startup must fail closed on a corrupt subagent task store"),
        Err(error) => error,
    };
    assert!(
        matches!(error, HostError::AgentStorage(_)),
        "unexpected host error: {error}"
    );
    let message = error.to_string();
    assert!(
        message.contains("subagent task registry"),
        "startup error must name the subagent task registry: {message}"
    );
    assert!(
        message.contains("corrupt"),
        "startup error must diagnose corruption: {message}"
    );
    assert!(
        message.contains("tasks.json"),
        "startup error must point at the corrupt store file: {message}"
    );
    assert_eq!(
        std::fs::read(&store_path).unwrap(),
        corrupt,
        "a corrupt store must never be silently overwritten or repaired"
    );
}

// ---------------------------------------------------------------------------
// 4. Unwritable store rejects spawn fail-closed with clear diagnostics
// ---------------------------------------------------------------------------

#[tokio::test]
async fn unwritable_task_store_rejects_background_spawn_fail_closed() {
    let dir = tempfile::tempdir().expect("tempdir");
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let parent_session = "ses-persist-unwritable";
    let paths = WitcodePaths::with_base_dir(dir.path());

    let broker = ManualBrokerHarness::allow_all();
    let parent_server = MockServer::spawn(vec![
        tool_use_reply(agent_tool_use(
            "toolu_persist_unwritable",
            "Cannot persist",
            "should never start",
            None,
            Some(true),
        )),
        text_reply("parent saw storage error"),
    ])
    .await;
    let child_server = MockServer::spawn(vec![]).await;
    let services = build_split_host(&dir, &parent_server, &child_server, broker.broker_trait());

    // Sabotage the store directory after startup so the reservation write
    // fails. Launch must fail closed and start no child.
    let store_dir = paths.app_config_dir().join("subagents");
    if store_dir.exists() {
        std::fs::remove_dir_all(&store_dir).unwrap();
    }
    std::fs::write(&store_dir, b"not a directory").unwrap();

    let result = run_parent_turn(&services, &workspace, parent_session, "launch fail").await;
    assert_eq!(result.outcome.response, "parent saw storage error");
    let parent_requests = parent_server.finish().await;
    assert_eq!(parent_requests.len(), 2);
    let results = tool_result_texts(&parent_requests, 1);
    assert!(
        results
            .iter()
            .any(|text| text.contains("subagent_storage_error")),
        "tool result must surface the storage failure: {results:?}"
    );
    let child_requests = child_server.finish().await;
    assert!(
        child_requests.is_empty(),
        "no child turn may start when the task record cannot be persisted"
    );
    assert!(services.agent.subagent_registry().is_empty());
    assert!(services
        .agent
        .list_subagents(Some(parent_session))
        .is_empty());
    assert!(services
        .agent
        .subagent_registry()
        .last_store_error()
        .is_some_and(|message| message.contains("subagent task store")));
    // The sabotaging file is left untouched (not overwritten by a fallback).
    assert_eq!(
        std::fs::read(&store_dir).unwrap(),
        b"not a directory".to_vec()
    );
}

// ---------------------------------------------------------------------------
// 5. Background cancellation persists across restart
// ---------------------------------------------------------------------------

#[tokio::test]
async fn cancelled_background_task_survives_restart() {
    let dir = tempfile::tempdir().expect("tempdir");
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let parent_session = "ses-persist-cancelled-bg";

    let broker = ManualBrokerHarness::allow_all();
    let parent_server = MockServer::spawn(vec![
        tool_use_reply(agent_tool_use(
            "toolu_persist_cancel_bg",
            "Stoppable persisted background",
            "wait forever",
            None,
            Some(true),
        )),
        text_reply("parent moved on"),
    ])
    .await;
    let child_server = MockServer::spawn(vec![text_reply("never-delivered")]).await;
    let (child_provider, started_rx, release) = gate_child_provider(provider_adapter(
        &child_server.base_url,
        "ses-persist-child-cancel",
    ));
    let services = build_host_with_providers(
        &dir,
        provider_adapter(&parent_server.base_url, "ses-persist-parent-cancel"),
        child_provider,
        broker.broker_trait(),
    );

    let parent_agent = Arc::clone(&services.agent);
    let parent_workspace = workspace.clone();
    let parent_turn = tokio::spawn(async move {
        parent_agent
            .run_turn(
                AgentTurnRequest::new(parent_workspace, parent_session, "launch stoppable")
                    .with_model(TEST_PROVIDER, TEST_MODEL),
            )
            .await
    });
    wait_for_child_started(started_rx).await;
    let result = tokio::time::timeout(Duration::from_secs(5), parent_turn)
        .await
        .expect("parent turn must not wait for a background child")
        .expect("parent turn task should not panic")
        .expect("parent turn should succeed");
    assert_eq!(result.outcome.response, "parent moved on");

    let paths = WitcodePaths::with_base_dir(dir.path());
    let store_path = subagent_tasks_file(&paths);
    let running = services.agent.list_background_tasks(Some(parent_session));
    assert_eq!(running.len(), 1);
    assert_eq!(running[0].status, SubagentTaskStatus::Running);
    let running_record = running[0].clone();
    assert_eq!(
        read_store_json(&store_path)["tasks"][0]["status"],
        json!("running"),
        "reservation must be durable before the child settles"
    );

    assert!(
        services
            .agent
            .stop_subagent(&running_record.task_id, &running_record.execution_id)
            .await
    );
    wait_until(Duration::from_secs(5), "cancelled task settlement", || {
        services
            .agent
            .list_background_tasks(Some(parent_session))
            .first()
            .is_some_and(|task| task.status == SubagentTaskStatus::Cancelled)
    })
    .await;
    wait_until(Duration::from_secs(5), "subagent registry drain", || {
        services.agent.subagent_registry().is_empty()
    })
    .await;

    let before = services.agent.list_background_tasks(Some(parent_session));
    assert_eq!(before.len(), 1);
    let before = before[0].clone();
    assert_eq!(before.status, SubagentTaskStatus::Cancelled);
    assert_eq!(before.summary.as_deref(), Some("Subagent was cancelled."));
    assert_eq!(before.execution_id, running_record.execution_id);
    assert_eq!(before.started_at_ms, running_record.started_at_ms);
    assert_eq!(
        read_store_json(&store_path)["tasks"][0]["status"],
        json!("cancelled")
    );
    let _ = release;
    parent_server.abort();
    child_server.abort();
    drop(services);

    let restart_server = MockServer::spawn(vec![text_reply("unused")]).await;
    let provider = provider_adapter(&restart_server.base_url, "ses-persist-restart-cancel");
    let restarted = build_host_with_providers(
        &dir,
        Arc::clone(&provider),
        provider,
        ManualBrokerHarness::allow_all().broker_trait(),
    );
    let report = restarted.agent.subagent_recovery_report();
    assert_eq!(report.loaded_tasks, 1);
    assert!(report.interrupted_tasks.is_empty());
    let after = restarted.agent.list_background_tasks(Some(parent_session));
    assert_eq!(after.len(), 1);
    assert_eq!(after[0], before);
    assert_eq!(
        restarted
            .agent
            .subagent_registry()
            .pending_background_notifications(parent_session),
        0
    );
    restart_server.abort();
}

// ---------------------------------------------------------------------------
// 6. Foreground cancellation persists across restart
// ---------------------------------------------------------------------------

#[tokio::test]
async fn cancelled_foreground_subagent_survives_restart() {
    let dir = tempfile::tempdir().expect("tempdir");
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let parent_session = "ses-persist-cancelled-fg";

    let broker = ManualBrokerHarness::allow_all();
    let parent_server = MockServer::spawn(vec![
        tool_use_reply(agent_tool_use(
            "toolu_persist_cancel_fg",
            "Cancellable foreground",
            "work slowly",
            None,
            None,
        )),
        text_reply("parent after foreground cancel"),
    ])
    .await;
    let child_server = MockServer::spawn(vec![text_reply("never-delivered")]).await;
    let (child_provider, started_rx, _release) = gate_child_provider(provider_adapter(
        &child_server.base_url,
        "ses-persist-child-fg-cancel",
    ));
    let services = build_host_with_providers(
        &dir,
        provider_adapter(&parent_server.base_url, "ses-persist-parent-fg-cancel"),
        child_provider,
        broker.broker_trait(),
    );

    let parent_agent = Arc::clone(&services.agent);
    let parent_workspace = workspace.clone();
    let parent_turn = tokio::spawn(async move {
        parent_agent
            .run_turn(
                AgentTurnRequest::new(parent_workspace, parent_session, "delegate slow")
                    .with_model(TEST_PROVIDER, TEST_MODEL),
            )
            .await
    });
    wait_for_child_started(started_rx).await;
    assert_eq!(
        services.agent.cancel_subagents_for_session(parent_session),
        1
    );
    let result = tokio::time::timeout(Duration::from_secs(5), parent_turn)
        .await
        .expect("parent turn should finish after child cancellation")
        .expect("parent turn task should not panic")
        .expect("parent turn should succeed");
    assert_eq!(result.outcome.response, "parent after foreground cancel");
    wait_until(
        Duration::from_secs(5),
        "foreground cancellation settle",
        || {
            services
                .agent
                .list_subagents(Some(parent_session))
                .first()
                .is_some_and(|task| task.status == SubagentTaskStatus::Cancelled)
        },
    )
    .await;
    wait_until(Duration::from_secs(5), "subagent registry drain", || {
        services.agent.subagent_registry().is_empty()
    })
    .await;

    let before = services.agent.list_subagents(Some(parent_session));
    assert_eq!(before.len(), 1);
    let before = before[0].clone();
    assert_eq!(before.status, SubagentTaskStatus::Cancelled);
    assert!(!before.background);
    assert_eq!(before.summary.as_deref(), Some("Subagent was cancelled."));
    assert!(services
        .agent
        .list_background_tasks(Some(parent_session))
        .is_empty());
    let paths = WitcodePaths::with_base_dir(dir.path());
    let store_path = subagent_tasks_file(&paths);
    assert_eq!(
        read_store_json(&store_path)["tasks"][0]["status"],
        json!("cancelled")
    );
    parent_server.abort();
    child_server.abort();
    drop(services);

    let restart_server = MockServer::spawn(vec![text_reply("unused")]).await;
    let provider = provider_adapter(&restart_server.base_url, "ses-persist-restart-fg");
    let restarted = build_host_with_providers(
        &dir,
        Arc::clone(&provider),
        provider,
        ManualBrokerHarness::allow_all().broker_trait(),
    );
    assert_eq!(restarted.agent.subagent_recovery_report().loaded_tasks, 1);
    let after = restarted.agent.list_subagents(Some(parent_session));
    assert_eq!(after.len(), 1);
    assert_eq!(after[0], before);
    assert!(restarted
        .agent
        .list_background_tasks(Some(parent_session))
        .is_empty());
    assert_eq!(
        restarted
            .agent
            .subagent_registry()
            .pending_background_notifications(parent_session),
        0
    );
    restart_server.abort();
}
