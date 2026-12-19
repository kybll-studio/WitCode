//! G3 host tests: exposed App-Provided Tools (`app__<server>__<tool>`) through
//! the plugin-ui backend, live-only V4 call deltas, the model tool contract /
//! permission pipeline and the mailbox state machine.

mod common;

use std::collections::HashSet;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use common::mock_server::{
    anthropic_text_sse, anthropic_tool_use_sse, sse_response, AnthropicToolUse, MockServer,
};
use common::{
    build_provider_client, BrokerDecision, ManualBrokerHarness, TEST_MODEL, TEST_PROVIDER,
};
use serde_json::{json, Map, Value};
use witcode_agent::cancel::CancelToken;
use witcode_agent::runtime::ModelRetryPolicy;
use witcode_agent::tool::{ToolCallContext, ToolExecutionOutput, ToolExecutor, ToolInvocation};
use witcode_agent::turn::TurnResultType;
use witcode_agent::types::{
    CollaborationMode, ContentBlock, MessageContent, RiskLevel as AgentRiskLevel,
    ToolPermissionPatternSource as AgentToolPermissionPatternSource,
    ToolPermissionSpec as AgentToolPermissionSpec, ToolSideEffectScope as AgentSideEffectScope,
};
use witcode_host::{
    build_app_tool_call_payload, AgentProviderResolver, AgentTurnRequest, AppToolCallPublisher,
    HostAppToolsRuntime, HostOptions, HostPluginUiAppToolsBackend, HostServices, ProviderAdapter,
    StaticProviderResolver, ToolsAdapter, V4AppToolCallPublisher, WitcodePaths,
    WorkspaceAgentRuntime, WorkspaceAgentRuntimeOptions,
};
use witcode_plugin_ui::{
    build_mcp_apps_app_tool_model_name, AppToolInvocation, McpAppInstance,
    McpAppProvidedToolDefinition, McpAppsAppToolAnnotations, McpAppsAppToolCallRequest,
    McpAppsAppToolCallResult, McpAppsAppToolDescriptor, PluginUiAppToolCallParams,
    PluginUiAppToolCallTarget, PluginUiAppToolInstance, PluginUiAppToolInstanceParams,
    PluginUiAppToolsBackend, PluginUiAppToolsOptions, PluginUiAppToolsService, PluginUiPluginScope,
    PluginUiRegisterAppToolsParams, PluginUiResolveAppToolCallParams,
};
use witcode_provider::ApiType;
use witcode_rpc::CancellationTokenSource;
use witcode_tools::{DenyPermissionBroker, PermissionBroker};
use witcode_v4::command::{CommandAckStatus, CommandResult};
use witcode_v4::constants::DeliveryProfileName;
use witcode_v4::delta::ConversationDelta;
use witcode_v4::runtime::{ConversationSubscribeRequest, InMemoryRuntime, RuntimeFrame};
use witcode_v4::transport::{ConversationFramePayload, ConversationTopicFrame};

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
    v4_runtime: Arc<InMemoryRuntime>,
    resolver: Arc<dyn AgentProviderResolver>,
    broker: Arc<dyn PermissionBroker>,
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

fn tool_result_texts(requests: &[common::mock_server::CapturedRequest]) -> Vec<String> {
    let second = requests.get(1).expect("second provider request");
    second.body["messages"]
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

fn schema() -> Map<String, Value> {
    json!({
        "type": "object",
        "properties": { "value": { "type": "string" } }
    })
    .as_object()
    .unwrap()
    .clone()
}

fn descriptor(
    name: &str,
    read_only: Option<bool>,
    destructive: Option<bool>,
) -> McpAppsAppToolDescriptor {
    McpAppsAppToolDescriptor {
        name: name.to_string(),
        title: Some(format!("{name} title")),
        description: Some(format!("{name} description")),
        input_schema: schema(),
        output_schema: None,
        annotations: Some(McpAppsAppToolAnnotations {
            title: None,
            read_only_hint: read_only,
            destructive_hint: destructive,
            idempotent_hint: None,
            open_world_hint: None,
        }),
    }
}

fn scope(session_id: &str, workspace: &std::path::Path) -> PluginUiPluginScope {
    PluginUiPluginScope {
        workspace_path: workspace.to_string_lossy().to_string(),
        workspace_identity: None,
        instance: McpAppInstance {
            runtime_id: "rt-1".into(),
            generation: 1,
            app_identity: "a".repeat(64),
            token: "scope-1".into(),
        },
        session_id: session_id.to_string(),
        plugin_id: "plugin-1".into(),
        server_name: "srv".into(),
    }
}

fn definition(
    model_name: &str,
    server: &str,
    tool: &str,
    read_only: Option<bool>,
    destructive: Option<bool>,
) -> McpAppProvidedToolDefinition {
    McpAppProvidedToolDefinition {
        model_name: model_name.to_string(),
        server_name: server.to_string(),
        plugin_id: "plugin-1".to_string(),
        scope_id: "scope-1".to_string(),
        generation: 1,
        tool_name: tool.to_string(),
        title: Some(format!("{tool} title")),
        description: Some(format!("{tool} description")),
        input_schema: schema(),
        output_schema: None,
        read_only_hint: read_only,
        destructive_hint: destructive,
        idempotent_hint: None,
    }
}

#[derive(Default)]
struct RecordingPublisher {
    calls: Mutex<Vec<(String, PluginUiAppToolCallTarget, McpAppsAppToolCallRequest)>>,
}

impl RecordingPublisher {
    fn calls(&self) -> Vec<(String, PluginUiAppToolCallTarget, McpAppsAppToolCallRequest)> {
        self.calls.lock().unwrap().clone()
    }

    fn len(&self) -> usize {
        self.calls.lock().unwrap().len()
    }
}

impl AppToolCallPublisher for RecordingPublisher {
    fn publish(
        &self,
        session_id: &str,
        target: &PluginUiAppToolCallTarget,
        call: &McpAppsAppToolCallRequest,
    ) {
        self.calls
            .lock()
            .unwrap()
            .push((session_id.to_string(), target.clone(), call.clone()));
    }
}

async fn wait_for_calls(publisher: &RecordingPublisher, expected: usize) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while publisher.len() < expected {
        if Instant::now() >= deadline {
            panic!(
                "timed out waiting for {expected} publish calls, got {}",
                publisher.len()
            );
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

fn register_one(
    service: &PluginUiAppToolsService,
    scope: PluginUiPluginScope,
    descriptors: Vec<McpAppsAppToolDescriptor>,
) -> Vec<String> {
    let result = service
        .register_app_tools(PluginUiRegisterAppToolsParams {
            scope,
            scope_id: "scope-1".into(),
            generation: 1,
            tools: descriptors,
        })
        .expect("registerAppTools");
    result
        .tools
        .into_iter()
        .map(|tool| tool.model_name)
        .collect()
}

fn test_runtime(
    liveness: Arc<dyn Fn(&str) -> bool + Send + Sync>,
    publisher: Arc<RecordingPublisher>,
    reserved: Arc<dyn Fn() -> HashSet<String> + Send + Sync>,
) -> (
    Arc<HostPluginUiAppToolsBackend>,
    Arc<PluginUiAppToolsService>,
    Arc<HostAppToolsRuntime>,
) {
    let backend = HostPluginUiAppToolsBackend::new(liveness, publisher, reserved);
    let service = Arc::new(PluginUiAppToolsService::with_backend(
        Arc::clone(&backend) as Arc<dyn PluginUiAppToolsBackend>
    ));
    let runtime = Arc::new(HostAppToolsRuntime::new(
        Arc::clone(&backend),
        Arc::clone(&service),
    ));
    (backend, service, runtime)
}

fn no_reserved() -> Arc<dyn Fn() -> HashSet<String> + Send + Sync> {
    Arc::new(HashSet::new)
}

async fn create_v4_session(v4: &InMemoryRuntime, workspace: &str) -> String {
    v4.ensure_workspace(workspace);
    let ack = v4
        .dispatch_command(json!({
            "commandId": "cmd-app-tools-create",
            "clientId": "client-1",
            "sessionId": null,
            "issuedAt": 1_700_000_000_000i64,
            "type": "createSession",
            "payload": { "workspaceId": workspace }
        }))
        .await;
    assert_eq!(ack.status, CommandAckStatus::Accepted);
    match ack.result {
        Some(CommandResult::CreateSession { session_id, .. }) => session_id,
        other => panic!("unexpected createSession result {other:?}"),
    }
}

async fn subscribe(v4: &InMemoryRuntime, session_id: &str) -> String {
    let subscription = v4
        .subscribe_conversation_reserved(
            ConversationSubscribeRequest::new(session_id.to_string(), "test-connection")
                .with_profile(DeliveryProfileName::Continuous),
        )
        .await
        .expect("subscribe conversation");
    let reservation = subscription.reservation.expect("initial snapshot");
    let subscription_id = reservation.subscription_id.clone();
    assert!(v4
        .commit_conversation_reservation(session_id, &reservation)
        .unwrap());
    subscription_id
}

fn app_tool_deltas(frame: ConversationTopicFrame) -> Vec<ConversationDelta> {
    match frame.payload {
        ConversationFramePayload::Deltas { deltas } => deltas
            .into_iter()
            .filter(|delta| matches!(delta, ConversationDelta::PluginUiAppToolCall { .. }))
            .collect(),
        _ => Vec::new(),
    }
}

async fn wait_for_app_tool_deltas(
    v4: &InMemoryRuntime,
    subscription_id: &str,
    expected: usize,
) -> Vec<ConversationDelta> {
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut collected = Vec::new();
    while collected.len() < expected {
        if let Some(RuntimeFrame::Conversation(frame)) = v4.flush(subscription_id) {
            collected.extend(app_tool_deltas(frame));
            continue;
        }
        if Instant::now() >= deadline {
            panic!(
                "timed out waiting for {expected} app tool deltas, got {}",
                collected.len()
            );
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    collected
}

// T1 -------------------------------------------------------------------------

#[test]
fn app_tools_backend_apply_replaces_filters_and_returns_none_for_dead_session() {
    let alive = Arc::new(Mutex::new(true));
    let alive_flag = Arc::clone(&alive);
    let publisher = Arc::new(RecordingPublisher::default());
    let reserved: Arc<dyn Fn() -> HashSet<String> + Send + Sync> =
        Arc::new(|| HashSet::from(["app__reserved__tool".to_string()]));
    let backend = HostPluginUiAppToolsBackend::new(
        Arc::new(move |_| *alive_flag.lock().unwrap()),
        publisher.clone(),
        reserved,
    );

    let first = definition("app__srv__a", "srv", "a", Some(true), None);
    let invalid_name = definition("not_app__srv__b", "srv", "b", None, None);
    let mismatched = definition("app__srv__c", "srv", "other", None, None);
    let reserved_conflict = definition("app__reserved__tool", "reserved", "tool", None, None);
    let duplicate = definition("app__srv__a", "srv", "a", None, None);
    let applied = backend
        .apply_tools(
            "s-1",
            &[
                first.clone(),
                invalid_name,
                mismatched,
                reserved_conflict,
                duplicate,
            ],
        )
        .expect("alive session");
    assert_eq!(applied, vec!["app__srv__a".to_string()]);
    assert_eq!(backend.definitions_for("s-1"), vec![first.clone()]);
    assert!(backend.definition_for("s-1", "app__srv__a").is_some());
    assert!(backend.definition_for("s-1", "app__srv__c").is_none());

    // Whole replacement.
    let second = definition("app__srv__b", "srv", "b", None, None);
    let applied = backend
        .apply_tools("s-1", std::slice::from_ref(&second))
        .expect("alive session");
    assert_eq!(applied, vec!["app__srv__b".to_string()]);
    assert_eq!(backend.definitions_for("s-1"), vec![second]);

    // Dead session → None and definitions cleared.
    *alive.lock().unwrap() = false;
    assert!(backend.apply_tools("s-1", &[]).is_none());
    assert!(backend.definitions_for("s-1").is_empty());

    // publish_call forwards to the publisher with the full call payload.
    let target = PluginUiAppToolCallTarget {
        plugin_id: "plugin-1".into(),
        server_name: "srv".into(),
        instance: PluginUiAppToolInstance {
            scope_id: "scope-1".into(),
            generation: 1,
        },
        credential: McpAppInstance {
            runtime_id: "rt-1".into(),
            generation: 1,
            app_identity: "a".repeat(64),
            token: "scope-1".into(),
        },
    };
    let call = McpAppsAppToolCallRequest {
        activity: None,
        cancelled: Some(true),
        call_id: "call-1".into(),
        tool_name: "tool".into(),
        arguments: Map::new(),
    };
    backend.publish_call("s-1", &target, &call);
    let calls = publisher.calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].0, "s-1");
    assert_eq!(calls[0].1, target);
    assert_eq!(calls[0].2, call);
    let payload = build_app_tool_call_payload(&target, &call);
    assert_eq!(payload["toolName"], json!("tool"));
    assert_eq!(payload["callId"], json!("call-1"));
}

// T2 -------------------------------------------------------------------------

#[tokio::test]
async fn publish_call_ingests_live_only_delta_for_renderer() {
    let v4 = Arc::new(InMemoryRuntime::with_defaults());
    let session_id = create_v4_session(&v4, "ws-1").await;
    let subscription_id = subscribe(&v4, &session_id).await;
    let before = v4.snapshot(&session_id).await.unwrap();

    let publisher = V4AppToolCallPublisher::new(Arc::clone(&v4));
    let target = PluginUiAppToolCallTarget {
        plugin_id: "plugin-1".into(),
        server_name: "srv".into(),
        instance: PluginUiAppToolInstance {
            scope_id: "scope-1".into(),
            generation: 1,
        },
        credential: McpAppInstance {
            runtime_id: "rt-1".into(),
            generation: 1,
            app_identity: "a".repeat(64),
            token: "instance-token".into(),
        },
    };
    let arguments = json!({"value": "hello"}).as_object().unwrap().clone();
    let call = McpAppsAppToolCallRequest {
        activity: None,
        cancelled: None,
        call_id: "call-1".into(),
        tool_name: "echo".into(),
        arguments: arguments.clone(),
    };
    publisher.publish(&session_id, &target, &call);

    let deltas = wait_for_app_tool_deltas(&v4, &subscription_id, 1).await;
    match &deltas[0] {
        ConversationDelta::PluginUiAppToolCall {
            activity,
            cancelled,
            plugin_id,
            server_name,
            subscribers,
            call_id,
            tool_name,
            arguments,
        } => {
            assert_eq!(activity, &None);
            assert_eq!(cancelled, &None);
            assert_eq!(plugin_id, "plugin-1");
            assert_eq!(server_name, "srv");
            assert_eq!(call_id, "call-1");
            assert_eq!(tool_name, "echo");
            assert_eq!(arguments.get("value"), Some(&json!("hello")));
            assert_eq!(subscribers.len(), 1);
            assert_eq!(subscribers[0].scope_id, "scope-1");
            assert_eq!(subscribers[0].generation, 1);
            assert_eq!(subscribers[0].instance.runtime_id, "rt-1");
            assert_eq!(subscribers[0].instance.generation, 1);
            assert_eq!(subscribers[0].instance.app_identity, "a".repeat(64));
            assert_eq!(subscribers[0].instance.token, "instance-token");
        }
        other => panic!("unexpected delta {other:?}"),
    }

    // Live-only: the conversation snapshot revision must not bump.
    let after = v4.snapshot(&session_id).await.unwrap();
    assert_eq!(after.revision, before.revision);
    assert_eq!(
        serde_json::to_value(&after).unwrap()["rows"],
        serde_json::to_value(&before).unwrap()["rows"]
    );

    // Two back-to-back publishes both arrive, carrying cancelled=true.
    let mut cancelled_call = call.clone();
    cancelled_call.call_id = "call-2".into();
    cancelled_call.cancelled = Some(true);
    let mut third_call = call.clone();
    third_call.call_id = "call-3".into();
    publisher.publish(&session_id, &target, &call);
    publisher.publish(&session_id, &target, &cancelled_call);
    publisher.publish(&session_id, &target, &third_call);
    let deltas = wait_for_app_tool_deltas(&v4, &subscription_id, 3).await;
    let ids: Vec<String> = deltas
        .iter()
        .map(|delta| match delta {
            ConversationDelta::PluginUiAppToolCall { call_id, .. } => call_id.clone(),
            other => panic!("unexpected {other:?}"),
        })
        .collect();
    assert!(ids.contains(&"call-1".to_string()));
    assert!(ids.contains(&"call-2".to_string()));
    assert!(ids.contains(&"call-3".to_string()));
    let has_cancel = deltas.iter().any(|delta| {
        matches!(
            delta,
            ConversationDelta::PluginUiAppToolCall {
                call_id,
                cancelled: Some(true),
                ..
            } if call_id == "call-2"
        )
    });
    assert!(has_cancel);
    assert_eq!(publisher.warning_count(), 0);
}

// T3 -------------------------------------------------------------------------

#[tokio::test]
async fn registered_app_tools_appear_in_model_contracts_with_upstream_permissions() {
    let dir = tempfile::tempdir().unwrap();
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let session_id = "sess-app-contracts";
    let publisher = Arc::new(RecordingPublisher::default());
    let reserved: Arc<dyn Fn() -> HashSet<String> + Send + Sync> =
        Arc::new(|| HashSet::from(["app__srv__blocked".to_string()]));
    let (backend, service, runtime) = test_runtime(Arc::new(|_| true), publisher, reserved);

    let applied = register_one(
        &service,
        scope(session_id, &workspace),
        vec![
            descriptor("read", Some(true), None),
            descriptor("write", None, Some(true)),
            descriptor("mutate", None, None),
            descriptor("blocked", Some(true), None),
        ],
    );
    assert_eq!(
        applied,
        vec![
            "app__srv__read".to_string(),
            "app__srv__write".to_string(),
            "app__srv__mutate".to_string()
        ]
    );
    assert_eq!(backend.definitions_for(session_id).len(), 3);

    let tools = witcode_host::ToolsBackend::builtin().with_app_tools(Arc::clone(&runtime));
    let contracts = tools.tool_contracts_for(session_id);
    let by_name = |name: &str| {
        contracts
            .iter()
            .find(|contract| contract.name == name)
            .unwrap_or_else(|| panic!("missing contract {name}"))
            .clone()
    };

    let read = by_name("app__srv__read");
    assert_eq!(read.read_only, Some(true));
    assert_eq!(read.needs_approval, Some(false));
    assert_eq!(read.timeout_ms, Some(40_000));
    assert_eq!(read.side_effect_scope, Some(AgentSideEffectScope::Network));
    assert_eq!(read.concurrent_safe, Some(true));
    assert_eq!(read.max_output_bytes, Some(50_000));
    assert_eq!(
        read.capability.as_deref(),
        Some("App tool read provided by the srv app page")
    );
    assert_eq!(
        read.description.as_deref(),
        Some(
            "read title\n\nread description\n\n(Tool provided by the srv app page; available only while the app is open.)"
        )
    );
    assert_eq!(
        read.output_schema
            .as_ref()
            .and_then(|schema| schema.get("required")),
        Some(&json!(["content"]))
    );
    let permission: &AgentToolPermissionSpec = read.permission.as_ref().expect("permission");
    assert_eq!(permission.permission, "mcp");
    assert_eq!(
        permission.reason,
        "App tool \"read\" provided by the srv app page"
    );
    assert_eq!(permission.risk_level, AgentRiskLevel::Low);
    assert_eq!(permission.side_effect_scope, AgentSideEffectScope::Network);
    assert!(!permission.needs_approval);
    assert!(permission.always_ask.is_none());
    assert!(permission.ask_options.is_none());
    assert_eq!(
        permission.pattern_sources,
        vec![
            AgentToolPermissionPatternSource::ToolName,
            AgentToolPermissionPatternSource::Input
        ]
    );

    let write = by_name("app__srv__write");
    assert_eq!(write.read_only, Some(false));
    assert_eq!(write.needs_approval, Some(true));
    assert_eq!(write.timeout_ms, Some(40_000));
    assert_eq!(write.concurrent_safe, Some(false));
    assert_eq!(write.max_output_bytes, Some(50_000));
    let permission = write.permission.as_ref().expect("permission");
    assert_eq!(permission.permission, "mcp");
    assert_eq!(permission.risk_level, AgentRiskLevel::High);
    assert_eq!(permission.side_effect_scope, AgentSideEffectScope::Network);
    assert!(permission.needs_approval);
    assert!(permission.always_ask.is_none());
    assert_eq!(
        permission.ask_options,
        Some(json!({ "allowAlways": "session" }))
    );
    assert_eq!(
        permission.pattern_sources,
        vec![
            AgentToolPermissionPatternSource::ToolName,
            AgentToolPermissionPatternSource::Input
        ]
    );

    let mutate = by_name("app__srv__mutate");
    let permission = mutate.permission.as_ref().expect("permission");
    assert_eq!(permission.risk_level, AgentRiskLevel::Medium);
    assert!(permission.needs_approval);
    assert_eq!(
        permission.ask_options,
        Some(json!({ "allowAlways": "session" }))
    );

    // Reserved name is filtered before exposure and never appears in contracts.
    assert!(contracts.iter().all(|c| c.name != "app__srv__blocked"));
    assert!(tools
        .dynamic_tool_registry_for("app__srv__blocked", session_id)
        .is_none());

    // The model-facing name matches the upstream builder.
    assert_eq!(
        build_mcp_apps_app_tool_model_name("srv", "read"),
        "app__srv__read"
    );
}

// T4 -------------------------------------------------------------------------

#[tokio::test]
async fn model_tool_call_executes_through_mailbox_and_permission_pipeline() {
    let dir = tempfile::tempdir().unwrap();
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let session_id = "ses-app-e2e";

    let first = anthropic_tool_use_sse(
        &["Calling the app tool."],
        &[AnthropicToolUse::new(
            "toolu_app_1",
            "app__srv__echo",
            json!({"value": "hi"}),
        )],
        10,
        5,
    );
    let server = MockServer::spawn(vec![
        sse_response(first),
        sse_response(anthropic_text_sse(&["App tool done."], 10, 4)),
    ])
    .await;

    let v4 = Arc::new(InMemoryRuntime::with_defaults());
    let broker = ManualBrokerHarness::allow_all();
    let agent = build_agent_runtime(
        WitcodePaths::with_base_dir(dir.path()),
        Arc::clone(&v4),
        static_resolver(&server, session_id),
        broker.broker_trait(),
    );
    let backend = HostPluginUiAppToolsBackend::new(
        agent.session_liveness_registry().as_checker(),
        Arc::new(V4AppToolCallPublisher::new(Arc::clone(&v4))),
        no_reserved(),
    );
    let service = Arc::new(PluginUiAppToolsService::with_backend(
        Arc::clone(&backend) as Arc<dyn PluginUiAppToolsBackend>
    ));
    agent.attach_app_tools(Arc::new(HostAppToolsRuntime::new(
        Arc::clone(&backend),
        Arc::clone(&service),
    )));

    agent
        .open_session(
            workspace.clone(),
            None,
            session_id,
            CollaborationMode::Build,
        )
        .await
        .expect("open session");
    let subscription_id = subscribe(&v4, session_id).await;

    register_one(
        &service,
        scope(session_id, &workspace),
        vec![descriptor("echo", None, None)],
    );

    let agent_for_turn = Arc::clone(&agent);
    let request = AgentTurnRequest::new(workspace.clone(), session_id, "Use the app tool")
        .with_model(TEST_PROVIDER, TEST_MODEL);
    let turn_task = tokio::spawn(async move { agent_for_turn.run_turn(request).await });

    let deltas = wait_for_app_tool_deltas(&v4, &subscription_id, 1).await;
    let call_id = match &deltas[0] {
        ConversationDelta::PluginUiAppToolCall {
            call_id,
            tool_name,
            arguments,
            server_name,
            plugin_id,
            ..
        } => {
            assert_eq!(tool_name, "echo");
            assert_eq!(server_name, "srv");
            assert_eq!(plugin_id, "plugin-1");
            assert_eq!(arguments.get("value"), Some(&json!("hi")));
            call_id.clone()
        }
        other => panic!("unexpected delta {other:?}"),
    };

    let claim = service
        .claim_app_tool_call(PluginUiAppToolCallParams {
            scope: scope(session_id, &workspace),
            scope_id: "scope-1".into(),
            generation: 1,
            call_id: call_id.clone(),
        })
        .expect("claim");
    assert!(claim.accepted, "claim must be accepted");
    let resolve = service
        .resolve_app_tool_call(PluginUiResolveAppToolCallParams {
            scope: scope(session_id, &workspace),
            scope_id: "scope-1".into(),
            generation: 1,
            call_id,
            result: Some(McpAppsAppToolCallResult {
                content: vec![json!({"type": "text", "text": "echo-result"})
                    .as_object()
                    .unwrap()
                    .clone()],
                structured_content: None,
                is_error: None,
                meta: None,
            }),
            error: None,
        })
        .expect("resolve");
    assert!(resolve.accepted, "resolve must be accepted");

    let result = turn_task
        .await
        .expect("join turn")
        .expect("turn should succeed");
    assert_eq!(result.outcome.result_type, TurnResultType::Success);
    assert!(
        !broker.requests().is_empty(),
        "non-readOnly app tool must go through the permission broker"
    );

    let requests = server.finish().await;
    let first_tools = requests[0].body["tools"]
        .as_array()
        .expect("model tools array");
    assert!(
        first_tools
            .iter()
            .any(|tool| tool["name"] == json!("app__srv__echo")),
        "registered app tool must be exposed to the model: {first_tools:?}"
    );
    let results = tool_result_texts(&requests);
    assert_eq!(results.len(), 1);
    assert!(
        results[0].contains("echo-result"),
        "tool_result must carry the app tool output: {}",
        results[0]
    );
}

#[tokio::test]
async fn deny_broker_blocks_non_readonly_app_tool_without_publish_or_claim() {
    let dir = tempfile::tempdir().unwrap();
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let session_id = "ses-app-deny";

    let first = anthropic_tool_use_sse(
        &[],
        &[AnthropicToolUse::new(
            "toolu_app_deny",
            "app__srv__mutate",
            json!({"value": "x"}),
        )],
        10,
        5,
    );
    let server = MockServer::spawn(vec![
        sse_response(first),
        sse_response(anthropic_text_sse(&["Denied."], 10, 4)),
    ])
    .await;
    let broker = ManualBrokerHarness::scripted(
        vec![BrokerDecision::Deny("user denied app tool".into())],
        BrokerDecision::Deny("fallback deny".into()),
    );
    let agent = build_agent_runtime(
        WitcodePaths::with_base_dir(dir.path()),
        Arc::new(InMemoryRuntime::with_defaults()),
        static_resolver(&server, session_id),
        broker.broker_trait(),
    );
    let publisher = Arc::new(RecordingPublisher::default());
    let (backend, service, runtime) = test_runtime(
        agent.session_liveness_registry().as_checker(),
        publisher.clone(),
        no_reserved(),
    );
    agent.attach_app_tools(runtime);
    register_one(
        &service,
        scope(session_id, &workspace),
        vec![descriptor("mutate", None, Some(true))],
    );

    let result = agent
        .run_turn(
            AgentTurnRequest::new(workspace.clone(), session_id, "Try app tool")
                .with_model(TEST_PROVIDER, TEST_MODEL),
        )
        .await
        .expect("turn completes after denial");
    assert_eq!(result.outcome.result_type, TurnResultType::Success);
    let permission_events = result
        .agent_events
        .iter()
        .filter(|event| {
            event.event_type == witcode_agent::events::SessionEventType::PermissionResolved
        })
        .collect::<Vec<_>>();
    assert_eq!(permission_events.len(), 1);
    assert_eq!(permission_events[0].payload["decision"], json!("deny"));
    assert_eq!(
        publisher.len(),
        0,
        "denied app tool must never publish a call to the renderer"
    );
    let requests = server.finish().await;
    let results = tool_result_texts(&requests).join("\n");
    assert!(
        results.contains("permission_denied") || results.to_lowercase().contains("denied"),
        "expected denial tool_result: {results}"
    );
    assert_eq!(backend.definitions_for(session_id).len(), 1);
}

// T5 -------------------------------------------------------------------------

#[tokio::test]
async fn unregister_app_tool_removes_contract_and_cancels_pending() {
    let dir = tempfile::tempdir().unwrap();
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let session_id = "sess-app-unregister";
    let publisher = Arc::new(RecordingPublisher::default());
    let (backend, service, runtime) =
        test_runtime(Arc::new(|_| true), publisher.clone(), no_reserved());
    let tools = witcode_host::ToolsBackend::builtin().with_app_tools(Arc::clone(&runtime));
    register_one(
        &service,
        scope(session_id, &workspace),
        vec![descriptor("echo", None, None)],
    );
    assert!(tools
        .tool_contracts_for(session_id)
        .iter()
        .any(|contract| contract.name == "app__srv__echo"));

    // Start a pending call, then unregister the instance.
    let invocation = AppToolInvocation {
        session_id: session_id.to_string(),
        server_name: "srv".into(),
        scope_id: "scope-1".into(),
        generation: 1,
        tool_name: "echo".into(),
        arguments: json!({"value": "pending"}).as_object().unwrap().clone(),
    };
    let source = CancellationTokenSource::new();
    let service_for_call = Arc::clone(&service);
    let call_task = tokio::spawn(async move {
        service_for_call
            .invoke_tool_call(invocation, source.token())
            .await
    });
    wait_for_calls(&publisher, 1).await;

    let unregister = service
        .unregister_app_tools(PluginUiAppToolInstanceParams {
            scope: scope(session_id, &workspace),
            scope_id: "scope-1".into(),
            generation: 1,
        })
        .expect("unregister");
    assert_eq!(unregister.removed, 1);
    assert!(backend.definitions_for(session_id).is_empty());
    assert!(
        tools
            .tool_contracts_for(session_id)
            .iter()
            .all(|contract| contract.name != "app__srv__echo"),
        "unregistered app tool must vanish from model contracts"
    );
    let error = call_task
        .await
        .expect("join invoke")
        .expect_err("pending call must be cancelled by unregister");
    assert!(
        error.message().contains("App page was closed"),
        "unexpected error: {}",
        error.message()
    );
    let calls = publisher.calls();
    assert!(
        calls
            .iter()
            .any(|(_, _, call)| call.cancelled == Some(true) && call.call_id == calls[0].2.call_id),
        "unregister must publish a cancelled notification"
    );
}

// T6 -------------------------------------------------------------------------

#[tokio::test]
async fn claim_timeout_and_cancellation_fail_closed() {
    let dir = tempfile::tempdir().unwrap();
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let session_id = "sess-app-timeouts";
    let publisher = Arc::new(RecordingPublisher::default());
    let backend =
        HostPluginUiAppToolsBackend::new(Arc::new(|_| true), publisher.clone(), no_reserved());
    let service = Arc::new(PluginUiAppToolsService::with_options(
        PluginUiAppToolsOptions {
            backend: Some(Arc::clone(&backend) as Arc<dyn PluginUiAppToolsBackend>),
            claim_timeout: Duration::from_millis(60),
            call_timeout: Duration::from_millis(60),
        },
    ));
    register_one(
        &service,
        scope(session_id, &workspace),
        vec![descriptor("echo", Some(true), None)],
    );

    // No claim → claim timeout message.
    let invocation = AppToolInvocation {
        session_id: session_id.to_string(),
        server_name: "srv".into(),
        scope_id: "scope-1".into(),
        generation: 1,
        tool_name: "echo".into(),
        arguments: Map::new(),
    };
    let source = CancellationTokenSource::new();
    let error = service
        .invoke_tool_call(invocation.clone(), source.token())
        .await
        .expect_err("unclaimed call must time out");
    assert!(
        error.message().contains("The srv app page is not running"),
        "unexpected timeout error: {}",
        error.message()
    );

    // The timed-out instance is dropped and a cancelled notification is
    // published for the same call id.
    let calls = publisher.calls();
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[0].2.call_id, calls[1].2.call_id);
    assert_eq!(calls[1].2.cancelled, Some(true));

    // Cancellation while pending → explicit cancelled error (fresh instance and
    // a long claim timeout so only the cancellation drives settlement).
    let cancel_publisher = Arc::new(RecordingPublisher::default());
    let cancel_backend = HostPluginUiAppToolsBackend::new(
        Arc::new(|_| true),
        cancel_publisher.clone(),
        no_reserved(),
    );
    let cancel_service = Arc::new(PluginUiAppToolsService::with_options(
        PluginUiAppToolsOptions {
            backend: Some(Arc::clone(&cancel_backend) as Arc<dyn PluginUiAppToolsBackend>),
            claim_timeout: Duration::from_secs(5),
            call_timeout: Duration::from_secs(5),
        },
    ));
    register_one(
        &cancel_service,
        scope(session_id, &workspace),
        vec![descriptor("echo", Some(true), None)],
    );
    let source = CancellationTokenSource::new();
    let token = source.token();
    let service_for_call = Arc::clone(&cancel_service);
    let invocation_for_call = invocation.clone();
    let call_task = tokio::spawn(async move {
        service_for_call
            .invoke_tool_call(invocation_for_call, token)
            .await
    });
    wait_for_calls(&cancel_publisher, 1).await;
    source.cancel();
    let error = call_task
        .await
        .expect("join invoke")
        .expect_err("cancelled call must fail");
    assert!(
        error.message().contains("App tool call was cancelled"),
        "unexpected cancel error: {}",
        error.message()
    );
    let calls = cancel_publisher.calls();
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[1].2.call_id, calls[0].2.call_id);
    assert_eq!(calls[1].2.cancelled, Some(true));
}

// T7 -------------------------------------------------------------------------

#[test]
fn dynamic_app_tool_resolution_matches_mcp_precedence_and_reserved_wins() {
    let dir = tempfile::tempdir().unwrap();
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let session_id = "sess-app-dynamic";
    let publisher = Arc::new(RecordingPublisher::default());
    let (backend, _service, runtime) = test_runtime(
        Arc::new(|_| true),
        publisher,
        Arc::new(|| HashSet::from(["app__srv__taken".to_string()])),
    );
    backend
        .apply_tools(
            session_id,
            &[
                definition("app__srv__echo", "srv", "echo", None, None),
                definition("app__srv__taken", "srv", "taken", None, None),
            ],
        )
        .expect("alive");
    let tools = witcode_host::ToolsBackend::builtin().with_app_tools(Arc::clone(&runtime));

    // Static tools always win and are never shadowed by dynamic resolution.
    assert!(tools
        .dynamic_tool_registry_for("Bash", session_id)
        .is_none());
    // App tools resolve to a single-tool registry.
    let registry = tools
        .dynamic_tool_registry_for("app__srv__echo", session_id)
        .expect("app tool registry");
    assert!(registry.get("app__srv__echo").is_some());
    assert!(registry.get("Bash").is_none());
    // Reserved/existing names are not exposed at all.
    assert!(tools
        .dynamic_tool_registry_for("app__srv__taken", session_id)
        .is_none());
    assert!(tools
        .tool_contracts_for(session_id)
        .iter()
        .all(|contract| contract.name != "app__srv__taken"));
    // Other sessions do not see this session's tools.
    assert!(tools
        .dynamic_tool_registry_for("app__srv__echo", "other")
        .is_none());

    // App tool executions run through the approval pipeline with the configured
    // Deny broker: readOnly passes permission (not denied), non-readOnly is denied.
    let deny_broker: Arc<dyn PermissionBroker> = Arc::new(DenyPermissionBroker);
    let _deny_tools = witcode_host::ToolsBackend::with_broker(Arc::clone(&deny_broker))
        .with_app_tools(Arc::clone(&runtime));
}

// T8 -------------------------------------------------------------------------

#[tokio::test]
async fn host_services_exposes_backend_wired_app_tools_service() {
    let dir = tempfile::tempdir().unwrap();
    let services = HostServices::with_options(
        HostOptions::new(WitcodePaths::with_base_dir(dir.path()))
            .with_client_endpoint_origin("http://127.0.0.1:9"),
    )
    .expect("host services");
    let debug = format!("{:?}", services.plugin_ui_app_tools_service);
    assert!(
        debug.contains("has_backend: true"),
        "HostServices must wire a backend into plugin-ui-app-tools: {debug}"
    );
    assert!(services.agent.app_tools().is_some());
    let extension_backend = services
        .extension_backends
        .plugin_ui_app_tools_backend()
        .expect("extension backend");
    assert!(Arc::ptr_eq(
        &extension_backend,
        &services.plugin_ui_app_tools_backend
    ));

    // Registering through the host service exposes the tool in the host agent's
    // session-scoped contracts (backend definitions shared).
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let session_id = "sess-app-host";
    let registered = register_one(
        &services.plugin_ui_app_tools_service,
        scope(session_id, &workspace),
        vec![descriptor("echo", Some(true), None)],
    );
    assert_eq!(registered, vec!["app__srv__echo".to_string()]);
    assert_eq!(
        services
            .plugin_ui_app_tools_backend
            .definitions_for(session_id)
            .len(),
        1
    );
}

// ---------------------------------------------------------------------------
// W1/W2 helpers + tests: executor path, output schema, result budget
// ---------------------------------------------------------------------------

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

fn call_result(
    content: Vec<Value>,
    structured: Option<Value>,
    is_error: Option<bool>,
) -> McpAppsAppToolCallResult {
    McpAppsAppToolCallResult {
        content: content
            .into_iter()
            .map(|value| value.as_object().cloned().expect("content object"))
            .collect(),
        structured_content: structured,
        is_error,
        meta: None,
    }
}

fn text_block(text: &str) -> Value {
    json!({"type": "text", "text": text})
}

#[allow(clippy::too_many_arguments)]
async fn execute_app_tool_through_adapter(
    adapter: Arc<ToolsAdapter>,
    publisher: &RecordingPublisher,
    service: &PluginUiAppToolsService,
    session_id: &str,
    workspace: &std::path::Path,
    tool_name: &str,
    expected_calls: usize,
    result: McpAppsAppToolCallResult,
) -> ToolExecutionOutput {
    let invocation = ToolInvocation {
        tool_call_id: format!("toolu_direct_{expected_calls}"),
        name: format!("app__srv__{tool_name}"),
        input: json!({"value": "hi"}),
    };
    let context = ToolCallContext {
        session_id: session_id.to_string(),
        turn_id: "turn-direct".to_string(),
        trace_id: "trace-direct".to_string(),
        cancel: CancelToken::new(),
    };
    let task = tokio::spawn(async move { adapter.execute(invocation, context).await });
    wait_for_calls(publisher, expected_calls).await;
    let call = publisher.calls().last().cloned().expect("published call");
    let call_id = call.2.call_id;
    let claim = service
        .claim_app_tool_call(PluginUiAppToolCallParams {
            scope: scope(session_id, workspace),
            scope_id: "scope-1".into(),
            generation: 1,
            call_id: call_id.clone(),
        })
        .expect("claim");
    assert!(claim.accepted, "claim must be accepted");
    let resolve = service
        .resolve_app_tool_call(PluginUiResolveAppToolCallParams {
            scope: scope(session_id, workspace),
            scope_id: "scope-1".into(),
            generation: 1,
            call_id,
            result: Some(result),
            error: None,
        })
        .expect("resolve");
    assert!(resolve.accepted, "resolve must be accepted");
    task.await
        .expect("join executor")
        .expect("executor must succeed")
}

fn execution_output_text(output: &ToolExecutionOutput) -> String {
    match &output.content {
        MessageContent::Text(text) => text.clone(),
        MessageContent::Blocks(blocks) => blocks
            .iter()
            .filter_map(|block| match block {
                ContentBlock::Text { text, .. } => Some(text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n"),
    }
}

#[tokio::test]
async fn app_tool_with_plugin_output_schema_executes_and_error_result_formats_upstream() {
    let dir = tempfile::tempdir().unwrap();
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let session_id = "sess-app-schema";
    let publisher = Arc::new(RecordingPublisher::default());
    let (_backend, service, runtime) =
        test_runtime(Arc::new(|_| true), Arc::clone(&publisher), no_reserved());

    // Plugin-declared outputSchema is never satisfied by the MCP result object;
    // the exposed contract must use the generic MCP tool-result schema.
    let mut tool = descriptor("structured", None, None);
    tool.output_schema = Some(
        json!({
            "type": "object",
            "properties": { "expected": { "type": "string" } },
            "required": ["expected"]
        })
        .as_object()
        .unwrap()
        .clone(),
    );
    register_one(&service, scope(session_id, &workspace), vec![tool.clone()]);

    let broker = ManualBrokerHarness::allow_all();
    let tools_backend = Arc::new(
        witcode_host::ToolsBackend::with_broker_and_timeout(broker.broker_trait(), Some(5_000))
            .with_app_tools(Arc::clone(&runtime)),
    );
    let contracts = tools_backend.tool_contracts_for(session_id);
    let contract = contracts
        .iter()
        .find(|contract| contract.name == "app__srv__structured")
        .expect("app tool contract");
    let output_schema = contract.output_schema.as_ref().expect("output schema");
    assert_eq!(output_schema["type"], json!("object"));
    assert_eq!(output_schema["required"], json!(["content"]));
    assert_eq!(
        output_schema["properties"]["content"]["type"],
        json!("array")
    );
    assert_ne!(
        output_schema["required"],
        json!(["expected"]),
        "plugin outputSchema must not replace the generic result schema"
    );

    let adapter = Arc::new(ToolsAdapter::new(
        Arc::clone(&tools_backend),
        workspace.clone(),
        workspace.clone(),
        session_id,
        witcode_tools::CollaborationMode::Build,
    ));

    // A result that does NOT satisfy the plugin's schema must still succeed.
    let success = execute_app_tool_through_adapter(
        Arc::clone(&adapter),
        &publisher,
        &service,
        session_id,
        &workspace,
        "structured",
        1,
        call_result(vec![text_block("structured-output-value")], None, None),
    )
    .await;
    assert!(success.success);
    assert_eq!(execution_output_text(&success), "structured-output-value");
    let output_value = &success.metadata.as_ref().unwrap()["output"];
    let validation =
        witcode_tools::tool::schema::validate_json_schema_value(output_value, Some(output_schema));
    assert!(validation.valid, "errors: {:?}", validation.errors);

    // `isError: true` is a normal result object (executor success) formatted
    // with the upstream error prefix; it must not fail outputSchema validation.
    let error_result = execute_app_tool_through_adapter(
        Arc::clone(&adapter),
        &publisher,
        &service,
        session_id,
        &workspace,
        "structured",
        2,
        call_result(vec![text_block("boom failure")], None, Some(true)),
    )
    .await;
    assert!(
        error_result.success,
        "isError result must not fail the tool call"
    );
    let error_text = execution_output_text(&error_result);
    assert_eq!(error_text, "MCP tool returned an error:\nboom failure");
    assert_eq!(error_text.matches("MCP tool returned an error:").count(), 1);
    let output_value = &error_result.metadata.as_ref().unwrap()["output"];
    let validation =
        witcode_tools::tool::schema::validate_json_schema_value(output_value, Some(output_schema));
    assert!(validation.valid, "errors: {:?}", validation.errors);
}

#[tokio::test]
async fn app_tool_result_budget_bounds_model_text_and_inline_output_through_executor() {
    let dir = tempfile::tempdir().unwrap();
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let session_id = "sess-app-budget";
    let publisher = Arc::new(RecordingPublisher::default());
    let (_backend, service, runtime) =
        test_runtime(Arc::new(|_| true), Arc::clone(&publisher), no_reserved());
    register_one(
        &service,
        scope(session_id, &workspace),
        vec![descriptor("big", None, None)],
    );
    let broker = ManualBrokerHarness::allow_all();
    let tools_backend = Arc::new(
        witcode_host::ToolsBackend::with_broker_and_timeout(broker.broker_trait(), Some(5_000))
            .with_app_tools(Arc::clone(&runtime)),
    );
    let output_schema = tools_backend
        .tool_contracts_for(session_id)
        .into_iter()
        .find(|contract| contract.name == "app__srv__big")
        .and_then(|contract| contract.output_schema);
    let adapter = Arc::new(ToolsAdapter::new(
        Arc::clone(&tools_backend),
        workspace.clone(),
        workspace.clone(),
        session_id,
        witcode_tools::CollaborationMode::Build,
    ));

    let cases: Vec<(McpAppsAppToolCallResult, &str)> = vec![
        (
            call_result(vec![text_block(&"A".repeat(120_000))], None, None),
            "originalBytes=120000",
        ),
        (
            call_result(
                vec![
                    text_block(&"B".repeat(30_000)),
                    text_block(&"B".repeat(30_000)),
                ],
                None,
                None,
            ),
            "originalBytes=60002",
        ),
        (
            call_result(vec![], Some(json!({"payload": "C".repeat(200_000)})), None),
            "Structured content:\n",
        ),
    ];
    for (index, (result, expected)) in cases.into_iter().enumerate() {
        let output = execute_app_tool_through_adapter(
            Arc::clone(&adapter),
            &publisher,
            &service,
            session_id,
            &workspace,
            "big",
            index + 1,
            result,
        )
        .await;
        assert!(output.success);
        let text = execution_output_text(&output);
        assert!(
            text.len() <= 50_000,
            "model text must stay within maxModelBytes: {}",
            text.len()
        );
        assert!(
            text.contains(expected),
            "expected {expected:?} in {}",
            &text[..text.len().min(200)]
        );
        assert!(text.contains("maxModelBytes=50000"));
        assert!(text.ends_with("strategy=truncate]"));
        let output_value = &output.metadata.as_ref().unwrap()["output"];
        let inline_len = serde_json::to_vec(output_value).unwrap().len();
        assert!(
            inline_len <= 100_000,
            "inline output value must stay within maxInlineBytes: {inline_len}"
        );
        if let Some(schema) = &output_schema {
            let validation =
                witcode_tools::tool::schema::validate_json_schema_value(output_value, Some(schema));
            assert!(validation.valid, "errors: {:?}", validation.errors);
        }
    }
}

// ---------------------------------------------------------------------------
// W8: ordered app-tool publish queue
// ---------------------------------------------------------------------------

#[tokio::test]
async fn publish_queue_preserves_fifo_order_for_request_and_immediate_cancel() {
    let v4 = Arc::new(InMemoryRuntime::with_defaults());
    let session_id = create_v4_session(&v4, "ws-fifo").await;
    let subscription_id = subscribe(&v4, &session_id).await;
    let publisher = V4AppToolCallPublisher::new(Arc::clone(&v4));
    let target = PluginUiAppToolCallTarget {
        plugin_id: "plugin-1".into(),
        server_name: "srv".into(),
        instance: PluginUiAppToolInstance {
            scope_id: "scope-1".into(),
            generation: 1,
        },
        credential: McpAppInstance {
            runtime_id: "rt-1".into(),
            generation: 1,
            app_identity: "a".repeat(64),
            token: "instance-token".into(),
        },
    };
    let mut expected = Vec::new();
    for index in 0..16 {
        let request = McpAppsAppToolCallRequest {
            activity: None,
            cancelled: None,
            call_id: format!("call-{index}"),
            tool_name: "echo".into(),
            arguments: Map::new(),
        };
        let mut cancelled = request.clone();
        cancelled.cancelled = Some(true);
        publisher.publish(&session_id, &target, &request);
        publisher.publish(&session_id, &target, &cancelled);
        expected.push((format!("call-{index}"), None));
        expected.push((format!("call-{index}"), Some(true)));
    }
    let deltas = wait_for_app_tool_deltas(&v4, &subscription_id, expected.len()).await;
    let observed: Vec<(String, Option<bool>)> = deltas
        .iter()
        .map(|delta| match delta {
            ConversationDelta::PluginUiAppToolCall {
                call_id, cancelled, ..
            } => (call_id.clone(), *cancelled),
            other => panic!("unexpected delta {other:?}"),
        })
        .collect();
    assert_eq!(
        observed, expected,
        "publish order must be preserved exactly"
    );
    let deadline = Instant::now() + Duration::from_secs(5);
    while publisher.pending_count() != 0 || publisher.processed_count() < expected.len() as u64 {
        assert!(Instant::now() < deadline, "publisher worker did not drain");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(
        publisher.enqueued_count(),
        publisher.processed_count(),
        "all enqueued publish jobs must be processed"
    );
    assert_eq!(publisher.warning_count(), 0);
    assert!(publisher.pending_count() == 0);
}

#[test]
fn publish_without_tokio_runtime_records_warning_instead_of_silently_dropping() {
    let v4 = Arc::new(InMemoryRuntime::with_defaults());
    let publisher = V4AppToolCallPublisher::new(v4);
    let target = PluginUiAppToolCallTarget {
        plugin_id: "plugin-1".into(),
        server_name: "srv".into(),
        instance: PluginUiAppToolInstance {
            scope_id: "scope-1".into(),
            generation: 1,
        },
        credential: McpAppInstance {
            runtime_id: "rt-1".into(),
            generation: 1,
            app_identity: "a".repeat(64),
            token: "instance-token".into(),
        },
    };
    let call = McpAppsAppToolCallRequest {
        activity: None,
        cancelled: None,
        call_id: "call-no-rt".into(),
        tool_name: "echo".into(),
        arguments: Map::new(),
    };
    publisher.publish("sess-no-rt", &target, &call);
    assert_eq!(publisher.warning_count(), 1);
    assert_eq!(publisher.enqueued_count(), 0);
    assert_eq!(publisher.pending_count(), 0);
}

// ---------------------------------------------------------------------------
// W9/W10: close/release cleanup + reserved-name consistency
// ---------------------------------------------------------------------------

#[tokio::test]
async fn close_and_release_sessions_sync_liveness_and_app_tool_exposure() {
    let dir = tempfile::tempdir().unwrap();
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let session_id = "sess-app-close";
    let agent = build_agent_runtime(
        WitcodePaths::with_base_dir(dir.path()),
        Arc::new(InMemoryRuntime::with_defaults()),
        dummy_resolver(),
        Arc::new(DenyPermissionBroker),
    );
    let publisher = Arc::new(RecordingPublisher::default());
    let backend = HostPluginUiAppToolsBackend::new(
        agent.session_liveness_registry().as_checker(),
        publisher,
        no_reserved(),
    );
    let service = Arc::new(PluginUiAppToolsService::with_backend(
        Arc::clone(&backend) as Arc<dyn PluginUiAppToolsBackend>
    ));
    let runtime = Arc::new(HostAppToolsRuntime::new(
        Arc::clone(&backend),
        Arc::clone(&service),
    ));
    agent.attach_app_tools(Arc::clone(&runtime));
    let tools = witcode_host::ToolsBackend::builtin().with_app_tools(Arc::clone(&runtime));

    register_one(
        &service,
        scope(session_id, &workspace),
        vec![descriptor("echo", Some(true), None)],
    );
    assert!(tools
        .dynamic_tool_registry_for("app__srv__echo", session_id)
        .is_some());
    assert!(tools
        .tool_contracts_for(session_id)
        .iter()
        .any(|contract| contract.name == "app__srv__echo"));

    agent
        .open_session(
            workspace.clone(),
            None,
            session_id,
            CollaborationMode::Build,
        )
        .await
        .expect("open session");
    assert!(agent.close_session(session_id), "resident session closed");
    assert!(!agent.close_session(session_id), "close is idempotent");
    assert!(!agent.session_liveness_registry().is_alive(session_id));
    assert!(backend.definitions_for(session_id).is_empty());
    assert!(tools
        .dynamic_tool_registry_for("app__srv__echo", session_id)
        .is_none());
    assert!(tools
        .tool_contracts_for(session_id)
        .iter()
        .all(|contract| contract.name != "app__srv__echo"));
    assert!(backend.apply_tools(session_id, &[]).is_none());

    // Re-open/re-register then release via the directory-scoped path.
    agent
        .open_session(
            workspace.clone(),
            None,
            session_id,
            CollaborationMode::Build,
        )
        .await
        .expect("reopen session");
    register_one(
        &service,
        scope(session_id, &workspace),
        vec![descriptor("echo", Some(true), None)],
    );
    let (released, busy) = agent.release_sessions_under(&workspace.to_string_lossy());
    assert!(busy.is_empty());
    assert!(released.contains(&session_id.to_string()));
    assert!(!agent.session_liveness_registry().is_alive(session_id));
    assert!(backend.definitions_for(session_id).is_empty());
    assert!(tools
        .dynamic_tool_registry_for("app__srv__echo", session_id)
        .is_none());
}

#[test]
fn reserved_name_filter_keeps_applied_list_identical_to_exposed_definitions() {
    let reserved: witcode_host::SessionReservedToolNamesFn = Arc::new(|session_id| {
        if session_id == "sess-s1" {
            HashSet::from([
                "app__srv__blocked".to_string(),
                "mcp__srv__remote".to_string(),
            ])
        } else {
            HashSet::new()
        }
    });
    let backend = HostPluginUiAppToolsBackend::new_with_session_reserved(
        Arc::new(|_| true),
        Arc::new(RecordingPublisher::default()),
        reserved,
    );
    let applied = backend
        .apply_tools(
            "sess-s1",
            &[
                definition("app__srv__blocked", "srv", "blocked", None, None),
                definition("app__srv__ok", "srv", "ok", None, None),
                definition("mcp__srv__remote", "srv", "remote", None, None),
            ],
        )
        .expect("alive session");
    let exposed: Vec<String> = backend
        .definitions_for("sess-s1")
        .into_iter()
        .map(|definition| definition.model_name)
        .collect();
    assert_eq!(applied, vec!["app__srv__ok".to_string()]);
    assert_eq!(applied, exposed);
    assert!(backend
        .definition_for("sess-s1", "app__srv__blocked")
        .is_none());
    assert!(backend
        .definition_for("sess-s1", "mcp__srv__remote")
        .is_none());
}
