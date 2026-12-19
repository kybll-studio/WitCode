//! Subagent explicit budget / timeout guardrail tests (SPEC §8.2 / §8.4,
//! design §C / T5).
//!
//! Covers:
//! 1. Definition `maxTokens` triggers `ErrorMaxBudget` → `failed` +
//!    `errorCode: subagent_budget_exceeded` (foreground tool error code,
//!    stopped payload, bounded summary, structured failed report).
//! 2. Parent `with_max_total_tokens` ∩ child definition ∩ host default (min
//!    wins), observable in `subagent_spawned.payload.budget`.
//! 3. Default explicit cap `DEFAULT_SUBAGENT_MAX_TOKENS` (never unbounded) and
//!    budget/scope guards cleaned after the turn.
//! 4. Definition `timeoutMs` with a hanging provider: cancelled and settled as
//!    `failed` (`subagent_timeout`), exactly one `subagent_stopped`, registry
//!    empty, background notification `<status>failed</status>` without
//!    `<usage>`.
//! 5. `stop_subagent` racing a timeout stays `cancelled` (both immediate and
//!    delayed-before-timeout stops).
//! 6. `maxTurns` exhaustion remains `subagent_failed` (not misreported as
//!    timeout or budget).

mod common;

use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use common::mock_server::{
    anthropic_text_sse, anthropic_tool_use_sse, sse_response, AnthropicToolUse, CapturedRequest,
    MockResponse, MockServer,
};
use common::{build_provider_client, ManualBrokerHarness, TEST_MODEL, TEST_PROVIDER};
use serde_json::{json, Value};
use tokio::sync::{watch, Notify};
use witcode_agent::error::CoreError;
use witcode_agent::events::{SessionEvent, SessionEventType};
use witcode_agent::provider::{ModelProvider, ModelRequest, ProviderCallContext};
use witcode_agent::runtime::ModelRetryPolicy;
use witcode_agent::turn::TurnResultType;
use witcode_agent::types::ModelTextResult;
use witcode_agent::BoxFuture;
use witcode_host::{
    AgentProviderRequest, AgentProviderResolver, AgentRuntimeUpdate, AgentTurnRequest,
    AgentTurnResult, HostOptions, HostServices, ProviderAdapter, ResolvedAgentProvider,
    DEFAULT_SUBAGENT_MAX_TOKENS,
};
use witcode_provider::ApiType;
use witcode_tools::{PermissionBroker, SubagentLaunchRequest, ToolContext};

fn fast_retry() -> ModelRetryPolicy {
    ModelRetryPolicy {
        max_attempts: 1,
        initial_delay_ms: 0,
        max_delay_ms: 0,
    }
}

fn path_text(path: &Path) -> String {
    path.to_string_lossy().to_string()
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
    broker: Arc<dyn PermissionBroker>,
) -> Arc<HostServices> {
    let resolver: Arc<dyn AgentProviderResolver> = Arc::new(SplitResolver { parent, child });
    let options = HostOptions::new(common::foreground_subagent_test_paths(dir.path()))
        .with_provider_resolver(resolver)
        .with_approval_broker(broker)
        .with_permission_timeout_ms(Some(5_000))
        .with_model_retry(fast_retry());
    Arc::new(HostServices::with_options(options).expect("host services should start"))
}

fn build_single_host(
    dir: &tempfile::TempDir,
    server: &MockServer,
    broker: Arc<dyn PermissionBroker>,
) -> Arc<HostServices> {
    let provider = provider_adapter(&server.base_url, "ses-budget-single-provider");
    build_host_with_providers(dir, provider.clone(), provider, broker)
}

/// Provider wrapper that signals when a call starts and hangs until the turn
/// cancellation token fires (or an explicit release). Makes timeout and
/// stop-race outcomes deterministic.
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

fn gate_provider(inner: Arc<dyn ModelProvider>) -> (Arc<dyn ModelProvider>, watch::Receiver<bool>) {
    let (started, started_rx) = watch::channel(false);
    let provider: Arc<dyn ModelProvider> = Arc::new(GatedProvider {
        inner,
        started,
        release: Arc::new(Notify::new()),
    });
    (provider, started_rx)
}

async fn wait_for_started(mut started_rx: watch::Receiver<bool>) {
    tokio::time::timeout(
        Duration::from_secs(5),
        started_rx.wait_for(|started| *started),
    )
    .await
    .expect("child provider did not start in time")
    .expect("child provider start watch closed");
}

fn text_reply_usage(text: &str, input: u64, output: u64) -> MockResponse {
    sse_response(anthropic_text_sse(&[text], input, output))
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

fn agent_tool_use_reply(
    tool_call_id: &str,
    description: &str,
    prompt: &str,
    subagent_type: Option<&str>,
) -> MockResponse {
    sse_response(anthropic_tool_use_sse(
        &["Delegating."],
        &[agent_tool_use(
            tool_call_id,
            description,
            prompt,
            subagent_type,
            None,
        )],
        20,
        8,
    ))
}

fn background_agent_tool_use_reply(
    tool_call_id: &str,
    description: &str,
    prompt: &str,
    subagent_type: Option<&str>,
) -> MockResponse {
    sse_response(anthropic_tool_use_sse(
        &[text_for_background_launch()],
        &[agent_tool_use(
            tool_call_id,
            description,
            prompt,
            subagent_type,
            Some(true),
        )],
        20,
        8,
    ))
}

fn text_for_background_launch() -> &'static str {
    "Launching in background."
}

fn read_tool_step(
    text: &str,
    tool_call_id: &str,
    file_path: &str,
    input: u64,
    output: u64,
) -> MockResponse {
    sse_response(anthropic_tool_use_sse(
        &[text],
        &[AnthropicToolUse::new(
            tool_call_id,
            "Read",
            json!({ "file_path": file_path }),
        )],
        input,
        output,
    ))
}

fn write_budget_agent(
    dir: &Path,
    name: &str,
    max_turns: Option<u32>,
    max_tokens: Option<u64>,
    timeout_ms: Option<u64>,
) {
    let agents_dir = dir.join(".witcode").join("agents");
    std::fs::create_dir_all(&agents_dir).unwrap();
    let mut frontmatter = format!("---\nname: {name}\ndescription: Budget helper for tests\n");
    if let Some(max_turns) = max_turns {
        frontmatter.push_str(&format!("maxTurns: {max_turns}\n"));
    }
    if let Some(max_tokens) = max_tokens {
        frontmatter.push_str(&format!("maxTokens: {max_tokens}\n"));
    }
    if let Some(timeout_ms) = timeout_ms {
        frontmatter.push_str(&format!("timeoutMs: {timeout_ms}\n"));
    }
    frontmatter.push_str("tools: Read, Glob\n---\nYou are the budget test helper.\n");
    std::fs::write(agents_dir.join(format!("{name}.md")), frontmatter).unwrap();
}

fn tool_context(
    workspace: &Path,
    session_id: &str,
    tool_call_id: &str,
    turn_id: &str,
) -> ToolContext {
    let mut context = ToolContext::new(workspace, workspace, session_id);
    context.tool_call_id = tool_call_id.to_string();
    context.turn_id = Some(turn_id.to_string());
    context.trace_id = format!("trace-{turn_id}");
    context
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

fn collect_json_strings(value: &Value, out: &mut Vec<String>) {
    match value {
        Value::String(text) => out.push(text.clone()),
        Value::Array(items) => {
            for item in items {
                collect_json_strings(item, out);
            }
        }
        Value::Object(object) => {
            for item in object.values() {
                collect_json_strings(item, out);
            }
        }
        _ => {}
    }
}

fn request_messages_text(request: &CapturedRequest) -> String {
    let mut strings = Vec::new();
    collect_json_strings(&request.body["messages"], &mut strings);
    strings.join("\n")
}

fn events_of_type(
    events: &[SessionEvent],
    session_id: &str,
    event_type: SessionEventType,
) -> Vec<SessionEvent> {
    events
        .iter()
        .filter(|event| event.session_id == session_id && event.event_type == event_type)
        .cloned()
        .collect()
}

#[derive(Clone)]
struct EventCollector {
    events: Arc<Mutex<Vec<SessionEvent>>>,
}

impl EventCollector {
    fn new(services: &HostServices) -> Self {
        let events = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&events);
        services.agent.subscribe_updates(Arc::new(move |update| {
            if let AgentRuntimeUpdate::AgentEvent(event) = update {
                sink.lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .push(event.clone());
            }
        }));
        Self { events }
    }

    fn all(&self) -> Vec<SessionEvent> {
        self.events
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    async fn wait_for_event(
        &self,
        session_id: &str,
        event_type: SessionEventType,
        timeout: Duration,
    ) -> SessionEvent {
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(event) = self
                .all()
                .into_iter()
                .find(|event| event.session_id == session_id && event.event_type == event_type)
            {
                return event;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for {event_type:?} on session {session_id}"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }
}

async fn wait_until_registry_empty(services: &HostServices, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    loop {
        if services.agent.subagent_registry().is_empty() {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "subagent registry did not drain (len={})",
            services.agent.subagent_registry().len()
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

async fn run_parent_turn(
    services: &HostServices,
    workspace: &Path,
    session_id: &str,
    input: &str,
) -> AgentTurnResult {
    services
        .agent
        .run_turn(
            AgentTurnRequest::new(workspace.to_path_buf(), session_id, input)
                .with_model(TEST_PROVIDER, TEST_MODEL),
        )
        .await
        .expect("parent turn should succeed")
}

// ---------------------------------------------------------------------------
// 1. Definition maxTokens triggers ErrorMaxBudget
// ---------------------------------------------------------------------------

#[tokio::test]
async fn definition_max_tokens_exceeded_settles_budget_exceeded() {
    let dir = tempfile::tempdir().expect("tempdir");
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let note = workspace.join("note.txt");
    std::fs::write(&note, "budget source note\n").unwrap();
    let note_text = path_text(&note);
    let parent_session = "ses-budget-definition";
    write_budget_agent(dir.path(), "budget-limited", None, Some(50), None);

    let broker = ManualBrokerHarness::allow_all();
    let server = MockServer::spawn(vec![
        agent_tool_use_reply(
            "toolu_budget_1",
            "Budget child",
            "do budgeted work",
            Some("budget-limited"),
        ),
        read_tool_step("step-one", "toolu_child_budget_read", &note_text, 20, 10),
        text_reply_usage("child-budget-text", 20, 10),
        text_reply_usage("parent saw budget failure", 10, 5),
    ])
    .await;
    let services = build_single_host(&dir, &server, broker.broker_trait());
    let collector = EventCollector::new(&services);

    let result = services
        .agent
        .run_turn(
            AgentTurnRequest::new(workspace.clone(), parent_session, "delegate budgeted")
                .with_model(TEST_PROVIDER, TEST_MODEL),
        )
        .await
        .expect("parent turn should continue after child budget failure");
    assert_eq!(result.outcome.result_type, TurnResultType::Success);
    assert_eq!(result.outcome.response, "parent saw budget failure");

    let requests = server.finish().await;
    assert_eq!(
        requests.len(),
        4,
        "budget failure must stop the child loop immediately (no extra requests)"
    );
    let parent_tool_results = tool_result_texts(&requests, 3);
    assert_eq!(parent_tool_results.len(), 1);
    let parent_tool_result = &parent_tool_results[0];
    assert!(
        parent_tool_result.contains("Subagent failed: subagent_budget_exceeded:"),
        "unexpected parent tool result: {parent_tool_result}"
    );
    assert!(parent_tool_result.contains("max 50, used 60"));
    assert!(parent_tool_result.contains("child-budget-text"));

    let events = collector.all();
    let spawned = events_of_type(&events, parent_session, SessionEventType::SubagentSpawned);
    assert_eq!(spawned.len(), 1);
    assert_eq!(spawned[0].payload["budget"]["maxTokens"], json!(50));
    assert!(spawned[0].payload["budget"].get("maxTurns").is_none());
    assert!(spawned[0].payload["budget"].get("timeoutMs").is_none());

    let stopped = events_of_type(&events, parent_session, SessionEventType::SubagentStopped);
    assert_eq!(stopped.len(), 1);
    assert_eq!(stopped[0].payload["status"], json!("failed"));
    assert_eq!(
        stopped[0].payload["errorCode"],
        json!("subagent_budget_exceeded")
    );
    let summary = stopped[0].payload["summary"].as_str().expect("summary");
    assert!(
        summary.starts_with("subagent_budget_exceeded:"),
        "unexpected summary: {summary}"
    );
    assert!(summary.contains("max 50, used 60"), "summary: {summary}");
    assert!(summary.chars().count() <= 500);
    assert_eq!(stopped[0].payload["totalTokens"], json!(60));
    assert_eq!(stopped[0].payload["totalToolUseCount"], json!(1));
    let report = &stopped[0].payload["report"];
    assert_eq!(report["status"], json!("failed"));
    assert_eq!(report["summary"], json!(summary));
    assert_eq!(report["errors"], json!([summary]));
    assert_eq!(report["tokensUsed"], json!(60));

    let tool_results = events_of_type(&events, parent_session, SessionEventType::ToolCallResult);
    let failed_call = tool_results
        .iter()
        .find(|event| event.payload["toolCallId"].as_str() == Some("toolu_budget_1"))
        .expect("Agent tool result event");
    assert_eq!(failed_call.payload["result"]["success"], json!(false));
    assert_eq!(
        failed_call.payload["result"]["error"]["code"],
        json!("subagent_budget_exceeded")
    );
    assert!(services.agent.subagent_registry().is_empty());
    assert!(
        services
            .agent
            .subagent_registry()
            .active_budget(parent_session)
            .is_none(),
        "parent turn budget guard must clear on turn exit"
    );
}

// ---------------------------------------------------------------------------
// 2. Parent budget ∩ child definition ∩ host default (min wins)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn parent_budget_is_stricter_than_definition_and_default() {
    let dir = tempfile::tempdir().expect("tempdir");
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let parent_session = "ses-budget-parent-min";
    write_budget_agent(dir.path(), "huge-budget", None, Some(999_999), None);

    let broker = ManualBrokerHarness::allow_all();
    let server = MockServer::spawn(vec![
        sse_response(anthropic_tool_use_sse(
            &["Delegating."],
            &[agent_tool_use(
                "toolu_budget_parent",
                "Parent-budgeted child",
                "do parent budgeted work",
                Some("huge-budget"),
                None,
            )],
            1,
            1,
        )),
        text_reply_usage("child-should-hit-parent-cap", 20, 10),
        text_reply_usage("parent finished", 1, 1),
    ])
    .await;
    let services = build_single_host(&dir, &server, broker.broker_trait());
    let collector = EventCollector::new(&services);

    let result = services
        .agent
        .run_turn(
            AgentTurnRequest::new(workspace.clone(), parent_session, "delegate under cap")
                .with_model(TEST_PROVIDER, TEST_MODEL)
                .with_max_total_tokens(10),
        )
        .await
        .expect("parent turn should succeed within its own budget");
    assert_eq!(result.outcome.result_type, TurnResultType::Success);
    assert_eq!(result.outcome.response, "parent finished");

    let requests = server.finish().await;
    assert_eq!(requests.len(), 3);
    let parent_tool_results = tool_result_texts(&requests, 2);
    assert_eq!(parent_tool_results.len(), 1);
    assert!(
        parent_tool_results[0].contains("Subagent failed: subagent_budget_exceeded:"),
        "unexpected tool result: {}",
        parent_tool_results[0]
    );
    assert!(parent_tool_results[0].contains("max 10, used 30"));

    let events = collector.all();
    let spawned = events_of_type(&events, parent_session, SessionEventType::SubagentSpawned);
    assert_eq!(spawned.len(), 1);
    assert_eq!(spawned[0].payload["budget"]["maxTokens"], json!(10));
    let stopped = events_of_type(&events, parent_session, SessionEventType::SubagentStopped);
    assert_eq!(stopped.len(), 1);
    assert_eq!(stopped[0].payload["status"], json!("failed"));
    assert_eq!(
        stopped[0].payload["errorCode"],
        json!("subagent_budget_exceeded")
    );
    assert!(stopped[0].payload["summary"]
        .as_str()
        .expect("summary")
        .contains("max 10, used 30"));
    assert!(services.agent.subagent_registry().is_empty());
}

// ---------------------------------------------------------------------------
// 3. Default explicit cap (never unbounded)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn default_budget_is_explicit_host_max_tokens() {
    assert_eq!(DEFAULT_SUBAGENT_MAX_TOKENS, 200_000);
    let dir = tempfile::tempdir().expect("tempdir");
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let parent_session = "ses-budget-default";

    let broker = ManualBrokerHarness::allow_all();
    let server = MockServer::spawn(vec![
        agent_tool_use_reply("toolu_budget_default", "Default child", "reply small", None),
        text_reply_usage("default-child-ok", 11, 7),
        text_reply_usage("parent ok", 10, 5),
    ])
    .await;
    let services = build_single_host(&dir, &server, broker.broker_trait());
    let collector = EventCollector::new(&services);

    let result = services
        .agent
        .run_turn(
            AgentTurnRequest::new(workspace.clone(), parent_session, "delegate default")
                .with_model(TEST_PROVIDER, TEST_MODEL),
        )
        .await
        .expect("parent turn should succeed");
    assert_eq!(result.outcome.result_type, TurnResultType::Success);
    let requests = server.finish().await;
    assert_eq!(requests.len(), 3);

    let events = collector.all();
    let spawned = events_of_type(&events, parent_session, SessionEventType::SubagentSpawned);
    assert_eq!(spawned.len(), 1);
    assert_eq!(
        spawned[0].payload["budget"]["maxTokens"],
        json!(DEFAULT_SUBAGENT_MAX_TOKENS)
    );
    assert!(spawned[0].payload["budget"].get("timeoutMs").is_none());
    let stopped = events_of_type(&events, parent_session, SessionEventType::SubagentStopped);
    assert_eq!(stopped.len(), 1);
    assert_eq!(stopped[0].payload["status"], json!("completed"));
    assert!(services
        .agent
        .subagent_registry()
        .active_budget(parent_session)
        .is_none());
    assert!(services
        .agent
        .subagent_registry()
        .active_scope(parent_session)
        .is_none());
}

// ---------------------------------------------------------------------------
// 4. Timeout failure settlement + background notification
// ---------------------------------------------------------------------------

#[tokio::test]
async fn timeout_settles_failed_and_notifies_parent_without_usage() {
    let dir = tempfile::tempdir().expect("tempdir");
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let parent_session = "ses-budget-timeout";
    // The child definition declares an explicit 120ms timeout.
    write_budget_agent(dir.path(), "timeout-helper", None, None, Some(120));

    let broker = ManualBrokerHarness::allow_all();
    let parent_server = MockServer::spawn(vec![
        background_agent_tool_use_reply(
            "toolu_budget_timeout",
            "Timed child",
            "hang until timed out",
            Some("timeout-helper"),
        ),
        text_reply_usage("parent moved on", 10, 5),
        text_reply_usage("parent notified", 10, 5),
    ])
    .await;
    let child_server = MockServer::spawn(vec![text_reply_usage("never-arrives", 10, 5)]).await;
    let (child_provider, started_rx) = gate_provider(provider_adapter(
        &child_server.base_url,
        "ses-budget-timeout-child",
    ));
    let services = build_host_with_providers(
        &dir,
        provider_adapter(&parent_server.base_url, "ses-budget-timeout-parent"),
        child_provider,
        broker.broker_trait(),
    );
    let collector = EventCollector::new(&services);

    let result = services
        .agent
        .run_turn(
            AgentTurnRequest::new(workspace.clone(), parent_session, "launch then time out")
                .with_model(TEST_PROVIDER, TEST_MODEL),
        )
        .await
        .expect("parent turn should not block on or fail with the child");
    assert_eq!(result.outcome.result_type, TurnResultType::Success);
    assert_eq!(result.outcome.response, "parent moved on");
    wait_for_started(started_rx).await;

    let spawned = collector
        .wait_for_event(
            parent_session,
            SessionEventType::SubagentSpawned,
            Duration::from_secs(5),
        )
        .await;
    assert_eq!(spawned.payload["budget"]["maxTokens"], json!(200_000));
    assert_eq!(spawned.payload["budget"]["timeoutMs"], json!(120));

    let stopped = collector
        .wait_for_event(
            parent_session,
            SessionEventType::SubagentStopped,
            Duration::from_secs(5),
        )
        .await;
    wait_until_registry_empty(&services, Duration::from_secs(5)).await;
    assert_eq!(stopped.payload["status"], json!("failed"));
    assert_eq!(stopped.payload["errorCode"], json!("subagent_timeout"));
    assert_eq!(stopped.payload["background"], json!(true));
    let summary = stopped.payload["summary"].as_str().expect("summary");
    assert!(summary.contains("subagent_timeout"), "summary: {summary}");
    assert!(summary.contains("120ms"), "summary: {summary}");
    assert!(summary.chars().count() <= 500);
    assert!(stopped.payload["totalDurationMs"].as_u64().unwrap_or(0) >= 100);

    // Exactly one terminal event and no Running ghost in the parent projection.
    tokio::time::sleep(Duration::from_millis(100)).await;
    let events = collector.all();
    assert_eq!(
        events_of_type(&events, parent_session, SessionEventType::SubagentStopped).len(),
        1
    );
    let snapshot = services
        .agent
        .conversation_snapshot(parent_session)
        .await
        .expect("parent snapshot");
    if let Some(subagents) = snapshot.subagents.as_ref() {
        assert!(
            subagents.running.is_empty(),
            "no Running subagent may remain: {:?}",
            subagents.running
        );
    }
    assert_eq!(
        services
            .agent
            .subagent_registry()
            .pending_background_notifications(parent_session),
        1
    );

    let second = run_parent_turn(&services, &workspace, parent_session, "what happened?").await;
    assert_eq!(second.outcome.response, "parent notified");
    let parent_requests = parent_server.finish().await;
    assert_eq!(parent_requests.len(), 3);
    let notification_text = request_messages_text(&parent_requests[2]);
    assert!(notification_text.contains("<task-notification>"));
    assert!(notification_text.contains("<status>failed</status>"));
    assert!(notification_text.contains("subagent_timeout"));
    assert!(notification_text.contains("120ms"));
    assert!(
        !notification_text.contains("<usage>"),
        "failed task notifications must not carry <usage>: {notification_text}"
    );
    drop(child_server);
}

#[tokio::test]
async fn foreground_timeout_returns_subagent_timeout_tool_error() {
    let dir = tempfile::tempdir().expect("tempdir");
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let parent_session = "ses-budget-timeout-fg";
    write_budget_agent(dir.path(), "timeout-fg-helper", None, None, Some(120));

    let broker = ManualBrokerHarness::allow_all();
    let parent_server = MockServer::spawn(vec![
        agent_tool_use_reply(
            "toolu_budget_timeout_fg",
            "Timed foreground child",
            "hang until timed out",
            Some("timeout-fg-helper"),
        ),
        text_reply_usage("parent saw timeout", 10, 5),
    ])
    .await;
    let child_server = MockServer::spawn(vec![text_reply_usage("never-arrives", 10, 5)]).await;
    let (child_provider, _started_rx) = gate_provider(provider_adapter(
        &child_server.base_url,
        "ses-budget-timeout-fg-child",
    ));
    let services = build_host_with_providers(
        &dir,
        provider_adapter(&parent_server.base_url, "ses-budget-timeout-fg-parent"),
        child_provider,
        broker.broker_trait(),
    );
    let collector = EventCollector::new(&services);

    let result = services
        .agent
        .run_turn(
            AgentTurnRequest::new(workspace.clone(), parent_session, "delegate fg timeout")
                .with_model(TEST_PROVIDER, TEST_MODEL),
        )
        .await
        .expect("parent turn should continue after child timeout");
    assert_eq!(result.outcome.result_type, TurnResultType::Success);
    assert_eq!(result.outcome.response, "parent saw timeout");

    let requests = parent_server.finish().await;
    assert_eq!(requests.len(), 2);
    let parent_tool_results = tool_result_texts(&requests, 1);
    assert_eq!(parent_tool_results.len(), 1);
    assert!(
        parent_tool_results[0].contains("Subagent failed: subagent_timeout:"),
        "unexpected tool result: {}",
        parent_tool_results[0]
    );
    assert!(parent_tool_results[0].contains("120ms"));

    let events = collector.all();
    let stopped = events_of_type(&events, parent_session, SessionEventType::SubagentStopped);
    assert_eq!(stopped.len(), 1);
    assert_eq!(stopped[0].payload["status"], json!("failed"));
    assert_eq!(stopped[0].payload["errorCode"], json!("subagent_timeout"));
    assert_eq!(stopped[0].payload["background"], json!(false));
    let tool_results = events_of_type(&events, parent_session, SessionEventType::ToolCallResult);
    let failed_call = tool_results
        .iter()
        .find(|event| event.payload["toolCallId"].as_str() == Some("toolu_budget_timeout_fg"))
        .expect("Agent tool result event");
    assert_eq!(failed_call.payload["result"]["success"], json!(false));
    assert_eq!(
        failed_call.payload["result"]["error"]["code"],
        json!("subagent_timeout")
    );
    assert!(services.agent.subagent_registry().is_empty());
    drop(child_server);
}

// ---------------------------------------------------------------------------
// 5. stop_subagent racing a timeout stays cancelled
// ---------------------------------------------------------------------------

async fn run_stop_before_timeout_scenario(agent_name: &str, timeout_ms: u64, stop_delay_ms: u64) {
    let dir = tempfile::tempdir().expect("tempdir");
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let parent_session = format!("ses-budget-stop-{agent_name}");
    write_budget_agent(dir.path(), agent_name, None, None, Some(timeout_ms));

    let broker = ManualBrokerHarness::allow_all();
    let parent_server = MockServer::spawn(vec![text_reply_usage("seed parent", 10, 5)]).await;
    let child_server = MockServer::spawn(vec![text_reply_usage("never-arrives", 10, 5)]).await;
    let (child_provider, started_rx) =
        gate_provider(provider_adapter(&child_server.base_url, agent_name));
    let services = build_host_with_providers(
        &dir,
        provider_adapter(&parent_server.base_url, "ses-budget-stop-parent"),
        child_provider,
        broker.broker_trait(),
    );
    let collector = EventCollector::new(&services);
    let seed = run_parent_turn(&services, &workspace, &parent_session, "seed").await;
    assert_eq!(seed.outcome.response, "seed parent");

    let port = services
        .agent
        .subagent_port()
        .expect("subagent port attached")
        .clone();
    let mut context = tool_context(
        &workspace,
        &parent_session,
        "toolu_budget_stop",
        "turn-budget-stop",
    );
    context.ports.subagent = Some(Arc::clone(&port));
    let launched = port
        .launch(
            SubagentLaunchRequest {
                description: "Stop-race child".to_string(),
                prompt: "wait forever".to_string(),
                subagent_type: Some(agent_name.to_string()),
                run_in_background: true,
                model: None,
                name: None,
                ..Default::default()
            },
            &context,
        )
        .await
        .expect("background launch should be accepted");
    let spawned = collector
        .wait_for_event(
            &parent_session,
            SessionEventType::SubagentSpawned,
            Duration::from_secs(5),
        )
        .await;
    assert_eq!(spawned.payload["budget"]["timeoutMs"], json!(timeout_ms));
    let task_id = launched["taskId"].as_str().expect("taskId").to_string();
    let execution_id = launched["executionId"]
        .as_str()
        .expect("executionId")
        .to_string();
    wait_for_started(started_rx).await;
    if stop_delay_ms > 0 {
        tokio::time::sleep(Duration::from_millis(stop_delay_ms)).await;
    }
    assert!(
        services.agent.stop_subagent(&task_id, &execution_id).await,
        "stop_subagent must match the running entry"
    );
    let stopped = collector
        .wait_for_event(
            &parent_session,
            SessionEventType::SubagentStopped,
            Duration::from_secs(5),
        )
        .await;
    wait_until_registry_empty(&services, Duration::from_secs(5)).await;
    assert_eq!(
        stopped.payload["status"],
        json!("cancelled"),
        "external stop must win over timeout: {:?}",
        stopped.payload
    );
    assert_eq!(stopped.payload["summary"], json!("Subagent was cancelled."));
    assert!(stopped.payload.get("errorCode").is_none());
    assert_eq!(stopped.payload["report"]["status"], json!("cancelled"));
    tokio::time::sleep(Duration::from_millis(100)).await;
    let events = collector.all();
    assert_eq!(
        events_of_type(&events, &parent_session, SessionEventType::SubagentStopped).len(),
        1
    );
    let parent_requests = parent_server.finish().await;
    assert_eq!(parent_requests.len(), 1);
    drop(child_server);
}

#[tokio::test]
async fn stop_subagent_before_timeout_stays_cancelled() {
    // Immediate stop with a long timeout.
    run_stop_before_timeout_scenario("stop-race-immediate", 2_000, 0).await;
    // Slightly delayed stop that still lands well before the short timeout.
    run_stop_before_timeout_scenario("stop-race-delayed", 500, 50).await;
}

// ---------------------------------------------------------------------------
// 6. maxTurns exhaustion remains subagent_failed
// ---------------------------------------------------------------------------

#[tokio::test]
async fn max_turns_failure_is_not_reported_as_timeout_or_budget() {
    let dir = tempfile::tempdir().expect("tempdir");
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let note = workspace.join("note.txt");
    std::fs::write(&note, "max turns source note\n").unwrap();
    let note_text = path_text(&note);
    let parent_session = "ses-budget-max-turns";
    write_budget_agent(dir.path(), "max-turns-helper", Some(1), None, None);

    let broker = ManualBrokerHarness::allow_all();
    let server = MockServer::spawn(vec![
        agent_tool_use_reply(
            "toolu_budget_max_turns",
            "Max turns child",
            "do one step then stop",
            Some("max-turns-helper"),
        ),
        read_tool_step(
            "partial-max-turns",
            "toolu_child_max_turns_read",
            &note_text,
            11,
            7,
        ),
        text_reply_usage("parent saw max turns failure", 10, 5),
    ])
    .await;
    let services = build_single_host(&dir, &server, broker.broker_trait());
    let collector = EventCollector::new(&services);

    let result = services
        .agent
        .run_turn(
            AgentTurnRequest::new(workspace.clone(), parent_session, "delegate max turns")
                .with_model(TEST_PROVIDER, TEST_MODEL),
        )
        .await
        .expect("parent turn should continue after child max turns failure");
    assert_eq!(result.outcome.result_type, TurnResultType::Success);

    let requests = server.finish().await;
    assert_eq!(requests.len(), 3);
    let parent_tool_results = tool_result_texts(&requests, 2);
    assert_eq!(parent_tool_results.len(), 1);
    assert!(
        parent_tool_results[0].contains("Subagent failed:"),
        "unexpected tool result: {}",
        parent_tool_results[0]
    );
    assert!(!parent_tool_results[0].contains("subagent_timeout"));
    assert!(!parent_tool_results[0].contains("subagent_budget_exceeded"));

    let events = collector.all();
    let spawned = events_of_type(&events, parent_session, SessionEventType::SubagentSpawned);
    assert_eq!(spawned.len(), 1);
    assert_eq!(spawned[0].payload["budget"]["maxTokens"], json!(200_000));
    assert_eq!(spawned[0].payload["budget"]["maxTurns"], json!(1));
    assert!(spawned[0].payload["budget"].get("timeoutMs").is_none());

    let stopped = events_of_type(&events, parent_session, SessionEventType::SubagentStopped);
    assert_eq!(stopped.len(), 1);
    assert_eq!(stopped[0].payload["status"], json!("failed"));
    assert_eq!(stopped[0].payload["errorCode"], json!("subagent_failed"));
    let summary = stopped[0].payload["summary"].as_str().expect("summary");
    assert!(summary.contains("error_max_turns"), "summary: {summary}");
    assert!(!summary.contains("subagent_timeout"));
    assert!(!summary.contains("subagent_budget_exceeded"));

    let tool_results = events_of_type(&events, parent_session, SessionEventType::ToolCallResult);
    let failed_call = tool_results
        .iter()
        .find(|event| event.payload["toolCallId"].as_str() == Some("toolu_budget_max_turns"))
        .expect("Agent tool result event");
    assert_eq!(
        failed_call.payload["result"]["error"]["code"],
        json!("subagent_failed")
    );
    assert!(services.agent.subagent_registry().is_empty());
}
