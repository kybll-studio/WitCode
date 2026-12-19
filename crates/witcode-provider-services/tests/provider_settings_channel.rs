mod support;

use std::sync::Arc;
use std::time::Duration;

use serde_json::json;
use support::{
    args, build_services, find_model, find_provider, read_json, recv_event, test_paths, to_json,
    Harness, TempDir,
};
use witcode_provider_services::channels::register_provider_settings_channel;
use witcode_provider_services::{
    ProviderRuntime, ProviderSettingsChannel, ProviderSettingsService,
};
use witcode_rpc::{EventListener, ServerChannel, Value};

const FAKE_API_KEY: &str = "test-key-not-real";

fn err_text(result: Result<Value, witcode_rpc::Error>) -> String {
    match result {
        Ok(value) => panic!("expected error, got {value:?}"),
        Err(error) => error.to_string(),
    }
}

async fn create_local_provider_with_endpoint(
    channel: &witcode_rpc::Channel,
    provider_name: &str,
) -> String {
    let created = to_json(
        &channel
            .call(
                "createPersonalProvider",
                args(vec![json!({ "providerName": provider_name })]),
            )
            .await
            .expect("create provider"),
    );
    let provider_id = created["providerId"]
        .as_str()
        .expect("providerId")
        .to_string();
    channel
        .call(
            "savePersonalProviderOverlay",
            args(vec![
                json!(provider_id),
                json!({
                    "api": {
                        "type": "anthropic-messages",
                        "baseUrl": "https://example.invalid/v1"
                    },
                    "access": { "type": "api-key", "apiKey": FAKE_API_KEY }
                }),
            ]),
        )
        .await
        .expect("save overlay");
    provider_id
}

#[tokio::test]
async fn provider_settings_get_view_unknown_methods_and_event_errors() {
    let dir = TempDir::new("settings-view");
    let services = build_services(test_paths(dir.path()));
    let harness = Harness::new(Duration::from_millis(200)).await;
    register_provider_settings_channel(&harness.server, Arc::clone(&services.provider_settings));
    let channel = harness
        .client
        .get_channel(ProviderSettingsChannel::channel_name());

    let view = to_json(
        &channel
            .call("getView", args(vec![]))
            .await
            .expect("getView"),
    );
    assert_eq!(view["revision"], 1);
    let templates = view["providerTemplates"].as_array().expect("templates");
    assert_eq!(templates.len(), 37);
    assert_eq!(templates[0]["templateId"], "zai-api");
    assert!(templates[0]["templateNameMap"].is_object());
    assert!(templates[0]["config"].is_object());

    assert_eq!(view["providerOrder"], json!([]));
    let providers = view["providers"].as_array().expect("providers");
    assert_eq!(providers.len(), 6);
    for provider in providers {
        assert_eq!(provider["enabled"], true);
        assert_eq!(provider["executable"], false);
        assert!(provider.get("templateConfig").is_none());
        assert!(provider.get("personalConfig").is_none());
        let models = provider["models"].as_array().expect("models");
        assert!(!models.is_empty());
        for model in models {
            assert_eq!(model["kind"], "candidate");
            assert_eq!(model["builtin"], true);
            assert_eq!(model["enabled"], true);
            assert_eq!(model["executable"], false);
            assert_eq!(model["selectable"], false);
            assert_eq!(model["issues"], json!([]));
        }
    }
    let zai = find_provider(&view, "account:zai-start-plan");
    assert_eq!(zai["providerName"], "Start Plan");
    let glm = find_model(zai, "GLM-5.4");
    assert_eq!(glm["kind"], "candidate");
    assert_eq!(glm["builtin"], true);
    // Hidden account providers are not exposed in the settings view.
    assert!(view["providers"]
        .as_array()
        .unwrap()
        .iter()
        .all(|provider| provider["providerId"] != "account:zai-offpeak-idle-plan"));

    // Unknown method error text matches upstream ProxyChannel.
    let message = err_text(channel.call("nope", args(vec![])).await);
    assert_eq!(message, "Method not found: nope");

    // Missing required positional args and invalid booleans.
    let message = err_text(channel.call("refresh", args(vec![])).await);
    assert_eq!(message, "Missing argument: reason");
    let message = err_text(
        channel
            .call(
                "setPersonalModelEnabled",
                args(vec![json!("p"), json!("m"), json!("yes")]),
            )
            .await,
    );
    assert_eq!(message, "Model enabled 必须是 boolean");
    let message = err_text(
        channel
            .call(
                "createPersonalProvider",
                args(vec![json!({ "templateId": 42 })]),
            )
            .await,
    );
    assert_eq!(message, "templateId must be a string");

    // Unknown event errors are verified directly at the ServerChannel level.
    let raw = ProviderSettingsChannel::new(Arc::clone(&services.provider_settings));
    let ctx: Arc<String> = Arc::new("test-ctx".to_string());
    let listener: EventListener = Arc::new(|_| {});
    match raw.listen(ctx, "nope", Value::Undefined, listener) {
        Ok(_) => panic!("unknown event must fail"),
        Err(error) => assert_eq!(error.to_string(), "Event not found: nope"),
    }
}

#[tokio::test]
async fn personal_provider_crud_overlay_validation_reorder_and_persistence() {
    let dir = TempDir::new("settings-providers");
    let paths = test_paths(dir.path());
    let services = build_services(paths.clone());
    let harness = Harness::new(Duration::from_millis(200)).await;
    register_provider_settings_channel(&harness.server, Arc::clone(&services.provider_settings));
    let channel = harness
        .client
        .get_channel(ProviderSettingsChannel::channel_name());

    // Create a provider without template.
    let created = to_json(
        &channel
            .call(
                "createPersonalProvider",
                args(vec![json!({ "providerName": "Local One" })]),
            )
            .await
            .expect("create provider"),
    );
    assert_eq!(created["providerId"], "new-provider");
    let view = &created["view"];
    assert_eq!(view["revision"], 2);
    assert_eq!(view["providerOrder"], json!(["new-provider"]));
    let provider = find_provider(view, "new-provider");
    assert_eq!(provider["providerName"], "Local One");
    assert_eq!(provider["enabled"], true);
    assert_eq!(provider["executable"], false);
    assert_eq!(provider["personalConfig"]["group"], "standard-personal");
    assert_eq!(provider["personalConfig"]["access"]["type"], "api-key");
    assert_eq!(provider["personalConfig"]["personalModelIds"], json!([]));
    assert_eq!(provider["personalConfig"]["modelOrder"], json!([]));
    assert_eq!(provider["models"], json!([]));

    // Duplicate label gets a numeric suffix.
    let created_second = to_json(
        &channel
            .call(
                "createPersonalProvider",
                args(vec![json!({ "providerName": "Local One" })]),
            )
            .await
            .expect("create second provider"),
    );
    assert_eq!(created_second["providerId"], "new-provider-2");
    assert_eq!(
        find_provider(&created_second["view"], "new-provider-2")["providerName"],
        "Local One 2"
    );

    // Unknown template and forbidden initialConfig fields.
    let message = err_text(
        channel
            .call(
                "createPersonalProvider",
                args(vec![json!({ "templateId": "missing-template" })]),
            )
            .await,
    );
    assert_eq!(message, "Provider Template 不存在: missing-template");
    let message = err_text(
        channel
            .call(
                "createPersonalProvider",
                args(vec![
                    json!({ "initialConfig": { "group": "standard-personal" } }),
                ]),
            )
            .await,
    );
    assert_eq!(message, "initialConfig 不能包含 group");

    // Template provider inherits built-in models.
    let created_template = to_json(
        &channel
            .call(
                "createPersonalProvider",
                args(vec![json!({ "templateId": "zai-api", "locale": "zh-CN" })]),
            )
            .await
            .expect("create template provider"),
    );
    assert_eq!(created_template["providerId"], "zai-api");
    let template_view = &created_template["view"];
    let zai = find_provider(template_view, "zai-api");
    assert_eq!(zai["templateId"], "zai-api");
    assert_eq!(zai["providerName"], "Z.ai Coding Plan");
    assert_eq!(zai["executable"], false);
    assert_eq!(zai["templateConfig"]["api"]["type"], "anthropic-messages");
    let models = zai["models"].as_array().expect("template models");
    assert_eq!(models.len(), 3);
    assert_eq!(models[0]["modelId"], "GLM-5.4");
    assert_eq!(models[0]["builtin"], true);
    assert_eq!(models[0]["executable"], false);

    // Built-in template models cannot be renamed or deleted.
    let message = err_text(
        channel
            .call(
                "renamePersonalModel",
                args(vec![json!("zai-api"), json!("GLM-5.4"), json!("other")]),
            )
            .await,
    );
    assert_eq!(message, "Built-in Model 不能重命名: zai-api/GLM-5.4");
    let message = err_text(
        channel
            .call(
                "deletePersonalModel",
                args(vec![json!("zai-api"), json!("GLM-5.4")]),
            )
            .await,
    );
    assert_eq!(message, "Built-in Model 不能删除: zai-api/GLM-5.4");

    // Saving the API key overlay makes the template provider executable.
    let view = to_json(
        &channel
            .call(
                "savePersonalProviderOverlay",
                args(vec![
                    json!("zai-api"),
                    json!({
                        "access": {
                            "type": "zhipu-coding-plan-api-key",
                            "apiKey": FAKE_API_KEY
                        }
                    }),
                    json!({ "providerName": "My Z.ai" }),
                ]),
            )
            .await
            .expect("save overlay"),
    );
    let zai = find_provider(&view, "zai-api");
    assert_eq!(zai["providerName"], "My Z.ai");
    assert_eq!(zai["executable"], true);
    assert_eq!(zai["issues"], json!([]));
    assert_eq!(zai["personalConfig"]["access"]["apiKey"], FAKE_API_KEY);
    let glm = find_model(zai, "GLM-5.4");
    assert_eq!(glm["executable"], true);
    assert_eq!(glm["selectable"], true);
    assert_eq!(glm["issues"], json!([]));

    // Duplicate provider labels are rejected (case-insensitive).
    let message = err_text(
        channel
            .call(
                "savePersonalProviderOverlay",
                args(vec![
                    json!("new-provider-2"),
                    json!({}),
                    json!({ "providerName": "local one" }),
                ]),
            )
            .await,
    );
    assert_eq!(message, "Provider 名称已存在: local one");

    // Account provider protections.
    let message = err_text(
        channel
            .call(
                "savePersonalProviderOverlay",
                args(vec![
                    json!("account:zai-start-plan"),
                    json!({ "access": { "type": "api-key", "apiKey": FAKE_API_KEY } }),
                ]),
            )
            .await,
    );
    assert_eq!(
        message,
        "固定 Account Provider 的 Access 只能由 WitCode Built-in Config 声明: account:zai-start-plan"
    );
    let message = err_text(
        channel
            .call(
                "savePersonalProviderOverlay",
                args(vec![
                    json!("account:zai-start-plan"),
                    json!({}),
                    json!({ "enabled": false }),
                ]),
            )
            .await,
    );
    assert_eq!(
        message,
        "Account Provider 不允许禁用: account:zai-start-plan"
    );
    let message = err_text(
        channel
            .call(
                "savePersonalProviderOverlay",
                args(vec![json!("ghost-provider"), json!({})]),
            )
            .await,
    );
    assert_eq!(message, "Provider 不存在: ghost-provider");

    // Reorder personal providers: known ids first in requested order, then the
    // remaining personal ids; unknown ids are dropped.
    let view = to_json(
        &channel
            .call(
                "reorderPersonalProviders",
                args(vec![json!(["zai-api", "new-provider-2", "ghost"])]),
            )
            .await
            .expect("reorder providers"),
    );
    assert_eq!(
        view["providerOrder"],
        json!(["zai-api", "new-provider-2", "new-provider"])
    );

    // Result is persisted in provider_config.json under app_config_dir.
    let config_file = paths.provider_config_file();
    assert!(config_file.exists(), "provider_config.json must exist");
    let on_disk = read_json(&config_file);
    assert_eq!(on_disk["schemaVersion"], 1);
    assert_eq!(
        on_disk["config"]["providerOrder"],
        json!(["zai-api", "new-provider-2", "new-provider"])
    );
    let rules = on_disk["config"]["providerConfigRules"]["providerRules"]
        .as_array()
        .expect("persisted rules");
    assert_eq!(rules.len(), 3);
    let persisted_zai = rules
        .iter()
        .find(|rule| rule["providerId"] == "zai-api")
        .expect("persisted zai rule");
    assert_eq!(persisted_zai["providerName"], "My Z.ai");
    assert_eq!(persisted_zai["templateId"], "zai-api");
    assert_eq!(persisted_zai["config"]["access"]["apiKey"], FAKE_API_KEY);

    // A fresh runtime reads the persisted configuration back.
    let reloaded_runtime = ProviderRuntime::new(paths.clone()).expect("reload runtime");
    let reloaded_service = ProviderSettingsService::new(reloaded_runtime);
    let reloaded_view = reloaded_service.get_view().await.expect("reloaded view");
    assert_eq!(reloaded_view["revision"], 1);
    assert_eq!(
        reloaded_view["providerOrder"],
        json!(["zai-api", "new-provider-2", "new-provider"])
    );
    assert_eq!(
        find_provider(&reloaded_view, "zai-api")["providerName"],
        "My Z.ai"
    );
    assert_eq!(find_provider(&reloaded_view, "zai-api")["executable"], true);

    // Delete one provider removes it from order and persisted file.
    let view = to_json(
        &channel
            .call(
                "deletePersonalProvider",
                args(vec![json!("new-provider-2")]),
            )
            .await
            .expect("delete provider"),
    );
    assert_eq!(view["providerOrder"], json!(["zai-api", "new-provider"]));
    assert!(view["providers"]
        .as_array()
        .unwrap()
        .iter()
        .all(|provider| provider["providerId"] != "new-provider-2"));
    let on_disk = read_json(&config_file);
    assert_eq!(
        on_disk["config"]["providerOrder"],
        json!(["zai-api", "new-provider"])
    );
    let rules = on_disk["config"]["providerConfigRules"]["providerRules"]
        .as_array()
        .unwrap();
    assert_eq!(rules.len(), 2);
}

#[tokio::test]
async fn personal_model_crud_reorder_enable_rename_draft_and_delete() {
    let dir = TempDir::new("settings-models");
    let paths = test_paths(dir.path());
    let services = build_services(paths.clone());
    let harness = Harness::new(Duration::from_millis(200)).await;
    register_provider_settings_channel(&harness.server, Arc::clone(&services.provider_settings));
    let channel = harness
        .client
        .get_channel(ProviderSettingsChannel::channel_name());
    let provider_id = create_local_provider_with_endpoint(&channel, "Model Lab").await;
    assert_eq!(provider_id, "new-provider");

    // Add a model with a sparse overlay and recommended (smart) rules.
    let view = to_json(
        &channel
            .call(
                "addPersonalModel",
                args(vec![
                    json!(provider_id),
                    json!("custom-1"),
                    json!({ "properties": { "contextWindow": 64000 } }),
                    json!(true),
                ]),
            )
            .await
            .expect("add model"),
    );
    let provider = find_provider(&view, &provider_id);
    assert_eq!(provider["executable"], true);
    assert_eq!(
        provider["personalConfig"]["personalModelIds"],
        json!(["custom-1"])
    );
    assert_eq!(
        provider["personalConfig"]["modelOrder"],
        json!(["custom-1"])
    );
    let model = find_model(provider, "custom-1");
    assert_eq!(model["kind"], "candidate");
    assert_eq!(model["builtin"], false);
    assert_eq!(model["enabled"], true);
    assert_eq!(model["executable"], true);
    assert_eq!(model["selectable"], true);
    assert_eq!(model["issues"], json!([]));
    assert_eq!(model["useRecommendedConfig"], true);
    assert_eq!(model["personalExactConfig"]["enabled"], true);
    assert_eq!(
        model["personalExactConfig"]["properties"]["contextWindow"],
        64000
    );
    assert_eq!(
        model["effectiveConfig"]["properties"]["contextWindow"],
        64000
    );
    assert_eq!(
        model["effectiveConfig"]["optionSpecs"]["reasoningLevel"]["values"],
        json!(["disabled", "enabled"])
    );
    assert_eq!(
        model["effectiveConfig"]["optionSpecs"]["maxOutputTokens"]["max"],
        128000
    );

    // A second model without an explicit useRecommendedConfig flag defaults to
    // smart rules as well.
    let view = to_json(
        &channel
            .call(
                "addPersonalModel",
                args(vec![json!(provider_id), json!("custom-2"), json!({})]),
            )
            .await
            .expect("add second model"),
    );
    let provider = find_provider(&view, &provider_id);
    assert_eq!(
        provider["personalConfig"]["personalModelIds"],
        json!(["custom-1", "custom-2"])
    );
    let second = find_model(provider, "custom-2");
    assert_eq!(second["enabled"], true);
    assert_eq!(second["executable"], true);
    assert_eq!(second["useRecommendedConfig"], true);

    // Duplicate and invalid model inputs.
    let message = err_text(
        channel
            .call(
                "addPersonalModel",
                args(vec![json!(provider_id), json!("custom-1"), json!({})]),
            )
            .await,
    );
    assert_eq!(message, "Model 已存在: new-provider/custom-1");
    let message = err_text(
        channel
            .call(
                "addPersonalModel",
                args(vec![
                    json!(provider_id),
                    json!("bad-model"),
                    json!({ "bogus": 1 }),
                ]),
            )
            .await,
    );
    assert_eq!(message, "ModelConfig: 无法识别的字段 bogus");
    let message = err_text(
        channel
            .call(
                "addPersonalModel",
                args(vec![
                    json!(provider_id),
                    json!("bad-flag"),
                    json!({}),
                    json!("yes"),
                ]),
            )
            .await,
    );
    assert_eq!(message, "useRecommendedConfig must be a boolean");
    let message = err_text(
        channel
            .call(
                "addPersonalModel",
                args(vec![json!(provider_id), json!("   "), json!({})]),
            )
            .await,
    );
    assert_eq!(message, "modelId 不能为空");

    // Toggle enabled state.
    let view = to_json(
        &channel
            .call(
                "setPersonalModelEnabled",
                args(vec![json!(provider_id), json!("custom-1"), json!(false)]),
            )
            .await
            .expect("disable model"),
    );
    let model = find_model(find_provider(&view, &provider_id), "custom-1");
    assert_eq!(model["enabled"], false);
    assert_eq!(model["executable"], false);
    assert_eq!(model["selectable"], false);
    let view = to_json(
        &channel
            .call(
                "setPersonalModelEnabled",
                args(vec![json!(provider_id), json!("custom-1"), json!(true)]),
            )
            .await
            .expect("enable model"),
    );
    let model = find_model(find_provider(&view, &provider_id), "custom-1");
    assert_eq!(model["enabled"], true);
    assert_eq!(model["executable"], true);
    let message = err_text(
        channel
            .call(
                "setPersonalModelEnabled",
                args(vec![json!(provider_id), json!("ghost"), json!(true)]),
            )
            .await,
    );
    assert_eq!(message, "Model 不存在: new-provider/ghost");

    // Reorder models: requested known ids first, the rest keep personal order.
    let view = to_json(
        &channel
            .call(
                "reorderPersonalModels",
                args(vec![json!(provider_id), json!(["custom-2", "ghost"])]),
            )
            .await
            .expect("reorder models"),
    );
    let provider = find_provider(&view, &provider_id);
    assert_eq!(
        provider["personalConfig"]["modelOrder"],
        json!(["custom-2", "custom-1"])
    );
    let order: Vec<&str> = provider["models"]
        .as_array()
        .unwrap()
        .iter()
        .map(|model| model["modelId"].as_str().unwrap())
        .collect();
    assert_eq!(order, vec!["custom-2", "custom-1"]);

    // Rename a personal model keeps membership, order and exact rule.
    let view = to_json(
        &channel
            .call(
                "renamePersonalModel",
                args(vec![
                    json!(provider_id),
                    json!("custom-2"),
                    json!("renamed-2"),
                ]),
            )
            .await
            .expect("rename model"),
    );
    let provider = find_provider(&view, &provider_id);
    assert_eq!(
        provider["personalConfig"]["personalModelIds"],
        json!(["custom-1", "renamed-2"])
    );
    assert_eq!(
        provider["personalConfig"]["modelOrder"],
        json!(["renamed-2", "custom-1"])
    );
    let renamed = find_model(provider, "renamed-2");
    assert_eq!(renamed["builtin"], false);
    assert_eq!(renamed["enabled"], true);
    assert_eq!(renamed["personalExactConfig"]["enabled"], true);
    assert!(provider["models"]
        .as_array()
        .unwrap()
        .iter()
        .all(|model| model["modelId"] != "custom-2"));

    // Renaming to the same id is a no-op; renaming a missing model fails.
    let view_same = to_json(
        &channel
            .call(
                "renamePersonalModel",
                args(vec![
                    json!(provider_id),
                    json!("renamed-2"),
                    json!("renamed-2"),
                ]),
            )
            .await
            .expect("rename same id"),
    );
    assert_eq!(
        find_model(find_provider(&view_same, &provider_id), "renamed-2")["enabled"],
        true
    );
    let message = err_text(
        channel
            .call(
                "renamePersonalModel",
                args(vec![json!(provider_id), json!("ghost"), json!("other")]),
            )
            .await,
    );
    assert_eq!(message, "Personal Model 不存在: new-provider/ghost");

    // savePersonalModelDraft checks basedOnRevision before anything else.
    let current_revision = view["revision"].as_i64().expect("view revision");
    let message = err_text(
        channel
            .call(
                "savePersonalModelDraft",
                args(vec![json!({
                    "providerId": provider_id,
                    "originalModelId": "custom-1",
                    "nextModelId": "custom-1",
                    "personalConfig": { "properties": { "contextWindow": 32000 } },
                    "basedOnRevision": current_revision - 1
                })]),
            )
            .await,
    );
    assert_eq!(
        message,
        format!(
            "Provider Settings revision conflict: expected {}, current {}",
            current_revision - 1,
            current_revision
        )
    );

    // Missing personalConfig / wrong revision type are argument errors.
    let message = err_text(
        channel
            .call(
                "savePersonalModelDraft",
                args(vec![json!({
                    "providerId": provider_id,
                    "originalModelId": "custom-1",
                    "nextModelId": "custom-1",
                    "basedOnRevision": current_revision
                })]),
            )
            .await,
    );
    assert_eq!(message, "Missing argument: personalConfig");
    let message = err_text(
        channel
            .call(
                "savePersonalModelDraft",
                args(vec![json!({
                    "providerId": provider_id,
                    "originalModelId": "custom-1",
                    "nextModelId": "custom-1",
                    "personalConfig": {},
                    "basedOnRevision": "1"
                })]),
            )
            .await,
    );
    assert_eq!(message, "basedOnRevision must be an integer");

    // Draft error order: invalid personalConfig is reported after the revision
    // check passed.
    let message = err_text(
        channel
            .call(
                "savePersonalModelDraft",
                args(vec![json!({
                    "providerId": provider_id,
                    "originalModelId": "custom-1",
                    "nextModelId": "custom-1",
                    "personalConfig": { "bogus": 1 },
                    "basedOnRevision": current_revision
                })]),
            )
            .await,
    );
    assert_eq!(message, "ModelConfig: 无法识别的字段 bogus");
    let message = err_text(
        channel
            .call(
                "savePersonalModelDraft",
                args(vec![json!({
                    "providerId": provider_id,
                    "originalModelId": "ghost",
                    "nextModelId": "ghost",
                    "personalConfig": {},
                    "basedOnRevision": current_revision
                })]),
            )
            .await,
    );
    assert_eq!(message, "Model 不存在: new-provider/ghost");

    // Valid draft with rename + smart config.
    let view = to_json(
        &channel
            .call(
                "savePersonalModelDraft",
                args(vec![json!({
                    "providerId": provider_id,
                    "originalModelId": "custom-1",
                    "nextModelId": "custom-1-renamed",
                    "personalConfig": {
                        "properties": {
                            "contextWindow": 32000,
                            "inputFormat": { "supportsImage": true }
                        }
                    },
                    "useRecommendedConfig": true,
                    "basedOnRevision": current_revision
                })]),
            )
            .await
            .expect("save draft"),
    );
    let provider = find_provider(&view, &provider_id);
    assert_eq!(
        provider["personalConfig"]["personalModelIds"],
        json!(["custom-1-renamed", "renamed-2"])
    );
    assert_eq!(
        provider["personalConfig"]["modelOrder"],
        json!(["renamed-2", "custom-1-renamed"])
    );
    let drafted = find_model(provider, "custom-1-renamed");
    assert_eq!(drafted["enabled"], true);
    assert_eq!(drafted["executable"], true);
    assert_eq!(drafted["useRecommendedConfig"], true);
    assert_eq!(
        drafted["effectiveConfig"]["properties"]["contextWindow"],
        32000
    );
    assert_eq!(
        drafted["effectiveConfig"]["properties"]["inputFormat"]["supportsImage"],
        true
    );
    assert!(provider["models"]
        .as_array()
        .unwrap()
        .iter()
        .all(|model| model["modelId"] != "custom-1"));

    // Saving an empty smart draft drops the personal exact rule again.
    let view = to_json(
        &channel
            .call(
                "savePersonalModelDraft",
                args(vec![json!({
                    "providerId": provider_id,
                    "originalModelId": "renamed-2",
                    "nextModelId": "renamed-2",
                    "personalConfig": {},
                    "useRecommendedConfig": true,
                    "basedOnRevision": view["revision"]
                })]),
            )
            .await
            .expect("save empty draft"),
    );
    let provider = find_provider(&view, &provider_id);
    let reset = find_model(provider, "renamed-2");
    assert!(reset.get("personalExactConfig").is_none());
    assert!(reset.get("useRecommendedConfig").is_none());
    assert_eq!(reset["enabled"], true);
    assert_eq!(reset["executable"], true);

    // Persisted file reflects the model rules.
    let on_disk = read_json(&paths.provider_config_file());
    let smart_rules = on_disk["config"]["modelConfigRules"]["providerModelRules"]
        .as_array()
        .expect("smart rules");
    assert_eq!(smart_rules.len(), 1);
    assert_eq!(smart_rules[0]["modelId"], "custom-1-renamed");
    assert_eq!(
        smart_rules[0]["config"]["properties"]["contextWindow"],
        32000
    );

    // Delete the personal model removes membership, order and exact rule.
    let view = to_json(
        &channel
            .call(
                "deletePersonalModel",
                args(vec![json!(provider_id), json!("custom-1-renamed")]),
            )
            .await
            .expect("delete model"),
    );
    let provider = find_provider(&view, &provider_id);
    assert_eq!(
        provider["personalConfig"]["personalModelIds"],
        json!(["renamed-2"])
    );
    assert_eq!(
        provider["personalConfig"]["modelOrder"],
        json!(["renamed-2"])
    );
    let on_disk = read_json(&paths.provider_config_file());
    assert_eq!(
        on_disk["config"]["modelConfigRules"]["providerModelRules"]
            .as_array()
            .unwrap()
            .len(),
        0
    );
}

#[tokio::test]
async fn delete_personal_model_rejects_missing_and_builtin_models() {
    let dir = TempDir::new("settings-delete-model");
    let paths = test_paths(dir.path());
    let services = build_services(paths.clone());
    let harness = Harness::new(Duration::from_millis(200)).await;
    register_provider_settings_channel(&harness.server, Arc::clone(&services.provider_settings));
    let channel = harness
        .client
        .get_channel(ProviderSettingsChannel::channel_name());
    let provider_id = create_local_provider_with_endpoint(&channel, "Delete Lab").await;
    channel
        .call(
            "addPersonalModel",
            args(vec![json!(provider_id), json!("temp-model"), json!({})]),
        )
        .await
        .expect("add model");
    channel
        .call(
            "deletePersonalModel",
            args(vec![json!(provider_id), json!("temp-model")]),
        )
        .await
        .expect("delete model");
    let message = err_text(
        channel
            .call(
                "deletePersonalModel",
                args(vec![json!(provider_id), json!("temp-model")]),
            )
            .await,
    );
    assert_eq!(message, "Personal Model 不存在: new-provider/temp-model");
}

#[tokio::test]
async fn resolve_model_config_simple_and_draft_and_refresh_reloads_external_file() {
    let dir = TempDir::new("settings-resolve");
    let paths = test_paths(dir.path());
    let services = build_services(paths.clone());
    let harness = Harness::new(Duration::from_millis(200)).await;
    register_provider_settings_channel(&harness.server, Arc::clone(&services.provider_settings));
    let channel = harness
        .client
        .get_channel(ProviderSettingsChannel::channel_name());
    let provider_id = create_local_provider_with_endpoint(&channel, "Resolve Lab").await;

    // Unknown provider.
    let message = err_text(
        channel
            .call(
                "resolveModelConfig",
                args(vec![json!({ "providerId": "ghost", "modelId": "m" })]),
            )
            .await,
    );
    assert_eq!(message, "Provider 不存在: ghost");

    // Simple variant resolves from built-in rules only.
    let simple = to_json(
        &channel
            .call(
                "resolveModelConfig",
                args(vec![
                    json!({ "providerId": provider_id, "modelId": "probe-model" }),
                ]),
            )
            .await
            .expect("resolve simple"),
    );
    assert_eq!(simple["inheritedConfig"], simple["effectiveConfig"]);
    assert_eq!(simple["issues"], json!([]));
    assert_eq!(simple["effectiveConfig"]["enabled"], true);
    assert_eq!(
        simple["effectiveConfig"]["optionSpecs"]["reasoningLevel"]["values"],
        json!(["disabled", "enabled"])
    );

    // Draft variant overlays the personal config on top of inherited rules.
    let draft = to_json(
        &channel
            .call(
                "resolveModelConfig",
                args(vec![json!({
                    "providerId": provider_id,
                    "originalModelId": "probe-model",
                    "modelId": "probe-model",
                    "personalConfig": { "properties": { "contextWindow": 32000 } }
                })]),
            )
            .await
            .expect("resolve draft"),
    );
    assert_eq!(draft["issues"], json!([]));
    assert_eq!(draft["inheritedConfig"], simple["inheritedConfig"]);
    assert_ne!(
        draft["inheritedConfig"]["properties"]["contextWindow"],
        32000
    );
    assert_eq!(
        draft["effectiveConfig"]["properties"]["contextWindow"],
        32000
    );

    // Invalid sparse draft config is rejected during parsing.
    let message = err_text(
        channel
            .call(
                "resolveModelConfig",
                args(vec![json!({
                    "providerId": provider_id,
                    "originalModelId": "probe-model",
                    "modelId": "probe-model",
                    "personalConfig": { "bogus": true }
                })]),
            )
            .await,
    );
    assert_eq!(message, "ModelConfig: 无法识别的字段 bogus");

    // External edits to provider_config.json are picked up by refresh().
    let before = to_json(
        &channel
            .call("getView", args(vec![]))
            .await
            .expect("view before refresh"),
    );
    let config_file = paths.provider_config_file();
    let mut on_disk = read_json(&config_file);
    on_disk["config"]["defaultModelSelection"] = json!({
        "providerId": provider_id,
        "modelId": "probe-model",
        "options": { "reasoningLevel": "enabled" }
    });
    std::fs::write(
        &config_file,
        serde_json::to_string_pretty(&on_disk).expect("encode config"),
    )
    .expect("write external config");
    let after = to_json(
        &channel
            .call("refresh", args(vec![json!("external-change")]))
            .await
            .expect("refresh"),
    );
    assert_eq!(
        after["revision"].as_i64().unwrap(),
        before["revision"].as_i64().unwrap() + 1
    );
    // Refreshing again without changes keeps the same revision.
    let again = to_json(
        &channel
            .call("refresh", args(vec![json!("no-change")]))
            .await
            .expect("refresh no change"),
    );
    assert_eq!(again["revision"], after["revision"]);
    let selection = services
        .runtime
        .current_snapshot()
        .expect("snapshot")
        .personal
        .default_model_selection
        .clone()
        .expect("default selection loaded");
    assert_eq!(selection.provider_id, provider_id);
    assert_eq!(selection.model_id, "probe-model");
    assert_eq!(selection.reasoning_level(), Some("enabled"));
}

#[tokio::test]
async fn provider_settings_on_did_change_emits_views_for_mutations() {
    let dir = TempDir::new("settings-events");
    let paths = test_paths(dir.path());
    let services = build_services(paths.clone());
    let harness = Harness::new(Duration::from_millis(200)).await;
    register_provider_settings_channel(&harness.server, Arc::clone(&services.provider_settings));
    let channel = harness
        .client
        .get_channel(ProviderSettingsChannel::channel_name());
    // Start the runtime first so the subscription only sees mutation events.
    channel
        .call("getView", args(vec![]))
        .await
        .expect("initial getView");

    let mut subscription = channel
        .listen("onDidChange", args(vec![]))
        .await
        .expect("listen onDidChange");

    let created = to_json(
        &channel
            .call(
                "createPersonalProvider",
                args(vec![json!({ "providerName": "Events" })]),
            )
            .await
            .expect("create provider"),
    );
    let event = recv_event(&mut subscription, 2).await;
    assert_eq!(event, created["view"]);
    assert_eq!(event["revision"], 2);
    assert_eq!(event["providerOrder"], json!(["new-provider"]));

    // A second provider emits another changed view with an increased revision.
    let created_second = to_json(
        &channel
            .call(
                "createPersonalProvider",
                args(vec![json!({ "providerName": "Events Two" })]),
            )
            .await
            .expect("create second provider"),
    );
    let event = recv_event(&mut subscription, 2).await;
    assert_eq!(event, created_second["view"]);
    assert_eq!(event["revision"], 3);

    // Deleting a provider emits another changed view.
    let _ = channel
        .call("deletePersonalProvider", args(vec![json!("new-provider")]))
        .await
        .expect("delete provider");
    let event = recv_event(&mut subscription, 2).await;
    assert_eq!(event["revision"], 4);
    assert_eq!(event["providerOrder"], json!(["new-provider-2"]));

    subscription.dispose();
}
