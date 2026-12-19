//! Production `plugin-ui-sampling` wiring: `HostServices` injects a real
//! provider-backed `HostPluginUiSamplingBackend` into the sampling service
//! instead of leaving the fail-closed `unavailable` default.
//!
//! Covers: normal completion through the host provider resolver (message /
//! image / system prompt / maxTokens conversion), fail-closed provider failure,
//! unsupported completion (`tool-calls`), cancelled in-flight sampling, service
//! timeout, and per-instance concurrency limiting.

mod common;

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use common::mock_server::{
    anthropic_text_sse, anthropic_tool_use_sse, delayed_sse_response, json_response, sse_response,
    AnthropicToolUse, MockResponse, MockServer, SseChunk,
};
use serde_json::json;
use witcode_host::{HostMcpPluginUiBackend, HostOptions, HostServices, WitcodePaths};
use witcode_plugin_ui::{
    McpAppInstance, McpAppsSamplingParams, PluginUiBridgeBackend, PluginUiCancelSamplingParams,
    PluginUiPluginScope, PluginUiPrepareSandboxParams, PluginUiSamplingParams, SamplingContent,
    SamplingContentBlock, SamplingMessage,
};

const PROVIDER_ID: &str = "sampling-provider";
const MODEL_ID: &str = "claude-fable-5-1";
const SESSION_ID: &str = "session-sampling";
const PLUGIN_ID: &str = "demo-ext@inline";
const SERVER_NAME: &str = "plugin:demo-ext@inline:weather";

fn write_personal_api_key_provider(paths: &WitcodePaths, base_url: &str) {
    let config_file = paths.provider_config_file();
    if let Some(parent) = config_file.parent() {
        std::fs::create_dir_all(parent).expect("provider config dir");
    }
    let document = json!({
        "schemaVersion": 1,
        "config": {
            "providerConfigRules": {
                "providerRules": [{
                    "providerId": PROVIDER_ID,
                    "templateId": "anthropic",
                    "providerName": "Sampling Provider",
                    "enabled": true,
                    "config": {
                        "group": "standard-personal",
                        "access": { "type": "api-key", "apiKey": "sampling-test-key" },
                        "api": { "baseUrl": format!("{base_url}/v1") },
                        "modelOrder": [MODEL_ID]
                    }
                }]
            },
            "modelConfigRules": {
                "providerModelRules": [],
                "manualProviderModelRules": []
            },
            "providerOrder": [PROVIDER_ID],
            "defaultModelSelection": {
                "providerId": PROVIDER_ID,
                "modelId": MODEL_ID
            }
        }
    });
    std::fs::write(
        &config_file,
        serde_json::to_vec_pretty(&document).expect("config json"),
    )
    .expect("write provider config");
}

fn build_host(paths: &WitcodePaths) -> HostServices {
    HostServices::with_options(
        HostOptions::new(paths.clone()).with_client_endpoint_origin("http://127.0.0.1:9"),
    )
    .expect("host services")
}

fn write_json(path: &Path, value: &serde_json::Value) {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).expect("create config directory");
    }
    std::fs::write(
        path,
        serde_json::to_string_pretty(value).expect("serialize test config"),
    )
    .expect("write test config");
}

fn seed_sampling_fixture(
    paths: &WitcodePaths,
    workspace: &Path,
    session_id: &str,
) -> PluginUiPrepareSandboxParams {
    let plugin_root = paths.data_base_dir().join("test-plugins").join("demo-ext");
    write_json(
        &plugin_root.join(".witcode-plugin").join("plugin.json"),
        &json!({
            "name": "demo-ext",
            "version": "1.0.0",
            "description": "Sampling test plugin",
            "mcpServers": {
                "weather": { "command": "witcode-nonexistent-test-mcp-server" }
            }
        }),
    );
    write_json(
        &paths.cli_config_file(),
        &json!({
            "plugins": { "dirs": [plugin_root.to_string_lossy()] },
            "mcp": {
                "servers": {
                    SERVER_NAME: { "command": "witcode-nonexistent-test-mcp-server" }
                }
            }
        }),
    );

    let workspace_string = workspace.to_string_lossy().to_string();
    PluginUiPrepareSandboxParams {
        workspace_path: workspace_string,
        workspace_identity: None,
        session_id: session_id.to_string(),
        plugin_id: PLUGIN_ID.to_string(),
        server_name: SERVER_NAME.to_string(),
        scope_id: "scope-sampling".to_string(),
        resource_uri: "ui://weather/app.html".to_string(),
        owner_web_contents_id: 1,
        csp: None,
        prefers_border: None,
    }
}

async fn seed_sampling_session(services: &HostServices, prepare: &PluginUiPrepareSandboxParams) {
    // Persisted session row bound to the workspace (trusted ownership
    // source), created through the real session service after host migrations.
    services
        .session_service
        .create_session(&json!({
            "workspacePath": prepare.workspace_path,
            "sessionId": prepare.session_id,
            "persistence": "immediate",
        }))
        .await
        .expect("seed persisted session for sampling scope validation");
}

async fn register_sampling_scope(
    services: &HostServices,
    prepare: &PluginUiPrepareSandboxParams,
) -> PluginUiPluginScope {
    let backend = HostMcpPluginUiBackend::new(Arc::clone(&services.mcp))
        .with_plugin_store(services.plugin_management_service.store())
        .with_session_authority(Arc::clone(&services.v4_runtime), services.paths.clone());
    let instance: McpAppInstance = backend
        .open_instance(prepare)
        .await
        .expect("register plugin UI instance");
    PluginUiPluginScope {
        workspace_path: prepare.workspace_path.clone(),
        workspace_identity: prepare.workspace_identity.clone(),
        instance,
        session_id: prepare.session_id.clone(),
        plugin_id: prepare.plugin_id.clone(),
        server_name: prepare.server_name.clone(),
    }
}

fn sampling_params(
    scope: &PluginUiPluginScope,
    operation_id: &str,
    request: McpAppsSamplingParams,
) -> PluginUiSamplingParams {
    PluginUiSamplingParams {
        scope: scope.clone(),
        operation_id: operation_id.to_string(),
        request,
    }
}

fn text_request(text: &str) -> McpAppsSamplingParams {
    McpAppsSamplingParams {
        messages: vec![SamplingMessage {
            role: "user".to_string(),
            content: SamplingContent::Single(SamplingContentBlock::Text {
                text: text.to_string(),
                annotations: None,
                meta: None,
            }),
        }],
        system_prompt: None,
        max_tokens: 64,
        include_context: None,
        model_preferences: None,
        metadata: None,
        meta: None,
    }
}

#[tokio::test]
async fn production_host_sampling_uses_real_provider_and_converts_request() {
    let dir = tempfile::tempdir().expect("tempdir");
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace).expect("workspace");
    let server = MockServer::spawn(vec![sse_response(anthropic_text_sse(
        &["hello ", "world"],
        5,
        2,
    ))])
    .await;
    let paths = WitcodePaths::with_base_dir(dir.path());
    write_personal_api_key_provider(&paths, &server.base_url);
    let prepare = seed_sampling_fixture(&paths, &workspace, SESSION_ID);
    let services = build_host(&paths);
    seed_sampling_session(&services, &prepare).await;
    let scope = register_sampling_scope(&services, &prepare).await;
    assert!(
        services.extension_backends.plugin_ui_sampling.is_some(),
        "HostExtensionBackends must carry the provider sampling backend"
    );

    let request = McpAppsSamplingParams {
        messages: vec![SamplingMessage {
            role: "user".to_string(),
            content: SamplingContent::Multiple(vec![
                SamplingContentBlock::Text {
                    text: "Describe the image".to_string(),
                    annotations: None,
                    meta: None,
                },
                SamplingContentBlock::Image {
                    mime_type: "image/png".to_string(),
                    data: "iVBORw0KGgo=".to_string(),
                    annotations: None,
                    meta: None,
                },
            ]),
        }],
        system_prompt: Some("Only answer briefly".to_string()),
        max_tokens: 128,
        include_context: None,
        model_preferences: None,
        metadata: None,
        meta: None,
    };
    let result = services
        .plugin_ui_sampling_service
        .sample(sampling_params(&scope, "op-success", request))
        .await
        .expect("sampling should succeed through the host provider backend");
    assert_eq!(result.role, "assistant");
    assert_eq!(result.model, MODEL_ID);
    assert_eq!(result.content.kind, "text");
    assert_eq!(result.content.text, "hello world");
    assert_eq!(result.stop_reason, "endTurn");
    assert_eq!(
        services.plugin_ui_sampling_service.active_operation_count(),
        0
    );

    let requests = tokio::time::timeout(Duration::from_secs(5), server.finish())
        .await
        .expect("mock server timeout");
    assert_eq!(requests.len(), 1);
    let body = &requests[0].body;
    assert_eq!(body["model"], MODEL_ID);
    assert_eq!(body["max_tokens"], 128);
    let serialized = serde_json::to_string(body).expect("body json");
    assert!(
        serialized.contains("Only answer briefly"),
        "systemPrompt must be forwarded: {serialized}"
    );
    assert!(
        serialized.contains("Describe the image"),
        "user text must be forwarded: {serialized}"
    );
    assert!(
        serialized.contains("iVBORw0KGgo="),
        "image data must be forwarded as base64: {serialized}"
    );
    assert!(
        serialized.contains("image/png"),
        "image mime type must be forwarded: {serialized}"
    );
}

#[tokio::test]
async fn production_host_sampling_provider_failure_fails_closed() {
    let dir = tempfile::tempdir().expect("tempdir");
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace).expect("workspace");
    let server = MockServer::spawn(vec![json_response(
        400,
        json!({ "error": { "type": "invalid_request_error", "message": "bad sampling request" } }),
    )])
    .await;
    let paths = WitcodePaths::with_base_dir(dir.path());
    write_personal_api_key_provider(&paths, &server.base_url);
    let prepare = seed_sampling_fixture(&paths, &workspace, SESSION_ID);
    let services = build_host(&paths);
    seed_sampling_session(&services, &prepare).await;
    let scope = register_sampling_scope(&services, &prepare).await;

    let error = services
        .plugin_ui_sampling_service
        .sample(sampling_params(&scope, "op-failure", text_request("Hello")))
        .await
        .expect_err("provider failure must fail closed");
    assert!(
        error.message().contains("Sampling failed"),
        "unexpected error: {}",
        error.message()
    );
    assert_eq!(
        services.plugin_ui_sampling_service.active_operation_count(),
        0
    );
}

#[tokio::test]
async fn production_host_sampling_rejects_unsupported_completion() {
    let dir = tempfile::tempdir().expect("tempdir");
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace).expect("workspace");
    let server = MockServer::spawn(vec![sse_response(anthropic_tool_use_sse(
        &["partial"],
        &[AnthropicToolUse::new(
            "toolu_1",
            "lookup",
            json!({ "query": "x" }),
        )],
        5,
        2,
    ))])
    .await;
    let paths = WitcodePaths::with_base_dir(dir.path());
    write_personal_api_key_provider(&paths, &server.base_url);
    let prepare = seed_sampling_fixture(&paths, &workspace, SESSION_ID);
    let services = build_host(&paths);
    seed_sampling_session(&services, &prepare).await;
    let scope = register_sampling_scope(&services, &prepare).await;

    let error = services
        .plugin_ui_sampling_service
        .sample(sampling_params(
            &scope,
            "op-tool-calls",
            text_request("Hello"),
        ))
        .await
        .expect_err("tool-calls completion must be rejected");
    assert!(
        error
            .message()
            .contains("Sampling did not produce a supported completion"),
        "unexpected error: {}",
        error.message()
    );
}

fn delayed_server_response(delay_ms: u64) -> MockResponse {
    let chunks = anthropic_text_sse(&["late"], 1, 1);
    let mut delayed = Vec::with_capacity(chunks.len());
    for (index, chunk) in chunks.into_iter().enumerate() {
        delayed.push(if index == 0 {
            SseChunk::delayed(chunk, delay_ms)
        } else {
            SseChunk::now(chunk)
        });
    }
    delayed_sse_response(delayed)
}

#[tokio::test]
async fn production_host_sampling_cancels_in_flight_call() {
    let dir = tempfile::tempdir().expect("tempdir");
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace).expect("workspace");
    let server = MockServer::spawn(vec![delayed_server_response(5_000)]).await;
    let paths = WitcodePaths::with_base_dir(dir.path());
    write_personal_api_key_provider(&paths, &server.base_url);
    let prepare = seed_sampling_fixture(&paths, &workspace, SESSION_ID);
    let services = Arc::new(build_host(&paths));
    seed_sampling_session(&services, &prepare).await;
    let scope = register_sampling_scope(&services, &prepare).await;

    let params = sampling_params(&scope, "op-cancel", text_request("Hello"));
    let service = Arc::clone(&services);
    let params_for_task = params.clone();
    let task = tokio::spawn(async move {
        service
            .plugin_ui_sampling_service
            .sample(params_for_task)
            .await
    });
    for _ in 0..200 {
        if services.plugin_ui_sampling_service.active_operation_count() == 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(
        services.plugin_ui_sampling_service.active_operation_count(),
        1
    );
    tokio::time::sleep(Duration::from_millis(50)).await;

    let cancelled = services
        .plugin_ui_sampling_service
        .cancel_sampling(&PluginUiCancelSamplingParams {
            scope: params.scope.clone(),
            operation_id: params.operation_id.clone(),
        })
        .await
        .expect("cancelSampling");
    assert!(cancelled.cancelled, "active sampling must be cancelled");
    let error = task
        .await
        .expect("join")
        .expect_err("cancelled sampling must fail");
    assert!(
        error.message().contains("Sampling cancelled"),
        "unexpected error: {}",
        error.message()
    );
    assert_eq!(
        services.plugin_ui_sampling_service.active_operation_count(),
        0
    );
    server.abort();
}

#[tokio::test]
async fn production_host_sampling_times_out_and_aborts_provider_call() {
    let dir = tempfile::tempdir().expect("tempdir");
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace).expect("workspace");
    let server = MockServer::spawn(vec![delayed_server_response(5_000)]).await;
    let paths = WitcodePaths::with_base_dir(dir.path());
    write_personal_api_key_provider(&paths, &server.base_url);
    let prepare = seed_sampling_fixture(&paths, &workspace, SESSION_ID);
    let services = HostServices::with_options(
        HostOptions::new(paths.clone())
            .with_client_endpoint_origin("http://127.0.0.1:9")
            .with_sampling_timeout(Duration::from_millis(120)),
    )
    .expect("host services");
    seed_sampling_session(&services, &prepare).await;
    let scope = register_sampling_scope(&services, &prepare).await;

    let error = services
        .plugin_ui_sampling_service
        .sample(sampling_params(&scope, "op-timeout", text_request("Hello")))
        .await
        .expect_err("timeout must fail closed");
    assert!(
        error.message().contains("Sampling timed out"),
        "unexpected error: {}",
        error.message()
    );
    assert_eq!(
        services.plugin_ui_sampling_service.active_operation_count(),
        0
    );
    server.abort();
}

#[tokio::test]
async fn production_host_sampling_enforces_concurrency_limit() {
    let dir = tempfile::tempdir().expect("tempdir");
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace).expect("workspace");
    let server = MockServer::spawn(vec![delayed_server_response(5_000)]).await;
    let paths = WitcodePaths::with_base_dir(dir.path());
    write_personal_api_key_provider(&paths, &server.base_url);
    let prepare = seed_sampling_fixture(&paths, &workspace, SESSION_ID);
    let services = Arc::new(build_host(&paths));
    seed_sampling_session(&services, &prepare).await;
    let scope = register_sampling_scope(&services, &prepare).await;

    let first_params = sampling_params(&scope, "op-first", text_request("Hello"));
    let service = Arc::clone(&services);
    let first_for_task = first_params.clone();
    let first = tokio::spawn(async move {
        service
            .plugin_ui_sampling_service
            .sample(first_for_task)
            .await
    });
    for _ in 0..200 {
        if services.plugin_ui_sampling_service.active_operation_count() == 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(
        services.plugin_ui_sampling_service.active_operation_count(),
        1
    );

    let error = services
        .plugin_ui_sampling_service
        .sample(sampling_params(
            &scope,
            "op-second",
            text_request("Hello again"),
        ))
        .await
        .expect_err("per-instance concurrency limit must reject a second call");
    assert!(
        error.message().contains("Sampling busy"),
        "unexpected error: {}",
        error.message()
    );

    assert!(
        services
            .plugin_ui_sampling_service
            .cancel_sampling(&PluginUiCancelSamplingParams {
                scope: first_params.scope.clone(),
                operation_id: first_params.operation_id.clone(),
            })
            .await
            .expect("cancel first")
            .cancelled
    );
    let first_error = first
        .await
        .expect("join")
        .expect_err("cancelled sampling must fail");
    assert!(first_error.message().contains("Sampling cancelled"));
    assert_eq!(
        services.plugin_ui_sampling_service.active_operation_count(),
        0
    );
    server.abort();
}

#[tokio::test]
async fn production_host_bridge_direct_close_invalidates_sampling() {
    let dir = tempfile::tempdir().expect("tempdir");
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace).expect("workspace");
    let server = MockServer::spawn(vec![delayed_server_response(5_000)]).await;
    let paths = WitcodePaths::with_base_dir(dir.path());
    write_personal_api_key_provider(&paths, &server.base_url);
    let prepare = seed_sampling_fixture(&paths, &workspace, SESSION_ID);
    let services = Arc::new(build_host(&paths));
    seed_sampling_session(&services, &prepare).await;
    let scope = register_sampling_scope(&services, &prepare).await;

    let params = sampling_params(&scope, "op-direct-close", text_request("Hello"));
    let sampling_service = Arc::clone(&services.plugin_ui_sampling_service);
    let task = tokio::spawn(async move { sampling_service.sample(params).await });
    for _ in 0..200 {
        if services.plugin_ui_sampling_service.active_operation_count() == 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(
        services.plugin_ui_sampling_service.active_operation_count(),
        1
    );

    // Direct `PluginUiBridgeService::close_instance` (also used by the
    // plugin-ui-bridge channel) must notify the production sampling service.
    services
        .plugin_ui_bridge_service
        .close_instance(&scope)
        .await
        .expect("close instance succeeds");
    let error = task
        .await
        .expect("join")
        .expect_err("direct bridge close must abort in-flight sampling");
    assert!(
        error.message().contains("Sampling cancelled"),
        "unexpected error: {}",
        error.message()
    );
    assert_eq!(
        services.plugin_ui_sampling_service.active_operation_count(),
        0
    );
    assert_eq!(services.plugin_ui_sampling_service.ledger_count(), 0);
    assert_eq!(
        services
            .plugin_ui_sampling_service
            .tracked_operation_count(),
        0
    );
    server.abort();
}
