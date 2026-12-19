//! Regression (QA-010): the persisted `replyLanguage` preference must reach
//! the Rust desktop agent runtime. It is injected as a stable system rule and
//! as a per-request reminder, and changing it takes effect on the next turn of
//! an existing session (including clearing it).

mod common;

use std::sync::Arc;

use common::mock_server::{anthropic_text_sse, sse_response, CapturedRequest, MockServer};
use common::{build_provider_client, ManualBrokerHarness, TEST_MODEL, TEST_PROVIDER};
use serde_json::json;
use witcode_host::{
    AgentTurnRequest, ProviderAdapter, StaticProviderResolver, WitcodePaths, WorkspaceAgentRuntime,
    WorkspaceAgentRuntimeOptions,
};
use witcode_provider::ApiType;
use witcode_settings::{SettingService, SettingServiceOptions};
use witcode_v4::runtime::InMemoryRuntime;

fn build_runtime(
    paths: WitcodePaths,
    base_url: &str,
    settings: Arc<SettingService>,
) -> Arc<WorkspaceAgentRuntime> {
    let client = build_provider_client(
        ApiType::AnthropicMessages,
        base_url,
        TEST_MODEL,
        "ses-reply",
    );
    let resolver = Arc::new(StaticProviderResolver::new(
        Arc::new(ProviderAdapter::new(client)),
        TEST_PROVIDER,
        TEST_MODEL,
    ));
    WorkspaceAgentRuntime::new(WorkspaceAgentRuntimeOptions {
        paths,
        v4_runtime: Arc::new(InMemoryRuntime::with_defaults()),
        provider_resolver: resolver,
        permission_broker: ManualBrokerHarness::allow_all().broker_trait(),
        permission_timeout_ms: Some(5_000),
        max_steps: 4,
        model_retry: witcode_agent::runtime::ModelRetryPolicy {
            initial_delay_ms: 0,
            max_delay_ms: 0,
            ..witcode_agent::runtime::ModelRetryPolicy::default()
        },
        session_service: None,
        preinstalled_environment: None,
        settings: Some(settings),
        preferences_source: None,
        runtime_preferences: None,
    })
    .expect("agent runtime should open its SQLite store")
}

fn request_text(request: &CapturedRequest) -> String {
    serde_json::to_string(&request.body).expect("serialize captured request")
}

#[tokio::test]
async fn reply_language_setting_reaches_existing_session_and_updates_per_turn() {
    let dir = tempfile::tempdir().expect("tempdir");
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace).expect("create workspace");
    let paths = WitcodePaths::with_base_dir(dir.path());
    let setting_service = Arc::new(SettingService::new(SettingServiceOptions::new(
        paths.clone(),
    )));

    setting_service
        .update(&json!({ "replyLanguage": "zh-CN" }), None)
        .await
        .expect("seed reply language");

    let server = MockServer::spawn(vec![
        sse_response(anthropic_text_sse(&["好的，我来处理。"], 100, 50)),
        sse_response(anthropic_text_sse(&["All set."], 100, 50)),
        sse_response(anthropic_text_sse(&["Done."], 100, 50)),
    ])
    .await;
    let agent = build_runtime(paths, &server.base_url, Arc::clone(&setting_service));
    let session_id = "ses-reply-language";

    // Turn 1: `zh-CN` is normalized to 简体中文.
    agent
        .run_turn(
            AgentTurnRequest::new(workspace.clone(), session_id, "帮我看看这个项目")
                .with_model(TEST_PROVIDER, TEST_MODEL),
        )
        .await
        .expect("first turn succeeds");

    // Change the preference mid-session.
    setting_service
        .update(&json!({ "replyLanguage": "en" }), None)
        .await
        .expect("update reply language");

    // Turn 2 on the same session picks up English.
    agent
        .run_turn(
            AgentTurnRequest::new(workspace.clone(), session_id, "anything else")
                .with_model(TEST_PROVIDER, TEST_MODEL),
        )
        .await
        .expect("second turn succeeds");

    // Clearing removes the key directly (mirrors `platform.setReplyLanguage("")`).
    let settings_file = setting_service.settings_file().to_path_buf();
    let mut stored: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&settings_file).expect("read settings"))
            .expect("parse settings");
    stored
        .as_object_mut()
        .expect("settings object")
        .remove("replyLanguage");
    std::fs::write(
        &settings_file,
        serde_json::to_string_pretty(&stored).expect("serialize settings"),
    )
    .expect("write settings");

    // Turn 3 on the same session: cleared preference injects no language rules.
    agent
        .run_turn(
            AgentTurnRequest::new(workspace.clone(), session_id, "third turn")
                .with_model(TEST_PROVIDER, TEST_MODEL),
        )
        .await
        .expect("third turn succeeds");

    let requests = server.finish().await;
    assert_eq!(requests.len(), 3);

    let first = request_text(&requests[0]);
    assert!(first.contains("# Reply Language"), "first request: {first}");
    assert!(first.contains("preferred reply language is: 简体中文"));
    assert!(first.contains("Never switch to another language mid-response"));
    assert!(first.contains("Always write all user-facing prose in 简体中文"));
    assert!(first.contains("before, between, and after tool calls"));

    let second = request_text(&requests[1]);
    assert!(second.contains("preferred reply language is: English"));
    assert!(second.contains("Always write all user-facing prose in English"));
    assert!(!second.contains("preferred reply language is: 简体中文"));
    assert!(!second.contains("Always write all user-facing prose in 简体中文"));

    let third = request_text(&requests[2]);
    assert!(
        !third.contains("# Reply Language"),
        "third request: {third}"
    );
    assert!(!third.contains("preferred reply language is:"));
    assert!(!third.contains("Always write all user-facing prose in"));
}
