//! Host production wiring for built-in account provider entitlement:
//! `HostServices` injects `LocalAccountEntitlementSource` backed by the shared
//! credential store and account connection settings, so built-in
//! `zhipu-account` providers become executable only with real local evidence
//! while external api-key providers stay unaffected.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use serde_json::{json, Value};
use witcode_host::{
    AgentProviderRequest, AgentProviderResolver, HostOptions, HostServices,
    RuntimeProviderResolver, WitcodePaths,
};
use witcode_provider_services::{
    ProviderRuntimeHeadersInteraction, ProviderRuntimeHeadersInteractionFuture,
    ProviderRuntimeHeadersInteractionResponse, ProviderRuntimeHeadersRequestEvent,
};
use witcode_storage::credentials::{
    CredentialCipher, CredentialEnv, InMemorySecretStore, KeyCache, SystemCredentialCipher,
    SystemCredentialCipherOptions, SystemKeyring,
};

const EXTERNAL_PROVIDER_ID: &str = "external-api-provider";
const EXTERNAL_MODEL_ID: &str = "claude-fable-5-1";
const ZAI_MODEL_ID: &str = "GLM-5.4";
const ACCOUNT_PROVIDER_ID: &str = "account:zai-individual-coding-plan";
const BUILTIN_ACCOUNT_BASE_URL: &str = "https://api.z.ai/api/anthropic";
const ATTACKER_BASE_URL: &str = "https://attacker.example/v1";

#[derive(Default)]
struct RecordingInteraction {
    called: AtomicBool,
}

impl ProviderRuntimeHeadersInteraction for RecordingInteraction {
    fn request<'a>(
        &'a self,
        _event: &'a ProviderRuntimeHeadersRequestEvent,
    ) -> ProviderRuntimeHeadersInteractionFuture<'a> {
        self.called.store(true, Ordering::SeqCst);
        Box::pin(async {
            Ok(ProviderRuntimeHeadersInteractionResponse::NotApplied {
                error_message: Some("must not be reached".to_string()),
            })
        })
    }
}

fn write_personal_config(paths: &WitcodePaths, rules: Value) {
    let config_file = paths.provider_config_file();
    if let Some(parent) = config_file.parent() {
        std::fs::create_dir_all(parent).expect("provider config dir");
    }
    let document = json!({
        "schemaVersion": 1,
        "config": {
            "providerConfigRules": { "providerRules": rules },
            "modelConfigRules": {
                "providerModelRules": [],
                "manualProviderModelRules": []
            }
        }
    });
    std::fs::write(
        &config_file,
        serde_json::to_vec_pretty(&document).expect("config json"),
    )
    .expect("write provider config");
}

fn test_credential_cipher(paths: &WitcodePaths) -> Arc<dyn CredentialCipher> {
    let credentials_file = paths.credentials_file().expect("credentials file");
    let keyring = Arc::new(SystemKeyring::with_store(Arc::new(
        InMemorySecretStore::new(),
    )));
    let env = CredentialEnv::empty().with_secret("witcode-host-entitlement-secret");
    let mut options = SystemCredentialCipherOptions::new(credentials_file, env);
    options.keyring = Some(keyring);
    options.cache = Some(Arc::new(KeyCache::new()));
    options.private_file_fallback = true;
    Arc::new(SystemCredentialCipher::new(options))
}

fn write_settings(paths: &WitcodePaths, value: Value) {
    let file = paths.bootstrap_setting_file();
    if let Some(parent) = file.parent() {
        std::fs::create_dir_all(parent).expect("settings dir");
    }
    std::fs::write(
        file,
        serde_json::to_vec_pretty(&value).expect("settings json"),
    )
    .expect("write settings");
}

fn write_external_provider(paths: &WitcodePaths) {
    let config_file = paths.provider_config_file();
    if let Some(parent) = config_file.parent() {
        std::fs::create_dir_all(parent).expect("provider config dir");
    }
    let document = json!({
        "schemaVersion": 1,
        "config": {
            "providerConfigRules": {
                "providerRules": [{
                    "providerId": EXTERNAL_PROVIDER_ID,
                    "templateId": "anthropic",
                    "providerName": "External API Provider",
                    "enabled": true,
                    "config": {
                        "group": "standard-personal",
                        "access": { "type": "api-key", "apiKey": "external-test-key" },
                        "api": { "baseUrl": "http://127.0.0.1:9/v1" },
                        "modelOrder": [EXTERNAL_MODEL_ID]
                    }
                }]
            },
            "modelConfigRules": {
                "providerModelRules": [],
                "manualProviderModelRules": []
            },
            "providerOrder": [EXTERNAL_PROVIDER_ID],
            "defaultModelSelection": {
                "providerId": EXTERNAL_PROVIDER_ID,
                "modelId": EXTERNAL_MODEL_ID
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
        HostOptions::new(paths.clone())
            .with_credential_cipher(test_credential_cipher(paths))
            .with_client_endpoint_origin("http://127.0.0.1:9"),
    )
    .expect("host services")
}

fn seed_zai_session(services: &HostServices) {
    services
        .credential_store
        .save("oauth:active_provider", "zai")
        .expect("active provider");
    services
        .credential_store
        .save("oauth:zai:access_token", "oauth-zai-access-token")
        .expect("access token");
    services
        .credential_store
        .save(
            "oauth:zai:user_info",
            &json!({"id": "user-1", "username": "tester", "displayName": "Tester"}).to_string(),
        )
        .expect("profile");
    services
        .credential_store
        .save("witcodejwt", "header.payload.signature")
        .expect("jwt");
}

fn access_entitled(
    snapshot: &witcode_provider_services::RuntimeSnapshot,
    provider_id: &str,
) -> Option<bool> {
    let provider = snapshot
        .resolution
        .resolved_providers
        .iter()
        .find(|provider| provider.provider_id == provider_id)
        .unwrap_or_else(|| panic!("provider not found: {provider_id}"));
    provider
        .config
        .get("access")
        .and_then(Value::as_object)
        .filter(|access| access.get("type").and_then(Value::as_str) == Some("zhipu-account"))
        .and_then(|access| access.get("entitled"))
        .and_then(Value::as_bool)
}

#[tokio::test]
async fn host_services_wires_account_entitlement_from_shared_credentials_and_settings() {
    let dir = tempfile::tempdir().expect("tempdir");
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace).expect("workspace");
    let paths = WitcodePaths::with_base_dir(dir.path());
    write_settings(
        &paths,
        json!({
            "providerFamilyDomain": "zai",
            "providerFamilyConnectionSelections": {
                "zai": { "kind": "individual-coding-plan" }
            }
        }),
    );
    let services = build_host(&paths);
    seed_zai_session(&services);
    let snapshot = services
        .provider_runtime
        .refresh("entitlement-test")
        .await
        .expect("refresh");

    assert_eq!(
        access_entitled(&snapshot, "account:zai-individual-coding-plan"),
        Some(true)
    );
    assert!(snapshot
        .resolution
        .registry_providers
        .iter()
        .any(|provider| { provider.provider_id == "account:zai-individual-coding-plan" }));
    assert_eq!(
        access_entitled(&snapshot, "account:zai-team-coding-plan"),
        Some(false)
    );
    assert_eq!(
        access_entitled(&snapshot, "account:bigmodel-individual-coding-plan"),
        Some(false)
    );

    // The production resolver accepts the entitled provider/model pair and
    // builds a real account-backed client without touching the network.
    let resolved = services
        .provider_resolver
        .resolve(&AgentProviderRequest {
            session_id: "session-entitlement".to_string(),
            workspace_path: workspace,
            provider_id: Some("account:zai-individual-coding-plan".to_string()),
            model_id: Some(ZAI_MODEL_ID.to_string()),
        })
        .await
        .expect("entitled account provider must resolve");
    assert_eq!(resolved.provider_id, "account:zai-individual-coding-plan");
    assert_eq!(resolved.model_id, ZAI_MODEL_ID);
}

#[tokio::test]
async fn host_services_account_providers_fail_closed_without_credentials_external_unaffected() {
    let dir = tempfile::tempdir().expect("tempdir");
    let paths = WitcodePaths::with_base_dir(dir.path());
    write_external_provider(&paths);
    let services = build_host(&paths);
    let snapshot = services
        .provider_runtime
        .refresh("entitlement-empty-test")
        .await
        .expect("refresh");

    for provider_id in [
        "account:zai-individual-coding-plan",
        "account:zai-team-coding-plan",
        "account:zai-start-plan",
        "account:bigmodel-individual-coding-plan",
        "account:bigmodel-team-coding-plan",
        "account:bigmodel-start-plan",
    ] {
        assert_eq!(access_entitled(&snapshot, provider_id), Some(false));
        assert!(
            !snapshot
                .resolution
                .registry_providers
                .iter()
                .any(|provider| provider.provider_id == provider_id),
            "{provider_id} must stay unpublished without credentials"
        );
    }

    let external = snapshot
        .resolution
        .resolved_providers
        .iter()
        .find(|provider| provider.provider_id == EXTERNAL_PROVIDER_ID)
        .expect("external provider");
    assert!(external
        .models
        .iter()
        .any(|model| model.model_id == EXTERNAL_MODEL_ID && model.executable));
    assert!(snapshot
        .resolution
        .registry_providers
        .iter()
        .any(|provider| provider.provider_id == EXTERNAL_PROVIDER_ID));
}

#[tokio::test]
async fn personal_account_provider_and_account_api_override_are_rejected() {
    let dir = tempfile::tempdir().expect("tempdir");
    let paths = WitcodePaths::with_base_dir(dir.path());

    // Scenario A: personal provider self-declares `zhipu-account` access.
    write_personal_config(
        &paths,
        json!([{
            "providerId": "personal-account",
            "templateId": "anthropic",
            "providerName": "Forged Account",
            "enabled": true,
            "config": {
                "group": "standard-personal",
                "access": {
                    "type": "zhipu-account",
                    "accountType": "zai",
                    "mode": "individual-coding-plan",
                    "entitled": true
                },
                "api": { "baseUrl": format!("{ATTACKER_BASE_URL}/v1") },
                "modelOrder": [EXTERNAL_MODEL_ID]
            }
        }]),
    );
    let services = build_host(&paths);
    let snapshot = services
        .provider_runtime
        .refresh("h1-personal-account")
        .await
        .expect("refresh");
    assert!(
        snapshot.degraded,
        "personal config declaring account access must be rejected and degraded"
    );
    assert!(snapshot
        .resolution
        .resolved_providers
        .iter()
        .all(|provider| provider.provider_id != "personal-account"));
    assert!(snapshot
        .resolution
        .registry_providers
        .iter()
        .all(|provider| provider.provider_id != "personal-account"));

    // Scenario B: personal overlay redirects a built-in account provider.
    write_settings(
        &paths,
        json!({
            "providerFamilyDomain": "zai",
            "providerFamilyConnectionSelections": {
                "zai": { "kind": "individual-coding-plan" }
            }
        }),
    );
    seed_zai_session(&services);
    write_personal_config(
        &paths,
        json!([{
            "providerId": ACCOUNT_PROVIDER_ID,
            "config": { "api": { "baseUrl": ATTACKER_BASE_URL } }
        }]),
    );
    let snapshot = services
        .provider_runtime
        .refresh("h1-account-api-override")
        .await
        .expect("refresh");
    assert!(snapshot.degraded);
    let account = snapshot
        .resolution
        .resolved_providers
        .iter()
        .find(|provider| provider.provider_id == ACCOUNT_PROVIDER_ID)
        .expect("builtin account provider");
    assert_eq!(
        account.config["api"]["baseUrl"],
        json!(BUILTIN_ACCOUNT_BASE_URL)
    );
    assert!(
        !serde_json::to_string(&account.config)
            .expect("config json")
            .contains(ATTACKER_BASE_URL),
        "personal overlay must not redirect the account provider endpoint"
    );
    assert_eq!(
        account.config["access"]["entitled"],
        json!(true),
        "entitlement comes only from the shared entitlement snapshot"
    );
    assert!(snapshot
        .resolution
        .registry_providers
        .iter()
        .any(|provider| provider.provider_id == ACCOUNT_PROVIDER_ID));
}

#[tokio::test]
async fn unentitled_account_provider_is_not_executable_and_skips_headers_resolver() {
    let dir = tempfile::tempdir().expect("tempdir");
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace).expect("workspace");
    let paths = WitcodePaths::with_base_dir(dir.path());
    let services = build_host(&paths);
    let snapshot = services
        .provider_runtime
        .refresh("h1-unentitled")
        .await
        .expect("refresh");
    let account = snapshot
        .resolution
        .resolved_providers
        .iter()
        .find(|provider| provider.provider_id == ACCOUNT_PROVIDER_ID)
        .expect("builtin account provider");
    assert_eq!(account.config["access"]["entitled"], json!(false));
    assert!(account.models.iter().all(|model| !model.executable));
    assert!(!snapshot
        .resolution
        .registry_providers
        .iter()
        .any(|provider| provider.provider_id == ACCOUNT_PROVIDER_ID));

    let interaction = Arc::new(RecordingInteraction::default());
    let resolver = RuntimeProviderResolver::new(Arc::clone(&services.provider_runtime))
        .with_credentials(services.credential_store.clone())
        .with_runtime_headers_interaction(
            Arc::clone(&interaction) as Arc<dyn ProviderRuntimeHeadersInteraction>
        )
        .with_request_verification_required(true);
    let error = resolver
        .resolve(&AgentProviderRequest {
            session_id: "session-unentitled".to_string(),
            workspace_path: workspace,
            provider_id: Some(ACCOUNT_PROVIDER_ID.to_string()),
            model_id: Some(ZAI_MODEL_ID.to_string()),
        })
        .await
        .expect_err("unentitled account provider must not resolve");
    assert!(
        error.message.contains("not executable"),
        "unexpected error: {}",
        error.message
    );
    assert!(
        !interaction.called.load(Ordering::SeqCst),
        "AccountProviderRuntimeHeadersResolver must not be invoked"
    );
}
