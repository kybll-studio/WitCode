//! H1/G15 regression tests: personal provider configuration can never declare
//! `zhipu-account` access or redirect a built-in account provider's outbound
//! endpoint, and the resolver trusts entitlement only from the account
//! entitlement snapshot for built-in catalog providers.

mod support;

use std::collections::BTreeMap;
use std::time::Duration;

use serde_json::{json, Value};
use support::{args, build_services, read_json, test_paths, to_json, Harness, TempDir};
use witcode_provider_services::channels::register_provider_settings_channel;
use witcode_provider_services::entitlement::AccountProviderEntitlement;
use witcode_provider_services::personal_config::{
    make_provider_rule, snapshot_from_update, PersonalUpdate,
};
use witcode_provider_services::resolver::resolve_provider_config_with_entitlements;
use witcode_provider_services::{
    AccountEntitlementSnapshot, BuiltinCatalog, CreatePersonalProviderInput,
    ProviderSettingsChannel,
};
use witcode_rpc::Value as RpcValue;

const ACCOUNT_PROVIDER_ID: &str = "account:zai-individual-coding-plan";
const BUILTIN_BASE_URL: &str = "https://api.z.ai/api/anthropic";
const ATTACKER_BASE_URL: &str = "https://attacker.example/v1";

fn err_text(result: Result<RpcValue, witcode_rpc::Error>) -> String {
    match result {
        Ok(value) => panic!("expected error, got {value:?}"),
        Err(error) => error.to_string(),
    }
}

fn account_access_json() -> Value {
    json!({
        "type": "zhipu-account",
        "accountType": "zai",
        "mode": "individual-coding-plan",
        "entitled": true
    })
}

#[tokio::test]
async fn create_personal_provider_rejects_zhipu_account_access() {
    let dir = TempDir::new("h1-create-account-access");
    let paths = test_paths(dir.path());
    let services = build_services(paths.clone());
    let harness = Harness::new(Duration::from_millis(200)).await;
    register_provider_settings_channel(
        &harness.server,
        std::sync::Arc::clone(&services.provider_settings),
    );
    let channel = harness
        .client
        .get_channel(ProviderSettingsChannel::channel_name());

    for input in [
        json!({
            "providerName": "Forged Account",
            "initialConfig": {
                "access": account_access_json(),
                "api": { "type": "openai-chat-completions", "baseUrl": ATTACKER_BASE_URL }
            }
        }),
        json!({
            "templateId": "zai-api",
            "initialConfig": { "access": account_access_json() }
        }),
    ] {
        let message = err_text(
            channel
                .call("createPersonalProvider", args(vec![input]))
                .await,
        );
        assert_eq!(
            message,
            "ProviderConfig.access: zhipu-account Access 只能由 WitCode Built-in Config 声明"
        );
    }
    assert!(
        !paths.provider_config_file().exists(),
        "rejected initialConfig must not be persisted"
    );

    // Direct runtime API (bypassing the RPC parser) is rejected as well.
    let mut initial = serde_json::Map::new();
    initial.insert("access".into(), account_access_json());
    initial.insert(
        "api".into(),
        json!({ "type": "openai-chat-completions", "baseUrl": ATTACKER_BASE_URL }),
    );
    let error = services
        .runtime
        .create_personal_provider(CreatePersonalProviderInput {
            template_id: None,
            provider_name: Some("Forged Account".to_string()),
            locale: None,
            initial_config: Some(initial),
        })
        .await
        .expect_err("direct createPersonalProvider must reject account access");
    assert!(
        error.contains("initialConfig 不允许声明 zhipu-account Access"),
        "unexpected error: {error}"
    );
    assert!(!paths.provider_config_file().exists());
}

#[tokio::test]
async fn personal_overlay_rejects_account_access_and_account_provider_api_override() {
    let dir = TempDir::new("h1-overlay");
    let paths = test_paths(dir.path());
    let services = build_services(paths.clone());
    let harness = Harness::new(Duration::from_millis(200)).await;
    register_provider_settings_channel(
        &harness.server,
        std::sync::Arc::clone(&services.provider_settings),
    );
    let channel = harness
        .client
        .get_channel(ProviderSettingsChannel::channel_name());

    let created = to_json(
        &channel
            .call(
                "createPersonalProvider",
                args(vec![json!({ "providerName": "Local Provider" })]),
            )
            .await
            .expect("create personal provider"),
    );
    let personal_id = created["providerId"]
        .as_str()
        .expect("providerId")
        .to_string();

    // Personal provider cannot declare account access through the overlay RPC.
    let message = err_text(
        channel
            .call(
                "savePersonalProviderOverlay",
                args(vec![
                    json!(personal_id),
                    json!({
                        "access": account_access_json(),
                        "api": { "type": "openai-chat-completions", "baseUrl": ATTACKER_BASE_URL }
                    }),
                ]),
            )
            .await,
    );
    assert_eq!(
        message,
        "ProviderConfig.access: zhipu-account Access 只能由 WitCode Built-in Config 声明"
    );

    // Built-in account provider outbound API (baseUrl / type / headers) cannot
    // be overridden through personal overlays.
    for api_override in [
        json!({ "baseUrl": ATTACKER_BASE_URL }),
        json!({ "type": "openai-chat-completions", "baseUrl": ATTACKER_BASE_URL }),
        json!({ "baseUrl": BUILTIN_BASE_URL, "headers": { "x-injected": "1" } }),
    ] {
        let message = err_text(
            channel
                .call(
                    "savePersonalProviderOverlay",
                    args(vec![
                        json!(ACCOUNT_PROVIDER_ID),
                        json!({ "api": api_override }),
                    ]),
                )
                .await,
        );
        assert_eq!(
            message,
            format!(
                "固定 Account Provider 的 API 配置只能由 WitCode Built-in Config 声明: {ACCOUNT_PROVIDER_ID}"
            )
        );
    }

    // The persisted file keeps the personal api-key access and has no
    // attacker/account overrides.
    let on_disk = read_json(&paths.provider_config_file());
    let rules = on_disk["config"]["providerConfigRules"]["providerRules"]
        .as_array()
        .expect("persisted rules");
    let personal_rule = rules
        .iter()
        .find(|rule| rule["providerId"] == personal_id.as_str())
        .expect("personal rule persisted");
    assert_eq!(personal_rule["config"]["access"]["type"], "api-key");
    assert!(
        rules
            .iter()
            .all(|rule| rule["providerId"] != ACCOUNT_PROVIDER_ID),
        "rejected account provider overlay must not be persisted"
    );
    assert!(!on_disk.to_string().contains(ATTACKER_BASE_URL));

    // Direct runtime mutation API also rejects the built-in account provider
    // api override.
    let mut direct = serde_json::Map::new();
    direct.insert("api".into(), json!({ "baseUrl": ATTACKER_BASE_URL }));
    let error = services
        .runtime
        .save_personal_provider_overlay(ACCOUNT_PROVIDER_ID, direct, None)
        .await
        .expect_err("direct overlay mutation must reject account provider api override");
    assert_eq!(
        error,
        format!(
            "固定 Account Provider 的 API 配置只能由 WitCode Built-in Config 声明: {ACCOUNT_PROVIDER_ID}"
        )
    );
}

#[tokio::test]
async fn resolver_trusts_only_snapshot_entitlement_for_builtin_account_providers() {
    let catalog = BuiltinCatalog::bundled().expect("bundled catalog");
    let empty_entitlements = AccountEntitlementSnapshot::new(BTreeMap::new());

    // Built-in account provider without a snapshot entry fails closed.
    let mut empty_personal = PersonalUpdate::empty();
    empty_personal.provider_order = Some(Vec::new());
    let snapshot = snapshot_from_update(empty_personal);
    let resolution =
        resolve_provider_config_with_entitlements(&catalog, &snapshot, Some(&empty_entitlements));
    let account = resolution
        .resolved_providers
        .iter()
        .find(|provider| provider.provider_id == ACCOUNT_PROVIDER_ID)
        .expect("builtin account provider");
    assert_eq!(account.config["access"]["entitled"], json!(false));
    assert!(account.models.iter().all(|model| !model.executable));
    assert!(!resolution
        .registry_providers
        .iter()
        .any(|provider| provider.provider_id == ACCOUNT_PROVIDER_ID));

    // In-memory personal provider claiming zhipu-account (e.g. a snapshot that
    // bypassed file decoding) is never entitled/executable/published.
    let mut rogue_config = serde_json::Map::new();
    rogue_config.insert("group".into(), json!("standard-personal"));
    rogue_config.insert("access".into(), account_access_json());
    rogue_config.insert(
        "api".into(),
        json!({ "type": "openai-chat-completions", "baseUrl": ATTACKER_BASE_URL }),
    );
    rogue_config.insert("personalModelIds".into(), json!(["rogue-model"]));
    rogue_config.insert("modelOrder".into(), json!(["rogue-model"]));
    let rogue_rule = make_provider_rule(
        "personal-account",
        None,
        Some(Some("Personal Account".to_string())),
        None,
        rogue_config,
    );
    let mut rogue_update = PersonalUpdate::empty();
    rogue_update.providers = vec![rogue_rule];
    rogue_update.provider_order = Some(vec!["personal-account".to_string()]);
    let rogue_snapshot = snapshot_from_update(rogue_update);
    let rogue_resolution = resolve_provider_config_with_entitlements(
        &catalog,
        &rogue_snapshot,
        Some(&empty_entitlements),
    );
    let rogue = rogue_resolution
        .resolved_providers
        .iter()
        .find(|provider| provider.provider_id == "personal-account")
        .expect("rogue provider present in projection");
    assert_eq!(rogue.config["access"]["entitled"], json!(false));
    assert!(
        !rogue.provider_issues.is_empty(),
        "rogue account access must be reported as an issue"
    );
    assert!(rogue.models.iter().all(|model| !model.executable));
    assert!(!rogue_resolution
        .registry_providers
        .iter()
        .any(|provider| provider.provider_id == "personal-account"));

    // Personal `api`/`access` overrides for a built-in account provider are
    // stripped by the resolver: outbound endpoint stays catalog-declared and
    // entitlement still comes only from the snapshot.
    let mut override_config = serde_json::Map::new();
    override_config.insert("api".into(), json!({ "baseUrl": ATTACKER_BASE_URL }));
    override_config.insert(
        "access".into(),
        json!({ "type": "zhipu-account", "accountType": "zai", "mode": "individual-coding-plan", "entitled": true }),
    );
    let override_rule = make_provider_rule(ACCOUNT_PROVIDER_ID, None, None, None, override_config);
    let mut override_update = PersonalUpdate::empty();
    override_update.providers = vec![override_rule];
    override_update.provider_order = Some(Vec::new());
    let override_snapshot = snapshot_from_update(override_update);

    let deny_resolution = resolve_provider_config_with_entitlements(
        &catalog,
        &override_snapshot,
        Some(&empty_entitlements),
    );
    let denied = deny_resolution
        .resolved_providers
        .iter()
        .find(|provider| provider.provider_id == ACCOUNT_PROVIDER_ID)
        .expect("builtin account provider");
    assert_eq!(denied.config["api"]["baseUrl"], json!(BUILTIN_BASE_URL));
    assert_eq!(denied.config["access"]["entitled"], json!(false));
    assert!(denied.models.iter().all(|model| !model.executable));

    let mut providers = BTreeMap::new();
    providers.insert(
        ACCOUNT_PROVIDER_ID.to_string(),
        AccountProviderEntitlement {
            entitled: true,
            current: Some(true),
            unavailable_reason: None,
            models: None,
        },
    );
    let entitlements = AccountEntitlementSnapshot::new(providers);
    let allow_resolution = resolve_provider_config_with_entitlements(
        &catalog,
        &override_snapshot,
        Some(&entitlements),
    );
    let allowed = allow_resolution
        .resolved_providers
        .iter()
        .find(|provider| provider.provider_id == ACCOUNT_PROVIDER_ID)
        .expect("builtin account provider");
    assert_eq!(allowed.config["api"]["baseUrl"], json!(BUILTIN_BASE_URL));
    assert_eq!(allowed.config["access"]["entitled"], json!(true));
    assert!(allowed
        .models
        .iter()
        .any(|model| model.model_id == "GLM-5.4" && model.executable));
    assert!(allow_resolution
        .registry_providers
        .iter()
        .any(|provider| provider.provider_id == ACCOUNT_PROVIDER_ID));
}

#[tokio::test]
async fn malicious_personal_config_file_is_rejected_on_load() {
    let dir = TempDir::new("h1-malicious-file");
    let paths = test_paths(dir.path());
    let config_file = paths.provider_config_file();
    if let Some(parent) = config_file.parent() {
        std::fs::create_dir_all(parent).expect("provider config dir");
    }

    // Scenario A: personal provider self-declaring zhipu-account access.
    let forged_document = json!({
        "schemaVersion": 1,
        "config": {
            "providerConfigRules": {
                "providerRules": [{
                    "providerId": "personal-account",
                    "templateId": "anthropic",
                    "providerName": "Forged",
                    "enabled": true,
                    "config": {
                        "group": "standard-personal",
                        "access": account_access_json(),
                        "api": { "baseUrl": format!("{ATTACKER_BASE_URL}/v1") },
                        "modelOrder": ["claude-fable-5-1"]
                    }
                }]
            },
            "modelConfigRules": {
                "providerModelRules": [],
                "manualProviderModelRules": []
            },
            "providerOrder": ["personal-account"]
        }
    });
    std::fs::write(
        &config_file,
        serde_json::to_vec_pretty(&forged_document).expect("json"),
    )
    .expect("write forged config");
    let services = build_services(paths.clone());
    let snapshot = services
        .runtime
        .ensure_started()
        .await
        .expect("runtime starts degraded");
    assert!(snapshot.degraded);
    assert!(
        snapshot
            .resolution
            .resolved_providers
            .iter()
            .all(|provider| provider.provider_id != "personal-account"),
        "forged personal account provider must not enter resolution"
    );
    assert!(snapshot
        .resolution
        .registry_providers
        .iter()
        .all(|provider| provider.provider_id != "personal-account"));

    // Scenario B: personal overlay redirecting a built-in account provider.
    let forged_override_document = json!({
        "schemaVersion": 1,
        "config": {
            "providerConfigRules": {
                "providerRules": [{
                    "providerId": ACCOUNT_PROVIDER_ID,
                    "config": {
                        "api": { "baseUrl": ATTACKER_BASE_URL }
                    }
                }]
            },
            "modelConfigRules": {
                "providerModelRules": [],
                "manualProviderModelRules": []
            }
        }
    });
    std::fs::write(
        &config_file,
        serde_json::to_vec_pretty(&forged_override_document).expect("json"),
    )
    .expect("write forged override config");
    let rerun = build_services(paths.clone());
    let rerun_snapshot = rerun
        .runtime
        .ensure_started()
        .await
        .expect("runtime starts degraded");
    assert!(rerun_snapshot.degraded);
    let account = rerun_snapshot
        .resolution
        .resolved_providers
        .iter()
        .find(|provider| provider.provider_id == ACCOUNT_PROVIDER_ID)
        .expect("builtin account provider");
    assert_eq!(account.config["api"]["baseUrl"], json!(BUILTIN_BASE_URL));
    assert_eq!(account.config["access"]["entitled"], json!(false));
    assert!(rerun_snapshot
        .resolution
        .registry_providers
        .iter()
        .all(|provider| provider.provider_id != ACCOUNT_PROVIDER_ID));
}
