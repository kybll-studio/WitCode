//! Real host compaction tests: `HostContextCompactor` summary requests (model
//! / prompt / max tokens / no tools), fail-closed error and cancellation
//! paths, manual `run_compact` V4 lifecycle, and automatic pre-request
//! compaction through the host-injected compactor.

mod common;

use std::collections::VecDeque;
use std::path::Path;
use std::sync::{Arc, Mutex};

use tokio::sync::oneshot;

use witcode_agent::cancel::CancelToken;
use witcode_agent::compact::{estimate_message_tokens, CompactSummarySource, CompactTrigger};
use witcode_agent::error::{CoreError, CoreErrorType};
use witcode_agent::events::SessionEventType;
use witcode_agent::provider::{ModelProvider, ModelRequest, ProviderCallContext};
use witcode_agent::runtime::{CompactionRequest, ContextCompactor, ContextStore, ModelRetryPolicy};
use witcode_agent::types::{CollaborationMode, ModelInputMessage, ModelTextResult, ModelUsage};
use witcode_agent::BoxFuture;

use witcode_host::{
    AgentCompactRequest, AgentTurnRequest, HostContextCompactor, StaticProviderResolver,
    WitcodePaths, WorkspaceAgentRuntime, WorkspaceAgentRuntimeOptions,
    COMPACT_SUMMARY_MAX_OUTPUT_TOKENS,
};
use witcode_v4::runtime::InMemoryRuntime;

// ---------------------------------------------------------------------------
// Mock provider
// ---------------------------------------------------------------------------

fn text_result(text: &str) -> ModelTextResult {
    ModelTextResult {
        text: text.to_string(),
        text_blocks: None,
        finish_reason: "stop".to_string(),
        usage: ModelUsage {
            input_tokens: Some(10),
            output_tokens: Some(5),
            total_tokens: Some(15),
            cache_read_tokens: None,
            cache_write_tokens: None,
            reasoning_tokens: None,
            server_tool_use: None,
        },
        reasoning: None,
        tool_calls: None,
        sources: None,
        provider_metadata: None,
        signed_reasoning_reset: false,
    }
}

struct ScriptedProvider {
    responses: Mutex<VecDeque<Result<ModelTextResult, CoreError>>>,
    requests: Mutex<Vec<ModelRequest>>,
}

impl ScriptedProvider {
    fn new(responses: Vec<Result<ModelTextResult, CoreError>>) -> Arc<Self> {
        Arc::new(Self {
            responses: Mutex::new(responses.into()),
            requests: Mutex::new(Vec::new()),
        })
    }

    fn requests(&self) -> Vec<ModelRequest> {
        self.requests.lock().unwrap().clone()
    }
}

impl ModelProvider for ScriptedProvider {
    // `ContextCompactor`/`ModelProvider` return the shared runtime error type by
    // value; boxing it here would not match the trait contract.
    #[allow(clippy::result_large_err)]
    fn stream_text<'a>(
        &'a self,
        request: ModelRequest,
        _ctx: ProviderCallContext<'a>,
    ) -> BoxFuture<'a, Result<ModelTextResult, CoreError>> {
        Box::pin(async move {
            self.requests.lock().unwrap().push(request);
            self.responses
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or_else(|| Ok(text_result("unscripted")))
        })
    }
}

fn message_text(message: &ModelInputMessage) -> String {
    common::message_text(&message.content)
}

fn history() -> Vec<ModelInputMessage> {
    vec![
        ModelInputMessage::system("system prompt"),
        ModelInputMessage::user("first question"),
        ModelInputMessage::assistant("first answer"),
        ModelInputMessage::user("follow-up question"),
    ]
}

fn manual_request(messages: Vec<ModelInputMessage>) -> CompactionRequest {
    CompactionRequest {
        session_id: "session-1".to_string(),
        turn_id: "turn-1".to_string(),
        trace_id: "trace-1".to_string(),
        pre_compact_token_count: estimate_message_tokens(&messages),
        messages,
        trigger: CompactTrigger::Manual,
        custom_instructions: Some("focus on open work".to_string()),
    }
}

// ---------------------------------------------------------------------------
// HostContextCompactor unit tests
// ---------------------------------------------------------------------------

#[tokio::test]
async fn host_compactor_issues_frozen_summary_request_and_builds_replacement() {
    let provider = ScriptedProvider::new(vec![Ok(text_result(
        "lead-in <analysis>internal</analysis><summary>concise summary</summary> tail",
    ))]);
    let compactor = HostContextCompactor::new(provider.clone(), "frozen-provider", "frozen-model");
    let messages = history();

    let outcome = compactor
        .compact(manual_request(messages.clone()), CancelToken::new())
        .await
        .expect("compaction should succeed");

    // Request assertions: frozen provider/model, no tools, compaction max
    // tokens, full history + upstream compact prompt.
    let requests = provider.requests();
    assert_eq!(requests.len(), 1);
    let request = &requests[0];
    assert_eq!(request.provider_id, "frozen-provider");
    assert_eq!(request.model_id, "frozen-model");
    assert_eq!(request.max_tokens, Some(COMPACT_SUMMARY_MAX_OUTPUT_TOKENS));
    assert!(request.tools.is_empty());
    assert!(request.temperature.is_none());
    assert_eq!(
        request
            .metadata
            .as_ref()
            .and_then(|value| value["purpose"].as_str()),
        Some("context_compaction")
    );
    assert_eq!(request.messages.len(), messages.len() + 1);
    assert_eq!(request.messages[..messages.len()], messages[..]);
    let prompt = message_text(&request.messages[messages.len()]);
    assert!(prompt.contains("Your task is to create a detailed summary of the conversation so far"));
    assert!(prompt.contains("Additional Instructions:\nfocus on open work"));
    assert!(prompt.contains("Do NOT call any tools"));

    // Summary normalization.
    let summary = outcome.summary.expect("summary");
    assert!(summary.contains("concise summary"));
    assert!(!summary.contains("<analysis>"));
    assert!(!summary.contains("<summary>"));

    // Replacement: context prefix + summary message + last assistant round.
    assert_eq!(outcome.messages.len(), 4);
    assert_eq!(message_text(&outcome.messages[0]), "system prompt");
    let summary_message = message_text(&outcome.messages[1]);
    assert!(summary_message.starts_with("This session is being continued"));
    assert!(summary_message.contains("concise summary"));
    assert!(summary_message.contains("The messages after this summary are the most recent"));
    assert_eq!(outcome.messages[2], messages[2]);
    assert_eq!(outcome.messages[3], messages[3]);

    // Boundary fields.
    let boundary = &outcome.boundary;
    assert_eq!(boundary.trigger, CompactTrigger::Manual);
    assert_eq!(boundary.summary_source, Some(CompactSummarySource::Model));
    assert_eq!(
        boundary.phase,
        Some(witcode_agent::compact::CompactPhase::StandaloneTurn)
    );
    assert_eq!(
        boundary.compact_reason,
        Some(witcode_agent::compact::CompactReason::UserRequested)
    );
    assert_eq!(
        boundary.pre_compact_token_count,
        estimate_message_tokens(&messages)
    );
    assert_eq!(
        boundary.post_compact_token_count,
        Some(estimate_message_tokens(&outcome.messages))
    );
    assert_eq!(boundary.summarized_message_count, 1);
    assert_eq!(boundary.kept_message_count, Some(2));
    assert_eq!(boundary.summary_message_ids.len(), 1);
    assert_eq!(boundary.custom_instructions, Some(true));
    assert_eq!(boundary.turn_id.as_deref(), Some("turn-1"));
    assert_eq!(boundary.trace_id, "trace-1");
}

#[tokio::test]
async fn host_compactor_fails_closed_on_empty_summary() {
    let provider =
        ScriptedProvider::new(vec![Ok(text_result("<analysis>only thoughts</analysis>"))]);
    let compactor = HostContextCompactor::new(provider, "p", "m");

    let error = compactor
        .compact(manual_request(history()), CancelToken::new())
        .await
        .expect_err("empty summary must fail");
    assert_eq!(error.error_type, CoreErrorType::ModelError);
    assert!(error.message.contains("empty summary"));
}

#[tokio::test]
async fn host_compactor_propagates_provider_errors() {
    let provider = ScriptedProvider::new(vec![Err(CoreError::model_error("provider down", true))]);
    let compactor = HostContextCompactor::new(provider, "p", "m");

    let error = compactor
        .compact(manual_request(history()), CancelToken::new())
        .await
        .expect_err("provider error must surface");
    assert_eq!(error.error_type, CoreErrorType::ModelError);
    assert_eq!(error.message, "provider down");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn host_compactor_cancellation_returns_cancelled_without_outcome() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct CancelWaitingProvider {
        started: Mutex<Option<oneshot::Sender<()>>>,
        requests: AtomicUsize,
    }

    impl ModelProvider for CancelWaitingProvider {
        fn stream_text<'a>(
            &'a self,
            _request: ModelRequest,
            ctx: ProviderCallContext<'a>,
        ) -> BoxFuture<'a, Result<ModelTextResult, CoreError>> {
            Box::pin(async move {
                self.requests.fetch_add(1, Ordering::SeqCst);
                if let Some(sender) = self.started.lock().unwrap().take() {
                    let _ = sender.send(());
                }
                ctx.cancel.cancelled().await;
                Err(CoreError::cancelled())
            })
        }
    }

    let (sender, started) = oneshot::channel();
    let provider = Arc::new(CancelWaitingProvider {
        started: Mutex::new(Some(sender)),
        requests: AtomicUsize::new(0),
    });
    let compactor = Arc::new(HostContextCompactor::new(provider.clone(), "p", "m"));
    let cancel = CancelToken::new();

    let task = {
        let compactor = compactor.clone();
        let cancel = cancel.clone();
        tokio::spawn(async move { compactor.compact(manual_request(history()), cancel).await })
    };
    started.await.expect("summary request should start");
    cancel.cancel();
    let error = task
        .await
        .expect("task")
        .expect_err("cancelled compaction must fail");
    assert!(error.is_cancellation());
    assert_eq!(provider.requests.load(Ordering::SeqCst), 1);
}

// ---------------------------------------------------------------------------
// WorkspaceAgentRuntime: manual + automatic compaction
// ---------------------------------------------------------------------------

fn build_agent(dir: &Path, provider: Arc<dyn ModelProvider>) -> Arc<WorkspaceAgentRuntime> {
    let resolver = Arc::new(StaticProviderResolver::new(
        provider,
        common::TEST_PROVIDER,
        common::TEST_MODEL,
    ));
    WorkspaceAgentRuntime::new(WorkspaceAgentRuntimeOptions {
        paths: WitcodePaths::with_base_dir(dir),
        v4_runtime: Arc::new(InMemoryRuntime::with_defaults()),
        provider_resolver: resolver,
        permission_broker: Arc::new(witcode_tools::DenyPermissionBroker),
        permission_timeout_ms: Some(5_000),
        max_steps: 4,
        model_retry: ModelRetryPolicy {
            initial_delay_ms: 0,
            max_delay_ms: 0,
            ..ModelRetryPolicy::default()
        },
        session_service: None,
        preinstalled_environment: None,
        settings: None,
        preferences_source: None,
        runtime_preferences: None,
    })
    .expect("agent runtime")
}

async fn seed_history(
    agent: &WorkspaceAgentRuntime,
    workspace: &Path,
    session_id: &str,
    messages: Vec<ModelInputMessage>,
) {
    agent
        .store()
        .register_session(session_id, &workspace.to_string_lossy())
        .expect("register session");
    let store: Arc<dyn ContextStore> = agent.store().clone();
    for message in messages {
        store
            .append_message(session_id, message)
            .await
            .expect("seed message");
    }
}

#[tokio::test]
async fn workspace_run_compact_runs_real_summary_and_projects_v4_events() {
    let dir = tempfile::tempdir().expect("tempdir");
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let session_id = "ses-manual-compact";

    let provider =
        ScriptedProvider::new(vec![Ok(text_result("<summary>manual summary</summary>"))]);
    let agent = build_agent(dir.path(), provider.clone());
    agent
        .open_session(
            workspace.clone(),
            None,
            session_id,
            CollaborationMode::Build,
        )
        .await
        .expect("open session");
    seed_history(
        &agent,
        &workspace,
        session_id,
        vec![
            ModelInputMessage::user("old question"),
            ModelInputMessage::assistant("old answer"),
            ModelInputMessage::user("latest question"),
        ],
    )
    .await;

    let result = agent
        .run_compact(
            AgentCompactRequest::new(workspace.clone(), session_id)
                .with_model(common::TEST_PROVIDER, common::TEST_MODEL)
                .with_custom_instructions(Some("keep decisions".to_string())),
        )
        .await
        .expect("manual compaction should succeed");

    assert_eq!(result.provider_id, common::TEST_PROVIDER);
    assert_eq!(result.model_id, common::TEST_MODEL);
    assert_eq!(result.outcome.boundary.trigger, CompactTrigger::Manual);
    assert!(result
        .outcome
        .summary
        .as_deref()
        .is_some_and(|summary| summary.contains("manual summary")));

    let requests = provider.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].provider_id, common::TEST_PROVIDER);
    assert_eq!(requests[0].model_id, common::TEST_MODEL);
    assert_eq!(
        requests[0].max_tokens,
        Some(COMPACT_SUMMARY_MAX_OUTPUT_TOKENS)
    );
    assert!(requests[0].tools.is_empty());
    let prompt = message_text(requests[0].messages.last().expect("prompt"));
    assert!(prompt.contains("Additional Instructions:\nkeep decisions"));

    // V4 lifecycle: started -> boundary -> completed.
    let compact_types: Vec<SessionEventType> = result
        .agent_events
        .iter()
        .map(|event| event.event_type)
        .filter(|event_type| {
            matches!(
                event_type,
                SessionEventType::CompactStarted
                    | SessionEventType::CompactBoundary
                    | SessionEventType::CompactCompleted
                    | SessionEventType::CompactFailed
            )
        })
        .collect();
    assert_eq!(
        compact_types,
        vec![
            SessionEventType::CompactStarted,
            SessionEventType::CompactBoundary,
            SessionEventType::CompactCompleted,
        ]
    );
    assert_eq!(result.v4_events.len(), result.agent_events.len());
    assert_eq!(
        result.persisted_messages,
        agent
            .store()
            .message_count(session_id)
            .expect("message count")
    );
    // Summary + preserved tail (assistant answer + latest question).
    assert_eq!(result.persisted_messages, 3);
}

#[tokio::test]
async fn workspace_run_turn_auto_compacts_through_injected_host_compactor() {
    let dir = tempfile::tempdir().expect("tempdir");
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let session_id = "ses-auto-compact";

    let provider = ScriptedProvider::new(vec![
        Ok(text_result("<summary>auto summary</summary>")),
        Ok(text_result("final answer")),
    ]);
    let agent = build_agent(dir.path(), provider.clone());
    agent
        .open_session(
            workspace.clone(),
            None,
            session_id,
            CollaborationMode::Build,
        )
        .await
        .expect("open session");

    // Six messages of ~100k chars each (~200k estimated tokens) exceed the
    // default auto-compaction threshold (~155k).
    let big = "x".repeat(100_000);
    let mut seeded = Vec::new();
    for index in 0..3 {
        seeded.push(ModelInputMessage::user(format!("question {index} {big}")));
        seeded.push(ModelInputMessage::assistant(format!(
            "answer {index} {big}"
        )));
    }
    seed_history(&agent, &workspace, session_id, seeded).await;

    let result = agent
        .run_turn(
            AgentTurnRequest::new(workspace.clone(), session_id, "continue")
                .with_model(common::TEST_PROVIDER, common::TEST_MODEL),
        )
        .await
        .expect("turn should finish");

    let compact_types: Vec<SessionEventType> = result
        .agent_events
        .iter()
        .map(|event| event.event_type)
        .filter(|event_type| {
            matches!(
                event_type,
                SessionEventType::CompactStarted
                    | SessionEventType::CompactBoundary
                    | SessionEventType::CompactCompleted
                    | SessionEventType::CompactFailed
            )
        })
        .collect();
    assert_eq!(
        compact_types,
        vec![
            SessionEventType::CompactStarted,
            SessionEventType::CompactBoundary,
            SessionEventType::CompactCompleted,
        ]
    );

    let requests = provider.requests();
    assert_eq!(requests.len(), 2, "summary request + turn request");
    // Summary request: same frozen model, no tools, full history + prompt.
    assert_eq!(requests[0].provider_id, common::TEST_PROVIDER);
    assert_eq!(requests[0].model_id, common::TEST_MODEL);
    assert!(requests[0].tools.is_empty());
    assert_eq!(
        requests[0]
            .metadata
            .as_ref()
            .and_then(|value| value["purpose"].as_str()),
        Some("context_compaction")
    );
    assert_eq!(requests[0].messages.len(), 7 + 1);
    // Turn request: context system messages + summary + preserved last round
    // (assistant + current user).
    let turn_messages = &requests[1].messages;
    assert!(turn_messages.len() >= 3);
    let tail = &turn_messages[turn_messages.len() - 3..];
    assert!(message_text(&tail[0]).starts_with("This session is being continued"));
    assert!(message_text(&tail[1]).starts_with("answer 2 "));
    assert_eq!(message_text(&tail[2]), "continue");
    // Store: summary + preserved tail, plus the appended final assistant reply.
    assert_eq!(agent.store().message_count(session_id).expect("count"), 4);
}
