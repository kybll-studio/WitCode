mod support;

use std::sync::Arc;
use std::time::Duration;

use serde_json::json;
use support::{
    args, build_services, find_provider_in_selection, read_json, recv_event, test_paths, to_json,
    Harness, TempDir,
};
use witcode_provider_services::channels::{
    register_model_selection_channel, register_provider_settings_channel,
};
use witcode_provider_services::{ModelSelectionChannel, ProviderSettingsChannel};
use witcode_rpc::{EventListener, ServerChannel, Value};

const FAKE_API_KEY: &str = "test-key-not-real";

fn err_text(result: Result<Value, witcode_rpc::Error>) -> String {
    match result {
        Ok(value) => panic!("expected error, got {value:?}"),
        Err(error) => error.to_string(),
    }
}

async fn add_executable_model(
    settings_channel: &witcode_rpc::Channel,
    model_id: &str,
    config: serde_json::Value,
) -> String {
    let created = to_json(
        &settings_channel
            .call(
                "createPersonalProvider",
                args(vec![json!({ "providerName": "Selection Lab" })]),
            )
            .await
            .expect("create provider"),
    );
    let provider_id = created["providerId"]
        .as_str()
        .expect("providerId")
        .to_string();
    settings_channel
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
    settings_channel
        .call(
            "addPersonalModel",
            args(vec![
                json!(provider_id),
                json!(model_id),
                config,
                json!(true),
            ]),
        )
        .await
        .expect("add model");
    provider_id
}

#[tokio::test]
async fn model_selection_get_view_initial_and_argument_errors() {
    let dir = TempDir::new("selection-initial");
    let services = build_services(test_paths(dir.path()));
    let harness = Harness::new(Duration::from_millis(200)).await;
    register_model_selection_channel(&harness.server, Arc::clone(&services.model_selection));
    let channel = harness
        .client
        .get_channel(ModelSelectionChannel::channel_name());

    let view = to_json(
        &channel
            .call("getView", args(vec![]))
            .await
            .expect("getView"),
    );
    assert_eq!(view["revision"], 1);
    assert_eq!(view["providers"], json!([]));
    assert!(view.get("preferredSelection").is_none());
    assert!(view.get("effectiveSelection").is_none());
    assert!(view.get("selectionIssue").is_none());

    // `null` and `undefined` inputs mean "no input".
    let view_null = to_json(
        &channel
            .call("getView", args(vec![json!(null)]))
            .await
            .expect("getView null"),
    );
    assert_eq!(view_null, view);

    // Empty object input is a real input with no selection.
    let view_input = to_json(
        &channel
            .call("getView", args(vec![json!({})]))
            .await
            .expect("getView empty input"),
    );
    assert_eq!(view_input["revision"], 1);
    assert_eq!(view_input["effectiveSelection"], json!(null));
    assert_eq!(view_input["selectionIssue"], "selection-missing");

    // Unknown method and unknown event.
    let message = err_text(channel.call("nope", args(vec![])).await);
    assert_eq!(message, "Method not found: nope");
    let raw = ModelSelectionChannel::new(Arc::clone(&services.model_selection));
    let ctx: Arc<String> = Arc::new("test-ctx".to_string());
    let listener: EventListener = Arc::new(|_| {});
    match raw.listen(ctx, "nope", Value::Undefined, listener) {
        Ok(_) => panic!("unknown event must fail"),
        Err(error) => assert_eq!(error.to_string(), "Event not found: nope"),
    }

    // Invalid input shapes.
    let message = err_text(channel.call("getView", args(vec![json!("bad")])).await);
    assert_eq!(message, "input must be an object");
    let message = err_text(
        channel
            .call(
                "getView",
                args(vec![json!({ "selection": { "providerId": "p" } })]),
            )
            .await,
    );
    assert_eq!(message, "model selection modelId is required");
    let message = err_text(
        channel
            .call(
                "getView",
                args(vec![json!({
                    "selection": { "providerId": "p", "modelId": "m", "extra": 1 }
                })]),
            )
            .await,
    );
    assert_eq!(message, "unexpected model selection field `extra`");
}

#[tokio::test]
async fn model_selection_exposes_executable_providers_and_validates_effective_selection() {
    let dir = TempDir::new("selection-effective");
    let services = build_services(test_paths(dir.path()));
    let harness = Harness::new(Duration::from_millis(200)).await;
    register_provider_settings_channel(&harness.server, Arc::clone(&services.provider_settings));
    register_model_selection_channel(&harness.server, Arc::clone(&services.model_selection));
    let settings_channel = harness
        .client
        .get_channel(ProviderSettingsChannel::channel_name());
    let selection_channel = harness
        .client
        .get_channel(ModelSelectionChannel::channel_name());

    let provider_id = add_executable_model(
        &settings_channel,
        "custom-1",
        json!({ "properties": { "contextWindow": 64000 } }),
    )
    .await;
    assert_eq!(provider_id, "new-provider");

    let view = to_json(
        &selection_channel
            .call("getView", args(vec![]))
            .await
            .expect("getView"),
    );
    let providers = view["providers"].as_array().expect("providers");
    assert_eq!(providers.len(), 1);
    let provider = find_provider_in_selection(&view, &provider_id);
    assert_eq!(provider["providerName"], "Selection Lab");
    assert_eq!(provider["config"]["group"], "standard-personal");
    assert_eq!(provider["config"]["api"]["type"], "anthropic-messages");
    assert_eq!(
        provider["config"]["api"]["baseUrl"],
        "https://example.invalid/v1"
    );
    assert!(provider["config"].get("visibility").is_none());
    let models = provider["models"].as_array().expect("models");
    assert_eq!(models.len(), 1);
    assert_eq!(models[0]["modelId"], "custom-1");
    assert_eq!(models[0]["config"]["enabled"], true);
    assert_eq!(models[0]["config"]["properties"]["contextWindow"], 64000);
    assert_eq!(
        models[0]["config"]["optionSpecs"]["reasoningLevel"]["values"],
        json!(["disabled", "enabled"])
    );
    assert_eq!(
        models[0]["config"]["optionSpecs"]["maxOutputTokens"]["max"],
        128000
    );

    // Fallback preferred selection picks the last reasoning level.
    assert_eq!(
        view["preferredSelection"],
        json!({
            "providerId": "new-provider",
            "modelId": "custom-1",
            "options": { "reasoningLevel": "enabled" }
        })
    );

    // Valid selection with supported reasoning level.
    let valid = to_json(
        &selection_channel
            .call(
                "getView",
                args(vec![json!({
                    "selection": {
                        "providerId": "new-provider",
                        "modelId": "custom-1",
                        "options": { "reasoningLevel": "disabled" }
                    }
                })]),
            )
            .await
            .expect("valid input view"),
    );
    assert_eq!(
        valid["effectiveSelection"],
        json!({
            "providerId": "new-provider",
            "modelId": "custom-1",
            "options": { "reasoningLevel": "disabled" }
        })
    );
    assert!(valid.get("selectionIssue").is_none());

    // Missing reasoning level keeps the identity but reports the issue.
    let missing_level = to_json(
        &selection_channel
            .call(
                "getView",
                args(vec![json!({
                    "selection": { "providerId": "new-provider", "modelId": "custom-1" }
                })]),
            )
            .await
            .expect("missing level view"),
    );
    assert_eq!(
        missing_level["effectiveSelection"],
        json!({ "providerId": "new-provider", "modelId": "custom-1" })
    );
    assert_eq!(missing_level["selectionIssue"], "reasoning-level-missing");

    // Unsupported reasoning level drops the option and reports the issue.
    let unsupported = to_json(
        &selection_channel
            .call(
                "getView",
                args(vec![json!({
                    "selection": {
                        "providerId": "new-provider",
                        "modelId": "custom-1",
                        "options": { "reasoningLevel": "turbo" }
                    }
                })]),
            )
            .await
            .expect("unsupported level view"),
    );
    assert_eq!(
        unsupported["effectiveSelection"],
        json!({ "providerId": "new-provider", "modelId": "custom-1" })
    );
    assert_eq!(
        unsupported["selectionIssue"],
        "reasoning-level-not-supported"
    );
    // Preferred selection is independent of the input branch.
    assert_eq!(
        unsupported["preferredSelection"],
        view["preferredSelection"]
    );

    // Unknown provider / unknown model.
    let unknown_provider = to_json(
        &selection_channel
            .call(
                "getView",
                args(vec![json!({
                    "selection": {
                        "providerId": "ghost",
                        "modelId": "custom-1",
                        "options": { "reasoningLevel": "enabled" }
                    }
                })]),
            )
            .await
            .expect("unknown provider view"),
    );
    assert_eq!(unknown_provider["effectiveSelection"], json!(null));
    assert_eq!(unknown_provider["selectionIssue"], "provider-not-found");
    let unknown_model = to_json(
        &selection_channel
            .call(
                "getView",
                args(vec![json!({
                    "selection": {
                        "providerId": "new-provider",
                        "modelId": "ghost",
                        "options": { "reasoningLevel": "enabled" }
                    }
                })]),
            )
            .await
            .expect("unknown model view"),
    );
    assert_eq!(unknown_model["effectiveSelection"], json!(null));
    assert_eq!(unknown_model["selectionIssue"], "model-not-found");
}

#[tokio::test]
async fn model_selection_on_did_change_and_configured_default_refresh() {
    let dir = TempDir::new("selection-events");
    let paths = test_paths(dir.path());
    let services = build_services(paths.clone());
    let harness = Harness::new(Duration::from_millis(200)).await;
    register_provider_settings_channel(&harness.server, Arc::clone(&services.provider_settings));
    register_model_selection_channel(&harness.server, Arc::clone(&services.model_selection));
    let settings_channel = harness
        .client
        .get_channel(ProviderSettingsChannel::channel_name());
    let selection_channel = harness
        .client
        .get_channel(ModelSelectionChannel::channel_name());

    let provider_id = add_executable_model(&settings_channel, "custom-1", json!({})).await;
    let before = to_json(
        &selection_channel
            .call("getView", args(vec![]))
            .await
            .expect("initial selection view"),
    );
    let before_revision = before["revision"].as_i64().expect("revision");

    // Listen for model-selection view changes driven by provider-settings.
    let mut subscription = selection_channel
        .listen("onDidChange", args(vec![]))
        .await
        .expect("listen onDidChange");

    settings_channel
        .call(
            "addPersonalModel",
            args(vec![
                json!(provider_id),
                json!("custom-2"),
                json!({}),
                json!(true),
            ]),
        )
        .await
        .expect("add second model");
    let event = recv_event(&mut subscription, 2).await;
    assert_eq!(event["revision"].as_i64().unwrap(), before_revision + 1);
    let provider = find_provider_in_selection(&event, &provider_id);
    let model_ids: Vec<&str> = provider["models"]
        .as_array()
        .unwrap()
        .iter()
        .map(|model| model["modelId"].as_str().unwrap())
        .collect();
    assert_eq!(model_ids, vec!["custom-1", "custom-2"]);
    assert_eq!(
        event["preferredSelection"],
        json!({
            "providerId": "new-provider",
            "modelId": "custom-1",
            "options": { "reasoningLevel": "enabled" }
        })
    );

    // Disabling the selected model removes it from the executable registry and
    // the fallback preferred selection moves to the remaining model.
    settings_channel
        .call(
            "setPersonalModelEnabled",
            args(vec![json!(provider_id), json!("custom-1"), json!(false)]),
        )
        .await
        .expect("disable first model");
    let event = recv_event(&mut subscription, 2).await;
    assert_eq!(event["revision"].as_i64().unwrap(), before_revision + 2);
    let provider = find_provider_in_selection(&event, &provider_id);
    let model_ids: Vec<&str> = provider["models"]
        .as_array()
        .unwrap()
        .iter()
        .map(|model| model["modelId"].as_str().unwrap())
        .collect();
    assert_eq!(model_ids, vec!["custom-2"]);
    assert_eq!(
        event["preferredSelection"],
        json!({
            "providerId": "new-provider",
            "modelId": "custom-2",
            "options": { "reasoningLevel": "enabled" }
        })
    );

    subscription.dispose();

    // Persist a configured default externally and reload via provider-settings
    // refresh: the preferred selection becomes the configured default.
    let config_file = paths.provider_config_file();
    let mut on_disk = read_json(&config_file);
    on_disk["config"]["defaultModelSelection"] = json!({
        "providerId": "new-provider",
        "modelId": "custom-2",
        "options": { "reasoningLevel": "disabled" }
    });
    std::fs::write(
        &config_file,
        serde_json::to_string_pretty(&on_disk).expect("encode config"),
    )
    .expect("write external config");
    settings_channel
        .call("refresh", args(vec![json!("selection-external")]))
        .await
        .expect("refresh provider settings");

    let after = to_json(
        &selection_channel
            .call("getView", args(vec![]))
            .await
            .expect("selection view after refresh"),
    );
    assert!(after["revision"].as_i64().unwrap() > before_revision + 2);
    assert_eq!(
        after["preferredSelection"],
        json!({
            "providerId": "new-provider",
            "modelId": "custom-2",
            "options": { "reasoningLevel": "disabled" }
        })
    );
}
