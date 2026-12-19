//! Manual (`compact_now`) runtime entry point tests: event lifecycle, history
//! replacement, cancellation and mutual exclusion with turns / other
//! compactions.

mod common;

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use tokio::sync::{oneshot, Notify};

use witcode_agent::cancel::CancelToken;
use witcode_agent::compact::{CompactTimelineStatus, CompactTrigger};
use witcode_agent::error::{CoreError, CoreErrorType};
use witcode_agent::events::{SessionEvent, SessionEventType};
use witcode_agent::provider::{ModelProvider, ModelRequest, ProviderCallContext};
use witcode_agent::runtime::{
    AgentConfig, AgentRuntime, AgentRuntimeDeps, CompactionOutcome, CompactionRequest,
    ContextCompactor, ContextStore, TurnRequest,
};
use witcode_agent::types::{ModelInputMessage, ModelTextResult};
use witcode_agent::BoxFuture;

use common::{
    build_runtime_with, default_config, test_boundary, test_usage, FakeCompactor, FakeProvider,
    FakeSink, FakeStore, FakeTools, Script, ScriptedApproval,
};

fn seeded_messages() -> Vec<ModelInputMessage> {
    vec![
        ModelInputMessage::user("old question"),
        ModelInputMessage::assistant("old answer"),
        ModelInputMessage::user("latest question"),
    ]
}

fn seeded_store() -> Arc<FakeStore> {
    Arc::new(FakeStore::with_messages(seeded_messages()))
}

fn build_with_compactor(
    compactor: Arc<dyn ContextCompactor>,
    store: Arc<FakeStore>,
) -> (Arc<AgentRuntime>, Arc<FakeSink>) {
    let provider = Arc::new(FakeProvider::new(Vec::new()));
    let tools = Arc::new(FakeTools::new(Vec::new()));
    let (runtime, sink, _store) = build_runtime_with(
        provider,
        tools,
        ScriptedApproval::allow(),
        default_config(),
        Some(store),
        Some(compactor),
    );
    (Arc::new(runtime), sink)
}

fn compact_event_types(sink: &FakeSink) -> Vec<SessionEventType> {
    sink.types()
        .into_iter()
        .filter(|event_type| {
            matches!(
                event_type,
                SessionEventType::CompactStarted
                    | SessionEventType::CompactBoundary
                    | SessionEventType::CompactCompleted
                    | SessionEventType::CompactFailed
            )
        })
        .collect()
}

fn events_of(sink: &FakeSink, event_type: SessionEventType) -> Vec<SessionEvent> {
    sink.of_type(event_type)
}

#[tokio::test]
async fn compact_now_replaces_history_and_emits_lifecycle_events() {
    let store = seeded_store();
    let compactor = Arc::new(FakeCompactor::static_replacement("merged history"));
    let (runtime, sink) = build_with_compactor(compactor.clone(), store.clone());

    let outcome = runtime
        .compact_now(
            Some("focus on the last task".to_string()),
            CancelToken::new(),
        )
        .await
        .expect("manual compaction should succeed");

    // Compactor received the full history and the manual trigger/instructions.
    let calls = compactor.calls.lock().unwrap().clone();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].trigger, CompactTrigger::Manual);
    assert_eq!(
        calls[0].custom_instructions.as_deref(),
        Some("focus on the last task")
    );
    assert_eq!(calls[0].messages, seeded_messages());
    assert!(calls[0].pre_compact_token_count > 0);

    // History was replaced in the store; the kept tail survives.
    let replaced = store.messages();
    assert_eq!(replaced.len(), 2);
    assert_eq!(
        common::text_message(&replaced[0]),
        "[compacted summary] merged history"
    );
    assert_eq!(common::text_message(&replaced[1]), "latest question");
    assert_eq!(store.replace_calls.load(Ordering::SeqCst), 1);
    assert_eq!(outcome.summary.as_deref(), Some("compacted summary"));

    // Event order: started -> boundary -> completed.
    assert_eq!(
        compact_event_types(&sink),
        vec![
            SessionEventType::CompactStarted,
            SessionEventType::CompactBoundary,
            SessionEventType::CompactCompleted,
        ]
    );

    let boundary_id = outcome.boundary.boundary_id.clone();
    let boundary_events = events_of(&sink, SessionEventType::CompactBoundary);
    assert_eq!(boundary_events.len(), 1);
    assert_eq!(
        boundary_events[0].payload["boundaryId"],
        serde_json::json!(boundary_id)
    );

    let completed_events = events_of(&sink, SessionEventType::CompactCompleted);
    assert_eq!(
        completed_events[0].payload["boundaryId"],
        serde_json::json!(boundary_id)
    );
    assert_eq!(
        completed_events[0].payload["status"],
        serde_json::json!("completed")
    );
    assert_eq!(
        completed_events[0].payload["phase"],
        serde_json::json!("standalone_turn")
    );
    assert_eq!(
        completed_events[0].payload["compactReason"],
        serde_json::json!("user_requested")
    );
}

// -----------------------------------------------
// Blocking compactor used to exercise concurrency / cancellation
// -----------------------------------------------

struct GateCompactor {
    started: Mutex<Option<oneshot::Sender<()>>>,
    release: Arc<Notify>,
    calls: Arc<AtomicUsize>,
}

impl GateCompactor {
    fn new() -> (Self, oneshot::Receiver<()>, Arc<Notify>, Arc<AtomicUsize>) {
        let (sender, receiver) = oneshot::channel();
        let release = Arc::new(Notify::new());
        let calls = Arc::new(AtomicUsize::new(0));
        (
            Self {
                started: Mutex::new(Some(sender)),
                release: release.clone(),
                calls: calls.clone(),
            },
            receiver,
            release,
            calls,
        )
    }
}

impl ContextCompactor for GateCompactor {
    fn compact<'a>(
        &'a self,
        request: CompactionRequest,
        _cancel: CancelToken,
    ) -> BoxFuture<'a, Result<CompactionOutcome, CoreError>> {
        Box::pin(async move {
            self.calls.fetch_add(1, Ordering::SeqCst);
            if let Some(sender) = self.started.lock().unwrap().take() {
                let _ = sender.send(());
            }
            self.release.notified().await;
            Ok(CompactionOutcome {
                messages: vec![
                    ModelInputMessage::user("[summary]"),
                    request
                        .messages
                        .last()
                        .cloned()
                        .unwrap_or_else(|| ModelInputMessage::user("tail")),
                ],
                summary: Some("summary".to_string()),
                boundary: test_boundary(&request),
            })
        })
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn concurrent_compaction_is_rejected_while_one_is_running() {
    let store = seeded_store();
    let (compactor, started, release, calls) = GateCompactor::new();
    let (runtime, _sink) = build_with_compactor(Arc::new(compactor), store.clone());

    let first = {
        let runtime = runtime.clone();
        tokio::spawn(async move { runtime.compact_now(None, CancelToken::new()).await })
    };
    started.await.expect("first compaction should start");

    let second = runtime.compact_now(None, CancelToken::new()).await;
    let error = second.expect_err("second compaction must be rejected");
    assert_eq!(error.error_type, CoreErrorType::TurnInProgress);
    assert_eq!(calls.load(Ordering::SeqCst), 1);

    release.notify_waiters();
    first
        .await
        .expect("first compaction task")
        .expect("first compaction result");
    assert_eq!(store.replace_calls.load(Ordering::SeqCst), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn compact_now_is_rejected_while_a_turn_is_running() {
    struct BlockingProvider {
        started: Mutex<Option<oneshot::Sender<()>>>,
        release: Arc<Notify>,
    }

    impl ModelProvider for BlockingProvider {
        fn stream_text<'a>(
            &'a self,
            _request: ModelRequest,
            _ctx: ProviderCallContext<'a>,
        ) -> BoxFuture<'a, Result<ModelTextResult, CoreError>> {
            Box::pin(async move {
                if let Some(sender) = self.started.lock().unwrap().take() {
                    let _ = sender.send(());
                }
                self.release.notified().await;
                Ok(ModelTextResult {
                    text: "done".to_string(),
                    text_blocks: None,
                    finish_reason: "stop".to_string(),
                    usage: test_usage(1, 1),
                    reasoning: None,
                    tool_calls: None,
                    sources: None,
                    provider_metadata: None,
                    signed_reasoning_reset: false,
                })
            })
        }
    }

    let (sender, receiver) = oneshot::channel();
    let release = Arc::new(Notify::new());
    let provider = Arc::new(BlockingProvider {
        started: Mutex::new(Some(sender)),
        release: release.clone(),
    });
    let compactor = Arc::new(FakeCompactor::static_replacement("merged"));
    let tools = Arc::new(FakeTools::new(Vec::new()));
    let mut config: AgentConfig = default_config();
    config.announce_context = false;
    let sink = Arc::new(FakeSink::default());
    let store = seeded_store();
    let runtime = Arc::new(AgentRuntime::new(
        AgentRuntimeDeps {
            provider,
            tools,
            approval: ScriptedApproval::allow(),
            event_sink: sink.clone(),
            store: Some(store.clone()),
            compactor: Some(compactor),
        },
        config,
    ));

    let turn = {
        let runtime = runtime.clone();
        tokio::spawn(async move { runtime.run_turn(TurnRequest::new("hello")).await })
    };
    receiver.await.expect("turn should reach the model request");

    let error = runtime
        .compact_now(None, CancelToken::new())
        .await
        .expect_err("compaction during a running turn must be rejected");
    assert_eq!(error.error_type, CoreErrorType::TurnInProgress);

    release.notify_waiters();
    turn.await.expect("turn task").expect("turn outcome");
    assert_eq!(store.replace_calls.load(Ordering::SeqCst), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancelled_compaction_emits_interrupted_and_keeps_history() {
    let store = seeded_store();
    let (compactor, started, release, _calls) = GateCompactor::new();
    let (runtime, sink) = build_with_compactor(Arc::new(compactor), store.clone());
    let cancel = CancelToken::new();

    let task = {
        let runtime = runtime.clone();
        let cancel = cancel.clone();
        tokio::spawn(async move { runtime.compact_now(None, cancel).await })
    };
    started.await.expect("compaction should start");
    cancel.cancel();
    let error = task
        .await
        .expect("compaction task")
        .expect_err("cancelled compaction must fail");
    assert!(error.is_cancellation());
    // The gate compactor never finishes; release it in case a worker still
    // holds the future.
    release.notify_waiters();

    // Fail-closed: the original history is untouched.
    assert_eq!(store.messages(), seeded_messages());
    assert_eq!(store.replace_calls.load(Ordering::SeqCst), 0);

    let failed_events = events_of(&sink, SessionEventType::CompactFailed);
    assert_eq!(failed_events.len(), 1);
    assert_eq!(
        failed_events[0].payload["status"],
        serde_json::json!("interrupted")
    );
    assert!(events_of(&sink, SessionEventType::CompactBoundary).is_empty());
    assert!(events_of(&sink, SessionEventType::CompactCompleted).is_empty());
}

#[tokio::test]
// The test-local compactor returns the shared runtime error type by value;
// boxing it here would not match the `ContextCompactor` contract.
#[allow(clippy::result_large_err)]
async fn empty_replacement_is_rejected_without_touching_history() {
    let store = seeded_store();
    let compactor = Arc::new(FakeCompactor::new(|request| {
        Ok(CompactionOutcome {
            messages: Vec::new(),
            summary: Some("summary".to_string()),
            boundary: test_boundary(request),
        })
    }));
    let (runtime, sink) = build_with_compactor(compactor, store.clone());

    let error = runtime
        .compact_now(None, CancelToken::new())
        .await
        .expect_err("empty replacement must fail");
    assert_eq!(error.error_type, CoreErrorType::ModelError);
    assert_eq!(store.messages(), seeded_messages());
    assert_eq!(store.replace_calls.load(Ordering::SeqCst), 0);
    assert!(events_of(&sink, SessionEventType::CompactBoundary).is_empty());
    assert_eq!(events_of(&sink, SessionEventType::CompactFailed).len(), 1);
}

// -----------------------------------------------
// Failing context store used to exercise apply-time failures
// -----------------------------------------------

struct FailingReplaceStore {
    messages: Mutex<Vec<ModelInputMessage>>,
    replace_calls: AtomicUsize,
}

impl FailingReplaceStore {
    fn new(messages: Vec<ModelInputMessage>) -> Self {
        Self {
            messages: Mutex::new(messages),
            replace_calls: AtomicUsize::new(0),
        }
    }

    fn messages(&self) -> Vec<ModelInputMessage> {
        self.messages.lock().unwrap().clone()
    }
}

impl ContextStore for FailingReplaceStore {
    fn load_messages<'a>(
        &'a self,
        _session_id: &'a str,
    ) -> BoxFuture<'a, Result<Vec<ModelInputMessage>, CoreError>> {
        Box::pin(async move { Ok(self.messages.lock().unwrap().clone()) })
    }

    fn append_message<'a>(
        &'a self,
        _session_id: &'a str,
        message: ModelInputMessage,
    ) -> BoxFuture<'a, Result<(), CoreError>> {
        Box::pin(async move {
            self.messages.lock().unwrap().push(message);
            Ok(())
        })
    }

    fn replace_messages<'a>(
        &'a self,
        _session_id: &'a str,
        _messages: Vec<ModelInputMessage>,
    ) -> BoxFuture<'a, Result<(), CoreError>> {
        Box::pin(async move {
            self.replace_calls.fetch_add(1, Ordering::SeqCst);
            Err(CoreError::storage(
                "sqlite commit failed: test injected write failure",
            ))
        })
    }
}

#[tokio::test]
async fn replace_history_failure_emits_compact_failed_and_keeps_history() {
    let store = Arc::new(FailingReplaceStore::new(seeded_messages()));
    let compactor = Arc::new(FakeCompactor::static_replacement("merged history"));
    let provider = Arc::new(FakeProvider::new(Vec::new()));
    let tools = Arc::new(FakeTools::new(Vec::new()));
    let sink = Arc::new(FakeSink::default());
    let runtime = Arc::new(AgentRuntime::new(
        AgentRuntimeDeps {
            provider,
            tools,
            approval: ScriptedApproval::allow(),
            event_sink: sink.clone(),
            store: Some(store.clone() as Arc<dyn ContextStore>),
            compactor: Some(compactor),
        },
        default_config(),
    ));

    let error = runtime
        .compact_now(None, CancelToken::new())
        .await
        .expect_err("a store write failure must fail the compaction");
    assert_eq!(error.error_type, CoreErrorType::StorageError);
    assert_eq!(
        error.message,
        "sqlite commit failed: test injected write failure"
    );
    assert_eq!(store.replace_calls.load(Ordering::SeqCst), 1);

    // Fail-closed: the stored history still holds the pre-compaction messages.
    assert_eq!(store.messages(), seeded_messages());

    // The timeline ends with compact_failed instead of stalling at started.
    assert_eq!(
        compact_event_types(&sink),
        vec![
            SessionEventType::CompactStarted,
            SessionEventType::CompactFailed,
        ]
    );
    let failed_events = events_of(&sink, SessionEventType::CompactFailed);
    assert_eq!(failed_events.len(), 1);
    assert_eq!(
        failed_events[0].payload["status"],
        serde_json::json!("failed")
    );
    assert_eq!(
        failed_events[0].payload["reason"],
        serde_json::json!("sqlite commit failed: test injected write failure")
    );
    assert!(events_of(&sink, SessionEventType::CompactBoundary).is_empty());
    assert!(events_of(&sink, SessionEventType::CompactCompleted).is_empty());
}

#[tokio::test]
async fn compact_now_updates_in_memory_history_without_store() {
    let provider = Arc::new(FakeProvider::new(vec![Script::text("after compact")]));
    let tools = Arc::new(FakeTools::new(Vec::new()));
    let compactor = Arc::new(FakeCompactor::static_replacement("merged history"));
    let mut config = default_config();
    config.initial_messages = seeded_messages();
    config.announce_context = false;
    let (runtime, sink, _) = build_runtime_with(
        provider.clone(),
        tools,
        ScriptedApproval::allow(),
        config,
        None,
        Some(compactor),
    );
    assert_eq!(runtime.history_snapshot(), seeded_messages());

    runtime
        .compact_now(None, CancelToken::new())
        .await
        .expect("manual compaction should succeed");

    let expected = vec![
        ModelInputMessage::user("[compacted summary] merged history"),
        ModelInputMessage::user("latest question"),
    ];
    assert_eq!(runtime.history_snapshot(), expected);
    // Reading again yields the same replaced history.
    assert_eq!(runtime.history_snapshot(), expected);
    assert_eq!(
        compact_event_types(&sink),
        vec![
            SessionEventType::CompactStarted,
            SessionEventType::CompactBoundary,
            SessionEventType::CompactCompleted,
        ]
    );

    // A follow-up turn on the store-less runtime uses the compacted history.
    runtime
        .run_turn(TurnRequest::new("next"))
        .await
        .expect("follow-up turn should succeed");
    let requests = provider.requests();
    assert_eq!(requests.len(), 1);
    let history_texts: Vec<String> = requests[0]
        .messages
        .iter()
        .skip(3) // skip context system messages
        .map(common::text_message)
        .collect();
    assert_eq!(
        history_texts,
        vec![
            "[compacted summary] merged history".to_string(),
            "latest question".to_string(),
            "next".to_string(),
        ]
    );
}

#[tokio::test]
async fn auto_compact_replace_history_failure_emits_compact_failed_and_turn_continues() {
    let provider = Arc::new(FakeProvider::new(vec![Script::text("turn continues")]));
    let tools = Arc::new(FakeTools::new(Vec::new()));
    let seeded = vec![
        ModelInputMessage::user("old user message with lots of content to estimate"),
        ModelInputMessage::assistant("old assistant message with lots of content"),
    ];
    let store = Arc::new(FailingReplaceStore::new(seeded.clone()));
    let compactor = Arc::new(FakeCompactor::static_replacement("summary body"));
    let mut config = default_config();
    config.compact.enabled = Some(true);
    config.compact.context_window = Some(1_000);
    config.compact.max_output_tokens = Some(200);
    config.microcompact.enabled = Some(false);
    config.announce_context = false;
    let sink = Arc::new(FakeSink::default());
    let runtime = Arc::new(AgentRuntime::new(
        AgentRuntimeDeps {
            provider: provider.clone(),
            tools,
            approval: ScriptedApproval::allow(),
            event_sink: sink.clone(),
            store: Some(store.clone() as Arc<dyn ContextStore>),
            compactor: Some(compactor),
        },
        config,
    ));

    let outcome = runtime
        .run_turn(TurnRequest::new("continue"))
        .await
        .expect("a replace failure must not abort the turn");
    assert_eq!(
        outcome.result_type,
        witcode_agent::turn::TurnResultType::Success
    );
    assert_eq!(outcome.response, "turn continues");

    // The replacement was attempted and failed; the pre-compaction history
    // (plus the running turn's own messages) is kept as-is.
    assert_eq!(store.replace_calls.load(Ordering::SeqCst), 1);
    let stored = store.messages();
    assert_eq!(stored.len(), seeded.len() + 2);
    assert_eq!(&stored[..seeded.len()], &seeded[..]);
    assert_eq!(common::text_message(&stored[seeded.len()]), "continue");
    assert_eq!(
        common::text_message(&stored[seeded.len() + 1]),
        "turn continues"
    );

    // The model request saw the untouched pre-compaction history.
    let requests = provider.requests();
    assert_eq!(requests.len(), 1);
    let history_texts: Vec<String> = requests[0]
        .messages
        .iter()
        .skip(3) // skip context system messages
        .map(common::text_message)
        .collect();
    assert_eq!(
        history_texts,
        vec![
            "old user message with lots of content to estimate".to_string(),
            "old assistant message with lots of content".to_string(),
            "continue".to_string(),
        ]
    );

    // The timeline ends with compact_failed instead of stalling at started.
    let compact_events: Vec<SessionEventType> = sink
        .events()
        .into_iter()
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
        compact_events,
        vec![
            SessionEventType::CompactStarted,
            SessionEventType::CompactFailed,
        ]
    );
    let failed = events_of(&sink, SessionEventType::CompactFailed);
    assert_eq!(failed.len(), 1);
    assert_eq!(failed[0].turn_id.as_deref(), Some(outcome.turn_id.as_str()));
    assert_eq!(failed[0].payload["status"], serde_json::json!("failed"));
    assert_eq!(failed[0].payload["trigger"], serde_json::json!("auto"));
    assert_eq!(failed[0].payload["phase"], serde_json::json!("pre_request"));
    assert_eq!(
        failed[0].payload["compactReason"],
        serde_json::json!("context_limit")
    );
    assert_eq!(
        failed[0].payload["reason"],
        serde_json::json!("sqlite commit failed: test injected write failure")
    );
    assert!(sink.of_type(SessionEventType::CompactBoundary).is_empty());
    assert!(sink.of_type(SessionEventType::CompactCompleted).is_empty());
}

#[test]
fn compact_timeline_status_names_are_wire_compatible() {
    assert_eq!(
        serde_json::to_value(CompactTimelineStatus::Interrupted).unwrap(),
        serde_json::json!("interrupted")
    );
}
