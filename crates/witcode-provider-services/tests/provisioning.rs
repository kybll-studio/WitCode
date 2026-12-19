mod support;

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{json, Value as Json};
use support::{
    args, build_services, read_json, test_paths, to_json, Harness, TempDir, TestServices,
};
use witcode_provider_services::channels::{
    register_all, register_provider_provisioning_status_channel,
    register_provider_provisioning_target_channel,
};
use witcode_provider_services::{
    CreatePersonalProviderInput, ProviderChannelServices, ProviderProvisioningStatusChannel,
    ProviderProvisioningStatusService, ProviderProvisioningTargetChannel,
    ProviderProvisioningTargetService, RetryExecutionError, RetryExecutor,
};
use witcode_rpc::{Error, Value};

const FAKE_PROVISIONING_KEY: &str = "fake-provisioning-key-not-real";
const FAKE_TOKEN: &str = "fake-token-not-real";
const FAKE_OLD_TOKEN: &str = "old-token-not-real";
const SESSION_REVISION_KEY: &str = "oauth:session_revision";

fn err_text(result: Result<Value, Error>) -> String {
    match result {
        Ok(value) => panic!("expected error, got {value:?}"),
        Err(error) => error.to_string(),
    }
}

fn base_envelope(sync_id: &str) -> Json {
    json!({
        "schemaVersion": 1,
        "syncId": sync_id,
        "personalConfig": {
            "providerConfigRules": { "providerRules": [] },
            "modelConfigRules": {
                "providerModelRules": [],
                "manualProviderModelRules": []
            }
        },
        "accountSettings": {
            "providerFamilyDomain": null,
            "providerFamilyConnectionSelections": {}
        },
        "credentials": []
    })
}

fn full_envelope(sync_id: &str) -> Json {
    json!({
        "schemaVersion": 1,
        "syncId": sync_id,
        "personalConfig": {
            "providerConfigRules": {
                "providerRules": [
                    {
                        "providerId": "new-provider",
                        "providerName": "Provisioned",
                        "enabled": true,
                        "config": {
                            "group": "standard-personal",
                            "access": { "type": "api-key" },
                            "personalModelIds": ["custom-1"],
                            "modelOrder": ["custom-1"]
                        }
                    }
                ]
            },
            "modelConfigRules": {
                "providerModelRules": [
                    {
                        "providerId": "new-provider",
                        "modelId": "custom-1",
                        "config": { "properties": { "contextWindow": 64000 } }
                    }
                ],
                "manualProviderModelRules": []
            },
            "providerOrder": ["new-provider"],
            "defaultModelSelection": {
                "providerId": "new-provider",
                "modelId": "custom-1"
            }
        },
        "accountSettings": {
            "providerFamilyDomain": "zai",
            "providerFamilyConnectionSelections": {
                "zai": { "kind": "individual-coding-plan" },
                "bigmodel": {
                    "kind": "team-coding-plan",
                    "productId": "product-1",
                    "organizationId": "org-1",
                    "projectId": "project-1"
                }
            }
        },
        "credentials": [
            { "scope": "oauth-session", "key": "oauth:active_provider", "value": "zai" },
            { "scope": "oauth-session", "key": "oauth:zai:access_token", "value": FAKE_TOKEN },
            { "scope": "account-provider", "key": "account-provider:zai-start-plan:api-key", "value": FAKE_PROVISIONING_KEY }
        ]
    })
}

fn register_all_services(harness: &Harness, services: &TestServices) {
    let channels = ProviderChannelServices::new(
        Arc::clone(&services.provider_settings),
        Arc::clone(&services.model_selection),
        Arc::clone(&services.provisioning_target),
        Arc::clone(&services.provisioning_status),
    );
    register_all(&harness.server, &channels);
}

#[tokio::test]
async fn provisioning_target_apply_persists_and_is_idempotent() {
    let dir = TempDir::new("provisioning-apply");
    let paths = test_paths(dir.path());
    let services = build_services(paths.clone());
    let harness = Harness::new(Duration::from_millis(500)).await;
    register_all_services(&harness, &services);
    let target_channel = harness
        .client
        .get_channel(ProviderProvisioningTargetChannel::channel_name());
    let settings_channel = harness
        .client
        .get_channel(witcode_provider_services::ProviderSettingsChannel::channel_name());
    assert_eq!(
        witcode_provider_services::implemented_channel_names(),
        [
            witcode_provider_services::ProviderSettingsChannel::channel_name(),
            witcode_provider_services::ModelSelectionChannel::channel_name(),
            ProviderProvisioningTargetChannel::channel_name(),
            ProviderProvisioningStatusChannel::channel_name(),
        ]
    );

    let envelope = full_envelope("sync-apply-1");
    let result = to_json(
        &target_channel
            .call("apply", args(vec![envelope.clone()]))
            .await
            .expect("apply envelope"),
    );
    assert_eq!(result["syncId"], "sync-apply-1");
    assert_eq!(result["status"], "applied");
    assert_eq!(result["personalProviderCount"], 1);
    assert_eq!(result["credentialCount"], 2);
    assert_eq!(result["rolledBack"], false);
    let config_revision = result["configRevision"].as_str().expect("configRevision");
    assert!(!config_revision.is_empty());
    assert!(result.get("errorMessage").is_none());
    assert!(result.get("errorCode").is_none());

    // Settings CAS write: domain, selections and updatedAt.
    let settings = services.setting_service.get().await.expect("read settings");
    assert_eq!(settings.get("providerFamilyDomain"), Some(&json!("zai")));
    assert_eq!(
        settings.get("providerFamilyConnectionSelections"),
        Some(&json!({
            "zai": { "kind": "individual-coding-plan" },
            "bigmodel": {
                "kind": "team-coding-plan",
                "productId": "product-1",
                "organizationId": "org-1",
                "projectId": "project-1"
            }
        }))
    );
    let updated_at = settings
        .get("providerFamilyDomainUpdatedAt")
        .and_then(Json::as_i64)
        .expect("updatedAt");
    assert!(updated_at > 0);

    // OAuth credential group write + rotated session revision.
    assert_eq!(
        services
            .credential_store
            .load("oauth:active_provider")
            .expect("load active provider"),
        Some("zai".to_string())
    );
    assert_eq!(
        services
            .credential_store
            .load("oauth:zai:access_token")
            .expect("load access token"),
        Some(FAKE_TOKEN.to_string())
    );
    assert_eq!(
        services
            .credential_store
            .load("oauth:zai:refresh_token")
            .expect("load refresh token"),
        None
    );
    let session_revision = services
        .credential_store
        .load(SESSION_REVISION_KEY)
        .expect("load session revision")
        .expect("session revision present");
    assert!(!session_revision.is_empty());
    // Account-provider scoped credentials are not stored in the OAuth group.
    assert_eq!(
        services
            .credential_store
            .load("account-provider:zai-start-plan:api-key")
            .expect("load account credential"),
        None
    );

    // Personal provider config write is visible through provider-settings.
    let snapshot = services.runtime.current_snapshot().expect("snapshot");
    assert_eq!(snapshot.source_config_revision, config_revision);
    let selection = snapshot
        .personal
        .default_model_selection
        .clone()
        .expect("default model selection");
    assert_eq!(selection.provider_id, "new-provider");
    assert_eq!(selection.model_id, "custom-1");
    let view = to_json(
        &settings_channel
            .call("getView", args(vec![]))
            .await
            .expect("provider settings view"),
    );
    let provider = support::find_provider(&view, "new-provider");
    assert_eq!(provider["providerName"], "Provisioned");
    assert_eq!(provider["personalConfig"]["group"], "standard-personal");
    assert_eq!(view["providerOrder"], json!(["new-provider"]));
    let model = support::find_model(provider, "custom-1");
    assert_eq!(
        model["effectiveConfig"]["properties"]["contextWindow"],
        64000
    );

    // State file lives under runtime_provider_dir and records the result.
    let state_file = paths.runtime_provider_dir().join("provisioning.json");
    assert_eq!(services.provisioning_target.state_file_path(), state_file);
    assert!(state_file.exists(), "provisioning state file must exist");
    let state = read_json(&state_file);
    assert_eq!(state["schemaVersion"], 1);
    let records = state["records"].as_array().expect("records");
    assert_eq!(records.len(), 1);
    assert_eq!(records[0]["syncId"], "sync-apply-1");
    assert_eq!(records[0]["result"], result);

    // Re-applying the same syncId returns the stored result as already-applied
    // without touching any store or adding a record.
    let before_settings = services.setting_service.get().await.expect("settings");
    let before_token = services
        .credential_store
        .load("oauth:zai:access_token")
        .expect("token");
    let before_view = to_json(
        &settings_channel
            .call("getView", args(vec![]))
            .await
            .expect("view"),
    );
    let again = to_json(
        &target_channel
            .call("apply", args(vec![envelope.clone()]))
            .await
            .expect("re-apply envelope"),
    );
    assert_eq!(again["status"], "already-applied");
    assert_eq!(again["syncId"], "sync-apply-1");
    assert_eq!(again["personalProviderCount"], 1);
    assert_eq!(again["credentialCount"], 2);
    assert_eq!(again["configRevision"], result["configRevision"]);
    assert_eq!(again["rolledBack"], false);
    let after_settings = services.setting_service.get().await.expect("settings");
    assert_eq!(after_settings, before_settings);
    assert_eq!(
        services
            .credential_store
            .load("oauth:zai:access_token")
            .expect("token"),
        before_token
    );
    let after_view = to_json(
        &settings_channel
            .call("getView", args(vec![]))
            .await
            .expect("view"),
    );
    assert_eq!(after_view["revision"], before_view["revision"]);
    let state = read_json(&state_file);
    assert_eq!(state["records"].as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn provisioning_target_validation_errors_happen_before_writes() {
    let dir = TempDir::new("provisioning-validation");
    let paths = test_paths(dir.path());
    let services = build_services(paths.clone());
    let harness = Harness::new(Duration::from_millis(500)).await;
    register_provider_provisioning_target_channel(
        &harness.server,
        Arc::clone(&services.provisioning_target),
    );
    let channel = harness
        .client
        .get_channel(ProviderProvisioningTargetChannel::channel_name());

    // Missing required field.
    let mut envelope = base_envelope("sync-validation");
    envelope.as_object_mut().unwrap().remove("syncId");
    let message = err_text(channel.call("apply", args(vec![envelope])).await);
    assert_eq!(message, "Provisioning envelope 缺少必填字段 syncId");

    // Unknown top-level field.
    let mut envelope = base_envelope("sync-validation");
    envelope["extra"] = json!(true);
    let message = err_text(channel.call("apply", args(vec![envelope])).await);
    assert_eq!(message, "Provisioning envelope 包含无法识别的字段 extra");

    // Unsupported schema version.
    let mut envelope = base_envelope("sync-validation");
    envelope["schemaVersion"] = json!(4);
    let message = err_text(channel.call("apply", args(vec![envelope])).await);
    assert_eq!(message, "schemaVersion 必须是 1、2 或 3");

    // Invalid credential scope.
    let mut envelope = base_envelope("sync-validation");
    envelope["credentials"] = json!([{ "scope": "bad", "key": "x", "value": "y" }]);
    let message = err_text(channel.call("apply", args(vec![envelope])).await);
    assert_eq!(
        message,
        "credentials[0].scope 必须是 oauth-session 或 account-provider"
    );

    // v2/v3 only accepts oauth-session credentials.
    let mut envelope = base_envelope("sync-validation");
    envelope["schemaVersion"] = json!(2);
    envelope["credentials"] = json!([
        { "scope": "account-provider", "key": "account-provider:zai-start-plan:api-key", "value": "v" }
    ]);
    let message = err_text(channel.call("apply", args(vec![envelope])).await);
    assert_eq!(message, "Provisioning v2/v3 only accepts OAuth credentials");

    // Duplicate credential keys.
    let mut envelope = base_envelope("sync-validation");
    envelope["credentials"] = json!([
        { "scope": "oauth-session", "key": "oauth:active_provider", "value": "zai" },
        { "scope": "oauth-session", "key": "oauth:active_provider", "value": "bigmodel" }
    ]);
    let message = err_text(channel.call("apply", args(vec![envelope])).await);
    assert_eq!(
        message,
        "重复 Provisioning Credential key: oauth:active_provider"
    );

    // Keys outside the allowlist are rejected for their schema version.
    let mut envelope = base_envelope("sync-validation");
    envelope["credentials"] = json!([
        { "scope": "oauth-session", "key": "oauth:not-allowed", "value": "v" }
    ]);
    let message = err_text(channel.call("apply", args(vec![envelope])).await);
    assert_eq!(message, "不允许同步的 Credential key: oauth:not-allowed");
    // v3-only key is rejected under schemaVersion 1.
    let mut envelope = base_envelope("sync-validation");
    envelope["credentials"] = json!([
        { "scope": "oauth-session", "key": "oauth:zai_cn:access_token", "value": "v" }
    ]);
    let message = err_text(channel.call("apply", args(vec![envelope])).await);
    assert_eq!(
        message,
        "不允许同步的 Credential key: oauth:zai_cn:access_token"
    );
    // Malformed account-provider key.
    let mut envelope = base_envelope("sync-validation");
    envelope["credentials"] = json!([
        { "scope": "account-provider", "key": "account-provider::api-key", "value": "v" }
    ]);
    let message = err_text(channel.call("apply", args(vec![envelope])).await);
    assert_eq!(
        message,
        "不允许同步的 Credential key: account-provider::api-key"
    );

    // Invalid account settings domain and connection selection.
    let mut envelope = base_envelope("sync-validation");
    envelope["accountSettings"]["providerFamilyDomain"] = json!("other");
    let message = err_text(channel.call("apply", args(vec![envelope])).await);
    assert_eq!(
        message,
        "accountSettings.providerFamilyDomain 必须是 zai、bigmodel 或 null"
    );
    let mut envelope = base_envelope("sync-validation");
    envelope["accountSettings"]["providerFamilyConnectionSelections"] = json!({
        "bigmodel": { "kind": "team-coding-plan", "productId": "p", "organizationId": "o" }
    });
    let message = err_text(channel.call("apply", args(vec![envelope])).await);
    assert_eq!(
        message,
        "accountSettings.providerFamilyConnectionSelections.bigmodel 缺少必填字段 projectId"
    );

    // Invalid personalConfig default selection is wrapped with context.
    let mut envelope = base_envelope("sync-validation");
    envelope["personalConfig"]["defaultModelSelection"] = json!({ "providerId": "p" });
    let message = err_text(channel.call("apply", args(vec![envelope])).await);
    assert!(
        message.starts_with("personalConfig.defaultModelSelection 无效:"),
        "unexpected message: {message}"
    );

    // Invalid personal provider rule document.
    let mut envelope = base_envelope("sync-validation");
    envelope["personalConfig"]["providerConfigRules"]["providerRules"] =
        json!([{ "providerId": "p", "config": { "group": "bad-group" } }]);
    let error = channel
        .call("apply", args(vec![envelope]))
        .await
        .expect_err("invalid provider rule must fail");
    assert!(!error.to_string().is_empty());

    // Unknown target method error.
    let message = err_text(channel.call("nope", args(vec![])).await);
    assert_eq!(message, "Method not found: nope");

    // Nothing was written by any rejected call.
    assert!(!paths.provider_config_file().exists());
    assert!(!paths
        .runtime_provider_dir()
        .join("provisioning.json")
        .exists());
    assert_eq!(
        services
            .credential_store
            .load("oauth:active_provider")
            .expect("load"),
        None
    );
}

#[tokio::test]
async fn provisioning_target_refresh_failure_rolls_back_and_allows_retry() {
    let dir = TempDir::new("provisioning-rollback");
    let paths = test_paths(dir.path());
    let services = build_services(paths.clone());

    // Pre-existing local state that must survive a failed apply.
    let created = services
        .provider_settings
        .create_personal_provider(CreatePersonalProviderInput {
            provider_name: Some("Local Keep".to_string()),
            ..Default::default()
        })
        .await
        .expect("create local provider");
    assert_eq!(created["providerId"], "new-provider");
    let mut initial_creds: BTreeMap<String, Option<String>> = BTreeMap::new();
    initial_creds.insert(
        "oauth:zai:access_token".to_string(),
        Some(FAKE_OLD_TOKEN.to_string()),
    );
    let written = services
        .credential_store
        .update_many(&initial_creds, None)
        .expect("seed credential");
    assert!(written);

    // Inject an account refresh hook that fails the first apply's refresh
    // stage and succeeds afterwards (rollback refresh + later retry).
    let hook_calls = Arc::new(AtomicUsize::new(0));
    let hook_calls_for_hook = Arc::clone(&hook_calls);
    let hook: witcode_provider_services::AccountRefreshFn = Arc::new(move |reason: &str| {
        let calls = Arc::clone(&hook_calls_for_hook);
        let reason = reason.to_string();
        Box::pin(async move {
            let index = calls.fetch_add(1, Ordering::SeqCst);
            if index == 0 {
                Err(format!("refresh exploded: {reason}"))
            } else {
                Ok(())
            }
        })
    });
    let target = Arc::new(
        ProviderProvisioningTargetService::new(
            Arc::clone(&services.runtime),
            Arc::clone(&services.setting_service),
            services.credential_store.clone(),
        )
        .with_account_refresh(hook),
    );
    let harness = Harness::new(Duration::from_millis(500)).await;
    register_provider_provisioning_target_channel(&harness.server, Arc::clone(&target));
    let channel = harness
        .client
        .get_channel(ProviderProvisioningTargetChannel::channel_name());

    let envelope = json!({
        "schemaVersion": 1,
        "syncId": "sync-rollback",
        "personalConfig": {
            "providerConfigRules": {
                "providerRules": [
                    {
                        "providerId": "remote-provider",
                        "providerName": "Remote Provisioned",
                        "enabled": true,
                        "config": {
                            "group": "standard-personal",
                            "api": {
                                "type": "anthropic-messages",
                                "baseUrl": "https://example.invalid/v1"
                            },
                            "access": { "type": "api-key" },
                            "personalModelIds": [],
                            "modelOrder": []
                        }
                    }
                ]
            },
            "modelConfigRules": {
                "providerModelRules": [],
                "manualProviderModelRules": []
            },
            "providerOrder": ["remote-provider"]
        },
        "accountSettings": {
            "providerFamilyDomain": "zai",
            "providerFamilyConnectionSelections": {
                "zai": { "kind": "start-plan" }
            }
        },
        "credentials": [
            { "scope": "oauth-session", "key": "oauth:active_provider", "value": "zai" },
            { "scope": "oauth-session", "key": "oauth:zai:access_token", "value": FAKE_TOKEN }
        ]
    });

    let result = to_json(
        &channel
            .call("apply", args(vec![envelope.clone()]))
            .await
            .expect("apply envelope"),
    );
    assert_eq!(
        result,
        json!({
            "syncId": "sync-rollback",
            "status": "failed",
            "personalProviderCount": 1,
            "credentialCount": 2,
            "errorMessage": "refresh exploded: provider-provisioning",
            "errorCode": "target-refresh-failed",
            "rolledBack": true
        })
    );

    // All three stores were restored to the before-state.
    let view = services
        .provider_settings
        .get_view()
        .await
        .expect("provider settings view");
    let local = support::find_provider(&view, "new-provider");
    assert_eq!(local["providerName"], "Local Keep");
    assert!(view["providers"]
        .as_array()
        .unwrap()
        .iter()
        .all(|provider| provider["providerId"] != "remote-provider"));
    assert_eq!(view["providerOrder"], json!(["new-provider"]));
    assert_eq!(
        services
            .credential_store
            .load("oauth:zai:access_token")
            .expect("load old token"),
        Some(FAKE_OLD_TOKEN.to_string())
    );
    assert_eq!(
        services
            .credential_store
            .load("oauth:active_provider")
            .expect("load active provider"),
        None
    );
    let settings = services.setting_service.get().await.expect("settings");
    assert!(
        settings
            .get("providerFamilyDomain")
            .and_then(Json::as_str)
            .is_none_or(str::is_empty),
        "domain should be cleared after rollback: {settings:?}"
    );
    assert_eq!(
        settings.get("providerFamilyConnectionSelections"),
        Some(&json!({}))
    );
    // No idempotency record is committed for a failed apply.
    let state_file = paths.runtime_provider_dir().join("provisioning.json");
    assert!(!state_file.exists());
    // First hook call failed the apply, second served rollback refresh.
    assert_eq!(hook_calls.load(Ordering::SeqCst), 2);

    // The same syncId can be retried after a rolled-back failure and succeeds.
    let retried = to_json(
        &channel
            .call("apply", args(vec![envelope]))
            .await
            .expect("retry apply"),
    );
    assert_eq!(retried["syncId"], "sync-rollback");
    assert_eq!(retried["status"], "applied");
    assert_eq!(retried["personalProviderCount"], 1);
    assert_eq!(retried["credentialCount"], 2);
    assert_eq!(retried["rolledBack"], false);
    assert!(retried["configRevision"].as_str().is_some());
    let view = services
        .provider_settings
        .get_view()
        .await
        .expect("provider settings view");
    let remote = support::find_provider(&view, "remote-provider");
    assert_eq!(remote["providerName"], "Remote Provisioned");
    assert!(view["providers"]
        .as_array()
        .unwrap()
        .iter()
        .all(|provider| provider["providerId"] != "new-provider"));
    assert_eq!(
        services
            .credential_store
            .load("oauth:zai:access_token")
            .expect("load new token"),
        Some(FAKE_TOKEN.to_string())
    );
    let settings = services.setting_service.get().await.expect("settings");
    assert_eq!(settings.get("providerFamilyDomain"), Some(&json!("zai")));
    assert_eq!(
        settings.get("providerFamilyConnectionSelections"),
        Some(&json!({ "zai": { "kind": "start-plan" } }))
    );
    let state = read_json(&state_file);
    let records = state["records"].as_array().expect("records");
    assert_eq!(records.len(), 1);
    assert_eq!(records[0]["syncId"], "sync-rollback");
    assert_eq!(records[0]["result"]["status"], "applied");
}

#[tokio::test]
async fn provisioning_status_channel_tracks_lanes_retries_and_persists() {
    let dir = TempDir::new("provisioning-status");
    let paths = test_paths(dir.path());
    let services = build_services(paths.clone());
    let harness = Harness::new(Duration::from_millis(500)).await;
    register_provider_provisioning_status_channel(
        &harness.server,
        Arc::clone(&services.provisioning_status),
    );
    let channel = harness
        .client
        .get_channel(ProviderProvisioningStatusChannel::channel_name());

    // Initial: unknown lane.
    let status = to_json(
        &channel
            .call(
                "getStatus",
                args(vec![json!({ "sourceServerId": "srv-1" })]),
            )
            .await
            .expect("getStatus"),
    );
    assert_eq!(status, json!({ "lane": "none" }));
    let message = err_text(
        channel
            .call("getStatus", args(vec![json!({ "sourceServerId": "   " })]))
            .await,
    );
    assert_eq!(message, "sourceServerId must be a non-empty string");
    let message = err_text(channel.call("getStatus", args(vec![json!({})])).await);
    assert_eq!(message, "sourceServerId must be a non-empty string");
    let message = err_text(
        channel
            .call(
                "getStatus",
                args(vec![
                    json!({ "sourceServerId": "srv-1", "waitForIdle": "yes" }),
                ]),
            )
            .await,
    );
    assert_eq!(message, "waitForIdle must be a boolean");
    let message = err_text(
        channel
            .call("retry", args(vec![json!({ "sourceServerId": "   " })]))
            .await,
    );
    assert_eq!(message, "sourceServerId must be a non-empty string");
    let message = err_text(channel.call("nope", args(vec![])).await);
    assert_eq!(message, "Method not found: nope");

    // Register a lane; presence is persisted under runtime_provider_dir.
    let status_service = &services.provisioning_status;
    assert_eq!(
        status_service.register_lane("  ").unwrap_err(),
        "sourceServerId 不能为空"
    );
    status_service
        .register_lane("srv-1")
        .expect("register lane");
    let state_file = paths
        .runtime_provider_dir()
        .join("provisioning-status.json");
    assert_eq!(status_service.state_file_path(), &state_file);
    assert!(state_file.exists());
    let persisted = read_json(&state_file);
    assert_eq!(persisted["schemaVersion"], 1);
    assert_eq!(persisted["lanes"]["srv-1"], json!({}));

    let status = to_json(
        &channel
            .call(
                "getStatus",
                args(vec![json!({ "sourceServerId": "srv-1" })]),
            )
            .await
            .expect("getStatus present"),
    );
    assert_eq!(status, json!({ "lane": "present", "running": false }));

    // Retry without an executor records an explicit capability failure.
    let status = to_json(
        &channel
            .call("retry", args(vec![json!({ "sourceServerId": "srv-1" })]))
            .await
            .expect("retry without executor"),
    );
    assert_eq!(status["lane"], "present");
    assert_eq!(status["running"], false);
    assert_eq!(status["lastResult"]["outcome"], "failed");
    assert_eq!(status["lastResult"]["errorCode"], "capability-unavailable");
    assert!(status["lastResult"]["at"].as_f64().expect("timestamp") > 0.0);

    // Retry for an unregistered lane is a no-op returning lane: none.
    let none = to_json(
        &channel
            .call("retry", args(vec![json!({ "sourceServerId": "ghost" })]))
            .await
            .expect("retry ghost"),
    );
    assert_eq!(none, json!({ "lane": "none" }));

    // record_result validates outcome and error code.
    status_service
        .record_result("srv-1", "success", None)
        .expect("record success");
    assert_eq!(
        status_service
            .record_result("srv-1", "weird", None)
            .unwrap_err(),
        "无效的 outcome: weird"
    );
    assert_eq!(
        status_service
            .record_result("srv-1", "failed", Some("not-a-code"))
            .unwrap_err(),
        "无效的 errorCode: not-a-code"
    );
    assert_eq!(
        status_service
            .record_result("  ", "success", None)
            .unwrap_err(),
        "sourceServerId 不能为空"
    );
    let status = to_json(
        &channel
            .call(
                "getStatus",
                args(vec![json!({ "sourceServerId": "srv-1" })]),
            )
            .await
            .expect("getStatus after record"),
    );
    assert_eq!(status["lastResult"]["outcome"], "success");
    assert!(status["lastResult"].get("errorCode").is_none());

    // Executor success path.
    let executions: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let executions_for_hook = Arc::clone(&executions);
    let success_executor: RetryExecutor = Arc::new(move |source_server_id: String| {
        let executions = Arc::clone(&executions_for_hook);
        Box::pin(async move {
            executions.lock().unwrap().push(source_server_id);
            Ok(())
        })
    });
    status_service.set_retry_executor(Some(Arc::clone(&success_executor)));
    let status = to_json(
        &channel
            .call("retry", args(vec![json!({ "sourceServerId": "srv-1" })]))
            .await
            .expect("retry with success executor"),
    );
    assert_eq!(status["lane"], "present");
    assert_eq!(status["running"], false);
    assert_eq!(status["lastResult"]["outcome"], "success");
    assert!(status["lastResult"].get("errorCode").is_none());
    assert_eq!(executions.lock().unwrap().as_slice(), ["srv-1"]);

    // Executor failure with a valid error code keeps the code.
    let failing_executor: RetryExecutor = Arc::new(|_source_server_id: String| {
        Box::pin(async move {
            Err(RetryExecutionError::with_code(
                "target-call-failed",
                "upstream target call failed",
            ))
        })
    });
    status_service.set_retry_executor(Some(Arc::clone(&failing_executor)));
    let status = to_json(
        &channel
            .call("retry", args(vec![json!({ "sourceServerId": "srv-1" })]))
            .await
            .expect("retry with failing executor"),
    );
    assert_eq!(status["lastResult"]["outcome"], "failed");
    assert_eq!(status["lastResult"]["errorCode"], "target-call-failed");
    assert_eq!(status["running"], false);

    // Unknown error codes from the executor are sanitized.
    let bad_code_executor: RetryExecutor = Arc::new(|_source_server_id: String| {
        Box::pin(async move { Err(RetryExecutionError::with_code("invented-code", "boom")) })
    });
    status_service.set_retry_executor(Some(bad_code_executor));
    let status = to_json(
        &channel
            .call("retry", args(vec![json!({ "sourceServerId": "srv-1" })]))
            .await
            .expect("retry with bad code executor"),
    );
    assert_eq!(status["lastResult"]["outcome"], "failed");
    assert_eq!(status["lastResult"]["errorCode"], "host-execution-failed");

    // Blocking executor + waitForIdle semantics.
    let semaphore = Arc::new(tokio::sync::Semaphore::new(0));
    let semaphore_for_executor = Arc::clone(&semaphore);
    let blocked_executions = Arc::new(AtomicUsize::new(0));
    let blocked_executions_for_executor = Arc::clone(&blocked_executions);
    let blocking_executor: RetryExecutor = Arc::new(move |_source_server_id: String| {
        let semaphore = Arc::clone(&semaphore_for_executor);
        let counter = Arc::clone(&blocked_executions_for_executor);
        Box::pin(async move {
            counter.fetch_add(1, Ordering::SeqCst);
            let permit = semaphore.acquire().await.map_err(|_| {
                RetryExecutionError::with_code("host-execution-failed", "semaphore closed")
            })?;
            permit.forget();
            Ok(())
        })
    });
    status_service.set_retry_executor(Some(blocking_executor));

    let retry_channel = channel.clone();
    let retry_task = tokio::spawn(async move {
        retry_channel
            .call("retry", args(vec![json!({ "sourceServerId": "srv-1" })]))
            .await
    });
    let mut saw_running = false;
    for _ in 0..200 {
        let status = to_json(
            &channel
                .call(
                    "getStatus",
                    args(vec![json!({ "sourceServerId": "srv-1" })]),
                )
                .await
                .expect("getStatus while running"),
        );
        if status["running"] == true {
            saw_running = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert!(saw_running, "retry should mark the lane as running");

    // A concurrent retry while running returns the current status and does not
    // start a second execution.
    let concurrent = to_json(
        &channel
            .call("retry", args(vec![json!({ "sourceServerId": "srv-1" })]))
            .await
            .expect("concurrent retry"),
    );
    assert_eq!(concurrent["lane"], "present");
    assert_eq!(concurrent["running"], true);
    assert_eq!(blocked_executions.load(Ordering::SeqCst), 1);

    // getStatus with waitForIdle blocks until the execution completes.
    let wait_channel = channel.clone();
    let wait_task = tokio::spawn(async move {
        wait_channel
            .call(
                "getStatus",
                args(vec![
                    json!({ "sourceServerId": "srv-1", "waitForIdle": true }),
                ]),
            )
            .await
    });
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(
        !wait_task.is_finished(),
        "getStatus(waitForIdle) must wait while the lane is running"
    );
    semaphore.add_permits(1);
    let retry_result = to_json(
        &tokio::time::timeout(Duration::from_secs(2), retry_task)
            .await
            .expect("retry task timeout")
            .expect("retry task join")
            .expect("retry result"),
    );
    assert_eq!(retry_result["lane"], "present");
    assert_eq!(retry_result["running"], false);
    assert_eq!(retry_result["lastResult"]["outcome"], "success");
    let wait_result = to_json(
        &tokio::time::timeout(Duration::from_secs(2), wait_task)
            .await
            .expect("wait task timeout")
            .expect("wait task join")
            .expect("wait result"),
    );
    assert_eq!(wait_result, retry_result);

    // Lane presence and last result survive a service restart.
    let reloaded = ProviderProvisioningStatusService::new(paths.clone());
    let reloaded_status = reloaded
        .get_status(&json!({ "sourceServerId": "srv-1" }))
        .await
        .expect("reloaded status");
    assert_eq!(reloaded_status["lane"], "present");
    assert_eq!(reloaded_status["running"], false);
    assert_eq!(reloaded_status["lastResult"]["outcome"], "success");

    // Unregistering removes the lane persistently.
    status_service
        .unregister_lane("srv-1")
        .expect("unregister lane");
    let status = to_json(
        &channel
            .call(
                "getStatus",
                args(vec![json!({ "sourceServerId": "srv-1" })]),
            )
            .await
            .expect("getStatus after unregister"),
    );
    assert_eq!(status, json!({ "lane": "none" }));
    let reloaded = ProviderProvisioningStatusService::new(paths.clone());
    assert_eq!(
        reloaded
            .get_status(&json!({ "sourceServerId": "srv-1" }))
            .await
            .expect("status"),
        json!({ "lane": "none" })
    );
    let persisted = read_json(&state_file);
    assert_eq!(persisted["lanes"], json!({}));
    // Builder-style executor constructor is available on a fresh service.
    let custom_executor: RetryExecutor = Arc::new(|_id: String| Box::pin(async { Ok(()) }));
    let custom = ProviderProvisioningStatusService::with_file_path(
        paths.runtime_provider_dir().join("custom-status.json"),
    )
    .with_retry_executor(custom_executor);
    custom.register_lane("srv-2").expect("register custom lane");
    let status = custom
        .retry(&json!({ "sourceServerId": "srv-2" }))
        .await
        .expect("custom retry");
    assert_eq!(status["lastResult"]["outcome"], "success");
}
