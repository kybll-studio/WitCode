#![allow(dead_code)]

pub mod mock_server;

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::{Map, Number, Value as Json};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use witcode_host::{
    AgentProviderResolver, HostOptions, HostServices, ProviderAdapter, StaticProviderResolver,
};
use witcode_provider::{ApiType, ModelConfig, ModelOptions, ProviderClient};
use witcode_rpc::{Channel, ChannelClient, ChannelServer, EventSubscription, FrameSink, Value};
use witcode_tools::{ManualPermissionBroker, ManualPermissionBrokerOptions};

use witcode_agent_service::{
    register_witcode_agent_channel, WitCodeAgentService, WitCodeAgentServiceOptions,
};
use witcode_plugin_ui::{PluginUiAppToolsService, PluginUiBridgeService, PluginUiSamplingService};

pub const TEST_MODEL: &str = "test-model";
pub const TEST_PROVIDER: &str = "test-provider";

/// Unique temporary directory under `std::env::temp_dir()` removed on drop.
pub struct TestDir {
    path: PathBuf,
}

impl TestDir {
    pub fn new(tag: &str) -> Self {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let sequence = COUNTER.fetch_add(1, Ordering::SeqCst);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or(0);
        let path = std::env::temp_dir().join(format!(
            "witcode-agent-service-{tag}-{}-{nanos}-{sequence}",
            std::process::id()
        ));
        std::fs::create_dir_all(&path).expect("create temp dir");
        Self { path }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

/// Wires a real `ChannelClient` <-> `ChannelServer` pair with the `witcode-agent`
/// channel registered on a native `HostServices` instance.
pub struct ServiceHarness {
    pub client: ChannelClient,
    pub server: ChannelServer<String>,
    pub service: Arc<WitCodeAgentService>,
    pub host: Arc<HostServices>,
    /// Interactive broker shared with the host when
    /// [`ServiceHarness::with_interactive_broker`] is used.
    pub interactive_broker: Option<Arc<ManualPermissionBroker>>,
    tasks: Vec<JoinHandle<()>>,
}

impl ServiceHarness {
    pub async fn new(dir: &TestDir, resolver: Option<Arc<dyn AgentProviderResolver>>) -> Self {
        Self::build(dir, resolver, false, None, None, None, None).await
    }

    /// Harness whose host approval broker is a renderer-resolvable
    /// `ManualPermissionBroker` (needed for `resolveInteraction` tests).
    pub async fn with_interactive_broker(
        dir: &TestDir,
        resolver: Option<Arc<dyn AgentProviderResolver>>,
    ) -> Self {
        Self::build(dir, resolver, true, None, None, None, None).await
    }

    /// Harness with injected plugin-UI sampling / app-tools services (其余与
    /// [`ServiceHarness::new`] 相同); `None` keeps the fail-closed defaults.
    pub async fn with_plugin_ui_services(
        dir: &TestDir,
        sampling: Option<Arc<PluginUiSamplingService>>,
        app_tools: Option<Arc<PluginUiAppToolsService>>,
    ) -> Self {
        Self::build(dir, None, false, None, sampling, app_tools, None).await
    }

    /// Harness with an injected plugin-UI bridge (instance validation /
    /// lifecycle backend) plus optional sampling / app-tools services.
    pub async fn with_plugin_ui_bridge(
        dir: &TestDir,
        bridge: Option<Arc<PluginUiBridgeService>>,
        sampling: Option<Arc<PluginUiSamplingService>>,
        app_tools: Option<Arc<PluginUiAppToolsService>>,
    ) -> Self {
        Self::build(dir, None, false, bridge, sampling, app_tools, None).await
    }

    /// Harness with a scripted native permission broker that answers pending
    /// subagent approvals as `allow`. Production fail-closed semantics are
    /// unchanged; the explicit broker only avoids a headless timeout in
    /// subagent E2E tests.
    pub async fn with_approval_broker(
        dir: &TestDir,
        resolver: Option<Arc<dyn AgentProviderResolver>>,
        broker: Arc<ManualPermissionBroker>,
    ) -> Self {
        Self::build(dir, resolver, false, None, None, None, Some(broker)).await
    }

    async fn build(
        dir: &TestDir,
        resolver: Option<Arc<dyn AgentProviderResolver>>,
        interactive: bool,
        bridge: Option<Arc<PluginUiBridgeService>>,
        sampling: Option<Arc<PluginUiSamplingService>>,
        app_tools: Option<Arc<PluginUiAppToolsService>>,
        approval_broker: Option<Arc<ManualPermissionBroker>>,
    ) -> Self {
        let paths = witcode_host::WitcodePaths::with_base_dir(dir.path().join("data"));
        let mut options = HostOptions::new(paths)
            .with_client_endpoint_origin("http://127.0.0.1:9")
            .with_client_request_timeout(Duration::from_millis(200))
            .with_permission_timeout_ms(Some(5_000));
        if let Some(broker) = approval_broker {
            options = options.with_approval_broker(broker);
        }
        let interactive_broker = if interactive {
            let broker = Arc::new(ManualPermissionBroker::new(
                ManualPermissionBrokerOptions::default(),
            ));
            options = options.with_interactive_permission_broker(Arc::clone(&broker));
            Some(broker)
        } else {
            None
        };
        if let Some(resolver) = resolver {
            options = options.with_provider_resolver(resolver);
        }
        let host = Arc::new(HostServices::with_options(options).expect("host services start"));
        let mut service_options = WitCodeAgentServiceOptions::new(Arc::clone(&host));
        if let Some(bridge) = bridge {
            service_options = service_options.with_plugin_ui_bridge(bridge);
        }
        if let Some(sampling) = sampling {
            service_options = service_options.with_plugin_ui_sampling(sampling);
        }
        if let Some(app_tools) = app_tools {
            service_options = service_options.with_plugin_ui_app_tools(app_tools);
        }
        let service = WitCodeAgentService::with_options(service_options);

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
            Duration::from_millis(15_000),
            true,
        );
        register_witcode_agent_channel(&server, Arc::clone(&service));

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
            service,
            host,
            interactive_broker,
            tasks: vec![server_pump, client_pump],
        }
    }

    pub fn agent(&self) -> Channel {
        self.client.get_channel("witcode-agent")
    }
}

impl Drop for ServiceHarness {
    fn drop(&mut self) {
        for task in &self.tasks {
            task.abort();
        }
    }
}

/// Builds the positional-argument array for a channel `call` / `listen`.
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

/// Calls a method with a single positional JSON object parameter, panicking on error.
pub async fn call_json(channel: &Channel, method: &str, params: Json) -> Json {
    let result = channel
        .call(method, args(vec![params]))
        .await
        .unwrap_or_else(|error| panic!("{method} failed: {}", error.message()));
    to_json(&result)
}

/// Calls a method and returns either the JSON result or the plain error message.
pub async fn call_raw(channel: &Channel, method: &str, params: Json) -> Result<Json, String> {
    match channel.call(method, args(vec![params])).await {
        Ok(value) => Ok(to_json(&value)),
        Err(error) => Err(error.message().to_string()),
    }
}

/// Receives the next event value within `timeout`, converting it to JSON.
pub async fn recv_json(subscription: &mut EventSubscription, timeout: Duration) -> Option<Json> {
    match tokio::time::timeout(timeout, subscription.recv()).await {
        Ok(Some(value)) => Some(to_json(&value)),
        _ => None,
    }
}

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
        .with_stream_idle_timeout_ms(5_000)
}

/// Builds a `StaticProviderResolver` pointing at the local mock SSE server.
pub fn text_provider_resolver(base_url: &str, session_id: &str) -> Arc<dyn AgentProviderResolver> {
    let client =
        build_provider_client(ApiType::AnthropicMessages, base_url, TEST_MODEL, session_id);
    Arc::new(StaticProviderResolver::new(
        Arc::new(ProviderAdapter::new(client)),
        TEST_PROVIDER,
        TEST_MODEL,
    ))
}
