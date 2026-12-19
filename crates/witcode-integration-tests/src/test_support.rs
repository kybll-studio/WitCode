//! Test support helpers: event collection, scripted manual-broker driver,
//! agent configuration and provider client factories.

use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use witcode_agent::context::ContextBuilderConfig;
use witcode_agent::events::{SessionEvent, SessionEventType};
use witcode_agent::permission::ApprovalGate;
use witcode_agent::provider::ModelProvider;
use witcode_agent::runtime::{
    AgentConfig, AgentRuntime, AgentRuntimeDeps, ContextStore, EventSink, ModelRetryPolicy,
};
use witcode_agent::tool::ToolExecutor;
use witcode_agent::types::{CollaborationMode, MessageContent};
use witcode_provider::{
    ApiType, ModelConfig, ModelOptions, ProviderClient, ResolvedAiSdkModelRetryOptions,
};
use witcode_tools::{ManualPermissionBroker, PermissionBrokerRequest, PermissionBrokerResult};

/// Collected agent session events.
#[derive(Default)]
pub struct EventCollector {
    events: Mutex<Vec<SessionEvent>>,
}

impl EventCollector {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    pub fn events(&self) -> Vec<SessionEvent> {
        self.events
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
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

    /// Wait until an event matching `predicate` has been emitted.
    pub async fn wait_for<F>(&self, predicate: F, timeout: Duration) -> SessionEvent
    where
        F: Fn(&SessionEvent) -> bool,
    {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            if let Some(event) = self.events().into_iter().find(|event| predicate(event)) {
                return event;
            }
            if tokio::time::Instant::now() >= deadline {
                panic!(
                    "timed out waiting for session event; collected types: {:?}",
                    self.types()
                );
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    /// Wait until an event of `event_type` has been emitted.
    pub async fn wait_for_type(
        &self,
        event_type: SessionEventType,
        timeout: Duration,
    ) -> SessionEvent {
        self.wait_for(|event| event.event_type == event_type, timeout)
            .await
    }
}

impl EventSink for EventCollector {
    fn emit(&self, event: SessionEvent) {
        self.events
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push(event);
    }
}

/// Decision used by [`ManualBrokerHarness`].
#[derive(Debug, Clone)]
pub enum BrokerDecision {
    Allow,
    Deny(String),
}

impl BrokerDecision {
    fn into_result(self, request: &PermissionBrokerRequest) -> PermissionBrokerResult {
        match self {
            BrokerDecision::Allow => {
                let mut result = PermissionBrokerResult::allow();
                // Exercise the approval-binding `args_hash` check in
                // `witcode_tools::validate_broker_result`.
                result.args_hash = Some(request.args_hash.clone());
                result
            }
            BrokerDecision::Deny(reason) => PermissionBrokerResult::deny(reason),
        }
    }
}

/// Drives a real `witcode_tools::ManualPermissionBroker` from a scripted list of
/// decisions. Each pending broker request is resolved asynchronously through
/// the broker's public `resolve_permission` API.
pub struct ManualBrokerHarness {
    broker: Arc<ManualPermissionBroker>,
    requests: Arc<Mutex<Vec<PermissionBrokerRequest>>>,
    driver: JoinHandle<()>,
}

impl ManualBrokerHarness {
    /// Allow every permission request.
    pub fn allow_all() -> Self {
        Self::spawn(Vec::new(), BrokerDecision::Allow)
    }

    /// Resolve requests using `scripted` decisions in order, then `fallback`.
    pub fn scripted(scripted: Vec<BrokerDecision>, fallback: BrokerDecision) -> Self {
        Self::spawn(scripted, fallback)
    }

    fn spawn(scripted: Vec<BrokerDecision>, fallback: BrokerDecision) -> Self {
        let requests = Arc::new(Mutex::new(Vec::new()));
        let recorded = requests.clone();
        let (sender, mut receiver) = mpsc::unbounded_channel::<PermissionBrokerRequest>();
        let broker = Arc::new(ManualPermissionBroker::with_on_request(Arc::new(
            move |request: &PermissionBrokerRequest| {
                recorded
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .push(request.clone());
                let _ = sender.send(request.clone());
            },
        )));
        let driver_broker = broker.clone();
        let driver = tokio::spawn(async move {
            let mut scripted = scripted.into_iter();
            while let Some(request) = receiver.recv().await {
                let decision = scripted.next().unwrap_or_else(|| fallback.clone());
                let result = decision.into_result(&request);
                let _ = driver_broker
                    .resolve_permission(&request.request_id, result)
                    .await;
            }
        });
        Self {
            broker,
            requests,
            driver,
        }
    }

    pub fn broker(&self) -> Arc<ManualPermissionBroker> {
        self.broker.clone()
    }

    pub fn broker_trait(&self) -> Arc<dyn witcode_tools::PermissionBroker> {
        self.broker.clone()
    }

    pub fn requests(&self) -> Vec<PermissionBrokerRequest> {
        self.requests
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }
}

impl Drop for ManualBrokerHarness {
    fn drop(&mut self) {
        self.driver.abort();
    }
}

/// Build the agent runtime configuration used across integration tests.
pub fn agent_config(session_id: &str, workspace: &Path, mode: CollaborationMode) -> AgentConfig {
    AgentConfig {
        session_id: session_id.to_string(),
        provider_id: "test-provider".to_string(),
        model_id: TEST_MODEL.to_string(),
        max_steps: 8,
        model_retry: ModelRetryPolicy {
            initial_delay_ms: 0,
            max_delay_ms: 0,
            ..ModelRetryPolicy::default()
        },
        permission_mode: mode,
        context: ContextBuilderConfig {
            working_directory: workspace.to_string_lossy().to_string(),
            ..ContextBuilderConfig::default()
        },
        announce_context: false,
        ..AgentConfig::default()
    }
}

/// Assemble an `AgentRuntime` from the injectable dependencies.
pub fn build_runtime(
    provider: Arc<dyn ModelProvider>,
    tools: Arc<dyn ToolExecutor>,
    approval: Arc<dyn ApprovalGate>,
    event_sink: Arc<dyn EventSink>,
    store: Option<Arc<dyn ContextStore>>,
    config: AgentConfig,
) -> AgentRuntime {
    let deps = AgentRuntimeDeps {
        provider,
        tools,
        approval,
        event_sink,
        store,
        compactor: None,
    };
    AgentRuntime::new(deps, config)
}

pub const TEST_MODEL: &str = "test-model";
pub const TEST_PROVIDER: &str = "test-provider";

/// Model configuration with the two required option specs (`reasoningLevel`
/// values and `maxOutputTokens` limit) for the provider protocols used here.
pub fn model_config_for(api_type: ApiType) -> ModelConfig {
    let (reasoning_map, max_map) = match api_type {
        ApiType::AnthropicMessages => (
            r#"{"thinking":{"type":"adaptive"},"output_config":{"effort":reasoningLevel}}"#,
            r#"{"max_tokens":maxOutputTokens}"#,
        ),
        ApiType::OpenAiChatCompletions => (
            r#"{"reasoning_effort":reasoningLevel}"#,
            r#"{"max_tokens":maxOutputTokens}"#,
        ),
        _ => (
            r#"{"reasoning_effort":reasoningLevel}"#,
            r#"{"max_tokens":maxOutputTokens}"#,
        ),
    };
    serde_json::from_value(serde_json::json!({
        "enabled": true,
        "properties": {
            "supportsToolCall": true,
            "supportsJsonSchemaOutput": true,
            "inputFormat": {"supportsText": true, "supportsImage": true},
            "outputFormat": {"supportsText": true}
        },
        "optionSpecs": {
            "reasoningLevel": {"values": ["low", "high"], "map": reasoning_map},
            "maxOutputTokens": {"max": 4096, "map": max_map}
        }
    }))
    .expect("model config json")
}

pub fn no_delay_retry(max_attempts: u32) -> ResolvedAiSdkModelRetryOptions {
    ResolvedAiSdkModelRetryOptions {
        max_attempts,
        base_delay_ms: 0,
        backoff_factor: 2.0,
        max_delay_ms: 0,
        jitter: false,
    }
}

/// Build a real `ProviderClient` pointed at a local mock server base URL.
pub fn build_provider_client(
    api_type: ApiType,
    base_url: &str,
    model: &str,
    session_id: &str,
) -> ProviderClient {
    let base = match api_type {
        ApiType::AnthropicMessages => format!("{base_url}/v1"),
        ApiType::OpenAiChatCompletions => format!("{base_url}/v1/"),
        _ => format!("{base_url}/v1"),
    };
    ProviderClient::new(api_type, model, base, model_config_for(api_type))
        .with_api_key("integration-test-key")
        .with_provider_id(TEST_PROVIDER)
        .with_options(ModelOptions {
            reasoning_level: Some("low".to_string()),
            max_output_tokens: Some(1024),
        })
        .with_session_id(session_id)
        .with_retry(no_delay_retry(1))
        .with_stream_idle_timeout_ms(5_000)
}

/// Extract plain text from an agent `MessageContent`.
pub fn message_text(content: &MessageContent) -> String {
    match content {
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
