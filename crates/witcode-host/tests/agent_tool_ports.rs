//! Host 工具端口接线测试：真实注入的端口必须反映宿主状态，未实现的端口
//! 必须保持 fail-closed 并返回明确错误。

mod common;

use std::sync::Arc;

use common::mock_server::{
    anthropic_text_sse, anthropic_tool_use_sse, sse_response, AnthropicToolUse, MockServer,
};
use common::{build_provider_client, ManualBrokerHarness, TEST_MODEL, TEST_PROVIDER};
use serde_json::{json, Value};
use witcode_agent::runtime::ModelRetryPolicy;
use witcode_agent::turn::TurnResultType;
use witcode_host::{
    AgentProviderResolver, AgentTurnRequest, HostModelCatalogPort, HostOptions, HostServices,
    ProviderAdapter, StaticProviderResolver, WitcodePaths, WorkspaceAgentRuntime,
    WorkspaceAgentRuntimeOptions,
};
use witcode_provider::ApiType;
use witcode_tools::{CancelToken, DenyPermissionBroker, PermissionBroker};
use witcode_v4::runtime::InMemoryRuntime;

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

/// 从第二次模型请求里收集所有 tool_result 文本，便于断言工具实际返回内容。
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

#[tokio::test]
async fn host_turn_injects_runtime_wide_background_task_registry() {
    let dir = tempfile::tempdir().expect("tempdir");
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let session_id = "ses-host-background-port";

    let first_response = anthropic_tool_use_sse(
        &["Starting a background shell."],
        &[AnthropicToolUse::new(
            "toolu_bg_1",
            "Bash",
            json!({
                "command": "echo host-background-port",
                "run_in_background": true,
                "description": "background port test"
            }),
        )],
        20,
        8,
    );
    let second_response = anthropic_text_sse(&["Background task started."], 15, 5);
    let server = MockServer::spawn(vec![
        sse_response(first_response),
        sse_response(second_response),
    ])
    .await;

    let broker = ManualBrokerHarness::allow_all();
    let agent = build_agent_runtime(
        WitcodePaths::with_base_dir(dir.path()),
        Arc::new(InMemoryRuntime::with_defaults()),
        static_resolver(&server, session_id),
        broker.broker_trait(),
    );

    let result = agent
        .run_turn(
            AgentTurnRequest::new(workspace.clone(), session_id, "Run a background command")
                .with_model(TEST_PROVIDER, TEST_MODEL),
        )
        .await
        .expect("turn should succeed");
    assert_eq!(result.outcome.result_type, TurnResultType::Success);

    // 后台 Bash 的模型内容为空输出占位；真正的证据是注册表里的真实任务，
    // 而不是“未配置端口”错误。
    let requests = server.finish().await;
    let results = tool_result_texts(&requests);
    assert_eq!(results.len(), 1);
    assert!(
        results[0].contains("Bash completed with no output"),
        "unexpected background Bash result: {}",
        results[0]
    );
    assert!(!results[0].contains("does not support the Bash background lifecycle"));

    let tasks = agent.background_tasks().list();
    assert_eq!(tasks.len(), 1, "exactly one real background task expected");
    let task = &tasks[0];
    assert_eq!(task.task_type, "bash");
    assert_eq!(task.description, "background port test");
    assert_eq!(task.command.as_deref(), Some("echo host-background-port"));

    // 等待真实子进程结束，输出通过注册表可读。
    let finished = agent
        .background_tasks()
        .wait_for_task(&task.task_id, 5_000, &CancelToken::new())
        .await
        .expect("task should still be registered");
    assert!(finished.finished, "background command should finish");
    assert!(finished.output.contains("host-background-port"));
}

#[tokio::test]
async fn host_services_attach_model_catalog_backed_by_provider_runtime() {
    let dir = tempfile::tempdir().expect("tempdir");
    let paths = WitcodePaths::with_base_dir(dir.path());
    write_provider_config(&paths);

    let services =
        HostServices::with_options(HostOptions::new(paths)).expect("host services should start");
    let port = services
        .agent
        .model_catalog()
        .expect("HostServices must attach a real model catalog");
    let catalog = port.list_models().await.expect("catalog should list");

    assert_eq!(
        catalog.current.as_deref(),
        Some("host-catalog-provider/model-a")
    );

    let model_a = catalog
        .models
        .iter()
        .find(|entry| entry.provider == "host-catalog-provider" && entry.model == "model-a")
        .expect("model-a must be listed");
    assert_eq!(
        model_a.display_name.as_deref(),
        Some("Host Catalog Provider")
    );
    assert_eq!(model_a.reasoning_levels, vec!["low", "high"]);
    assert_eq!(model_a.default_reasoning_level.as_deref(), Some("high"));
    assert!(model_a.vision);
    assert_eq!(model_a.context_window, Some(65_536));
    assert!(model_a.disabled_reason.is_none());

    let model_b = catalog
        .models
        .iter()
        .find(|entry| entry.provider == "host-catalog-provider" && entry.model == "model-b")
        .expect("disabled models must stay visible with a reason");
    assert_eq!(
        model_b.disabled_reason.as_deref(),
        Some("model is disabled")
    );

    // hidden provider 不进入模型可见目录。
    assert!(catalog
        .models
        .iter()
        .all(|entry| entry.provider != "hidden-provider"));
}

#[tokio::test]
async fn list_models_tool_uses_attached_host_catalog() {
    let dir = tempfile::tempdir().expect("tempdir");
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let session_id = "ses-host-list-models";
    let paths = WitcodePaths::with_base_dir(dir.path());
    write_provider_config(&paths);

    let first_response = anthropic_tool_use_sse(
        &[],
        &[AnthropicToolUse::new(
            "toolu_models_live_1",
            "ListModels",
            json!({}),
        )],
        10,
        5,
    );
    let second_response = anthropic_text_sse(&["Models listed."], 10, 4);
    let server = MockServer::spawn(vec![
        sse_response(first_response),
        sse_response(second_response),
    ])
    .await;

    let broker = ManualBrokerHarness::allow_all();
    let agent = build_agent_runtime(
        paths.clone(),
        Arc::new(InMemoryRuntime::with_defaults()),
        static_resolver(&server, session_id),
        broker.broker_trait(),
    );
    let provider_runtime =
        witcode_provider_services::ProviderRuntime::new(paths).expect("provider runtime");
    agent.attach_model_catalog(Arc::new(HostModelCatalogPort::new(provider_runtime)));

    let result = agent
        .run_turn(
            AgentTurnRequest::new(workspace.clone(), session_id, "List the host models")
                .with_model(TEST_PROVIDER, TEST_MODEL),
        )
        .await
        .expect("turn should succeed");
    assert_eq!(result.outcome.result_type, TurnResultType::Success);

    let requests = server.finish().await;
    let results = tool_result_texts(&requests);
    assert_eq!(results.len(), 1);
    let content = &results[0];
    assert!(
        content.contains("host-catalog-provider/model-a"),
        "missing model-a row: {content}"
    );
    assert!(
        content.contains("Host Catalog Provider"),
        "missing provider label: {content}"
    );
    assert!(
        content.contains("levels: low,high (default high)"),
        "missing reasoning levels: {content}"
    );
    assert!(
        content.contains("[current]"),
        "missing current marker: {content}"
    );
    let model_b_line = content
        .lines()
        .find(|line| line.starts_with("host-catalog-provider/model-b"))
        .expect("model-b row must be listed");
    assert!(
        model_b_line.contains("[disabled: model is disabled]"),
        "missing disabled marker on model-b: {model_b_line}"
    );
}

#[tokio::test]
async fn unimplemented_ports_fail_closed_with_explicit_errors() {
    let dir = tempfile::tempdir().expect("tempdir");
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let session_id = "ses-host-fail-closed-ports";

    let first_response = anthropic_tool_use_sse(
        &[],
        &[
            AnthropicToolUse::new("toolu_models_1", "ListModels", json!({})),
            AnthropicToolUse::new(
                "toolu_js_1",
                "js",
                json!({ "code": "1 + 1", "title": "fail closed check" }),
            ),
            AnthropicToolUse::new(
                "toolu_topic_1",
                "ReadTopicResource",
                json!({ "messageId": "om_missing" }),
            ),
        ],
        0,
        6,
    );
    let second_response = anthropic_text_sse(&["Ports reported as expected."], 12, 5);
    let server = MockServer::spawn(vec![
        sse_response(first_response),
        sse_response(second_response),
    ])
    .await;

    let broker = ManualBrokerHarness::allow_all();
    // 直接构造 runtime（不经 HostServices）：没有挂载模型目录，也没有
    // topic_resource / node_repl 后端。
    let agent = build_agent_runtime(
        WitcodePaths::with_base_dir(dir.path()),
        Arc::new(InMemoryRuntime::with_defaults()),
        static_resolver(&server, session_id),
        broker.broker_trait(),
    );
    assert!(agent.model_catalog().is_none());

    let result = agent
        .run_turn(
            AgentTurnRequest::new(workspace.clone(), session_id, "Probe missing ports")
                .with_model(TEST_PROVIDER, TEST_MODEL),
        )
        .await
        .expect("turn completes after tool failures are fed back");
    assert_eq!(result.outcome.result_type, TurnResultType::Success);

    let requests = server.finish().await;
    let results = tool_result_texts(&requests);
    assert_eq!(results.len(), 3, "expected three tool results: {results:?}");
    let joined = results.join("\n---\n");
    assert!(
        joined.contains("model_catalog_unavailable:"),
        "missing model catalog error: {joined}"
    );
    assert!(
        joined.contains("Node REPL runtime is not available"),
        "missing node REPL error: {joined}"
    );
    assert!(
        joined.contains("No admitted topic authorization is available for this input"),
        "missing topic resource error: {joined}"
    );
}

/// 写入一份包含 visible provider、一个可执行模型、一个禁用模型和一个
/// hidden provider 的真实个人 provider 配置。
fn write_provider_config(paths: &WitcodePaths) {
    let file = paths.provider_config_file();
    std::fs::create_dir_all(file.parent().expect("config parent")).unwrap();
    let config = json!({
        "schemaVersion": 1,
        "config": {
            "providerConfigRules": {
                "providerRules": [
                    {
                        "providerId": "host-catalog-provider",
                        "providerName": "Host Catalog Provider",
                        "enabled": true,
                        "config": {
                            "group": "standard-personal",
                            "access": { "type": "api-key", "apiKey": "host-catalog-test-key" },
                            "api": {
                                "type": "openai-chat-completions",
                                "baseUrl": "https://provider.example.invalid/v1"
                            },
                            "personalModelIds": ["model-a", "model-b"],
                            "modelOrder": ["model-a", "model-b"]
                        }
                    },
                    {
                        "providerId": "hidden-provider",
                        "providerName": "Hidden Provider",
                        "enabled": true,
                        "config": {
                            "group": "standard-personal",
                            "visibility": "hidden",
                            "access": { "type": "api-key", "apiKey": "hidden-test-key" },
                            "api": {
                                "type": "openai-chat-completions",
                                "baseUrl": "https://hidden.example.invalid/v1"
                            },
                            "personalModelIds": ["hidden-model"],
                            "modelOrder": ["hidden-model"]
                        }
                    }
                ]
            },
            "modelConfigRules": {
                "providerModelRules": [
                    {
                        "providerId": "host-catalog-provider",
                        "modelId": "model-a",
                        "config": {
                            "enabled": true,
                            "properties": {
                                "requiresMfjsToolSchema": false,
                                "contextWindow": 65536,
                                "inputFormat": {
                                    "supportsText": true,
                                    "supportsImage": true,
                                    "supportsVideo": false,
                                    "supportsAudio": false,
                                    "supportsPdf": false
                                },
                                "outputFormat": { "supportsText": true },
                                "supportsToolCall": true,
                                "supportsJsonSchemaOutput": true,
                                "supportsNativeWebSearch": false,
                                "supportsMidConversationSystem": false
                            },
                            "optionSpecs": {
                                "reasoningLevel": {
                                    "values": ["low", "high"],
                                    "map": "{\"reasoning_effort\":reasoningLevel}"
                                },
                                "maxOutputTokens": {
                                    "max": 4096,
                                    "map": "{\"max_tokens\":maxOutputTokens}"
                                }
                            }
                        }
                    },
                    {
                        "providerId": "host-catalog-provider",
                        "modelId": "model-b",
                        "config": { "enabled": false }
                    },
                    {
                        "providerId": "hidden-provider",
                        "modelId": "hidden-model",
                        "config": { "enabled": true }
                    }
                ],
                "manualProviderModelRules": []
            },
            "providerOrder": ["host-catalog-provider", "hidden-provider"],
            "defaultModelSelection": {
                "providerId": "host-catalog-provider",
                "modelId": "model-a"
            }
        }
    });
    std::fs::write(file, serde_json::to_vec_pretty(&config).unwrap())
        .expect("write provider config");
}

// 保证 HostModelCatalogPort 的公开构造可用（避免只通过 HostServices 覆盖）。
#[test]
fn model_catalog_port_is_publicly_constructible() {
    let dir = tempfile::tempdir().expect("tempdir");
    let paths = WitcodePaths::with_base_dir(dir.path());
    let runtime = witcode_provider_services::ProviderRuntime::new(paths)
        .expect("provider runtime should start");
    let _port = HostModelCatalogPort::new(runtime);
}

// 保证默认 broker 仍为 fail-closed 的显式类型（回归锚点）。
#[test]
fn deny_broker_is_still_the_fail_closed_default() {
    let dir = tempfile::tempdir().expect("tempdir");
    let broker: Arc<dyn PermissionBroker> = Arc::new(DenyPermissionBroker);
    let runtime = build_agent_runtime(
        WitcodePaths::with_base_dir(dir.path()),
        Arc::new(InMemoryRuntime::with_defaults()),
        Arc::new(StaticProviderResolver::new(
            Arc::new(ProviderAdapter::new(build_provider_client(
                ApiType::AnthropicMessages,
                "http://127.0.0.1:9",
                TEST_MODEL,
                "ses-unused",
            ))),
            TEST_PROVIDER,
            TEST_MODEL,
        )),
        broker,
    );
    assert!(runtime.background_tasks().list().is_empty());
}
