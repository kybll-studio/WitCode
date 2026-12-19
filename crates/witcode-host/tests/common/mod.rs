#![allow(dead_code)]

pub mod mock_server;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Map, Number, Value as Json};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use witcode_agent_service::{WitCodeAgentChannel, WitCodeAgentService, WitCodeAgentServiceOptions};
use witcode_host::{
    HostChannel, HostChannelEntry, HostChannelExtension, HostOptions, HostRuntime, HostServices,
    WitcodePaths,
};
use witcode_provider::{
    ApiType, ModelConfig, ModelOptions, ProviderClient, ResolvedAiSdkModelRetryOptions,
};
use witcode_rpc::{ChannelClient, ChannelServer, Error, FrameSink, Value};
use witcode_shared::channels::service_channels as sc;
use witcode_task_service::{WitCodeTaskChannel, WitCodeTaskService, WitCodeTaskServiceOptions};
use witcode_tools::{ManualPermissionBroker, PermissionBrokerRequest, PermissionBrokerResult};

pub const TEST_MODEL: &str = "test-model";
pub const TEST_PROVIDER: &str = "test-provider";

/// Test paths whose persisted settings disable `agentAlwaysBackgroundEnabled`.
///
/// The default (`true`) forces every subagent launch into the background,
/// which is covered by `subagent_background.rs`. The other subagent suites
/// describe foreground hand-back semantics, so they explicitly opt out while
/// keeping every other settings default unchanged.
pub fn foreground_subagent_test_paths(base: &std::path::Path) -> WitcodePaths {
    let paths = WitcodePaths::with_base_dir(base);
    let file = paths.bootstrap_setting_file();
    if let Some(parent) = file.parent() {
        std::fs::create_dir_all(parent).expect("create settings directory");
    }
    let mut settings = std::fs::read_to_string(&file)
        .ok()
        .and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok())
        .and_then(|value| value.as_object().cloned())
        .unwrap_or_default();
    settings.insert(
        "agentAlwaysBackgroundEnabled".to_string(),
        serde_json::Value::Bool(false),
    );
    std::fs::write(
        &file,
        serde_json::to_string_pretty(&serde_json::Value::Object(settings))
            .expect("serialize settings"),
    )
    .expect("seed settings");
    paths
}

// ---------------------------------------------------------------------------
// Native host runtime with the `witcode-agent` / `witcode-task` extensions
// ---------------------------------------------------------------------------

/// Registers the `witcode-agent` channel extension against a shared
/// `Arc<WitCodeAgentService>`.
struct AgentChannelExtension {
    service: Arc<WitCodeAgentService>,
}

impl HostChannelExtension for AgentChannelExtension {
    fn channel_names(&self) -> &'static [&'static str] {
        &[sc::WITCODE_AGENT]
    }

    fn channels(&self) -> Vec<HostChannelEntry> {
        let channel: HostChannel = Arc::new(WitCodeAgentChannel::new(Arc::clone(&self.service)));
        vec![(sc::WITCODE_AGENT, channel)]
    }
}

/// Registers the `witcode-task` channel extension against a shared task service.
struct TaskChannelExtension {
    service: WitCodeTaskService,
}

impl HostChannelExtension for TaskChannelExtension {
    fn channel_names(&self) -> &'static [&'static str] {
        &[sc::WITCODE_TASK]
    }

    fn channels(&self) -> Vec<HostChannelEntry> {
        let channel: HostChannel = Arc::new(WitCodeTaskChannel::new(self.service.clone()));
        vec![(sc::WITCODE_TASK, channel)]
    }
}

/// Host runtime with all 66 contract channels wired: the 64 built-in channels
/// plus the `witcode-agent` / `witcode-task` extensions sharing the host's
/// session service, V4 runtime, agent runtime, provider resolver and
/// fail-closed permission broker. Mirrors `src-tauri/src/host.rs`.
pub struct NativeHost {
    runtime: HostRuntime,
}

impl NativeHost {
    /// Builds host services from `options` and installs both extensions.
    pub fn new(options: HostOptions) -> Self {
        let services =
            Arc::new(HostServices::with_options(options).expect("host services should start"));
        Self::from_services(services)
    }

    /// Installs both extensions into an existing shared `HostServices`.
    pub fn from_services(services: Arc<HostServices>) -> Self {
        let mut runtime = HostRuntime::new(services);
        let host = Arc::clone(runtime.services());
        let agent_service = WitCodeAgentService::with_options(
            WitCodeAgentServiceOptions::new(Arc::clone(&host))
                .with_plugin_management(Arc::clone(&host.plugin_management_service))
                .with_plugin_ui_bridge(Arc::clone(&host.plugin_ui_bridge_service))
                .with_plugin_ui_sampling(Arc::clone(&host.plugin_ui_sampling_service))
                .with_plugin_ui_app_tools(Arc::clone(&host.plugin_ui_app_tools_service)),
        );
        runtime
            .install_extension(Arc::new(AgentChannelExtension {
                service: agent_service,
            }))
            .expect("witcode-agent extension should install");
        let task_service = build_task_service(&host);
        runtime
            .install_extension(Arc::new(TaskChannelExtension {
                service: task_service,
            }))
            .expect("witcode-task extension should install");
        assert!(
            runtime.missing_channel_names().is_empty(),
            "host runtime must cover all 66 contract channels"
        );
        Self { runtime }
    }

    /// Shared host services.
    pub fn services(&self) -> &Arc<HostServices> {
        self.runtime.services()
    }

    /// Underlying runtime (for extension diagnostics).
    pub fn runtime(&self) -> &HostRuntime {
        &self.runtime
    }

    /// Registers all 66 channels (built-in + extensions) on `server`.
    pub fn register_all<C: Send + Sync + 'static>(&self, server: &ChannelServer<C>) {
        self.runtime.register_all(server);
    }
}

impl std::ops::Deref for NativeHost {
    type Target = HostServices;

    fn deref(&self) -> &HostServices {
        self.runtime.services()
    }
}

/// Builds the `witcode-task` service around the shared host dependencies.
fn build_task_service(host: &Arc<HostServices>) -> WitCodeTaskService {
    let mut options = WitCodeTaskServiceOptions::new(host.paths.clone());
    options.host_services = Some(Arc::clone(host));
    options.agent_runtime = Some(Arc::clone(&host.agent));
    options.session_service = Some(Arc::clone(&host.session_service));
    options.v4_runtime = Some(Arc::clone(&host.v4_runtime));
    options.provider_resolver = Some(Arc::clone(&host.provider_resolver));
    options.permission_broker = Some(Arc::clone(&host.permission_broker));
    WitCodeTaskService::with_options(options).expect("witcode-task service should start")
}

/// Wires a real `ChannelClient` <-> `ChannelServer` pair with all host channels
/// registered. Mirrors the Tauri connection flow (register channels, insert
/// connection, then emit Initialize).
pub struct Harness {
    pub client: ChannelClient,
    pub server: ChannelServer<String>,
    tasks: Vec<JoinHandle<()>>,
}

impl Harness {
    pub async fn with_services(services: &HostServices, timeout: Duration) -> Self {
        let (client_to_server_tx, mut client_to_server_rx) = mpsc::unbounded_channel::<Vec<u8>>();
        let (server_to_client_tx, mut server_to_client_rx) = mpsc::unbounded_channel::<Vec<u8>>();

        let client_sink: FrameSink = Arc::new(move |frame: Vec<u8>| {
            let _ = client_to_server_tx.send(frame);
        });
        let client = ChannelClient::new(client_sink);

        let server_sink: FrameSink = Arc::new(move |frame: Vec<u8>| {
            let _ = server_to_client_tx.send(frame);
        });
        let server = ChannelServer::<String>::with_options(
            server_sink,
            "test-ctx".to_owned(),
            timeout,
            true,
        );
        witcode_host::register_all(&server, services);

        let server_for_pump = server.clone();
        let server_pump = tokio::spawn(async move {
            while let Some(frame) = client_to_server_rx.recv().await {
                let _ = server_for_pump.handle_message(&frame);
            }
        });
        let client_for_pump = client.clone();
        let client_pump = tokio::spawn(async move {
            while let Some(frame) = server_to_client_rx.recv().await {
                let _ = client_for_pump.handle_message(&frame);
            }
        });

        server.ready();
        client
            .wait_initialized()
            .await
            .expect("client should receive Initialize");

        Self {
            client,
            server,
            tasks: vec![server_pump, client_pump],
        }
    }
}

impl Drop for Harness {
    fn drop(&mut self) {
        for task in &self.tasks {
            task.abort();
        }
    }
}

/// Builds the positional-argument array for a channel `call`.
pub fn args(values: Vec<Json>) -> Value {
    Value::from(Json::Array(values))
}

/// Converts a wire value to JSON for assertions.
pub fn to_json(value: &Value) -> Json {
    match value {
        Value::Undefined | Value::Null => Json::Null,
        Value::Bool(inner) => Json::Bool(*inner),
        Value::Int(inner) => Json::Number(Number::from(*inner)),
        Value::Float(inner) => {
            if inner.is_finite() && inner.fract() == 0.0 && inner.abs() <= 9_007_199_254_740_991.0 {
                Json::Number(Number::from(*inner as i64))
            } else {
                Number::from_f64(*inner)
                    .map(Json::Number)
                    .unwrap_or(Json::Null)
            }
        }
        Value::String(inner) => Json::String(inner.clone()),
        Value::Buffer(bytes) | Value::VSBuffer(bytes) => Json::Array(
            bytes
                .iter()
                .map(|byte| Json::Number(Number::from(*byte)))
                .collect(),
        ),
        Value::Array(items) => Json::Array(items.iter().map(to_json).collect()),
        Value::Object(entries) => {
            let mut object = Map::new();
            for (key, value) in entries {
                object.insert(key.clone(), to_json(value));
            }
            Json::Object(object)
        }
    }
}

/// Calls a method with a single positional JSON object parameter.
pub async fn call_json(channel: &witcode_rpc::Channel, method: &str, params: Json) -> Json {
    let result = channel
        .call(method, args(vec![params]))
        .await
        .unwrap_or_else(|error| panic!("{method} failed: {}", error.message()));
    to_json(&result)
}

pub fn rpc_error(error: &Error) -> &witcode_rpc::RpcError {
    error.as_rpc().expect("expected an RPC error")
}

// ---------------------------------------------------------------------------
// Provider / broker helpers (product host end-to-end tests)
// ---------------------------------------------------------------------------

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
        ApiType::OpenAiResponses => (
            r#"{"reasoning":{"effort":reasoningLevel}}"#,
            r#"{"max_output_tokens":maxOutputTokens}"#,
        ),
        ApiType::GoogleGenerativeAi => (
            r#"{"generationConfig":{"thinkingConfig":{"thinkingLevel":reasoningLevel}}}"#,
            r#"{"generationConfig":{"maxOutputTokens":maxOutputTokens}}"#,
        ),
        ApiType::GoogleInteractions => (
            r#"{"generation_config":{"thinking_level":reasoningLevel}}"#,
            r#"{"generation_config":{"max_output_tokens":maxOutputTokens}}"#,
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

pub fn message_text(content: &witcode_agent::types::MessageContent) -> String {
    match content {
        witcode_agent::types::MessageContent::Text(text) => text.clone(),
        witcode_agent::types::MessageContent::Blocks(blocks) => blocks
            .iter()
            .filter_map(|block| match block {
                witcode_agent::types::ContentBlock::Text { text, .. } => Some(text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n"),
    }
}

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
                result.args_hash = Some(request.args_hash.clone());
                result
            }
            BrokerDecision::Deny(reason) => PermissionBrokerResult::deny(reason),
        }
    }
}

/// Drives a real `witcode_tools::ManualPermissionBroker` from a scripted list of
/// decisions. Every pending request is resolved through the broker's public
/// `resolve_permission` API.
pub struct ManualBrokerHarness {
    broker: Arc<ManualPermissionBroker>,
    requests: Arc<Mutex<Vec<PermissionBrokerRequest>>>,
    driver: JoinHandle<()>,
}

impl ManualBrokerHarness {
    pub fn allow_all() -> Self {
        Self::spawn(Vec::new(), BrokerDecision::Allow)
    }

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
