//! G12 host tool-port tests: `HostToolPortOverrides`, turn runtime fields,
//! plan-mode transitions, off-peak service port, WebSearch endpoint wiring,
//! plugin-discovery/automation/channel-reply ports and fail-closed defaults.

mod common;

use std::collections::VecDeque;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use common::mock_server::{
    anthropic_text_sse, anthropic_tool_use_sse, json_response, sse_response, AnthropicToolUse,
    CapturedRequest, MockServer,
};
use common::{build_provider_client, ManualBrokerHarness, TEST_MODEL, TEST_PROVIDER};
use serde_json::{json, Value};
use witcode_agent::runtime::ModelRetryPolicy;
use witcode_agent::turn::TurnResultType;
use witcode_agent::types::CollaborationMode as AgentMode;
use witcode_host::{
    AgentProviderResolver, AgentTurnRequest, HostChannelReplyPort, HostOffPeakPort, HostOptions,
    HostServices, HostSessionModeState, HostSessionStorePort, HostToolPortOverrides,
    ProviderAdapter, StaticProviderResolver, WitcodePaths, WorkspaceAgentRuntime,
    WorkspaceAgentRuntimeOptions, NO_ADMITTED_CHANNEL_AUTHORIZATION_MESSAGE,
};
use witcode_misc_services::off_peak::invalid_response_error;
use witcode_misc_services::util::StaticFuture;
use witcode_misc_services::{
    ModelSelection, OffPeakBatchStatusResult, OffPeakCodingPlanSupport, OffPeakCreateParams,
    OffPeakModelSelectionQuery, OffPeakServerClient, OffPeakTakeNumberAvailability,
    OffPeakTakeTicketResult, OffPeakTaskService, OffPeakTaskServiceOptions, OffPeakTicketState,
    ServiceError, ServiceResult,
};
use witcode_oauth::BotsService;
use witcode_provider::ApiType;
use witcode_tools::tool::handlers::{
    EnterPlanModeHandler, ExitPlanModeHandler, ReplyToChannelHandler,
};
use witcode_tools::{
    AutomationPort, ChannelReplyPort, CollaborationMode, CoreError, CoreErrorType, OffPeakPort,
    PluginDiscoveryPort, RuntimeScope, SessionModePort, ToolContext, ToolError, ToolHandler,
};

// ---------------------------------------------------------------------------
// helpers
// ---------------------------------------------------------------------------

fn fast_retry() -> ModelRetryPolicy {
    ModelRetryPolicy {
        initial_delay_ms: 0,
        max_delay_ms: 0,
        ..ModelRetryPolicy::default()
    }
}

fn build_agent_runtime(
    paths: WitcodePaths,
    v4_runtime: Arc<witcode_v4::runtime::InMemoryRuntime>,
    resolver: Arc<dyn AgentProviderResolver>,
    broker: Arc<dyn witcode_tools::PermissionBroker>,
) -> Arc<WorkspaceAgentRuntime> {
    WorkspaceAgentRuntime::new(WorkspaceAgentRuntimeOptions {
        paths,
        v4_runtime,
        provider_resolver: resolver,
        permission_broker: broker,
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

/// Collects every `tool_result` text block from one captured provider request.
fn tool_results_in(request: &CapturedRequest) -> Vec<String> {
    request.body["messages"]
        .as_array()
        .into_iter()
        .flatten()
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

/// Tool results of the first follow-up provider request (single turn with tools).
fn tool_result_texts(requests: &[CapturedRequest]) -> Vec<String> {
    let second = requests.get(1).expect("second provider request");
    tool_results_in(second)
}

/// Tool results visible after the second turn in a two-turn test (includes
/// earlier turns' history plus the newest results).
fn second_turn_tool_results(requests: &[CapturedRequest]) -> Vec<String> {
    let fourth = requests.get(3).expect("fourth provider request");
    tool_results_in(fourth)
}

#[derive(Clone, Debug)]
struct CapturedContext {
    session_id: String,
    runtime_scope: RuntimeScope,
    automation_id: Option<String>,
    automation_turn: bool,
    off_peak_turn: bool,
    workspace_root: String,
}

impl CapturedContext {
    fn from_context(context: &ToolContext) -> Self {
        Self {
            session_id: context.session_id.clone(),
            runtime_scope: context.runtime_scope,
            automation_id: context.automation_id.clone(),
            automation_turn: context.automation_turn,
            off_peak_turn: context.off_peak_turn,
            workspace_root: context.workspace_root.to_string_lossy().to_string(),
        }
    }
}

// ---------------------------------------------------------------------------
// Fake ports
// ---------------------------------------------------------------------------

#[derive(Default)]
struct FakeAutomationPort {
    calls: Mutex<Vec<(String, Value, CapturedContext)>>,
}

impl FakeAutomationPort {
    fn calls(&self) -> Vec<(String, Value, CapturedContext)> {
        self.calls.lock().unwrap().clone()
    }

    fn record(&self, op: &str, input: &Value, context: &ToolContext) {
        self.calls.lock().unwrap().push((
            op.to_string(),
            input.clone(),
            CapturedContext::from_context(context),
        ));
    }
}

fn automation_json(id: &str, title: &str, status: &str) -> Value {
    json!({
        "automationId": id,
        "title": title,
        "cronExpr": "0 9 * * *",
        "prompt": "Do it",
        "enabled": status == "active",
        "lifecycleStatus": status,
        "runCount": 0,
        "recurring": true,
        "mode": "build",
        "scheduleRule": { "kind": "cron" }
    })
}

#[async_trait]
impl AutomationPort for FakeAutomationPort {
    async fn create(&self, input: &Value, context: &ToolContext) -> Result<Value, CoreError> {
        self.record("create", input, context);
        Ok(automation_json(
            "auto-1",
            input["title"].as_str().unwrap_or("Daily"),
            "active",
        ))
    }

    async fn update(&self, input: &Value, context: &ToolContext) -> Result<Value, CoreError> {
        self.record("update", input, context);
        let id = input["id"].as_str().unwrap_or("auto-1");
        Ok(automation_json(id, "Updated", "active"))
    }

    async fn delete(&self, id: &str, context: &ToolContext) -> Result<bool, CoreError> {
        self.record("delete", &json!({ "id": id }), context);
        Ok(true)
    }

    async fn list(&self, context: &ToolContext) -> Result<Vec<Value>, CoreError> {
        self.record("list", &json!({}), context);
        Ok(vec![automation_json("auto-1", "Daily", "active")])
    }

    async fn pause_self(
        &self,
        id: &str,
        context: &ToolContext,
    ) -> Result<Option<Value>, CoreError> {
        self.record("pause_self", &json!({ "id": id }), context);
        Ok(Some(automation_json(id, "Daily", "paused")))
    }
}

#[derive(Default)]
struct FakeOffPeakPort {
    calls: Mutex<Vec<(String, Value, CapturedContext)>>,
}

impl FakeOffPeakPort {
    fn calls(&self) -> Vec<(String, Value, CapturedContext)> {
        self.calls.lock().unwrap().clone()
    }
}

#[async_trait]
impl OffPeakPort for FakeOffPeakPort {
    async fn create(&self, input: &Value, context: &ToolContext) -> Result<Value, CoreError> {
        self.calls.lock().unwrap().push((
            "create".into(),
            input.clone(),
            CapturedContext::from_context(context),
        ));
        Ok(json!({
            "offPeakTaskId": "offpeak-fake-1",
            "status": "queued",
            "queuePosition": 3,
            "workspaceKey": context.workspace_root.to_string_lossy()
        }))
    }

    async fn list(&self, context: &ToolContext) -> Result<Vec<Value>, CoreError> {
        self.calls.lock().unwrap().push((
            "list".into(),
            json!({}),
            CapturedContext::from_context(context),
        ));
        Ok(vec![
            json!({ "offPeakTaskId": "offpeak-fake-1", "status": "queued" }),
        ])
    }
}

#[derive(Default)]
struct FakePluginDiscoveryPort {
    search_calls: Mutex<Vec<(String, Option<String>)>>,
    suggest_calls: Mutex<Vec<(String, String, bool)>>,
}

#[async_trait]
impl PluginDiscoveryPort for FakePluginDiscoveryPort {
    async fn search(&self, query: &str, cursor: Option<&str>) -> Result<Value, CoreError> {
        self.search_calls
            .lock()
            .unwrap()
            .push((query.to_string(), cursor.map(str::to_string)));
        Ok(json!({
            "plugins": [{
                "pluginId": "plugin-weather",
                "name": "Weather",
                "description": "Weather plugin"
            }],
            "cursor": "next-page",
            "stale": false
        }))
    }

    async fn suggest_install(
        &self,
        plugin_id: &str,
        reason: &str,
        reconsider: bool,
    ) -> Result<Value, CoreError> {
        self.suggest_calls.lock().unwrap().push((
            plugin_id.to_string(),
            reason.to_string(),
            reconsider,
        ));
        Ok(json!({
            "status": "suggested",
            "message": "Install Weather?"
        }))
    }
}

#[derive(Default)]
struct FakeChannelReplyPort {
    calls: Mutex<Vec<(Value, CapturedContext)>>,
}

impl FakeChannelReplyPort {
    fn calls(&self) -> Vec<(Value, CapturedContext)> {
        self.calls.lock().unwrap().clone()
    }
}

#[async_trait]
impl ChannelReplyPort for FakeChannelReplyPort {
    async fn reply(&self, parts: &Value, context: &ToolContext) -> Result<Value, CoreError> {
        self.calls
            .lock()
            .unwrap()
            .push((parts.clone(), CapturedContext::from_context(context)));
        Ok(json!({
            "replyId": "reply-1",
            "status": "sent"
        }))
    }
}

// ---------------------------------------------------------------------------
// G1: overrides attach/expose + fail-closed defaults
// ---------------------------------------------------------------------------

#[tokio::test]
async fn tool_port_overrides_attach_and_expose_to_tool_context() {
    let dir = tempfile::tempdir().unwrap();
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let session_id = "ses-ports-attached";

    let first = anthropic_tool_use_sse(
        &[],
        &[
            AnthropicToolUse::new(
                "toolu_cron_create",
                "CronCreate",
                json!({"cron":"0 9 * * *","prompt":"Do it","title":"Daily"}),
            ),
            AnthropicToolUse::new(
                "toolu_offpeak_create",
                "OffPeakCreate",
                json!({"title":"Nightly","prompt":"Summarize"}),
            ),
            AnthropicToolUse::new(
                "toolu_search_plugins",
                "SearchPlugins",
                json!({"query":"weather"}),
            ),
            AnthropicToolUse::new(
                "toolu_reply_channel",
                "ReplyToChannel",
                json!({"parts":[{"type":"text","text":"hello"}]}),
            ),
        ],
        10,
        5,
    );
    let server = MockServer::spawn(vec![
        sse_response(first),
        sse_response(anthropic_text_sse(&["Ports handled."], 10, 4)),
    ])
    .await;
    let broker = ManualBrokerHarness::allow_all();
    let agent = build_agent_runtime(
        WitcodePaths::with_base_dir(dir.path()),
        Arc::new(witcode_v4::runtime::InMemoryRuntime::with_defaults()),
        static_resolver(&server, session_id),
        broker.broker_trait(),
    );
    let automation = Arc::new(FakeAutomationPort::default());
    let off_peak = Arc::new(FakeOffPeakPort::default());
    let plugin_discovery = Arc::new(FakePluginDiscoveryPort::default());
    let channel_reply = Arc::new(FakeChannelReplyPort::default());
    let overrides = Arc::new(HostToolPortOverrides::new());
    let _ = overrides
        .automation
        .set(Arc::clone(&automation) as Arc<dyn AutomationPort>);
    let _ = overrides
        .off_peak
        .set(Arc::clone(&off_peak) as Arc<dyn OffPeakPort>);
    let _ = overrides
        .plugin_discovery
        .set(Arc::clone(&plugin_discovery) as Arc<dyn PluginDiscoveryPort>);
    let _ = overrides
        .channel_reply
        .set(Arc::clone(&channel_reply) as Arc<dyn ChannelReplyPort>);
    agent.attach_tool_ports(overrides);

    let result = agent
        .run_turn(
            AgentTurnRequest::new(workspace.clone(), session_id, "Use ports")
                .with_model(TEST_PROVIDER, TEST_MODEL),
        )
        .await
        .expect("turn should succeed");
    assert_eq!(result.outcome.result_type, TurnResultType::Success);
    let requests = server.finish().await;
    let results = tool_result_texts(&requests);
    assert_eq!(results.len(), 4, "expected four tool results: {results:?}");
    let joined = results.join("\n---\n");
    assert!(!joined.contains("not configured"), "{joined}");
    assert!(!joined.contains("is unavailable"), "{joined}");
    assert!(joined.contains("auto-1"), "{joined}");
    assert!(joined.contains("offpeak-fake-1"), "{joined}");
    assert!(joined.contains("plugin-weather"), "{joined}");
    assert!(joined.contains("reply-1"), "{joined}");

    let automation_calls = automation.calls();
    assert_eq!(automation_calls.len(), 1);
    assert_eq!(automation_calls[0].0, "create");
    assert_eq!(automation_calls[0].1["title"], json!("Daily"));
    assert_eq!(automation_calls[0].2.session_id, session_id);
    assert_eq!(
        automation_calls[0].2.workspace_root,
        workspace.to_string_lossy()
    );

    let off_peak_calls = off_peak.calls();
    assert_eq!(off_peak_calls.len(), 1);
    assert_eq!(off_peak_calls[0].0, "create");
    assert_eq!(off_peak_calls[0].1["title"], json!("Nightly"));

    let search_calls = plugin_discovery.search_calls.lock().unwrap().clone();
    assert_eq!(search_calls, vec![("weather".to_string(), None)]);
    let reply_calls = channel_reply.calls();
    assert_eq!(reply_calls.len(), 1);
    assert_eq!(reply_calls[0].0, json!([{"type":"text","text":"hello"}]));
    assert_eq!(reply_calls[0].1.session_id, session_id);
}

#[tokio::test]
async fn unconfigured_ports_stay_fail_closed_with_explicit_errors() {
    let dir = tempfile::tempdir().unwrap();
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let session_id = "ses-ports-closed";
    let first = anthropic_tool_use_sse(
        &[],
        &[
            AnthropicToolUse::new(
                "toolu_cron_closed",
                "CronCreate",
                json!({"cron":"0 9 * * *","prompt":"Do it","title":"Daily"}),
            ),
            AnthropicToolUse::new(
                "toolu_offpeak_closed",
                "OffPeakCreate",
                json!({"title":"Nightly","prompt":"Summarize"}),
            ),
            AnthropicToolUse::new(
                "toolu_search_closed",
                "SearchPlugins",
                json!({"query":"weather"}),
            ),
            AnthropicToolUse::new(
                "toolu_reply_closed",
                "ReplyToChannel",
                json!({"parts":[{"type":"text","text":"hello"}]}),
            ),
        ],
        10,
        5,
    );
    let server = MockServer::spawn(vec![
        sse_response(first),
        sse_response(anthropic_text_sse(&["Closed."], 10, 4)),
    ])
    .await;
    let broker = ManualBrokerHarness::allow_all();
    let agent = build_agent_runtime(
        WitcodePaths::with_base_dir(dir.path()),
        Arc::new(witcode_v4::runtime::InMemoryRuntime::with_defaults()),
        static_resolver(&server, session_id),
        broker.broker_trait(),
    );
    let result = agent
        .run_turn(
            AgentTurnRequest::new(workspace.clone(), session_id, "Probe missing ports")
                .with_model(TEST_PROVIDER, TEST_MODEL),
        )
        .await
        .expect("turn completes after tool failures");
    assert_eq!(result.outcome.result_type, TurnResultType::Success);
    let requests = server.finish().await;
    let joined = tool_result_texts(&requests).join("\n---\n");
    assert!(
        joined.contains("AutomationPort is not configured for CronCreate"),
        "{joined}"
    );
    assert!(
        joined.contains("OffPeakPort is not configured for OffPeakCreate"),
        "{joined}"
    );
    assert!(
        joined.contains("Plugin discovery is unavailable in this client."),
        "{joined}"
    );
    assert!(joined.contains("Channel reply is unavailable"), "{joined}");
    assert!(agent.tool_port_overrides().is_none());
}

// ---------------------------------------------------------------------------
// G2: turn runtime fields on ToolContext
// ---------------------------------------------------------------------------

#[tokio::test]
async fn turn_context_runtime_fields() {
    let dir = tempfile::tempdir().unwrap();
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let session_id = "ses-runtime-fields";

    let first = anthropic_tool_use_sse(
        &[],
        &[AnthropicToolUse::new(
            "toolu_offpeak_list_1",
            "OffPeakList",
            json!({}),
        )],
        10,
        5,
    );
    let second = anthropic_tool_use_sse(
        &[],
        &[AnthropicToolUse::new(
            "toolu_offpeak_list_2",
            "OffPeakList",
            json!({}),
        )],
        10,
        5,
    );
    let server = MockServer::spawn(vec![
        sse_response(first),
        sse_response(anthropic_text_sse(&["listed"], 10, 4)),
        sse_response(second),
        sse_response(anthropic_text_sse(&["listed"], 10, 4)),
    ])
    .await;
    let broker = ManualBrokerHarness::allow_all();
    let agent = build_agent_runtime(
        WitcodePaths::with_base_dir(dir.path()),
        Arc::new(witcode_v4::runtime::InMemoryRuntime::with_defaults()),
        static_resolver(&server, session_id),
        broker.broker_trait(),
    );
    let fake = Arc::new(FakeOffPeakPort::default());
    let overrides = Arc::new(HostToolPortOverrides::new());
    let _ = overrides
        .off_peak
        .set(Arc::clone(&fake) as Arc<dyn OffPeakPort>);
    agent.attach_tool_ports(overrides);

    agent
        .run_turn(
            AgentTurnRequest::new(workspace.clone(), session_id, "List idle tasks")
                .with_model(TEST_PROVIDER, TEST_MODEL)
                .with_runtime_scope(RuntimeScope::Subagent)
                .with_automation_id("auto-42")
                .with_off_peak_turn(true),
        )
        .await
        .expect("turn 1");
    agent
        .run_turn(
            AgentTurnRequest::new(workspace.clone(), session_id, "List idle tasks")
                .with_model(TEST_PROVIDER, TEST_MODEL),
        )
        .await
        .expect("turn 2");
    let requests = server.finish().await;
    assert!(tool_result_texts(&requests)
        .join("\n")
        .contains("offpeak-fake-1"));
    assert!(second_turn_tool_results(&requests)
        .join("\n")
        .contains("offpeak-fake-1"));
    let calls = fake.calls();
    assert_eq!(calls.len(), 2);
    let first_ctx = &calls[0].2;
    assert_eq!(first_ctx.runtime_scope, RuntimeScope::Subagent);
    assert_eq!(first_ctx.automation_id.as_deref(), Some("auto-42"));
    assert!(first_ctx.automation_turn);
    assert!(first_ctx.off_peak_turn);
    assert_eq!(first_ctx.session_id, session_id);
    assert_eq!(first_ctx.workspace_root, workspace.to_string_lossy());

    let second_ctx = &calls[1].2;
    assert_eq!(second_ctx.runtime_scope, RuntimeScope::Main);
    assert!(second_ctx.automation_id.is_none());
    assert!(!second_ctx.automation_turn);
    assert!(!second_ctx.off_peak_turn);
}

// ---------------------------------------------------------------------------
// G3: session mode transitions
// ---------------------------------------------------------------------------

#[tokio::test]
async fn session_mode_enter_exit_transitions() {
    let dir = tempfile::tempdir().unwrap();
    let state = Arc::new(HostSessionModeState::new(CollaborationMode::Build));
    let context =
        ToolContext::new(dir.path(), dir.path(), "sess-plan").with_session_mode_port(state.clone());

    // Exit outside plan mode fails with an explicit recoverable state error.
    let error = ExitPlanModeHandler
        .handle(json!({"plan": "1. do it"}), &context)
        .await
        .expect_err("cannot exit outside plan mode");
    match error {
        ToolError::Core(core) => {
            assert_eq!(core.error_type, CoreErrorType::InvalidStateTransition);
            assert!(core.recoverable);
        }
        other => panic!("unexpected {other:?}"),
    }

    let entered = EnterPlanModeHandler
        .handle(json!({}), &context)
        .await
        .unwrap();
    assert_eq!(entered["mode"], json!("plan"));
    assert_eq!(entered["previousMode"], json!("build"));
    assert_eq!(entered["planEnabled"], json!(true));
    assert_eq!(entered["previousPlanEnabled"], json!(false));
    assert_eq!(state.get_mode(), CollaborationMode::Plan);
    assert_eq!(state.is_plan_enabled(), Some(true));
    assert_eq!(state.get_pre_plan_mode(), Some(CollaborationMode::Build));

    let exited = ExitPlanModeHandler
        .handle(json!({"plan": "1. do it"}), &context)
        .await
        .unwrap();
    assert_eq!(exited["approved"], json!(true));
    assert_eq!(exited["mode"], json!("build"));
    assert_eq!(exited["previousMode"], json!("plan"));
    assert_eq!(exited["planEnabled"], json!(false));
    assert_eq!(exited["previousPlanEnabled"], json!(true));
    assert_eq!(state.get_mode(), CollaborationMode::Build);
    assert_eq!(state.is_plan_enabled(), Some(false));
    assert!(state.get_pre_plan_mode().is_none());

    // Per-turn host wiring: Build turn can enter plan mode; Plan turn can exit
    // (approval allowed by the broker).
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let session_id = "ses-plan-turn";
    let first = anthropic_tool_use_sse(
        &[],
        &[AnthropicToolUse::new(
            "toolu_enter_plan",
            "EnterPlanMode",
            json!({}),
        )],
        10,
        5,
    );
    let second = anthropic_tool_use_sse(
        &[],
        &[AnthropicToolUse::new(
            "toolu_exit_plan",
            "ExitPlanMode",
            json!({"plan": "1. implement"}),
        )],
        10,
        5,
    );
    let server = MockServer::spawn(vec![
        sse_response(first),
        sse_response(anthropic_text_sse(&["planned"], 10, 4)),
        sse_response(second),
        sse_response(anthropic_text_sse(&["built"], 10, 4)),
    ])
    .await;
    let broker = ManualBrokerHarness::allow_all();
    let agent = build_agent_runtime(
        WitcodePaths::with_base_dir(dir.path()),
        Arc::new(witcode_v4::runtime::InMemoryRuntime::with_defaults()),
        static_resolver(&server, session_id),
        broker.broker_trait(),
    );
    agent
        .run_turn(
            AgentTurnRequest::new(workspace.clone(), session_id, "Enter plan")
                .with_model(TEST_PROVIDER, TEST_MODEL)
                .with_mode(AgentMode::Build),
        )
        .await
        .expect("enter turn");
    agent
        .run_turn(
            AgentTurnRequest::new(workspace.clone(), session_id, "Exit plan")
                .with_model(TEST_PROVIDER, TEST_MODEL)
                .with_mode(AgentMode::Plan),
        )
        .await
        .expect("exit turn");
    let requests = server.finish().await;
    let first_turn = tool_result_texts(&requests).join("\n---\n");
    assert!(first_turn.contains("\"mode\":\"plan\""), "{first_turn}");
    assert!(
        first_turn.contains("\"previousMode\":\"build\""),
        "{first_turn}"
    );
    let both = second_turn_tool_results(&requests).join("\n---\n");
    assert!(both.contains("\"approved\":true"), "{both}");
    assert!(both.contains("\"previousMode\":\"plan\""), "{both}");
    assert!(both.contains("\"planEnabled\":false"), "{both}");
}

// ---------------------------------------------------------------------------
// G4: OffPeakPort with real OffPeakTaskService + fake server client
// ---------------------------------------------------------------------------

struct FakeOffPeakClient {
    tickets: Mutex<VecDeque<Result<OffPeakTakeTicketResult, ServiceError>>>,
    take_calls: Mutex<Vec<String>>,
}

impl FakeOffPeakClient {
    fn with_ticket() -> Arc<Self> {
        let mut tickets = VecDeque::new();
        tickets.push_back(Ok(OffPeakTakeTicketResult {
            ticket_id: "ticket-1".into(),
            state: OffPeakTicketState::Queued,
            position: Some(2),
            next_poll_after_ms: Some(30_000),
            registered_at: 1_000_000,
        }));
        Arc::new(Self {
            tickets: Mutex::new(tickets),
            take_calls: Mutex::new(Vec::new()),
        })
    }

    fn without_ticket() -> Arc<Self> {
        Arc::new(Self {
            tickets: Mutex::new(VecDeque::new()),
            take_calls: Mutex::new(Vec::new()),
        })
    }
}

impl OffPeakServerClient for FakeOffPeakClient {
    fn get_take_number_availability(
        &self,
    ) -> StaticFuture<ServiceResult<OffPeakTakeNumberAvailability>> {
        Box::pin(async {
            Ok(OffPeakTakeNumberAvailability {
                can_take_number: true,
                next_take_at: None,
            })
        })
    }

    fn take_ticket(&self, task_id: String) -> StaticFuture<ServiceResult<OffPeakTakeTicketResult>> {
        self.take_calls.lock().unwrap().push(task_id);
        let next = self.tickets.lock().unwrap().pop_front();
        Box::pin(async move {
            next.unwrap_or_else(|| Err(invalid_response_error("no ticket scripted")))
        })
    }

    fn batch_status(
        &self,
        _ticket_ids: Vec<String>,
    ) -> StaticFuture<ServiceResult<OffPeakBatchStatusResult>> {
        Box::pin(async {
            Ok(OffPeakBatchStatusResult {
                next_poll_after_ms: None,
                tickets: Vec::new(),
            })
        })
    }

    fn settle(&self, _ticket_id: String) -> StaticFuture<ServiceResult<()>> {
        Box::pin(async { Ok(()) })
    }
}

fn off_peak_service(
    paths: &WitcodePaths,
    client: Arc<dyn OffPeakServerClient>,
) -> Arc<OffPeakTaskService> {
    let now = Arc::new(AtomicI64::new(1_000_000));
    let options = OffPeakTaskServiceOptions::new(paths.tasks_index_db_path(), client)
        .with_now(Arc::new(move || now.load(Ordering::SeqCst)))
        .with_resolve_model_selection(Arc::new(
            |query: OffPeakModelSelectionQuery| -> StaticFuture<
                ServiceResult<Option<ModelSelection>>,
            > {
                Box::pin(async move {
                    Ok(Some(ModelSelection::with_reasoning(
                        "account:zai-offpeak-idle-plan",
                        query.model_id,
                        query.reasoning_level,
                    )))
                })
            },
        ))
        .with_resolve_coding_plan_support(Arc::new(|| {
            Box::pin(async {
                Ok(OffPeakCodingPlanSupport::supported(
                    "zai-personal",
                    "zai",
                    "account:zai-individual-coding-plan",
                ))
            })
        }))
        .with_resolve_telemetry_provider_name(Arc::new(|| {
            Box::pin(async { Ok("open.example.com".to_owned()) })
        }));
    Arc::new(OffPeakTaskService::new(options))
}

#[tokio::test]
async fn off_peak_port_create_list_with_fake_server_client() {
    let dir = tempfile::tempdir().unwrap();
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let session_id = "ses-offpeak-service";
    let paths = WitcodePaths::with_base_dir(dir.path());
    let client = FakeOffPeakClient::with_ticket();
    let service = off_peak_service(&paths, client.clone());

    let first = anthropic_tool_use_sse(
        &[],
        &[AnthropicToolUse::new(
            "toolu_offpeak_create",
            "OffPeakCreate",
            json!({"title":"Nightly","prompt":"Summarize the repo"}),
        )],
        10,
        5,
    );
    let second = anthropic_tool_use_sse(
        &[],
        &[AnthropicToolUse::new(
            "toolu_offpeak_list",
            "OffPeakList",
            json!({}),
        )],
        10,
        5,
    );
    let server = MockServer::spawn(vec![
        sse_response(first),
        sse_response(anthropic_text_sse(&["created"], 10, 4)),
        sse_response(second),
        sse_response(anthropic_text_sse(&["listed"], 10, 4)),
    ])
    .await;
    let broker = ManualBrokerHarness::allow_all();
    let agent = build_agent_runtime(
        paths.clone(),
        Arc::new(witcode_v4::runtime::InMemoryRuntime::with_defaults()),
        static_resolver(&server, session_id),
        broker.broker_trait(),
    );
    agent.attach_off_peak_service(Arc::clone(&service));

    agent
        .run_turn(
            AgentTurnRequest::new(workspace.clone(), session_id, "Create idle task")
                .with_model(TEST_PROVIDER, TEST_MODEL),
        )
        .await
        .expect("create turn");
    agent
        .run_turn(
            AgentTurnRequest::new(workspace.clone(), session_id, "List idle tasks")
                .with_model(TEST_PROVIDER, TEST_MODEL),
        )
        .await
        .expect("list turn");
    let requests = server.finish().await;
    let first_turn = tool_result_texts(&requests).join("\n---\n");
    assert!(
        first_turn.contains("\"offPeakTaskId\":\"offpeak-"),
        "OffPeakCreate must return a real persisted offPeakTaskId: {first_turn}"
    );
    assert!(
        first_turn.contains("#2 in queue"),
        "queuePosition must surface: {first_turn}"
    );
    let second_turn = second_turn_tool_results(&requests).join("\n---\n");
    assert!(second_turn.contains("offpeak-"), "{second_turn}");
    assert_eq!(client.take_calls.lock().unwrap().len(), 1);

    // The task is owned by the request workspace; another workspace's port does
    // not see it.
    let other_port = HostOffPeakPort::new(Arc::clone(&service), "/other/workspace", None);
    let context = ToolContext::new(dir.path(), dir.path(), session_id);
    assert!(other_port.list(&context).await.unwrap().is_empty());

    // Server error (no scripted ticket) maps to an explicit tool failure.
    let failing_client: Arc<dyn OffPeakServerClient> = FakeOffPeakClient::without_ticket();
    let failing_service = off_peak_service(&paths, failing_client);
    let port = HostOffPeakPort::new(failing_service, workspace.to_string_lossy(), None);
    let error = port
        .create(&json!({"title":"Nightly","prompt":"Summarize"}), &context)
        .await
        .expect_err("missing ticket must fail");
    assert_eq!(error.error_type, CoreErrorType::ToolExecutionFailed);
    assert!(
        error.message.contains("Idle-time task was not created"),
        "{}",
        error.message
    );

    // The host payload builder produces the shape the service parser accepts.
    let payload = witcode_host::build_off_peak_create_payload(
        &json!({"title":"Nightly","prompt":"Summarize"}),
        "/ws",
        Some("ws-id"),
        "ses-1",
    )
    .unwrap();
    assert!(OffPeakCreateParams::from_json(&payload).is_ok());
}

// ---------------------------------------------------------------------------
// G5: WebSearch
// ---------------------------------------------------------------------------

#[tokio::test]
async fn web_search_requires_configured_endpoint() {
    // Unconfigured backend fails closed with the explicit configuration error.
    let dir = tempfile::tempdir().unwrap();
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let session_id = "ses-websearch-off";
    let first = anthropic_tool_use_sse(
        &[],
        &[AnthropicToolUse::new(
            "toolu_web_off",
            "WebSearch",
            json!({"query":"rust async"}),
        )],
        10,
        5,
    );
    let server = MockServer::spawn(vec![
        sse_response(first),
        sse_response(anthropic_text_sse(&["No search."], 10, 4)),
    ])
    .await;
    let broker = ManualBrokerHarness::allow_all();
    let agent = build_agent_runtime(
        WitcodePaths::with_base_dir(dir.path()),
        Arc::new(witcode_v4::runtime::InMemoryRuntime::with_defaults()),
        static_resolver(&server, session_id),
        broker.broker_trait(),
    );
    assert!(agent.web_search_backend().is_none());
    agent
        .run_turn(
            AgentTurnRequest::new(workspace.clone(), session_id, "Search")
                .with_model(TEST_PROVIDER, TEST_MODEL),
        )
        .await
        .expect("turn");
    let requests = server.finish().await;
    let joined = tool_result_texts(&requests).join("\n");
    assert!(
        joined.contains(
            "WebSearch is not configured for this runtime: no web search backend was provided"
        ),
        "{joined}"
    );

    // HostOptions endpoint attaches the real HTTP backend and the tool returns
    // normalized search results.
    let dir2 = tempfile::tempdir().unwrap();
    let workspace2 = dir2.path().join("workspace");
    std::fs::create_dir_all(&workspace2).unwrap();
    let session_id2 = "ses-websearch-on";
    let model_server = MockServer::spawn(vec![
        sse_response(anthropic_tool_use_sse(
            &[],
            &[AnthropicToolUse::new(
                "toolu_web_on",
                "WebSearch",
                json!({"query":"rust async"}),
            )],
            10,
            5,
        )),
        sse_response(anthropic_text_sse(&["Found it."], 10, 4)),
    ])
    .await;
    let web_server = MockServer::spawn(vec![json_response(
        200,
        json!({
            "results": [
                { "title": "Rust Async", "url": "https://doc.rust-lang.org/async/" },
                { "title": "Blocked", "url": "https://blocked.example/page" }
            ],
            "summary": "Rust async summary"
        }),
    )])
    .await;
    let paths = WitcodePaths::with_base_dir(dir2.path());
    let services = HostServices::with_options(
        HostOptions::new(paths)
            .with_client_endpoint_origin("http://127.0.0.1:9")
            .with_provider_resolver(static_resolver(&model_server, session_id2))
            .with_web_search_endpoint(web_server.base_url.clone()),
    )
    .expect("host services");
    assert!(services.agent.web_search_backend().is_some());
    let result = services
        .agent
        .run_turn(
            AgentTurnRequest::new(workspace2.clone(), session_id2, "Search the web")
                .with_model(TEST_PROVIDER, TEST_MODEL),
        )
        .await
        .expect("configured host turn");
    assert_eq!(result.outcome.result_type, TurnResultType::Success);
    let requests = model_server.finish().await;
    let joined = tool_result_texts(&requests).join("\n");
    assert!(joined.contains("Rust Async"), "{joined}");
    assert!(
        joined.contains("https://doc.rust-lang.org/async/"),
        "{joined}"
    );
    let web_requests = web_server.finish().await;
    assert_eq!(web_requests.len(), 1);
    assert_eq!(web_requests[0].method, "GET");
    assert!(
        web_requests[0].path.contains("q=rust"),
        "{}",
        web_requests[0].path
    );
}

// ---------------------------------------------------------------------------
// G6: plugin discovery via overrides + subagent scope rejection
// ---------------------------------------------------------------------------

#[tokio::test]
async fn plugin_discovery_search_and_suggest_schema() {
    let dir = tempfile::tempdir().unwrap();
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let session_id = "ses-plugin-discovery";
    let first = anthropic_tool_use_sse(
        &[],
        &[
            AnthropicToolUse::new(
                "toolu_search_plugins",
                "SearchPlugins",
                json!({"query":"weather"}),
            ),
            AnthropicToolUse::new(
                "toolu_suggest_plugin",
                "SuggestPluginInstall",
                json!({"pluginId":"plugin-weather","reason":"Weather lookup needed"}),
            ),
        ],
        10,
        5,
    );
    let second = anthropic_tool_use_sse(
        &[],
        &[
            AnthropicToolUse::new(
                "toolu_search_plugins_sub",
                "SearchPlugins",
                json!({"query":"weather"}),
            ),
            AnthropicToolUse::new(
                "toolu_suggest_plugin_sub",
                "SuggestPluginInstall",
                json!({"pluginId":"plugin-weather","reason":"again"}),
            ),
        ],
        10,
        5,
    );
    let server = MockServer::spawn(vec![
        sse_response(first),
        sse_response(anthropic_text_sse(&["found"], 10, 4)),
        sse_response(second),
        sse_response(anthropic_text_sse(&["rejected"], 10, 4)),
    ])
    .await;
    let broker = ManualBrokerHarness::allow_all();
    let agent = build_agent_runtime(
        WitcodePaths::with_base_dir(dir.path()),
        Arc::new(witcode_v4::runtime::InMemoryRuntime::with_defaults()),
        static_resolver(&server, session_id),
        broker.broker_trait(),
    );
    let fake = Arc::new(FakePluginDiscoveryPort::default());
    let overrides = Arc::new(HostToolPortOverrides::new());
    let _ = overrides
        .plugin_discovery
        .set(Arc::clone(&fake) as Arc<dyn PluginDiscoveryPort>);
    agent.attach_tool_ports(overrides);

    let result = agent
        .run_turn(
            AgentTurnRequest::new(workspace.clone(), session_id, "Find plugins")
                .with_model(TEST_PROVIDER, TEST_MODEL),
        )
        .await
        .expect("turn 1");
    assert_eq!(result.outcome.result_type, TurnResultType::Success);
    assert_eq!(fake.search_calls.lock().unwrap().len(), 1);
    assert_eq!(fake.suggest_calls.lock().unwrap().len(), 1);

    // Subagent scope is rejected by the handler before the port is consulted.
    let result = agent
        .run_turn(
            AgentTurnRequest::new(workspace.clone(), session_id, "Find plugins as subagent")
                .with_model(TEST_PROVIDER, TEST_MODEL)
                .with_runtime_scope(RuntimeScope::Subagent),
        )
        .await
        .expect("turn 2");
    assert_eq!(result.outcome.result_type, TurnResultType::Success);
    assert_eq!(fake.search_calls.lock().unwrap().len(), 1);
    assert_eq!(fake.suggest_calls.lock().unwrap().len(), 1);

    let requests = server.finish().await;
    let turn1 = tool_result_texts(&requests).join("\n");
    assert!(turn1.contains("plugin-weather"), "{turn1}");
    assert!(turn1.contains("\"stale\":false"), "{turn1}");
    assert!(turn1.contains("\"status\":\"suggested\""), "{turn1}");
    assert!(turn1.contains("Install Weather?"), "{turn1}");
    let turn2 = second_turn_tool_results(&requests).join("\n");
    assert!(
        turn2.contains("Plugin discovery is unavailable in this client."),
        "{turn2}"
    );
}

// ---------------------------------------------------------------------------
// G7: ChannelReply host port authorization
// ---------------------------------------------------------------------------

#[tokio::test]
async fn channel_reply_requires_trusted_bot_group_intent() {
    let dir = tempfile::tempdir().unwrap();
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let paths = WitcodePaths::with_base_dir(dir.path());
    let bots = Arc::new(BotsService::new(paths.clone()));
    let parts = json!([{"type":"text","text":"hello channel"}]);
    let context = ToolContext::new(workspace.clone(), workspace.clone(), "sess-reply");
    let workspace_str = workspace.to_string_lossy().to_string();

    // No trusted intent: fail closed with PermissionDenied and never call bots.
    let port = HostChannelReplyPort::new(
        Arc::clone(&bots),
        workspace_str.clone(),
        Some("ws-identity".into()),
        Arc::new(HostSessionStorePort::new("sess-reply")),
    );
    let error = port.reply(&parts, &context).await.expect_err("no intent");
    assert_eq!(error.error_type, CoreErrorType::PermissionDenied);
    assert_eq!(error.message, NO_ADMITTED_CHANNEL_AUTHORIZATION_MESSAGE);
    assert!(error.recoverable);

    // A normal (non-bot-group) turn input also grants no authorization.
    let normal_port = HostChannelReplyPort::new(
        Arc::clone(&bots),
        workspace_str.clone(),
        None,
        Arc::new(HostSessionStorePort::for_turn(
            "sess-reply",
            Some("cmd-normal".into()),
            None,
        )),
    );
    let error = normal_port
        .reply(&parts, &context)
        .await
        .expect_err("normal input");
    assert_eq!(error.error_type, CoreErrorType::PermissionDenied);
    assert_eq!(error.message, NO_ADMITTED_CHANNEL_AUTHORIZATION_MESSAGE);

    // With a trusted bot-group intent the request reaches BotsService required
    // field validation and binding resolution (no active binding means the
    // service rejects it after parsing every request field successfully).
    let source = json!({
        "botId": "bot-1",
        "provider": "feishu",
        "chatId": "chat-1",
        "threadId": "thread-1",
        "authorizationId": "auth-1",
        "messageId": "msg-1",
        "senderId": "sender-1",
        "senderName": "Sender"
    });
    let intent_port = HostChannelReplyPort::new(
        Arc::clone(&bots),
        workspace_str.clone(),
        Some("ws-identity".into()),
        Arc::new(HostSessionStorePort::for_turn(
            "sess-reply",
            Some("cmd-1".into()),
            Some(&source),
        )),
    );
    let mut ctx = ToolContext::new(workspace.clone(), workspace.clone(), "sess-reply");
    ctx.tool_call_id = "call-reply-1".into();
    let error = intent_port
        .reply(&parts, &ctx)
        .await
        .expect_err("bots service rejects missing binding state");
    assert_eq!(error.error_type, CoreErrorType::ToolExecutionFailed);
    assert_ne!(error.message, NO_ADMITTED_CHANNEL_AUTHORIZATION_MESSAGE);
    assert!(
        !error.message.contains("is required"),
        "request fields must be forwarded correctly: {}",
        error.message
    );

    // Reference error from the same BotsService with the expected request shape.
    let expected = bots
        .reply_to_channel(&json!({
            "taskId": "sess-reply",
            "inputId": "cmd-1",
            "toolCallId": "call-reply-1",
            "workspacePath": workspace_str,
            "workspaceIdentity": "ws-identity",
            "authorizationId": "auth-1",
            "parts": parts
        }))
        .await
        .expect_err("no binding");
    assert_eq!(error.message, expected.message);
    assert!(
        error
            .message
            .contains("exactly one active task channel binding"),
        "{}",
        error.message
    );

    // The handler without a port fails closed too.
    let handler_error = ReplyToChannelHandler
        .handle(json!({"parts":[{"type":"text","text":"hi"}]}), &context)
        .await
        .expect_err("no port");
    match handler_error {
        ToolError::Core(core) => {
            assert_eq!(core.error_type, CoreErrorType::ConfigurationError);
            assert_eq!(core.message, "Channel reply is unavailable");
        }
        other => panic!("unexpected {other:?}"),
    }
}

// ---------------------------------------------------------------------------
// G8: AutomationPort cron tools + CronPauseSelf context rules
// ---------------------------------------------------------------------------

#[tokio::test]
async fn automation_port_crud_cron_tools() {
    let dir = tempfile::tempdir().unwrap();
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let session_id = "ses-automation";
    let first = anthropic_tool_use_sse(
        &[],
        &[
            AnthropicToolUse::new(
                "toolu_cron_create",
                "CronCreate",
                json!({"cron":"0 9 * * *","prompt":"Do it","title":"Daily"}),
            ),
            AnthropicToolUse::new(
                "toolu_cron_update",
                "CronUpdate",
                json!({"id":"auto-1","title":"Updated"}),
            ),
            AnthropicToolUse::new("toolu_cron_delete", "CronDelete", json!({"id":"auto-1"})),
            AnthropicToolUse::new("toolu_cron_list", "CronList", json!({})),
            AnthropicToolUse::new("toolu_cron_pause_normal", "CronPauseSelf", json!({})),
        ],
        10,
        5,
    );
    let second = anthropic_tool_use_sse(
        &[],
        &[
            AnthropicToolUse::new("toolu_cron_pause_auto", "CronPauseSelf", json!({})),
            AnthropicToolUse::new(
                "toolu_cron_create_blocked",
                "CronCreate",
                json!({"cron":"0 9 * * *","prompt":"Do it","title":"Blocked"}),
            ),
        ],
        10,
        5,
    );
    let server = MockServer::spawn(vec![
        sse_response(first),
        sse_response(anthropic_text_sse(&["crud done"], 10, 4)),
        sse_response(second),
        sse_response(anthropic_text_sse(&["pause checked"], 10, 4)),
    ])
    .await;
    let broker = ManualBrokerHarness::allow_all();
    let agent = build_agent_runtime(
        WitcodePaths::with_base_dir(dir.path()),
        Arc::new(witcode_v4::runtime::InMemoryRuntime::with_defaults()),
        static_resolver(&server, session_id),
        broker.broker_trait(),
    );
    let fake = Arc::new(FakeAutomationPort::default());
    let overrides = Arc::new(HostToolPortOverrides::new());
    let _ = overrides
        .automation
        .set(Arc::clone(&fake) as Arc<dyn AutomationPort>);
    agent.attach_tool_ports(overrides);

    agent
        .run_turn(
            AgentTurnRequest::new(workspace.clone(), session_id, "Manage crons")
                .with_model(TEST_PROVIDER, TEST_MODEL),
        )
        .await
        .expect("crud turn");
    agent
        .run_turn(
            AgentTurnRequest::new(workspace.clone(), session_id, "Pause self")
                .with_model(TEST_PROVIDER, TEST_MODEL)
                .with_automation_id("auto-1"),
        )
        .await
        .expect("automation turn");
    let requests = server.finish().await;
    let turn1 = tool_result_texts(&requests).join("\n---\n");
    assert!(turn1.contains("Created automation auto-1."), "{turn1}");
    assert!(turn1.contains("Updated automation auto-1."), "{turn1}");
    assert!(turn1.contains("Deleted automation auto-1."), "{turn1}");
    assert!(turn1.contains("\"automations\""), "{turn1}");
    assert!(
        turn1.contains("CronPauseSelf is only available while running a scheduled automation."),
        "{turn1}"
    );

    let turn2 = second_turn_tool_results(&requests).join("\n---\n");
    assert!(turn2.contains("\"paused\":true"), "{turn2}");
    assert!(turn2.contains("Paused automation auto-1"), "{turn2}");
    assert!(
        turn2.contains("CronCreate is not allowed while running a scheduled automation."),
        "{turn2}"
    );

    let calls = fake.calls();
    let ops: Vec<&str> = calls.iter().map(|(op, _, _)| op.as_str()).collect();
    assert_eq!(
        ops,
        vec!["create", "update", "delete", "list", "pause_self"]
    );
    let pause = &calls[4];
    assert_eq!(pause.1["id"], json!("auto-1"));
    assert_eq!(pause.2.automation_id.as_deref(), Some("auto-1"));
    assert!(pause.2.automation_turn);
    assert_eq!(pause.2.session_id, session_id);
}

// ---------------------------------------------------------------------------
// G9: host wiring invariants (bots attached by HostServices; WebSearch stays
// opt-in and unconfigured when no endpoint is provided)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn host_services_attach_default_ports_without_faking_missing_ones() {
    let dir = tempfile::tempdir().unwrap();
    let paths = WitcodePaths::with_base_dir(dir.path());
    let services = HostServices::with_options(
        HostOptions::new(paths).with_client_endpoint_origin("http://127.0.0.1:9"),
    )
    .expect("host services");
    assert!(services.agent.bots_service().is_some());
    assert!(services.agent.web_search_backend().is_none());
}
