#![allow(dead_code)]
#![allow(clippy::result_large_err)]

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use serde_json::json;

use witcode_agent::cancel::CancelToken;
use witcode_agent::compact::{
    CompactBoundaryPayload, CompactPhase, CompactReason, CompactSummarySource, CompactTrigger,
};
use witcode_agent::error::{CoreError, CoreErrorType};
use witcode_agent::events::{SessionEvent, SessionEventType};
use witcode_agent::permission::{
    ApprovalGate, PermissionApprovalMode, PermissionBehavior, PermissionCheck, PermissionRequest,
    PermissionResult,
};
use witcode_agent::provider::{ModelProvider, ModelRequest, ModelStreamEvent, ProviderCallContext};
use witcode_agent::runtime::{
    AgentConfig, AgentRuntimeDeps, CompactionOutcome, CompactionRequest, ContextCompactor,
    ContextStore, EventSink,
};
use witcode_agent::tool::{ToolCallContext, ToolExecutionOutput, ToolExecutor, ToolInvocation};
use witcode_agent::types::{
    CollaborationMode, MessageContent, ModelInputMessage, ModelTextResult, ModelToolCall,
    ModelToolContract, ModelUsage, RiskLevel, ToolSideEffectScope,
};
use witcode_agent::BoxFuture;

// -----------------------------------------------
// Fake provider
// -----------------------------------------------

pub enum Script {
    Reply {
        text: String,
        tool_calls: Option<Vec<ModelToolCall>>,
        usage: ModelUsage,
        events: Vec<ModelStreamEvent>,
    },
    Error {
        retryable: bool,
        error_type: CoreErrorType,
        message: String,
    },
    CancelDuringStream {
        chunk: String,
    },
}

impl Script {
    pub fn text(text: impl Into<String>) -> Self {
        Self::Reply {
            text: text.into(),
            tool_calls: None,
            usage: test_usage(10, 5),
            events: Vec::new(),
        }
    }

    pub fn text_with_usage(text: impl Into<String>, usage: ModelUsage) -> Self {
        Self::Reply {
            text: text.into(),
            tool_calls: None,
            usage,
            events: Vec::new(),
        }
    }

    pub fn tools(text: impl Into<String>, calls: Vec<ModelToolCall>) -> Self {
        Self::Reply {
            text: text.into(),
            tool_calls: Some(calls),
            usage: test_usage(20, 10),
            events: Vec::new(),
        }
    }

    pub fn streaming(mut self, events: Vec<ModelStreamEvent>) -> Self {
        if let Self::Reply { events: target, .. } = &mut self {
            *target = events;
        }
        self
    }

    pub fn retryable_error(message: impl Into<String>) -> Self {
        Self::Error {
            retryable: true,
            error_type: CoreErrorType::ModelError,
            message: message.into(),
        }
    }

    pub fn fatal_error(message: impl Into<String>) -> Self {
        Self::Error {
            retryable: false,
            error_type: CoreErrorType::ModelError,
            message: message.into(),
        }
    }
}

pub fn test_usage(input: u64, output: u64) -> ModelUsage {
    ModelUsage {
        input_tokens: Some(input),
        output_tokens: Some(output),
        total_tokens: Some(input + output),
        cache_read_tokens: None,
        cache_write_tokens: None,
        reasoning_tokens: None,
        server_tool_use: None,
    }
}

pub struct FakeProvider {
    scripts: Mutex<VecDeque<Script>>,
    pub requests: Mutex<Vec<ModelRequest>>,
    pub call_count: AtomicUsize,
}

impl FakeProvider {
    pub fn new(scripts: Vec<Script>) -> Self {
        Self {
            scripts: Mutex::new(scripts.into()),
            requests: Mutex::new(Vec::new()),
            call_count: AtomicUsize::new(0),
        }
    }

    pub fn push(&self, script: Script) {
        self.scripts.lock().unwrap().push_back(script);
    }

    pub fn requests(&self) -> Vec<ModelRequest> {
        self.requests.lock().unwrap().clone()
    }
}

impl ModelProvider for FakeProvider {
    fn stream_text<'a>(
        &'a self,
        request: ModelRequest,
        ctx: ProviderCallContext<'a>,
    ) -> BoxFuture<'a, Result<ModelTextResult, CoreError>> {
        Box::pin(async move {
            self.requests.lock().unwrap().push(request);
            self.call_count.fetch_add(1, Ordering::SeqCst);
            let script = self.scripts.lock().unwrap().pop_front().unwrap_or_else(|| {
                Script::fatal_error("FakeProvider has no remaining scripted responses")
            });
            match script {
                Script::Reply {
                    text,
                    tool_calls,
                    usage,
                    events,
                } => {
                    for event in events {
                        (ctx.on_event)(event);
                    }
                    let finish_reason = if tool_calls.is_some() {
                        "tool_calls".to_string()
                    } else {
                        "stop".to_string()
                    };
                    Ok(ModelTextResult {
                        text,
                        text_blocks: None,
                        finish_reason,
                        usage,
                        reasoning: None,
                        tool_calls,
                        sources: None,
                        provider_metadata: None,
                        signed_reasoning_reset: false,
                    })
                }
                Script::Error {
                    retryable,
                    error_type,
                    message,
                } => Err(CoreError::new(error_type, message).with_retryable(retryable)),
                Script::CancelDuringStream { chunk } => {
                    (ctx.on_event)(ModelStreamEvent::TextDelta {
                        id: Some("text-1".to_string()),
                        text: chunk,
                        provider_replay: None,
                    });
                    ctx.cancel.cancel();
                    Err(CoreError::turn_cancelled())
                }
            }
        })
    }
}

// -----------------------------------------------
// Fake tool executor
// -----------------------------------------------

pub struct FakeTools {
    pub contracts: Vec<ModelToolContract>,
    pub invocations: Mutex<Vec<ToolInvocation>>,
    pub outcomes: Mutex<HashMap<String, Result<ToolExecutionOutput, CoreError>>>,
    pub cancel_on_execute: Mutex<Option<CancelToken>>,
    pub delay_ms: Mutex<Option<u64>>,
}

impl FakeTools {
    pub fn new(contracts: Vec<ModelToolContract>) -> Self {
        Self {
            contracts,
            invocations: Mutex::new(Vec::new()),
            outcomes: Mutex::new(HashMap::new()),
            cancel_on_execute: Mutex::new(None),
            delay_ms: Mutex::new(None),
        }
    }

    pub fn with_outcome(&self, name: &str, outcome: Result<ToolExecutionOutput, CoreError>) {
        self.outcomes
            .lock()
            .unwrap()
            .insert(name.to_string(), outcome);
    }

    pub fn invocations(&self) -> Vec<ToolInvocation> {
        self.invocations.lock().unwrap().clone()
    }
}

impl ToolExecutor for FakeTools {
    fn tools(&self) -> Vec<ModelToolContract> {
        self.contracts.clone()
    }

    fn execute<'a>(
        &'a self,
        invocation: ToolInvocation,
        ctx: ToolCallContext,
    ) -> BoxFuture<'a, Result<ToolExecutionOutput, CoreError>> {
        Box::pin(async move {
            self.invocations.lock().unwrap().push(invocation.clone());
            if let Some(cancel) = self.cancel_on_execute.lock().unwrap().clone() {
                cancel.cancel();
            }
            let delay = *self.delay_ms.lock().unwrap();
            if let Some(delay) = delay {
                tokio::select! {
                    biased;
                    _ = ctx.cancel.cancelled() => return Err(CoreError::turn_cancelled()),
                    _ = tokio::time::sleep(std::time::Duration::from_millis(delay)) => {}
                }
            }
            if let Some(outcome) = self.outcomes.lock().unwrap().get(&invocation.name) {
                return outcome.clone();
            }
            Ok(ToolExecutionOutput::success(format!(
                "executed {}: {}",
                invocation.name, invocation.input
            )))
        })
    }
}

// -----------------------------------------------
// Fake approval gate
// -----------------------------------------------

pub struct ScriptedApproval {
    pub behavior: PermissionBehavior,
    pub risk_level: RiskLevel,
    pub reason: Option<String>,
    pub responses: Mutex<VecDeque<PermissionResult>>,
    pub cancel_on_request: Mutex<Option<CancelToken>>,
    pub check_count: AtomicUsize,
    pub request_count: AtomicUsize,
}

impl ScriptedApproval {
    pub fn allow() -> Arc<Self> {
        Arc::new(Self {
            behavior: PermissionBehavior::Allow,
            risk_level: RiskLevel::Low,
            reason: Some("allowed by test gate".to_string()),
            responses: Mutex::new(VecDeque::new()),
            cancel_on_request: Mutex::new(None),
            check_count: AtomicUsize::new(0),
            request_count: AtomicUsize::new(0),
        })
    }

    pub fn deny(reason: impl Into<String>) -> Arc<Self> {
        Arc::new(Self {
            behavior: PermissionBehavior::Deny,
            risk_level: RiskLevel::High,
            reason: Some(reason.into()),
            responses: Mutex::new(VecDeque::new()),
            cancel_on_request: Mutex::new(None),
            check_count: AtomicUsize::new(0),
            request_count: AtomicUsize::new(0),
        })
    }

    pub fn ask(responses: Vec<PermissionResult>) -> Arc<Self> {
        Arc::new(Self {
            behavior: PermissionBehavior::Ask,
            risk_level: RiskLevel::Medium,
            reason: Some("ask test gate".to_string()),
            responses: Mutex::new(responses.into()),
            cancel_on_request: Mutex::new(None),
            check_count: AtomicUsize::new(0),
            request_count: AtomicUsize::new(0),
        })
    }
}

impl ApprovalGate for ScriptedApproval {
    fn check_permission(&self, request: &PermissionRequest) -> PermissionCheck {
        self.check_count.fetch_add(1, Ordering::SeqCst);
        PermissionCheck {
            decision: self.behavior,
            allowed: self.behavior == PermissionBehavior::Allow,
            reason: self.reason.clone(),
            modified_input: None,
            escalated: false,
            mode: request.mode,
            rule_id: "test.rule".to_string(),
            risk_level: self.risk_level,
            side_effect_scope: Some(ToolSideEffectScope::Workspace),
            always_ask: None,
            approval_mode: Some(PermissionApprovalMode::UserOnce),
            options_policy: None,
        }
    }

    fn request_permission<'a>(
        &'a self,
        _request: PermissionRequest,
    ) -> BoxFuture<'a, Result<PermissionResult, CoreError>> {
        Box::pin(async move {
            self.request_count.fetch_add(1, Ordering::SeqCst);
            if let Some(cancel) = self.cancel_on_request.lock().unwrap().clone() {
                cancel.cancel();
                return Err(CoreError::turn_cancelled());
            }
            self.responses
                .lock()
                .unwrap()
                .pop_front()
                .ok_or_else(|| CoreError::unknown("no scripted permission response"))
        })
    }
}

// -----------------------------------------------
// Fake event sink / context store / compactor
// -----------------------------------------------

#[derive(Default)]
pub struct FakeSink {
    pub events: Mutex<Vec<SessionEvent>>,
}

impl FakeSink {
    pub fn events(&self) -> Vec<SessionEvent> {
        self.events.lock().unwrap().clone()
    }

    pub fn types(&self) -> Vec<SessionEventType> {
        self.events()
            .into_iter()
            .map(|event| event.event_type)
            .collect()
    }

    pub fn of_type(&self, event_type: SessionEventType) -> Vec<SessionEvent> {
        self.events()
            .into_iter()
            .filter(|event| event.event_type == event_type)
            .collect()
    }
}

impl EventSink for FakeSink {
    fn emit(&self, event: SessionEvent) {
        self.events.lock().unwrap().push(event);
    }
}

#[derive(Default)]
pub struct FakeStore {
    pub messages: Mutex<Vec<ModelInputMessage>>,
    pub append_calls: AtomicUsize,
    pub replace_calls: AtomicUsize,
    pub loaded_calls: AtomicUsize,
}

impl FakeStore {
    pub fn with_messages(messages: Vec<ModelInputMessage>) -> Self {
        Self {
            messages: Mutex::new(messages),
            ..Self::default()
        }
    }

    pub fn messages(&self) -> Vec<ModelInputMessage> {
        self.messages.lock().unwrap().clone()
    }
}

impl ContextStore for FakeStore {
    fn load_messages<'a>(
        &'a self,
        _session_id: &'a str,
    ) -> BoxFuture<'a, Result<Vec<ModelInputMessage>, CoreError>> {
        Box::pin(async move {
            self.loaded_calls.fetch_add(1, Ordering::SeqCst);
            Ok(self.messages.lock().unwrap().clone())
        })
    }

    fn append_message<'a>(
        &'a self,
        _session_id: &'a str,
        message: ModelInputMessage,
    ) -> BoxFuture<'a, Result<(), CoreError>> {
        Box::pin(async move {
            self.append_calls.fetch_add(1, Ordering::SeqCst);
            self.messages.lock().unwrap().push(message);
            Ok(())
        })
    }

    fn replace_messages<'a>(
        &'a self,
        _session_id: &'a str,
        messages: Vec<ModelInputMessage>,
    ) -> BoxFuture<'a, Result<(), CoreError>> {
        Box::pin(async move {
            self.replace_calls.fetch_add(1, Ordering::SeqCst);
            *self.messages.lock().unwrap() = messages;
            Ok(())
        })
    }
}

pub type CompactorHook =
    Box<dyn Fn(&CompactionRequest) -> Result<CompactionOutcome, CoreError> + Send + Sync>;

pub struct FakeCompactor {
    pub calls: Mutex<Vec<CompactionRequest>>,
    pub hook: CompactorHook,
}

impl FakeCompactor {
    pub fn new(
        hook: impl Fn(&CompactionRequest) -> Result<CompactionOutcome, CoreError>
            + Send
            + Sync
            + 'static,
    ) -> Self {
        Self {
            calls: Mutex::new(Vec::new()),
            hook: Box::new(hook),
        }
    }

    pub fn static_replacement(summary_message: &'static str) -> Self {
        Self::new(move |request| {
            Ok(CompactionOutcome {
                messages: vec![
                    ModelInputMessage::user(format!("[compacted summary] {summary_message}")),
                    request
                        .messages
                        .last()
                        .cloned()
                        .unwrap_or_else(|| ModelInputMessage::user("tail")),
                ],
                summary: Some("compacted summary".to_string()),
                boundary: test_boundary(request),
            })
        })
    }
}

impl ContextCompactor for FakeCompactor {
    fn compact<'a>(
        &'a self,
        request: CompactionRequest,
        _cancel: CancelToken,
    ) -> BoxFuture<'a, Result<CompactionOutcome, CoreError>> {
        Box::pin(async move {
            self.calls.lock().unwrap().push(request.clone());
            (self.hook)(&request)
        })
    }
}

pub fn test_boundary(request: &CompactionRequest) -> CompactBoundaryPayload {
    CompactBoundaryPayload {
        boundary_id: format!("compact_test_{}", request.turn_id),
        trigger: CompactTrigger::Auto,
        phase: Some(CompactPhase::PreRequest),
        compact_reason: Some(CompactReason::ContextLimit),
        summary_source: Some(CompactSummarySource::Model),
        pre_compact_token_count: request.pre_compact_token_count,
        post_compact_token_count: Some(20),
        true_post_compact_token_count: None,
        auto_compact_threshold: Some(100),
        will_retrigger_next_turn: Some(false),
        summarized_message_count: request.messages.len() as u64,
        kept_message_count: Some(1),
        last_summarized_message_id: None,
        preserved_segment: None,
        summary_message_ids: Vec::new(),
        attachment_message_ids: None,
        hook_result_message_ids: None,
        pre_compact_discovered_tools: None,
        custom_instructions: Some(false),
        trace_id: request.trace_id.clone(),
        turn_id: Some(request.turn_id.clone()),
        span_id: None,
        parent_span_id: None,
    }
}

// -----------------------------------------------
// Shared helpers
// -----------------------------------------------

pub fn build_runtime(
    provider: Arc<FakeProvider>,
    tools: Arc<FakeTools>,
    approval: Arc<dyn ApprovalGate>,
    config: AgentConfig,
) -> (
    witcode_agent::runtime::AgentRuntime,
    Arc<FakeSink>,
    Option<Arc<FakeStore>>,
) {
    build_runtime_with(provider, tools, approval, config, None, None)
}

pub fn build_runtime_with(
    provider: Arc<FakeProvider>,
    tools: Arc<FakeTools>,
    approval: Arc<dyn ApprovalGate>,
    mut config: AgentConfig,
    store: Option<Arc<FakeStore>>,
    compactor: Option<Arc<dyn ContextCompactor>>,
) -> (
    witcode_agent::runtime::AgentRuntime,
    Arc<FakeSink>,
    Option<Arc<FakeStore>>,
) {
    config.announce_context = false;
    let sink = Arc::new(FakeSink::default());
    let store_dyn: Option<Arc<dyn ContextStore>> = store
        .as_ref()
        .map(|store| store.clone() as Arc<dyn ContextStore>);
    let deps = AgentRuntimeDeps {
        provider,
        tools,
        approval,
        event_sink: sink.clone(),
        store: store_dyn,
        compactor,
    };
    let runtime = witcode_agent::runtime::AgentRuntime::new(deps, config);
    (runtime, sink, store)
}

pub fn read_contract(name: &str, read_only: bool, concurrent_safe: bool) -> ModelToolContract {
    let mut contract = ModelToolContract::simple(
        name,
        format!("{name} tool"),
        json!({"type": "object", "properties": {}}),
    );
    contract.read_only = Some(read_only);
    contract.concurrent_safe = Some(concurrent_safe);
    contract.side_effect_scope = Some(if read_only {
        ToolSideEffectScope::None
    } else {
        ToolSideEffectScope::Workspace
    });
    contract
}

pub fn tool_call(id: &str, name: &str, input: serde_json::Value) -> ModelToolCall {
    ModelToolCall::new(id, name, input)
}

pub fn text_message(message: &ModelInputMessage) -> String {
    match &message.content {
        MessageContent::Text(text) => text.clone(),
        MessageContent::Blocks(blocks) => blocks
            .iter()
            .filter_map(|block| match block {
                witcode_agent::types::ContentBlock::Text { text, .. } => Some(text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n"),
    }
}

pub fn default_config() -> AgentConfig {
    let mut config = AgentConfig::default();
    config.model_retry.initial_delay_ms = 0;
    config.model_retry.max_delay_ms = 0;
    config.max_steps = 8;
    config.permission_mode = CollaborationMode::Yolo;
    config
}
