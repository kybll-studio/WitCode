//! W6 tool-port override merge/order tests + W7 off-peak turn source guard.

mod common;

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use common::mock_server::{
    anthropic_text_sse, anthropic_tool_use_sse, sse_response, AnthropicToolUse, MockServer,
};
use common::{build_provider_client, ManualBrokerHarness, TEST_MODEL, TEST_PROVIDER};
use serde_json::{json, Value};
use witcode_agent::runtime::ModelRetryPolicy;
use witcode_agent::turn::TurnResultType;
use witcode_host::{
    AgentProviderResolver, AgentTurnRequest, HostToolPortOverrides, ProviderAdapter,
    StaticProviderResolver, WitcodePaths, WorkspaceAgentRuntime, WorkspaceAgentRuntimeOptions,
};
use witcode_provider::ApiType;
use witcode_tools::{AutomationPort, CoreError, OffPeakPort, ToolContext};
use witcode_v4::runtime::InMemoryRuntime;

fn fast_retry() -> ModelRetryPolicy {
    ModelRetryPolicy {
        initial_delay_ms: 0,
        max_delay_ms: 0,
        ..ModelRetryPolicy::default()
    }
}

fn dummy_resolver() -> Arc<dyn AgentProviderResolver> {
    let client = build_provider_client(
        ApiType::AnthropicMessages,
        "http://127.0.0.1:9",
        TEST_MODEL,
        "sess-dummy",
    );
    Arc::new(StaticProviderResolver::new(
        Arc::new(ProviderAdapter::new(client)),
        TEST_PROVIDER,
        TEST_MODEL,
    ))
}

fn static_resolver(server: &MockServer, session_id: &str) -> Arc<dyn AgentProviderResolver> {
    let client = build_provider_client(
        ApiType::AnthropicMessages,
        &server.base_url,
        TEST_MODEL,
        session_id,
    );
    Arc::new(StaticProviderResolver::new(
        Arc::new(ProviderAdapter::new(client)),
        TEST_PROVIDER,
        TEST_MODEL,
    ))
}

fn build_agent_runtime(
    paths: WitcodePaths,
    resolver: Arc<dyn AgentProviderResolver>,
) -> Arc<WorkspaceAgentRuntime> {
    WorkspaceAgentRuntime::new(WorkspaceAgentRuntimeOptions {
        paths,
        v4_runtime: Arc::new(InMemoryRuntime::with_defaults()),
        provider_resolver: resolver,
        permission_broker: Arc::new(witcode_tools::DenyPermissionBroker),
        permission_timeout_ms: Some(5_000),
        max_steps: 8,
        model_retry: fast_retry(),
        session_service: None,
        preinstalled_environment: None,
        settings: None,
        preferences_source: None,
        runtime_preferences: None,
    })
    .expect("agent runtime should open its SQLite store")
}

struct FakeAutomationPort;

#[async_trait]
impl AutomationPort for FakeAutomationPort {
    async fn create(&self, _input: &Value, _context: &ToolContext) -> Result<Value, CoreError> {
        Ok(json!({ "automationId": "auto-fake" }))
    }

    async fn update(&self, _input: &Value, _context: &ToolContext) -> Result<Value, CoreError> {
        Ok(json!({ "automationId": "auto-fake" }))
    }

    async fn delete(&self, _id: &str, _context: &ToolContext) -> Result<bool, CoreError> {
        Ok(true)
    }

    async fn list(&self, _context: &ToolContext) -> Result<Vec<Value>, CoreError> {
        Ok(Vec::new())
    }

    async fn pause_self(
        &self,
        _id: &str,
        _context: &ToolContext,
    ) -> Result<Option<Value>, CoreError> {
        Ok(None)
    }
}

struct FakeOffPeakPort {
    calls: Mutex<Vec<Value>>,
}

impl FakeOffPeakPort {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            calls: Mutex::new(Vec::new()),
        })
    }

    fn call_count(&self) -> usize {
        self.calls.lock().unwrap().len()
    }
}

#[async_trait]
impl OffPeakPort for FakeOffPeakPort {
    async fn create(&self, input: &Value, _context: &ToolContext) -> Result<Value, CoreError> {
        self.calls.lock().unwrap().push(input.clone());
        Ok(json!({"offPeakTaskId": "task-fake-1", "queuePosition": 2}))
    }

    async fn list(&self, _context: &ToolContext) -> Result<Vec<Value>, CoreError> {
        Ok(Vec::new())
    }
}

fn all_tool_result_texts(requests: &[common::mock_server::CapturedRequest]) -> String {
    requests
        .iter()
        .flat_map(|request| {
            request.body["messages"]
                .as_array()
                .cloned()
                .unwrap_or_default()
        })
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
        .collect::<Vec<_>>()
        .join("\n---\n")
}

// ---------------------------------------------------------------------------
// W6: attach_tool_ports merge semantics for both call orders
// ---------------------------------------------------------------------------

#[test]
fn typed_attach_then_bundle_merges_empty_slots_and_keeps_existing() {
    let dir = tempfile::tempdir().expect("tempdir");
    let agent = build_agent_runtime(WitcodePaths::with_base_dir(dir.path()), dummy_resolver());
    let first: Arc<dyn AutomationPort> = Arc::new(FakeAutomationPort);
    let conflicting: Arc<dyn AutomationPort> = Arc::new(FakeAutomationPort);
    let off_peak: Arc<dyn OffPeakPort> = FakeOffPeakPort::new();

    agent.attach_automation_port(Arc::clone(&first));
    let bundle = Arc::new(HostToolPortOverrides::default());
    bundle
        .automation
        .set(Arc::clone(&conflicting))
        .map(|_| ())
        .map_err(|_| ())
        .expect("set slot");
    bundle
        .off_peak
        .set(Arc::clone(&off_peak))
        .map(|_| ())
        .map_err(|_| ())
        .expect("set slot");
    agent.attach_tool_ports(bundle);

    let stored = agent.tool_port_overrides().expect("overrides stored");
    assert!(
        Arc::ptr_eq(stored.automation.get().expect("automation"), &first),
        "typed attach must win over a later bundle conflict"
    );
    assert!(
        Arc::ptr_eq(stored.off_peak.get().expect("off_peak"), &off_peak),
        "bundle must still merge its unset slots instead of being dropped"
    );
}

#[test]
fn bundle_first_then_typed_or_second_bundle_keeps_first_and_merges_rest() {
    let dir = tempfile::tempdir().expect("tempdir");
    let agent = build_agent_runtime(WitcodePaths::with_base_dir(dir.path()), dummy_resolver());
    let first: Arc<dyn AutomationPort> = Arc::new(FakeAutomationPort);
    let conflicting: Arc<dyn AutomationPort> = Arc::new(FakeAutomationPort);
    let off_peak: Arc<dyn OffPeakPort> = FakeOffPeakPort::new();

    let bundle1 = Arc::new(HostToolPortOverrides::default());
    bundle1
        .automation
        .set(Arc::clone(&first))
        .map(|_| ())
        .map_err(|_| ())
        .expect("set slot");
    agent.attach_tool_ports(bundle1);

    // Typed attach after the bundle is ignored (logged), not silently overriding.
    agent.attach_automation_port(Arc::clone(&conflicting));

    // A second bundle contributes its unset slot (`off_peak`) and its
    // conflicting `automation` slot is ignored.
    let bundle2 = Arc::new(HostToolPortOverrides::default());
    bundle2
        .automation
        .set(Arc::clone(&conflicting))
        .map(|_| ())
        .map_err(|_| ())
        .expect("set slot");
    bundle2
        .off_peak
        .set(Arc::clone(&off_peak))
        .map(|_| ())
        .map_err(|_| ())
        .expect("set slot");
    agent.attach_tool_ports(bundle2);

    let stored = agent.tool_port_overrides().expect("overrides stored");
    assert!(
        Arc::ptr_eq(stored.automation.get().expect("automation"), &first),
        "first bundle attach must remain authoritative"
    );
    assert!(
        Arc::ptr_eq(stored.off_peak.get().expect("off_peak"), &off_peak),
        "second bundle must merge its unset off_peak slot"
    );
}

// ---------------------------------------------------------------------------
// W7: off-peak turns force the source guard even with a plain request
// ---------------------------------------------------------------------------

#[tokio::test]
async fn run_off_peak_turn_forces_off_peak_guard_and_normal_turn_still_creates() {
    let dir = tempfile::tempdir().expect("tempdir");
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace).expect("workspace");
    let session_id = "ses-off-peak-guard";

    let tool_use = |call_id: &str| {
        anthropic_tool_use_sse(
            &[],
            &[AnthropicToolUse::new(
                call_id,
                "OffPeakCreate",
                json!({"title": "Idle task", "prompt": "Do idle work"}),
            )],
            10,
            5,
        )
    };
    let server = MockServer::spawn(vec![
        // Turn 1: off-peak guard rejects OffPeakCreate before the port.
        sse_response(tool_use("toolu_offpeak_guarded")),
        sse_response(anthropic_text_sse(&["blocked"], 10, 4)),
        // Turn 2: normal interactive turn can create an idle-time task.
        sse_response(tool_use("toolu_offpeak_ok")),
        sse_response(anthropic_text_sse(&["created"], 10, 4)),
    ])
    .await;
    let broker = ManualBrokerHarness::allow_all();
    let agent = WorkspaceAgentRuntime::new(WorkspaceAgentRuntimeOptions {
        paths: WitcodePaths::with_base_dir(dir.path()),
        v4_runtime: Arc::new(InMemoryRuntime::with_defaults()),
        provider_resolver: static_resolver(&server, session_id),
        permission_broker: broker.broker_trait(),
        permission_timeout_ms: Some(5_000),
        max_steps: 8,
        model_retry: fast_retry(),
        session_service: None,
        preinstalled_environment: None,
        settings: None,
        preferences_source: None,
        runtime_preferences: None,
    })
    .expect("runtime");
    let fake = FakeOffPeakPort::new();
    let overrides = Arc::new(HostToolPortOverrides::default());
    overrides
        .off_peak
        .set(Arc::clone(&fake) as Arc<dyn OffPeakPort>)
        .map(|_| ())
        .map_err(|_| ())
        .expect("set slot");
    agent.attach_tool_ports(overrides);

    // Plain request (off_peak_turn defaults to false) routed through
    // run_off_peak_turn must still be marked as an idle-time task.
    let off_peak_result = agent
        .run_off_peak_turn(
            AgentTurnRequest::new(workspace.clone(), session_id, "run idle task")
                .with_model(TEST_PROVIDER, TEST_MODEL),
        )
        .await
        .expect("off-peak turn completes with denied tool");
    assert_eq!(off_peak_result.outcome.result_type, TurnResultType::Success);
    assert_eq!(
        fake.call_count(),
        0,
        "OffPeakCreate must be rejected before invoking the OffPeakPort"
    );

    let normal_result = agent
        .run_turn(
            AgentTurnRequest::new(workspace.clone(), session_id, "create idle task")
                .with_model(TEST_PROVIDER, TEST_MODEL),
        )
        .await
        .expect("normal turn");
    assert_eq!(normal_result.outcome.result_type, TurnResultType::Success);
    assert_eq!(fake.call_count(), 1, "normal turn must reach the port");

    let requests = server.finish().await;
    let results = all_tool_result_texts(&requests);
    assert!(
        results.contains("OffPeakCreate is not allowed while running an idle-time task."),
        "off-peak guard message missing: {results}"
    );
    assert!(
        results.contains("task-fake-1"),
        "normal turn result missing fake task: {results}"
    );
}
