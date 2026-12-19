//! Subagent output artifact and `canReadOutputFile` tests (SPEC §8.2 / §8.4,
//! design §D / T6).
//!
//! Covers:
//! 1. Real background turn with a `Read`/`Bash`-capable parent: launch receipt
//!    tells the model where `output.txt` is, `output.txt`/`metadata.json` are
//!    written on settlement, the next parent turn receives `<output-file>`, and
//!    metadata never contains prompt/credentials.
//! 2. Parent without `Read`/`Bash`: receipt uses the "In your own words"
//!    branch (no `output_file:`/`Do not duplicate`), `canReadOutputFile` is
//!    false, but artifacts are still written and the notification still carries
//!    `<output-file>`.
//! 3. `canReadOutputFile`/`outputFile` structured values for an active-scope
//!    direct launch (unrestricted vs `Glob`/`Grep` only).
//! 4. Failed and cancelled runs write the expected `output.txt` content and
//!    metadata status.
//! 5. Path safety: unsafe `parent_session_id` never creates escaping paths,
//!    omits `outputFile`, and never panics; helper rejects unsafe components,
//!    non-directory levels and symlinks; oversized output is capped at 1 MiB.
//! 6. `<output-file>` renderer position + XML escaping.

mod common;

use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use common::mock_server::{
    anthropic_text_sse, anthropic_tool_use_sse, json_response, sse_response, AnthropicToolUse,
    CapturedRequest, MockResponse, MockServer,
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
    render_background_task_notification, subagent_output_dir, subagent_output_file_text,
    write_subagent_output_artifacts, AgentProviderRequest, AgentProviderResolver,
    AgentRuntimeUpdate, AgentTurnRequest, AgentTurnResult, BackgroundTaskNotification, HostOptions,
    HostServices, ProviderAdapter, ResolvedAgentProvider, SubagentRunMetadata, SubagentTaskStatus,
    ToolScope, WitcodePaths, SUBAGENT_CANCELLED_OUTPUT, SUBAGENT_COMPLETED_EMPTY_OUTPUT,
    SUBAGENT_OUTPUT_FILE_MAX_BYTES, SUBAGENT_OUTPUT_METADATA_SCHEMA_VERSION,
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
    let options = HostOptions::new(WitcodePaths::with_base_dir(dir.path()))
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
    let provider = provider_adapter(&server.base_url, "ses-output-single-provider");
    build_host_with_providers(dir, provider.clone(), provider, broker)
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

fn gate_provider(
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

fn background_agent_tool_use_reply(
    tool_call_id: &str,
    description: &str,
    prompt: &str,
) -> MockResponse {
    sse_response(anthropic_tool_use_sse(
        &["Launching in background."],
        &[agent_tool_use(
            tool_call_id,
            description,
            prompt,
            None,
            Some(true),
        )],
        20,
        8,
    ))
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

fn read_metadata(output_file: &Path) -> (Value, String) {
    let metadata_path = output_file
        .parent()
        .expect("output parent")
        .join("metadata.json");
    let raw = std::fs::read_to_string(&metadata_path)
        .unwrap_or_else(|error| panic!("metadata.json should be readable: {error}"));
    let parsed: Value = serde_json::from_str(&raw).expect("metadata.json should be valid JSON");
    (parsed, raw)
}

fn sample_metadata(output_file: &str) -> SubagentRunMetadata {
    SubagentRunMetadata {
        schema_version: SUBAGENT_OUTPUT_METADATA_SCHEMA_VERSION,
        agent_id: "agent_meta".to_string(),
        task_id: "agent_meta".to_string(),
        execution_id: "exec_meta".to_string(),
        child_session_id: "subagent_meta".to_string(),
        parent_session_id: "ses_meta_parent".to_string(),
        parent_tool_call_id: "toolu_meta".to_string(),
        agent_type: "general-purpose".to_string(),
        description: "metadata helper".to_string(),
        status: "completed".to_string(),
        output_file: output_file.to_string(),
        started_at_ms: 10,
        ended_at_ms: 20,
        total_duration_ms: 10,
        total_tokens: 7,
        total_tool_use_count: 1,
    }
}

// ---------------------------------------------------------------------------
// 1. Background real turn with a Read/Bash-capable parent
// ---------------------------------------------------------------------------

#[tokio::test]
async fn background_output_file_and_metadata_written_and_notified() {
    let dir = tempfile::tempdir().expect("tempdir");
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let parent_session = "ses-output-readable-parent";

    let broker = ManualBrokerHarness::allow_all();
    let parent_server = MockServer::spawn(vec![
        background_agent_tool_use_reply("toolu_output_bg", "Output child", "SECRET-PROMPT-TEXT-77"),
        text_reply_usage("parent moved on", 10, 5),
        text_reply_usage("parent notified", 10, 5),
    ])
    .await;
    let child_server =
        MockServer::spawn(vec![text_reply_usage("background-output-report-77", 13, 7)]).await;
    let (child_provider, started_rx, release) = gate_provider(provider_adapter(
        &child_server.base_url,
        "ses-output-readable-child",
    ));
    let services = build_host_with_providers(
        &dir,
        provider_adapter(
            &parent_server.base_url,
            "ses-output-readable-parent-provider",
        ),
        child_provider,
        broker.broker_trait(),
    );
    let collector = EventCollector::new(&services);

    let result = services
        .agent
        .run_turn(
            AgentTurnRequest::new(workspace.clone(), parent_session, "delegate in background")
                .with_model(TEST_PROVIDER, TEST_MODEL),
        )
        .await
        .expect("parent turn should not wait for the background child");
    assert_eq!(result.outcome.result_type, TurnResultType::Success);
    assert_eq!(result.outcome.response, "parent moved on");

    let spawned = collector
        .wait_for_event(
            parent_session,
            SessionEventType::SubagentSpawned,
            Duration::from_secs(5),
        )
        .await;
    let agent_id = spawned.payload["agentId"]
        .as_str()
        .expect("agentId")
        .to_string();
    let task_id = spawned.payload["taskId"]
        .as_str()
        .expect("taskId")
        .to_string();
    let execution_id = spawned.payload["executionId"]
        .as_str()
        .expect("executionId")
        .to_string();
    let child_session_id = spawned.payload["childSessionId"]
        .as_str()
        .expect("childSessionId")
        .to_string();
    let expected_output_file = services
        .paths
        .cli_agents_dir()
        .join(parent_session)
        .join(&agent_id)
        .join("output.txt");
    let expected_output_text = path_text(&expected_output_file);
    assert!(expected_output_file.starts_with(services.paths.cli_agents_dir()));
    assert!(!expected_output_file.starts_with(&workspace));
    assert!(!expected_output_text.contains(".."));

    wait_for_started(started_rx).await;
    release.notify_one();

    let stopped = collector
        .wait_for_event(
            parent_session,
            SessionEventType::SubagentStopped,
            Duration::from_secs(5),
        )
        .await;
    wait_until_registry_empty(&services, Duration::from_secs(5)).await;
    assert_eq!(stopped.payload["status"], json!("completed"));
    assert_eq!(
        stopped.payload["summary"],
        json!("background-output-report-77")
    );
    assert_eq!(stopped.payload["outputFile"], json!(expected_output_text));

    let output_text = std::fs::read_to_string(&expected_output_file)
        .expect("output.txt should be written and readable");
    assert_eq!(output_text, "background-output-report-77");

    let (metadata, metadata_raw) = read_metadata(&expected_output_file);
    let object = metadata.as_object().expect("metadata object");
    let expected_keys = [
        "agentId",
        "agentType",
        "childSessionId",
        "description",
        "endedAtMs",
        "executionId",
        "outputFile",
        "parentSessionId",
        "parentToolCallId",
        "schemaVersion",
        "startedAtMs",
        "status",
        "taskId",
        "totalDurationMs",
        "totalTokens",
        "totalToolUseCount",
    ];
    let mut actual_keys: Vec<&str> = object.keys().map(String::as_str).collect();
    actual_keys.sort_unstable();
    let mut expected_keys_sorted = expected_keys.to_vec();
    expected_keys_sorted.sort_unstable();
    assert_eq!(
        actual_keys, expected_keys_sorted,
        "metadata keys: {metadata}"
    );
    assert_eq!(
        metadata["schemaVersion"],
        json!(SUBAGENT_OUTPUT_METADATA_SCHEMA_VERSION)
    );
    assert_eq!(metadata["agentId"], json!(agent_id));
    assert_eq!(metadata["taskId"], json!(task_id));
    assert_eq!(metadata["executionId"], json!(execution_id));
    assert_eq!(metadata["childSessionId"], json!(child_session_id));
    assert_eq!(metadata["parentSessionId"], json!(parent_session));
    assert_eq!(metadata["parentToolCallId"], json!("toolu_output_bg"));
    assert_eq!(metadata["agentType"], json!("general-purpose"));
    assert_eq!(metadata["description"], json!("Output child"));
    assert_eq!(metadata["status"], json!("completed"));
    assert_eq!(metadata["outputFile"], json!(expected_output_text));
    assert_eq!(metadata["totalTokens"], json!(20));
    assert_eq!(metadata["totalToolUseCount"], json!(0));
    assert!(metadata["startedAtMs"].as_i64().unwrap_or(0) > 0);
    assert!(
        metadata["endedAtMs"].as_i64().unwrap_or(0)
            >= metadata["startedAtMs"].as_i64().unwrap_or(0)
    );
    assert!(metadata["totalDurationMs"].as_u64().is_some());
    assert!(!metadata_raw.contains("SECRET-PROMPT-TEXT-77"));
    assert!(!metadata_raw.contains("integration-test-key"));
    assert!(!metadata_raw.contains("apiKey"));
    assert!(!metadata_raw.contains("api_key"));
    assert!(!object.contains_key("prompt"));
    assert!(!object.contains_key("input"));
    assert!(!object.contains_key("environment"));
    assert!(!object.contains_key("credentials"));

    let second = run_parent_turn(&services, &workspace, parent_session, "what happened?").await;
    assert_eq!(second.outcome.response, "parent notified");
    let parent_requests = parent_server.finish().await;
    assert_eq!(parent_requests.len(), 3);
    let parent_tool_results = tool_result_texts(&parent_requests, 1);
    assert_eq!(parent_tool_results.len(), 1);
    let receipt = &parent_tool_results[0];
    assert!(
        receipt.contains("Async agent launched successfully"),
        "unexpected receipt: {receipt}"
    );
    assert!(receipt.contains("Do not duplicate"), "receipt: {receipt}");
    assert!(
        receipt.contains(&format!("output_file: {expected_output_text}")),
        "receipt: {receipt}"
    );
    assert!(!receipt.contains("In your own words"), "receipt: {receipt}");

    let notification_text = request_messages_text(&parent_requests[2]);
    assert!(notification_text.contains("<task-notification>"));
    assert!(notification_text.contains(&format!(
        "<output-file>{expected_output_text}</output-file>"
    )));
    assert!(notification_text.contains("<status>completed</status>"));
    assert!(
        expected_output_file.exists(),
        "output file must remain readable for the parent"
    );
    let child_requests = child_server.finish().await;
    assert_eq!(child_requests.len(), 1);
}

// ---------------------------------------------------------------------------
// 2. Parent without Read/Bash
// ---------------------------------------------------------------------------

#[tokio::test]
async fn restricted_parent_gets_no_read_hint_but_output_file_is_still_written_and_notified() {
    let dir = tempfile::tempdir().expect("tempdir");
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let parent_session = "ses-output-restricted-parent";

    let broker = ManualBrokerHarness::allow_all();
    let parent_server = MockServer::spawn(vec![
        background_agent_tool_use_reply(
            "toolu_output_restricted",
            "Restricted child",
            "do restricted background work",
        ),
        text_reply_usage("parent moved on", 10, 5),
        text_reply_usage("parent notified", 10, 5),
    ])
    .await;
    let child_server =
        MockServer::spawn(vec![text_reply_usage("restricted-output-report-9", 11, 7)]).await;
    let (child_provider, started_rx, release) = gate_provider(provider_adapter(
        &child_server.base_url,
        "ses-output-restricted-child",
    ));
    let services = build_host_with_providers(
        &dir,
        provider_adapter(
            &parent_server.base_url,
            "ses-output-restricted-parent-provider",
        ),
        child_provider,
        broker.broker_trait(),
    );
    let collector = EventCollector::new(&services);

    // Agent must stay callable while Read/Bash are withheld from the parent.
    let result = services
        .agent
        .run_turn(
            AgentTurnRequest::new(workspace.clone(), parent_session, "launch restricted")
                .with_model(TEST_PROVIDER, TEST_MODEL)
                .with_allowed_tools(vec![
                    "Agent".to_string(),
                    "Glob".to_string(),
                    "Grep".to_string(),
                ]),
        )
        .await
        .expect("parent turn should succeed");
    assert_eq!(result.outcome.result_type, TurnResultType::Success);
    assert_eq!(result.outcome.response, "parent moved on");

    let spawned = collector
        .wait_for_event(
            parent_session,
            SessionEventType::SubagentSpawned,
            Duration::from_secs(5),
        )
        .await;
    let agent_id = spawned.payload["agentId"]
        .as_str()
        .expect("agentId")
        .to_string();
    let expected_output_file = services
        .paths
        .cli_agents_dir()
        .join(parent_session)
        .join(&agent_id)
        .join("output.txt");
    let expected_output_text = path_text(&expected_output_file);

    wait_for_started(started_rx).await;
    release.notify_one();
    let stopped = collector
        .wait_for_event(
            parent_session,
            SessionEventType::SubagentStopped,
            Duration::from_secs(5),
        )
        .await;
    wait_until_registry_empty(&services, Duration::from_secs(5)).await;
    assert_eq!(stopped.payload["status"], json!("completed"));
    assert_eq!(stopped.payload["outputFile"], json!(expected_output_text));
    assert_eq!(
        std::fs::read_to_string(&expected_output_file).expect("output.txt should be written"),
        "restricted-output-report-9"
    );
    let (metadata, _) = read_metadata(&expected_output_file);
    assert_eq!(metadata["status"], json!("completed"));

    let second = run_parent_turn(&services, &workspace, parent_session, "what happened?").await;
    assert_eq!(second.outcome.response, "parent notified");
    let parent_requests = parent_server.finish().await;
    assert_eq!(parent_requests.len(), 3);
    let parent_tool_results = tool_result_texts(&parent_requests, 1);
    assert_eq!(parent_tool_results.len(), 1);
    let receipt = &parent_tool_results[0];
    assert!(
        receipt.contains("In your own words"),
        "restricted receipt must use the no-read branch: {receipt}"
    );
    assert!(!receipt.contains("Do not duplicate"), "receipt: {receipt}");
    assert!(!receipt.contains("output_file:"), "receipt: {receipt}");
    assert!(
        !receipt.contains(&expected_output_text),
        "receipt: {receipt}"
    );

    let notification_text = request_messages_text(&parent_requests[2]);
    assert!(notification_text.contains(&format!(
        "<output-file>{expected_output_text}</output-file>"
    )));
    assert!(notification_text.contains("<status>completed</status>"));
    let child_requests = child_server.finish().await;
    assert_eq!(child_requests.len(), 1);
}

#[tokio::test]
async fn can_read_output_file_reflects_parent_active_scope_json() {
    let dir = tempfile::tempdir().expect("tempdir");
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let parent_session = "ses-output-scope-json";

    let broker = ManualBrokerHarness::allow_all();
    let parent_server = MockServer::spawn(vec![text_reply_usage("seed parent", 10, 5)]).await;
    let child_server = MockServer::spawn(vec![
        text_reply_usage("child-ok-1", 10, 5),
        text_reply_usage("child-ok-2", 10, 5),
    ])
    .await;
    let services = build_host_with_providers(
        &dir,
        provider_adapter(&parent_server.base_url, "ses-output-scope-parent-provider"),
        provider_adapter(&child_server.base_url, "ses-output-scope-child-provider"),
        broker.broker_trait(),
    );
    let seed = run_parent_turn(&services, &workspace, parent_session, "seed").await;
    assert_eq!(seed.outcome.response, "seed parent");

    let port = services
        .agent
        .subagent_port()
        .expect("subagent port attached")
        .clone();
    let registry = services.agent.subagent_registry();

    // Unrestricted active scope: Read/Bash allowed -> canReadOutputFile true.
    registry.set_active_scope(parent_session, ToolScope::unrestricted());
    let mut context = tool_context(
        &workspace,
        parent_session,
        "toolu_scope_allowed",
        "turn-scope-allowed",
    );
    context.ports.subagent = Some(Arc::clone(&port));
    let launched = port
        .launch(
            SubagentLaunchRequest {
                description: "Scope allowed child".to_string(),
                prompt: "work".to_string(),
                subagent_type: None,
                run_in_background: true,
                model: None,
                name: None,
                ..Default::default()
            },
            &context,
        )
        .await
        .expect("background launch should be accepted");
    let agent_id = launched["agentId"].as_str().expect("agentId").to_string();
    let expected = path_text(
        &services
            .paths
            .cli_agents_dir()
            .join(parent_session)
            .join(&agent_id)
            .join("output.txt"),
    );
    assert_eq!(launched["canReadOutputFile"], json!(true));
    assert_eq!(launched["outputFile"], json!(expected));
    wait_until_registry_empty(&services, Duration::from_secs(5)).await;

    // Restricted active scope (Glob/Grep only): no Read/Bash -> false, but the
    // outputFile path is still reported.
    let restricted = ToolScope::from_lists(Some(&["Glob".to_string(), "Grep".to_string()]), &[]);
    registry.set_active_scope(parent_session, restricted);
    let mut context = tool_context(
        &workspace,
        parent_session,
        "toolu_scope_restricted",
        "turn-scope-restricted",
    );
    context.ports.subagent = Some(Arc::clone(&port));
    let launched = port
        .launch(
            SubagentLaunchRequest {
                description: "Scope restricted child".to_string(),
                prompt: "work".to_string(),
                subagent_type: None,
                run_in_background: true,
                model: None,
                name: None,
                ..Default::default()
            },
            &context,
        )
        .await
        .expect("background launch should be accepted");
    let agent_id = launched["agentId"].as_str().expect("agentId").to_string();
    let expected = path_text(
        &services
            .paths
            .cli_agents_dir()
            .join(parent_session)
            .join(&agent_id)
            .join("output.txt"),
    );
    assert_eq!(launched["canReadOutputFile"], json!(false));
    assert_eq!(launched["outputFile"], json!(expected));
    wait_until_registry_empty(&services, Duration::from_secs(5)).await;
    registry.clear_active_scope(parent_session);

    let parent_requests = parent_server.finish().await;
    assert_eq!(parent_requests.len(), 1);
    let child_requests = child_server.finish().await;
    assert_eq!(child_requests.len(), 2);
}

// ---------------------------------------------------------------------------
// 3. Failed and cancelled artifacts
// ---------------------------------------------------------------------------

#[tokio::test]
async fn failed_subagent_writes_summary_artifact_and_failed_metadata() {
    let dir = tempfile::tempdir().expect("tempdir");
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let parent_session = "ses-output-failed";

    let broker = ManualBrokerHarness::allow_all();
    let parent_server = MockServer::spawn(vec![text_reply_usage("seed parent", 10, 5)]).await;
    let child_server = MockServer::spawn(vec![json_response(
        500,
        json!({"type": "error", "error": {"type": "api_error", "message": "child-failed-77"}}),
    )])
    .await;
    let services = build_host_with_providers(
        &dir,
        provider_adapter(&parent_server.base_url, "ses-output-failed-parent-provider"),
        provider_adapter(&child_server.base_url, "ses-output-failed-child-provider"),
        broker.broker_trait(),
    );
    let collector = EventCollector::new(&services);
    let seed = run_parent_turn(&services, &workspace, parent_session, "seed").await;
    assert_eq!(seed.outcome.response, "seed parent");

    let port = services
        .agent
        .subagent_port()
        .expect("subagent port attached")
        .clone();
    let mut context = tool_context(
        &workspace,
        parent_session,
        "toolu_output_failed",
        "turn-output-failed",
    );
    context.ports.subagent = Some(Arc::clone(&port));
    let launched = port
        .launch(
            SubagentLaunchRequest {
                description: "Failing child".to_string(),
                prompt: "fail".to_string(),
                subagent_type: None,
                run_in_background: true,
                model: None,
                name: None,
                ..Default::default()
            },
            &context,
        )
        .await
        .expect("background launch should be accepted");
    let agent_id = launched["agentId"].as_str().expect("agentId").to_string();
    let expected_output_file = services
        .paths
        .cli_agents_dir()
        .join(parent_session)
        .join(&agent_id)
        .join("output.txt");

    let stopped = collector
        .wait_for_event(
            parent_session,
            SessionEventType::SubagentStopped,
            Duration::from_secs(5),
        )
        .await;
    wait_until_registry_empty(&services, Duration::from_secs(5)).await;
    assert_eq!(stopped.payload["status"], json!("failed"));
    assert_eq!(stopped.payload["errorCode"], json!("subagent_failed"));
    assert_eq!(
        stopped.payload["outputFile"],
        json!(path_text(&expected_output_file))
    );
    let summary = stopped.payload["summary"].as_str().expect("summary");
    assert!(!summary.is_empty());
    let output_text = std::fs::read_to_string(&expected_output_file)
        .expect("failed output.txt should be written");
    assert_eq!(output_text, summary);
    let (metadata, _) = read_metadata(&expected_output_file);
    assert_eq!(metadata["status"], json!("failed"));
    assert_eq!(
        metadata["outputFile"],
        json!(path_text(&expected_output_file))
    );
    assert_eq!(metadata["description"], json!("Failing child"));

    let parent_requests = parent_server.finish().await;
    assert_eq!(parent_requests.len(), 1);
    let child_requests = child_server.finish().await;
    assert_eq!(child_requests.len(), 1);
}

#[tokio::test]
async fn cancelled_subagent_writes_cancelled_artifact_and_metadata() {
    let dir = tempfile::tempdir().expect("tempdir");
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let parent_session = "ses-output-cancelled";

    let broker = ManualBrokerHarness::allow_all();
    let parent_server = MockServer::spawn(vec![text_reply_usage("seed parent", 10, 5)]).await;
    let child_server = MockServer::spawn(vec![text_reply_usage("never-arrives", 10, 5)]).await;
    let (child_provider, started_rx, _release) = gate_provider(provider_adapter(
        &child_server.base_url,
        "ses-output-cancelled-child",
    ));
    let services = build_host_with_providers(
        &dir,
        provider_adapter(
            &parent_server.base_url,
            "ses-output-cancelled-parent-provider",
        ),
        child_provider,
        broker.broker_trait(),
    );
    let collector = EventCollector::new(&services);
    let seed = run_parent_turn(&services, &workspace, parent_session, "seed").await;
    assert_eq!(seed.outcome.response, "seed parent");

    let port = services
        .agent
        .subagent_port()
        .expect("subagent port attached")
        .clone();
    let mut context = tool_context(
        &workspace,
        parent_session,
        "toolu_output_cancelled",
        "turn-output-cancelled",
    );
    context.ports.subagent = Some(Arc::clone(&port));
    let launched = port
        .launch(
            SubagentLaunchRequest {
                description: "Cancelled child".to_string(),
                prompt: "wait forever".to_string(),
                subagent_type: None,
                run_in_background: true,
                model: None,
                name: None,
                ..Default::default()
            },
            &context,
        )
        .await
        .expect("background launch should be accepted");
    let agent_id = launched["agentId"].as_str().expect("agentId").to_string();
    let task_id = launched["taskId"].as_str().expect("taskId").to_string();
    let execution_id = launched["executionId"]
        .as_str()
        .expect("executionId")
        .to_string();
    let expected_output_file = services
        .paths
        .cli_agents_dir()
        .join(parent_session)
        .join(&agent_id)
        .join("output.txt");

    wait_for_started(started_rx).await;
    assert!(
        services.agent.stop_subagent(&task_id, &execution_id).await,
        "stop_subagent must match the running entry"
    );
    let stopped = collector
        .wait_for_event(
            parent_session,
            SessionEventType::SubagentStopped,
            Duration::from_secs(5),
        )
        .await;
    wait_until_registry_empty(&services, Duration::from_secs(5)).await;
    assert_eq!(stopped.payload["status"], json!("cancelled"));
    assert_eq!(
        stopped.payload["outputFile"],
        json!(path_text(&expected_output_file))
    );
    assert_eq!(
        std::fs::read_to_string(&expected_output_file).expect("output.txt should be written"),
        SUBAGENT_CANCELLED_OUTPUT
    );
    let (metadata, _) = read_metadata(&expected_output_file);
    assert_eq!(metadata["status"], json!("cancelled"));
    assert_eq!(
        metadata["outputFile"],
        json!(path_text(&expected_output_file))
    );
    let parent_requests = parent_server.finish().await;
    assert_eq!(parent_requests.len(), 1);
    drop(child_server);
}

// ---------------------------------------------------------------------------
// 4. Path safety
// ---------------------------------------------------------------------------

#[tokio::test]
async fn unsafe_parent_session_id_never_creates_escaping_output_paths() {
    let dir = tempfile::tempdir().expect("tempdir");
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();

    let broker = ManualBrokerHarness::allow_all();
    let server = MockServer::spawn(vec![text_reply_usage("child", 10, 5)]).await;
    let services = build_single_host(&dir, &server, broker.broker_trait());
    let port = services
        .agent
        .subagent_port()
        .expect("subagent port attached")
        .clone();
    let escaped_session = "../escape";
    let mut context = tool_context(
        &workspace,
        escaped_session,
        "toolu_output_escape",
        "turn-output-escape",
    );
    context.ports.subagent = Some(Arc::clone(&port));
    let launched = port
        .launch(
            SubagentLaunchRequest {
                description: "Escaping child".to_string(),
                prompt: "work".to_string(),
                subagent_type: None,
                run_in_background: true,
                model: None,
                name: None,
                ..Default::default()
            },
            &context,
        )
        .await
        .expect("launch must stay non-panicking and succeed without an output path");
    assert_eq!(launched["status"], json!("async_launched"));
    assert!(
        launched.get("outputFile").is_none(),
        "unsafe parent session path must not produce outputFile: {launched}"
    );
    assert_eq!(launched["canReadOutputFile"], json!(false));

    wait_until_registry_empty(&services, Duration::from_secs(5)).await;
    let paths = WitcodePaths::with_base_dir(dir.path());
    assert!(
        !paths.cli_agents_dir().exists(),
        "unsafe path must not create the agents output root"
    );
    assert!(!dir
        .path()
        .join(".witcode")
        .join("cli")
        .join("escape")
        .exists());
    server.abort();
}

#[test]
fn subagent_output_dir_rejects_unsafe_components_and_non_directories() {
    let dir = tempfile::tempdir().expect("tempdir");
    let paths = WitcodePaths::with_base_dir(dir.path());

    let valid = subagent_output_dir(&paths, "ses-valid_1", "agent_abc123")
        .expect("safe components should resolve");
    assert_eq!(
        valid,
        paths
            .cli_agents_dir()
            .join("ses-valid_1")
            .join("agent_abc123")
    );

    for bad_parent in [
        "",
        ".",
        "..",
        "../escape",
        "a/b",
        "a\\b",
        "C:drive",
        "CON",
        "ses x",
        "ses\u{0}x",
        &"a".repeat(256),
    ] {
        assert!(
            subagent_output_dir(&paths, bad_parent, "agent_ok").is_none(),
            "parent component must be rejected: {bad_parent:?}"
        );
    }
    for bad_agent in [
        "",
        ".",
        "..",
        "../x",
        "agent/../x",
        "agent.1",
        "agent x",
        "agent:1",
        "agent\u{0}x",
        &"a".repeat(129),
    ] {
        assert!(
            subagent_output_dir(&paths, "ses_ok", bad_agent).is_none(),
            "agent component must be rejected: {bad_agent:?}"
        );
    }

    // Existing path levels must be plain directories.
    let root = paths.cli_agents_dir();
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join("ses-file-level"), b"not a dir").unwrap();
    assert!(subagent_output_dir(&paths, "ses-file-level", "agent_ok").is_none());

    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;
        let outside = dir.path().join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        symlink(&outside, root.join("ses-symlink-parent")).unwrap();
        assert!(subagent_output_dir(&paths, "ses-symlink-parent", "agent_ok").is_none());

        std::fs::create_dir_all(root.join("ses-plain")).unwrap();
        symlink(&outside, root.join("ses-plain").join("agent_symlink")).unwrap();
        assert!(subagent_output_dir(&paths, "ses-plain", "agent_symlink").is_none());
    }
}

#[test]
fn write_subagent_output_artifacts_caps_output_and_output_text_rules() {
    let dir = tempfile::tempdir().expect("tempdir");
    let paths = WitcodePaths::with_base_dir(dir.path());
    let expected_path = paths
        .cli_agents_dir()
        .join("ses_cap")
        .join("agent_cap")
        .join("output.txt");
    let metadata = sample_metadata(&path_text(&expected_path));
    let huge = "汉".repeat(400_000);
    assert!(huge.len() > SUBAGENT_OUTPUT_FILE_MAX_BYTES);

    let written = write_subagent_output_artifacts(&paths, "ses_cap", "agent_cap", &metadata, &huge)
        .expect("artifact write should succeed");
    assert_eq!(written, expected_path);
    let bytes = std::fs::read(&written).expect("output.txt readable");
    assert!(bytes.len() <= SUBAGENT_OUTPUT_FILE_MAX_BYTES);
    let text = String::from_utf8(bytes).expect("output.txt stays valid UTF-8");
    assert!(text.ends_with("\n[truncated]"));
    assert!(text.starts_with("汉汉汉"));
    let (parsed_metadata, metadata_raw) = read_metadata(&written);
    assert_eq!(parsed_metadata["schemaVersion"], json!(1));
    assert_eq!(parsed_metadata["agentId"], json!("agent_meta"));
    assert_eq!(
        parsed_metadata["outputFile"],
        json!(path_text(&expected_path))
    );
    assert!(!metadata_raw.contains("prompt"));

    assert_eq!(
        subagent_output_file_text("completed", None, false, "ignored"),
        SUBAGENT_COMPLETED_EMPTY_OUTPUT
    );
    assert_eq!(
        subagent_output_file_text("completed", Some("Human: keep raw"), false, "ignored"),
        "Human: keep raw",
        "output.txt stores the raw report text without scan rewriting"
    );
    assert_eq!(
        subagent_output_file_text("failed", Some("partial text"), true, "summary"),
        "partial text"
    );
    assert_eq!(
        subagent_output_file_text("failed", Some("partial text"), false, "summary"),
        "summary"
    );
    assert_eq!(
        subagent_output_file_text("failed", None, true, "boom"),
        "boom"
    );
    assert_eq!(
        subagent_output_file_text("cancelled", Some("ignored"), false, "ignored"),
        SUBAGENT_CANCELLED_OUTPUT
    );
}

// ---------------------------------------------------------------------------
// 5. `<output-file>` renderer position and XML escaping
// ---------------------------------------------------------------------------

#[test]
fn background_notification_places_output_file_between_tool_use_id_and_status() {
    let notification = BackgroundTaskNotification {
        agent_id: "agent_o".to_string(),
        task_id: "agent_o".to_string(),
        execution_id: "exec_o".to_string(),
        child_session_id: "subagent_o".to_string(),
        parent_session_id: "ses_parent".to_string(),
        parent_tool_call_id: Some("toolu_o".to_string()),
        agent_type: "general-purpose".to_string(),
        description: "Output file check".to_string(),
        status: SubagentTaskStatus::Completed,
        summary: "done".to_string(),
        report: Some("done".to_string()),
        output_file: Some("C:\\tmp\\a&b\\output.txt".to_string()),
        error_code: None,
        total_duration_ms: 5,
        total_tokens: 3,
        total_tool_use_count: 1,
        depth: 1,
    };
    let rendered = render_background_task_notification(&notification);
    let tool_use_at = rendered
        .find("<tool-use-id>toolu_o</tool-use-id>")
        .expect("tool-use-id");
    let output_file_at = rendered
        .find("<output-file>C:\\tmp\\a&amp;b\\output.txt</output-file>")
        .expect("escaped output-file");
    let status_at = rendered.find("<status>completed</status>").expect("status");
    assert!(tool_use_at < output_file_at, "order: {rendered}");
    assert!(output_file_at < status_at, "order: {rendered}");
    assert_eq!(rendered.matches("<output-file>").count(), 1);
    assert_eq!(rendered.matches("</output-file>").count(), 1);
}
